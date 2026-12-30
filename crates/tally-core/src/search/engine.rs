use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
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
const RECONCILE_POLL: Duration = Duration::from_millis(1);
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
    aliases: Vec<PathBuf>,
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
    opening: Mutex<Vec<(SessionKey, Arc<Mutex<()>>)>>,
    frecency: FrecencyStore,
    choices: ChoiceStore,
    priors_gen: AtomicU64,
    cached_priors: RwLock<PriorsCache>,
}

impl CachedSession {
    fn settled(&self, path: &Path) -> Option<PathBuf> {
        if path.starts_with(&self.key.root) {
            return Some(path.to_path_buf());
        }
        self.aliases
            .iter()
            .find_map(|alias| Some(self.key.root.join(path.strip_prefix(alias).ok()?)))
    }

    fn know_as(&mut self, root: &Path) {
        if root != self.key.root && !self.aliases.iter().any(|alias| alias == root) {
            self.aliases.push(root.to_path_buf());
        }
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl SearchEngine {
    pub fn new(cache_dir: &Path) -> Self {
        Self::with_rules(cache_dir, SearchRules::default())
    }

    pub fn with_rules(cache_dir: &Path, rules: SearchRules) -> Self {
        start_desktop_priors();
        let frecency = FrecencyStore::open(cache_dir);
        let choices = ChoiceStore::open(cache_dir);
        let desktop_gen = desktop_priors_generation();
        let initial = Arc::new(combined_priors(Some(&frecency), Some(&choices)));
        Self {
            cache_dir: cache_dir.to_path_buf(),
            rules: RwLock::new(rules),
            sessions: Mutex::new(Vec::new()),
            opening: Mutex::new(Vec::new()),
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
            let dropped = std::mem::take(&mut *locked(&self.sessions));
            let _ = std::thread::Builder::new()
                .name("tally-search-drop".into())
                .spawn(move || drop(dropped));
        }
    }

    pub fn rebuild(&self) {
        self.clear();
        clear_snapshots(&self.cache_dir);
    }

    pub fn track_open(&self, path: &Path) {
        if self.frecency.record_open(path) {
            self.priors_gen.fetch_add(1, Ordering::Release);
            self.frecency.save();
        }
    }

    pub fn track_choice(&self, query: &str, path: &Path) {
        let chosen = self.choices.record_choice(query, path);
        let opened = self.frecency.record_open(path);
        if chosen || opened {
            self.priors_gen.fetch_add(1, Ordering::Release);
        }
        if chosen {
            self.choices.save();
        }
        if opened {
            self.frecency.save();
        }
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
        let sessions: Vec<_> = locked(&self.sessions)
            .iter()
            .filter_map(|item| {
                let inside: Vec<_> = paths.iter().filter_map(|path| item.settled(path)).collect();
                (!inside.is_empty()).then(|| (Arc::clone(&item.session), inside))
            })
            .collect();
        for (session, inside) in sessions {
            locked(&session).patch_paths(&inside);
        }
    }

    pub fn evict_under(&self, mount: &Path) {
        let removed: Vec<CachedSession> = {
            let mut guard = locked(&self.sessions);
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
            let mut guard = locked(&self.sessions);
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
            let mut guard = locked(&self.sessions);
            std::mem::take(&mut *guard)
        };
        drop(evicted);
    }

    fn cached(&self, key: &SessionKey, root: &Path) -> Option<Arc<Mutex<SearchSession>>> {
        let mut sessions = locked(&self.sessions);
        let at = sessions.iter().position(|item| item.key == *key)?;
        let mut item = sessions.remove(at);
        item.know_as(root);
        let session = Arc::clone(&item.session);
        sessions.push(item);
        Some(session)
    }

    fn forget(&self, session: &Arc<Mutex<SearchSession>>) {
        let mut sessions = locked(&self.sessions);
        let at = sessions
            .iter()
            .position(|item| Arc::ptr_eq(&item.session, session));
        let forgotten = at.map(|at| sessions.remove(at));
        drop(sessions);
        drop(forgotten);
    }

    fn usable(&self, key: &SessionKey, root: &Path) -> Option<Arc<Mutex<SearchSession>>> {
        let session = self.cached(key, root)?;
        let held = locked(&session);
        let spent = held.is_unmounted() || held.outdated(Instant::now());
        drop(held);
        if spent {
            self.forget(&session);
            return None;
        }
        Some(session)
    }

    fn opening(&self, key: &SessionKey) -> Arc<Mutex<()>> {
        let mut opening = locked(&self.opening);
        opening.retain(|(_, turn)| Arc::strong_count(turn) > 1);
        if let Some((_, turn)) = opening.iter().find(|(held, _)| held == key) {
            return Arc::clone(turn);
        }
        let turn = Arc::default();
        opening.push((key.clone(), Arc::clone(&turn)));
        turn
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
        if let Some(session) = self.usable(&key, root) {
            return Some(session);
        }
        let turn = self.opening(&key);
        let _turn = locked(&turn);
        if let Some(session) = self.usable(&key, root) {
            return Some(session);
        }
        let snap = snapshot_path(&self.cache_dir, &canonical, show_hidden, rules_fingerprint);
        let opened =
            SearchSession::open_with_rules(canonical, show_hidden, true, rules, Some(snap))?;
        let session = Arc::new(Mutex::new(opened));
        let overflow = {
            let mut guard = locked(&self.sessions);
            let mut opened = CachedSession {
                key,
                aliases: Vec::new(),
                session: Arc::clone(&session),
            };
            opened.know_as(root);
            guard.push(opened);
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
        mut on_answer: impl FnMut(QueryAnswer),
    ) -> bool {
        let Some(session_arc) = self.get_or_open(root, show_hidden) else {
            return false;
        };
        let priors = self.priors();
        let mut last_indexed = usize::MAX;
        let mut last_sent = Instant::now();
        let mut sent_any = false;
        let mut asked = false;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return true;
            }
            let mut session = locked(&session_arc);
            let walking = session.walking();
            let reconciling = session.reconciling();
            let early = walking
                && (session.indexed_len() == last_indexed
                    || last_sent.elapsed() < STREAM_BATCH_EVERY);
            if (asked && reconciling) || (sent_any && early) {
                drop(session);
                std::thread::sleep(if reconciling {
                    RECONCILE_POLL
                } else {
                    STREAM_POLL
                });
                continue;
            }
            asked = true;
            let mut answer = session.query_from(root, query, limit, folder, Some(&priors));
            drop(session);
            answer.walking |= reconciling;
            let done = !answer.walking;
            last_indexed = answer.indexed;
            if done || !answer.hits.is_empty() {
                sent_any = true;
                last_sent = Instant::now();
                on_answer(answer);
            }
            if done {
                return true;
            }
            std::thread::sleep(if reconciling {
                RECONCILE_POLL
            } else {
                STREAM_POLL
            });
        }
    }
}
