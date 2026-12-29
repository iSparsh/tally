mod own_home;

use std::fs::{self, Permissions};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;

use tally_core::entry::{ROOT, joinable_groups};
use tally_core::operations::{DeleteTarget, HistoryAction, OpContext, OpReport};
use tally_core::task::Task;

const BITS: u32 = 0o7777;

fn mode(path: &Path) -> u32 {
    path.symlink_metadata().unwrap().mode() & BITS
}

fn gid(path: &Path) -> u32 {
    path.symlink_metadata().unwrap().gid()
}

fn put_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
}

fn chmod(path: &Path, seen: u32, mode: u32) -> Task {
    Task::Chmod {
        target: DeleteTarget::local(path.to_owned()).unwrap(),
        seen,
        mode,
    }
}

fn chown(path: &Path, owner: Option<u32>, group: Option<u32>) -> Task {
    Task::Chown {
        target: DeleteTarget::local(path.to_owned()).unwrap(),
        owner,
        group,
    }
}

fn perform(task: &Task) -> OpReport {
    task.perform(&OpContext::default())
}

fn step(action: HistoryAction, undo: bool) -> HistoryAction {
    let report = if undo {
        action.reverse().unwrap()
    } else {
        action.forward(&OpContext::default()).unwrap()
    };
    assert!(report.ok(), "{report:?}");
    let (done, retry) = action.reconciled(undo, &report);
    assert!(retry.is_none());
    done.unwrap()
}

fn refused(report: &OpReport, path: &Path, reason: &str) {
    let [(at, why)] = report.failed.as_slice() else {
        panic!("{report:?}");
    };
    assert_eq!(at, path);
    assert!(why.contains(reason), "{why}");
}

#[test]
fn permissions_undo_and_redo_keep_the_special_bits() {
    let dir = tempfile::tempdir().unwrap();
    let shared = dir.path().join("shared");
    fs::create_dir(&shared).unwrap();
    put_mode(&shared, 0o1755);

    let task = chmod(&shared, 0o755, 0o700);
    let mut action = task.undoable(&perform(&task)).unwrap();
    assert_eq!(mode(&shared), 0o1700);
    for _ in 0..2 {
        action = step(action, true);
        assert_eq!(mode(&shared), 0o1755);
        action = step(action, false);
        assert_eq!(mode(&shared), 0o1700);
    }
}

#[test]
fn permissions_can_be_given_back_to_a_file_nobody_can_open() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("sealed");
    fs::write(&file, "x").unwrap();
    put_mode(&file, 0o000);

    assert!(perform(&chmod(&file, 0o000, 0o640)).ok());

    assert_eq!(mode(&file), 0o640);
}

#[test]
fn permissions_leave_a_file_that_changed_meanwhile_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (file, kept) = (dir.path().join("note"), dir.path().join("kept"));
    fs::write(&file, "old").unwrap();
    put_mode(&file, 0o644);

    let stale = chmod(&file, 0o644, 0o600);
    put_mode(&file, 0o640);
    refused(&perform(&stale), &file, "has changed");
    assert_eq!(mode(&file), 0o640);

    let replaced = chmod(&file, 0o644, 0o600);
    fs::rename(&file, &kept).unwrap();
    fs::write(&file, "new").unwrap();
    put_mode(&file, 0o644);
    refused(&perform(&replaced), &file, "has changed");
    assert_eq!((mode(&file), mode(&kept)), (0o644, 0o640));
}

#[test]
fn undoing_permissions_someone_else_changed_since_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("note");
    fs::write(&file, "x").unwrap();
    put_mode(&file, 0o644);
    let task = chmod(&file, 0o644, 0o600);
    let action = task.undoable(&perform(&task)).unwrap();
    put_mode(&file, 0o666);

    let report = action.reverse().unwrap();

    refused(&report, &file, "has changed");
    assert_eq!(mode(&file), 0o666);
    let (done, retry) = action.reconciled(true, &report);
    assert!(done.is_none() && retry.is_some());
}

#[test]
fn a_link_never_passes_a_change_on_to_its_target() {
    let dir = tempfile::tempdir().unwrap();
    let (file, link) = (dir.path().join("note"), dir.path().join("link"));
    fs::write(&file, "x").unwrap();
    put_mode(&file, 0o644);
    symlink(&file, &link).unwrap();

    refused(&perform(&chmod(&link, 0o777, 0o600)), &link, "link");
    refused(
        &perform(&chown(&link, None, Some(gid(&file)))),
        &link,
        "link",
    );

    assert_eq!(mode(&file), 0o644);
}

#[test]
fn a_change_that_alters_nothing_leaves_no_history() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("note");
    fs::write(&file, "x").unwrap();
    put_mode(&file, 0o644);

    for task in [
        chmod(&file, 0o644, 0o644),
        chown(&file, None, Some(gid(&file))),
    ] {
        let report = perform(&task);
        assert!(report.ok(), "{report:?}");
        assert!(task.undoable(&report).is_none());
        assert!(task.lasting(&report).is_none());
    }
}

#[test]
fn ownership_undo_brings_back_the_group_and_what_the_change_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("tool");
    fs::write(&file, "x").unwrap();
    let euid = file.metadata().unwrap().uid();
    let before = gid(&file);
    let Some((other, _)) = joinable_groups(euid)
        .into_iter()
        .find(|(id, _)| *id != before)
    else {
        return;
    };
    put_mode(&file, 0o4755);

    let task = chown(&file, None, Some(other));
    let mut action = task.undoable(&perform(&task)).unwrap();
    let cleared = mode(&file);
    assert_eq!(gid(&file), other);
    for _ in 0..2 {
        action = step(action, true);
        assert_eq!((gid(&file), mode(&file)), (before, 0o4755));
        action = step(action, false);
        assert_eq!((gid(&file), mode(&file)), (other, cleared));
    }
}

#[test]
fn giving_a_file_away_without_the_right_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("note");
    fs::write(&file, "x").unwrap();
    let euid = file.metadata().unwrap().uid();
    if euid == ROOT {
        return;
    }

    let task = chown(&file, Some(ROOT), None);
    let report = perform(&task);

    refused(
        &report,
        &file,
        "You do not have permission to change “note”",
    );
    assert!(task.undoable(&report).is_none());
    assert_eq!(file.metadata().unwrap().uid(), euid);
}
