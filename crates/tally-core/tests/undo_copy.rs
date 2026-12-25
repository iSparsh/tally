mod own_home;

use std::fs;

use tally_core::operations::{self, HistoryAction, OpContext};

#[test]
fn copy_undo_and_redo_follow_the_published_destination() {
    if std::env::var_os("TALLY_UNDO_FIXTURE").is_none() {
        let trash = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "copy_undo_and_redo_follow_the_published_destination",
            ])
            .env("TALLY_UNDO_FIXTURE", "1")
            .env("TALLY_TRASH_DIR", trash.path())
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    file_round_trip();
    partial_round_trip();
    cancelled_undo_retries_only_the_remaining_file();
}

fn file_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let src = root.join("src");
    let dst = root.join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::write(src.join("note"), "data").unwrap();
    let ctx = OpContext::default();

    let report = operations::copy(&[src.join("note")], &dst, &ctx);
    assert!(report.ok(), "{report:?}");
    let action = HistoryAction::Copy {
        copies: report.copy_records(),
    };
    let undone = action.reverse().unwrap();
    assert!(undone.ok(), "{undone:?}");
    assert!(!dst.join("note").exists());
    let (redo, retry) = action.reconciled(true, &undone);
    assert!(retry.is_none());
    let redo = redo.unwrap();

    let redone = redo.forward(&ctx).unwrap();
    assert!(redone.ok(), "{redone:?}");
    assert_eq!(fs::read(dst.join("note")).unwrap(), b"data");
    let (undo, retry) = redo.reconciled(false, &redone);
    assert!(retry.is_none());
    let undo = undo.unwrap();

    fs::write(dst.join("note"), "theirs").unwrap();
    let refused = undo.reverse().unwrap();
    assert!(!refused.ok());
    assert_eq!(fs::read(dst.join("note")).unwrap(), b"theirs");

    fs::remove_file(dst.join("note")).unwrap();
    let report = operations::copy(&[src.join("note")], &dst, &ctx);
    let action = HistoryAction::Copy {
        copies: report.copy_records(),
    };
    fs::remove_file(dst.join("note")).unwrap();
    fs::write(dst.join("note"), "mine").unwrap();
    let refused = action.reverse().unwrap();
    assert!(!refused.ok());
    assert_eq!(fs::read(dst.join("note")).unwrap(), b"mine");

    fs::write(src.join("gone"), "gone").unwrap();
    let report = operations::copy(&[src.join("gone")], &dst, &ctx);
    fs::remove_file(src.join("gone")).unwrap();
    let action = HistoryAction::Copy {
        copies: report.copy_records(),
    };
    let undone = action.reverse().unwrap();
    assert!(undone.ok(), "{undone:?}");
    assert!(!dst.join("gone").exists());
}

fn partial_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let src = root.join("src");
    let dst = root.join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    fs::write(src.join("a"), "one").unwrap();
    fs::write(src.join("b"), "two").unwrap();
    let ctx = OpContext::default();

    let report = operations::copy(&[src.join("a"), src.join("b")], &dst, &ctx);
    assert!(report.ok(), "{report:?}");
    let action = HistoryAction::Copy {
        copies: report.copy_records(),
    };
    let undone = action.reverse().unwrap();
    assert!(undone.ok(), "{undone:?}");
    let (redo, retry) = action.reconciled(true, &undone);
    assert!(retry.is_none());
    let redo = redo.unwrap();

    fs::write(dst.join("b"), "occupied").unwrap();
    let redone = redo.forward(&ctx).unwrap();
    assert!(!redone.ok());
    assert_eq!(fs::read(dst.join("a")).unwrap(), b"one");
    assert_eq!(fs::read(dst.join("b")).unwrap(), b"occupied");
    let (undo, retry) = redo.reconciled(false, &redone);
    let undo = undo.unwrap();
    let retry = retry.unwrap();
    assert!(undo.reverse().unwrap().ok());
    assert!(!dst.join("a").exists());

    fs::remove_file(dst.join("b")).unwrap();
    let redone = retry.forward(&ctx).unwrap();
    assert!(redone.ok(), "{redone:?}");
    assert_eq!(fs::read(dst.join("b")).unwrap(), b"two");
}

fn cancelled_undo_retries_only_the_remaining_file() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("copies");
    fs::create_dir(&dest).unwrap();
    let files = [dir.path().join("one"), dir.path().join("two")];
    for file in &files {
        fs::write(file, "original").unwrap();
    }
    let report = operations::copy(&files, &dest, &OpContext::default());
    let action = HistoryAction::Copy {
        copies: report.copy_records(),
    };
    let mut ctx = OpContext::default();
    let stop = ctx.cancel.clone();
    ctx.progress = Some(std::sync::Arc::new(move |progress| {
        if progress.done_items == 1 {
            stop.store(true, std::sync::atomic::Ordering::Release);
        }
    }));
    let report = action.reverse_with(&ctx).unwrap();
    assert!(report.cancelled);
    assert_eq!(report.succeeded, 1);
    assert!(dest.join("one").exists());
    assert!(!dest.join("two").exists());
    let (redo, retry) = action.reconciled(true, &report);
    assert!(redo.unwrap().forward(&OpContext::default()).unwrap().ok());
    assert!(retry.unwrap().reverse().unwrap().ok());
    assert_eq!(fs::read(dest.join("two")).unwrap(), b"original");
    assert!(!dest.join("one").exists());
}
