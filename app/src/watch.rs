use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use parking_lot::Mutex;
use rustix::event::{EventfdFlags, PollFd, PollFlags, eventfd, poll as wait};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use rustix::io::Errno;
use tally_core::listing::INCREMENTAL_LIMIT;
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

struct FolderChanges {
    rearranged: bool,
    names: Option<HashSet<OsString>>,
}

#[derive(Default)]
pub struct Dirty {
    folders: HashMap<PathBuf, FolderChanges>,
    entries: HashMap<PathBuf, bool>,
    rescan: bool,
}

impl Dirty {
    fn child(&mut self, path: &Path, moved: bool) {
        let Some(folder) = path.parent() else {
            return;
        };
        let change = match self.folders.get_mut(folder) {
            Some(change) => change,
            None => self
                .folders
                .entry(folder.to_owned())
                .or_insert_with(|| FolderChanges {
                    rearranged: false,
                    names: Some(HashSet::new()),
                }),
        };
        change.rearranged |= moved;
        let Some(names) = &mut change.names else {
            return;
        };
        let Some(name) = path.file_name() else {
            change.names = None;
            return;
        };
        if names.contains(name) {
            return;
        }
        if names.len() == INCREMENTAL_LIMIT {
            change.names = None;
        } else {
            names.insert(name.to_owned());
        }
    }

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
            if name.is_none()
                || watched
                || mask.contains(ReadFlags::ISDIR)
                || self.files.contains(&path)
            {
                *dirty.entries.entry(path).or_default() |= moved;
            } else {
                dirty.child(&path, moved);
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
        let mut wanted: Vec<PathBuf> = paths
            .into_iter()
            .filter(|path| !self.armed.contains_key(path))
            .collect();
        wanted.sort_unstable();
        for path in wanted {
            self.arm(path);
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Local,
    Recent,
    Other,
}

pub fn poll(s: &mut Ui, tx: &mut rune::Tx, changed: bool) -> bool {
    let Some(changes) = s.changes.as_mut() else {
        return false;
    };
    if !changed && changes.late.is_empty() && changes.events.lock().is_empty() {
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
    let mut add_folder = |id: u64, path: PathBuf, view: View, loading: bool| {
        if let Some(parent) = path.parent() {
            paths.insert(parent.to_owned());
            outer.extend(parent.ancestors().skip(1).map(PathBuf::from));
        }
        paths.insert(path.clone());
        if seen.insert((id, path.clone())) {
            folders.push((id, path, view, loading));
        }
    };
    for pane in s.tabs.iter().flat_map(|tab| &tab.panes) {
        if pane.search.is_some() {
            continue;
        }
        let (path, view) = match &pane.location {
            Location::Local(p) => (p.clone(), View::Local),
            Location::Recent => match recent.parent() {
                Some(folder) => (folder.to_owned(), View::Recent),
                None => continue,
            },
            Location::Trash => (trash.clone(), View::Other),
            _ => continue,
        };
        add_folder(pane.id, path, view, pane.loading);
        if pane.view == tally_core::config::ViewMode::Miller {
            for column in &pane.miller {
                if let Some(path) = column.location.native_path() {
                    add_folder(pane.id, path.to_path_buf(), View::Other, column.loading);
                }
            }
        }
    }
    outer.retain(|path| !paths.contains(path));
    changes
        .late
        .retain(|id| folders.iter().any(|(pane, ..)| pane == id));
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
    let mut dirty = std::mem::take(&mut *changes.events.lock());
    let all = dirty.rescan;
    let entries = std::mem::take(&mut dirty.entries);
    let mut around = HashSet::new();
    let mut replaced = HashSet::new();
    let mut pins = false;
    let mut edited = false;
    let mut plugins_changed = false;
    let mut recents = false;
    let mut moved = Vec::new();
    for (path, &rearm) in &entries {
        dirty.child(path, rearm);
        if rearm && (paths.contains(path) || outer.contains(path)) {
            let within = paths.iter().chain(&outer).filter(|p| p.starts_with(path));
            replaced.extend(within.cloned());
        }
        if rearm && s.folder_tree_ready {
            moved.push(path.clone());
        }
        pins |= path == &bookmarks;
        edited |= path == &settings;
        plugins_changed |= path == &plugins_state
            || path.starts_with(&plugins_dir)
            || path.starts_with(&scripts_dir);
        recents |= path == &recent;
    }
    for (folder, change) in &dirty.folders {
        plugins_changed |= folder.starts_with(&plugins_dir) || folder.starts_with(&scripts_dir);
        if change.rearranged
            && let Some(parent) = folder.parent()
        {
            around.insert(parent.to_owned());
        }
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
    let mut stale = HashMap::new();
    for (id, path, view, loading) in folders {
        let contents = dirty.folders.get(&path);
        let full = all
            || late.remove(&id)
            || match view {
                View::Recent => recents,
                _ => {
                    entries.contains_key(&path)
                        || around.contains(&path)
                        || replaced.contains(&path)
                }
            };
        if !full && (view == View::Recent || contents.is_none()) {
            continue;
        }
        if loading {
            changes.late.insert(id);
            continue;
        }
        let names = contents
            .filter(|_| view == View::Local && !full && !edited)
            .and_then(|change| change.names.as_ref());
        let pending = stale.entry(id).or_insert(names);
        if names.is_none() {
            *pending = None;
        }
    }
    crate::actions::refresh_folder_tree(s, moved);
    let config = s.services.config();
    for (&id, names) in &stale {
        let changed = names.map(|names| names.iter().cloned().collect());
        s.refresh_pane_listing(id, &config, changed);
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
    const UNMOUNTING: &str = "TALLY_UNMOUNTING_TEST";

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
        loop {
            let mut dirty = events.lock();
            if done(&dirty) {
                return std::mem::take(&mut *dirty);
            }
            drop(dirty);
            woken.recv_timeout(Duration::from_secs(10)).unwrap();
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
        let told = until(&events, &woken, |d| {
            d.folders
                .get(dir.path())
                .and_then(|change| change.names.as_ref())
                .is_some_and(|names| names.contains(OsStr::new("after")))
        });
        let change = &told.folders[dir.path()];
        assert!(change.rearranged);
        assert_eq!(
            change.names,
            Some(HashSet::from(["before".into(), "after".into()]))
        );
    }

    #[test]
    fn only_distinct_names_count_towards_the_patch_limit() {
        let root = tempfile::tempdir().unwrap();
        let (mut watched, events, _woken) = watching();
        watched.update(only(root.path()), &HashSet::new(), false);
        let wd = watched.armed[root.path()];
        let note = |name: &str| {
            watched
                .shared
                .note(wd, ReadFlags::MODIFY, Some(OsStr::new(name)))
        };
        for i in 0..INCREMENTAL_LIMIT {
            note(&i.to_string());
        }
        note("0");
        assert_eq!(
            events.lock().folders[root.path()]
                .names
                .as_ref()
                .unwrap()
                .len(),
            INCREMENTAL_LIMIT
        );
        note("extra");
        note("0");
        assert!(events.lock().folders[root.path()].names.is_none());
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
        crate::patience::wait("the kernel to drop the watch", || {
            watched.shared.watches.lock().is_empty()
        });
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
        assert!(told.folders[root.path()].names.is_none());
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
    fn a_move_marks_each_watched_folder_it_touches() {
        let root = tempfile::tempdir().unwrap();
        let [a, b, unwatched] = ["a", "b", "c"].map(|name| root.path().join(name));
        for folder in [&a, &b, &unwatched] {
            std::fs::create_dir(folder).unwrap();
        }
        std::fs::write(a.join("x"), "x").unwrap();
        let (mut watched, events, woken) = watching();
        watched.update(
            HashSet::from([a.clone(), b.clone()]),
            &HashSet::new(),
            false,
        );
        for (from, to, touched) in [
            (a.join("x"), a.join("y"), vec![&a]),
            (a.join("y"), b.join("y"), vec![&a, &b]),
            (b.join("y"), unwatched.join("y"), vec![&b]),
            (unwatched.join("y"), a.join("y"), vec![&a]),
        ] {
            std::fs::rename(from, to).unwrap();
            let told = until(&events, &woken, |d| {
                touched.iter().all(|folder| {
                    d.folders
                        .get(*folder)
                        .is_some_and(|change| change.rearranged)
                })
            });
            assert_eq!(told.folders.len(), touched.len());
            assert!(told.entries.is_empty());
        }
    }

    #[test]
    fn folders_are_watched_before_the_folders_inside_them() {
        let root = tempfile::tempdir().unwrap();
        let chain: Vec<PathBuf> =
            std::iter::successors(Some(root.path().join("a")), |folder| Some(folder.join("a")))
                .take(16)
                .collect();
        std::fs::create_dir_all(chain.last().unwrap()).unwrap();
        let (mut watched, _events, _woken) = watching();
        watched.update(chain.iter().cloned().collect(), &HashSet::new(), false);
        let order: Vec<i32> = chain.iter().map(|folder| watched.armed[folder]).collect();
        assert!(order.is_sorted());
    }

    #[test]
    fn an_unmounted_folder_asks_for_a_rescan_and_can_be_watched_again() {
        let run = |args: &[&std::ffi::OsStr]| {
            std::process::Command::new(args[0])
                .args(&args[1..])
                .status()
                .is_ok_and(|status| status.success())
        };
        if std::env::var_os(UNMOUNTING).is_none() {
            let probe = ["unshare", "-Urm", "mount", "-t", "tmpfs", "tmpfs", "/mnt"];
            if !run(&probe.map(OsStr::new)) {
                return;
            }
            let child = std::process::Command::new("unshare")
                .arg("-Urm")
                .arg(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "watch::tests::an_unmounted_folder_asks_for_a_rescan_and_can_be_watched_again",
                ])
                .env(UNMOUNTING, "1")
                .output()
                .unwrap();
            let report = String::from_utf8_lossy(&child.stdout);
            assert!(child.status.success(), "{report}");
            assert!(report.contains("1 passed"), "{report}");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let mounted = root.path().join("mounted");
        std::fs::create_dir(&mounted).unwrap();
        let at = mounted.as_os_str();
        assert!(run(&[
            "mount".as_ref(),
            "-t".as_ref(),
            "tmpfs".as_ref(),
            "tmpfs".as_ref(),
            at,
        ]));
        let (mut watched, events, woken) = watching();
        watched.update(only(&mounted), &HashSet::new(), false);
        assert!(run(&["umount".as_ref(), at]));
        until(&events, &woken, |d| d.rescan);
        watched.update(only(&mounted), &HashSet::new(), true);
        assert_eq!(kernel_watches(&watched), 1);
        std::fs::write(mounted.join("under"), "x").unwrap();
        until(&events, &woken, |d| d.folders.contains_key(&mounted));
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

#[cfg(test)]
mod app_tests {
    use std::io::Write;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::Path;

    use super::*;
    use crate::keys::tests::{Fixture, until};

    fn isolated(name: &str, test: impl FnOnce(PathBuf)) {
        crate::isolated_test::run(&format!("watch::app_tests::{name}"), || {
            test(tally_core::xdg::home_dir().unwrap());
        });
    }

    fn app() -> Fixture {
        for folder in [
            tally_core::config::config_dir(),
            tally_core::xdg::bookmarks_path().parent().unwrap().into(),
            tally_core::plugins::scripts_dir(),
        ] {
            std::fs::create_dir_all(folder).unwrap();
        }
        let mut f = Fixture::new(&[]);
        f.rt.state.services.attach(f.rt.state.id, Arc::new(|| {}));
        let watched = Watched::new(Arc::new(|| {})).unwrap();
        f.rt.state.changes = Some(Changes::follow(watched));
        f.rt.update(|s, tx| {
            poll(s, tx, true);
        });
        f
    }

    fn open(f: &mut Fixture, folder: &Path) {
        let location = Location::local(folder.to_owned());
        f.rt.update(move |s, _| s.navigate(location));
        until(f, |s| !s.pane().loading);
    }

    fn names(s: &Ui, tab: usize) -> Vec<String> {
        let mut names: Vec<String> = s.tabs[tab].panes[0]
            .visible_entries()
            .map(|entry| entry.name.to_string())
            .collect();
        names.sort();
        names
    }

    fn size(s: &Ui, name: &str) -> Option<u64> {
        s.pane()
            .visible_entries()
            .find(|entry| &*entry.name == name)
            .and_then(|entry| entry.size_or_folder())
    }

    fn idle_until(f: &mut Fixture, mut change: impl FnMut(), done: impl Fn(&Ui) -> bool) {
        crate::patience::wait("the watcher", || {
            change();
            f.rt.update(|s, tx| {
                poll(s, tx, false);
            });
            done(&f.rt.state)
        });
    }

    fn repeating(f: &mut Fixture, mut change: impl FnMut(), done: impl Fn(&Ui) -> bool) {
        crate::patience::wait("the change", || {
            change();
            f.rt.update(|s, tx| {
                crate::runtime::poll(s, 0.0, tx);
            });
            f.frame();
            done(&f.rt.state)
        });
    }

    fn titles_shown(s: &Ui) -> bool {
        s.services.config.read().general.show_folder_in_title
    }

    fn replace(file: &Path, text: &str) {
        let next = file.with_extension("next");
        std::fs::write(&next, text).unwrap();
        std::fs::rename(next, file).unwrap();
    }

    #[test]
    fn ignored_names_reuse_the_listing_and_changes_during_loading_catch_up() {
        isolated(
            "ignored_names_reuse_the_listing_and_changes_during_loading_catch_up",
            |home| {
                let mut f = app();
                open(&mut f, &home);
                let events = Events::default();
                f.rt.update(|s, _| {
                    let changes = s.changes.as_mut().unwrap();
                    changes.events = events.clone();
                    changes.late.clear();
                });
                let base = f.rt.state.pane().entries.clone();
                let hidden = home.join(".hidden");
                std::fs::write(&hidden, "x").unwrap();
                f.rt.update(|s, tx| {
                    s.changes.as_mut().unwrap().last = Instant::now() - INTERVAL;
                    events.lock().child(&hidden, true);
                    assert!(poll(s, tx, false));
                });
                until(&mut f, |s| !s.pane().loading);
                assert!(Arc::ptr_eq(&base, &f.rt.state.pane().entries));
                let added = home.join("added");
                f.rt.update(|s, tx| {
                    events.lock().child(&hidden, false);
                    s.changes.as_mut().unwrap().last = Instant::now() - INTERVAL;
                    assert!(poll(s, tx, false));
                    std::fs::write(&added, "late").unwrap();
                    events.lock().child(&added, true);
                    s.changes.as_mut().unwrap().last = Instant::now() - INTERVAL;
                    assert!(!poll(s, tx, false));
                });
                until(&mut f, |s| size(s, "added") == Some(4));
            },
        );
    }

    #[test]
    fn a_listing_follows_files_as_they_are_made_grown_renamed_and_removed() {
        isolated(
            "a_listing_follows_files_as_they_are_made_grown_renamed_and_removed",
            |home| {
                let mut f = app();
                open(&mut f, &home);
                let file = home.join("grows");
                let mut held = std::fs::File::create(&file).unwrap();
                held.write_all(b"a").unwrap();
                until(&mut f, |s| size(s, "grows") == Some(1));
                held.write_all(b"bcde").unwrap();
                until(&mut f, |s| size(s, "grows") == Some(5));
                std::fs::rename(&file, home.join("renamed")).unwrap();
                until(&mut f, |s| {
                    size(s, "renamed") == Some(5) && size(s, "grows").is_none()
                });
                std::fs::remove_file(home.join("renamed")).unwrap();
                until(&mut f, |s| size(s, "renamed").is_none());
            },
        );
    }

    #[test]
    fn both_listings_follow_a_file_moved_between_and_out_of_them() {
        isolated(
            "both_listings_follow_a_file_moved_between_and_out_of_them",
            |home| {
                let [left, right, away] = ["left", "right", "away"].map(|name| home.join(name));
                for folder in [&left, &right, &away] {
                    std::fs::create_dir(folder).unwrap();
                }
                std::fs::write(left.join("a"), "a").unwrap();
                let mut f = app();
                open(&mut f, &left);
                let second = Location::local(right.clone());
                f.rt.update(move |s, _| s.add_tab(second));
                until(&mut f, |s| !s.pane().loading);
                std::fs::rename(left.join("a"), right.join("a")).unwrap();
                until(&mut f, |s| names(s, 0).is_empty() && names(s, 1) == ["a"]);
                std::fs::rename(right.join("a"), away.join("a")).unwrap();
                until(&mut f, |s| names(s, 1).is_empty());
                std::fs::rename(away.join("a"), left.join("b")).unwrap();
                until(&mut f, |s| names(s, 0) == ["b"]);
            },
        );
    }

    #[test]
    fn a_folder_opened_before_it_or_its_parents_exist_fills_in() {
        isolated(
            "a_folder_opened_before_it_or_its_parents_exist_fills_in",
            |home| {
                let mut f = app();
                let deep = home.join("one/two/three");
                open(&mut f, &deep);
                std::fs::create_dir(home.join("one")).unwrap();
                std::fs::create_dir(home.join("one/two")).unwrap();
                std::fs::create_dir(&deep).unwrap();
                std::fs::write(deep.join("first"), "a").unwrap();
                until(&mut f, |s| names(s, 0) == ["first"]);
                std::fs::write(deep.join("second"), "a").unwrap();
                until(&mut f, |s| names(s, 0) == ["first", "second"]);
            },
        );
    }

    #[test]
    fn a_linked_folder_follows_the_link_when_it_is_swapped() {
        isolated(
            "a_linked_folder_follows_the_link_when_it_is_swapped",
            |home| {
                let [old, new, link, next] =
                    ["old", "new", "link", "next"].map(|name| home.join(name));
                std::fs::create_dir(&old).unwrap();
                std::fs::create_dir(&new).unwrap();
                std::fs::write(old.join("was"), "a").unwrap();
                std::fs::write(new.join("is"), "a").unwrap();
                symlink(&old, &link).unwrap();
                let mut f = app();
                open(&mut f, &link);
                until(&mut f, |s| names(s, 0) == ["was"]);
                symlink(&new, &next).unwrap();
                std::fs::rename(&next, &link).unwrap();
                until(&mut f, |s| names(s, 0) == ["is"]);
                std::fs::write(new.join("later"), "a").unwrap();
                until(&mut f, |s| names(s, 0) == ["is", "later"]);
            },
        );
    }

    #[test]
    fn an_idle_window_rereads_edited_settings_and_bookmarks() {
        isolated(
            "an_idle_window_rereads_edited_settings_and_bookmarks",
            |home| {
                let mut f = app();
                assert!(titles_shown(&f.rt.state));
                let config = tally_core::config::Config::path();
                idle_until(
                    &mut f,
                    || {
                        std::fs::write(&config, "[general]\nshow_folder_in_title = false\n")
                            .unwrap()
                    },
                    |s| !titles_shown(s),
                );
                idle_until(
                    &mut f,
                    || replace(&config, "[general]\nshow_folder_in_title = true\n"),
                    titles_shown,
                );
                let bookmarks = tally_core::xdg::bookmarks_path();
                let marked = format!("file://{}\n", home.display());
                replace(&bookmarks, &marked);
                until(&mut f, |s| s.bookmarks.len() == 1);
                replace(&bookmarks, "");
                until(&mut f, |s| s.bookmarks.is_empty());
            },
        );
    }

    #[test]
    fn the_recent_listing_follows_newly_used_files() {
        isolated("the_recent_listing_follows_newly_used_files", |home| {
            let used = home.join("used.txt");
            std::fs::write(&used, "a").unwrap();
            let mut f = app();
            f.rt.update(|s, _| s.navigate(Location::Recent));
            until(&mut f, |s| !s.pane().loading);
            assert!(names(&f.rt.state, 0).is_empty());
            repeating(
                &mut f,
                || tally_core::recent::add(&used).unwrap(),
                |s| names(s, 0) == ["used.txt"],
            );
        });
    }

    #[test]
    fn scripts_and_plugins_are_picked_up_edited_and_switched_off() {
        isolated(
            "scripts_and_plugins_are_picked_up_edited_and_switched_off",
            |home| {
                let mut f = app();
                let found = |s: &Ui, name: &str| {
                    s.services
                        .plugins()
                        .records
                        .iter()
                        .find(|record| record.name == name)
                        .map(|record| record.enabled)
                };
                let script = tally_core::plugins::scripts_dir().join("shrink");
                repeating(
                    &mut f,
                    || {
                        std::fs::write(&script, "#!/bin/sh\n# tally.name = Shrink\n").unwrap();
                        let runnable = std::fs::Permissions::from_mode(0o755);
                        std::fs::set_permissions(&script, runnable).unwrap();
                    },
                    |s| found(s, "Shrink") == Some(true),
                );
                let manifest = |name: &str| {
                    format!(
                        "id = \"sum\"\nname = \"{name}\"\nrun = \"run.sh\"\n[[actions]]\nid = \"a\"\nlabel = \"A\"\n"
                    )
                };
                let staged = home.join("staged");
                std::fs::create_dir_all(staged.join("sum")).unwrap();
                std::fs::write(staged.join("sum/run.sh"), "#!/bin/sh\n").unwrap();
                std::fs::set_permissions(
                    staged.join("sum/run.sh"),
                    std::fs::Permissions::from_mode(0o755),
                )
                .unwrap();
                std::fs::write(staged.join("sum/plugin.toml"), manifest("First")).unwrap();
                std::fs::rename(&staged, tally_core::plugins::plugins_dir()).unwrap();
                until(&mut f, |s| found(s, "First") == Some(true));
                let plugin = tally_core::plugins::plugins_dir().join("sum");
                repeating(
                    &mut f,
                    || replace(&plugin.join("plugin.toml"), &manifest("Second")),
                    |s| found(s, "Second") == Some(true),
                );
                let state = tally_core::plugins::state_path();
                replace(&state, "schema = 1\n[enabled]\nsum = false\n");
                until(&mut f, |s| found(s, "Second") == Some(false));
                std::fs::remove_dir_all(&plugin).unwrap();
                until(&mut f, |s| found(s, "Second").is_none());
            },
        );
    }

    #[test]
    fn the_sidebar_tree_follows_folders_made_renamed_and_removed() {
        isolated(
            "the_sidebar_tree_follows_folders_made_renamed_and_removed",
            |home| {
                std::fs::create_dir_all(tally_core::config::config_dir()).unwrap();
                std::fs::write(
                    tally_core::config::Config::path(),
                    "[appearance]\nsidebar_tree = true\n",
                )
                .unwrap();
                let mut f = app();
                open(&mut f, &home);
                f.rt.update(|s, _| crate::actions::ensure_folder_tree(s));
                until(&mut f, |s| s.folder_tree_ready);
                std::fs::write(home.join("armed"), "a").unwrap();
                until(&mut f, |s| size(s, "armed") == Some(1));
                std::fs::create_dir(home.join("made")).unwrap();
                until(&mut f, |s| s.folder_tree.contains("made"));
                std::fs::rename(home.join("made"), home.join("moved")).unwrap();
                until(&mut f, |s| {
                    s.folder_tree.contains("moved") && !s.folder_tree.contains("made")
                });
                std::fs::remove_dir(home.join("moved")).unwrap();
                until(&mut f, |s| !s.folder_tree.contains("moved"));
            },
        );
    }
}
