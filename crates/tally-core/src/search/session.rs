use std::collections::{BTreeSet, VecDeque};
use std::ffi::OsStr;
use std::mem::size_of;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::index::{Index, Patch, PatchContext, Scratch, Siblings};
use super::matcher::{Matcher, WORD};
use super::mounts::MountGuard;
use super::priors::Priors;
use super::query::{QueryFilters, parse_query};
use super::reconcile::{Reconciled, reconcile, watch_checked};
use super::rules::{CompiledRules, IgnoreChain, SearchRules};
use super::score::{
    PARALLEL_ROWS_AT, QueryScratch, RankOrder, Rows, class, class_counts, drop_typos, hide_typos,
    last_class, resolve_head, score_cached, score_shown, select_head,
};
use super::snapshot::{load_snapshot, save_snapshot};
use super::walk::{WalkContext, walk_local};
use super::watch::Watch;

pub const DEFAULT_WINDOW: usize = 350;

const PREFIXES: usize = 6;
const HISTORY_MAX_BYTES: usize = 8 * 1024 * 1024;
const NARROW_DIVISOR: usize = 2;
const WALK_SCORE_CHUNK: usize = 8192;
const UNWATCHED_FOR: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
pub struct QueryHit {
    pub rel_path: Vec<u8>,
    pub is_dir: bool,
    pub rule_hidden: bool,
    pub score: i32,
}

#[derive(Clone, Debug)]
pub struct QueryAnswer {
    pub hits: Vec<QueryHit>,
    pub total: usize,
    pub indexed: usize,
    pub walking: bool,
    pub partial: Option<&'static str>,
    pub elapsed: Duration,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Narrowing {
    All,
    Strict,
}

struct PrefixEntry {
    query: String,
    rows: Vec<u32>,
    typos: bool,
}

impl PrefixEntry {
    fn bytes(&self) -> usize {
        self.query.capacity() + self.rows.capacity() * size_of::<u32>()
    }
}

#[derive(Default)]
struct History {
    snapshot: Option<(u64, usize)>,
    prefixes: VecDeque<PrefixEntry>,
}

impl History {
    fn matches(&self, index: &Index) -> bool {
        self.snapshot == Some((index.epoch, index.len())) && index.partial.is_none()
    }

    fn sync(&mut self, index: &Index, settled: bool) -> bool {
        if settled && self.matches(index) {
            return true;
        }
        self.clear_prefixes();
        self.snapshot = settled.then(|| (index.epoch, index.len()));
        false
    }

    fn clear_prefixes(&mut self) {
        self.prefixes = VecDeque::new();
    }

    fn backspace(&mut self, last: &str, query: &str) -> Option<PrefixEntry> {
        if query == last || !last.starts_with(query) {
            return None;
        }
        let at = self
            .prefixes
            .iter()
            .rposition(|entry| entry.query == query)?;
        self.prefixes.truncate(at + 1);
        self.prefixes.pop_back()
    }

    fn remember(&mut self, last: &str, query: &str, rows: Vec<u32>, typos: bool) {
        self.prefixes
            .retain(|entry| query.starts_with(&entry.query));
        if last.is_empty() || last == query || !query.starts_with(last) {
            return;
        }
        let prefix = PrefixEntry {
            query: last.to_owned(),
            rows,
            typos,
        };
        let bytes = prefix.bytes();
        if bytes > HISTORY_MAX_BYTES - size_of::<PrefixEntry>() {
            return;
        }
        self.prefixes.push_back(prefix);
        let mut retained = self.prefixes.capacity() * size_of::<PrefixEntry>()
            + self.prefixes.iter().map(PrefixEntry::bytes).sum::<usize>();
        while self.prefixes.len() > PREFIXES || retained > HISTORY_MAX_BYTES {
            let Some(dropped) = self.prefixes.pop_front() else {
                break;
            };
            retained = retained.saturating_sub(dropped.bytes());
        }
        if self.prefixes.is_empty() {
            self.clear_prefixes();
        }
    }
}

fn worth_narrowing(index: &Index, candidates: usize) -> bool {
    index.len() < PARALLEL_ROWS_AT || candidates <= index.len() / NARROW_DIVISOR
}

struct WalkScores {
    epoch: u64,
    typos: bool,
    hits: Vec<(i32, u32)>,
}

pub struct SearchSession {
    scope: PathBuf,
    show_hidden: bool,
    rules_fingerprint: u64,
    mounts: Arc<MountGuard>,
    rules: Arc<CompiledRules>,
    index: Arc<Mutex<Index>>,
    walk_done: Arc<AtomicBool>,
    reconciling: Arc<AtomicBool>,
    walk_cancel: Arc<AtomicBool>,
    indexed_count: Arc<AtomicUsize>,
    handle: Option<std::thread::JoinHandle<()>>,
    watch: Option<Watch>,
    pending_patches: BTreeSet<PathBuf>,
    last_query: String,
    last_matches: Option<Vec<u32>>,
    last_typos: bool,
    scored_len: usize,
    walk_scores: Option<WalkScores>,
    history: History,
    scratch: QueryScratch,
    landed: Option<Instant>,
    unwatched: bool,
    last_used: Instant,
}

impl SearchSession {
    pub fn open(scope: PathBuf, show_hidden: bool, enable_watch: bool) -> Option<Self> {
        Self::open_with_rules(
            scope,
            show_hidden,
            enable_watch,
            SearchRules::default(),
            None,
        )
    }

    pub fn open_cached(
        scope: PathBuf,
        show_hidden: bool,
        enable_watch: bool,
        snapshot_file: Option<PathBuf>,
    ) -> Option<Self> {
        Self::open_with_rules(
            scope,
            show_hidden,
            enable_watch,
            SearchRules::default(),
            snapshot_file,
        )
    }

    pub fn open_with_rules(
        scope: PathBuf,
        show_hidden: bool,
        enable_watch: bool,
        raw_rules: SearchRules,
        snapshot_file: Option<PathBuf>,
    ) -> Option<Self> {
        let mounts = Arc::new(MountGuard::from_system());
        if !mounts.is_indexable(&scope) {
            return None;
        }
        let rules_fingerprint = raw_rules.fingerprint();
        let rules = Arc::new(CompiledRules::new(&scope, &raw_rules));
        let watch = if enable_watch && mounts.supports_inotify(&scope) {
            Some(Watch::new(&scope, show_hidden))
        } else {
            None
        };
        let warm = snapshot_file
            .as_deref()
            .and_then(|path| load_snapshot(path, &scope, show_hidden, rules_fingerprint));
        let is_warm = warm.is_some();
        let initial_len = warm.as_ref().map_or(0, Index::len);
        let index = Arc::new(Mutex::new(warm.unwrap_or_default()));
        let walk_done = Arc::new(AtomicBool::new(is_warm));
        let reconciling = Arc::new(AtomicBool::new(is_warm));
        let walk_cancel = Arc::new(AtomicBool::new(false));
        let indexed_count = Arc::new(AtomicUsize::new(initial_len));

        let thread_index = Arc::clone(&index);
        let thread_mounts = Arc::clone(&mounts);
        let thread_rules = Arc::clone(&rules);
        let thread_done = Arc::clone(&walk_done);
        let thread_reconciling = Arc::clone(&reconciling);
        let thread_cancel = Arc::clone(&walk_cancel);
        let thread_indexed = Arc::clone(&indexed_count);
        let thread_scope = scope.clone();
        let thread_watch = watch.as_ref().map(|w| Arc::clone(&w.core));
        let handle = std::thread::Builder::new()
            .name("tally-search-walk".into())
            .spawn(move || {
                let save = |index: &Index| {
                    if let Some(ref snap) = snapshot_file {
                        let _ = save_snapshot(
                            snap,
                            &thread_scope,
                            show_hidden,
                            rules_fingerprint,
                            index,
                        );
                    }
                };
                let ctx = WalkContext {
                    index: &thread_index,
                    root: &thread_scope,
                    show_hidden,
                    mounts: &thread_mounts,
                    rules: &thread_rules,
                    cancel: &thread_cancel,
                    indexed: &thread_indexed,
                    watch: thread_watch,
                };
                if !is_warm {
                    walk_local(&ctx);
                    thread_done.store(true, Ordering::Release);
                    save(
                        &thread_index
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner),
                    );
                    return;
                }
                match reconcile(&ctx) {
                    Reconciled::Patched {
                        save: changed,
                        dirs,
                        since,
                    } => {
                        thread_reconciling.store(false, Ordering::Release);
                        watch_checked(&ctx, &dirs, since);
                        if changed {
                            save(
                                &thread_index
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                            );
                        }
                    }
                    Reconciled::Rewalk => {
                        let fresh = Mutex::new(Index::new());
                        let scratch_count = AtomicUsize::new(0);
                        walk_local(&WalkContext {
                            index: &fresh,
                            indexed: &scratch_count,
                            watch: ctx.watch.clone(),
                            ..ctx
                        });
                        if !thread_cancel.load(Ordering::Relaxed) {
                            let mut replacement = fresh
                                .into_inner()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            save(&replacement);
                            let mut live = thread_index
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            replacement.epoch = live.epoch.wrapping_add(1).max(1);
                            thread_indexed.store(replacement.len(), Ordering::Release);
                            *live = replacement;
                        }
                        thread_reconciling.store(false, Ordering::Release);
                    }
                }
            })
            .ok();
        Some(Self {
            scope,
            show_hidden,
            rules_fingerprint,
            mounts,
            rules,
            index,
            walk_done,
            reconciling,
            walk_cancel,
            indexed_count,
            handle,
            watch,
            pending_patches: BTreeSet::new(),
            last_query: String::new(),
            last_matches: None,
            last_typos: true,
            scored_len: 0,
            walk_scores: None,
            history: History::default(),
            scratch: QueryScratch::default(),
            landed: None,
            unwatched: false,
            last_used: Instant::now(),
        })
    }

    pub fn load_snapshot_only(scope: PathBuf, show_hidden: bool, path: &Path) -> Option<Self> {
        let fingerprint = SearchRules::default().fingerprint();
        let index = load_snapshot(path, &scope, show_hidden, fingerprint)?;
        Some(Self::from_index(scope, show_hidden, index))
    }

    pub fn save_snapshot(&self, path: &Path) -> std::io::Result<()> {
        let index = self
            .index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        save_snapshot(
            path,
            &self.scope,
            self.show_hidden,
            self.rules_fingerprint,
            &index,
        )
    }

    pub fn from_index(scope: PathBuf, show_hidden: bool, index: Index) -> Self {
        let len = index.len();
        let raw_rules = SearchRules::default();
        let rules_fingerprint = raw_rules.fingerprint();
        let rules = Arc::new(CompiledRules::new(&scope, &raw_rules));
        Self {
            scope,
            show_hidden,
            rules_fingerprint,
            mounts: Arc::new(MountGuard::from_system()),
            rules,
            index: Arc::new(Mutex::new(index)),
            walk_done: Arc::new(AtomicBool::new(true)),
            reconciling: Arc::new(AtomicBool::new(false)),
            walk_cancel: Arc::new(AtomicBool::new(false)),
            indexed_count: Arc::new(AtomicUsize::new(len)),
            handle: None,
            watch: None,
            pending_patches: BTreeSet::new(),
            last_query: String::new(),
            last_matches: None,
            last_typos: true,
            scored_len: 0,
            walk_scores: None,
            history: History::default(),
            scratch: QueryScratch::default(),
            landed: Some(Instant::now()),
            unwatched: false,
            last_used: Instant::now(),
        }
    }

    pub fn scope(&self) -> &Path {
        &self.scope
    }

    pub fn walking(&self) -> bool {
        !self.walk_done.load(Ordering::Acquire) && !self.walk_cancel.load(Ordering::Relaxed)
    }

    pub fn reconciling(&self) -> bool {
        self.reconciling.load(Ordering::Acquire) && !self.walk_cancel.load(Ordering::Relaxed)
    }

    pub fn indexed_len(&self) -> usize {
        self.indexed_count.load(Ordering::Acquire)
    }

    pub fn is_unmounted(&self) -> bool {
        self.watch.as_ref().is_some_and(|w| w.core.unmounted())
    }

    pub(crate) fn outdated(&self, now: Instant) -> bool {
        let unwatched = self.unwatched || self.watch.as_ref().is_some_and(|w| w.core.exhausted());
        unwatched
            && self
                .landed
                .is_some_and(|at| now.saturating_duration_since(at) > UNWATCHED_FOR)
    }

    pub fn last_used(&self) -> Instant {
        self.last_used
    }

    pub fn touch(&mut self) {
        self.last_used = Instant::now();
    }

    pub fn release_scratch(&mut self) {
        self.scratch.release();
        self.last_query = String::new();
        self.last_matches = None;
        self.history = History::default();
        self.walk_scores = None;
        self.scored_len = 0;
    }

    pub fn wait_walk(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        self.walk_done.store(true, Ordering::Release);
        self.reconciling.store(false, Ordering::Release);
        self.sync_landed();
    }

    pub fn index_bytes(&self, allocated: bool) -> usize {
        self.index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .bytes(allocated)
    }

    pub fn patch_paths(&mut self, paths: &[PathBuf]) {
        let dirs: BTreeSet<PathBuf> = paths
            .iter()
            .filter_map(|path| path.strip_prefix(&self.scope).ok())
            .map(|rel| rel.parent().unwrap_or(Path::new("")).to_path_buf())
            .collect();
        if dirs.is_empty() {
            return;
        }
        if self.walking() {
            self.pending_patches.extend(dirs);
            return;
        }
        if self.reconciling() {
            self.pending_patches.extend(dirs.clone());
            self.apply_dirs(&dirs, &BTreeSet::new());
            return;
        }
        self.sync_landed();
        self.apply_dirs(&dirs, &BTreeSet::new());
    }

    pub fn sync_changes(&mut self) {
        if self.walking() || self.reconciling() {
            return;
        }
        self.sync_landed();
        if self.watch.as_ref().is_some_and(|w| w.core.has_pending()) {
            self.apply_watch_deltas();
        }
    }

    fn sync_landed(&mut self) {
        if self.landed.is_some() || self.walking() || self.reconciling() {
            return;
        }
        self.landed = Some(Instant::now());
        self.unwatched = self.watch.is_none()
            || self
                .index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .watch_degraded;
        let pending = std::mem::take(&mut self.pending_patches);
        if !pending.is_empty() {
            self.apply_dirs(&pending, &BTreeSet::new());
        }
        self.apply_watch_deltas();
    }

    fn apply_watch_deltas(&mut self) {
        let Some(delta) = self.watch.as_ref().map(|w| w.core.drain()) else {
            return;
        };
        if delta.is_empty() {
            return;
        }
        self.unwatched |= delta.failed;
        self.apply_dirs(&delta.dirs, &delta.resets);
    }

    fn apply_dirs(&mut self, dirs: &BTreeSet<PathBuf>, resets: &BTreeSet<PathBuf>) {
        self.mounts = Arc::new(MountGuard::from_system());
        let watch_core = self.watch.as_ref().map(|w| w.core.as_ref());
        let mut changed = false;
        let root_ignore = IgnoreChain::for_root(&self.scope, self.rules.respect_gitignore);
        let ctx = PatchContext {
            root: &self.scope,
            show_hidden: self.show_hidden,
            mounts: &self.mounts,
            rules: &self.rules,
            root_ignore: &root_ignore,
            watch: watch_core,
        };
        let mut index = self
            .index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for rel in resets {
            if index.reset_tree(rel, &ctx) {
                changed = true;
            }
        }
        for rel in dirs {
            if index.patch_dir(rel, &ctx) == Patch::Changed {
                changed = true;
            }
        }
        if changed {
            index.restore_postings();
        }
        self.indexed_count.store(index.len(), Ordering::Release);
        drop(index);
        if changed {
            self.clear_query_cache();
        }
    }

    fn clear_query_cache(&mut self) {
        self.last_query.clear();
        self.last_matches = None;
        self.history = History::default();
        self.scored_len = 0;
        self.walk_scores = None;
    }

    fn narrowing(&self, query: &str) -> Option<Narrowing> {
        if self.walking()
            || self.last_query.is_empty()
            || self.last_matches.is_none()
            || !query.starts_with(&self.last_query)
        {
            return None;
        }
        if Matcher::can_narrow(&self.last_query, query) {
            return Some(Narrowing::All);
        }
        (!query.contains('/') && !query.chars().any(char::is_whitespace))
            .then_some(Narrowing::Strict)
    }

    pub fn query(
        &mut self,
        query: &str,
        limit: usize,
        folder: &Path,
        priors: Option<&Priors>,
    ) -> QueryAnswer {
        let root = self.scope.clone();
        self.query_from(&root, query, limit, folder, priors)
    }

    pub(crate) fn query_from(
        &mut self,
        root: &Path,
        query: &str,
        limit: usize,
        folder: &Path,
        priors: Option<&Priors>,
    ) -> QueryAnswer {
        self.last_used = Instant::now();
        self.sync_changes();
        let started = Instant::now();
        let parsed = parse_query(query);
        let has_filters = !parsed.filters.is_empty();
        let text_query = parsed.text.as_str();
        let walking = self.walking();
        let reuse_walk = !has_filters && self.last_query == text_query;
        let streaming = !has_filters && (walking || (reuse_walk && self.walk_scores.is_some()));
        let narrow = (!streaming && !has_filters)
            .then(|| self.narrowing(text_query))
            .flatten();
        let fuzzy = Matcher::deferred(text_query);
        let (walk_hits, walk_len) = if streaming {
            let hits = self.score_walk(&fuzzy, reuse_walk, walking);
            (Some(hits), self.scored_len)
        } else {
            self.walk_scores = None;
            self.scored_len = 0;
            (None, 0)
        };
        let index = self
            .index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let indexed = if streaming { walk_len } else { index.len() };
        let settled =
            !streaming && !has_filters && !text_query.is_empty() && index.partial.is_none();
        let unchanged = self.history.sync(&index, settled);
        let previous = self.last_matches.take();
        let exact = if unchanged {
            self.history.backspace(&self.last_query, text_query)
        } else {
            None
        };
        let prev_slice = previous.as_deref();
        let selective = prev_slice.is_some_and(|rows| worth_narrowing(&index, rows.len()));
        let subset = narrow.filter(|kind| {
            unchanged && prev_slice.is_some() && (selective || *kind == Narrowing::Strict)
        });
        let candidates = if let Some(prefix) = &exact {
            Rows::Subset(&prefix.rows)
        } else if subset.is_some()
            && let Some(rows) = prev_slice
        {
            Rows::Subset(rows)
        } else {
            Rows::All(index.len())
        };
        let (mut hits, typos) = if has_filters && text_query.is_empty() {
            (filter_only_hits(&parsed.filters, &index), false)
        } else if let Some(walk_hits) = walk_hits {
            walk_hits
        } else if exact.as_ref().is_some_and(|prefix| !prefix.typos) {
            (
                score_cached(&fuzzy.strict(), candidates, &index, &mut self.scratch),
                false,
            )
        } else if subset == Some(Narrowing::Strict) && !selective {
            let every = Rows::All(index.len());
            self.scratch
                .score_shown_using(&fuzzy, every, candidates, &index)
        } else if fuzzy.budget > 0
            && subset.is_some_and(|kind| kind == Narrowing::Strict || !self.last_typos)
        {
            let strict = score_cached(&fuzzy.strict(), candidates, &index, &mut self.scratch);
            if strict.iter().any(|hit| class(hit.0) <= class(WORD)) {
                (strict, false)
            } else {
                let every = Rows::All(index.len());
                score_shown(&fuzzy, every, &index, &mut self.scratch)
            }
        } else {
            score_shown(&fuzzy, candidates, &index, &mut self.scratch)
        };
        if has_filters && !text_query.is_empty() {
            retain_filtered(&parsed.filters, &index, &mut hits);
        }
        if unchanged {
            if let Some(prev_rows) = previous
                && worth_narrowing(&index, prev_rows.len())
            {
                self.history
                    .remember(&self.last_query, text_query, prev_rows, self.last_typos);
            }
        } else {
            self.history.clear_prefixes();
        }
        let total_hits = hits.len();
        let store_rows = settled && worth_narrowing(&index, total_hits);
        let retained = store_rows.then(|| hits.iter().map(|(_, row)| *row).collect());
        let mut counts = class_counts(&hits);
        let hidden = if text_query.is_empty() {
            0
        } else {
            hide_typos(&mut hits, &mut counts, fuzzy.budget)
        };
        let shown = total_hits.saturating_sub(hidden);
        let window = limit.min(shown);
        let last = last_class(&counts, window);
        let mut head: Vec<_> = hits
            .into_iter()
            .filter(|hit| last.is_some_and(|last| class(hit.0) <= last))
            .collect();
        if !text_query.is_empty() {
            let _ = resolve_head(&fuzzy, &index, &mut self.scratch, &mut head, window);
        }
        Priors::scale(priors, query, root, folder, &index, &mut head, total_hits);
        let order = RankOrder::new(&index, &head, text_query.contains('/'));
        let cmp = |a: &(i32, u32), b: &(i32, u32)| order.cmp(&index, a, b);
        let _ = select_head(&mut head, window, |hit| order.key(&index, hit).1, cmp);
        let mut raw_scratch = Scratch::default();
        let rows: Vec<QueryHit> = head
            .into_iter()
            .take(window)
            .map(|(score, row)| {
                let row = row as usize;
                let flags = index.row_flags(row);
                let rel_path = index.raw_into(row, &mut raw_scratch).to_vec();
                QueryHit {
                    rel_path,
                    is_dir: flags.is_dir(),
                    rule_hidden: flags.rule_hidden(),
                    score,
                }
            })
            .collect();
        let partial = index.partial;
        let still_walking = self.walking() || indexed < index.len();
        drop(index);
        if has_filters {
            self.last_query.clear();
            self.last_matches = None;
            self.last_typos = false;
        } else {
            self.last_query = text_query.to_string();
            self.last_matches = retained;
            self.last_typos = typos;
        }
        if !still_walking {
            self.walk_scores = None;
            self.scored_len = 0;
        }
        QueryAnswer {
            hits: rows,
            total: shown,
            indexed,
            walking: still_walking,
            partial,
            elapsed: started.elapsed(),
        }
    }

    fn score_walk(
        &mut self,
        fuzzy: &Matcher,
        reuse: bool,
        still_walking: bool,
    ) -> (Vec<(i32, u32)>, bool) {
        let (epoch, end) = {
            let index = self
                .index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (index.epoch, index.len())
        };
        let mut cache = self
            .walk_scores
            .take()
            .filter(|cache| reuse && cache.epoch == epoch && self.scored_len <= end)
            .unwrap_or_else(|| {
                self.scored_len = 0;
                WalkScores {
                    epoch,
                    typos: true,
                    hits: Vec::new(),
                }
            });
        for start in (self.scored_len..end).step_by(WALK_SCORE_CHUNK) {
            let rows: Vec<u32> = (start as u32..end.min(start + WALK_SCORE_CHUNK) as u32).collect();
            let index = self
                .index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (mut hits, typos) = if fuzzy.defer && cache.typos {
                score_shown(fuzzy, Rows::Subset(&rows), &index, &mut self.scratch)
            } else {
                let matcher = if cache.typos {
                    fuzzy.clone()
                } else {
                    fuzzy.strict()
                };
                (
                    score_cached(&matcher, Rows::Subset(&rows), &index, &mut self.scratch),
                    cache.typos,
                )
            };
            drop(index);
            if cache.typos && !typos {
                drop_typos(&mut cache.hits);
            }
            cache.typos = typos;
            cache.hits.append(&mut hits);
        }
        self.scored_len = end;
        if still_walking {
            let result = (cache.hits.clone(), cache.typos);
            self.walk_scores = Some(cache);
            result
        } else {
            (cache.hits, cache.typos)
        }
    }

    pub fn full_path(&self, rel: &[u8]) -> PathBuf {
        self.scope.join(OsStr::from_bytes(rel))
    }
}

fn filter_only_hits(filters: &QueryFilters, index: &Index) -> Vec<(i32, u32)> {
    let needs_path = filters.needs_path();
    let mut siblings = Siblings::default();
    let mut out = Vec::new();
    for (row_idx, row) in index.rows.iter().enumerate() {
        let is_dir = row.flags().is_dir();
        let leaf = index.names.get(row.name);
        if !filters.matches_leaf(leaf, is_dir) {
            continue;
        }
        if needs_path {
            let rel = index.sibling_raw(row_idx, &mut siblings);
            if !filters.matches_excluded_path(rel) {
                continue;
            }
        }
        out.push((WORD, row_idx as u32));
    }
    out
}

fn retain_filtered(filters: &QueryFilters, index: &Index, hits: &mut Vec<(i32, u32)>) {
    let needs_path = filters.needs_path();
    let mut siblings = Siblings::default();
    hits.retain(|&(_, row_id)| {
        let row_idx = row_id as usize;
        let row = &index.rows[row_idx];
        let is_dir = row.flags().is_dir();
        let leaf = index.names.get(row.name);
        if !filters.matches_leaf(leaf, is_dir) {
            return false;
        }
        if needs_path {
            let rel = index.sibling_raw(row_idx, &mut siblings);
            if !filters.matches_excluded_path(rel) {
                return false;
            }
        }
        true
    });
}

impl Drop for SearchSession {
    fn drop(&mut self) {
        self.walk_cancel.store(true, Ordering::Release);
        self.watch.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_index_watches_its_folders_again() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("tree");
        let saved = dir.path().join("index.bin");
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        let open = || {
            let mut session =
                SearchSession::open_cached(root.clone(), false, true, Some(saved.clone())).unwrap();
            session.wait_walk();
            session
        };
        drop(open());
        let session = open();
        let core = &session.watch.as_ref().unwrap().core;
        core.drain();
        std::fs::write(root.join("a/b/fresh"), "").unwrap();
        assert!(core.drain().dirs.contains(Path::new("a/b")));
    }
}
