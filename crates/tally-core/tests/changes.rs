mod own_home;

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use tally_core::archive::{self, ArchiveFormat, Compression};
use tally_core::journal::{self, Journal};
use tally_core::operations::{ConflictChoice, HistoryAction, OpContext};
use tally_core::task::Task;
use tally_core::trash;

const OLD: u64 = 1_000_000_000;

static TRASH_LOCK: Mutex<()> = Mutex::new(());

struct TrashGuard {
    _held: MutexGuard<'static, ()>,
    old: Option<std::ffi::OsString>,
}

impl TrashGuard {
    fn new() -> Self {
        let held = TRASH_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let old = std::env::var_os("TALLY_TRASH_DIR");
        Self { _held: held, old }
    }
}

impl Drop for TrashGuard {
    fn drop(&mut self) {
        unsafe {
            match self.old.take() {
                Some(value) => std::env::set_var("TALLY_TRASH_DIR", value),
                None => std::env::remove_var("TALLY_TRASH_DIR"),
            }
        }
    }
}

fn pause_transfer(task: &Task, records: &Path) {
    let ctx = OpContext {
        journal: Some(Journal::begin_in(records, task).unwrap()),
        ..Default::default()
    };
    let suspended = ctx.suspended.clone();
    let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ctx = OpContext {
        progress: Some(Arc::new(move |_| {
            if !fired.swap(true, Ordering::Relaxed) {
                suspended.store(true, Ordering::Release);
            }
        })),
        ..ctx
    };
    let report = task.perform(&ctx);
    assert!(report.suspended && report.failed.is_empty(), "{report:?}");
    ctx.journal.unwrap().paused();
}

fn resume_with(
    records: &Path,
    choice: ConflictChoice,
) -> (tally_core::operations::OpReport, usize) {
    let mut record = journal::unfinished_in(records).remove(0);
    record.tidy().unwrap();
    let (task, journal) = record.resume().unwrap();
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let ctx = OpContext {
        journal: Some(journal),
        conflict: Some(Arc::new({
            let asked = asked.clone();
            move |_| {
                asked.fetch_add(1, Ordering::Relaxed);
                choice
            }
        })),
        ..Default::default()
    };
    let report = task.perform(&ctx);
    let asked = asked.load(Ordering::Relaxed);
    if report.ok() {
        ctx.journal.unwrap().finish();
    } else {
        ctx.journal.unwrap().paused();
    }
    (report, asked)
}

fn old_time(path: &Path) {
    let file = fs::File::open(path).unwrap();
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(OLD))
        .unwrap();
}

#[test]
fn a_resumed_transfer_does_not_take_or_replace_a_destination_that_appeared() {
    for (moving, old, same_size) in [
        (false, true, true),
        (false, false, false),
        (true, true, true),
        (true, false, false),
    ] {
        let here = tempfile::tempdir().unwrap();
        let there = tempfile::tempdir_in(own_home::other_drive()).unwrap();
        let records = tempfile::tempdir().unwrap();
        let source = here.path().join("photo");
        fs::write(&source, vec![b'S'; 4096]).unwrap();
        if old {
            old_time(&source);
        }
        let dest = there.path().join("dest");
        fs::create_dir(&dest).unwrap();
        let task = if moving {
            Task::Move {
                paths: vec![source.clone()],
                dest: dest.clone(),
            }
        } else {
            Task::Copy {
                paths: vec![source.clone()],
                dest: dest.clone(),
            }
        };
        let records = records.path().join("records");
        pause_transfer(&task, &records);
        let target = dest.join("photo");
        let external = if same_size {
            vec![b'E'; 4096]
        } else {
            vec![b'E'; 11]
        };
        fs::write(&target, &external).unwrap();
        if old {
            old_time(&target);
        }
        let (report, asked) = resume_with(&records, ConflictChoice::Skip);
        assert!(
            asked >= 1,
            "moving {moving} old {old} same {same_size}: asked none, {report:?}"
        );
        assert!(
            report.ok(),
            "moving {moving} old {old} same {same_size}: {report:?}"
        );
        assert_eq!(
            report.skipped, 1,
            "moving {moving} old {old} same {same_size}: {report:?}"
        );
        assert_eq!(fs::read(&target).unwrap(), external);
        assert_eq!(fs::read(&source).unwrap(), vec![b'S'; 4096]);
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 1);
    }
}

#[test]
fn undo_move_does_not_restore_an_emptied_folder_through_a_link() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = root.join("source");
    let dest = root.join("dest");
    let existing = dest.join("source");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&existing).unwrap();
    fs::write(source.join("a"), "one").unwrap();
    fs::write(source.join("b"), "two").unwrap();
    let ctx = OpContext {
        conflict: Some(Arc::new(|conflict| {
            if conflict.is_dir {
                ConflictChoice::Merge
            } else {
                ConflictChoice::Skip
            }
        })),
        ..Default::default()
    };
    let report = tally_core::operations::move_paths(std::slice::from_ref(&source), &dest, &ctx);
    assert!(report.ok(), "{report:?}");
    assert!(!report.emptied.is_empty());
    let action = HistoryAction::Move {
        pairs: report.moved,
        emptied: report.emptied,
    };
    let outside = root.join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, &source).unwrap();
    let undone = action.reverse();
    assert!(
        !matches!(undone, Ok(ref report) if report.ok()),
        "{undone:?}"
    );
    assert_eq!(
        fs::read_dir(&outside).unwrap().count(),
        0,
        "undo wrote through the link"
    );
    assert_eq!(fs::read(existing.join("a")).unwrap(), b"one");
    assert_eq!(fs::read(existing.join("b")).unwrap(), b"two");
}

#[test]
fn a_tar_round_trip_keeps_raw_names_and_links() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = root.join("src");
    fs::create_dir(&source).unwrap();
    let raw = source.join(OsStr::from_bytes(b"raw\xff"));
    fs::write(&raw, "data").unwrap();
    let link = source.join(OsStr::from_bytes(b"link\xfe"));
    symlink(OsStr::from_bytes(b"raw\xff"), &link).unwrap();
    let archive_path = root.join("out.tar");
    let ctx = OpContext::default();
    let report = archive::create(
        std::slice::from_ref(&source),
        &archive_path,
        ArchiveFormat::Tar,
        Compression::None,
        None,
        &ctx,
    )
    .unwrap();
    assert!(report.ok(), "{report:?}");
    let out = root.join("out");
    let report = archive::extract(&archive_path, None, &out, None, &ctx).unwrap();
    assert!(report.ok(), "{report:?}");
    let extracted = out.join("src");
    assert_eq!(
        fs::read(extracted.join(OsStr::from_bytes(b"raw\xff"))).unwrap(),
        b"data"
    );
    assert_eq!(
        fs::read_link(extracted.join(OsStr::from_bytes(b"link\xfe"))).unwrap(),
        Path::new(OsStr::from_bytes(b"raw\xff"))
    );
    assert_eq!(fs::read_dir(&extracted).unwrap().count(), 2);
}

#[test]
fn archive_round_trips_keep_permissions_and_times() {
    for (format, name) in [
        (ArchiveFormat::Tar, "out.tar"),
        (ArchiveFormat::Zip, "out.zip"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let source = root.join("src");
        fs::create_dir(&source).unwrap();
        let file = source.join("file");
        fs::write(&file, "data").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        old_time(&file);
        fs::set_permissions(&source, fs::Permissions::from_mode(0o750)).unwrap();
        old_time(&source);
        let archive_path = root.join(name);
        let ctx = OpContext::default();
        let report = archive::create(
            std::slice::from_ref(&source),
            &archive_path,
            format,
            Compression::None,
            None,
            &ctx,
        )
        .unwrap();
        assert!(report.ok(), "{report:?}");
        let out = root.join("out");
        let report = archive::extract(&archive_path, None, &out, None, &ctx).unwrap();
        assert!(report.ok(), "{report:?}");
        let extracted = out.join("src");
        let meta = fs::metadata(extracted.join("file")).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o640);
        assert_eq!(
            meta.modified().unwrap(),
            SystemTime::UNIX_EPOCH + Duration::from_secs(OLD)
        );
        let folder = fs::metadata(&extracted).unwrap();
        assert_eq!(folder.permissions().mode() & 0o777, 0o750);
        assert_eq!(
            folder.modified().unwrap(),
            SystemTime::UNIX_EPOCH + Duration::from_secs(OLD)
        );
    }
}

#[test]
fn a_paused_transfer_keeps_what_was_copied_before_it() {
    let here = tempfile::tempdir().unwrap();
    let there = tempfile::tempdir().unwrap();
    let records = tempfile::tempdir().unwrap();
    let source = here.path().join("note");
    fs::write(&source, "data").unwrap();
    let dest = there.path().join("dest");
    fs::create_dir(&dest).unwrap();
    let task = Task::Copy {
        paths: vec![source.clone()],
        dest: dest.clone(),
    };
    let records = records.path().join("records");
    pause_transfer(&task, &records);
    assert!(fs::read_dir(&dest).unwrap().next().is_none());
    let (report, _) = resume_with(&records, ConflictChoice::Skip);
    assert!(report.ok(), "{report:?}");
    assert_eq!(fs::read(dest.join("note")).unwrap(), b"data");
}

mod rich {
    use std::collections::{BTreeMap, HashMap};
    use std::ffi::OsStr;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    use tally_core::operations::{self, ConflictChoice, HistoryAction, OpContext, OpReport};
    use tally_core::task::Task;
    use tally_core::{Entry, trash};
    use tear_pbt::prelude::*;

    const TRASH: &str = "TALLY_TRASH_DIR";
    const LETTERS: &[u8] = b"ab.~ %\n\\'\"*#?=\x01\x7f\xc3\xa9\xff";
    const FOLDER_MODES: [u32; 4] = [0o700, 0o755, 0o775, 0o1777];
    const FILE_MODES: [u32; 3] = [0o600, 0o644, 0o755];
    const OLDEST: u64 = 1_000_000_000;
    const NEWEST_PLANTED: u64 = OLDEST + 10_000;
    const SPARSE: usize = 8192;

    #[derive(Clone, Copy, Debug, Arbitrary)]
    enum Item {
        #[arbitrary(weight = 3)]
        File(u8),
        #[arbitrary(weight = 3)]
        Folder(u8),
        Sparse(u8),
        Link,
        Hard(u8),
    }

    #[derive(Clone, Debug, Arbitrary)]
    struct Planted {
        into: u8,
        #[arbitrary(with = name())]
        name: Vec<u8>,
        item: Item,
    }

    #[derive(Clone, Copy, Debug, Arbitrary)]
    enum Answer {
        Skip,
        KeepBoth,
        Merge,
    }

    #[derive(Clone, Debug, Arbitrary)]
    enum Step {
        #[arbitrary(weight = 3)]
        Copy(u8, u8, u8, Answer),
        #[arbitrary(weight = 3)]
        Move(u8, u8, u8, Answer),
        Trash(u8, u8),
        Restore(u8),
        Rename(u8, #[arbitrary(with = name())] Vec<u8>),
        Rotate(u8),
        Folder(u8, #[arbitrary(with = name())] Vec<u8>),
        File(u8, #[arbitrary(with = name())] Vec<u8>),
        Link(u8, #[arbitrary(with = name())] Vec<u8>, bool),
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Node {
        File {
            bytes: Vec<u8>,
            mode: u32,
            modified: Option<u64>,
            attribute: Option<Vec<u8>>,
            group: u64,
        },
        Folder {
            mode: u32,
            attribute: Option<Vec<u8>>,
        },
        Link(PathBuf),
    }

    type Tree = BTreeMap<PathBuf, Node>;

    fn name() -> Gen<Vec<u8>> {
        gens::vec(gens::usize_range(0..=LETTERS.len() - 1), 1..=3).map(|picks| {
            let name: Vec<u8> = picks.into_iter().map(|pick| LETTERS[pick]).collect();
            match name.as_slice() {
                b"." | b".." => b"a".to_vec(),
                _ => name,
            }
        })
    }

    fn attribute(path: &Path) -> Option<Vec<u8>> {
        use rustix::fs::{getxattr, getxattr_query};
        let len = getxattr_query(path, "user.tag").ok()?;
        let mut value = vec![0; len];
        let count = getxattr(path, "user.tag", &mut value).ok()?;
        value.truncate(count);
        Some(value)
    }

    fn tree(root: &Path) -> Tree {
        let mut found: Vec<(PathBuf, PathBuf)> = walkdir::WalkDir::new(root)
            .min_depth(1)
            .follow_links(false)
            .into_iter()
            .map(|entry| {
                let path = entry.unwrap().into_path();
                let relative = path.strip_prefix(root).unwrap().to_owned();
                (relative, path)
            })
            .collect();
        found.sort_by(|a, b| a.0.cmp(&b.0));
        let mut groups: HashMap<(u64, u64), u64> = HashMap::new();
        let mut next_group = 0;
        let mut out = Tree::new();
        for (relative, path) in found {
            let meta = path.symlink_metadata().unwrap();
            let mode = meta.permissions().mode() & 0o7777;
            let modified = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map(|time| time.as_secs())
                .filter(|time| *time <= NEWEST_PLANTED);
            let node = if meta.is_symlink() {
                Node::Link(fs::read_link(&path).unwrap())
            } else if meta.is_dir() {
                Node::Folder {
                    mode,
                    attribute: attribute(&path),
                }
            } else {
                let key = (meta.dev(), meta.ino());
                let group = *groups.entry(key).or_insert_with(|| {
                    let group = next_group;
                    next_group += 1;
                    group
                });
                Node::File {
                    bytes: fs::read(&path).unwrap(),
                    mode,
                    modified,
                    attribute: attribute(&path),
                    group,
                }
            };
            out.insert(relative, node);
        }
        out
    }

    fn folders(root: &Path) -> Vec<PathBuf> {
        std::iter::once(root.to_owned())
            .chain(tree(root).into_iter().filter_map(|(path, node)| {
                matches!(node, Node::Folder { .. }).then(|| root.join(path))
            }))
            .collect()
    }

    fn pick<T: Clone>(from: &[T], index: u8) -> Option<T> {
        (!from.is_empty()).then(|| from[usize::from(index) % from.len()].clone())
    }

    fn siblings(root: &Path, first: u8, count: u8) -> Vec<PathBuf> {
        let all: Vec<PathBuf> = tree(root).into_keys().map(|path| root.join(path)).collect();
        let Some(chosen) = pick(&all, first) else {
            return Vec::new();
        };
        all.iter()
            .filter(|path| path.parent() == chosen.parent() && **path >= chosen)
            .take(1 + usize::from(count % 3))
            .cloned()
            .collect()
    }

    fn plant(root: &Path, items: &[Planted]) {
        for (index, Planted { into, name, item }) in items.iter().enumerate() {
            let folder = pick(&folders(root), *into).unwrap();
            let path = folder.join(OsStr::from_bytes(name));
            if path.symlink_metadata().is_ok() {
                continue;
            }
            let made = SystemTime::UNIX_EPOCH + Duration::from_secs(OLDEST + index as u64);
            match item {
                Item::File(seed) => {
                    let size = usize::from(*seed) * 300 % 2000;
                    fs::write(&path, vec![index as u8; size]).unwrap();
                    let mode = FILE_MODES[usize::from(*seed) % FILE_MODES.len()];
                    fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
                    let file = fs::File::open(&path).unwrap();
                    file.set_modified(made).unwrap();
                    use rustix::fs::{XattrFlags, setxattr};
                    setxattr(&path, "user.tag", name.as_slice(), XattrFlags::empty()).unwrap();
                }
                Item::Folder(seed) => {
                    fs::create_dir(&path).unwrap();
                    let mode = FOLDER_MODES[usize::from(*seed) % FOLDER_MODES.len()];
                    fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
                    use rustix::fs::{XattrFlags, setxattr};
                    setxattr(&path, "user.tag", name.as_slice(), XattrFlags::empty()).unwrap();
                }
                Item::Sparse(seed) => {
                    let length = SPARSE + usize::from(*seed) * 512 % SPARSE;
                    let file = fs::File::create(&path).unwrap();
                    file.set_len(length as u64).unwrap();
                    use std::os::unix::fs::FileExt;
                    file.write_all_at(b"mid", (length / 2) as u64).unwrap();
                    drop(file);
                    let mode = FILE_MODES[usize::from(*seed) % FILE_MODES.len()];
                    fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
                    let file = fs::File::open(&path).unwrap();
                    file.set_modified(made).unwrap();
                }
                Item::Link => symlink(OsStr::from_bytes(name), &path).unwrap(),
                Item::Hard(seed) => {
                    let files: Vec<PathBuf> = tree(root)
                        .into_iter()
                        .filter_map(|(relative, node)| {
                            matches!(node, Node::File { .. }).then(|| root.join(relative))
                        })
                        .collect();
                    if let Some(target) = pick(&files, *seed) {
                        fs::hard_link(target, &path).unwrap();
                    }
                }
            }
        }
        let mut index = 0u64;
        for folder in folders(root).into_iter().skip(1) {
            if folder.symlink_metadata().unwrap().is_dir() {
                let time = SystemTime::UNIX_EPOCH + Duration::from_secs(OLDEST + 1000 + index);
                let file = fs::File::open(&folder).unwrap();
                file.set_modified(time).unwrap();
                index += 1;
            }
        }
    }

    fn answering(answer: Answer) -> OpContext {
        OpContext {
            conflict: Some(Arc::new(move |conflict| match answer {
                Answer::Merge if conflict.is_dir => ConflictChoice::Merge,
                Answer::Skip => ConflictChoice::Skip,
                Answer::KeepBoth | Answer::Merge => ConflictChoice::KeepBoth,
            })),
            ..OpContext::default()
        }
    }

    fn some<T>(items: Vec<T>, wrap: impl FnOnce(Vec<T>) -> HistoryAction) -> Option<HistoryAction> {
        (!items.is_empty()).then(|| wrap(items))
    }

    fn perform(root: &Path, trash_root: &Path, step: &Step) -> Option<HistoryAction> {
        match step {
            Step::Copy(first, count, into, answer) => {
                let into = pick(&folders(root), *into)?;
                let report =
                    operations::copy(&siblings(root, *first, *count), &into, &answering(*answer));
                let copies = if report.copied.is_empty() {
                    Vec::new()
                } else {
                    report.copy_records()
                };
                some(copies, |copies| HistoryAction::Copy { copies })
            }
            Step::Move(first, count, into, answer) => {
                let into = pick(&folders(root), *into)?;
                let report = operations::move_paths(
                    &siblings(root, *first, *count),
                    &into,
                    &answering(*answer),
                );
                (!report.moved.is_empty() || !report.emptied.is_empty()).then_some(
                    HistoryAction::Move {
                        pairs: report.moved,
                        emptied: report.emptied,
                    },
                )
            }
            Step::Trash(first, count) => {
                let report =
                    trash::trash_paths(&siblings(root, *first, *count), &OpContext::default());
                some(report.trashed, |items| HistoryAction::Trash { items })
            }
            Step::Restore(first) => {
                let items: Vec<_> = trash::list_items()
                    .ok()?
                    .into_iter()
                    .filter(|item| item.trashed_path.starts_with(trash_root))
                    .collect();
                let item = pick(&items, *first)?;
                let entry = Entry::from_path(&item.trashed_path, false);
                let task = Task::Restore {
                    items: vec![(&entry).into()],
                };
                let report = task.perform(&OpContext::default());
                if !report.failed.is_empty() {
                    return None;
                }
                task.undoable(&report)
            }
            Step::Rename(first, name) => {
                let path = siblings(root, *first, 0).pop()?;
                let name = std::str::from_utf8(name).ok()?;
                let renamed = operations::rename_one(&path, name).ok()?;
                (path != renamed).then(|| HistoryAction::Move {
                    pairs: vec![(path, renamed)],
                    emptied: Vec::new(),
                })
            }
            Step::Rotate(first) => {
                let paths = siblings(root, *first, 2);
                let next = paths.iter().cycle().skip(1);
                let pairs: Vec<_> = paths.iter().cloned().zip(next.cloned()).collect();
                let report = operations::batch_rename(&pairs, &OpContext::default()).ok()?;
                report
                    .ok()
                    .then_some(HistoryAction::Rename { pairs })
                    .filter(|_| paths.len() > 1)
            }
            Step::Folder(into, name) => {
                let folder = pick(&folders(root), *into)?;
                let name = std::str::from_utf8(name).ok()?;
                let path = operations::create_dir(&folder, name).ok()?;
                Some(HistoryAction::CreateDir { paths: vec![path] })
            }
            Step::File(into, name) => {
                let folder = pick(&folders(root), *into)?;
                let name = std::str::from_utf8(name).ok()?;
                let path = operations::create_file(&folder, name, b"new").ok()?;
                Some(operations::created_file(
                    path,
                    Arc::from(&b"new"[..]),
                    operations::new_file_mode(),
                ))
            }
            Step::Link(into, name, hard) => {
                let folder = pick(&folders(root), *into)?;
                let name = std::str::from_utf8(name).ok()?;
                let link = folder.join(name);
                if link.symlink_metadata().is_ok() {
                    return None;
                }
                let candidates: Vec<PathBuf> = tree(root)
                    .into_iter()
                    .filter_map(|(relative, node)| match (&node, hard) {
                        (Node::File { .. }, true) | (_, false) => Some(root.join(relative)),
                        _ => None,
                    })
                    .collect();
                let target = pick(&candidates, *into)?;
                operations::create_link(&target, &link, *hard).ok()?;
                Some(HistoryAction::Link {
                    links: vec![(link, target)],
                    hard: *hard,
                })
            }
        }
    }

    fn replay(action: HistoryAction, undo: bool, when: &str) -> HistoryAction {
        let shown = format!("{action:?}");
        let ctx = OpContext::default();
        let result = if undo {
            action.reverse_with(&ctx)
        } else {
            action.forward(&ctx)
        };
        prop_assert!(result.is_ok(), "{when}: {:?}\n{shown}", result.err());
        let report: OpReport = result.unwrap();
        prop_assert!(
            !report.failed.is_empty() || report.ok(),
            "{when}: {report:?}\n{shown}"
        );
        prop_assert!(report.ok(), "{when}: {:?}\n{shown}", report.failed);
        let (done, retry) = action.reconciled(undo, &report);
        prop_assert!(retry.is_none(), "{when} left work to retry\n{shown}");
        prop_assert!(done.is_some(), "{when} forgot the step\n{shown}");
        done.unwrap()
    }

    fn same(root: &Path, wanted: &Tree, when: &str) {
        let found = tree(root);
        let missing: Vec<_> = wanted
            .iter()
            .filter(|(p, n)| found.get(*p) != Some(n))
            .collect();
        let extra: Vec<_> = found
            .iter()
            .filter(|(p, n)| wanted.get(*p) != Some(n))
            .collect();
        prop_assert!(
            missing.is_empty() && extra.is_empty(),
            "{when}\nwanted {missing:?}\nfound {extra:?}"
        );
    }

    #[test]
    fn any_rich_history_undoes_and_redoes_exactly() {
        let _guard = super::TrashGuard::new();
        let planted = gens::vec(Planted::arbitrary(), 1..=9);
        let steps = gens::vec(Step::arbitrary(), 1..=6);
        property((planted, steps), |cx, (planted, steps)| {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("work");
            fs::create_dir(&root).unwrap();
            let root = root.canonicalize().unwrap();
            let trash_root = dir.path().join("trash");
            fs::create_dir(&trash_root).unwrap();
            unsafe { std::env::set_var(TRASH, &trash_root) };
            plant(&root, &planted);
            let mut states = vec![tree(&root)];
            let mut history = Vec::new();
            for step in &steps {
                match perform(&root, &trash_root, step) {
                    Some(action) => {
                        cx.collect(action.label());
                        history.push(action);
                        states.push(tree(&root));
                    }
                    None => same(&root, states.last().unwrap(), "a step that did nothing"),
                }
            }
            for round in 0..2 {
                for index in (0..history.len()).rev() {
                    let before = history[index].clone();
                    let done = replay(before.clone(), true, "undo");
                    HistoryAction::follow_trash(&mut history[..index], &before, &done, true);
                    history[index] = done;
                    same(
                        &root,
                        &states[index],
                        &format!("undo {index}, round {round}"),
                    );
                }
                for index in 0..history.len() {
                    let before = history[index].clone();
                    let done = replay(before.clone(), false, "redo");
                    history[index + 1..].reverse();
                    HistoryAction::follow_trash(&mut history[index + 1..], &before, &done, false);
                    history[index + 1..].reverse();
                    history[index] = done;
                    same(
                        &root,
                        &states[index + 1],
                        &format!("redo {index}, round {round}"),
                    );
                }
            }
        })
        .id("any_rich_history_undoes_and_redoes_exactly")
        .runs(200)
        .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
        .check();
    }
}

#[test]
fn undoing_a_merged_move_restores_the_source_folder_metadata() {
    use rustix::fs::{XattrFlags, getxattr, getxattr_query, setxattr};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = root.join("source");
    let dest = root.join("dest");
    let existing = dest.join("source");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&existing).unwrap();
    fs::write(source.join("a"), "one").unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o750)).unwrap();
    setxattr(&source, "user.folder", b"tag", XattrFlags::empty()).unwrap();
    old_time(&source);
    let ctx = OpContext {
        conflict: Some(Arc::new(|conflict| {
            if conflict.is_dir {
                ConflictChoice::Merge
            } else {
                ConflictChoice::Skip
            }
        })),
        ..Default::default()
    };
    let report = tally_core::operations::move_paths(std::slice::from_ref(&source), &dest, &ctx);
    assert!(report.ok(), "{report:?}");
    assert!(!source.exists());
    let action = HistoryAction::Move {
        pairs: report.moved,
        emptied: report.emptied,
    };
    assert!(action.reverse().unwrap().ok());
    let meta = fs::symlink_metadata(&source).unwrap();
    assert_eq!(meta.permissions().mode() & 0o7777, 0o750);
    assert_eq!(
        meta.modified().unwrap(),
        SystemTime::UNIX_EPOCH + Duration::from_secs(OLD)
    );
    let len = getxattr_query(&source, "user.folder").unwrap();
    let mut value = vec![0; len];
    let count = getxattr(&source, "user.folder", &mut value).unwrap();
    assert_eq!(&value[..count], b"tag");
    assert_eq!(fs::read(source.join("a")).unwrap(), b"one");
}

#[test]
fn undoing_a_folder_copy_never_removes_a_file_added_while_it_was_paused() {
    for extra in [true, false] {
        let here = tempfile::tempdir().unwrap();
        let there = tempfile::tempdir().unwrap();
        let records = tempfile::tempdir().unwrap();
        let source = here.path().join("album");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("a"), "one").unwrap();
        fs::write(source.join("b"), "two").unwrap();
        let dest = there.path().join("dest");
        fs::create_dir(&dest).unwrap();
        let task = Task::Copy {
            paths: vec![source.clone()],
            dest: dest.clone(),
        };
        let records = records.path().join("records");
        pause_transfer(&task, &records);
        let target = dest.join("album");
        let outside = "outside";
        if extra {
            fs::write(target.join("extra"), outside).unwrap();
        } else {
            fs::write(target.join("a"), outside).unwrap();
        }
        let (report, _) = resume_with(&records, ConflictChoice::Skip);
        assert!(report.ok() || !report.failed.is_empty());
        let action = HistoryAction::Copy {
            copies: report.copy_records(),
        };
        if !action.clone().label().is_empty() {
            let undone = action.reverse();
            if let Ok(found) = undone {
                assert!(!found.ok() || !target.exists());
            }
        }
        let kept = if extra {
            target.join("extra")
        } else {
            target.join("a")
        };
        assert_eq!(fs::read(&kept).unwrap(), outside.as_bytes());
    }
}

#[test]
fn a_resumed_extraction_does_not_ignore_a_changed_destination_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = root.join("album");
    fs::create_dir(&source).unwrap();
    for at in 0..10u8 {
        fs::write(source.join(format!("n{at}")), vec![b'a' + at; 600]).unwrap();
    }
    let archive = root.join("album.tar");
    let ctx = OpContext::default();
    let packed = archive::create(
        std::slice::from_ref(&source),
        &archive,
        ArchiveFormat::Tar,
        Compression::None,
        None,
        &ctx,
    )
    .unwrap();
    assert!(packed.ok(), "{packed:?}");
    let dest = root.join("out");
    let records = root.join("records");
    let task = Task::Extract {
        archive,
        members: None,
        named: Vec::new(),
        dest: dest.clone(),
        password: None,
    };
    let journal = Journal::begin_in(&records, &task).unwrap();
    let ctx = OpContext {
        journal: Some(journal),
        ..Default::default()
    };
    let suspended = ctx.suspended.clone();
    let ctx = OpContext {
        progress: Some(Arc::new(move |progress| {
            if progress.done_items >= 3 {
                suspended.store(true, Ordering::Release);
            }
        })),
        ..ctx
    };
    let report = task.perform(&ctx);
    assert!(report.suspended, "{report:?}");
    ctx.journal.unwrap().paused();
    let changed = dest.join("album/n0");
    fs::write(&changed, vec![b'z'; 600]).unwrap();
    let mut record = journal::unfinished_in(&records).remove(0);
    record.tidy().unwrap();
    let (task, journal) = record.resume().unwrap();
    let ctx = OpContext {
        journal: Some(journal),
        ..Default::default()
    };
    let report = task.perform(&ctx);
    assert_eq!(fs::read(&changed).unwrap(), vec![b'z'; 600]);
    assert!(!report.ok(), "{report:?}");
    ctx.journal.unwrap().paused();
}

#[test]
fn a_tar_round_trip_keeps_hard_links() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = root.join("src");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("a"), "data").unwrap();
    fs::hard_link(source.join("a"), source.join("b")).unwrap();
    let archive_path = root.join("out.tar");
    let ctx = OpContext::default();
    let report = archive::create(
        std::slice::from_ref(&source),
        &archive_path,
        ArchiveFormat::Tar,
        Compression::None,
        None,
        &ctx,
    )
    .unwrap();
    assert!(report.ok(), "{report:?}");
    let out = root.join("out");
    let report = archive::extract(&archive_path, None, &out, None, &ctx).unwrap();
    assert!(report.ok(), "{report:?}");
    let a = out.join("src/a");
    let b = out.join("src/b");
    assert_eq!(
        fs::metadata(&a).unwrap().ino(),
        fs::metadata(&b).unwrap().ino()
    );
    assert_eq!(fs::read(&b).unwrap(), b"data");
}

#[test]
fn undoing_a_created_file_leaves_a_changed_file_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("note");
    let created = tally_core::operations::create_file(dir.path(), "note", b"mine").unwrap();
    let action = tally_core::operations::created_file(
        path.clone(),
        Arc::from(&b"mine"[..]),
        tally_core::operations::new_file_mode(),
    );
    fs::write(&path, "theirs").unwrap();
    let undone = action.reverse().unwrap();
    assert!(!undone.ok(), "{undone:?}");
    assert_eq!(fs::read(&path).unwrap(), b"theirs");
    assert_eq!(created, path);
}

#[test]
fn continuing_a_trash_keeps_a_new_file_at_the_old_name() {
    let _guard = TrashGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let a = root.join("a");
    let b = root.join("b");
    let c = root.join("c");
    fs::write(&a, "one").unwrap();
    fs::write(&b, "two").unwrap();
    fs::write(&c, "three").unwrap();
    let records = root.join("records");
    let task = Task::Trash {
        paths: vec![a.clone(), b.clone(), c.clone()],
    };
    let ctx = OpContext {
        journal: Some(Journal::begin_in(&records, &task).unwrap()),
        ..Default::default()
    };
    let suspended = ctx.suspended.clone();
    let ctx = OpContext {
        progress: Some(Arc::new(move |progress| {
            if progress.done_items == 1 {
                suspended.store(true, Ordering::Release);
            }
        })),
        ..ctx
    };
    let report = task.perform(&ctx);
    assert!(report.suspended && report.failed.is_empty(), "{report:?}");
    ctx.journal.unwrap().paused();
    fs::write(&a, "replacement").unwrap();
    let mut record = journal::unfinished_in(&records).remove(0);
    record.tidy().unwrap();
    let (task, journal) = record.resume().unwrap();
    let ctx = OpContext {
        journal: Some(journal),
        ..Default::default()
    };
    let report = task.perform(&ctx);
    assert!(report.ok(), "{report:?}");
    assert_eq!(fs::read(&a).unwrap(), b"replacement");
    assert!(!b.exists() && !c.exists());
    let trash = trash::list_items().unwrap();
    let names: Vec<_> = trash
        .iter()
        .filter(|item| item.original_path.starts_with(root))
        .map(|item| item.original_path.clone())
        .collect();
    assert!(names.contains(&a) && names.contains(&b) && names.contains(&c));
    assert_eq!(names.len(), 3);
    ctx.journal.unwrap().finish();
}

#[test]
fn cancelling_during_progress_stops_before_the_current_item() {
    let _guard = TrashGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let a = root.join("a");
    let b = root.join("b");
    fs::write(&a, "one").unwrap();
    fs::write(&b, "two").unwrap();
    let ctx = OpContext::default();
    let cancel = ctx.cancel.clone();
    let ctx = OpContext {
        progress: Some(Arc::new(move |progress| {
            if progress.done_items == 1 {
                cancel.store(true, Ordering::Release);
            }
        })),
        ..ctx
    };
    let report = trash::trash_paths(&[a.clone(), b.clone()], &ctx);
    assert!(report.cancelled, "{report:?}");
    assert!(!a.exists());
    assert_eq!(fs::read(&b).unwrap(), b"two");
}

#[test]
fn continuing_a_move_does_not_move_a_new_file_at_the_old_source() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let a = root.join("a");
    let b = root.join("b");
    let dest = root.join("dest");
    fs::create_dir(&dest).unwrap();
    fs::write(&a, "one").unwrap();
    fs::write(&b, "two").unwrap();
    let records = root.join("records");
    let task = Task::Move {
        paths: vec![a.clone(), b.clone()],
        dest: dest.clone(),
    };
    let ctx = OpContext {
        journal: Some(Journal::begin_in(&records, &task).unwrap()),
        ..Default::default()
    };
    let suspended = ctx.suspended.clone();
    let ctx = OpContext {
        progress: Some(Arc::new(move |progress| {
            if progress.done_items == 1 {
                suspended.store(true, Ordering::Release);
            }
        })),
        ..ctx
    };
    let report = task.perform(&ctx);
    assert!(report.suspended && report.failed.is_empty(), "{report:?}");
    ctx.journal.unwrap().paused();
    fs::write(&a, "replacement").unwrap();
    let mut record = journal::unfinished_in(&records).remove(0);
    record.tidy().unwrap();
    let (task, journal) = record.resume().unwrap();
    let ctx = OpContext {
        journal: Some(journal),
        ..Default::default()
    };
    let report = task.perform(&ctx);
    assert!(report.ok(), "{report:?}");
    assert_eq!(fs::read(&a).unwrap(), b"replacement");
    assert_eq!(fs::read(dest.join("a")).unwrap(), b"one");
    assert_eq!(fs::read(dest.join("b")).unwrap(), b"two");
    assert!(!b.exists());
    assert_eq!(fs::read_dir(&dest).unwrap().count(), 2);
    ctx.journal.unwrap().finish();
}

#[test]
fn concurrent_moves_into_the_same_folder_keep_both_files_whole() {
    for round in 0..60u8 {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let left = root.join("left");
        let right = root.join("right");
        let dest = root.join("dest");
        fs::create_dir(&left).unwrap();
        fs::create_dir(&right).unwrap();
        fs::create_dir(&dest).unwrap();
        let one = left.join(format!("note{}", round % 2));
        let two = right.join(format!("note{}", round % 2));
        let first = vec![b'A' + round % 20; 4096];
        let second = vec![b'a' + round % 20; 6000];
        fs::write(&one, &first).unwrap();
        fs::write(&two, &second).unwrap();
        let ctx = || OpContext {
            conflict: Some(Arc::new(|_| ConflictChoice::KeepBoth)),
            ..Default::default()
        };
        std::thread::scope(|scope| {
            scope.spawn(|| {
                tally_core::operations::move_paths(std::slice::from_ref(&one), &dest, &ctx());
            });
            scope.spawn(|| {
                tally_core::operations::move_paths(std::slice::from_ref(&two), &dest, &ctx());
            });
        });
        let mut found = Vec::new();
        for entry in fs::read_dir(&dest).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            assert!(!name.ends_with(".part"), "{name}");
            found.push(fs::read(&path).unwrap());
        }
        if one.exists() {
            assert_eq!(fs::read(&one).unwrap(), first);
            found.push(first.clone());
        }
        if two.exists() {
            assert_eq!(fs::read(&two).unwrap(), second);
            found.push(second.clone());
        }
        assert_eq!(found.iter().filter(|b| **b == first).count(), 1);
        assert_eq!(found.iter().filter(|b| **b == second).count(), 1);
    }
}

#[test]
fn undoing_a_copy_does_not_remove_a_same_time_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let src = root.join("src");
    let dst = root.join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::write(src.join("note"), "data").unwrap();
    old_time(&src.join("note"));
    let report = tally_core::operations::copy(&[src.join("note")], &dst, &OpContext::default());
    assert!(report.ok(), "{report:?}");
    let copy = dst.join("note");
    let replacement = dst.join(".replacement");
    fs::write(&replacement, "data").unwrap();
    old_time(&replacement);
    fs::rename(&replacement, &copy).unwrap();
    let action = HistoryAction::Copy {
        copies: report.copy_records(),
    };
    let undone = action.reverse().unwrap();
    assert!(!undone.ok(), "{undone:?}");
    assert_eq!(fs::read(&copy).unwrap(), b"data");
    assert_eq!(fs::read_dir(&dst).unwrap().count(), 1);
}

#[test]
fn a_failed_restore_leaves_no_new_parent_folders() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("Trash");
    fs::create_dir_all(root.join("files")).unwrap();
    fs::create_dir_all(root.join("info")).unwrap();
    let one = dir.path().join("created/once/one");
    fs::create_dir_all(one.parent().unwrap()).unwrap();
    fs::write(&one, "one").unwrap();
    let first = trash::trash_one_at(&one, &root).unwrap();
    fs::remove_dir_all(dir.path().join("created")).unwrap();
    let locked = dir.path().join("locked");
    fs::create_dir(&locked).unwrap();
    let two = locked.join("two");
    fs::write(&two, "two").unwrap();
    let second = trash::trash_one_at(&two, &root).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
    let failed = trash::restore(&[first.clone(), second.clone()]);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(failed.is_err());
    assert!(!dir.path().join("created").exists());
    assert!(first.trashed_path.exists());
    assert!(second.trashed_path.exists());
    assert!(!one.exists() && !two.exists());
}

#[test]
fn continuing_a_trash_after_its_item_left_the_trash_keeps_a_new_file() {
    let _guard = TrashGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let a = root.join("a");
    let b = root.join("b");
    fs::write(&a, "one").unwrap();
    fs::write(&b, "two").unwrap();
    let records = root.join("records");
    let task = Task::Trash {
        paths: vec![a.clone(), b.clone()],
    };
    let ctx = OpContext {
        journal: Some(Journal::begin_in(&records, &task).unwrap()),
        ..Default::default()
    };
    let suspended = ctx.suspended.clone();
    let ctx = OpContext {
        progress: Some(Arc::new(move |progress| {
            if progress.done_items == 1 {
                suspended.store(true, Ordering::Release);
            }
        })),
        ..ctx
    };
    let report = task.perform(&ctx);
    assert!(report.suspended && report.failed.is_empty(), "{report:?}");
    ctx.journal.unwrap().paused();
    for item in trash::list_items().unwrap() {
        if item.original_path == a {
            fs::remove_file(&item.trashed_path).unwrap();
            fs::remove_file(&item.info_path).unwrap();
        }
    }
    fs::write(&a, "replacement").unwrap();
    let mut record = journal::unfinished_in(&records).remove(0);
    record.tidy().unwrap();
    let (task, journal) = record.resume().unwrap();
    let ctx = OpContext {
        journal: Some(journal),
        ..Default::default()
    };
    let report = task.perform(&ctx);
    assert!(report.ok(), "{report:?}");
    assert_eq!(fs::read(&a).unwrap(), b"replacement");
    assert!(!b.exists());
    ctx.journal.unwrap().finish();
}
