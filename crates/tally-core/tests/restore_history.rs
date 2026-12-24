mod own_home;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use tally_core::Entry;
use tally_core::operations::{self, HistoryAction, OpContext};
use tally_core::trash;

fn restore_entry(entry: &tally_core::Entry) -> anyhow::Result<(trash::Restored, trash::TrashItem)> {
    use tally_core::operations::HistoryAction;
    let task = tally_core::task::Task::Restore {
        items: vec![entry.into()],
    };
    let mut report = task.perform(&Default::default());
    if let Some((_, why)) = report.failed.pop() {
        anyhow::bail!(why);
    }
    let Some(HistoryAction::Restore { mut items }) = task.undoable(&report) else {
        anyhow::bail!("nothing was restored");
    };
    Ok((report.restored.remove(0), items.remove(0)))
}

const CHILD: &str = "TALLY_RESTORE_FIXTURE";

#[test]
fn restore_history_only_moves_the_restored_items() {
    if std::env::var_os(CHILD).is_none() {
        let trash = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "restore_history_only_moves_the_restored_items"])
            .env(CHILD, "1")
            .env("TALLY_TRASH_DIR", trash.path())
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    unchanged_restores_round_trip();
    undo_restore_keeps_a_same_name_replacement();
    undo_restore_keeps_an_edited_folder();
    renamed_restore_round_trip();
    redo_trash_keeps_a_same_name_replacement();
    cancelled_undo_rechecks_the_remaining_item();
    partial_undo_retries_only_the_refused_item();
    a_vanished_restore_leaves_nothing_to_retry();
}

fn unchanged_restores_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let note = write(dir.path(), "note.txt", "mine");
    let folder = dir.path().join("folder");
    fs::create_dir(&folder).unwrap();
    write(&folder, "inside", "kept");
    let ctx = OpContext::default();

    let action = restored(&[&note, &folder]);
    assert_eq!(fs::read(&note).unwrap(), b"mine");
    let undone = action.reverse_with(&ctx).unwrap();
    assert!(undone.ok(), "{undone:?}");
    assert!(!note.exists() && !folder.exists());
    let (Some(redo), None) = action.reconciled(true, &undone) else {
        panic!("undo should leave a single restore to redo");
    };

    let redone = redo.forward(&ctx).unwrap();
    assert!(redone.ok(), "{redone:?}");
    assert_eq!(fs::read(folder.join("inside")).unwrap(), b"kept");
    let (Some(undo), None) = redo.reconciled(false, &redone) else {
        panic!("redo should leave a single restore to undo");
    };
    let undone = undo.reverse_with(&ctx).unwrap();
    assert!(undone.ok(), "{undone:?}");
    assert!(!note.exists() && !folder.exists());
}

fn undo_restore_keeps_a_same_name_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let note = write(dir.path(), "note.txt", "mine");
    let ctx = OpContext::default();

    let action = restored(&[&note]);
    fs::remove_file(&note).unwrap();
    write(dir.path(), "note.txt", "unrelated");

    let undone = action.reverse_with(&ctx).unwrap();
    assert!(!undone.ok());
    assert_eq!(fs::read(&note).unwrap(), b"unrelated");
    let (None, Some(retry)) = action.reconciled(true, &undone) else {
        panic!("a refused undo should stay on the undo stack");
    };
    let again = retry.reverse_with(&ctx).unwrap();
    assert!(!again.ok());
    assert_eq!(fs::read(&note).unwrap(), b"unrelated");
}

fn undo_restore_keeps_an_edited_folder() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("folder");
    fs::create_dir(&folder).unwrap();
    write(&folder, "inside", "kept");
    let ctx = OpContext::default();

    let action = restored(&[&folder]);
    write(&folder, "added", "theirs");

    let undone = action.reverse_with(&ctx).unwrap();
    assert!(!undone.ok());
    assert_eq!(fs::read(folder.join("added")).unwrap(), b"theirs");
    assert_eq!(fs::read(folder.join("inside")).unwrap(), b"kept");
}

fn renamed_restore_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let note = write(dir.path(), "note.txt", "old");
    let ctx = OpContext::default();
    let trashed = trash::trash_paths(std::slice::from_ref(&note), &ctx);
    assert!(trashed.ok(), "{trashed:?}");
    write(dir.path(), "note.txt", "new");
    let renamed = operations::unique_path(&note);

    let entry = Entry::from_path(trashed.trashed[0].trashed_path.clone(), false);
    let (restoration, item) = restore_entry(&entry).unwrap();
    assert_eq!(
        restoration,
        trash::Restored {
            original: note.clone(),
            target: renamed.clone(),
        }
    );
    let action = HistoryAction::Restore { items: vec![item] };

    let undone = action.reverse_with(&ctx).unwrap();
    assert!(undone.ok(), "{undone:?}");
    assert!(!renamed.exists());
    assert_eq!(fs::read(&note).unwrap(), b"new");
    let (Some(redo), None) = action.reconciled(true, &undone) else {
        panic!("undo should leave a single restore to redo");
    };

    let redone = redo.forward(&ctx).unwrap();
    assert!(redone.ok(), "{redone:?}");
    assert_eq!(fs::read(&renamed).unwrap(), b"old");
    let (Some(undo), None) = redo.reconciled(false, &redone) else {
        panic!("redo should leave a single restore to undo");
    };
    fs::remove_file(&renamed).unwrap();
    write(dir.path(), &name(&renamed), "unrelated");

    let refused = undo.reverse_with(&ctx).unwrap();
    assert!(!refused.ok());
    assert_eq!(fs::read(&renamed).unwrap(), b"unrelated");
    assert_eq!(fs::read(&note).unwrap(), b"new");
}

fn redo_trash_keeps_a_same_name_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let note = write(dir.path(), "note.txt", "mine");
    let ctx = OpContext::default();
    let trashed = trash::trash_paths(std::slice::from_ref(&note), &ctx);
    let action = HistoryAction::Trash {
        items: trashed.trashed,
    };
    let undone = action.reverse_with(&ctx).unwrap();
    assert!(undone.ok(), "{undone:?}");
    let (Some(redo), None) = action.reconciled(true, &undone) else {
        panic!("undo should leave a single trash to redo");
    };
    fs::remove_file(&note).unwrap();
    write(dir.path(), "note.txt", "unrelated");

    let refused = redo.forward(&ctx).unwrap();
    assert!(!refused.ok());
    assert_eq!(fs::read(&note).unwrap(), b"unrelated");
    let (None, Some(_)) = redo.reconciled(false, &refused) else {
        panic!("a refused redo should stay on the redo stack");
    };
}

fn cancelled_undo_rechecks_the_remaining_item() {
    let dir = tempfile::tempdir().unwrap();
    let first = write(dir.path(), "first", "one");
    let second = write(dir.path(), "second", "two");
    let action = restored(&[&first, &second]);
    let mut ctx = OpContext::default();
    let cancel = ctx.cancel.clone();
    ctx.progress = Some(std::sync::Arc::new(move |progress| {
        if progress.done_items == 1 {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }));
    let report = action.reverse_with(&ctx).unwrap();
    assert!(report.cancelled);
    assert!(!first.exists());
    assert_eq!(fs::read(&second).unwrap(), b"two");
    let (Some(redo), Some(retry)) = action.reconciled(true, &report) else {
        panic!("cancelled undo should keep the unfinished item");
    };
    fs::rename(&second, dir.path().join("saved")).unwrap();
    write(dir.path(), "second", "replacement");
    let ctx = OpContext::default();
    assert_eq!(retry.reverse_with(&ctx).unwrap().failed.len(), 1);
    assert!(redo.forward(&ctx).unwrap().ok());
    assert_eq!(fs::read(first).unwrap(), b"one");
    assert_eq!(fs::read(second).unwrap(), b"replacement");
}

fn partial_undo_retries_only_the_refused_item() {
    let dir = tempfile::tempdir().unwrap();
    let free = write(dir.path(), "free.txt", "one");
    let locked = dir.path().join("locked");
    fs::create_dir(&locked).unwrap();
    let held = write(&locked, "held.txt", "two");
    let ctx = OpContext::default();

    let action = restored(&[&free, &held]);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
    let undone = action.reverse_with(&ctx).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(undone.failed.len(), 1, "{undone:?}");
    assert!(!free.exists());
    assert_eq!(fs::read(&held).unwrap(), b"two");
    let (Some(redo), Some(retry)) = action.reconciled(true, &undone) else {
        panic!("a partial undo should split into redo and retry");
    };

    let retried = retry.reverse_with(&ctx).unwrap();
    assert!(retried.ok(), "{retried:?}");
    assert!(!held.exists());
    let (Some(redo_rest), None) = retry.reconciled(true, &retried) else {
        panic!("the retry should finish the undo");
    };

    for redo in [redo, redo_rest] {
        let redone = redo.forward(&ctx).unwrap();
        assert!(redone.ok(), "{redone:?}");
        let (Some(undo), None) = redo.reconciled(false, &redone) else {
            panic!("redo should leave a single restore to undo");
        };
        assert!(undo.reverse_with(&ctx).unwrap().ok());
    }
    assert!(!free.exists() && !held.exists());
}

fn a_vanished_restore_leaves_nothing_to_retry() {
    let dir = tempfile::tempdir().unwrap();
    let note = write(dir.path(), "note.txt", "mine");
    let ctx = OpContext::default();

    let action = restored(&[&note]);
    fs::remove_file(&note).unwrap();
    let undone = action.reverse_with(&ctx).unwrap();
    assert!(undone.ok(), "{undone:?}");
    assert!(undone.trashed.is_empty());
    let (None, None) = action.reconciled(true, &undone) else {
        panic!("nothing is left to undo or redo");
    };
}

fn restored(paths: &[&Path]) -> HistoryAction {
    let ctx = OpContext::default();
    let paths: Vec<PathBuf> = paths.iter().map(|path| path.to_path_buf()).collect();
    let trashed = trash::trash_paths(&paths, &ctx);
    assert!(trashed.ok(), "{trashed:?}");
    let items = trashed
        .trashed
        .iter()
        .map(|item| {
            let entry = Entry::from_path(item.trashed_path.clone(), false);
            restore_entry(&entry).unwrap().1
        })
        .collect();
    HistoryAction::Restore { items }
}

fn write(dir: &Path, name: &str, contents: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, contents).unwrap();
    path
}

fn name(path: &Path) -> String {
    path.file_name().unwrap().to_string_lossy().into_owned()
}
