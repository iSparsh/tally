use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use parking_lot::Mutex;
use rustix::event::{EventfdFlags, PollFd, PollFlags, eventfd, poll as wait};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use rustix::io::Errno;
use tally_core::location::Location;

use crate::state::Ui;

const INTERVAL: Duration = Duration::from_millis(250);
const BEFORE_ASKING: Duration = Duration::from_secs(2);
const READ_BUF_BYTES: usize = 64 * 1024;
const WATCHED_FOR: WatchFlags = WatchFlags::CREATE
    .union(WatchFlags::DELETE)
    .union(WatchFlags::MODIFY)
    .union(WatchFlags::CLOSE_WRITE)
    .union(WatchFlags::ATTRIB)
    .union(WatchFlags::MOVED_FROM)
    .union(WatchFlags::MOVED_TO)
    .union(WatchFlags::DELETE_SELF)
    .union(WatchFlags::MOVE_SELF)
    .union(WatchFlags::EXCL_UNLINK);
const REARRANGES: ReadFlags = ReadFlags::CREATE
    .union(ReadFlags::DELETE)
    .union(ReadFlags::MOVED_FROM)
    .union(ReadFlags::MOVED_TO)
    .union(ReadFlags::DELETE_SELF)
    .union(ReadFlags::MOVE_SELF);
const LOST: ReadFlags = ReadFlags::QUEUE_OVERFLOW.union(ReadFlags::UNMOUNT);

#[derive(Default)]
struct Known {
    outer: HashSet<PathBuf>,
    all: HashSet<PathBuf>,
}

#[derive(Default)]
pub struct Dirty {
    folders: HashMap<PathBuf, bool>,
    entries: HashMap<PathBuf, bool>,
    rescan: bool,
}

impl Dirty {
    fn is_empty(&self) -> bool {
        self.folders.is_empty() && self.entries.is_empty() && !self.rescan
    }
}

type Events = Arc<Mutex<Dirty>>;

struct Shared {
    files: HashSet<PathBuf>,
    known: Mutex<Known>,
    watches: Mutex<HashMap<i32, Vec<PathBuf>>>,
    dirty: Events,
}

pub struct Watched {
    inotify: Arc<OwnedFd>,
    stop: Arc<OwnedFd>,
    reader: Option<JoinHandle<()>>,
    armed: HashMap<PathBuf, i32>,
    shared: Arc<Shared>,
    wake: rune::Waker,
}

struct Arm {
    paths: HashSet<PathBuf>,
    outer: HashSet<PathBuf>,
    replaced: HashSet<PathBuf>,
    rescan: bool,
    shown: HashSet<PathBuf>,
    since: SystemTime,
}

pub struct Changes {
    arm: crossbeam_channel::Sender<Arm>,
    asked: HashSet<PathBuf>,
    events: Events,
    last: Instant,
    late: HashSet<u64>,
}

impl Changes {
    pub fn follow((mut watched, events): (Watched, Events)) -> Self {
        let (arm, requests) = crossbeam_channel::unbounded::<Arm>();
        std::thread::Builder::new()
            .name("tally-watch".into())
            .spawn(move || {
                for request in requests {
                    let mut paths = request.paths;
                    paths.extend(request.outer.iter().cloned());
                    *watched.shared.known.lock() = Known {
                        outer: request.outer,
                        all: paths.clone(),
                    };
                    let kept = watched.update(paths, &request.replaced, request.rescan);
                    watched.catch_up(request.shown, &kept, request.since);
                }
            })
            .ok();
        Self {
            arm,
            asked: HashSet::new(),
            events,
            last: Instant::now() - INTERVAL,
            late: HashSet::new(),
        }
    }

    fn update(
        &mut self,
        paths: HashSet<PathBuf>,
        outer: HashSet<PathBuf>,
        replaced: HashSet<PathBuf>,
        rescan: bool,
        shown: HashSet<PathBuf>,
    ) {
        if rescan || !replaced.is_empty() || paths != self.asked {
            self.asked = paths.clone();
            let _ = self.arm.send(Arm {
                paths,
                outer,
                replaced,
                rescan,
                shown,
                since: SystemTime::now() - BEFORE_ASKING,
            });
        }
    }
}

impl Shared {
    fn read(&self, inotify: &OwnedFd, buf: &mut [MaybeUninit<u8>]) -> rustix::io::Result<bool> {
        let mut reader = inotify::Reader::new(inotify.as_fd(), buf);
        let mut told = false;
        loop {
            match reader.next() {
                Ok(event) => {
                    let name = event
                        .file_name()
                        .map(|name| OsStr::from_bytes(name.to_bytes()));
                    told |= self.note(event.wd(), event.events(), name);
                }
                Err(Errno::INTR) => continue,
                Err(Errno::AGAIN) => return Ok(told),
                Err(e) => return Err(e),
            }
            if reader.is_buffer_empty() {
                return Ok(told);
            }
        }
    }

    fn note(&self, wd: i32, mask: ReadFlags, name: Option<&OsStr>) -> bool {
        if mask.intersects(LOST) {
            self.dirty.lock().rescan = true;
            return true;
        }
        let mut watches = self.watches.lock();
        if mask.contains(ReadFlags::IGNORED) {
            watches.remove(&wd);
            return false;
        }
        let Some(aliases) = watches.get(&wd) else {
            return false;
        };
        let moved = mask.intersects(REARRANGES);
        let known = self.known.lock();
        let mut dirty = self.dirty.lock();
        let mut told = false;
        for alias in aliases {
            let path = match name {
                Some(name) => alias.join(name),
                None => alias.clone(),
            };
            let above = known.outer.contains(&path)
                || path
                    .parent()
                    .is_some_and(|folder| known.outer.contains(folder));
            let watched = known.all.contains(&path);
            if above && !(moved && watched) {
                continue;
            }
            told = true;
            if watched || mask.contains(ReadFlags::ISDIR) || self.files.contains(&path) {
                *dirty.entries.entry(path).or_default() |= moved;
            } else if let Some(folder) = path.parent() {
                match dirty.folders.get_mut(folder) {
                    Some(rearranged) => *rearranged |= moved,
                    None => {
                        dirty.folders.insert(folder.to_owned(), moved);
                    }
                }
            }
        }
        told
    }
}

fn listen(inotify: &OwnedFd, stop: &OwnedFd, shared: &Shared, wake: &rune::Waker) {
    let mut buf = [MaybeUninit::<u8>::uninit(); READ_BUF_BYTES];
    loop {
        let mut fds = [
            PollFd::new(inotify, PollFlags::IN),
            PollFd::new(stop, PollFlags::IN),
        ];
        match wait(&mut fds, None) {
            Ok(_) => {}
            Err(Errno::INTR) => continue,
            Err(_) => break,
        }
        if !fds[1].revents().is_empty() {
            return;
        }
        match shared.read(inotify, &mut buf) {
            Ok(true) => wake(),
            Ok(false) => {}
            Err(_) => break,
        }
    }
    shared.dirty.lock().rescan = true;
    wake();
}

impl Watched {
    pub fn new(wake: rune::Waker) -> std::io::Result<(Self, Events)> {
        let inotify = Arc::new(inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?);
        let stop = Arc::new(eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?);
        let events = Events::default();
        let shared = Arc::new(Shared {
            files: HashSet::from([
                tally_core::xdg::bookmarks_path(),
                tally_core::recent::xbel_path(),
                tally_core::config::Config::path(),
                tally_core::plugins::state_path(),
                tally_core::plugins::plugins_dir(),
                tally_core::plugins::scripts_dir(),
            ]),
            known: Mutex::default(),
            watches: Mutex::default(),
            dirty: events.clone(),
        });
        let reader = std::thread::Builder::new()
            .name("tally-inotify".into())
            .spawn({
                let (inotify, stop) = (inotify.clone(), stop.clone());
                let (shared, wake) = (shared.clone(), wake.clone());
                move || listen(&inotify, &stop, &shared, &wake)
            })?;
        let watched = Self {
            inotify,
            stop,
            reader: Some(reader),
            armed: HashMap::new(),
            shared,
            wake,
        };
        Ok((watched, events))
    }

    fn arm(&mut self, path: PathBuf) {
        let mut watches = self.shared.watches.lock();
        if let Ok(wd) = inotify::add_watch(&*self.inotify, &path, WATCHED_FOR) {
            watches.entry(wd).or_default().push(path.clone());
            self.armed.insert(path, wd);
        }
    }

    fn disarm(&mut self, path: &PathBuf) {
        let Some(wd) = self.armed.remove(path) else {
            return;
        };
        let mut watches = self.shared.watches.lock();
        let Some(aliases) = watches.get_mut(&wd) else {
            return;
        };
        aliases.retain(|alias| alias != path);
        if aliases.is_empty() {
            watches.remove(&wd);
            let _ = inotify::remove_watch(&*self.inotify, wd);
        }
    }

    fn update(
        &mut self,
        paths: HashSet<PathBuf>,
        replaced: &HashSet<PathBuf>,
        rescan: bool,
    ) -> HashSet<PathBuf> {
        let dropped: Vec<PathBuf> = self
            .armed
            .keys()
            .filter(|path| rescan || !paths.contains(*path) || replaced.contains(*path))
            .cloned()
            .collect();
        for path in &dropped {
            self.disarm(path);
        }
        let kept = self.armed.keys().cloned().collect();
        for path in paths {
            if !self.armed.contains_key(&path) {
                self.arm(path);
            }
        }
        kept
    }

    fn catch_up(&self, shown: HashSet<PathBuf>, kept: &HashSet<PathBuf>, since: SystemTime) {
        let mut told = false;
        for path in shown {
            let changed = || std::fs::metadata(&path).and_then(|folder| folder.modified());
            if kept.contains(&path) || changed().is_ok_and(|at| at < since) {
                continue;
            }
            self.shared.dirty.lock().entries.entry(path).or_default();
            told = true;
        }
        if told {
            (self.wake)();
        }
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        let _ = rustix::io::write(&*self.stop, &1u64.to_ne_bytes());
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

pub fn poll(s: &mut Ui, tx: &mut rune::Tx, changed: bool) -> bool {
    let Some(changes) = s.changes.as_mut() else {
        return false;
    };
    if !changed && changes.events.lock().is_empty() {
        return false;
    }

    let bookmarks = tally_core::xdg::bookmarks_path();
    let recent = tally_core::recent::xbel_path();
    let trash = tally_core::trash::home_trash().join("files");
    let mut paths = HashSet::new();
    let mut outer = HashSet::new();
    let mut folders = Vec::new();
    let mut seen = HashSet::new();
    let settings = tally_core::config::Config::path();
    let plugins_state = tally_core::plugins::state_path();
    let plugins_dir = tally_core::plugins::plugins_dir();
    let scripts_dir = tally_core::plugins::scripts_dir();
    let kept = [&bookmarks, &settings, &plugins_state];
    paths.extend(
        kept.into_iter()
            .filter_map(|file| file.parent())
            .map(PathBuf::from),
    );
    paths.extend(s.services.plugins().watched_dirs().iter().cloned());
    let mut add_folder = |id: u64, path: PathBuf, is_recent: bool, loading: bool| {
        if let Some(parent) = path.parent() {
            paths.insert(parent.to_owned());
            outer.extend(parent.ancestors().skip(1).map(PathBuf::from));
        }
        paths.insert(path.clone());
        if seen.insert((id, path.clone())) {
            folders.push((id, path, is_recent, loading));
        }
    };
    for pane in s.tabs.iter().flat_map(|tab| &tab.panes) {
        if pane.search.is_some() {
            continue;
        }
        let path = match &pane.location {
            Location::Local(p) => p.clone(),
            Location::Recent => match recent.parent() {
                Some(folder) => folder.to_owned(),
                None => continue,
            },
            Location::Trash => trash.clone(),
            _ => continue,
        };
        add_folder(pane.id, path, pane.location.is_recent(), pane.loading);
        if pane.view == tally_core::config::ViewMode::Miller {
            for column in &pane.miller {
                if let Some(path) = column.location.native_path() {
                    add_folder(pane.id, path.to_path_buf(), false, column.loading);
                }
            }
        }
    }
    outer.retain(|path| !paths.contains(path));
    let caught_up = folders
        .iter()
        .any(|(id, .., loading)| !loading && changes.late.contains(id));
    let shown = folders.iter().map(|(_, path, ..)| path.clone()).collect();
    if changes.events.lock().is_empty() && !caught_up {
        changes.update(paths, outer, HashSet::new(), false, shown);
        return false;
    }
    if let Some(delay) = INTERVAL.checked_sub(changes.last.elapsed()) {
        tx.wake_after(delay);
        return false;
    }
    changes.last = Instant::now();
    let Dirty {
        folders: contents,
        entries,
        rescan: all,
    } = std::mem::take(&mut *changes.events.lock());
    let mut dirty = HashSet::new();
    let mut around = HashSet::new();
    let mut replaced = HashSet::new();
    let mut pins = false;
    let mut edited = false;
    let mut plugins_changed = false;
    let mut recents = false;
    let mut moved = Vec::new();
    for (folder, rearm) in contents {
        plugins_changed |= folder.starts_with(&plugins_dir) || folder.starts_with(&scripts_dir);
        if rearm && let Some(outer) = folder.parent() {
            around.insert(outer.to_owned());
        }
        dirty.insert(folder);
    }
    for (path, rearm) in entries {
        if rearm && (paths.contains(&path) || outer.contains(&path)) {
            let within = paths.iter().chain(&outer).filter(|p| p.starts_with(&path));
            replaced.extend(within.cloned());
        }
        if rearm && s.folder_tree_ready {
            moved.push(path.clone());
        }
        pins |= path == bookmarks;
        edited |= path == settings;
        plugins_changed |= path == plugins_state
            || path.starts_with(&plugins_dir)
            || path.starts_with(&scripts_dir);
        recents |= path == recent;
        if let Some(dir) = path.parent() {
            if rearm && let Some(outer) = dir.parent() {
                around.insert(outer.to_owned());
            }
            dirty.insert(dir.to_owned());
        }
        dirty.insert(path);
    }
    changes.update(paths, outer, replaced.clone(), all, shown);
    if pins || all {
        s.services.refresh_places();
    }
    if edited || all {
        s.services.reread_config();
    }
    if plugins_changed || all {
        s.services.refresh_plugins();
    }
    let mut late = std::mem::take(&mut changes.late);
    let mut stale = Vec::new();
    for (id, path, is_recent, loading) in folders {
        let touched = if is_recent {
            recents
        } else {
            dirty.contains(&path) || around.contains(&path) || replaced.contains(&path)
        };
        if !(all || touched || late.remove(&id)) {
            continue;
        }
        if loading {
            changes.late.insert(id);
        } else if !stale.contains(&id) {
            stale.push(id);
        }
    }
    crate::actions::refresh_folder_tree(s, moved);
    let config = s.services.config();
    for id in &stale {
        s.start_pane_listing(*id, &config);
    }
    !stale.is_empty()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    const DIRS: usize = 300;
    const STORM: usize = 10_000;
    const PAST_ONE_READ: usize = 5_000;

    type Woken = crossbeam_channel::Receiver<()>;

    fn watching() -> (Watched, Events, Woken) {
        let (wake, woken) = crossbeam_channel::unbounded();
        let (watched, events) = Watched::new(Arc::new(move || {
            let _ = wake.send(());
        }))
        .unwrap();
        (watched, events, woken)
    }

    fn until(events: &Events, woken: &Woken, done: impl Fn(&Dirty) -> bool) -> Dirty {
        let mut all = Dirty::default();
        loop {
            let taken = std::mem::take(&mut *events.lock());
            all.folders.extend(taken.folders);
            all.entries.extend(taken.entries);
            all.rescan |= taken.rescan;
            if done(&all) {
                return all;
            }
            woken.recv().unwrap();
        }
    }

    fn only(path: &std::path::Path) -> HashSet<PathBuf> {
        HashSet::from([path.to_owned()])
    }

    fn kernel_watches(watched: &Watched) -> usize {
        let fd = std::os::fd::AsRawFd::as_raw_fd(&*watched.inotify);
        std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}"))
            .unwrap()
            .lines()
            .filter(|line| line.starts_with("inotify wd:"))
            .count()
    }

    #[test]
    fn a_change_made_before_the_watch_began_is_still_told() {
        let dir = tempfile::tempdir().unwrap();
        let [fresh, still, kept, gone] =
            ["fresh", "still", "kept", "gone"].map(|name| dir.path().join(name));
        let since = SystemTime::now() - BEFORE_ASKING;
        for folder in [&fresh, &still, &kept] {
            std::fs::create_dir(folder).unwrap();
        }
        let old = std::fs::File::open(&still).unwrap();
        old.set_modified(since - BEFORE_ASKING).unwrap();
        let (watched, events, _woken) = watching();
        let shown = HashSet::from([fresh.clone(), still, kept.clone(), gone.clone()]);
        watched.catch_up(shown, &HashSet::from([kept]), since);
        let told: HashSet<_> = events.lock().entries.keys().cloned().collect();
        assert_eq!(told, HashSet::from([fresh, gone]));
    }

    #[test]
    fn notices_a_rename_made_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let before = dir.path().join("before");
        std::fs::write(&before, b"a").unwrap();
        let (mut watched, events, woken) = watching();
        watched.update(only(dir.path()), &HashSet::new(), false);
        std::fs::rename(before, dir.path().join("after")).unwrap();
        until(&events, &woken, |d| {
            d.folders.get(dir.path()) == Some(&true)
        });
    }

    #[test]
    fn keeps_watching_a_folder_replaced_during_its_lifetime() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        let (mut watched, events, woken) = watching();
        let folders = HashSet::from([root.path().to_owned(), folder.clone()]);
        watched.shared.known.lock().all = folders.clone();
        watched.update(folders.clone(), &HashSet::new(), false);
        std::fs::rename(&folder, root.path().join("old")).unwrap();
        std::fs::create_dir(&folder).unwrap();
        let changed = until(&events, &woken, |d| d.entries.contains_key(&folder));
        let replaced = changed.entries.into_keys().collect();
        watched.update(folders, &replaced, false);
        std::fs::write(folder.join("late"), b"new").unwrap();
        until(&events, &woken, |d| d.folders.contains_key(&folder));
    }

    #[test]
    fn a_deleted_folder_lets_go_of_its_watch_and_takes_a_new_one() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        let (mut watched, events, woken) = watching();
        watched.shared.known.lock().all = only(&folder);
        watched.update(only(&folder), &HashSet::new(), false);
        std::fs::remove_dir(&folder).unwrap();
        until(&events, &woken, |d| d.entries.get(&folder) == Some(&true));
        watched.update(only(&folder), &only(&folder), false);
        assert!(watched.armed.is_empty());
        std::fs::create_dir(&folder).unwrap();
        watched.update(only(&folder), &HashSet::new(), false);
        std::fs::write(folder.join("back"), b"new").unwrap();
        until(&events, &woken, |d| d.folders.contains_key(&folder));
    }

    #[test]
    fn a_folder_that_cannot_be_read_does_not_stop_the_others() {
        let root = tempfile::tempdir().unwrap();
        let open = root.path().join("open");
        let shut = root.path().join("shut");
        std::fs::create_dir(&open).unwrap();
        std::fs::create_dir(&shut).unwrap();
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&shut).is_ok() {
            return;
        }
        let (mut watched, events, woken) = watching();
        let both = HashSet::from([open.clone(), shut.clone()]);
        watched.update(both.clone(), &HashSet::new(), false);
        assert_eq!(watched.armed.keys().collect::<Vec<_>>(), [&open]);
        std::fs::write(open.join("new"), b"new").unwrap();
        until(&events, &woken, |d| d.folders.contains_key(&open));
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o700)).unwrap();
        watched.update(both, &HashSet::new(), false);
        std::fs::write(shut.join("new"), b"new").unwrap();
        until(&events, &woken, |d| d.folders.contains_key(&shut));
    }

    #[test]
    fn a_folder_and_a_link_to_it_are_both_told_until_each_is_dropped() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        let link = root.path().join("link");
        std::fs::create_dir(&real).unwrap();
        symlink(&real, &link).unwrap();
        let (mut watched, events, woken) = watching();
        watched.update(
            HashSet::from([real.clone(), link.clone()]),
            &HashSet::new(),
            false,
        );
        std::fs::write(real.join("first"), b"new").unwrap();
        until(&events, &woken, |d| {
            d.folders.contains_key(&real) && d.folders.contains_key(&link)
        });
        watched.update(only(&link), &HashSet::new(), false);
        assert_eq!(kernel_watches(&watched), 1);
        std::fs::write(real.join("second"), b"new").unwrap();
        until(&events, &woken, |d| d.folders.contains_key(&link));
    }

    #[test]
    fn many_folders_are_watched_and_then_all_let_go() {
        let root = tempfile::tempdir().unwrap();
        let folders: HashSet<PathBuf> =
            (0..DIRS).map(|i| root.path().join(i.to_string())).collect();
        for folder in &folders {
            std::fs::create_dir(folder).unwrap();
        }
        let (mut watched, events, woken) = watching();
        watched.update(folders.clone(), &HashSet::new(), false);
        assert_eq!(kernel_watches(&watched), DIRS);
        for folder in &folders {
            std::fs::write(folder.join("new"), b"new").unwrap();
        }
        until(&events, &woken, |d| d.folders.len() == DIRS);
        watched.update(HashSet::new(), &HashSet::new(), false);
        assert_eq!(kernel_watches(&watched), 0);
        assert!(watched.shared.watches.lock().is_empty());
    }

    #[test]
    fn a_flood_of_new_files_marks_their_folder_once() {
        let root = tempfile::tempdir().unwrap();
        let (mut watched, events, woken) = watching();
        watched.update(only(root.path()), &HashSet::new(), false);
        for i in 0..STORM {
            symlink("nowhere", root.path().join(i.to_string())).unwrap();
        }
        let last = root.path().join("last");
        std::fs::create_dir(&last).unwrap();
        let told = until(&events, &woken, |d| d.entries.contains_key(&last));
        assert!(!told.rescan);
        assert_eq!(told.folders.into_keys().collect::<Vec<_>>(), [root.path()]);
        assert_eq!(told.entries.len(), 1);
    }

    #[test]
    fn asks_for_a_rescan_when_the_kernel_drops_events() {
        let queue: usize = std::fs::read_to_string("/proc/sys/fs/inotify/max_queued_events")
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let root = tempfile::tempdir().unwrap();
        let (mut watched, events, woken) = watching();
        watched.update(only(root.path()), &HashSet::new(), false);
        let held = watched.shared.watches.lock();
        for i in 0..queue + PAST_ONE_READ {
            symlink("nowhere", root.path().join(i.to_string())).unwrap();
        }
        drop(held);
        until(&events, &woken, |d| d.rescan);
    }

    #[test]
    fn dropping_stops_the_reader() {
        let root = tempfile::tempdir().unwrap();
        let wake: rune::Waker = Arc::new(|| {});
        let (mut watched, _events) = Watched::new(wake.clone()).unwrap();
        watched.update(only(root.path()), &HashSet::new(), false);
        drop(watched);
        assert_eq!(Arc::strong_count(&wake), 1);
    }
}
