use std::fs;
use std::path::Path;

use tally_core::operations::{self, HistoryAction, OpContext};
use tally_core::trash;

const CHILD: &str = "TALLY_RESTORE_FIXTURE";

#[test]
fn undoing_a_renamed_restore_trashes_the_renamed_copy() {
    if std::env::var_os(CHILD).is_none() {
        let trash = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "undoing_a_renamed_restore_trashes_the_renamed_copy",
            ])
            .env(CHILD, "1")
            .env("TALLY_TRASH_DIR", trash.path())
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let note = dir.path().join("note.txt");
    fs::write(&note, "old").unwrap();
    let ctx = OpContext::default();
    let trashed = trash::trash_paths(std::slice::from_ref(&note), &ctx);
    assert!(trashed.ok(), "{trashed:?}");
    fs::write(&note, "new").unwrap();
    let renamed = operations::unique_path(&note);

    let restored = HistoryAction::Trash {
        items: trashed.trashed.clone(),
    }
    .reverse_with(&ctx)
    .unwrap();
    assert_eq!(
        restored.restored,
        vec![trash::Restored {
            original: note.clone(),
            target: renamed.clone(),
        }]
    );
    let items = restored_items(&restored, &trashed.trashed);
    let action = HistoryAction::Restore { items };

    let undone = action.reverse_with(&ctx).unwrap();
    assert!(undone.ok(), "{undone:?}");
    assert!(!renamed.exists());
    assert_eq!(fs::read(&note).unwrap(), b"new");
    let (redo, retry) = action.reconciled(true, &undone);
    assert!(retry.is_none());

    let redo = redo.unwrap();
    let redone = redo.forward(&ctx).unwrap();
    assert!(redone.ok(), "{redone:?}");
    assert_eq!(fs::read(&renamed).unwrap(), b"old");
    assert_eq!(fs::read(&note).unwrap(), b"new");
    let (Some(HistoryAction::Restore { items }), None) = redo.reconciled(false, &redone) else {
        panic!("redo should leave a single restore to undo");
    };
    assert_eq!(items[0].original_path, renamed);
    assert_path_kept(&note);
}

fn restored_items(
    report: &operations::OpReport,
    items: &[trash::TrashItem],
) -> Vec<trash::TrashItem> {
    items
        .iter()
        .zip(&report.restored)
        .map(|(item, restored)| trash::TrashItem {
            original_path: restored.target.clone(),
            ..item.clone()
        })
        .collect()
}

fn assert_path_kept(path: &Path) {
    assert!(path.symlink_metadata().unwrap().is_file());
}
