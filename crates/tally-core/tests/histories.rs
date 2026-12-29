mod own_home;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tally_core::entry::joinable_groups;
use tally_core::operations::{
    self, ConflictChoice, DeleteTarget, HistoryAction, OpContext, OpReport,
};
use tally_core::task::Task;
use tally_core::trash;
use tear_pbt::prelude::*;

const NAME: &str = "any_history_undoes_and_redoes_exactly";
const TRASH: &str = "TALLY_TRASH_DIR";
const LETTERS: &[u8] = b"ab.~ %\n\\'\"*#?=\x01\x7f\xc3\xa9\xff";
const FOLDER_MODES: [u32; 3] = [0o700, 0o755, 0o775];
const FILE_MODES: [u32; 3] = [0o600, 0o644, 0o755];
const OLDEST: u64 = 1_000_000_000;
const NEWEST_PLANTED: u64 = OLDEST + 1_000;
const RUNS: usize = 2_000;
const PIECE: usize = 700;

#[derive(Clone, Copy, Debug, Arbitrary)]
enum Item {
    #[arbitrary(weight = 3)]
    File(u8),
    #[arbitrary(weight = 3)]
    Folder(u8),
    Link,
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
    Rename(u8, #[arbitrary(with = name())] Vec<u8>),
    Rotate(u8),
    Mode(u8, u8),
    Group(u8, u8),
    Folder(u8, #[arbitrary(with = name())] Vec<u8>),
    File(u8, #[arbitrary(with = name())] Vec<u8>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Node {
    File(Vec<u8>, u32, u32, Option<u64>),
    Folder(u32, u32),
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

fn tree(root: &Path) -> Tree {
    walkdir::WalkDir::new(root)
        .min_depth(1)
        .into_iter()
        .map(|entry| {
            let path = entry.unwrap().into_path();
            let meta = path.symlink_metadata().unwrap();
            let mode = meta.permissions().mode() & 0o777;
            let planted = meta
                .modified()
                .unwrap()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|time| time.as_secs())
                .ok()
                .filter(|time| *time <= NEWEST_PLANTED);
            let node = if meta.is_symlink() {
                Node::Link(fs::read_link(&path).unwrap())
            } else if meta.is_dir() {
                Node::Folder(mode, meta.gid())
            } else {
                Node::File(fs::read(&path).unwrap(), mode, meta.gid(), planted)
            };
            (path.strip_prefix(root).unwrap().to_owned(), node)
        })
        .collect()
}

fn folders(root: &Path) -> Vec<PathBuf> {
    std::iter::once(root.to_owned())
        .chain(
            tree(root).into_iter().filter_map(|(path, node)| {
                matches!(node, Node::Folder(..)).then(|| root.join(path))
            }),
        )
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
        match item {
            Item::File(seed) => {
                let size = usize::from(*seed) * PIECE % (4 * PIECE);
                fs::write(&path, vec![index as u8; size]).unwrap();
                let mode = FILE_MODES[usize::from(*seed) % FILE_MODES.len()];
                fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
                let made = SystemTime::UNIX_EPOCH + Duration::from_secs(OLDEST + index as u64);
                let file = fs::File::open(&path).unwrap();
                file.set_modified(made).unwrap();
            }
            Item::Folder(seed) => {
                fs::create_dir(&path).unwrap();
                let mode = FOLDER_MODES[usize::from(*seed) % FOLDER_MODES.len()];
                fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            }
            Item::Link => symlink(OsStr::from_bytes(name), &path).unwrap(),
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

fn perform(root: &Path, step: &Step) -> Option<HistoryAction> {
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
            let report =
                operations::move_paths(&siblings(root, *first, *count), &into, &answering(*answer));
            (!report.moved.is_empty() || !report.emptied.is_empty()).then_some(
                HistoryAction::Move {
                    pairs: report.moved,
                    emptied: report.emptied,
                },
            )
        }
        Step::Trash(first, count) => {
            let report = trash::trash_paths(&siblings(root, *first, *count), &OpContext::default());
            some(report.trashed, |items| HistoryAction::Trash { items })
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
        Step::Mode(first, seed) => {
            let path = siblings(root, *first, 0).pop()?;
            let meta = path.symlink_metadata().ok()?;
            let modes = if meta.is_dir() {
                FOLDER_MODES
            } else {
                FILE_MODES
            };
            let task = Task::Chmod {
                target: DeleteTarget::local(path).ok()?,
                seen: meta.mode(),
                mode: modes[usize::from(*seed) % modes.len()],
            };
            task.undoable(&task.perform(&OpContext::default()))
        }
        Step::Group(first, index) => {
            let path = siblings(root, *first, 0).pop()?;
            let euid = path.symlink_metadata().ok()?.uid();
            let (gid, _) = pick(&joinable_groups(euid), *index)?;
            let task = Task::Chown {
                target: DeleteTarget::local(path).ok()?,
                owner: None,
                group: Some(gid),
            };
            task.undoable(&task.perform(&OpContext::default()))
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
fn any_history_undoes_and_redoes_exactly() {
    let trash = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var(TRASH, trash.path().join("trash")) };
    fs::create_dir(trash.path().join("trash")).unwrap();
    let planted = gens::vec(Planted::arbitrary(), 1..=10);
    let steps = gens::vec(Step::arbitrary(), 1..=6);
    property((planted, steps), |cx, (planted, steps)| {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        plant(&root, &planted);
        let mut states = vec![tree(&root)];
        let mut history = Vec::new();
        for step in &steps {
            match perform(&root, step) {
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
                history[index] = replay(history[index].clone(), true, "undo");
                same(
                    &root,
                    &states[index],
                    &format!("undo {index}, round {round}"),
                );
            }
            for index in 0..history.len() {
                history[index] = replay(history[index].clone(), false, "redo");
                same(
                    &root,
                    &states[index + 1],
                    &format!("redo {index}, round {round}"),
                );
            }
        }
    })
    .id(NAME)
    .runs(RUNS)
    .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
    .check();
}
