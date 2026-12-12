use std::fs;
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::sync::Arc;

use tally_core::operations::{self, ConflictChoice, OpContext};

const ORIGINAL: &[u8] = b"existing destination";
const LENGTH: usize = 12 * 1024 * 1024;
const CHILD: &str = "TALLY_RECOVERY_CHILD";

fn replace() -> OpContext {
    OpContext {
        conflict: Some(Arc::new(|_| ConflictChoice::Replace)),
        ..Default::default()
    }
}

fn fixture(root: &Path) {
    fs::create_dir(root.join("source")).unwrap();
    fs::create_dir(root.join("dest")).unwrap();
    fs::write(root.join("source/photo"), vec![0x4f; LENGTH]).unwrap();
    fs::write(root.join("dest/photo"), ORIGINAL).unwrap();
}

fn run_child(root: &Path, test: &str, limited: bool) -> ExitStatus {
    let binary = std::env::current_exe().unwrap();
    let mut command = if limited {
        let mut shell = Command::new("bash");
        shell
            .env_remove("BASH_ENV")
            .args([
                "-c",
                "trap '' XFSZ; ulimit -f 64 || exit 2; exec \"$@\"",
                "recovery",
            ])
            .arg(binary);
        shell
    } else {
        Command::new(binary)
    };
    command
        .current_dir(root)
        .env(CHILD, test)
        .args(["--exact", test])
        .status()
        .unwrap()
}

fn source_unchanged(root: &Path) {
    assert_eq!(
        fs::read(root.join("source/photo")).unwrap(),
        vec![0x4f; LENGTH]
    );
    assert_eq!(fs::read(root.join("dest/photo")).unwrap(), ORIGINAL);
}

#[test]
fn stopping_during_replace_keeps_both_originals_and_allows_retry() {
    let test = "stopping_during_replace_keeps_both_originals_and_allows_retry";
    if std::env::var(CHILD).as_deref() == Ok(test) {
        let root = std::env::current_dir().unwrap();
        source_unchanged(&root);
        let mut ctx = replace();
        ctx.progress = Some(Arc::new(|progress| {
            if progress.done_bytes > 0 {
                std::process::exit(42);
            }
        }));
        operations::copy(&[root.join("source/photo")], &root.join("dest"), &ctx);
        panic!("transfer did not emit progress");
    }
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    fixture(root);
    assert_eq!(run_child(root, test, false).code(), Some(42));
    source_unchanged(root);
    let report = operations::copy(&[root.join("source/photo")], &root.join("dest"), &replace());
    assert!(report.ok(), "{:?}", report.failed);
    assert_eq!(
        fs::read(root.join("dest/photo")).unwrap(),
        vec![0x4f; LENGTH]
    );
}

#[test]
fn write_limit_never_reports_success_or_removes_the_previous_file() {
    let test = "write_limit_never_reports_success_or_removes_the_previous_file";
    if std::env::var(CHILD).as_deref() == Ok(test) {
        let root = std::env::current_dir().unwrap();
        source_unchanged(&root);
        let report = operations::copy(&[root.join("source/photo")], &root.join("dest"), &replace());
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.succeeded, 0);
        assert!(report.created.is_empty() && report.copied.is_empty());
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    fixture(root);
    assert!(run_child(root, test, true).success());
    source_unchanged(root);
    assert_eq!(fs::read_dir(root.join("dest")).unwrap().count(), 1);
}

#[test]
fn a_failed_cross_device_move_keeps_the_source_and_existing_destination() {
    use std::os::unix::fs::MetadataExt;

    let test = "a_failed_cross_device_move_keeps_the_source_and_existing_destination";
    if std::env::var(CHILD).as_deref() == Ok(test) {
        let root = std::env::current_dir().unwrap();
        source_unchanged(&root);
        let report =
            operations::move_paths(&[root.join("source/photo")], &root.join("dest"), &replace());
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.succeeded, 0);
        assert!(report.moved.is_empty() && report.completed.is_empty());
        return;
    }

    let source = tempfile::tempdir().unwrap();
    let Ok(destination) = tempfile::tempdir_in("/dev/shm") else {
        return;
    };
    let root = source.path();
    if root.metadata().unwrap().dev() == destination.path().metadata().unwrap().dev() {
        return;
    }
    fixture(root);
    fs::write(destination.path().join("photo"), ORIGINAL).unwrap();
    fs::rename(root.join("dest"), root.join("original")).unwrap();
    std::os::unix::fs::symlink(destination.path(), root.join("dest")).unwrap();
    assert!(run_child(root, test, true).success());
    source_unchanged(root);
    assert_eq!(fs::read_dir(destination.path()).unwrap().count(), 1);
}

#[test]
fn gio_confirmations_reject_same_size_replacements_before_delete() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("note");
    fs::write(&path, "first").unwrap();
    let entries = tally_core::remote::list(&tally_core::location::file_uri(root.path())).unwrap();
    let selected = operations::DeleteTarget::selected(&entries[0]);
    selected.verify().unwrap();
    fs::rename(&path, root.path().join("old")).unwrap();
    fs::write(&path, "other").unwrap();
    let report = operations::delete_confirmed(&[selected], &OpContext::default());
    assert_eq!(report.failed.len(), 1);
    assert_eq!(fs::read(&path).unwrap(), b"other");
}

#[test]
fn replacing_the_staged_payload_cannot_trigger_source_deletion() {
    use std::os::unix::fs::MetadataExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    let source = tempfile::tempdir().unwrap();
    let Ok(destination) = tempfile::tempdir_in("/dev/shm") else {
        return;
    };
    if source.path().metadata().unwrap().dev() == destination.path().metadata().unwrap().dev() {
        return;
    }
    let path = source.path().join("photo");
    fs::write(&path, "original").unwrap();
    let dest = destination.path().to_owned();
    let swapped = Arc::new(AtomicBool::new(false));
    let ctx = OpContext {
        progress: Some(Arc::new({
            let swapped = swapped.clone();
            move |progress| {
                if progress.done_items != 1 || swapped.swap(true, Ordering::Relaxed) {
                    return;
                }
                let stage = fs::read_dir(&dest).unwrap().next().unwrap().unwrap().path();
                fs::rename(stage.join("item"), dest.join("displaced")).unwrap();
                fs::write(stage.join("item"), "unrelated").unwrap();
            }
        })),
        ..Default::default()
    };
    let report = operations::move_paths(std::slice::from_ref(&path), destination.path(), &ctx);
    assert!(swapped.load(Ordering::Relaxed));
    assert!(!report.ok() && report.completed.is_empty());
    assert_eq!(fs::read(&path).unwrap(), b"original");
    assert!(!destination.path().join("photo").exists());
}
