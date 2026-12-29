use std::cmp::{Ordering as CmpOrdering, Reverse};
use std::collections::HashMap;
use std::iter::Peekable;
use std::ops::Range;

use rayon::prelude::*;

use super::bits;
use super::index::{Index, PARALLEL_SCORE_AT};
use super::matcher::{
    ALIGNED, BASENAME_BONUS, BOUNDARY_BONUS, Bits, EXACT, HIT_SPAN, LOOSE, LOOSE_FALLBACK_PENALTY,
    Letter, MAX_EDITS, Matcher, NAME, Own, PENDING_ALIGNED, PENDING_NAME, PENDING_PATH, PREFIX,
    RUN_BONUS, SHADOW_TYPO, State, TYPO, TYPO_EDIT, WORD, fold, separator,
};
use super::names::{EMPTY, GROUP_NAMES, Seeded};
use super::pool;
use super::typo;

pub(crate) const CLASSES: usize = 7;
pub(crate) const TYPO_CLASS: usize = 5;
pub(crate) const PARALLEL_ROWS_AT: usize = 32_768;

type HitList = Vec<(i32, u32)>;
type SplitHits = (HitList, HitList);

const NO_SCORE: i32 = i32::MIN;
const TYPO_LATER: i32 = i32::MIN + 1;
const SHRINK_ABOVE: usize = 2;
const RETAIN_CAPACITY: usize = 4096;
const SELECTIVE_DIVISOR: usize = 8;
const SELECTIVE_CAP: usize = 16_384;
const CUT_LENGTHS: usize = 1024;
const PARALLEL_CUT_AT: usize = 32_768;

#[derive(Clone, Copy)]
pub(crate) enum Rows<'a> {
    All(usize),
    Subset(&'a [u32]),
}

impl<'a> Rows<'a> {
    pub(crate) fn len(self) -> usize {
        match self {
            Self::All(len) => len,
            Self::Subset(rows) => rows.len(),
        }
    }

    pub(crate) fn iter(self, chunk: Range<usize>) -> impl Iterator<Item = u32> + 'a {
        let (range, subset) = match self {
            Self::All(_) => (chunk, &[][..]),
            Self::Subset(rows) => (0..0, &rows[chunk]),
        };
        (range.start as u32..range.end as u32).chain(subset.iter().copied())
    }
}

pub(crate) fn class(score: i32) -> usize {
    match score {
        PENDING_ALIGNED => class(ALIGNED),
        PENDING_NAME | PENDING_PATH => class(NAME),
        _ => [
            EXACT,
            PREFIX,
            WORD,
            ALIGNED - HIT_SPAN,
            NAME - HIT_SPAN,
            SHADOW_TYPO - MAX_EDITS as i32 * TYPO_EDIT,
        ]
        .iter()
        .position(|&floor| score >= floor)
        .unwrap_or(CLASSES - 1),
    }
}

pub(crate) fn class_counts(hits: &[(i32, u32)]) -> [usize; CLASSES] {
    let mut counts = [0usize; CLASSES];
    for hit in hits {
        counts[class(hit.0)] += 1;
    }
    counts
}

pub(crate) fn last_class(counts: &[usize; CLASSES], window: usize) -> Option<usize> {
    let window = window.min(counts.iter().sum());
    if window == 0 {
        return None;
    }
    let mut reached = 0;
    counts.iter().position(|&count| {
        reached += count;
        reached >= window
    })
}

pub(crate) fn hide_typos(
    hits: &mut Vec<(i32, u32)>,
    counts: &mut [usize; CLASSES],
    budget: usize,
) -> usize {
    if budget == 0 || counts[TYPO_CLASS] == 0 {
        return 0;
    }
    let real = counts[..=class(WORD)].iter().any(|&count| count > 0);
    let before = hits.len();
    hits.retain_mut(|hit| {
        if class(hit.0) != TYPO_CLASS {
            return true;
        }
        if !real && hit.0 > SHADOW_TYPO {
            return true;
        }
        counts[TYPO_CLASS] -= 1;
        if real && with_loose_fallback(hit.0) {
            hit.0 = LOOSE;
            counts[CLASSES - 1] += 1;
            return true;
        }
        false
    });
    before - hits.len()
}

pub(crate) fn drop_typos(hits: &mut Vec<(i32, u32)>) {
    hits.retain_mut(|hit| {
        if class(hit.0) != TYPO_CLASS {
            return true;
        }
        if !with_loose_fallback(hit.0) {
            return false;
        }
        hit.0 = LOOSE;
        true
    });
}

fn with_loose_fallback(score: i32) -> bool {
    (TYPO - score) % TYPO_EDIT == LOOSE_FALLBACK_PENALTY
}

#[derive(Clone, Copy)]
struct NameSlot {
    generation: u32,
    score: i32,
    own: Own,
}

impl Default for NameSlot {
    fn default() -> Self {
        Self {
            generation: 0,
            score: NO_SCORE,
            own: Own::NONE,
        }
    }
}

impl NameSlot {
    fn current_score(&self, generation: u32) -> Option<i32> {
        (self.generation == generation && self.score > TYPO_LATER).then_some(self.score)
    }
}

struct OwnedNames {
    names: Vec<NameSlot>,
    generation: u32,
}

impl OwnedNames {
    fn get(&self, id: u32) -> Option<Own> {
        let slot = self.names.get(id as usize)?;
        (slot.generation == self.generation && slot.score == PENDING_NAME && !slot.own.is_none())
            .then_some(slot.own)
    }
}

#[derive(Default)]
struct DirScratch {
    generation: u32,
    reach: Option<usize>,
    state: usize,
    state_ready: bool,
    text: Range<usize>,
    text_ready: bool,
    parent_edits: Option<bool>,
}

struct NameWorker {
    letters: Vec<Letter>,
    state: State,
    edits: typo::Scratch,
    bits: Box<Bits>,
}

impl NameWorker {
    fn new() -> Self {
        Self {
            letters: Vec::new(),
            state: State::new(0),
            edits: typo::Scratch::default(),
            bits: Box::new(Bits::new()),
        }
    }

    fn score(
        &mut self,
        matcher: &Matcher,
        strict: Option<&Matcher>,
        index: &Index,
        jobs: &mut [(u32, i32, Own)],
    ) {
        self.state.resize(matcher.needle.len());
        for (id, score, own) in jobs {
            (*score, *own) = self.score_split(matcher, strict, index, *id);
        }
    }

    fn score_split(
        &mut self,
        matcher: &Matcher,
        strict: Option<&Matcher>,
        index: &Index,
        id: u32,
    ) -> (i32, Own) {
        let Some(strict) = strict else {
            return self.score_one(matcher, index, id);
        };
        let (score, own) = if eligible(strict, index, id) {
            self.score_one(strict, index, id)
        } else {
            (NO_SCORE, Own::NONE)
        };
        if score == NO_SCORE {
            (TYPO_LATER, own)
        } else {
            (score, own)
        }
    }

    fn score_one(&mut self, matcher: &Matcher, index: &Index, id: u32) -> (i32, Own) {
        let (score, own) = matcher.name_own(
            index.names.get(id),
            &mut self.letters,
            &mut self.state,
            &mut self.edits,
            &mut self.bits,
        );
        (score.unwrap_or(NO_SCORE), own.unwrap_or(Own::NONE))
    }

    fn score_slots(
        &mut self,
        matcher: &Matcher,
        index: &Index,
        first: usize,
        slots: &mut [NameSlot],
        generation: u32,
        matched_groups: &mut [u64],
    ) -> usize {
        self.state.resize(matcher.needle.len());
        let filter = index
            .names
            .filter_unknown(matcher.bits, matcher.budget, matcher.unknown);
        let first_group = first / GROUP_NAMES;
        let mut real = 0;
        for (offset, slots) in slots.chunks_mut(GROUP_NAMES).enumerate() {
            let group = first_group + offset;
            let base = (group * GROUP_NAMES) as u32;
            let mut matched = 0;
            for at in filter.names(group, slots.len()) {
                let id = base + at as u32;
                if !length_eligible(matcher, index, id) {
                    continue;
                }
                let (score, own) = self.score_one(matcher, index, id);
                slots[at] = NameSlot {
                    generation,
                    score,
                    own,
                };
                real += usize::from(score >= WORD);
                matched |= u64::from(score != NO_SCORE) << at;
            }
            if let Some(word) = matched_groups.get_mut(offset) {
                *word = matched;
            }
        }
        real
    }

    fn fill_slots(
        &mut self,
        matcher: &Matcher,
        index: &Index,
        first: usize,
        slots: &mut [NameSlot],
        generation: u32,
        matched_groups: &mut [u64],
    ) {
        let filter = index
            .names
            .filter_unknown(matcher.bits, matcher.budget, matcher.unknown);
        let first_group = first / GROUP_NAMES;
        for (offset, slots) in slots.chunks_mut(GROUP_NAMES).enumerate() {
            let group = first_group + offset;
            let base = (group * GROUP_NAMES) as u32;
            let mut matched = 0;
            for at in filter.names(group, slots.len()) {
                let id = base + at as u32;
                let slot = &mut slots[at];
                if slot.current_score(generation).is_none() && length_eligible(matcher, index, id) {
                    let score = self.score_typo(matcher, index, id);
                    if score != NO_SCORE {
                        *slot = NameSlot {
                            generation,
                            score,
                            own: Own::NONE,
                        };
                        matched |= 1 << at;
                    }
                }
            }
            if let Some(word) = matched_groups.get_mut(offset) {
                *word |= matched;
            }
        }
    }

    fn fill(&mut self, matcher: &Matcher, index: &Index, jobs: &mut [(u32, i32, Own)]) {
        for (id, score, _) in jobs {
            *score = self.score_typo(matcher, index, *id);
        }
    }

    fn score_typo(&mut self, matcher: &Matcher, index: &Index, id: u32) -> i32 {
        matcher
            .typo_bytes(index.names.get(id), &mut self.letters, &mut self.edits)
            .unwrap_or(NO_SCORE)
    }
}

fn eligible(matcher: &Matcher, index: &Index, id: u32) -> bool {
    matcher.possible(index.names.bits(id as usize), matcher.budget)
        && length_eligible(matcher, index, id)
}

fn length_eligible(matcher: &Matcher, index: &Index, id: u32) -> bool {
    matcher.needle.len() <= index.names.byte_len(id).saturating_add(matcher.budget)
}

#[derive(Default)]
struct RowPlan {
    parents: Vec<bool>,
    candidates: Vec<u32>,
}

impl RowPlan {
    fn prepare(
        &mut self,
        matcher: &Matcher,
        rows: Rows<'_>,
        index: &Index,
        scratch: &mut QueryScratch,
        gates: &RowGates<'_>,
    ) -> bool {
        self.parents.clear();
        let Rows::All(count) = rows else {
            return false;
        };
        if gates.needle_len == 0 || count != index.len() {
            return false;
        }
        let Some(postings) = index.postings.as_ref() else {
            return false;
        };
        let Some(matched_names) = scratch.matched_names() else {
            return false;
        };
        let limit = (count / SELECTIVE_DIVISOR).min(SELECTIVE_CAP);
        self.candidates.clear();
        for id in matched_names {
            let posted = postings.rows(id as usize);
            if self.candidates.len() + posted.len() > limit {
                return false;
            }
            self.candidates.extend_from_slice(posted);
        }
        self.parents.extend((0..index.blocks.len()).map(|dir| {
            let dir_bits = index.blocks.bits(dir as u32);
            gates.parent_possible(matcher, dir_bits)
                && matcher.possible(dir_bits | postings.leaf_bits(dir), gates.path_edits)
        }));
        let mut visited = self.candidates.len();
        for (dir, eligible_dir) in self.parents.iter_mut().enumerate() {
            if !*eligible_dir {
                continue;
            }
            let dir = dir as u32;
            if gates.path_edits == 0 {
                let reach = scratch.reach(matcher, index, dir);
                if reach < matcher.prefix
                    || !bits::possible(
                        matcher.suffix_bits[reach],
                        postings.leaf_bits(dir as usize),
                        0,
                    )
                {
                    *eligible_dir = false;
                    continue;
                }
            }
            for row in index.blocks.dir_rows(dir) {
                visited += 1;
                if visited > limit {
                    return false;
                }
                let entry = index.rows[row as usize];
                if scratch.name(entry.name).is_none() {
                    self.candidates.push(row);
                }
            }
        }
        self.candidates.sort_unstable();
        true
    }
}

#[derive(Default)]
struct RowTemps {
    letters: Vec<Letter>,
    path_letters: Vec<Letter>,
    edits: typo::Scratch,
    row_state: Option<State>,
}

trait Parents {
    fn parent_reach(&mut self, matcher: &Matcher, index: &Index, dir: u32) -> usize;
    fn parent_typo(&mut self, matcher: &Matcher, index: &Index, dir: u32) -> bool;
    fn parent_state(&mut self, matcher: &Matcher, index: &Index, dir: u32) -> &State;
    fn parent_letters(&mut self, index: &Index, dir: u32) -> &[Letter];
}

#[derive(Default)]
struct ParentCache {
    dir: Option<u32>,
    names: Vec<u32>,
    reach: Option<usize>,
    typo: Option<bool>,
    text: Vec<Letter>,
    text_ready: bool,
    state: Option<State>,
    state_ready: bool,
    letters: Vec<Letter>,
    edits: typo::Scratch,
}

impl ParentCache {
    fn at(&mut self, index: &Index, dir: u32) {
        if self.dir == Some(dir) {
            return;
        }
        self.dir = Some(dir);
        index.blocks.ancestors(dir, &mut self.names);
        self.reach = None;
        self.typo = None;
        self.text_ready = false;
        self.state_ready = false;
    }
}

impl Parents for ParentCache {
    fn parent_reach(&mut self, matcher: &Matcher, index: &Index, dir: u32) -> usize {
        self.at(index, dir);
        if let Some(reach) = self.reach {
            return reach;
        }
        let mut reach = 0;
        for &name in self.names.iter().rev() {
            reach = matcher.reach(index.names.get(name), reach);
            reach += usize::from(matcher.needle.get(reach) == Some(&'/'));
        }
        self.reach = Some(reach);
        reach
    }

    fn parent_typo(&mut self, matcher: &Matcher, index: &Index, dir: u32) -> bool {
        self.at(index, dir);
        if let Some(possible) = self.typo {
            return possible;
        }
        self.parent_letters(index, dir);
        let possible = matcher.parent_possible(&self.text, &mut self.edits);
        self.typo = Some(possible);
        possible
    }

    fn parent_state(&mut self, matcher: &Matcher, index: &Index, dir: u32) -> &State {
        self.at(index, dir);
        let state = self
            .state
            .get_or_insert_with(|| State::new(matcher.needle.len()));
        if !self.state_ready {
            state.resize(matcher.needle.len());
            for &name in self.names.iter().rev() {
                let bytes = index.names.get(name);
                matcher.advance(state, bytes, &mut self.letters, false);
                let boundary = if bytes.is_ascii() {
                    bytes.last().is_none_or(|&byte| separator(byte as char))
                } else {
                    self.letters
                        .last()
                        .is_none_or(|letter| separator(letter.lower))
                };
                state.advance(
                    &matcher.needle,
                    &[Letter {
                        lower: '/',
                        boundary,
                    }],
                    false,
                );
            }
            self.state_ready = true;
        }
        state
    }

    fn parent_letters(&mut self, index: &Index, dir: u32) -> &[Letter] {
        self.at(index, dir);
        if !self.text_ready {
            self.text.clear();
            for &name in self.names.iter().rev() {
                fold(index.names.get(name), &mut self.letters);
                let boundary = self
                    .letters
                    .last()
                    .is_none_or(|letter| separator(letter.lower));
                self.text.extend_from_slice(&self.letters);
                self.text.push(Letter {
                    lower: '/',
                    boundary,
                });
            }
            self.text_ready = true;
        }
        &self.text
    }
}

#[derive(Default)]
pub struct QueryScratch {
    generation: u32,
    names: Vec<NameSlot>,
    jobs: Vec<(u32, i32, Own)>,
    whole: bool,
    workers: Vec<NameWorker>,
    matched: Vec<u64>,
    dirs: Vec<DirScratch>,
    texts: Vec<Letter>,
    states: Vec<State>,
    states_used: usize,
    pending: Vec<u32>,
    letters: Vec<Letter>,
    edits: typo::Scratch,
    temps: RowTemps,
    row_plan: RowPlan,
    row_workers: Vec<(ParentCache, RowTemps)>,
}

impl QueryScratch {
    pub(crate) fn begin(&mut self, index: &Index) {
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.names.iter_mut().for_each(|slot| slot.generation = 0);
            self.dirs.iter_mut().for_each(|slot| slot.generation = 0);
            self.generation = 1;
        }
        self.names.resize(index.names.len(), NameSlot::default());
        self.dirs
            .resize_with(index.blocks.len(), DirScratch::default);
        self.whole = false;
        self.jobs.clear();
        self.texts.clear();
        self.states_used = 0;
    }

    pub(crate) fn end(&mut self) {
        if self.jobs.capacity() > RETAIN_CAPACITY {
            self.jobs = Vec::new();
        }
        if self.texts.capacity() > SHRINK_ABOVE * self.texts.len() {
            self.texts.shrink_to(self.texts.len());
        }
        if self.states.len() > SHRINK_ABOVE * self.states_used {
            self.states.truncate(self.states_used);
            self.states.shrink_to(self.states_used);
        }
    }

    pub(crate) fn release(&mut self) {
        *self = Self::default();
    }

    fn threads(&mut self, jobs: usize) -> usize {
        let threads = if jobs < PARALLEL_SCORE_AT {
            1
        } else {
            std::thread::available_parallelism()
                .map_or(1, |n| n.get())
                .clamp(1, pool::MAX_WORKERS)
        };
        if self.workers.len() < threads {
            self.workers.resize_with(threads, NameWorker::new);
        }
        threads
    }

    fn row_workers(&mut self, threads: usize) -> &mut [(ParentCache, RowTemps)] {
        if self.row_workers.len() < threads {
            self.row_workers.resize_with(threads, Default::default);
        }
        &mut self.row_workers[..threads]
    }

    fn names(
        &mut self,
        matcher: &Matcher,
        strict: Option<&Matcher>,
        rows: Rows<'_>,
        index: &Index,
    ) -> usize {
        self.whole = rows.len() == index.len() && rows.len() >= PARALLEL_SCORE_AT;
        if self.whole {
            return self.all_names(strict.unwrap_or(matcher), index);
        }
        for row in rows.iter(0..rows.len()) {
            let id = index.rows[row as usize].name;
            let slot = &mut self.names[id as usize];
            if slot.generation == self.generation {
                continue;
            }
            *slot = NameSlot {
                generation: self.generation,
                ..NameSlot::default()
            };
            if eligible(matcher, index, id) {
                self.jobs.push((id, NO_SCORE, Own::NONE));
            }
        }
        self.score_jobs(matcher, strict, false, index);
        self.jobs.iter().filter(|job| job.1 >= WORD).count()
    }

    fn score_jobs(
        &mut self,
        matcher: &Matcher,
        strict: Option<&Matcher>,
        fill: bool,
        index: &Index,
    ) {
        if self.jobs.is_empty() {
            return;
        }
        let threads = self.threads(self.jobs.len());
        if threads == 1 {
            if fill {
                self.workers[0].fill(matcher, index, &mut self.jobs);
            } else {
                self.workers[0].score(matcher, strict, index, &mut self.jobs);
            }
        } else {
            let chunk = self.jobs.len().div_ceil(threads);
            let workers = &mut self.workers[..threads];
            let jobs = &mut self.jobs;
            pool::install(|| {
                jobs.par_chunks_mut(chunk)
                    .zip(workers.par_iter_mut())
                    .for_each(|(slice, worker)| {
                        if fill {
                            worker.fill(matcher, index, slice);
                        } else {
                            worker.score(matcher, strict, index, slice);
                        }
                    });
            });
        }
        for &(id, score, own) in &self.jobs {
            self.names[id as usize].score = score;
            self.names[id as usize].own = own;
        }
    }

    fn all_names(&mut self, matcher: &Matcher, index: &Index) -> usize {
        let (count, generation) = (self.names.len(), self.generation);
        let threads = self.threads(count);
        let chunk = count.div_ceil(threads).next_multiple_of(GROUP_NAMES);
        let groups = if index.postings.is_some() {
            count.div_ceil(GROUP_NAMES)
        } else {
            0
        };
        self.matched.resize(groups, 0);
        if threads == 1 {
            return self.workers[0].score_slots(
                matcher,
                index,
                0,
                &mut self.names,
                generation,
                &mut self.matched,
            );
        }
        let group_chunk = chunk / GROUP_NAMES;
        let workers = &mut self.workers[..threads];
        let names = &mut self.names;
        let matched = &mut self.matched;
        if groups == 0 {
            pool::install(|| {
                names
                    .par_chunks_mut(chunk)
                    .enumerate()
                    .zip(workers.par_iter_mut())
                    .map(|((at, slots), worker)| {
                        worker.score_slots(matcher, index, at * chunk, slots, generation, &mut [])
                    })
                    .sum()
            })
        } else {
            pool::install(|| {
                names
                    .par_chunks_mut(chunk)
                    .enumerate()
                    .zip(matched.par_chunks_mut(group_chunk))
                    .zip(workers.par_iter_mut())
                    .map(|(((at, slots), words), worker)| {
                        worker.score_slots(matcher, index, at * chunk, slots, generation, words)
                    })
                    .sum()
            })
        }
    }

    fn fill_typos(&mut self, matcher: &Matcher, index: &Index) {
        if !self.whole {
            self.jobs.retain(|job| job.1 == TYPO_LATER);
            self.score_jobs(matcher, None, true, index);
            return;
        }
        let (count, generation) = (self.names.len(), self.generation);
        let threads = self.threads(count);
        let chunk = count.div_ceil(threads).next_multiple_of(GROUP_NAMES);
        if threads == 1 {
            self.workers[0].fill_slots(
                matcher,
                index,
                0,
                &mut self.names,
                generation,
                &mut self.matched,
            );
            return;
        }
        let group_chunk = chunk / GROUP_NAMES;
        let workers = &mut self.workers[..threads];
        let names = &mut self.names;
        let matched = &mut self.matched;
        if matched.is_empty() {
            pool::install(|| {
                names
                    .par_chunks_mut(chunk)
                    .enumerate()
                    .zip(workers.par_iter_mut())
                    .for_each(|((at, slots), worker)| {
                        worker.fill_slots(matcher, index, at * chunk, slots, generation, &mut []);
                    });
            });
        } else {
            pool::install(|| {
                names
                    .par_chunks_mut(chunk)
                    .enumerate()
                    .zip(matched.par_chunks_mut(group_chunk))
                    .zip(workers.par_iter_mut())
                    .for_each(|(((at, slots), words), worker)| {
                        worker.fill_slots(matcher, index, at * chunk, slots, generation, words);
                    });
            });
        }
    }

    fn matched_names(&self) -> Option<impl Iterator<Item = u32> + '_> {
        self.whole.then(|| {
            self.matched.iter().enumerate().flat_map(|(group, &word)| {
                bits::set_bits(word).map(move |at| (group * GROUP_NAMES + at) as u32)
            })
        })
    }

    fn lend_names(&mut self) -> OwnedNames {
        OwnedNames {
            names: std::mem::take(&mut self.names),
            generation: self.generation,
        }
    }

    fn return_names(&mut self, owned: OwnedNames) {
        self.names = owned.names;
    }

    fn name(&self, id: u32) -> Option<i32> {
        self.names[id as usize].current_score(self.generation)
    }

    fn directory(&mut self, id: u32) -> &mut DirScratch {
        let slot = &mut self.dirs[id as usize];
        if slot.generation != self.generation {
            slot.generation = self.generation;
            slot.reach = None;
            slot.state_ready = false;
            slot.text_ready = false;
            slot.parent_edits = None;
        }
        slot
    }

    fn reach(&mut self, matcher: &Matcher, index: &Index, dir: u32) -> usize {
        self.pending.clear();
        let mut at = dir;
        while at != EMPTY && self.directory(at).reach.is_none() {
            self.pending.push(at);
            at = index.blocks.record(at).1;
        }
        while let Some(id) = self.pending.pop() {
            let (name, parent) = index.blocks.record(id);
            let before = if parent == EMPTY {
                0
            } else {
                self.dirs[parent as usize].reach.unwrap_or(0)
            };
            let reach = matcher.reach(index.names.get(name), before);
            self.dirs[id as usize].reach =
                Some(reach + usize::from(matcher.needle.get(reach) == Some(&'/')));
        }
        self.dirs[dir as usize].reach.unwrap_or(0)
    }

    fn state(&mut self, matcher: &Matcher, index: &Index, dir: u32) {
        self.pending.clear();
        let mut at = dir;
        while at != EMPTY && !self.directory(at).state_ready {
            self.pending.push(at);
            at = index.blocks.record(at).1;
        }
        while let Some(id) = self.pending.pop() {
            let (name, parent) = index.blocks.record(id);
            let slot = self.states_used;
            if slot == self.states.len() {
                self.states.push(State::new(matcher.needle.len()));
            }
            self.states_used += 1;
            let (ready, rest) = self.states.split_at_mut(slot);
            let state = &mut rest[0];
            if parent == EMPTY {
                state.resize(matcher.needle.len());
            } else {
                state.copy_from(&ready[self.dirs[parent as usize].state]);
            }
            let bytes = index.names.get(name);
            matcher.advance(state, bytes, &mut self.letters, false);
            let boundary = if bytes.is_ascii() {
                bytes.last().is_none_or(|&byte| separator(byte as char))
            } else {
                self.letters
                    .last()
                    .is_none_or(|letter| separator(letter.lower))
            };
            state.advance(
                &matcher.needle,
                &[Letter {
                    lower: '/',
                    boundary,
                }],
                false,
            );
            self.dirs[id as usize].state = slot;
            self.dirs[id as usize].state_ready = true;
        }
    }

    fn parent_text(&mut self, index: &Index, dir: u32) {
        if self.directory(dir).text_ready {
            return;
        }
        index.blocks.ancestors(dir, &mut self.pending);
        let start = self.texts.len();
        for &name in self.pending.iter().rev() {
            fold(index.names.get(name), &mut self.letters);
            let boundary = self
                .letters
                .last()
                .is_none_or(|letter| separator(letter.lower));
            self.texts.extend_from_slice(&self.letters);
            self.texts.push(Letter {
                lower: '/',
                boundary,
            });
        }
        self.dirs[dir as usize].text = start..self.texts.len();
        self.dirs[dir as usize].text_ready = true;
    }

    fn rows_parallel<F>(
        &mut self,
        index: &Index,
        rows: Rows<'_>,
        threads: usize,
        body: F,
    ) -> Vec<(i32, u32)>
    where
        F: Fn(&mut ParentCache, &mut RowTemps, u32, Option<i32>) -> Option<i32> + Sync,
    {
        let chunk = rows.len().div_ceil(threads);
        if self.row_workers.len() < threads {
            self.row_workers.resize_with(threads, Default::default);
        }
        let names = &self.names;
        let generation = self.generation;
        let ranges: Vec<Range<usize>> = (0..rows.len())
            .step_by(chunk)
            .map(|start| start..(start + chunk).min(rows.len()))
            .collect();
        let worker_count = ranges.len();
        let workers = &mut self.row_workers[..worker_count];
        let mut parts: Vec<Vec<(i32, u32)>> = pool::install(|| {
            ranges
                .par_iter()
                .zip(workers.par_iter_mut())
                .map(|(range, (cache, temps))| {
                    cache.dir = None;
                    let mut hits = Vec::with_capacity(range.len().min(4096));
                    for row in rows.iter(range.clone()) {
                        let name =
                            names[index.rows[row as usize].name as usize].current_score(generation);
                        if let Some(score) = body(cache, temps, row, name) {
                            hits.push((score, row));
                        }
                    }
                    hits
                })
                .collect()
        });
        let total: usize = parts.iter().map(Vec::len).sum();
        let Some(mut hits) = parts.first_mut().map(std::mem::take) else {
            return Vec::new();
        };
        hits.reserve_exact(total.saturating_sub(hits.len()));
        for part in &parts[1..] {
            hits.extend_from_slice(part);
        }
        hits
    }

    fn resolve_parallel<F>(
        &mut self,
        hits: &mut [(i32, u32)],
        threads: usize,
        pending: usize,
        body: F,
    ) where
        F: Fn(&mut ParentCache, &mut RowTemps, &mut (i32, u32)) + Sync,
    {
        let share = pending.div_ceil(threads);
        let workers = self.row_workers(threads);
        let mut chunks: Vec<&mut [(i32, u32)]> = Vec::with_capacity(threads);
        let mut rest = hits;
        for _ in 0..threads {
            let cut = rest
                .iter()
                .enumerate()
                .filter(|(_, hit)| hit.0 < 0)
                .nth(share.saturating_sub(1))
                .map_or(rest.len(), |(at, _)| at + 1);
            let (chunk, tail) = std::mem::take(&mut rest).split_at_mut(cut);
            chunks.push(chunk);
            rest = tail;
        }
        pool::install(|| {
            chunks.par_iter_mut().zip(workers.par_iter_mut()).for_each(
                |(chunk, (cache, temps))| {
                    cache.dir = None;
                    for hit in chunk.iter_mut().filter(|hit| hit.0 < 0) {
                        body(cache, temps, hit);
                    }
                },
            );
        });
    }

    fn partition_parallel<F>(&mut self, hits: HitList, threads: usize, keep: F) -> SplitHits
    where
        F: Fn(&mut ParentCache, &mut RowTemps, u32) -> bool + Sync,
    {
        let chunk = hits.len().div_ceil(threads);
        let chunks: Vec<&[(i32, u32)]> = hits.chunks(chunk).collect();
        let workers = self.row_workers(chunks.len());
        let parts: Vec<SplitHits> = pool::install(|| {
            chunks
                .par_iter()
                .zip(workers.par_iter_mut())
                .map(|(slice, (cache, temps))| {
                    cache.dir = None;
                    slice
                        .iter()
                        .copied()
                        .partition(|hit| keep(cache, temps, hit.1))
                })
                .collect()
        });
        let kept_len = parts.iter().map(|p| p.0.len()).sum();
        let dropped_len = parts.iter().map(|p| p.1.len()).sum();
        let mut kept = Vec::with_capacity(kept_len);
        let mut dropped = Vec::with_capacity(dropped_len);
        for (yes, no) in parts {
            kept.extend(yes);
            dropped.extend(no);
        }
        (kept, dropped)
    }

    pub(crate) fn score_shown_using(
        &mut self,
        matcher: &Matcher,
        rows: Rows<'_>,
        strict_rows: Rows<'_>,
        index: &Index,
    ) -> (Vec<(i32, u32)>, bool) {
        if matcher.budget == 0 {
            return (score_cached(matcher, rows, index, self), true);
        }
        self.begin(index);
        let strict = matcher.strict();
        let real = self.names(matcher, Some(&strict), rows, index);
        if real > 0 {
            let hits = score_rows(&strict, strict_rows, index, self);
            if hits.iter().any(|hit| class(hit.0) <= class(WORD)) {
                self.end();
                return (hits, false);
            }
        }
        self.fill_typos(matcher, index);
        let hits = score_rows(matcher, rows, index, self);
        self.end();
        (hits, true)
    }
}

impl Parents for QueryScratch {
    fn parent_reach(&mut self, matcher: &Matcher, index: &Index, dir: u32) -> usize {
        self.reach(matcher, index, dir)
    }

    fn parent_typo(&mut self, matcher: &Matcher, index: &Index, dir: u32) -> bool {
        if let Some(possible) = self.directory(dir).parent_edits {
            return possible;
        }
        self.parent_text(index, dir);
        let possible = matcher.parent_possible(
            &self.texts[self.dirs[dir as usize].text.clone()],
            &mut self.edits,
        );
        self.dirs[dir as usize].parent_edits = Some(possible);
        possible
    }

    fn parent_state(&mut self, matcher: &Matcher, index: &Index, dir: u32) -> &State {
        self.state(matcher, index, dir);
        &self.states[self.dirs[dir as usize].state]
    }

    fn parent_letters(&mut self, index: &Index, dir: u32) -> &[Letter] {
        self.parent_text(index, dir);
        &self.texts[self.dirs[dir as usize].text.clone()]
    }
}

struct RowGates<'a> {
    parents: &'a [bool],
    needle_len: usize,
    path_edits: usize,
    first_bits: u64,
    pending: i32,
    tier: i32,
}

impl RowGates<'_> {
    fn parent_possible(&self, matcher: &Matcher, dir_bits: u64) -> bool {
        bits::possible(self.first_bits, dir_bits, self.path_edits)
            && bits::possible(matcher.parent_bits, dir_bits, self.path_edits)
    }
}

pub(crate) fn score_cached(
    matcher: &Matcher,
    rows: Rows<'_>,
    index: &Index,
    scratch: &mut QueryScratch,
) -> Vec<(i32, u32)> {
    if matcher.tokens.active() {
        let threads = if rows.len() < PARALLEL_ROWS_AT {
            1
        } else {
            scratch.threads(rows.len())
        };
        return matcher.tokens.score(matcher, index, rows, threads);
    }
    scratch.begin(index);
    scratch.names(matcher, None, rows, index);
    let hits = score_rows(matcher, rows, index, scratch);
    scratch.end();
    hits
}

pub(crate) fn score_shown(
    matcher: &Matcher,
    rows: Rows<'_>,
    index: &Index,
    scratch: &mut QueryScratch,
) -> (Vec<(i32, u32)>, bool) {
    scratch.score_shown_using(matcher, rows, rows, index)
}

fn score_rows(
    matcher: &Matcher,
    rows: Rows<'_>,
    index: &Index,
    scratch: &mut QueryScratch,
) -> Vec<(i32, u32)> {
    let aligned = matcher.prefix != 0;
    let mut gates = RowGates {
        parents: &[],
        needle_len: matcher.needle.len(),
        path_edits: if aligned { matcher.budget } else { 0 },
        first_bits: matcher.needle.first().copied().map_or(0, bits::char_mask),
        pending: if aligned {
            PENDING_ALIGNED
        } else {
            PENDING_PATH
        },
        tier: if aligned { ALIGNED } else { NAME },
    };
    let mut plan = std::mem::take(&mut scratch.row_plan);
    let rows = if plan.prepare(matcher, rows, index, scratch, &gates) {
        Rows::Subset(&plan.candidates)
    } else {
        rows
    };
    gates.parents = &plan.parents;
    let threads = if rows.len() < PARALLEL_ROWS_AT {
        1
    } else {
        scratch.threads(rows.len())
    };
    let hits = if threads == 1 {
        let mut hits = Vec::new();
        let mut temps = std::mem::take(&mut scratch.temps);
        for row in rows.iter(0..rows.len()) {
            let name = scratch.name(index.rows[row as usize].name);
            if let Some(score) =
                score_row(matcher, index, &mut *scratch, &mut temps, row, name, &gates)
            {
                hits.push((score, row));
            }
        }
        scratch.temps = temps;
        hits
    } else {
        scratch.rows_parallel(index, rows, threads, |cache, temps, row, name| {
            score_row(matcher, index, cache, temps, row, name, &gates)
        })
    };
    scratch.row_plan = plan;
    hits
}

fn score_row<P: Parents>(
    matcher: &Matcher,
    index: &Index,
    parents: &mut P,
    temps: &mut RowTemps,
    row: u32,
    name: Option<i32>,
    gates: &RowGates<'_>,
) -> Option<i32> {
    let entry = index.rows[row as usize];
    let entry_parent = entry.parent();
    let mut score = name;
    if gates.needle_len == 0
        || score.is_some_and(|score| score > NAME + HIT_SPAN || score == PENDING_NAME)
        || entry_parent == EMPTY
    {
        return score;
    }
    if !gates
        .parents
        .get(entry_parent as usize)
        .copied()
        .unwrap_or_else(|| gates.parent_possible(matcher, index.blocks.bits(entry_parent)))
    {
        return score;
    }
    let path_edits = gates.path_edits;
    let dir_bits = index.blocks.bits(entry_parent);
    let name_bits = index.names.bits(entry.name as usize);
    let path_limit = index.blocks.text_len(entry_parent) as usize
        + 1
        + index.names.byte_len(entry.name)
        + path_edits;
    if gates.needle_len > path_limit || !matcher.possible(dir_bits | name_bits, path_edits) {
        return score;
    }
    let reach = parents.parent_reach(matcher, index, entry_parent);
    if path_edits == 0
        && (!bits::possible(matcher.suffix_bits[reach], name_bits, 0)
            || matcher.reach(index.names.get(entry.name), reach) != gates.needle_len)
    {
        return score;
    }
    let exact_prefix = reach >= matcher.prefix;
    let typo_prefix =
        !exact_prefix && path_edits > 0 && parents.parent_typo(matcher, index, entry_parent);
    if !exact_prefix && !typo_prefix {
        return score;
    }
    if exact_prefix
        && (path_edits == 0
            || matcher.reach(index.names.get(entry.name), reach) == gates.needle_len)
    {
        if matcher.extension_query() && score.is_none_or(|score| score < NAME - HIT_SPAN) {
            let typo = score.filter(|&score| score > SHADOW_TYPO);
            return Some(typo.map_or(LOOSE, |score| score - LOOSE_FALLBACK_PENALTY));
        }
        if matcher.defer {
            return Some(gates.pending);
        }
        let parent = parents.parent_state(matcher, index, entry_parent);
        let state = temps
            .row_state
            .get_or_insert_with(|| State::new(matcher.needle.len()));
        state.copy_from(parent);
        matcher.advance(state, index.names.get(entry.name), &mut temps.letters, true);
        score = score.max(state.score(gates.tier));
    }
    if path_edits > 0 && !score.is_some_and(|score| score >= ALIGNED - HIT_SPAN) {
        temps.path_letters.clear();
        temps
            .path_letters
            .extend_from_slice(parents.parent_letters(index, entry_parent));
        fold(index.names.get(entry.name), &mut temps.letters);
        temps.path_letters.extend_from_slice(&temps.letters);
        score = score.max(
            matcher
                .distance(&temps.path_letters, &mut temps.edits)
                .map(|distance| TYPO - distance as i32 * TYPO_EDIT),
        );
    }
    score
}

pub(crate) fn resolve_head(
    matcher: &Matcher,
    index: &Index,
    scratch: &mut QueryScratch,
    head: &mut Vec<(i32, u32)>,
    window: usize,
) -> Vec<(i32, u32)> {
    let mut kept = std::mem::take(head);
    let mut paths = Vec::with_capacity(kept.iter().filter(|hit| hit.0 == PENDING_PATH).count());
    kept.retain(|hit| {
        if hit.0 == PENDING_PATH {
            paths.push(*hit);
            false
        } else {
            true
        }
    });
    resolve(matcher, index, scratch, &mut kept);
    let floor = if paths.is_empty() {
        None
    } else {
        window_floor(&kept, window)
    };
    let (mut admitted, mut low) = match floor {
        None => (paths, Vec::new()),
        Some(floor) if paths.len() < PARALLEL_ROWS_AT => {
            let mut letters = std::mem::take(&mut scratch.letters);
            let split = paths.into_iter().partition(|hit| {
                path_bound(matcher, index, &mut *scratch, &mut letters, hit.1, floor) >= floor
            });
            scratch.letters = letters;
            split
        }
        Some(floor) => {
            let threads = scratch.threads(paths.len());
            scratch.partition_parallel(paths, threads, |cache, temps, row| {
                path_bound(matcher, index, cache, &mut temps.letters, row, floor) >= floor
            })
        }
    };
    resolve(matcher, index, scratch, &mut admitted);
    kept.append(&mut admitted);
    if let Some(floor) = window_floor(&kept, window) {
        low.reserve(kept.iter().filter(|hit| hit.0 < floor).count());
        kept.retain(|hit| {
            if hit.0 >= floor {
                true
            } else {
                low.push(*hit);
                false
            }
        });
    }
    *head = kept;
    low
}

fn window_floor(hits: &[(i32, u32)], window: usize) -> Option<i32> {
    if window == 0 || hits.len() < window {
        return None;
    }
    let mut raws: Vec<i32> = hits.iter().map(|hit| hit.0).collect();
    Some(*raws.select_nth_unstable_by(window - 1, |a, b| b.cmp(a)).1)
}

fn bound(parent: &State, len: usize, from: usize) -> i32 {
    let first = BOUNDARY_BONUS + BASENAME_BONUS;
    let later = RUN_BONUS + first;
    let hit = (from..len)
        .map(|at| parent.best()[at] + first + later * (len - 1 - at) as i32)
        .fold(parent.hit, i32::max);
    NAME + hit.clamp(-HIT_SPAN, HIT_SPAN)
}

fn lift_bound(parent: &State, len: usize, lift: i32) -> i32 {
    let first = BOUNDARY_BONUS + BASENAME_BONUS;
    let later = RUN_BONUS + first;
    let hit = (1..len)
        .map(|at| parent.best()[at] + lift.min(first + later * (len - 1 - at) as i32))
        .fold(parent.hit, i32::max);
    NAME + hit.clamp(-HIT_SPAN, HIT_SPAN)
}

fn path_bound<P: Parents>(
    matcher: &Matcher,
    index: &Index,
    parents: &mut P,
    letters: &mut Vec<Letter>,
    row: u32,
    floor: i32,
) -> i32 {
    let entry = index.rows[row as usize];
    let state = parents.parent_state(matcher, index, entry.parent());
    let len = matcher.needle.len();
    let name_bits = index.names.bits(entry.name as usize);
    let possible = (0..len)
        .find(|&at| bits::possible(matcher.suffix_bits[at], name_bits, 0))
        .unwrap_or(len);
    let rough = bound(state, len, possible);
    if rough < floor {
        return rough;
    }
    bound(
        state,
        len,
        held_suffix(matcher, index.names.get(entry.name), letters),
    )
}

fn held_suffix(matcher: &Matcher, name: &[u8], letters: &mut Vec<Letter>) -> usize {
    let mut from = matcher.needle.len();
    if name.is_ascii() {
        for &byte in name.iter().rev() {
            if from > 0 && byte.to_ascii_lowercase() as char == matcher.needle[from - 1] {
                from -= 1;
            }
        }
        return from;
    }
    fold(name, letters);
    for letter in letters.iter().rev() {
        if from > 0 && letter.lower == matcher.needle[from - 1] {
            from -= 1;
        }
    }
    from
}

pub(crate) fn resolve(
    matcher: &Matcher,
    index: &Index,
    scratch: &mut QueryScratch,
    hits: &mut [(i32, u32)],
) {
    let pending = hits.iter().filter(|hit| hit.0 < 0).count();
    let threads = scratch.threads(pending);
    let owned = scratch.lend_names();
    if threads == 1 {
        let mut temps = std::mem::take(&mut scratch.temps);
        for hit in hits.iter_mut().filter(|hit| hit.0 < 0) {
            resolve_row(matcher, index, &mut *scratch, &mut temps, &owned, hit);
        }
        scratch.temps = temps;
    } else {
        let owned_ref = &owned;
        scratch.resolve_parallel(hits, threads, pending, |cache, temps, hit| {
            resolve_row(matcher, index, cache, temps, owned_ref, hit)
        });
    }
    scratch.return_names(owned);
    scratch.end();
}

fn resolve_row<P: Parents>(
    matcher: &Matcher,
    index: &Index,
    parents: &mut P,
    temps: &mut RowTemps,
    owned: &OwnedNames,
    hit: &mut (i32, u32),
) {
    let entry = index.rows[hit.1 as usize];
    let entry_parent = entry.parent();
    let tier = if hit.0 == PENDING_ALIGNED {
        ALIGNED
    } else {
        NAME
    };
    let path = entry_parent != EMPTY;
    if path
        && matcher.needle.last() == Some(&'/')
        && let Some(score) = parents
            .parent_state(matcher, index, entry_parent)
            .score(tier)
    {
        hit.0 = score;
        return;
    }
    if let Some(own) = owned.get(entry.name).filter(|_| hit.0 == PENDING_NAME)
        && (!path
            || lift_bound(
                parents.parent_state(matcher, index, entry_parent),
                matcher.needle.len(),
                own.lift(),
            ) <= own.score())
    {
        hit.0 = own.score();
        return;
    }
    let state = temps
        .row_state
        .get_or_insert_with(|| State::new(matcher.needle.len()));
    if !path {
        state.resize(matcher.needle.len());
    } else {
        state.copy_from(parents.parent_state(matcher, index, entry_parent));
    }
    matcher.advance(state, index.names.get(entry.name), &mut temps.letters, true);
    let score = state.score(tier);
    hit.0 = score.unwrap_or(tier - HIT_SPAN);
}

#[derive(Clone)]
struct PathBytes<'a> {
    index: &'a Index,
    parent: u32,
    leaf: u32,
    remaining: usize,
    bytes: &'a [u8],
    at: usize,
}

impl<'a> PathBytes<'a> {
    fn part(index: &'a Index, mut parent: u32, levels: usize) -> &'a [u8] {
        for _ in 0..levels {
            parent = index.blocks.record(parent).1;
        }
        index.names.get(index.blocks.record(parent).0)
    }

    fn new(index: &'a Index, row: usize) -> Self {
        let row = index.rows[row];
        let row_parent = row.parent();
        let (mut parent, mut remaining) = (row_parent, 0);
        while parent != EMPTY {
            remaining += 1;
            parent = index.blocks.record(parent).1;
        }
        let bytes = if remaining == 0 {
            index.names.get(row.name)
        } else {
            Self::part(index, row_parent, remaining - 1)
        };
        Self {
            index,
            parent: row_parent,
            leaf: row.name,
            remaining,
            bytes,
            at: 0,
        }
    }
}

impl Iterator for PathBytes<'_> {
    type Item = u8;

    fn next(&mut self) -> Option<u8> {
        if let Some(&byte) = self.bytes.get(self.at) {
            self.at += 1;
            return Some(byte);
        }
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        self.bytes = if self.remaining == 0 {
            self.index.names.get(self.leaf)
        } else {
            Self::part(self.index, self.parent, self.remaining - 1)
        };
        self.at = 0;
        Some(b'/')
    }
}

fn digits<'a>(bytes: &mut Peekable<PathBytes<'a>>) -> (Peekable<PathBytes<'a>>, usize) {
    let mut significant = bytes.clone();
    let mut len = 0;
    while let Some(&b) = bytes.peek() {
        if !b.is_ascii_digit() {
            break;
        }
        if b != b'0' || len > 0 {
            if len == 0 {
                significant = bytes.clone();
            }
            len += 1;
        } else {
            significant = bytes.clone();
        }
        bytes.next();
    }
    (significant, len.max(1))
}

fn natural(a: PathBytes<'_>, b: PathBytes<'_>) -> CmpOrdering {
    let (mut a, mut b) = (a.peekable(), b.peekable());
    loop {
        match (a.peek().copied(), b.peek().copied()) {
            (Some(left), Some(right)) => {
                if left.is_ascii_digit() && right.is_ascii_digit() {
                    let (left, left_len) = digits(&mut a);
                    let (right, right_len) = digits(&mut b);
                    let order = left_len
                        .cmp(&right_len)
                        .then_with(|| left.take(left_len).cmp(right.take(right_len)));
                    if order != CmpOrdering::Equal {
                        return order;
                    }
                } else {
                    let order = left.to_ascii_lowercase().cmp(&right.to_ascii_lowercase());
                    if order != CmpOrdering::Equal {
                        return order;
                    }
                    a.next();
                    b.next();
                }
            }
            (None, None) => return CmpOrdering::Equal,
            (None, Some(_)) => return CmpOrdering::Less,
            (Some(_), None) => return CmpOrdering::Greater,
        }
    }
}

fn natural_slice(a: &[u8], b: &[u8]) -> CmpOrdering {
    let (mut ia, mut ib) = (0, 0);
    while ia < a.len() && ib < b.len() {
        if a[ia].is_ascii_digit() && b[ib].is_ascii_digit() {
            let (sa, sb) = (ia, ib);
            while ia < a.len() && a[ia].is_ascii_digit() {
                ia += 1;
            }
            while ib < b.len() && b[ib].is_ascii_digit() {
                ib += 1;
            }
            let na = trim_zeros(&a[sa..ia]);
            let nb = trim_zeros(&b[sb..ib]);
            let order = na.len().cmp(&nb.len()).then_with(|| na.cmp(nb));
            if order != CmpOrdering::Equal {
                return order;
            }
        } else {
            let order = a[ia].to_ascii_lowercase().cmp(&b[ib].to_ascii_lowercase());
            if order != CmpOrdering::Equal {
                return order;
            }
            ia += 1;
            ib += 1;
        }
    }
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

fn trim_zeros(digits: &[u8]) -> &[u8] {
    let first = digits
        .iter()
        .position(|&b| b != b'0')
        .unwrap_or(digits.len().saturating_sub(1));
    &digits[first..]
}

fn path_order(index: &Index, a: usize, b: usize) -> CmpOrdering {
    if a == b {
        return CmpOrdering::Equal;
    }
    let (left, right) = (index.rows[a], index.rows[b]);
    if left.parent() == right.parent() {
        return natural_slice(index.names.get(left.name), index.names.get(right.name));
    }
    let (a, b) = (PathBytes::new(index, a), PathBytes::new(index, b));
    natural(a.clone(), b.clone()).then_with(|| a.cmp(b))
}

pub(crate) fn rank_cmp(index: &Index, a: &(i32, u32), b: &(i32, u32)) -> CmpOrdering {
    b.0.cmp(&a.0)
        .then_with(|| {
            index
                .path_len(a.1 as usize)
                .cmp(&index.path_len(b.1 as usize))
        })
        .then_with(|| path_order(index, a.1 as usize, b.1 as usize))
}

type Directories = HashMap<(u32, u32), u32, Seeded>;
type ParentGroups = HashMap<u32, (u32, Vec<(i32, u32, usize)>), Seeded>;

#[derive(Default)]
pub(crate) struct RankOrder {
    slots: Vec<u32>,
    entries: Vec<(i32, u32)>,
}

impl RankOrder {
    pub(crate) fn new(index: &Index, hits: &[(i32, u32)], slash: bool) -> Self {
        if !slash {
            return Self::default();
        }
        let mut directories = Directories::default();
        let mut entries: Vec<(i32, u32)> = Vec::new();
        let mut orders: Vec<usize> = Vec::new();
        for &(score, row) in hits.iter().filter(|hit| index.is_dir(hit.1 as usize)) {
            let entry = index.rows[row as usize];
            let key = (entry.parent(), entry.name);
            if let Some(&slot) = directories.get(&key) {
                entries[slot as usize] = (score, row);
            } else {
                directories.insert(key, entries.len() as u32);
                entries.push((score, row));
                orders.push(usize::MAX);
            }
        }
        if entries.is_empty() {
            return Self::default();
        }
        let mut scores: Vec<i32> = entries.iter().map(|entry| entry.0).collect();
        scores.sort_unstable();
        scores.dedup();
        let mut block_node: HashMap<u32, u32, Seeded> = HashMap::default();
        let mut nodes: Vec<(u32, u32)> = Vec::new();
        let mut parents: ParentGroups = HashMap::default();
        for (order, &(score, row)) in hits
            .iter()
            .enumerate()
            .filter(|(_, hit)| !index.is_dir(hit.1 as usize))
        {
            if scores.binary_search(&score).is_err() {
                continue;
            }
            let parent = index.rows[row as usize].parent();
            if parent == EMPTY {
                continue;
            }
            let head = match block_node.get(&parent) {
                Some(&node) => node,
                None => {
                    let mut chain = Vec::new();
                    let mut at = parent;
                    let base = loop {
                        if at == EMPTY {
                            break EMPTY;
                        }
                        if let Some(&node) = block_node.get(&at) {
                            break node;
                        }
                        let (name, above) = index.blocks.record(at);
                        let slot = directories.get(&(above, name)).copied().unwrap_or(EMPTY);
                        chain.push((at, slot));
                        at = above;
                    };
                    let mut head = base;
                    for (block, slot) in chain.into_iter().rev() {
                        if slot != EMPTY {
                            nodes.push((slot, head));
                            head = nodes.len() as u32 - 1;
                        }
                        block_node.insert(block, head);
                    }
                    head
                }
            };
            if head == EMPTY {
                continue;
            }
            let groups = &mut parents
                .entry(parent)
                .or_insert_with(|| (head, Vec::new()))
                .1;
            if let Some(group) = groups.iter_mut().find(|group| group.0 == score) {
                if rank_cmp(index, &(score, group.1), &(score, row)).is_lt() {
                    group.1 = row;
                    group.2 = order;
                }
            } else {
                groups.push((score, row, order));
            }
        }
        for (_, (head, groups)) in parents {
            for &(score, row, order) in &groups {
                let mut last = EMPTY;
                let mut last_order = 0;
                let mut last_less = false;
                let mut node = head;
                while node != EMPTY {
                    let (slot, above) = nodes[node as usize];
                    let entry = &mut entries[slot as usize];
                    if entry.0 == score {
                        let anchor = entry.1;
                        if anchor != row {
                            let anchor_order = orders[slot as usize];
                            let less = if anchor == last && anchor_order == last_order {
                                last_less
                            } else if index.is_dir(anchor as usize) {
                                last = anchor;
                                last_order = anchor_order;
                                last_less = true;
                                true
                            } else {
                                let cmp = rank_cmp(index, &(score, anchor), &(score, row));
                                let less = cmp.is_lt() || (cmp.is_eq() && anchor_order > order);
                                last = anchor;
                                last_order = anchor_order;
                                last_less = less;
                                less
                            };
                            if less {
                                entry.1 = row;
                                orders[slot as usize] = order;
                            }
                        }
                    }
                    node = above;
                }
            }
        }
        if !entries.iter().any(|&(_, row)| !index.is_dir(row as usize)) {
            return Self::default();
        }
        let mut slots = vec![EMPTY; index.len()];
        for &(_, row) in hits.iter().filter(|hit| index.is_dir(hit.1 as usize)) {
            let entry = index.rows[row as usize];
            if let Some(&slot) = directories.get(&(entry.parent(), entry.name)) {
                let &(_, anchor) = &entries[slot as usize];
                if !index.is_dir(anchor as usize)
                    && let Some(at) = slots.get_mut(row as usize)
                {
                    *at = slot;
                }
            }
        }
        Self { slots, entries }
    }

    fn anchor(&self, hit: &(i32, u32)) -> u32 {
        if self.slots.is_empty() {
            return hit.1;
        }
        let Some(&slot) = self.slots.get(hit.1 as usize) else {
            return hit.1;
        };
        if slot == EMPTY {
            return hit.1;
        }
        let (score, row) = self.entries[slot as usize];
        if score == hit.0 { row } else { hit.1 }
    }

    pub(crate) fn key(&self, index: &Index, hit: &(i32, u32)) -> (Reverse<i32>, usize) {
        (Reverse(hit.0), index.path_len(self.anchor(hit) as usize))
    }

    pub(crate) fn cmp(&self, index: &Index, a: &(i32, u32), b: &(i32, u32)) -> CmpOrdering {
        if self.slots.is_empty() {
            return rank_cmp(index, a, b);
        }
        let (left, right) = (self.anchor(a), self.anchor(b));
        rank_cmp(index, &(a.0, left), &(b.0, right))
            .then_with(|| (left != a.1).cmp(&(right != b.1)))
            .then_with(|| rank_cmp(index, a, b))
    }
}

pub(crate) fn select_head<F, C>(
    hits: &mut Vec<(i32, u32)>,
    window: usize,
    len: F,
    cmp: C,
) -> Vec<(i32, u32)>
where
    F: Fn(&(i32, u32)) -> usize + Sync,
    C: Fn(&(i32, u32), &(i32, u32)) -> CmpOrdering,
{
    if window > 0 && window < hits.len() {
        let last = hits
            .select_nth_unstable_by(window - 1, |a, b| b.0.cmp(&a.0))
            .1
            .0;
        let above = to_front(&mut hits[..window], |hit| hit.0 > last);
        let tied = window + to_front(&mut hits[window..], |hit| hit.0 == last);
        if tied > window {
            cut_tied(&mut hits[above..tied], window - above, last, &len, &cmp);
        }
    }
    let rest = split_rest(hits, window);
    hits.sort_by(&cmp);
    rest
}

fn cut_tied<F, C>(rows: &mut [(i32, u32)], need: usize, score: i32, len: &F, cmp: &C)
where
    F: Fn(&(i32, u32)) -> usize + Sync,
    C: Fn(&(i32, u32), &(i32, u32)) -> CmpOrdering,
{
    let counts = count_lengths(rows, len);
    let (mut cut, mut shorter) = (0, 0);
    while cut < CUT_LENGTHS && shorter + counts[cut] < need {
        shorter += counts[cut];
        cut += 1;
    }
    let cut = cut as i32;
    let front = to_front(rows, |hit| hit.0 < cut);
    let at_cut = front + to_front(&mut rows[front..], |hit| hit.0 == cut);
    for hit in rows.iter_mut() {
        hit.0 = score;
    }
    if at_cut > need && need > front {
        rows[front..at_cut].select_nth_unstable_by(need - front - 1, cmp);
    }
}

fn cut_threads(rows: usize) -> usize {
    if rows < PARALLEL_CUT_AT {
        return 1;
    }
    std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, pool::MAX_WORKERS)
}

fn count_lengths<F: Fn(&(i32, u32)) -> usize + Sync>(
    rows: &mut [(i32, u32)],
    len: &F,
) -> [usize; CUT_LENGTHS + 1] {
    let count = |slice: &mut [(i32, u32)]| {
        let mut counts = [0usize; CUT_LENGTHS + 1];
        for hit in slice.iter_mut() {
            let length = len(hit).min(CUT_LENGTHS);
            hit.0 = length as i32;
            counts[length] += 1;
        }
        counts
    };
    let threads = cut_threads(rows.len());
    if threads == 1 {
        return count(rows);
    }
    let chunk = rows.len().div_ceil(threads);
    let parts: Vec<[usize; CUT_LENGTHS + 1]> =
        pool::install(|| rows.par_chunks_mut(chunk).map(count).collect());
    parts
        .into_iter()
        .fold([0usize; CUT_LENGTHS + 1], |mut all, part| {
            for (sum, c) in all.iter_mut().zip(part) {
                *sum += c;
            }
            all
        })
}

fn split_rest(hits: &mut Vec<(i32, u32)>, window: usize) -> Vec<(i32, u32)> {
    let window = window.min(hits.len());
    let kept = hits.len() - window;
    if kept <= window {
        return hits.split_off(window);
    }
    for at in 0..window {
        hits.swap(at, kept + at);
    }
    let head = hits.split_off(kept);
    std::mem::replace(hits, head)
}

fn to_front(rows: &mut [(i32, u32)], keep: impl Fn(&(i32, u32)) -> bool) -> usize {
    let mut kept = 0;
    for at in 0..rows.len() {
        if keep(&rows[at]) {
            rows.swap(kept, at);
            kept += 1;
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    type Anchors = HashMap<(u32, u32), (i32, u32), Seeded>;

    struct Legacy {
        anchors: Option<Anchors>,
    }

    impl Legacy {
        fn new(index: &Index, hits: &[(i32, u32)], slash: bool) -> Self {
            if !slash {
                return Self { anchors: None };
            }
            let mut directories: Anchors = HashMap::default();
            for &(score, row) in hits.iter().filter(|hit| index.is_dir(hit.1 as usize)) {
                let entry = index.rows[row as usize];
                directories.insert((entry.parent(), entry.name), (score, row));
            }
            if directories.is_empty() {
                return Self { anchors: None };
            }
            for &(score, row) in hits.iter().filter(|hit| !index.is_dir(hit.1 as usize)) {
                let mut parent = index.rows[row as usize].parent();
                while parent != EMPTY {
                    let (name, above) = index.blocks.record(parent);
                    if let Some((directory_score, anchor)) = directories.get_mut(&(above, name))
                        && *directory_score == score
                        && rank_cmp(index, &(score, *anchor), &(score, row)).is_lt()
                    {
                        *anchor = row;
                    }
                    parent = above;
                }
            }
            directories.retain(|_, (_, row)| !index.is_dir(*row as usize));
            Self {
                anchors: (!directories.is_empty()).then_some(directories),
            }
        }

        fn anchor(&self, index: &Index, hit: &(i32, u32)) -> u32 {
            if !index.is_dir(hit.1 as usize) {
                return hit.1;
            }
            let entry = index.rows[hit.1 as usize];
            self.anchors
                .as_ref()
                .and_then(|directories| directories.get(&(entry.parent(), entry.name)))
                .filter(|(score, _)| *score == hit.0)
                .map_or(hit.1, |(_, row)| *row)
        }

        fn key(&self, index: &Index, hit: &(i32, u32)) -> (Reverse<i32>, usize) {
            (
                Reverse(hit.0),
                index.path_len(self.anchor(index, hit) as usize),
            )
        }

        fn cmp(&self, index: &Index, a: &(i32, u32), b: &(i32, u32)) -> CmpOrdering {
            if self.anchors.is_none() {
                return rank_cmp(index, a, b);
            }
            let (left, right) = (self.anchor(index, a), self.anchor(index, b));
            rank_cmp(index, &(a.0, left), &(b.0, right))
                .then_with(|| (left != a.1).cmp(&(right != b.1)))
                .then_with(|| rank_cmp(index, a, b))
        }
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn pick(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    fn assert_parity(index: &Index, hits: &[(i32, u32)], slash: bool) {
        let legacy = Legacy::new(index, hits, slash);
        let order = RankOrder::new(index, hits, slash);
        for hit in hits {
            assert_eq!(order.key(index, hit), legacy.key(index, hit));
        }
        for a in hits {
            for b in hits {
                assert_eq!(order.cmp(index, a, b), legacy.cmp(index, a, b));
            }
        }
        let mut legacy_sorted = hits.to_vec();
        legacy_sorted.sort_by(|a, b| legacy.cmp(index, a, b));
        let mut new_sorted = hits.to_vec();
        new_sorted.sort_by(|a, b| order.cmp(index, a, b));
        assert_eq!(new_sorted, legacy_sorted);
    }

    #[test]
    fn rank_order_matches_legacy_across_deep_random_trees_with_ties_and_slashes() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let score_pool = [-3, -1, 0, 1, 2, 7];
        for case in 0..96 {
            let mut index = Index::new();
            let depth = if case % 4 == 0 {
                30 + rng.pick(4)
            } else {
                1 + rng.pick(30)
            };
            let root = String::from("root");
            if rng.pick(8) != 0 {
                assert!(index.push_path(root.as_bytes(), true));
            }
            let mut dirs = vec![root.clone()];
            let mut current = root;
            for level in 0..depth {
                let name = match rng.pick(5) {
                    0 => format!("level_{level}"),
                    1 => format!("Level_{}", level),
                    2 => format!("lvl{level}"),
                    3 => format!("nivé_{level}"),
                    _ => format!("actor_{}", level % 7),
                };
                current.push('/');
                current.push_str(&name);
                if rng.pick(7) != 0 {
                    assert!(index.push_path(current.as_bytes(), true));
                }
                if rng.pick(13) == 0 {
                    assert!(index.push_path(current.as_bytes(), true));
                }
                dirs.push(current.clone());
            }
            let side = 2 + rng.pick(14);
            for side_at in 0..side {
                let base = &dirs[rng.pick(dirs.len())];
                let path = format!("{base}/side_{side_at}_{}", rng.pick(50));
                if rng.pick(5) != 0 {
                    assert!(index.push_path(path.as_bytes(), true));
                }
                dirs.push(path);
            }
            let file_count = 24 + rng.pick(90);
            for i in 0..file_count {
                let base = &dirs[rng.pick(dirs.len())];
                let name = match rng.pick(9) {
                    0 => format!("file_{i}.txt"),
                    1 => format!("File_{}.TXT", i % 17),
                    2 => format!("item{i}.rs"),
                    3 => format!("item_{}.rs", i % 11),
                    4 => format!("café_{i}.md"),
                    5 => String::from("a"),
                    6 => String::from("A"),
                    7 => format!("a{i}b"),
                    _ => format!("data_{}.bin", i % 5),
                };
                let rel = if rng.pick(6) == 0 {
                    format!("{base}/virtual_{}/{name}", i % 4)
                } else {
                    format!("{base}/{name}")
                };
                assert!(index.push_path(rel.as_bytes(), rng.pick(24) == 0));
            }
            index.finish();
            let len = index.len();
            let mut hits = Vec::new();
            if case % 4 == 0 {
                for row in 0..len as u32 {
                    hits.push((0, row));
                }
            } else {
                let count = 1 + rng.pick(len.min(72));
                for _ in 0..count {
                    let row = rng.pick(len) as u32;
                    let score = if case % 5 == 0 {
                        7
                    } else {
                        score_pool[rng.pick(score_pool.len())]
                    };
                    hits.push((score, row));
                }
                if case % 3 == 1 {
                    hits.sort_by_key(|hit| hit.1);
                } else if case % 3 == 2 {
                    hits.reverse();
                }
            }
            assert_parity(&index, &hits, true);
            if case % 8 == 0 {
                assert_parity(&index, &hits, false);
            }
        }
    }

    #[test]
    fn rank_order_matches_legacy_on_empty_and_dir_only_hits() {
        let mut index = Index::new();
        assert!(index.push_path(b"root/alpha/one.txt", false));
        assert!(index.push_path(b"root/alpha", true));
        assert!(index.push_path(b"root/beta/two.txt", false));
        assert!(index.push_path(b"root/beta", true));
        index.finish();
        let empty: [(i32, u32); 0] = [];
        assert_parity(&index, &empty, true);
        assert_parity(&index, &[(5, 0)], true);
        assert_parity(&index, &[(5, 1), (5, 3)], true);
        assert_parity(&index, &[(5, 0), (5, 1), (5, 2), (5, 3)], true);
        assert_parity(&index, &[(5, 0), (5, 1), (4, 2), (4, 3)], true);
        assert_parity(&index, &[(5, 0), (5, 1), (5, 2), (5, 3)], false);
    }
}
