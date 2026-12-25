use notify::{EventKind, RecursiveMode, Watcher};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tally_core::location::Location;

use crate::state::Ui;

const INTERVAL: Duration = Duration::from_millis(250);
const LIMIT: usize = 512;

#[derive(Default)]
struct Known {
    outer: HashSet<PathBuf>,
    all: HashSet<PathBuf>,
}

type Events = crossbeam_channel::Receiver<notify::Result<notify::Event>>;

pub struct Watched {
    watcher: notify::RecommendedWatcher,
    paths: HashSet<PathBuf>,
    known: Arc<Mutex<Known>>,
}

struct Arm {
    paths: HashSet<PathBuf>,
    outer: HashSet<PathBuf>,
    replaced: HashSet<PathBuf>,
    rescan: bool,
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
                    *watched.known.lock() = Known {
                        outer: request.outer,
                        all: paths.clone(),
                    };
                    watched.update(paths, &request.replaced, request.rescan);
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
    ) {
        if rescan || !replaced.is_empty() || paths != self.asked {
            self.asked = paths.clone();
            let _ = self.arm.send(Arm {
                paths,
                outer,
                replaced,
                rescan,
            });
        }
    }
}

impl Watched {
    pub fn new(wake: rune::Waker) -> notify::Result<(Self, Events)> {
        let (tx, events) = crossbeam_channel::bounded(LIMIT);
        let known = Arc::<Mutex<Known>>::default();
        let shared = known.clone();
        let watcher = notify::recommended_watcher(move |e: notify::Result<notify::Event>| {
            if !matches!(&e, Ok(event) if ignored(event, &shared.lock())) {
                let _ = tx.try_send(e);
                wake();
            }
        })?;
        let watched = Self {
            watcher,
            paths: HashSet::new(),
            known,
        };
        Ok((watched, events))
    }

    fn update(&mut self, paths: HashSet<PathBuf>, replaced: &HashSet<PathBuf>, rescan: bool) {
        self.paths.retain(|path| {
            if !rescan && paths.contains(path) && !replaced.contains(path) {
                return true;
            }
            let _ = self.watcher.unwatch(path);
            false
        });
        for path in paths {
            if !self.paths.contains(&path)
                && self
                    .watcher
                    .watch(&path, RecursiveMode::NonRecursive)
                    .is_ok()
            {
                self.paths.insert(path);
            }
        }
    }
}

fn rearranges(kind: &EventKind) -> bool {
    matches!(
        kind,
        EventKind::Create(_)
            | EventKind::Remove(_)
            | EventKind::Modify(notify::event::ModifyKind::Name(_))
    )
}

fn ignored(event: &notify::Event, known: &Known) -> bool {
    if matches!(event.kind, EventKind::Access(_)) {
        return true;
    }
    if event.need_rescan() || event.paths.is_empty() {
        return false;
    }
    let moves = rearranges(&event.kind);
    event.paths.iter().all(|path| {
        let above = known.outer.contains(path)
            || path
                .parent()
                .is_some_and(|folder| known.outer.contains(folder));
        above && !(moves && known.all.contains(path))
    })
}

pub fn poll(s: &mut Ui, tx: &mut rune::Tx, changed: bool) -> bool {
    let Some(changes) = s.changes.as_mut() else {
        return false;
    };
    if !changed && changes.events.is_empty() {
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
    if changes.events.is_empty() && !caught_up {
        changes.update(paths, outer, HashSet::new(), false);
        return false;
    }
    if let Some(delay) = INTERVAL.checked_sub(changes.last.elapsed()) {
        tx.wake_after(delay);
        return false;
    }
    changes.last = Instant::now();
    let mut dirty = HashSet::new();
    let mut around = HashSet::new();
    let mut replaced = HashSet::new();
    let mut all = changes.events.is_full();
    let mut pins = false;
    let mut edited = false;
    let mut plugins_changed = false;
    let mut recents = false;
    let mut moved = Vec::new();
    for result in changes.events.try_iter().take(LIMIT) {
        let Ok(event) = result else {
            all = true;
            continue;
        };
        all |= event.need_rescan();
        let rearm = rearranges(&event.kind);
        for path in event.paths {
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
    }
    all |= changes.events.is_full();
    changes.update(paths, outer, replaced.clone(), all);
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
    use super::*;
    #[test]
    fn notices_external_rename_and_stops_watching_closed_directories() {
        let dir = tempfile::tempdir().unwrap();
        let before = dir.path().join("before");
        let after = dir.path().join("after");
        std::fs::write(&before, b"a").unwrap();
        let (mut watched, events) = Watched::new(std::sync::Arc::new(|| {})).unwrap();
        watched.update(
            HashSet::from([dir.path().to_owned()]),
            &HashSet::new(),
            false,
        );
        std::fs::rename(before, &after).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !events
            .recv_deadline(deadline)
            .unwrap()
            .unwrap()
            .paths
            .contains(&after)
        {}
        watched.update(HashSet::new(), &HashSet::new(), false);
        std::fs::write(dir.path().join("late"), b"new").unwrap();
        assert!(
            !events
                .recv_timeout(Duration::from_millis(100))
                .is_ok_and(|r| r.unwrap().paths.contains(&dir.path().join("late")))
        );
    }

    #[test]
    fn keeps_watching_a_folder_replaced_during_its_lifetime() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        let (mut watched, events) = Watched::new(std::sync::Arc::new(|| {})).unwrap();
        let folders = HashSet::from([root.path().to_owned(), folder.clone()]);
        watched.update(folders.clone(), &HashSet::new(), false);
        std::fs::rename(&folder, root.path().join("old")).unwrap();
        std::fs::create_dir(&folder).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let event = loop {
            let e = events.recv_deadline(deadline).unwrap().unwrap();
            if e.paths.contains(&folder) {
                break e;
            }
        };
        watched.update(folders, &event.paths.into_iter().collect(), false);
        let late = folder.join("late");
        std::fs::write(&late, b"new").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let event = events
                .recv_deadline(deadline)
                .expect("the replaced folder stopped being watched");
            if event.unwrap().paths.contains(&late) {
                break;
            }
        }
    }
}
