use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;

use crate::entry::Entry;
use crate::listing::ListOptions;
use crate::nearby::rclone::{MountedDrive, RcloneClient};

const KERNEL_FOLDERS: [&str; 2] = ["proc", "sys"];
const KERNEL_FILESYSTEMS: [u64; 2] = [0x9fa0, 0x6265_6572];

#[derive(Clone, Debug)]
pub struct SearchOptions {
    pub list: ListOptions,
    pub max_results: usize,
    pub max_depth: usize,
    pub skip: Vec<PathBuf>,
    pub priority: Vec<PathBuf>,
    pub respect_ignore: bool,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            list: ListOptions::default(),
            max_results: 20_000,
            max_depth: 0,
            skip: Vec::new(),
            priority: Vec::new(),
            respect_ignore: false,
        }
    }
}

#[derive(Clone, Debug)]
pub enum SearchEvent {
    Batch(Vec<Entry>),
    Progress {
        scanned: usize,
    },
    Done {
        scanned: usize,
        elapsed: Duration,
        capped: bool,
    },
    Failed(String),
}

#[derive(Clone, Default)]
pub struct SearchControl {
    pub cancel: Arc<AtomicBool>,
}

impl SearchControl {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

fn shows_the_kernel(path: &Path) -> bool {
    rustix::fs::statfs(path).is_ok_and(|fs| KERNEL_FILESYSTEMS.contains(&(fs.f_type as u64)))
}

fn leads_into_the_kernel(entry: &ignore::DirEntry) -> bool {
    let named = KERNEL_FOLDERS.iter().any(|name| entry.file_name() == *name);
    (named || entry.path_is_symlink()) && shows_the_kernel(entry.path())
}

struct Scan<'a> {
    query: &'a str,
    opts: &'a SearchOptions,
    control: &'a SearchControl,
    events: &'a Sender<SearchEvent>,
    scanned: usize,
    batch: Vec<Entry>,
    found: usize,
    loose: usize,
    capped: bool,
}

impl Scan<'_> {
    fn consider(&mut self, path: &Path, name: &str) -> bool {
        let follow = self.opts.list.follow_links;
        self.consider_as(name, || Entry::from_path(path, follow))
    }

    fn consider_as(&mut self, name: &str, describe: impl FnOnce() -> Entry) -> bool {
        self.scanned += 1;
        if self.scanned.is_multiple_of(512) {
            let _ = self.events.send(SearchEvent::Progress {
                scanned: self.scanned,
            });
        }
        if !self.opts.list.show_backups && name.ends_with('~') {
            return false;
        }
        let Some(score) = fuzzy_score(name, self.query) else {
            return false;
        };
        if !self.opts.list.show_hidden && name.starts_with('.') {
            return false;
        }
        if name.to_lowercase().contains(self.query) {
            if self.found == self.opts.max_results {
                self.capped = true;
                return true;
            }
            self.found += 1;
        } else if self.loose < self.opts.max_results {
            self.loose += 1;
        } else {
            self.capped = true;
            return false;
        }
        let mut entry = describe();
        entry.hidden = name.starts_with('.');
        entry.set_score(score);
        self.batch.push(entry);
        if self.batch.len() >= 128 {
            self.flush();
        }
        false
    }

    fn flush(&mut self) {
        if !self.batch.is_empty() {
            let _ = self
                .events
                .send(SearchEvent::Batch(std::mem::take(&mut self.batch)));
        }
    }

    fn finish(mut self, started: Instant) {
        self.flush();
        let _ = self.events.send(SearchEvent::Done {
            scanned: self.scanned,
            elapsed: started.elapsed(),
            capped: self.capped,
        });
    }

    fn ask_drive(&mut self, root: &Path, drive: &MountedDrive) -> Result<(), String> {
        let hidden = self.opts.list.show_hidden;
        let control = self.control;
        RcloneClient::default().list_names(drive, &control.cancel, |found| {
            if !hidden && found.path.split('/').any(|part| part.starts_with('.')) {
                return true;
            }
            let path = root.join(&found.path);
            let modified = found.modified();
            let size = found.size.max(0) as u64;
            !self.consider_as(&found.name, || {
                Entry::described(path, found.is_dir, size, modified)
            })
        })
    }

    fn walk_jwalk(&mut self, root: &Path) -> bool {
        let skip = self.opts.skip.clone();
        let priority = self.opts.priority.clone();
        let max_depth = if self.opts.max_depth == 0 {
            usize::MAX
        } else {
            self.opts.max_depth
        };
        let walker = jwalk::WalkDir::new(root)
            .skip_hidden(!self.opts.list.show_hidden)
            .follow_links(self.opts.list.follow_links)
            .process_read_dir(move |_, _, _, children| {
                if !skip.is_empty() {
                    children.retain(|child| match child {
                        Ok(entry) => !skip.contains(&entry.path()),
                        Err(_) => true,
                    });
                }
                if priority.is_empty() {
                    return;
                }
                children.sort_by_cached_key(|child| match child {
                    Ok(entry) => {
                        let path = entry.path();
                        if priority
                            .iter()
                            .any(|near| near.starts_with(&path) || path.starts_with(near))
                        {
                            0
                        } else {
                            1
                        }
                    }
                    Err(_) => 2,
                });
            })
            .max_depth(max_depth)
            .into_iter()
            .filter_map(|entry| entry.ok());
        for item in walker {
            if self.control.cancelled() {
                return true;
            }
            let path = item.path();
            if path == root {
                continue;
            }
            let name = item.file_name().to_string_lossy();
            if self.consider(&path, &name) {
                return true;
            }
        }
        false
    }

    fn walk_ignore(&mut self, root: &Path, skip: &[PathBuf]) -> bool {
        let in_kernel = shows_the_kernel(root);
        let mut builder = ignore::WalkBuilder::new(root);
        builder
            .hidden(!self.opts.list.show_hidden)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .ignore(true)
            .parents(true)
            .follow_links(self.opts.list.follow_links && !in_kernel)
            .max_depth(Some(if self.opts.max_depth == 0 {
                usize::MAX
            } else {
                self.opts.max_depth
            }));
        let skip = skip.to_vec();
        builder.filter_entry(move |entry| {
            !skip.iter().any(|skipped| entry.path() == skipped)
                && (in_kernel || !leads_into_the_kernel(entry))
        });
        for item in builder.build() {
            if self.control.cancelled() {
                return true;
            }
            let Ok(item) = item else {
                continue;
            };
            if item.depth() == 0 {
                continue;
            }
            let path = item.path();
            let name = item.file_name().to_string_lossy();
            if self.consider(path, &name) {
                return true;
            }
        }
        false
    }
}

pub fn run(
    root: PathBuf,
    query: String,
    opts: SearchOptions,
    control: SearchControl,
    events: Sender<SearchEvent>,
) {
    let started = Instant::now();
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        let _ = events.send(SearchEvent::Done {
            scanned: 0,
            elapsed: started.elapsed(),
            capped: false,
        });
        return;
    }
    let mut opts = opts;
    let drive = crate::nearby::rclone::drive_holding(&root);
    if drive.is_none() {
        opts.skip
            .extend(crate::mounts::network_folders_below(&root));
    }
    let mut scan = Scan {
        query: &query,
        opts: &opts,
        control: &control,
        events: &events,
        scanned: 0,
        batch: Vec::new(),
        found: 0,
        loose: 0,
        capped: false,
    };
    if let Some(drive) = drive
        && RcloneClient::default().is_installed()
    {
        match scan.ask_drive(&root, &drive) {
            Ok(()) => scan.finish(started),
            Err(error) => {
                let _ = events.send(SearchEvent::Failed(error));
            }
        }
        return;
    }
    if opts.respect_ignore {
        let mut skip = opts.skip.clone();
        let near = opts.priority.iter().find(|near| {
            near.as_path() != root.as_path() && near.starts_with(&root) && near.exists()
        });
        if let Some(near) = near {
            if scan.walk_ignore(near, &opts.skip) {
                scan.finish(started);
                return;
            }
            skip.push(near.clone());
        }
        if scan.walk_ignore(&root, &skip) {
            scan.finish(started);
            return;
        }
    } else if scan.walk_jwalk(&root) {
        scan.finish(started);
        return;
    }
    scan.finish(started);
}

pub fn fuzzy_score(name: &str, query: &str) -> Option<u32> {
    let lower = name.to_lowercase();
    if query.is_empty() {
        return Some(0);
    }
    if let Some(pos) = lower.find(query) {
        let boundary = pos == 0
            || matches!(
                lower.as_bytes().get(pos.wrapping_sub(1)),
                Some(b' ' | b'_' | b'-' | b'.' | b'/' | b'(')
            );
        let mut score = 1000u32.saturating_sub(pos.min(900) as u32);
        if boundary {
            score += 400;
        }
        score += query.len().min(64) as u32 * 10;
        return Some(score);
    }
    let mut score = 0u32;
    let mut qi = 0;
    let mut last = None;
    for (i, ch) in lower.char_indices() {
        if qi >= query.len() {
            break;
        }
        let qch = query.as_bytes()[qi] as char;
        if ch == qch {
            score += 10;
            if last == Some(i.saturating_sub(1)) {
                score += 25;
            }
            if i == 0
                || matches!(
                    lower.as_bytes().get(i.wrapping_sub(1)),
                    Some(b' ' | b'_' | b'-' | b'.' | b'/')
                )
            {
                score += 30;
            }
            last = Some(i);
            qi += 1;
        }
    }
    (qi == query.len()).then_some(score)
}

pub fn sort_hits(entries: &mut [Entry]) {
    entries.sort_by(|a, b| {
        let score = b.score().cmp(&a.score());
        if score == std::cmp::Ordering::Equal {
            crate::entry::natural_cmp(&a.name, &b.name)
        } else {
            score
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_matches_subsequences_and_substrings() {
        assert!(fuzzy_score("Screenshot.png", "shot").is_some());
        assert!(fuzzy_score("screenshot.png", "scrn").is_some());
        assert!(fuzzy_score("notes.md", "xyz").is_none());
        assert!(
            fuzzy_score("Photo.PNG", "photo").unwrap()
                > fuzzy_score("old-photo.png", "photo").unwrap()
        );
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;

    #[test]
    fn walks_subfolders_and_reports_matches() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sub/deep")).unwrap();
        std::fs::write(dir.path().join("alpha.txt"), "a").unwrap();
        std::fs::write(dir.path().join("sub/alphabet.md"), "b").unwrap();
        std::fs::write(dir.path().join("sub/deep/beta.txt"), "c").unwrap();
        let (tx, rx) = crossbeam_channel::unbounded();
        run(
            dir.path().to_path_buf(),
            "alpha".into(),
            SearchOptions::default(),
            SearchControl::default(),
            tx,
        );
        let mut names = Vec::new();
        for event in rx {
            if let SearchEvent::Batch(entries) = event {
                names.extend(entries.into_iter().map(|e| e.name.to_string()));
            }
        }
        names.sort();
        assert_eq!(names, vec!["alpha.txt", "alphabet.md"]);
    }

    fn names_in(dir: &Path, respect_ignore: bool) -> Vec<String> {
        let (tx, rx) = crossbeam_channel::unbounded();
        run(
            dir.to_path_buf(),
            "txt".into(),
            SearchOptions {
                respect_ignore,
                ..SearchOptions::default()
            },
            SearchControl::default(),
            tx,
        );
        let mut names = Vec::new();
        for event in rx {
            if let SearchEvent::Batch(entries) = event {
                names.extend(entries.into_iter().map(|e| e.name.to_string()));
            }
        }
        names.sort();
        names
    }

    #[test]
    fn loose_matches_do_not_crowd_out_a_name_that_contains_the_query() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("deep")).unwrap();
        for n in 0..9 {
            std::fs::write(dir.path().join(format!("l-o-c-k-{n}")), "a").unwrap();
        }
        std::fs::write(dir.path().join("deep/lock"), "a").unwrap();
        let (tx, rx) = crossbeam_channel::unbounded();
        run(
            dir.path().to_path_buf(),
            "lock".into(),
            SearchOptions {
                max_results: 3,
                ..SearchOptions::default()
            },
            SearchControl::default(),
            tx,
        );
        let mut whole = true;
        let names: Vec<_> = rx
            .iter()
            .filter_map(|event| match event {
                SearchEvent::Batch(entries) => Some(entries),
                SearchEvent::Done { capped, .. } => {
                    whole = !capped;
                    None
                }
                _ => None,
            })
            .flatten()
            .map(|e| e.name.to_string())
            .collect();
        assert_eq!(names.len(), 4);
        assert!(!whole);
        assert!(names.iter().any(|name| name == "lock"));
    }

    #[test]
    fn a_search_that_finds_exactly_its_limit_is_whole() {
        let dir = tempfile::tempdir().unwrap();
        for (files, cut) in [(3, false), (4, true)] {
            for n in 0..files {
                std::fs::write(dir.path().join(format!("lock-{n}")), "a").unwrap();
            }
            let (tx, rx) = crossbeam_channel::unbounded();
            let opts = SearchOptions {
                max_results: 3,
                ..SearchOptions::default()
            };
            let control = SearchControl::default();
            run(dir.path().into(), "lock".into(), opts, control, tx);
            let mut found = 0;
            for event in rx {
                match event {
                    SearchEvent::Batch(entries) => found += entries.len(),
                    SearchEvent::Done { capped, .. } => assert_eq!(capped, cut),
                    _ => {}
                }
            }
            assert_eq!(found, 3);
        }
    }

    #[test]
    fn links_into_the_kernels_folders_are_not_searched() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("version.txt"), "a").unwrap();
        for (name, target) in [("proc", "/proc"), ("any", "/sys"), ("deep", "/proc/sys")] {
            std::os::unix::fs::symlink(target, dir.path().join(name)).unwrap();
        }
        let (tx, rx) = crossbeam_channel::unbounded();
        let opts = SearchOptions {
            max_results: 1,
            respect_ignore: true,
            ..SearchOptions::default()
        };
        let control = SearchControl::default();
        run(dir.path().into(), "version".into(), opts, control, tx);
        assert!(rx.iter().any(|event| matches!(
            event,
            SearchEvent::Done {
                scanned: 1,
                capped: false,
                ..
            }
        )));
    }

    #[test]
    fn gitignored_paths_are_skipped_when_asked() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::create_dir_all(dir.path().join("node_modules/pkg")).unwrap();
        std::fs::write(dir.path().join(".gitignore"), "node_modules/\n").unwrap();
        std::fs::write(dir.path().join("visible.txt"), "a").unwrap();
        std::fs::write(dir.path().join("node_modules/pkg/ignored.txt"), "b").unwrap();

        assert_eq!(names_in(dir.path(), true), vec!["visible.txt"]);
        assert_eq!(
            names_in(dir.path(), false),
            vec!["ignored.txt", "visible.txt"]
        );
        assert_eq!(
            names_in(&dir.path().join("node_modules/pkg"), true),
            vec!["ignored.txt"]
        );
    }
}
