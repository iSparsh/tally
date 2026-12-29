use super::*;
use crossbeam_channel::{Receiver, RecvTimeoutError};

const SETTLE: Duration = Duration::from_millis(80);
const CHECK_EVERY: Duration = Duration::from_millis(500);
const SESSION_SETTLE: Duration = Duration::from_secs(2);
const SESSION_STEADY: Duration = Duration::from_secs(10);
const FLUSH_LIMIT: Duration = Duration::from_secs(3);

pub(super) enum Save {
    State,
    Config,
    Reload,
    Session,
    Flush(Sender<()>),
}

pub(super) struct Saver {
    pub(super) queue: Sender<Save>,
    seen: Mutex<Option<SystemTime>>,
    checked: Mutex<Instant>,
    unsaved: AtomicU64,
}

impl Saver {
    pub(super) fn new() -> (Self, Receiver<Save>) {
        let (queue, requests) = unbounded();
        let saver = Self {
            queue,
            seen: Mutex::new(config_mtime()),
            checked: Mutex::new(Instant::now()),
            unsaved: AtomicU64::new(0),
        };
        (saver, requests)
    }
}

fn config_mtime() -> Option<SystemTime> {
    std::fs::metadata(Config::path())
        .and_then(|m| m.modified())
        .ok()
}

impl Services {
    pub fn config(&self) -> Arc<Config> {
        self.check_config();
        self.config.read().clone()
    }

    pub fn update_config(&self, f: impl FnOnce(&mut Config)) {
        let before = self.config.read().clone();
        self.update_config_silent(f);
        self.save_config();
        let now = self.config.read().clone();
        if before.appearance.icon_theme != now.appearance.icon_theme {
            self.themed_icons.lock().clear();
        }
        self.apply_search_rules(&now);
        if before.thumbnails != now.thumbnails
            || before.views != now.views
            || before.appearance != now.appearance
        {
            self.wake();
        }
    }

    fn apply_search_rules(&self, config: &Config) {
        if let Some(engine) = self.search_engine.get() {
            engine.set_rules(SearchRules::from_config(&config.search));
        }
    }

    pub fn update_config_silent(&self, f: impl FnOnce(&mut Config)) {
        self.saver.unsaved.fetch_add(1, Ordering::AcqRel);
        let mut guard = self.config.write();
        let mut next = (**guard).clone();
        f(&mut next);
        *guard = Arc::new(next);
    }

    pub fn save_config(&self) {
        let _ = self.saver.queue.send(Save::Config);
    }

    pub fn save_state(&self) {
        let _ = self.saver.queue.send(Save::State);
    }

    pub fn flush_saves(&self) {
        let (done, saved) = crossbeam_channel::bounded(1);
        if self.saver.queue.send(Save::Flush(done)).is_ok() {
            let _ = saved.recv_timeout(FLUSH_LIMIT);
        }
    }

    pub fn config_error(&self) -> Option<String> {
        self.config_error.lock().clone()
    }

    pub fn replace_config(&self) {
        let services = self.shared();
        self.background(move || {
            let path = Config::path();
            if let Err(error) = std::fs::copy(&path, tally_core::config::set_aside(&path)) {
                tracing::error!("keeping the old settings: {error}");
                return;
            }
            *services.config_error.lock() = None;
            services.save_config();
            services.wake();
        });
    }

    fn check_config(&self) {
        let mut checked = self.saver.checked.lock();
        if checked.elapsed() >= CHECK_EVERY {
            *checked = Instant::now();
            self.reread_config();
        }
    }

    pub fn reread_config(&self) {
        let _ = self.saver.queue.send(Save::Reload);
    }

    pub(super) fn run_saver(&self, requests: Receiver<Save>) {
        let steady = Instant::now() + SESSION_STEADY;
        let mut session: Option<Instant> = None;
        loop {
            let first = match session {
                Some(due) => match requests.recv_deadline(due) {
                    Ok(first) => first,
                    Err(RecvTimeoutError::Timeout) => {
                        session = None;
                        self.write_session();
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => return,
                },
                None => match requests.recv() {
                    Ok(first) => first,
                    Err(_) => return,
                },
            };
            let mut changed = false;
            let mut waiting = Vec::new();
            let (mut state, mut config, mut reload) = (false, false, false);
            let mut note = |save| match save {
                Save::State => state = true,
                Save::Config => config = true,
                Save::Reload => reload = true,
                Save::Session => changed = true,
                Save::Flush(done) => waiting.push(done),
            };
            let hurried = matches!(first, Save::Flush(_) | Save::Reload | Save::Session);
            note(first);
            if !hurried {
                let deadline = Instant::now() + SETTLE;
                while let Ok(next) = requests.recv_deadline(deadline) {
                    let flush = matches!(next, Save::Flush(_));
                    note(next);
                    if flush {
                        break;
                    }
                }
            }
            requests.try_iter().for_each(&mut note);
            if changed {
                session.get_or_insert((Instant::now() + SESSION_SETTLE).max(steady));
            }
            if state {
                let snapshot = self.state.lock().clone();
                snapshot.save();
            }
            if config {
                self.write_config();
            }
            if reload {
                self.reload_config();
            }
            for done in waiting {
                let _ = done.send(());
            }
        }
    }

    fn write_config(&self) {
        if self.config_error.lock().is_some() {
            return;
        }
        let pending = self.saver.unsaved.load(Ordering::Acquire);
        let config = self.config.read().clone();
        if let Err(error) = config.save() {
            tracing::error!("saving settings: {error:#}");
        }
        *self.saver.seen.lock() = config_mtime();
        self.saver.unsaved.fetch_sub(pending, Ordering::AcqRel);
    }

    fn reload_config(&self) {
        let current = config_mtime();
        if current == *self.saver.seen.lock() {
            return;
        }
        let loaded = Config::load();
        let error = loaded.error;
        let broken = error.is_some();
        if std::mem::replace(&mut *self.config_error.lock(), error).is_some() != broken {
            self.wake();
        }
        if broken {
            *self.saver.seen.lock() = current;
            return;
        }
        let mut config = self.config.write();
        if self.saver.unsaved.load(Ordering::Acquire) == 0 {
            let icon_theme_changed =
                config.appearance.icon_theme != loaded.config.appearance.icon_theme;
            let now = Arc::new(loaded.config);
            *config = now.clone();
            *self.saver.seen.lock() = current;
            drop(config);
            if icon_theme_changed {
                self.themed_icons.lock().clear();
            }
            self.apply_search_rules(&now);
            self.wake();
        }
    }
}
