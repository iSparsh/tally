use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use super::mounts::MountGuard;
use super::priors::{
    ChoiceStore, FrecencyStore, Priors, combined_priors, desktop_priors_generation,
    start_desktop_priors,
};
use super::rules::SearchRules;
use super::session::{QueryAnswer, SearchSession};
use super::snapshot::{clear_snapshots, snapshot_path};

const MAX_SESSIONS: usize = 4;
const STREAM_POLL: Duration = Duration::from_millis(20);
const STREAM_BATCH_EVERY: Duration = Duration::from_millis(80);
const IDLE_EVICT_AFTER: Duration = Duration::from_secs(300);

#[derive(Clone, PartialEq, Eq)]
struct SessionKey {
    root: PathBuf,
    show_hidden: bool,
    rules_fingerprint: u64,
}

struct CachedSession {
    key: SessionKey,
    session: Arc<Mutex<SearchSession>>,
}

struct PriorsCache {
    local_gen: u64,
    desktop_gen: u64,
    priors: Arc<Priors>,
}

pub struct SearchEngine {
    cache_dir: PathBuf,
    rules: RwLock<SearchRules>,
    sessions: Mutex<Vec<CachedSession>>,
    frecency: Arc<FrecencyStore>,
    choices: Arc<ChoiceStore>,
    priors_gen: AtomicU64,
    cached_priors: RwLock<PriorsCache>,
}

impl SearchEngine {
    pub fn new(cache_dir: &Path) -> Self {
        Self::with_rules(cache_dir, SearchRules::default())
    }

    pub fn with_rules(cache_dir: &Path, rules: SearchRules) -> Self {
        start_desktop_priors();
        let frecency = Arc::new(FrecencyStore::open(cache_dir));
        let choices = Arc::new(ChoiceStore::open(cache_dir));
        let desktop_gen = desktop_priors_generation();
        let initial = Arc::new(combined_priors(Some(&frecency), Some(&choices)));
        Self {
            cache_dir: cache_dir.to_path_buf(),
            rules: RwLock::new(rules),
            sessions: Mutex::new(Vec::new()),
            frecency,
            choices,
            priors_gen: AtomicU64::new(0),
            cached_priors: RwLock::new(PriorsCache {
                local_gen: 0,
                desktop_gen,
                priors: initial,
            }),
        }
    }

    pub fn set_rules(&self, rules: SearchRules) {
        let changed = match self.rules.write() {
            Ok(mut guard) => {
                if *guard == rules {
                    false
                } else {
                    *guard = rules;
                    true
                }
            }
            Err(poisoned) => {
                let mut guard = poisoned.into_inner();
                let diff = *guard != rules;
                *guard = rules;
                diff
            }
        };
        if changed {
            self.clear();
        }
    }

    pub fn rebuild(&self) {
        clear_snapshots(&self.cache_dir);
        self.clear();
    }

    pub fn track_open(&self, path: &Path) {
        let Some(serialized) = self.frecency.record_open(path) else {
            return;
        };
        self.priors_gen.fetch_add(1, Ordering::Release);
        let store = Arc::clone(&self.frecency);
        let _ = std::thread::Builder::new()
            .name("tally-frecency-save".into())
            .spawn(move || store.save_serialized(&serialized));
    }

    pub fn track_choice(&self, query: &str, path: &Path) {
        let choice_ser = self.choices.record_choice(query, path);
        let frec_ser = self.frecency.record_open(path);
        if choice_ser.is_none() && frec_ser.is_none() {
            return;
        }
        self.priors_gen.fetch_add(1, Ordering::Release);
        let choices = Arc::clone(&self.choices);
        let frecency = Arc::clone(&self.frecency);
        let _ = std::thread::Builder::new()
            .name("tally-choice-save".into())
            .spawn(move || {
                if let Some(data) = choice_ser {
                    choices.save_serialized(&data);
                }
                if let Some(data) = frec_ser {
                    frecency.save_serialized(&data);
                }
            });
    }

    pub fn priors(&self) -> Arc<Priors> {
        let local_gen = self.priors_gen.load(Ordering::Acquire);
        let desktop_gen = desktop_priors_generation();
        if let Ok(cache) = self.cached_priors.read()
            && cache.local_gen == local_gen
            && cache.desktop_gen == desktop_gen
        {
            return Arc::clone(&cache.priors);
        }
        let rebuilt = Arc::new(combined_priors(Some(&self.frecency), Some(&self.choices)));
        if let Ok(mut cache) = self.cached_priors.write() {
            cache.local_gen = local_gen;
            cache.desktop_gen = desktop_gen;
            cache.priors = Arc::clone(&rebuilt);
        }
        rebuilt
    }

    pub fn is_indexable(&self, root: &Path) -> bool {
        if root == Path::new("/") {
            return false;
        }
        MountGuard::from_system().is_indexable(root)
    }

    pub fn prewarm(&self, root: &Path, show_hidden: bool) {
        if !self.is_indexable(root) {
            return;
        }
        let _ = self.get_or_open(root, show_hidden);
    }

    pub fn patch_paths(&self, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        let sessions: Vec<Arc<Mutex<SearchSession>>> = {
            let guard = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .iter()
                .filter(|item| paths.iter().any(|p| p.starts_with(&item.key.root)))
                .map(|item| Arc::clone(&item.session))
                .collect()
        };
        for session in sessions {
            if let Ok(mut locked) = session.lock() {
                locked.patch_paths(paths);
            }
        }
    }

    pub fn evict_under(&self, mount: &Path) {
        let removed: Vec<CachedSession> = {
            let mut guard = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut evicted = Vec::new();
            let mut i = 0;
            while i < guard.len() {
                if guard[i].key.root.starts_with(mount) {
                    evicted.push(guard.remove(i));
                } else {
                    i += 1;
                }
            }
            evicted
        };
        drop(removed);
    }

    pub fn trim_idle(&self) {
        let home = crate::xdg::home_dir().and_then(|p| p.canonicalize().ok().or(Some(p)));
        let removed: Vec<CachedSession> = {
            let mut guard = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut evicted = Vec::new();
            let mut i = 0;
            while i < guard.len() {
                let keep_home = home.as_deref() == Some(guard[i].key.root.as_path())
                    && !guard[i].key.show_hidden;
                let stale = match guard[i].session.try_lock() {
                    Ok(mut session) => {
                        if session.is_unmounted()
                            || (!keep_home && session.last_used().elapsed() > IDLE_EVICT_AFTER)
                        {
                            true
                        } else {
                            session.release_scratch();
                            false
                        }
                    }
                    Err(_) => false,
                };
                if stale {
                    evicted.push(guard.remove(i));
                } else {
                    i += 1;
                }
            }
            evicted
        };
        drop(removed);
    }

    pub fn clear(&self) {
        let evicted = {
            let mut guard = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        drop(evicted);
    }

    fn get_or_open(&self, root: &Path, show_hidden: bool) -> Option<Arc<Mutex<SearchSession>>> {
        if !self.is_indexable(root) {
            return None;
        }
        let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let rules = self
            .rules
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone());
        let rules_fingerprint = rules.fingerprint();
        let key = SessionKey {
            root: canonical.clone(),
            show_hidden,
            rules_fingerprint,
        };
        let mut evicted = Vec::new();
        let existing = {
            let mut guard = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(pos) = guard.iter().position(|item| item.key == key) {
                let unmounted = guard[pos]
                    .session
                    .lock()
                    .map(|s| s.is_unmounted())
                    .unwrap_or(true);
                if unmounted {
                    evicted.push(guard.remove(pos));
                    None
                } else {
                    let item = guard.remove(pos);
                    let session = Arc::clone(&item.session);
                    guard.push(item);
                    Some(session)
                }
            } else {
                None
            }
        };
        drop(evicted);
        if let Some(session) = existing {
            return Some(session);
        }
        let snap = snapshot_path(&self.cache_dir, &canonical, show_hidden, rules_fingerprint);
        let opened =
            SearchSession::open_with_rules(canonical, show_hidden, true, rules, Some(snap))?;
        let session = Arc::new(Mutex::new(opened));
        let overflow = {
            let mut guard = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = guard.iter().find(|item| item.key == key) {
                return Some(Arc::clone(&existing.session));
            }
            guard.push(CachedSession {
                key,
                session: Arc::clone(&session),
            });
            let mut extra = Vec::new();
            while guard.len() > MAX_SESSIONS {
                extra.push(guard.remove(0));
            }
            extra
        };
        drop(overflow);
        Some(session)
    }

    #[expect(clippy::too_many_arguments)]
    pub fn query_streaming(
        &self,
        root: &Path,
        folder: &Path,
        query: &str,
        show_hidden: bool,
        limit: usize,
        cancel: &std::sync::atomic::AtomicBool,
        mut on_answer: impl FnMut(&Path, QueryAnswer),
    ) -> bool {
        let Some(session_arc) = self.get_or_open(root, show_hidden) else {
            return false;
        };
        let priors = self.priors();
        let mut last_indexed = usize::MAX;
        let mut last_sent = Instant::now() - STREAM_BATCH_EVERY;
        let mut sent_any = false;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return true;
            }
            let (scope, answer) = {
                let mut session = session_arc
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let scope = session.scope().to_path_buf();
                let walking = session.walking();
                let current_indexed = session.indexed_len();
                if walking && sent_any && current_indexed == last_indexed {
                    drop(session);
                    std::thread::sleep(STREAM_POLL);
                    continue;
                }
                if walking && sent_any && last_sent.elapsed() < STREAM_BATCH_EVERY {
                    drop(session);
                    std::thread::sleep(STREAM_POLL);
                    continue;
                }
                let answer = session.query(query, limit, folder, Some(&priors));
                (scope, answer)
            };
            let done = !answer.walking;
            let has_hits = !answer.hits.is_empty();
            last_indexed = answer.indexed;
            if has_hits || done {
                sent_any = true;
                last_sent = Instant::now();
                on_answer(&scope, answer);
            }
            if done {
                return true;
            }
            std::thread::sleep(STREAM_POLL);
        }
    }
}
