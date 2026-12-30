use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustix::event::{EventfdFlags, PollFd, PollFlags, Timespec, eventfd, poll};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use rustix::io::Errno;

const QUIET: Duration = Duration::from_millis(150);
const CAP: Duration = Duration::from_secs(1);
const GAP: Duration = Duration::from_secs(1);
const DRAIN_STEP: Duration = Duration::from_millis(100);
const READ_BUF_BYTES: usize = 65536;
const READ_BATCH_LIMIT: usize = 16;
const DOT_HIDDEN: &[u8] = b".hidden";

fn watch_flags() -> WatchFlags {
    WatchFlags::CREATE
        | WatchFlags::DELETE
        | WatchFlags::MOVED_FROM
        | WatchFlags::MOVED_TO
        | WatchFlags::DELETE_SELF
        | WatchFlags::MOVE_SELF
        | WatchFlags::DONT_FOLLOW
        | WatchFlags::ONLYDIR
}

#[derive(Default)]
pub(crate) struct Delta {
    pub dirs: BTreeSet<PathBuf>,
    pub resets: BTreeSet<PathBuf>,
    pub overflow: bool,
    pub failed: bool,
}

impl Delta {
    pub(crate) fn is_empty(&self) -> bool {
        self.dirs.is_empty() && self.resets.is_empty() && !self.overflow && !self.failed
    }
}

#[derive(Default, Clone, Copy)]
struct Burst {
    any: bool,
    urgent: bool,
}

struct WatchState {
    fd: Option<Arc<OwnedFd>>,
    dirs: HashMap<i32, PathBuf>,
    paths: BTreeMap<PathBuf, i32>,
    retired: HashSet<i32>,
    delta: Delta,
}

pub(crate) struct WatchCore {
    root: PathBuf,
    show_hidden: bool,
    state: Mutex<WatchState>,
    reader_lock: Mutex<()>,
    stopped: AtomicBool,
    unmounted: AtomicBool,
    dirty: AtomicBool,
    exhausted: AtomicBool,
}

pub(crate) struct Watch {
    pub(crate) core: Arc<WatchCore>,
    stop: Option<Arc<OwnedFd>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Watch {
    pub(crate) fn new(root: &Path, show_hidden: bool) -> Self {
        let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)
            .ok()
            .map(Arc::new);
        let stop = eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)
            .ok()
            .map(Arc::new);
        let failed = fd.is_none() || stop.is_none();
        let core = Arc::new(WatchCore {
            root: root.to_path_buf(),
            show_hidden,
            reader_lock: Mutex::new(()),
            stopped: AtomicBool::new(false),
            unmounted: AtomicBool::new(false),
            dirty: AtomicBool::new(false),
            exhausted: AtomicBool::new(false),
            state: Mutex::new(WatchState {
                fd: fd.clone(),
                dirs: HashMap::new(),
                paths: BTreeMap::new(),
                retired: HashSet::new(),
                delta: Delta {
                    failed,
                    ..Delta::default()
                },
            }),
        });
        let mut watch = Self {
            core,
            stop: stop.clone(),
            handle: None,
        };
        if let (Some(fd), Some(stop)) = (fd, stop) {
            let _ = watch.core.arm(Path::new(""));
            let core = Arc::clone(&watch.core);
            watch.handle = std::thread::Builder::new()
                .name("tally-search-watch".into())
                .spawn(move || pump(core, fd, stop))
                .ok();
        }
        watch
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.core.stopped.store(true, Ordering::Release);
        if let Some(stop) = &self.stop {
            let _ = rustix::io::write(stop, &1u64.to_ne_bytes());
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let mut state = self
            .core
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.fd.take();
        state.paths.clear();
        state.dirs.clear();
    }
}

impl WatchCore {
    pub(crate) fn unmounted(&self) -> bool {
        self.unmounted.load(Ordering::Acquire)
    }

    pub(crate) fn has_pending(&self) -> bool {
        self.dirty.load(Ordering::Acquire)
    }

    pub(crate) fn exhausted(&self) -> bool {
        self.exhausted.load(Ordering::Acquire)
    }

    pub(crate) fn arm(&self, rel: &Path) -> bool {
        if self.stopped.load(Ordering::Acquire) || self.exhausted.load(Ordering::Acquire) {
            return false;
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.arm_locked(rel, &mut state)
    }

    pub(crate) fn arm_batch<'a>(
        &self,
        paths: impl Iterator<Item = (&'a Path, &'a mut bool)>,
        cancel: &AtomicBool,
    ) {
        if self.stopped.load(Ordering::Acquire) || self.exhausted.load(Ordering::Acquire) {
            for (_, failed) in paths {
                *failed = true;
            }
            return;
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (rel, failed) in paths {
            if cancel.load(Ordering::Relaxed) || self.stopped.load(Ordering::Acquire) {
                break;
            }
            if self.exhausted.load(Ordering::Acquire) {
                *failed = true;
                continue;
            }
            *failed = !self.arm_locked(rel, &mut state);
        }
    }

    fn arm_locked(&self, rel: &Path, state: &mut WatchState) -> bool {
        if state.paths.contains_key(rel) {
            return true;
        }
        if self.exhausted.load(Ordering::Acquire) {
            return false;
        }
        let Some(fd) = state.fd.as_ref() else {
            return false;
        };
        let target = if rel.as_os_str().is_empty() {
            self.root.clone()
        } else {
            self.root.join(rel)
        };
        match inotify::add_watch(fd, &target, watch_flags()) {
            Ok(wd) => {
                if let Some(old) = state.dirs.insert(wd, rel.to_path_buf()) {
                    state.paths.remove(&old);
                }
                state.paths.insert(rel.to_path_buf(), wd);
                true
            }
            Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) if !rel.as_os_str().is_empty() => true,
            Err(Errno::NOSPC | Errno::NOMEM) => {
                self.exhausted.store(true, Ordering::Release);
                false
            }
            Err(_) => {
                state.delta.dirs.insert(rel.to_path_buf());
                false
            }
        }
    }

    pub(crate) fn forget(&self, rel: &Path) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let gone: Vec<_> = state
            .paths
            .range(rel.to_path_buf()..)
            .take_while(|(path, _)| path.starts_with(rel))
            .map(|(path, _)| path.clone())
            .collect();
        for path in gone {
            if let Some(wd) = state.paths.remove(&path) {
                state.dirs.remove(&wd);
                if let Some(fd) = &state.fd
                    && inotify::remove_watch(fd, wd).is_ok()
                {
                    state.retired.insert(wd);
                }
            }
        }
    }

    pub(crate) fn report(&self, rel: &Path) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.delta.dirs.insert(rel.to_path_buf());
        self.mark_dirty();
    }

    pub(crate) fn drain(&self) -> Delta {
        let _ = self.read_burst();
        self.dirty.store(false, Ordering::Release);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut delta = std::mem::take(&mut state.delta);
        if delta.overflow {
            delta.dirs.extend(state.paths.keys().cloned());
            delta.dirs.insert(PathBuf::new());
        }
        delta
    }

    fn read_burst(&self) -> Burst {
        let _reader = self
            .reader_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let fd = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.fd.clone()
        };
        let Some(fd) = fd else {
            return Burst::default();
        };
        let mut out = Burst::default();
        let mut buf = [MaybeUninit::<u8>::uninit(); READ_BUF_BYTES];
        let mut moves: HashMap<u32, PathBuf> = HashMap::new();
        for _ in 0..READ_BATCH_LIMIT {
            let mut reader = inotify::Reader::new(fd.as_fd(), &mut buf);
            let mut read_any = false;
            loop {
                match reader.next() {
                    Ok(event) => {
                        read_any = true;
                        let mut state = self
                            .state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let got = self.ingest_event(
                            &mut state,
                            &mut moves,
                            event.wd(),
                            event.events(),
                            event.cookie(),
                            event.file_name().map(|c| c.to_bytes()).unwrap_or(&[]),
                        );
                        out.any |= got.any;
                        out.urgent |= got.urgent;
                    }
                    Err(Errno::AGAIN) => {
                        if !read_any {
                            return out;
                        }
                        break;
                    }
                    Err(Errno::INTR) => continue,
                    Err(_) => {
                        self.mark_failed();
                        return Burst {
                            any: true,
                            urgent: true,
                        };
                    }
                }
            }
            if !read_any {
                break;
            }
        }
        out
    }

    fn ingest_event(
        &self,
        state: &mut WatchState,
        moves: &mut HashMap<u32, PathBuf>,
        wd: i32,
        mask: ReadFlags,
        cookie: u32,
        name: &[u8],
    ) -> Burst {
        let mut out = Burst::default();
        if mask.contains(ReadFlags::QUEUE_OVERFLOW) {
            state.delta.overflow = true;
            return Burst {
                any: true,
                urgent: true,
            };
        }
        if mask.contains(ReadFlags::IGNORED) && state.retired.remove(&wd) {
            return out;
        }
        if state.retired.contains(&wd) {
            return out;
        }
        let Some(rel) = state.dirs.get(&wd).cloned() else {
            return out;
        };
        if mask.contains(ReadFlags::UNMOUNT) {
            self.unmounted.store(true, Ordering::Release);
            out.urgent = true;
        }
        if mask.intersects(ReadFlags::IGNORED | ReadFlags::UNMOUNT) {
            state.dirs.remove(&wd);
            state.paths.remove(&rel);
            if rel.as_os_str().is_empty() || mask.contains(ReadFlags::UNMOUNT) {
                state.delta.failed = true;
                out.urgent = true;
            }
        }
        if mask.intersects(
            ReadFlags::DELETE_SELF | ReadFlags::MOVE_SELF | ReadFlags::IGNORED | ReadFlags::UNMOUNT,
        ) {
            state.delta.resets.insert(rel.clone());
            state
                .delta
                .dirs
                .insert(rel.parent().unwrap_or(Path::new("")).to_path_buf());
            if rel.as_os_str().is_empty() {
                state.delta.failed = true;
                out.urgent = true;
            }
            out.any = true;
            return out;
        }
        let is_dot_hidden = name == DOT_HIDDEN;
        if !self.show_hidden && name.first() == Some(&b'.') {
            if is_dot_hidden {
                state.delta.dirs.insert(rel);
                out.any = true;
            }
            return out;
        }
        let structural =
            ReadFlags::CREATE | ReadFlags::DELETE | ReadFlags::MOVED_FROM | ReadFlags::MOVED_TO;
        if mask.intersects(structural) || is_dot_hidden {
            state.delta.dirs.insert(rel.clone());
            out.any = true;
            if mask.contains(ReadFlags::ISDIR) && mask.intersects(structural) && !name.is_empty() {
                state.delta.resets.insert(rel.join(OsStr::from_bytes(name)));
            }
            if cookie != 0 && mask.contains(ReadFlags::MOVED_FROM) {
                moves.insert(cookie, rel);
            } else if cookie != 0
                && mask.contains(ReadFlags::MOVED_TO)
                && let Some(from) = moves.remove(&cookie)
            {
                state.delta.dirs.insert(from);
            }
        }
        out
    }

    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Release);
    }

    pub(crate) fn mark_failed(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.delta.failed = true;
        self.dirty.store(true, Ordering::Release);
    }
}

enum Wait {
    Ready,
    Timeout,
    Stop,
    Failed,
}

fn to_timespec(duration: Duration) -> Timespec {
    Timespec {
        tv_sec: duration.as_secs() as i64,
        tv_nsec: duration.subsec_nanos() as i64,
    }
}

fn wait_watch(fd: &OwnedFd, stop: &OwnedFd, timeout: Option<Duration>) -> Wait {
    let ts = timeout.map(to_timespec);
    loop {
        let mut fds = [
            PollFd::new(fd, PollFlags::IN),
            PollFd::new(stop, PollFlags::IN),
        ];
        match poll(&mut fds, ts.as_ref()) {
            Ok(0) => return Wait::Timeout,
            Ok(_) => {
                if !fds[1].revents().is_empty() {
                    return Wait::Stop;
                }
                if fds[0]
                    .revents()
                    .intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL)
                {
                    return Wait::Failed;
                }
                return Wait::Ready;
            }
            Err(Errno::INTR) => continue,
            Err(_) => return Wait::Failed,
        }
    }
}

fn wait_stop(stop: &OwnedFd, timeout: Duration) -> bool {
    let ts = to_timespec(timeout.clamp(Duration::from_millis(1), CAP));
    loop {
        let mut fds = [PollFd::new(stop, PollFlags::IN)];
        match poll(&mut fds, Some(&ts)) {
            Ok(0) => return false,
            Ok(_) => return !fds[0].revents().is_empty(),
            Err(Errno::INTR) => continue,
            Err(_) => return true,
        }
    }
}

fn due(first: Instant, latest: Instant, last: Instant) -> Instant {
    (latest + QUIET).min(first + CAP).max(last + GAP)
}

fn pump(core: Arc<WatchCore>, fd: Arc<OwnedFd>, stop: Arc<OwnedFd>) {
    let mut last_signal: Option<Instant> = None;
    loop {
        match wait_watch(&fd, &stop, None) {
            Wait::Stop => return,
            Wait::Failed => {
                core.mark_failed();
                return;
            }
            Wait::Timeout => continue,
            Wait::Ready => {}
        }
        let burst = core.read_burst();
        if !burst.any {
            continue;
        }
        let now = Instant::now();
        let ready = last_signal.is_none_or(|at| now.saturating_duration_since(at) >= GAP);
        if burst.urgent || ready {
            core.mark_dirty();
            last_signal = Some(now);
            continue;
        }
        let first = now;
        let mut latest = now;
        let Some(last) = last_signal else {
            continue;
        };
        loop {
            let now = Instant::now();
            let target = due(first, latest, last);
            if now >= target {
                break;
            }
            let left = target.saturating_duration_since(now);
            if now < last + GAP {
                if wait_stop(&stop, left.min(DRAIN_STEP)) {
                    return;
                }
                let more = core.read_burst();
                if more.any {
                    latest = Instant::now();
                    if more.urgent {
                        break;
                    }
                }
            } else {
                match wait_watch(&fd, &stop, Some(left)) {
                    Wait::Stop => return,
                    Wait::Failed => {
                        core.mark_failed();
                        return;
                    }
                    Wait::Timeout => break,
                    Wait::Ready => {
                        let more = core.read_burst();
                        if more.any {
                            latest = Instant::now();
                            if more.urgent {
                                break;
                            }
                        }
                    }
                }
            }
        }
        let _ = core.read_burst();
        core.mark_dirty();
        last_signal = Some(Instant::now());
    }
}
