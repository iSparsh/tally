mod bits;
mod blocks;
pub mod engine;
pub mod index;
pub mod matcher;
pub mod mounts;
mod name_bits;
mod names;
mod pool;
pub mod priors;
mod query;
mod reconcile;
mod row;
pub mod rules;
pub mod score;
pub mod session;
mod snapshot;
mod stamps;
pub mod typo;
pub mod walk;
pub mod watch;

use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;

use crate::entry::Entry;
use crate::listing::ListOptions;
use crate::nearby::rclone::{MountedDrive, RcloneClient};

pub use engine::SearchEngine;
pub use index::Index;
pub use matcher::Matcher;
pub use mounts::MountGuard;
pub use priors::{ChoiceStore, FrecencyStore, Priors};
use rules::CompiledRules;
pub use rules::SearchRules;
pub use score::QueryScratch;
pub use session::{DEFAULT_WINDOW, QueryAnswer, QueryHit, SearchSession};
pub use walk::walk_local_sync;

const KERNEL_FOLDERS: [&str; 2] = ["proc", "sys"];
const KERNEL_FILESYSTEMS: [u64; 2] = [0x9fa0, 0x6265_6572];

#[derive(Clone, Debug)]
pub struct SearchOptions {
    pub list: ListOptions,
    pub max_results: usize,
    pub max_depth: usize,
    pub skip: Vec<PathBuf>,
    pub priority: Vec<PathBuf>,
    pub rules: SearchRules,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            list: ListOptions::default(),
            max_results: 20_000,
            max_depth: 0,
            skip: Vec::new(),
            priority: Vec::new(),
            rules: SearchRules::default(),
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

    fn walk(&mut self, root: &Path, skip: &[PathBuf], rules: &CompiledRules) -> bool {
        let respect = rules.respect_gitignore;
        let rules = rules.clone().opened_at(root);
        let in_kernel = shows_the_kernel(root);
        let mut builder = ignore::WalkBuilder::new(root);
        builder
            .hidden(!self.opts.list.show_hidden)
            .git_ignore(respect)
            .git_global(respect)
            .git_exclude(respect)
            .ignore(respect)
            .parents(respect)
            .follow_links(self.opts.list.follow_links && !in_kernel)
            .max_depth(Some(if self.opts.max_depth == 0 {
                usize::MAX
            } else {
                self.opts.max_depth
            }));
        let skip = skip.to_vec();
        builder.filter_entry(move |entry| {
            let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
            !skip.iter().any(|skipped| entry.path() == skipped)
                && !rules.is_excluded_name(entry.file_name().as_bytes(), is_dir)
                && !rules.is_excluded_path(entry.path())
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
    let rules = CompiledRules::new(&root, &opts.rules);
    let mut skip = opts.skip.clone();
    let near = opts
        .priority
        .iter()
        .find(|near| near.as_path() != root.as_path() && near.starts_with(&root) && near.exists());
    if let Some(near) = near {
        if scan.walk(near, &opts.skip, &rules) {
            scan.finish(started);
            return;
        }
        skip.push(near.clone());
    }
    scan.walk(&root, &skip, &rules);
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
    crate::order::sort_scored(entries);
}

#[cfg(test)]
mod tests {
    use super::snapshot::{load_snapshot, save_snapshot};
    use super::stamps::Stamp;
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

    fn names_in(dir: &Path, rules: SearchRules) -> Vec<String> {
        let (tx, rx) = crossbeam_channel::unbounded();
        run(
            dir.to_path_buf(),
            "txt".into(),
            SearchOptions {
                rules,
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

        let heeding = || SearchRules {
            respect_gitignore: true,
            exclude: Vec::new(),
        };
        assert_eq!(names_in(dir.path(), heeding()), vec!["visible.txt"]);
        assert_eq!(
            names_in(dir.path(), SearchRules::default()),
            vec!["ignored.txt", "visible.txt"]
        );
        assert_eq!(
            names_in(&dir.path().join("node_modules/pkg"), heeding()),
            vec!["ignored.txt"]
        );
    }

    #[test]
    fn excluded_folders_are_skipped_by_every_search_unless_opened() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for folder in ["dist", "Old, unsorted", "work"] {
            std::fs::create_dir(root.join(folder)).unwrap();
            std::fs::write(root.join(folder).join(format!("{folder}.txt")), "a").unwrap();
        }
        std::fs::write(root.join("work/build"), "a").unwrap();
        let alias = root.join("alias");
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        let old = alias.join("Old, unsorted").to_string_lossy().into_owned();
        let rules = SearchRules {
            respect_gitignore: false,
            exclude: vec!["dist".into(), "build".into(), old],
        };

        assert_eq!(names_in(&root, rules.clone()), vec!["work.txt"]);
        let old = root.join("Old, unsorted");
        assert_eq!(names_in(&old, rules.clone()), vec!["Old, unsorted.txt"]);

        let found = |root: &Path, query: &str| -> Vec<String> {
            let mut session =
                SearchSession::open_with_rules(root.into(), false, false, rules.clone(), None)
                    .unwrap();
            session.wait_walk();
            let answer = session.query(query, 10, root, None);
            answer
                .hits
                .iter()
                .map(|hit| String::from_utf8_lossy(&hit.rel_path).into_owned())
                .collect()
        };
        assert_eq!(found(&root, "txt"), vec!["work/work.txt"]);
        assert_eq!(found(&root, "build"), vec!["work/build"]);
        assert_eq!(found(&old, "txt"), vec!["Old, unsorted.txt"]);
    }

    #[test]
    fn indexed_session_ranks_exact_typo_path_extension_and_deep_targets() {
        let dir = tempfile::tempdir().unwrap();
        for rel in [
            "projects/editor/src/components/render_frame.rs",
            "Documents/reference/architecture_diagram.svg",
            "archive/2024/client/reports/quarterly_review.pdf",
            "projects/editor/src/other_render.rs",
            "archive/2024/notes_quarterly.txt",
        ] {
            let full = dir.path().join(rel);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, b"x").unwrap();
        }
        let mut session = SearchSession::open(dir.path().to_path_buf(), false, false).unwrap();
        session.wait_walk();
        for (query, expected) in [
            (
                "render_frame.rs",
                "projects/editor/src/components/render_frame.rs",
            ),
            (
                "redner_frame.rs",
                "projects/editor/src/components/render_frame.rs",
            ),
            (
                "editor/src/components/render",
                "projects/editor/src/components/render_frame.rs",
            ),
            (".svg", "Documents/reference/architecture_diagram.svg"),
            (
                "archive/2024/client/reports/quarterly",
                "archive/2024/client/reports/quarterly_review.pdf",
            ),
        ] {
            let ans = session.query(query, 20, dir.path(), None);
            let first = ans
                .hits
                .first()
                .map(|h| String::from_utf8_lossy(&h.rel_path).into_owned());
            assert_eq!(first.as_deref(), Some(expected), "query={query}");
        }
    }

    #[test]
    fn mount_guard_blocks_network_fuse_virtual_and_unmounted_autofs() {
        let sample = b"\
30 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
31 30 0:4 / /proc rw - proc proc rw\n\
32 30 0:5 / /sys rw - sysfs sysfs rw\n\
41 30 0:51 / /mnt/sshbox rw - fuse.sshfs alice@box:/srv rw\n\
42 30 0:52 / /mnt/nas rw - cifs //nas/share rw\n\
43 30 0:53 / /mnt/nfs rw - nfs4 server:/export rw\n\
44 30 0:54 / /mnt/rclone rw - fuse.rclone gdrive: rw\n\
45 30 0:55 / /mnt/ntfs rw - fuseblk /dev/sdb1 rw\n\
46 30 0:56 / /mnt/auto rw - autofs systemd-1 rw\n\
47 30 0:57 / /mnt/vm rw - virtiofs share rw\n";
        let guard = MountGuard::from_table(&crate::mounts::MountTable::parse(sample));
        assert!(guard.is_indexable(Path::new("/home/me")));
        assert!(!guard.is_indexable(Path::new("/proc")));
        assert!(!guard.is_indexable(Path::new("/sys")));
        assert!(!guard.is_indexable(Path::new("/mnt/sshbox")));
        assert!(!guard.is_indexable(Path::new("/mnt/nas")));
        assert!(!guard.is_indexable(Path::new("/mnt/nfs")));
        assert!(!guard.is_indexable(Path::new("/mnt/rclone")));
        assert!(!guard.is_indexable(Path::new("/mnt/ntfs")));
        assert!(!guard.is_indexable(Path::new("/mnt/auto")));
        assert!(!guard.is_indexable(Path::new("/run/user/1000/gvfs/sftp:host=a")));
        assert!(guard.skip_subdir(Path::new("/mnt/sshbox")));
        assert!(guard.skip_subdir(Path::new("/mnt/nas")));
        assert!(guard.skip_subdir(Path::new("/mnt/nfs")));
        assert!(guard.skip_subdir(Path::new("/mnt/auto/lazy")));
        assert!(!guard.skip_subdir(Path::new("/home/me/docs")));
        assert!(!guard.supports_inotify(Path::new("/mnt/vm")));
        assert!(guard.supports_inotify(Path::new("/home/me")));
    }

    #[test]
    fn live_session_patches_created_renamed_and_deleted_files() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("before.txt"), b"a").unwrap();
        let mut session = SearchSession::open(dir.path().to_path_buf(), false, true).unwrap();
        session.wait_walk();
        assert_eq!(session.query("before", 10, dir.path(), None).hits.len(), 1);
        std::fs::write(sub.join("added_live.txt"), b"b").unwrap();
        session.patch_paths(&[sub.join("added_live.txt")]);
        assert_eq!(
            session.query("added_live", 10, dir.path(), None).hits.len(),
            1
        );
        std::fs::rename(sub.join("before.txt"), sub.join("renamed_live.txt")).unwrap();
        session.patch_paths(&[sub.join("before.txt"), sub.join("renamed_live.txt")]);
        assert!(
            session
                .query("before", 10, dir.path(), None)
                .hits
                .is_empty()
        );
        assert_eq!(
            session
                .query("renamed_live", 10, dir.path(), None)
                .hits
                .len(),
            1
        );
        std::fs::remove_file(sub.join("renamed_live.txt")).unwrap();
        session.patch_paths(&[sub.join("renamed_live.txt")]);
        assert!(
            session
                .query("renamed_live", 10, dir.path(), None)
                .hits
                .is_empty()
        );
    }

    #[test]
    fn frecency_store_persists_and_boosts_opened_files() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let root = dir.path().join("files");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        let a = root.join("item_a.txt");
        let b = root.join("item_b.txt");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let store = FrecencyStore::open(&cache);
        store.track_open(&b);
        store.track_open(&b);
        let reloaded = FrecencyStore::open(&cache);
        let priors = reloaded.snapshot();
        let mut session = SearchSession::open(root.clone(), false, false).unwrap();
        session.wait_walk();
        let ans = session.query("item", 10, &root, Some(&priors));
        assert_eq!(
            ans.hits.first().map(|h| h.rel_path.as_slice()),
            Some(b"item_b.txt".as_slice())
        );
    }

    #[test]
    fn query_filters_accent_folding_and_exclusions_work() {
        let dir = tempfile::tempdir().unwrap();
        for rel in [
            "docs/café_menu.pdf",
            "docs/cafe_notes.txt",
            "docs/draft_report.pdf",
            "docs/final_report.pdf",
            "src/lib.rs",
            "src/reports",
        ] {
            let full = dir.path().join(rel);
            if rel.ends_with("reports") {
                std::fs::create_dir_all(&full).unwrap();
            } else {
                std::fs::create_dir_all(full.parent().unwrap()).unwrap();
                std::fs::write(&full, b"x").unwrap();
            }
        }
        let mut session = SearchSession::open(dir.path().to_path_buf(), false, false).unwrap();
        session.wait_walk();

        let cafe = session.query("cafe menu", 10, dir.path(), None);
        assert_eq!(
            cafe.hits.first().map(|h| h.rel_path.as_slice()),
            Some("docs/café_menu.pdf".as_bytes())
        );

        let pdf_only = session.query("*.pdf !draft", 10, dir.path(), None);
        let paths: Vec<String> = pdf_only
            .hits
            .iter()
            .map(|h| String::from_utf8_lossy(&h.rel_path).into_owned())
            .collect();
        assert!(paths.contains(&"docs/final_report.pdf".to_string()));
        assert!(paths.contains(&"docs/café_menu.pdf".to_string()));
        assert!(!paths.contains(&"docs/draft_report.pdf".to_string()));
        assert!(!paths.contains(&"docs/cafe_notes.txt".to_string()));

        let dirs_only = session.query("reports dir:", 10, dir.path(), None);
        assert_eq!(dirs_only.hits.len(), 1);
        assert!(dirs_only.hits[0].is_dir);
        assert_eq!(dirs_only.hits[0].rel_path, b"src/reports");

        let ext_combo = session.query("ext:rs,txt !notes", 10, dir.path(), None);
        assert_eq!(ext_combo.hits.len(), 1);
        assert_eq!(ext_combo.hits[0].rel_path, b"src/lib.rs");
    }

    #[test]
    fn choice_store_latches_and_requires_two_picks_to_override() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let root = dir.path().join("files");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        let short = root.join("rep.txt");
        let long = root.join("report_annual_summary.pdf");
        let alt = root.join("repository_guide.md");
        for p in [&short, &long, &alt] {
            std::fs::write(p, b"x").unwrap();
        }
        let store = ChoiceStore::open(&cache);
        store.track_choice("rep", &long);
        let priors = ChoiceStore::open(&cache).snapshot();
        let mut session = SearchSession::open(root.clone(), false, false).unwrap();
        session.wait_walk();

        let ans = session.query("rep", 10, &root, Some(&priors));
        assert_eq!(
            ans.hits.first().map(|h| h.rel_path.as_slice()),
            Some(b"report_annual_summary.pdf".as_slice())
        );

        store.track_choice("rep", &alt);
        let still_long = store.snapshot();
        let ans = session.query("rep", 10, &root, Some(&still_long));
        assert_eq!(
            ans.hits.first().map(|h| h.rel_path.as_slice()),
            Some(b"report_annual_summary.pdf".as_slice())
        );

        store.track_choice("rep", &alt);
        let promoted = store.snapshot();
        let ans = session.query("rep", 10, &root, Some(&promoted));
        assert_eq!(
            ans.hits.first().map(|h| h.rel_path.as_slice()),
            Some(b"repository_guide.md".as_slice())
        );
    }

    #[test]
    fn snapshot_restores_the_last_row_across_multiple_buffers() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_owned();
        let snap = root.join("index.bin");
        let mut index = Index::new();
        for n in 0..=32_768 {
            assert!(index.push_path(format!("folder{n}/item{n}").as_bytes(), false));
        }
        index.finish();
        SearchSession::from_index(root.clone(), false, index)
            .save_snapshot(&snap)
            .unwrap();
        let mut loaded = SearchSession::load_snapshot_only(root.clone(), false, &snap).unwrap();
        let result = loaded.query("item32768", 1, &root, None);
        assert_eq!(result.hits[0].rel_path, b"folder32768/item32768");
        let file = std::fs::File::options().write(true).open(&snap).unwrap();
        file.set_len(file.metadata().unwrap().len() - 5).unwrap();
        assert!(SearchSession::load_snapshot_only(root, false, &snap).is_none());
    }

    #[test]
    fn snapshot_round_trips_and_rejects_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("tree");
        let snap = dir.path().join("cache/index.bin");
        std::fs::create_dir_all(root.join("alpha/beta")).unwrap();
        std::fs::write(root.join("alpha/beta/target_file.rs"), b"ok").unwrap();

        let mut cold =
            SearchSession::open_cached(root.clone(), false, false, Some(snap.clone())).unwrap();
        cold.wait_walk();
        assert!(snap.exists());

        let mut loaded = SearchSession::load_snapshot_only(root.clone(), false, &snap).unwrap();
        let ans = loaded.query("target_file", 10, &root, None);
        assert_eq!(
            ans.hits.first().map(|h| h.rel_path.as_slice()),
            Some(b"alpha/beta/target_file.rs".as_slice())
        );

        let mut bytes = std::fs::read(&snap).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        std::fs::write(&snap, &bytes).unwrap();
        assert!(SearchSession::load_snapshot_only(root, false, &snap).is_none());
    }

    #[test]
    fn indexed_session_respects_gitignore_and_excluded_folders() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::create_dir_all(dir.path().join("node_modules/pkg")).unwrap();
        std::fs::create_dir_all(dir.path().join("build/out")).unwrap();
        std::fs::create_dir_all(dir.path().join("archive/old")).unwrap();
        std::fs::write(dir.path().join(".gitignore"), "build/\n*.log\n").unwrap();
        std::fs::write(dir.path().join("main.rs"), b"a").unwrap();
        std::fs::write(dir.path().join("debug.log"), b"b").unwrap();
        std::fs::write(dir.path().join("build/out/bundle.js"), b"c").unwrap();
        std::fs::write(dir.path().join("node_modules/pkg/dep.js"), b"d").unwrap();
        std::fs::write(dir.path().join("archive/old/legacy.txt"), b"e").unwrap();

        let mut plain = SearchSession::open_with_rules(
            dir.path().to_path_buf(),
            false,
            false,
            SearchRules::default(),
            None,
        )
        .unwrap();
        plain.wait_walk();
        assert_eq!(plain.query("bundle", 10, dir.path(), None).hits.len(), 1);
        assert_eq!(plain.query("debug.log", 10, dir.path(), None).hits.len(), 1);
        assert_eq!(plain.query("dep.js", 10, dir.path(), None).hits.len(), 1);

        let rules = SearchRules {
            respect_gitignore: true,
            exclude: vec!["node_modules".into(), "archive/old".into()],
        };
        let mut filtered =
            SearchSession::open_with_rules(dir.path().to_path_buf(), false, false, rules, None)
                .unwrap();
        filtered.wait_walk();
        assert_eq!(
            filtered.query("main.rs", 10, dir.path(), None).hits.len(),
            1
        );
        assert!(
            filtered
                .query("bundle", 10, dir.path(), None)
                .hits
                .is_empty()
        );
        assert!(
            filtered
                .query("debug.log", 10, dir.path(), None)
                .hits
                .is_empty()
        );
        assert!(
            filtered
                .query("dep.js", 10, dir.path(), None)
                .hits
                .is_empty()
        );
        assert!(
            filtered
                .query("legacy.txt", 10, dir.path(), None)
                .hits
                .is_empty()
        );

        let mut cfg = crate::config::SearchConfig::default();
        let default_rules = SearchRules::from_config(&cfg);
        assert!(default_rules.exclude.iter().any(|e| e == "node_modules"));
        assert!(default_rules.exclude.iter().any(|e| e == "target"));
        cfg.allow_defaults.push("target".into());
        let overridden = SearchRules::from_config(&cfg);
        assert!(overridden.exclude.iter().any(|e| e == "node_modules"));
        assert!(!overridden.exclude.iter().any(|e| e == "target"));
        cfg.use_default_excludes = false;
        cfg.exclude.push("archive/old".into());
        let custom_only = SearchRules::from_config(&cfg);
        assert_eq!(custom_only.exclude, vec!["archive/old"]);
    }

    fn found(session: &mut SearchSession, query: &str) -> Vec<String> {
        let root = session.scope().to_path_buf();
        let answer = session.query(query, 20, &root, None);
        let mut paths: Vec<_> = answer
            .hits
            .iter()
            .map(|hit| String::from_utf8_lossy(&hit.rel_path).into_owned())
            .collect();
        paths.sort();
        paths
    }

    #[test]
    fn a_search_from_a_saved_index_ends_with_what_is_there_now() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let root = dir.path().join("real");
        let alias = dir.path().join("alias");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::create_dir(&root).unwrap();
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        std::fs::write(root.join("note-old.txt"), "a").unwrap();
        let last = |engine: &SearchEngine| {
            let mut names = Vec::new();
            let mut ended = false;
            let cancel = AtomicBool::new(false);
            assert!(
                engine.query_streaming(&alias, &alias, "note", false, 10, &cancel, |answer| {
                    ended = !answer.walking;
                    names = answer.hits.into_iter().map(|hit| hit.rel_path).collect();
                })
            );
            assert!(ended);
            names
        };
        let engine = SearchEngine::new(&cache);
        assert_eq!(last(&engine), vec![b"note-old.txt".to_vec()]);
        drop(engine);

        std::fs::rename(root.join("note-old.txt"), root.join("note-new.txt")).unwrap();
        let engine = SearchEngine::new(&cache);
        assert_eq!(last(&engine), vec![b"note-new.txt".to_vec()]);

        std::fs::rename(root.join("note-new.txt"), root.join("note-moved.txt")).unwrap();
        engine.patch_paths(&[alias.join("note-new.txt"), alias.join("note-moved.txt")]);
        assert_eq!(last(&engine), vec![b"note-moved.txt".to_vec()]);
    }

    #[test]
    fn changes_inside_excluded_folders_stay_out_of_the_index() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("dist")).unwrap();
        let rules = SearchRules {
            respect_gitignore: false,
            exclude: vec!["dist".into()],
        };
        let mut session =
            SearchSession::open_with_rules(root.clone(), true, false, rules, None).unwrap();
        session.wait_walk();
        std::fs::write(root.join("dist/fresh.txt"), "a").unwrap();
        std::fs::write(root.join("fresh.txt"), "a").unwrap();
        session.patch_paths(&[root.join("dist/fresh.txt"), root.join("fresh.txt")]);
        assert_eq!(found(&mut session, "fresh"), vec!["fresh.txt"]);
    }

    #[test]
    fn a_removed_folder_takes_its_files_out_of_repeated_searches() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("trip")).unwrap();
        std::fs::write(root.join("trip/photo.png"), "a").unwrap();
        std::fs::write(root.join("photo.png"), "a").unwrap();
        let mut session = SearchSession::open(root.clone(), false, false).unwrap();
        session.wait_walk();
        assert_eq!(found(&mut session, "photo").len(), 2);
        std::fs::remove_dir_all(root.join("trip")).unwrap();
        session.patch_paths(&[root.join("trip/photo.png")]);
        assert_eq!(found(&mut session, "photo"), vec!["photo.png"]);
        assert_eq!(found(&mut session, "phot"), vec!["photo.png"]);
    }

    #[test]
    fn an_unreadable_folder_and_a_pipe_do_not_stop_the_index_from_being_kept() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("tree");
        let saved = dir.path().join("index.bin");
        let locked = root.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(root.join("kept.txt"), "a").unwrap();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            root.join(".hidden"),
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
            0,
        )
        .unwrap();
        std::fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o000))
            .unwrap();
        let mut session =
            SearchSession::open_cached(root.clone(), false, false, Some(saved.clone())).unwrap();
        session.wait_walk();
        std::fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        let mut again = SearchSession::load_snapshot_only(root, false, &saved).unwrap();
        assert_eq!(found(&mut again, "kept"), vec!["kept.txt"]);
    }

    #[test]
    fn an_index_that_cannot_watch_for_changes_is_read_again_after_a_while() {
        let dir = tempfile::tempdir().unwrap();
        let later = Instant::now() + Duration::from_secs(3600);
        for watched in [true, false] {
            let mut session = SearchSession::open(dir.path().into(), false, watched).unwrap();
            session.wait_walk();
            assert!(!session.outdated(Instant::now()));
            assert_eq!(session.outdated(later), !watched);
        }
    }

    #[test]
    fn hits_sort_by_score_then_name_and_keep_ties_in_place() {
        const NAMES: [&str; 12] = [
            "a10", "a9", "A9", "a09", "é.txt", "É.txt", "a.TXT", "a.txt", "", "a\0", "1.5", "1.50",
        ];
        for count in [0, 1, 500, crate::listing::PARALLEL_FROM + 100] {
            let mut entries: Vec<Entry> = (0..count)
                .map(|i| {
                    let name = NAMES[(i * 7 + i / 13) % NAMES.len()];
                    let entry = Entry::from_path(format!("/{i}/{name}"), false);
                    entry.set_score((i % 3) as u32);
                    entry
                })
                .collect();
            let mut wanted = entries.clone();
            wanted.sort_by(|a, b| {
                b.score()
                    .cmp(&a.score())
                    .then_with(|| crate::entry::natural_cmp(&a.name, &b.name))
            });
            sort_hits(&mut entries);
            let paths = |entries: &[Entry]| entries.iter().map(Entry::path).collect::<Vec<_>>();
            assert_eq!(paths(&entries), paths(&wanted), "{count}");
        }
    }

    fn found_paths(session: &mut SearchSession, query: &str) -> Vec<Vec<u8>> {
        let root = session.scope().to_path_buf();
        let answer = session.query(query, 10_000, &root, None);
        let mut paths: Vec<_> = answer.hits.into_iter().map(|hit| hit.rel_path).collect();
        paths.sort();
        paths
    }

    fn walked_paths(root: &Path, rules: &SearchRules) -> Vec<(Vec<u8>, bool)> {
        let mounts = MountGuard::from_system();
        let compiled = CompiledRules::new(root, rules);
        let index = std::sync::Mutex::new(Index::new());
        let cancel = AtomicBool::new(false);
        let indexed = std::sync::atomic::AtomicUsize::new(0);
        let ctx = crate::search::walk::WalkContext {
            index: &index,
            root,
            show_hidden: false,
            mounts: &mounts,
            rules: &compiled,
            cancel: &cancel,
            indexed: &indexed,
            watch: None,
        };
        crate::search::walk::walk_local(&ctx);
        let index = index.into_inner().unwrap();
        let mut paths: Vec<_> = (0..index.len())
            .map(|row| (index.raw(row), index.is_dir(row)))
            .collect();
        paths.sort();
        paths
    }

    fn indexed_paths(session: &mut SearchSession) -> Vec<(Vec<u8>, bool)> {
        let root = session.scope().to_path_buf();
        let mut paths: Vec<_> = session
            .query("file:", 10_000, &root, None)
            .hits
            .into_iter()
            .map(|hit| (hit.rel_path, hit.is_dir))
            .collect();
        paths.extend(
            session
                .query("dir:", 10_000, &root, None)
                .hits
                .into_iter()
                .map(|hit| (hit.rel_path, hit.is_dir)),
        );
        paths.sort();
        paths
    }

    #[test]
    fn nested_gitignore_exclude_and_subtree_patches_match_walk_local() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".git/info")).unwrap();
        std::fs::write(
            root.join(".git/info/exclude"),
            "*.excluded\n!keep.excluded\n",
        )
        .unwrap();
        std::fs::write(root.join(".gitignore"), "*.log\n!important.log\nbuild/\n").unwrap();
        for rel in [
            "keep.txt",
            "drop.log",
            "important.log",
            "drop.excluded",
            "keep.excluded",
            "build/ignored.txt",
            "sub/note.md",
            "sub/drop.tmp",
            "sub/saved.tmp",
            "sub/local_only.txt",
            "sub/sub.log",
            "sub/deep/item.txt",
            "sub/deep/drop.tmp",
        ] {
            let full = root.join(rel);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, "x").unwrap();
        }
        std::fs::write(
            root.join("sub/.gitignore"),
            "*.tmp\n!saved.tmp\nlocal_only.txt\n!sub.log\n",
        )
        .unwrap();
        std::os::unix::fs::symlink("keep.txt", root.join("link.txt")).unwrap();
        std::os::unix::fs::symlink("keep.txt", root.join("link.log")).unwrap();

        let rules = SearchRules {
            respect_gitignore: true,
            exclude: Vec::new(),
        };
        let mut session =
            SearchSession::open_with_rules(root.clone(), false, false, rules.clone(), None)
                .unwrap();
        session.wait_walk();
        assert_eq!(indexed_paths(&mut session), walked_paths(&root, &rules));

        let fresh = root.join("fresh");
        std::fs::create_dir_all(fresh.join("nested")).unwrap();
        std::fs::write(fresh.join(".gitignore"), "*.skip\n!keep.skip\n").unwrap();
        std::fs::write(fresh.join("nested/.gitignore"), "!nested.skip\n*.deep\n").unwrap();
        for rel in [
            "keep.skip",
            "drop.skip",
            "nested/nested.skip",
            "nested/other.deep",
            "nested/visible.txt",
            "nested/ignored.log",
            "nested/drop.excluded",
            "nested/keep.excluded",
        ] {
            std::fs::write(fresh.join(rel), "x").unwrap();
        }
        session.patch_paths(std::slice::from_ref(&fresh));
        assert_eq!(indexed_paths(&mut session), walked_paths(&root, &rules));

        std::fs::write(fresh.join(".gitignore"), "*.skip\nnested/\n").unwrap();
        session.patch_paths(&[fresh.join(".gitignore")]);
        assert_eq!(indexed_paths(&mut session), walked_paths(&root, &rules));

        std::fs::remove_file(fresh.join(".gitignore")).unwrap();
        session.patch_paths(&[fresh.join(".gitignore")]);
        assert_eq!(indexed_paths(&mut session), walked_paths(&root, &rules));

        std::fs::write(root.join("sub/deep/.gitignore"), "item.txt\n").unwrap();
        session.patch_paths(&[root.join("sub/deep/.gitignore")]);
        assert_eq!(indexed_paths(&mut session), walked_paths(&root, &rules));

        std::fs::remove_file(root.join("sub/deep/.gitignore")).unwrap();
        session.patch_paths(&[root.join("sub/deep/.gitignore")]);
        assert_eq!(indexed_paths(&mut session), walked_paths(&root, &rules));
    }

    #[test]
    fn excluded_words_hide_paths_in_any_case_and_folder() {
        let dir = tempfile::tempdir().unwrap();
        for path in [
            "keep.md",
            "TeSt.md",
            "a/keep.md",
            "a/my-test.md",
            "a/TEST/keep.md",
            "a/tes/t.md",
            "b/keep.md",
            "b/tes",
            "été/keep.md",
            "b/TÉST.md",
        ] {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        let mut session = SearchSession::open(dir.path().to_path_buf(), false, false).unwrap();
        session.wait_walk();
        let files = |session: &mut SearchSession, query: &str| {
            found_paths(session, query)
                .into_iter()
                .map(|path| String::from_utf8(path).unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            files(&mut session, "file: !test"),
            [
                "a/keep.md",
                "a/tes/t.md",
                "b/TÉST.md",
                "b/keep.md",
                "b/tes",
                "keep.md",
                "été/keep.md",
            ]
        );
        assert_eq!(
            files(&mut session, "file: !TEST !tés !été !a/t"),
            ["a/keep.md", "b/keep.md", "b/tes", "keep.md"]
        );
        assert_eq!(
            files(&mut session, "keep !a/te"),
            ["a/keep.md", "b/keep.md", "keep.md", "été/keep.md"]
        );
    }

    #[test]
    fn a_batch_of_changed_folders_searches_like_a_fresh_index() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for folder in 0..30 {
            let folder = root.join(format!("folder{folder}"));
            std::fs::create_dir_all(folder.join("inner")).unwrap();
            for file in 0..100 {
                std::fs::write(folder.join(format!("file{file}")), "").unwrap();
            }
            std::fs::write(folder.join("inner/deep"), "").unwrap();
        }
        let mut session = SearchSession::open(root.to_path_buf(), false, false).unwrap();
        session.wait_walk();
        std::fs::remove_dir_all(root.join("folder1")).unwrap();
        std::fs::rename(root.join("folder2"), root.join("renamed")).unwrap();
        std::fs::remove_dir_all(root.join("folder3/inner")).unwrap();
        std::fs::remove_file(root.join("folder4/file7")).unwrap();
        std::fs::write(root.join("folder5/arrival"), "").unwrap();
        std::fs::create_dir(root.join("folder6/fresh")).unwrap();
        std::fs::write(root.join("folder6/fresh/arrival"), "").unwrap();
        session.patch_paths(
            &[
                "folder1",
                "folder1/file0",
                "folder2",
                "renamed",
                "folder3/inner",
                "folder3/inner/deep",
                "folder4/file7",
                "folder5/arrival",
                "folder6/fresh",
                "missing/never",
            ]
            .map(|path| root.join(path)),
        );
        let mut fresh = SearchSession::open(root.to_path_buf(), false, false).unwrap();
        fresh.wait_walk();
        assert_eq!(session.indexed_len(), fresh.indexed_len());
        for query in [
            "arrival",
            "arival",
            "deep",
            "file7",
            "renamed",
            "folder1",
            "dir:",
            "file: !folder !inner",
        ] {
            let expected = found_paths(&mut fresh, query);
            assert_eq!(found_paths(&mut session, query), expected, "{query}");
        }
    }

    fn reopened(root: &Path, saved: &Path, rules: &SearchRules) -> SearchSession {
        let mut session = SearchSession::open_with_rules(
            root.to_path_buf(),
            false,
            true,
            rules.clone(),
            Some(saved.to_path_buf()),
        )
        .unwrap();
        session.wait_walk();
        session
    }

    fn retime(root: &Path, saved: &Path, change: impl FnOnce(&mut Index)) {
        let fingerprint = SearchRules::default().fingerprint();
        let mut index = load_snapshot(saved, root, false, fingerprint).unwrap();
        change(&mut index);
        save_snapshot(saved, root, false, fingerprint, &index).unwrap();
    }

    fn file_id(path: &Path) -> u64 {
        std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(path).unwrap())
    }

    fn assert_matches_a_fresh_walk(session: &mut SearchSession) {
        let root = session.scope().to_path_buf();
        let mut fresh = SearchSession::open(root, false, false).unwrap();
        fresh.wait_walk();
        assert_eq!(session.indexed_len(), fresh.indexed_len());
        for query in ["dir:", "file:", "note"] {
            assert_eq!(
                found_paths(session, query),
                found_paths(&mut fresh, query),
                "{query}"
            );
        }
    }

    #[test]
    fn an_unchanged_tree_is_not_saved_again() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("tree");
        let saved = dir.path().join("index.bin");
        let rules = SearchRules::default();
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/b/note.txt"), "").unwrap();
        drop(reopened(&root, &saved, &rules));
        let written = file_id(&saved);

        let mut session = reopened(&root, &saved, &rules);
        assert_eq!(found(&mut session, "note"), vec!["a/b/note.txt"]);
        drop(session);
        assert_eq!(file_id(&saved), written);

        retime(&root, &saved, |index| index.stamps.scanned_at = i64::MAX);
        let settled = file_id(&saved);
        drop(reopened(&root, &saved, &rules));
        assert_eq!(file_id(&saved), settled);
    }

    #[test]
    fn changes_made_while_closed_are_patched_into_a_saved_index() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("tree");
        let saved = dir.path().join("index.bin");
        let rules = SearchRules::default();
        for folder in [
            "gone/inner",
            "old/inner",
            "moved/deep/deeper",
            "target",
            "swap_a/same",
            "swap_b/same",
            "stays/put",
        ] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        for file in [
            "gone/inner/note-gone",
            "old/inner/note-old",
            "moved/deep/deeper/note-deep",
            "swap_a/same/note-a",
            "swap_b/same/note-b",
            "stays/put/note-removed",
            "stays/put/note-before",
            "note-turns-into-folder",
        ] {
            std::fs::write(root.join(file), "").unwrap();
        }
        drop(reopened(&root, &saved, &rules));
        retime(&root, &saved, |index| index.stamps.scanned_at = i64::MAX);

        std::fs::remove_dir_all(root.join("gone")).unwrap();
        std::fs::rename(root.join("old"), root.join("new")).unwrap();
        std::fs::rename(root.join("moved/deep"), root.join("target/deep")).unwrap();
        std::fs::rename(root.join("swap_a"), root.join("swap_c")).unwrap();
        std::fs::rename(root.join("swap_b"), root.join("swap_a")).unwrap();
        std::fs::rename(root.join("swap_c"), root.join("swap_b")).unwrap();
        std::fs::remove_file(root.join("stays/put/note-removed")).unwrap();
        std::fs::rename(
            root.join("stays/put/note-before"),
            root.join("stays/put/note-after"),
        )
        .unwrap();
        std::fs::write(root.join("stays/put/note-created"), "").unwrap();
        std::fs::remove_file(root.join("note-turns-into-folder")).unwrap();
        std::fs::create_dir_all(root.join("note-turns-into-folder/fresh")).unwrap();
        std::fs::write(root.join("note-turns-into-folder/fresh/note-new"), "").unwrap();

        let mut session = reopened(&root, &saved, &rules);
        assert_matches_a_fresh_walk(&mut session);
        drop(session);
        let mut stored = SearchSession::load_snapshot_only(root, false, &saved).unwrap();
        assert_matches_a_fresh_walk(&mut stored);
    }

    #[test]
    fn files_added_to_a_saved_index_can_be_removed_again() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("tree");
        let saved = dir.path().join("index.bin");
        let rules = SearchRules::default();
        let folders = ["a", "b", "c"];
        for folder in folders {
            std::fs::create_dir_all(root.join(folder)).unwrap();
            std::fs::write(root.join(folder).join("note"), "").unwrap();
        }
        drop(reopened(&root, &saved, &rules));
        for folder in folders {
            std::fs::write(root.join(folder).join("note-added"), "").unwrap();
        }
        drop(reopened(&root, &saved, &rules));
        for folder in folders {
            std::fs::remove_file(root.join(folder).join("note-added")).unwrap();
            let mut session = reopened(&root, &saved, &rules);
            assert_matches_a_fresh_walk(&mut session);
        }
    }

    #[test]
    fn a_change_that_leaves_a_recent_folder_time_alone_is_still_found() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("tree");
        let saved = dir.path().join("index.bin");
        let rules = SearchRules::default();
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("note-first"), "").unwrap();
        drop(reopened(&root, &saved, &rules));

        std::fs::write(root.join("note-second"), "").unwrap();
        retime(&root, &saved, |index| {
            index.stamps.root = Stamp::of(&rustix::fs::stat(&root).unwrap());
        });

        let mut session = reopened(&root, &saved, &rules);
        assert_eq!(found(&mut session, "note"), ["note-first", "note-second"]);
    }

    #[test]
    fn rule_files_edited_in_place_while_closed_take_effect() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("tree");
        let saved = dir.path().join("index.bin");
        let rules = SearchRules {
            respect_gitignore: true,
            exclude: Vec::new(),
        };
        std::fs::create_dir_all(root.join("repo/inner")).unwrap();
        std::fs::create_dir(root.join("shelf")).unwrap();
        std::fs::write(root.join("repo/.gitignore"), "nothing\n").unwrap();
        std::fs::write(root.join("repo/inner/note-ignored"), "").unwrap();
        std::fs::write(root.join("shelf/.hidden"), "nothing\n").unwrap();
        std::fs::write(root.join("shelf/note-hidden"), "").unwrap();
        let mut session = reopened(&root, &saved, &rules);
        assert_eq!(found(&mut session, "note").len(), 2);
        drop(session);

        std::fs::write(root.join("repo/.gitignore"), "note-ignored\n").unwrap();
        let mut session = reopened(&root, &saved, &rules);
        assert_eq!(found(&mut session, "note"), vec!["shelf/note-hidden"]);
        drop(session);

        std::fs::write(root.join("shelf/.hidden"), "note-hidden\n").unwrap();
        let mut session = reopened(&root, &saved, &rules);
        assert!(found(&mut session, "note").is_empty());
    }

    #[test]
    fn a_folder_locked_while_closed_loses_its_files_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("tree");
        let saved = dir.path().join("index.bin");
        let rules = SearchRules::default();
        let locked = root.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("note"), "").unwrap();
        drop(reopened(&root, &saved, &rules));

        let mode = std::os::unix::fs::PermissionsExt::from_mode;
        std::fs::set_permissions(&locked, mode(0o000)).unwrap();
        for _ in 0..2 {
            let mut session = reopened(&root, &saved, &rules);
            let answer = session.query("note", 10, &root, None);
            assert!(answer.hits.is_empty());
            assert_eq!(answer.partial, Some("unreadable"));
        }
        std::fs::set_permissions(&locked, mode(0o700)).unwrap();
        let mut session = reopened(&root, &saved, &rules);
        assert_eq!(found(&mut session, "note"), vec!["locked/note"]);
    }

    #[test]
    fn an_index_saved_in_an_older_format_is_walked_again() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("tree");
        let saved = dir.path().join("index.bin");
        let rules = SearchRules::default();
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("note"), "").unwrap();
        drop(reopened(&root, &saved, &rules));

        let mut bytes = std::fs::read(&saved).unwrap();
        bytes[8..12].copy_from_slice(&2u32.to_le_bytes());
        let end = bytes.len() - 4;
        let crc = crc32fast::hash(&bytes[..end]);
        bytes[end..].copy_from_slice(&crc.to_le_bytes());
        std::fs::write(&saved, bytes).unwrap();
        assert!(SearchSession::load_snapshot_only(root.clone(), false, &saved).is_none());

        let mut session = reopened(&root, &saved, &rules);
        assert_eq!(found(&mut session, "note"), vec!["note"]);
        assert!(SearchSession::load_snapshot_only(root, false, &saved).is_some());
    }

    #[test]
    fn excluded_terms_with_choice_priors_match_reference_ranking() {
        use super::matcher::WORD;
        use super::priors::combined_priors;
        use super::query::parse_query;
        use super::score::{RankOrder, class, class_counts, last_class, select_head};

        let cache = tempfile::tempdir().unwrap();
        let scope = Path::new("/root/tally");
        let paths: &[(&[u8], bool)] = &[
            (b"root.txt", false),
            (b"a", true),
            (b"a/report.txt", false),
            (b"a/report_test.txt", false),
            (b"a/notes.txt", false),
            (b"caf\xc3\xa9", true),
            (b"caf\xc3\xa9/report.txt", false),
            (b"caf\xc3\xa9/other.txt", false),
            (b"caf\xc3\xa9/test.txt", false),
            (b"caf\xc3\xa9/sub", true),
            (b"caf\xc3\xa9/sub/report.md", false),
            (b"src/core/file.rs", false),
            (b"src/core/test.rs", false),
            (b"t\xc3\xa9st/keep.txt", false),
            (b"t\xc3\xa9st/keep_test.txt", false),
            (b"b/report.final.txt", false),
            (b"b/other.txt", false),
        ];
        let mut index = Index::new();
        for &(path, is_dir) in paths {
            assert!(index.push_path(path, is_dir));
        }
        index.finish();
        let choices = ChoiceStore::open(cache.path());
        choices.track_choice("!test", &scope.join("café/report.txt"));
        let frecency = FrecencyStore::open(cache.path());
        for rel in ["a/report.txt", "café/report.txt", "café/sub/report.md"] {
            frecency.track_open(&scope.join(rel));
        }
        let priors = combined_priors(Some(&frecency), Some(&choices));
        let query = "!test";
        let limit = 1000;
        let parsed = parse_query(query);
        assert!(parsed.text.is_empty());
        let mut hits: Vec<(i32, u32)> = (0..index.len())
            .filter(|&row| {
                let entry = index.rows[row];
                let is_dir = entry.flags().is_dir();
                let leaf = index.names.get(entry.name);
                parsed.filters.matches_leaf(leaf, is_dir)
                    && parsed.filters.matches_excluded_path(&index.raw(row))
            })
            .map(|row| (WORD, row as u32))
            .collect();
        priors.apply_reference(query, scope, scope, &index, &mut hits);
        let counts = class_counts(&hits);
        let total = hits.len();
        let window = limit.min(total);
        let last = last_class(&counts, window);
        let mut head: Vec<_> = hits
            .into_iter()
            .filter(|hit| last.is_some_and(|last| class(hit.0) <= last))
            .collect();
        let order = RankOrder::new(&index, &head, false);
        let cmp = |a: &(i32, u32), b: &(i32, u32)| order.cmp(&index, a, b);
        let _ = select_head(&mut head, window, |hit| order.key(&index, hit).1, cmp);
        let expected: Vec<_> = head
            .into_iter()
            .take(window)
            .map(|(score, row)| {
                let row = row as usize;
                let flags = index.row_flags(row);
                (index.raw(row), flags.is_dir(), flags.rule_hidden(), score)
            })
            .collect();
        let mut session = SearchSession::from_index(scope.to_path_buf(), false, index);
        let answer = session.query(query, limit, scope, Some(&priors));
        assert_eq!(answer.total, total);
        let actual: Vec<_> = answer
            .hits
            .into_iter()
            .map(|hit| (hit.rel_path, hit.is_dir, hit.rule_hidden, hit.score))
            .collect();
        assert_eq!(actual, expected);
    }
}
