use std::ops::Range;

use super::bits;
use super::index::{Index, Scratch};
use super::pool;
use super::row::Row;
use super::score::Rows;
use super::typo;

pub(crate) const EXACT: i32 = 5_000_000;
pub(crate) const PREFIX: i32 = 4_000_000;
pub(crate) const WORD: i32 = 3_500_000;
pub(crate) const ALIGNED: i32 = 3_000_000;
pub(crate) const NAME: i32 = 2_000_000;
pub(crate) const TYPO: i32 = 1_000_000;
pub(crate) const LOOSE: i32 = 500_000;
pub(crate) const TYPO_EDIT: i32 = 1000;
pub(crate) const MAX_EDITS: usize = 2;
pub(crate) const LOOSE_FALLBACK_PENALTY: i32 = 1;
pub(crate) const SHADOW_TYPO: i32 = TYPO - typo::SHADOW as i32 * TYPO_EDIT;
pub(crate) const HIT_SPAN: i32 = 100_000;
pub(crate) const PENDING_ALIGNED: i32 = -3;
pub(crate) const PENDING_NAME: i32 = -2;
pub(crate) const PENDING_PATH: i32 = -1;
pub(crate) const RUN_BONUS: i32 = 8;
pub(crate) const BOUNDARY_BONUS: i32 = 6;
pub(crate) const BASENAME_BONUS: i32 = 4;

const TWO_EDITS_MIN_LEN: usize = 8;
const ONE_EDIT_MIN_LEN: usize = 4;
const ONE_EDIT: usize = 1;
const DEAD: i32 = i32::MIN / 4;
const NONE: i32 = i32::MIN / 4;
const MASK_BITS: usize = u64::BITS as usize;

const START_BONUS: i32 = 16;
const WORD_GAP_CAP: usize = 7;
const SHORT_NAME_FLOOR: usize = 16;
const SHORT_NAME_SLACK: usize = 3;
const COMPLETION_LENGTH_STEP: usize = 4;
const COMPACT_RANGE: usize = 64;
const ACRONYM_BOUNDARY_WEIGHT: i32 = 3;
const ACRONYM_MIN_LENGTH: usize = 3;
const STEM_SPAN_DIVISOR: usize = 3;
const STEM_SPAN_FLOOR: usize = 2;

const TOKEN_AND: i32 = 3_250_000;
const TOKEN_LITERAL: i32 = 3_400_000;
const TOKEN_STEM: i32 = 640;
const TOKEN_STEM_END: i32 = 550;
const TOKEN_PREFIX: i32 = 480;
const TOKEN_BOUNDARY: i32 = 320;
const TOKEN_SUBSTRING: i32 = 160;
const TOKEN_CONTEXT_STEM_BONUS: i32 = 96;
const TOKEN_PRIMARY_LEAF_WEIGHT: i32 = 4;
const TOKEN_COMPLETION_LENGTH_CAP: usize = 128;
const TOKEN_WEAK_LEAF_WEIGHT: i32 = 2;
const TOKEN_DIRECTORY_PENALTY: i32 = 768;

#[derive(Clone, Copy)]
pub(crate) struct Letter {
    pub lower: char,
    pub boundary: bool,
}

pub(crate) trait Text: Copy {
    fn len(self) -> usize;
    fn lower(self, at: usize) -> char;
    fn boundary(self, at: usize) -> bool;
    fn alphabetic(self, at: usize) -> bool {
        self.lower(at).is_alphabetic()
    }
}

impl Text for &[Letter] {
    fn len(self) -> usize {
        self.len()
    }

    fn lower(self, at: usize) -> char {
        self[at].lower
    }

    fn boundary(self, at: usize) -> bool {
        self[at].boundary
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Ascii<'a>(pub &'a [u8]);

impl Text for Ascii<'_> {
    fn len(self) -> usize {
        self.0.len()
    }

    fn lower(self, at: usize) -> char {
        self.0[at].to_ascii_lowercase() as char
    }

    fn boundary(self, at: usize) -> bool {
        at == 0
            || separator(self.0[at - 1] as char)
            || (self.0[at].is_ascii_uppercase() && !self.0[at - 1].is_ascii_uppercase())
    }

    fn alphabetic(self, at: usize) -> bool {
        self.0[at].is_ascii_alphabetic()
    }
}

pub(crate) fn separator(c: char) -> bool {
    matches!(c, '/' | '-' | '_' | '.' | ' ')
}

fn fold_char(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    let lower = c.to_lowercase().next().unwrap_or(c);
    match lower {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => 'c',
        'ď' | 'đ' => 'd',
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => 'e',
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => 'g',
        'ĥ' | 'ħ' => 'h',
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => 'i',
        'ĵ' => 'j',
        'ķ' => 'k',
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => 'l',
        'ñ' | 'ń' | 'ņ' | 'ň' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => 'o',
        'ŕ' | 'ŗ' | 'ř' => 'r',
        'ś' | 'ŝ' | 'ş' | 'š' | 'ß' => 's',
        'ţ' | 'ť' | 'ŧ' => 't',
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => 'u',
        'ŵ' => 'w',
        'ý' | 'ÿ' | 'ŷ' => 'y',
        'ź' | 'ż' | 'ž' => 'z',
        other => other,
    }
}

fn is_combining_mark(c: char) -> bool {
    matches!(c, '\u{0300}'..='\u{036F}')
}

pub(crate) fn fold(bytes: &[u8], into: &mut Vec<Letter>) {
    into.clear();
    if bytes.is_ascii() {
        let mut before: Option<u8> = None;
        into.extend(bytes.iter().map(|&c| {
            let boundary = before.is_none_or(|p| {
                separator(p as char) || (c.is_ascii_uppercase() && !p.is_ascii_uppercase())
            });
            before = Some(c);
            Letter {
                lower: c.to_ascii_lowercase() as char,
                boundary,
            }
        }));
        return;
    }
    let mut before: Option<char> = None;
    for c in String::from_utf8_lossy(bytes).chars() {
        if is_combining_mark(c) {
            continue;
        }
        let boundary =
            before.is_none_or(|p| separator(p) || (c.is_uppercase() && !p.is_uppercase()));
        into.push(Letter {
            lower: fold_char(c),
            boundary,
        });
        before = Some(c);
    }
}

pub(crate) fn subsequence_reach(needle: &[char], bytes: &[u8], mut at: usize) -> usize {
    if at == needle.len() {
        return at;
    }
    if bytes.is_ascii() {
        for &byte in bytes {
            if needle.get(at) == Some(&(byte.to_ascii_lowercase() as char)) {
                at += 1;
                if at == needle.len() {
                    break;
                }
            }
        }
    } else {
        for c in String::from_utf8_lossy(bytes).chars() {
            if is_combining_mark(c) {
                continue;
            }
            if needle.get(at) == Some(&fold_char(c)) {
                at += 1;
                if at == needle.len() {
                    break;
                }
            }
        }
    }
    at
}

fn acronym_len(len: usize) -> bool {
    len >= ACRONYM_MIN_LENGTH
}

fn gap_step(boundary: bool, word_age: &mut usize) -> i32 {
    if boundary {
        *word_age = 0;
    }
    *word_age += 1;
    i32::from(*word_age <= WORD_GAP_CAP)
}

fn span_limit(needle: &[char], budget: usize) -> Option<usize> {
    let dot = needle.iter().rposition(|&c| c == '.')?;
    (budget > 0
        && dot > 0
        && !needle.contains(&'/')
        && !needle[dot + 1..].is_empty()
        && needle[dot + 1..].iter().all(|c| c.is_ascii_alphabetic()))
    .then(|| needle.len() + (dot / STEM_SPAN_DIVISOR).max(STEM_SPAN_FLOOR))
}

fn abbreviation_split(query: &str) -> Option<usize> {
    let bytes = query.as_bytes();
    let split = bytes.len().checked_sub(2)?;
    (split >= 2
        && bytes[0].is_ascii_uppercase()
        && bytes[1..split].iter().all(u8::is_ascii_lowercase)
        && bytes[split].is_ascii_uppercase()
        && bytes[split + 1].is_ascii_lowercase())
    .then_some(split)
}

fn edit_budget(query: &str) -> usize {
    let count = query.chars().filter(|c| c.is_alphanumeric()).count();
    if query.chars().next().is_some_and(|c| !c.is_alphanumeric()) {
        0
    } else if count >= TWO_EDITS_MIN_LEN {
        MAX_EDITS
    } else if count >= ONE_EDIT_MIN_LEN {
        ONE_EDIT
    } else {
        0
    }
}

#[derive(Clone)]
pub(crate) struct State {
    best: Vec<i32>,
    end: Vec<i32>,
    pub hit: i32,
}

impl State {
    pub(crate) fn new(len: usize) -> Self {
        let mut best = vec![DEAD; len + 1];
        best[0] = 0;
        Self {
            best,
            end: vec![DEAD; len + 1],
            hit: if len == 0 { 0 } else { DEAD },
        }
    }

    pub(crate) fn resize(&mut self, len: usize) {
        self.best.resize(len + 1, DEAD);
        self.end.resize(len + 1, DEAD);
        self.reset();
    }

    pub(crate) fn best(&self) -> &[i32] {
        &self.best
    }

    pub(crate) fn copy_from(&mut self, other: &Self) {
        self.best.clone_from(&other.best);
        self.end.clone_from(&other.end);
        self.hit = other.hit;
    }

    pub(crate) fn reset(&mut self) {
        self.best.fill(DEAD);
        self.best[0] = 0;
        self.end.fill(DEAD);
        self.hit = if self.best.len() == 1 { 0 } else { DEAD };
    }

    pub(crate) fn advance(&mut self, query: &[char], letters: &[Letter], basename: bool) {
        let acronym = basename && acronym_len(query.len());
        let mut word_age = 0;
        for (at, letter) in letters.iter().enumerate() {
            let decay = if acronym {
                gap_step(letter.boundary, &mut word_age)
            } else {
                1
            };
            for k in (1..=query.len()).rev() {
                let matched = if query[k - 1] == letter.lower {
                    self.best[k - 1].max(self.end[k - 1] + RUN_BONUS)
                        + i32::from(letter.boundary) * BOUNDARY_BONUS
                        + i32::from(basename) * BASENAME_BONUS
                        + i32::from(acronym && at == 0 && k == 1) * START_BONUS
                } else {
                    DEAD
                };
                self.best[k] = (self.best[k] - decay).max(matched);
                self.end[k] = matched;
            }
            self.hit = self.hit.max(self.end[query.len()]);
        }
    }

    fn advance_lanes(&mut self, lanes: &[u64; 256], len: usize, bytes: &[u8], basename: bool) {
        let mut last = usize::MAX;
        let acronym = basename && acronym_len(len);
        let (mut age, mut word_age) = (0, 0);
        for (at, &byte) in bytes.iter().enumerate() {
            let hits = lanes[byte as usize];
            if hits == 0 && !acronym {
                age += 1;
                continue;
            }
            let boundary = Text::boundary(Ascii(bytes), at);
            let step = if acronym {
                gap_step(boundary, &mut word_age)
            } else {
                1
            };
            if hits == 0 {
                age += step;
                continue;
            }
            let run = last.wrapping_add(1) == at;
            let bonus = i32::from(boundary) * BOUNDARY_BONUS + i32::from(basename) * BASENAME_BONUS;
            for k in (1..=len).rev() {
                if hits & (1 << k) == 0 {
                    self.end[k] = DEAD;
                    continue;
                }
                let before = if k == 1 {
                    self.best[0]
                } else {
                    (self.best[k - 1] - age).max(DEAD)
                };
                let end = if run { self.end[k - 1] } else { DEAD };
                let start = i32::from(acronym && at == 0 && k == 1) * START_BONUS;
                let matched = before.max(end + RUN_BONUS) + bonus + start;
                self.best[k] = self.best[k].max(matched + age + step);
                self.end[k] = matched;
            }
            self.hit = self.hit.max(self.end[len]);
            last = at;
            age += step;
        }
        for best in &mut self.best[1..=len] {
            *best = (*best - age).max(DEAD);
        }
        if last.wrapping_add(1) != bytes.len() {
            self.end[1..=len].fill(DEAD);
        }
    }

    pub(crate) fn score(&self, tier: i32) -> Option<i32> {
        (self.hit > DEAD / 2).then(|| tier + self.hit.clamp(-HIT_SPAN, HIT_SPAN))
    }
}

pub(crate) struct Bits {
    masks: [u64; MASK_BITS],
    prev: [i32; MASK_BITS],
    cur: [i32; MASK_BITS],
    lift_prev: [i32; MASK_BITS],
    lift_cur: [i32; MASK_BITS],
}

impl Bits {
    pub(crate) fn new() -> Self {
        Self {
            masks: [0; MASK_BITS],
            prev: [0; MASK_BITS],
            cur: [0; MASK_BITS],
            lift_prev: [0; MASK_BITS],
            lift_cur: [0; MASK_BITS],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Own {
    hit: i16,
    lift: i16,
}

impl Own {
    pub(crate) const NONE: Own = Own {
        hit: i16::MIN,
        lift: i16::MIN,
    };

    fn new(score: i32, lift: i32) -> Self {
        let hit = score - NAME;
        debug_assert!(
            hit.abs() < i32::from(i16::MAX) && (lift == NONE || lift.abs() < i32::from(i16::MAX))
        );
        Own {
            hit: hit as i16,
            lift: if lift == NONE { i16::MIN } else { lift as i16 },
        }
    }

    pub(crate) fn is_none(self) -> bool {
        self.hit == i16::MIN
    }

    pub(crate) fn score(self) -> i32 {
        NAME + i32::from(self.hit)
    }

    pub(crate) fn lift(self) -> i32 {
        if self.lift == i16::MIN {
            NONE
        } else {
            i32::from(self.lift)
        }
    }
}

#[derive(Clone)]
struct Token {
    needle: Vec<char>,
    suffix_bits: Vec<u64>,
}

impl Token {
    fn new(word: &str) -> Self {
        let needle: Vec<_> = word
            .chars()
            .filter(|&c| !is_combining_mark(c))
            .map(fold_char)
            .collect();
        let mut suffix_bits = vec![0; needle.len() + 1];
        for (at, &letter) in needle.iter().enumerate().rev() {
            suffix_bits[at] = suffix_bits[at + 1] | bits::char_mask(letter);
        }
        Self {
            needle,
            suffix_bits,
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Tokens {
    terms: Vec<Token>,
    bits: u64,
}

impl Tokens {
    pub(crate) fn new(query: &str) -> Self {
        let mut words = query.split_whitespace();
        let (Some(first), Some(second)) = (words.next(), words.next()) else {
            return Self::default();
        };
        let mut mask = 0;
        let terms = std::iter::once(first)
            .chain(std::iter::once(second))
            .chain(words)
            .map(|word| {
                let token = Token::new(word);
                mask |= token.suffix_bits[0];
                token
            })
            .collect();
        Self { terms, bits: mask }
    }

    pub(crate) fn active(&self) -> bool {
        !self.terms.is_empty()
    }

    pub(crate) fn score(
        &self,
        matcher: &Matcher,
        index: &Index,
        rows: Rows<'_>,
        threads: usize,
    ) -> Vec<(i32, u32)> {
        if threads == 1 {
            return self.score_rows(matcher, index, rows, 0..rows.len());
        }
        let chunk = rows.len().div_ceil(threads);
        let ranges: Vec<_> = (0..rows.len())
            .step_by(chunk)
            .map(|start| start..(start + chunk).min(rows.len()))
            .collect();
        pool::run_slice(&ranges, |range| {
            self.score_rows(matcher, index, rows, range.clone())
        })
        .into_iter()
        .flatten()
        .collect()
    }

    fn score_rows(
        &self,
        matcher: &Matcher,
        index: &Index,
        rows: Rows<'_>,
        chunk: Range<usize>,
    ) -> Vec<(i32, u32)> {
        let mut raw = Scratch::default();
        let mut path = Vec::new();
        let mut reach = vec![0; self.terms.len()];
        let mut parent = None;
        let mut parent_ok = true;
        let postings = index.postings.as_ref();
        let score = |(row, entry): (u32, &Row)| {
            let entry_parent = entry.parent();
            if parent != Some(entry_parent) {
                parent = Some(entry_parent);
                if entry_parent != super::names::EMPTY
                    && let Some(postings) = postings
                {
                    let dir_bits = index.blocks.bits(entry_parent);
                    let leaf_bits = postings.leaf_bits(entry_parent as usize);
                    parent_ok = bits::possible(self.bits, dir_bits | leaf_bits, 0);
                } else {
                    parent_ok = true;
                }
                if parent_ok {
                    index.blocks.ancestors(entry_parent, &mut raw.ancestors);
                    for (term, at) in self.terms.iter().zip(&mut reach) {
                        *at = 0;
                        for &name in raw.ancestors.iter().rev() {
                            *at = subsequence_reach(&term.needle, index.names.get(name), *at);
                            *at += usize::from(term.needle.get(*at) == Some(&'/'));
                        }
                    }
                }
            }
            if !parent_ok {
                return None;
            }
            let name_bits = index.names.bits(entry.name as usize);
            if !bits::possible(self.bits, name_bits | index.blocks.bits(entry_parent), 0) {
                return None;
            }
            let name = index.names.get(entry.name);
            if self.terms.iter().zip(&reach).any(|(term, &at)| {
                !bits::possible(term.suffix_bits[at], name_bits, 0)
                    || subsequence_reach(&term.needle, name, at) != term.needle.len()
            }) {
                return None;
            }
            fold(index.raw_into(row as usize, &mut raw), &mut path);
            let base = path
                .iter()
                .rposition(|c| c.lower == '/')
                .map_or(0, |at| at + 1);
            self.rank(matcher, &path, base, index.is_dir(row as usize))
                .map(|score| (score, row))
        };
        match rows {
            Rows::All(_) => {
                let ids = chunk.start as u32..chunk.end as u32;
                ids.zip(&index.rows[chunk]).filter_map(score).collect()
            }
            Rows::Subset(subset) => subset[chunk]
                .iter()
                .map(|&row| (row, &index.rows[row as usize]))
                .filter_map(score)
                .collect(),
        }
    }

    fn rank(&self, matcher: &Matcher, path: &[Letter], base: usize, dir: bool) -> Option<i32> {
        let (parents, name) = path.split_at(base);
        if let Some(score) = matcher.literal_name(name) {
            return Some(score);
        }
        let literal_name = match_text(name, &matcher.needle);
        if literal_name >= TOKEN_SUBSTRING || match_text(path, &matcher.needle) >= TOKEN_SUBSTRING {
            return Some(TOKEN_LITERAL + literal_name);
        }
        let mut earlier = 0;
        let (last, first) = self.terms.split_last()?;
        for term in first {
            let context = match_text(parents, &term.needle);
            let leaf = match_text(name, &term.needle);
            earlier +=
                context.max(leaf) + i32::from(context == TOKEN_STEM) * TOKEN_CONTEXT_STEM_BONUS;
        }
        let last = &last.needle;
        let leaf = match_text(name, last);
        let primary_parent = parents
            .get(..parents.len().saturating_sub(1))
            .and_then(|parents| parents.rsplit(|c| c.lower == '/').next())
            .map_or(0, |part| match_text(part, last));
        let score = if !dir && leaf < TOKEN_SUBSTRING && primary_parent == TOKEN_STEM {
            TOKEN_PRIMARY_LEAF_WEIGHT * TOKEN_STEM
        } else if leaf >= TOKEN_SUBSTRING {
            TOKEN_PRIMARY_LEAF_WEIGHT * leaf
                + TOKEN_COMPLETION_LENGTH_CAP.saturating_sub(name.len()) as i32
        } else {
            let context = match_text(parents, last);
            context.max(leaf * TOKEN_WEAK_LEAF_WEIGHT)
        };
        let context = earlier / first.len().max(1) as i32;
        let directory = if dir { TOKEN_DIRECTORY_PENALTY } else { 0 };
        Some(TOKEN_AND + score + context - directory)
    }
}

fn match_text(text: &[Letter], query: &[char]) -> i32 {
    let mut strongest = 0;
    for (at, window) in text.windows(query.len()).enumerate() {
        if !window.iter().zip(query).all(|(a, b)| a.lower == *b) {
            continue;
        }
        let starts = at == 0 || text[at - 1].lower == '/';
        let suffix = text.get(at + query.len()).map(|c| c.lower);
        if starts && matches!(suffix, None | Some('.' | '/')) {
            return TOKEN_STEM;
        }
        strongest = strongest.max(if matches!(suffix, None | Some('.' | '/')) {
            TOKEN_STEM_END
        } else if starts {
            TOKEN_PREFIX
        } else if window[0].boundary {
            TOKEN_BOUNDARY
        } else {
            TOKEN_SUBSTRING
        });
    }
    strongest
}

#[derive(Clone)]
pub struct Matcher {
    pub(crate) needle: Vec<char>,
    ascii: Option<Vec<u8>>,
    pub(crate) bits: u64,
    pub(crate) parent_bits: u64,
    pub(crate) suffix_bits: Vec<u64>,
    pub(crate) budget: usize,
    pub(crate) unknown: bits::Unknown,
    span: Option<usize>,
    abbreviation: Option<usize>,
    pub(crate) tokens: Tokens,
    typo: typo::Plan,
    pub(crate) prefix: usize,
    parent_typo: typo::Plan,
    pub(crate) defer: bool,
    lanes: Option<Box<[u64; 256]>>,
}

impl Matcher {
    pub fn new(query: &str) -> Self {
        let tokens = Tokens::new(query);
        let trimmed = query.trim();
        let query = if tokens.active() || trimmed.is_empty() {
            query
        } else {
            trimmed
        };
        let needle: Vec<char> = query
            .chars()
            .filter(|&c| !is_combining_mark(c))
            .map(fold_char)
            .collect();
        let budget = if tokens.active() {
            0
        } else {
            edit_budget(query)
        };
        let span = span_limit(&needle, budget);
        let abbreviation = abbreviation_split(query);
        let typo = typo::Plan::new(&needle);
        let prefix = needle
            .iter()
            .rposition(|&c| c == '/')
            .map_or(0, |at| at + 1);
        let parent_typo = typo::Plan::new(&needle[..prefix]);
        let ascii = needle
            .iter()
            .all(char::is_ascii)
            .then(|| needle.iter().map(|&c| c as u8).collect());
        let (bits_mask, parent_bits, suffix_bits, unknown) =
            bits::analyze(&needle, prefix, typo::editable);
        let lanes = (needle.len() < u64::BITS as usize).then(|| {
            let mut lanes = Box::new([0u64; 256]);
            for byte in 0..=u8::MAX {
                for (at, &c) in needle.iter().enumerate() {
                    if byte.is_ascii() && byte.to_ascii_lowercase() as char == c {
                        lanes[byte as usize] |= 1 << (at + 1);
                    }
                }
            }
            lanes
        });
        Self {
            needle,
            ascii,
            bits: bits_mask,
            parent_bits,
            suffix_bits,
            budget,
            unknown,
            span,
            abbreviation,
            tokens,
            typo,
            prefix,
            parent_typo,
            defer: false,
            lanes,
        }
    }

    pub fn deferred(query: &str) -> Self {
        Self {
            defer: true,
            ..Self::new(query)
        }
    }

    pub(crate) fn strict(&self) -> Self {
        Self {
            budget: 0,
            ..self.clone()
        }
    }

    pub(crate) fn can_narrow(before: &str, now: &str) -> bool {
        if !now.starts_with(before) || now.chars().any(char::is_whitespace) {
            return false;
        }
        let budget = edit_budget(before);
        budget == edit_budget(now) && (budget == 0 || before.contains('/') || !now.contains('/'))
    }

    pub(crate) fn advance(
        &self,
        state: &mut State,
        bytes: &[u8],
        letters: &mut Vec<Letter>,
        basename: bool,
    ) {
        match self.lanes.as_deref().filter(|_| bytes.is_ascii()) {
            Some(lanes) => {
                state.advance_lanes(lanes, self.needle.len(), bytes, basename);
                if basename && let Some(score) = self.acronym_score(Ascii(bytes)) {
                    state.hit = state.hit.max(score);
                }
            }
            None => {
                fold(bytes, letters);
                state.advance(&self.needle, letters, basename);
                if basename && let Some(score) = self.acronym_score(letters.as_slice()) {
                    state.hit = state.hit.max(score);
                }
            }
        }
    }

    fn prefix_score(&self, text: impl Text) -> i32 {
        if text.len() == self.needle.len() {
            return EXACT;
        }
        self.compact(PREFIX, text.len())
    }

    fn compact(&self, tier: i32, len: usize) -> i32 {
        if self.needle.first() == Some(&'.') {
            return tier;
        }
        let short = SHORT_NAME_FLOOR.max(self.needle.len() + SHORT_NAME_SLACK);
        let penalty = len
            .saturating_sub(short)
            .div_ceil(COMPLETION_LENGTH_STEP)
            .min(COMPACT_RANGE);
        tier + (COMPACT_RANGE - penalty) as i32
    }

    fn acronym_score(&self, name: impl Text) -> Option<i32> {
        let split = self.abbreviation?;
        if name.len() <= self.needle.len()
            || !(0..split).all(|at| name.lower(at) == self.needle[at])
        {
            return None;
        }
        for start in split..name.len() - 1 {
            if !name.boundary(start) || name.lower(start) != self.needle[split] {
                continue;
            }
            let end = (start + 1..name.len())
                .find(|&at| name.boundary(at) || !name.alphabetic(at))
                .unwrap_or(name.len());
            let middle = start + (end - start).div_ceil(2);
            if (middle..end).any(|at| at > start && name.lower(at) == self.needle[split + 1]) {
                return Some(
                    START_BONUS
                        + ACRONYM_BOUNDARY_WEIGHT * BOUNDARY_BONUS
                        + self.needle.len() as i32 * BASENAME_BONUS
                        + (split - 1) as i32 * RUN_BONUS,
                );
            }
        }
        None
    }

    pub(crate) fn extension_query(&self) -> bool {
        self.span.is_some()
    }

    fn loose_score(&self, text: impl Text) -> Option<i32> {
        let span = self.span?;
        if text.len() <= span {
            return None;
        }
        for start in 0..=text.len() - self.needle.len() {
            if text.lower(start) != self.needle[0] {
                continue;
            }
            let mut at = 1;
            for pos in start + 1..text.len().min(start + span) {
                if text.lower(pos) == self.needle[at] {
                    at += 1;
                    if at == self.needle.len() {
                        return None;
                    }
                }
            }
        }
        Some(LOOSE)
    }

    pub(crate) fn literal_name(&self, letters: &[Letter]) -> Option<i32> {
        let prefix = |at: usize| {
            letters.get(at..at + self.needle.len()).is_some_and(|part| {
                part.iter()
                    .zip(&self.needle)
                    .all(|(letter, query)| letter.lower == *query)
            })
        };
        if prefix(0) {
            return Some(self.prefix_score(letters));
        }
        (1..letters.len())
            .any(|at| letters[at].boundary && prefix(at))
            .then(|| self.compact(WORD, letters.len()))
    }

    fn name(
        &self,
        letters: &[Letter],
        state: &mut State,
        edits: &mut typo::Scratch,
    ) -> Option<i32> {
        if self.needle.is_empty() {
            return Some(0);
        }
        if let Some(score) = self.literal_name(letters) {
            return Some(score);
        }
        let mut at = 0;
        for letter in letters {
            if self.needle.get(at) == Some(&letter.lower) {
                at += 1;
            }
        }
        if at == self.needle.len() {
            if let Some(score) = self.loose_score(letters) {
                return Some(score);
            }
            if self.defer {
                return Some(PENDING_NAME);
            }
            state.reset();
            state.advance(&self.needle, letters, true);
            if let Some(score) = self.acronym_score(letters) {
                state.hit = state.hit.max(score);
            }
            return state.score(NAME);
        }
        self.distance(letters, edits)
            .map(|distance| TYPO - distance as i32 * TYPO_EDIT)
    }

    pub(crate) fn typo_bytes(
        &self,
        bytes: &[u8],
        letters: &mut Vec<Letter>,
        edits: &mut typo::Scratch,
    ) -> Option<i32> {
        let packed = self
            .ascii
            .as_ref()
            .filter(|_| bytes.is_ascii())
            .and_then(|_| self.typo.ascii_distance(Ascii(bytes), self.budget));
        let distance = match packed {
            Some(distance) => distance,
            None => {
                fold(bytes, letters);
                self.distance(letters, edits)
            }
        };
        distance.map(|distance| TYPO - distance as i32 * TYPO_EDIT)
    }

    fn ascii_name(
        &self,
        query: &[u8],
        bytes: &[u8],
        letters: &mut Vec<Letter>,
        state: &mut State,
        edits: &mut typo::Scratch,
    ) -> Option<i32> {
        if query.is_empty() {
            return Some(0);
        }
        let hay = Ascii(bytes);
        let prefix = |at| {
            bytes
                .get(at..at + query.len())
                .is_some_and(|part| part.eq_ignore_ascii_case(query))
        };
        if prefix(0) {
            return Some(self.prefix_score(hay));
        }
        let mut matched = 0;
        for at in 0..bytes.len() {
            if hay.lower(at) as u8 == query[0] && at > 0 && hay.boundary(at) && prefix(at) {
                return Some(self.compact(WORD, bytes.len()));
            }
            if query.get(matched).copied() == Some(hay.lower(at) as u8) {
                matched += 1;
            }
        }
        if matched == query.len() {
            if let Some(score) = self.loose_score(hay) {
                return Some(score);
            }
            if self.defer {
                return Some(PENDING_NAME);
            }
            state.reset();
            self.advance(state, bytes, letters, true);
            return state.score(NAME);
        }
        self.typo_bytes(bytes, letters, edits)
    }

    fn name_bytes(
        &self,
        bytes: &[u8],
        letters: &mut Vec<Letter>,
        state: &mut State,
        edits: &mut typo::Scratch,
    ) -> Option<i32> {
        if let Some(query) = self.ascii.as_ref().filter(|_| bytes.is_ascii()) {
            return self.ascii_name(query, bytes, letters, state, edits);
        }
        fold(bytes, letters);
        self.name(letters, state, edits)
    }

    fn ascii_name_own(
        &self,
        lanes: &[u64; 256],
        bytes: &[u8],
        letters: &mut Vec<Letter>,
        edits: &mut typo::Scratch,
        bits_buf: &mut Bits,
    ) -> Option<(Option<i32>, Option<Own>)> {
        let m = self.needle.len();
        if m == 0 || bytes.len() > MASK_BITS {
            return None;
        }
        bits_buf.masks[..m].fill(0);
        let mut starts = 0u64;
        for (at, &byte) in bytes.iter().enumerate() {
            let mut hits = lanes[byte as usize];
            if hits == 0 {
                continue;
            }
            let bit = 1u64 << at;
            if Ascii(bytes).boundary(at) {
                starts |= bit;
            }
            while hits != 0 {
                bits_buf.masks[hits.trailing_zeros() as usize - 1] |= bit;
                hits &= hits - 1;
            }
        }
        Some(match self.ascii_scored(starts, Ascii(bytes), bits_buf) {
            Some((LOOSE, _)) => (Some(LOOSE), None),
            Some((score, lift)) if score < WORD && self.defer => {
                (Some(PENDING_NAME), Some(Own::new(score, lift)))
            }
            Some((score, _)) => (Some(score), None),
            None => (self.typo_bytes(bytes, letters, edits), None),
        })
    }

    fn ascii_scored(
        &self,
        starts: u64,
        name: Ascii<'_>,
        bits_buf: &mut Bits,
    ) -> Option<(i32, i32)> {
        let Bits {
            masks,
            prev,
            cur,
            lift_prev,
            lift_cur,
        } = bits_buf;
        let masks = &masks[..self.needle.len()];
        let mut run = !0u64;
        for (k, mask) in masks.iter().enumerate() {
            run &= mask >> k;
        }
        if run & 1 != 0 {
            return Some((self.prefix_score(name), NONE));
        }
        if run & starts & !1 != 0 {
            return Some((self.compact(WORD, name.len()), NONE));
        }
        let mut after = !0u64;
        for mask in masks {
            let open = mask & after;
            if open == 0 {
                return None;
            }
            after = (!0u64).checked_shl(open.trailing_zeros() + 1).unwrap_or(0);
        }
        if let Some(score) = self.loose_score(name) {
            return Some((score, NONE));
        }
        let acronym = acronym_len(masks.len());
        let mut ages = [0; MASK_BITS + 1];
        if acronym {
            let mut word_age = 0;
            for at in 0..name.len() {
                ages[at + 1] = ages[at] + gap_step(name.boundary(at), &mut word_age);
            }
        }
        let age = |at: u32| {
            if acronym {
                ages[at as usize]
            } else {
                at as i32
            }
        };
        let bonus = |at: u32| {
            BASENAME_BONUS
                + if starts >> at & 1 != 0 {
                    BOUNDARY_BONUS
                } else {
                    0
                }
        };
        let mut each = masks[0];
        while each != 0 {
            let at = each.trailing_zeros();
            (prev[at as usize], lift_prev[at as usize]) = (
                bonus(at) + i32::from(acronym && at == 0) * START_BONUS,
                NONE,
            );
            each &= each - 1;
        }
        for pair in masks.windows(2) {
            let (before, now) = (pair[0], pair[1]);
            let (mut earlier, mut best, mut lift_best) = (before, NONE, 0);
            let mut each = now;
            while each != 0 {
                let at = each.trailing_zeros();
                while earlier != 0 && earlier.trailing_zeros() < at {
                    let p = earlier.trailing_zeros();
                    best = best.max(prev[p as usize] + age(p + 1));
                    lift_best = lift_best.max(lift_prev[p as usize] + age(p + 1));
                    earlier &= earlier - 1;
                }
                let ran = at > 0 && before >> (at - 1) & 1 != 0;
                let joined = if ran {
                    prev[at as usize - 1] + RUN_BONUS
                } else {
                    NONE
                };
                let from = (best - age(at)).max(joined);
                cur[at as usize] = if from <= NONE / 2 {
                    NONE
                } else {
                    from + bonus(at)
                };
                let lift_joined = if ran {
                    lift_prev[at as usize - 1] + RUN_BONUS
                } else {
                    NONE
                };
                lift_cur[at as usize] = (lift_best - age(at)).max(lift_joined) + bonus(at);
                each &= each - 1;
            }
            std::mem::swap(prev, cur);
            std::mem::swap(lift_prev, lift_cur);
        }
        let (mut hit, mut lift, mut each) = (NONE, NONE, masks[masks.len() - 1]);
        while each != 0 {
            let at = each.trailing_zeros() as usize;
            (hit, lift) = (hit.max(prev[at]), lift.max(lift_prev[at]));
            each &= each - 1;
        }
        debug_assert!(hit > NONE / 2);
        let hit = hit.max(self.acronym_score(name).unwrap_or(NONE));
        Some((
            NAME + hit.clamp(-HIT_SPAN, HIT_SPAN),
            if masks.len() == 1 { NONE } else { lift },
        ))
    }

    pub(crate) fn name_own(
        &self,
        bytes: &[u8],
        letters: &mut Vec<Letter>,
        state: &mut State,
        edits: &mut typo::Scratch,
        bits_buf: &mut Bits,
    ) -> (Option<i32>, Option<Own>) {
        if let (Some(_), Some(lanes)) = (self.ascii.as_ref(), self.lanes.as_deref())
            && let Some(scored) = bytes
                .is_ascii()
                .then(|| self.ascii_name_own(lanes, bytes, letters, edits, bits_buf))
                .flatten()
        {
            return scored;
        }
        (self.name_bytes(bytes, letters, state, edits), None)
    }

    pub(crate) fn reach(&self, bytes: &[u8], at: usize) -> usize {
        subsequence_reach(&self.needle, bytes, at)
    }

    pub(crate) fn possible(&self, candidate: u64, edits: usize) -> bool {
        bits::possible_unknown(self.bits, candidate, edits, self.unknown)
    }

    pub(crate) fn distance(
        &self,
        letters: &[Letter],
        scratch: &mut typo::Scratch,
    ) -> Option<usize> {
        self.typo
            .distance(&self.needle, letters, self.budget, scratch)
    }

    pub(crate) fn parent_possible(&self, letters: &[Letter], scratch: &mut typo::Scratch) -> bool {
        self.parent_typo
            .distance(&self.needle[..self.prefix], letters, self.budget, scratch)
            .is_some()
    }
}
