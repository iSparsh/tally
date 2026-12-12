use notify::{EventKind, RecursiveMode, Watcher};
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tally_core::location::Location;

use crate::state::Ui;

const INTERVAL: Duration = Duration::from_millis(250);
const LIMIT: usize = 512;

pub struct Changes {
    watcher: notify::RecommendedWatcher,
    paths: HashSet<PathBuf>,
    events: crossbeam_channel::Receiver<notify::Result<notify::Event>>,
    last: Instant,
}

impl Changes {
    pub fn new(wake: rune::Waker) -> notify::Result<Self> {
        let (tx, events) = crossbeam_channel::bounded(LIMIT);
        let watcher = notify::recommended_watcher(move |e: notify::Result<notify::Event>| {
            if !matches!(&e, Ok(event) if matches!(event.kind, EventKind::Access(_)))
                && tx.try_send(e).is_ok()
            {
                wake();
            }
        })?;
        Ok(Self {
            watcher,
            paths: HashSet::new(),
            events,
            last: Instant::now() - INTERVAL,
        })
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
    let mut folders = Vec::new();
    if let Some(parent) = bookmarks.parent() {
        paths.insert(parent.to_owned());
    }
    for pane in s.tabs.iter().flat_map(|tab| &tab.panes) {
        if pane.search.is_some() {
            continue;
        }
        let path = match &pane.location {
            Location::Local(p) => p.clone(),
            Location::Recent => recent.parent().unwrap().to_owned(),
            Location::Trash => trash.clone(),
            _ => continue,
        };
        if let Some(parent) = path.parent() {
            paths.insert(parent.to_owned());
        }
        paths.insert(path.clone());
        folders.push((pane.id, path, pane.location.is_recent()));
    }
    if changes.events.is_empty() {
        changes.update(paths, &HashSet::new(), false);
        return false;
    }
    if let Some(delay) = INTERVAL.checked_sub(changes.last.elapsed()) {
        tx.wake_after(delay);
        return false;
    }
    changes.last = Instant::now();
    let mut dirty = HashSet::new();
    let mut replaced = HashSet::new();
    let mut all = changes.events.is_full();
    let mut pins = false;
    let mut recents = false;
    for result in changes.events.try_iter().take(LIMIT) {
        let Ok(event) = result else {
            all = true;
            continue;
        };
        all |= event.need_rescan();
        let rearm = matches!(
            event.kind,
            EventKind::Create(_)
                | EventKind::Remove(_)
                | EventKind::Modify(notify::event::ModifyKind::Name(_))
        );
        for path in event.paths {
            if rearm && paths.contains(&path) {
                replaced.insert(path.clone());
            }
            pins |= path == bookmarks;
            recents |= path == recent;
            if let Some(dir) = path.parent() {
                dirty.insert(dir.to_owned());
            }
            dirty.insert(path);
        }
    }
    changes.update(paths, &replaced, all);
    if pins || all {
        s.services.refresh_places();
    }
    if !all && dirty.is_empty() {
        return false;
    }
    let config = s.services.config();
    let mut refreshed = false;
    for (id, path, is_recent) in folders {
        if all
            || if is_recent {
                recents
            } else {
                dirty.contains(&path)
            }
        {
            s.start_pane_listing(id, &config);
            refreshed = true;
        }
    }
    refreshed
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
        let mut changes = Changes::new(std::sync::Arc::new(|| {})).unwrap();
        changes.update(
            HashSet::from([dir.path().to_owned()]),
            &HashSet::new(),
            false,
        );
        std::fs::rename(before, &after).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !changes
            .events
            .recv_deadline(deadline)
            .unwrap()
            .unwrap()
            .paths
            .contains(&after)
        {}
        changes.update(HashSet::new(), &HashSet::new(), false);
        std::fs::write(dir.path().join("late"), b"new").unwrap();
        assert!(
            !changes
                .events
                .recv_timeout(Duration::from_millis(100))
                .is_ok_and(|r| r.unwrap().paths.contains(&dir.path().join("late")))
        );
    }

    #[test]
    fn keeps_watching_a_folder_replaced_during_its_lifetime() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        let mut changes = Changes::new(std::sync::Arc::new(|| {})).unwrap();
        let watched = HashSet::from([root.path().to_owned(), folder.clone()]);
        changes.update(watched.clone(), &HashSet::new(), false);
        std::fs::rename(&folder, root.path().join("old")).unwrap();
        std::fs::create_dir(&folder).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let event = loop {
            let e = changes.events.recv_deadline(deadline).unwrap().unwrap();
            if e.paths.contains(&folder) {
                break e;
            }
        };
        changes.update(watched, &event.paths.into_iter().collect(), false);
        let late = folder.join("late");
        std::fs::write(&late, b"new").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let event = changes
                .events
                .recv_deadline(deadline)
                .expect("the replaced folder stopped being watched");
            if event.unwrap().paths.contains(&late) {
                break;
            }
        }
    }
}
