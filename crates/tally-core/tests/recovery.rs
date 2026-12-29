mod own_home;

use std::fs;
use std::path::Path;
use std::process::Command;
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

fn run_limited(root: &Path, test: &str) {
    let output = Command::new("bash")
        .env_remove("BASH_ENV")
        .args([
            "-c",
            "trap '' XFSZ; ulimit -f 64 || exit 2; exec \"$@\"",
            "recovery",
        ])
        .arg(std::env::current_exe().unwrap())
        .current_dir(root)
        .env(CHILD, test)
        .args(["--exact", test])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

fn source_unchanged(root: &Path) {
    assert_eq!(
        fs::read(root.join("source/photo")).unwrap(),
        vec![0x4f; LENGTH]
    );
    assert_eq!(fs::read(root.join("dest/photo")).unwrap(), ORIGINAL);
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
    run_limited(root, test);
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
    let Ok(destination) = tempfile::tempdir_in(own_home::other_drive()) else {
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
    run_limited(root, test);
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
fn deleting_a_full_folder_by_address_spares_what_its_links_point_to() {
    let root = tempfile::tempdir().unwrap();
    let shown = root.path().join("shown");
    let outside = root.path().join("outside");
    fs::create_dir_all(shown.join("folder/inner")).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(shown.join("folder/inner/note"), "gone").unwrap();
    fs::write(outside.join("keep"), "keep").unwrap();
    std::os::unix::fs::symlink(&outside, shown.join("folder/link")).unwrap();
    let entries = tally_core::remote::list(&tally_core::location::file_uri(&shown)).unwrap();
    let selected = operations::DeleteTarget::selected(&entries[0]);
    let report = operations::delete_confirmed(&[selected], &OpContext::default());
    assert!(report.ok(), "{:?}", report.failed);
    assert_eq!(fs::read_dir(&shown).unwrap().count(), 0);
    assert_eq!(fs::read(outside.join("keep")).unwrap(), b"keep");
}

#[test]
fn replacing_the_new_copy_cannot_trigger_source_deletion() {
    use std::os::unix::fs::MetadataExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    let source = tempfile::tempdir().unwrap();
    let Ok(destination) = tempfile::tempdir_in(own_home::other_drive()) else {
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
                fs::rename(dest.join("photo"), dest.join("displaced")).unwrap();
                fs::write(dest.join("photo"), "unrelated").unwrap();
            }
        })),
        ..Default::default()
    };
    let report = operations::move_paths(std::slice::from_ref(&path), destination.path(), &ctx);
    assert!(swapped.load(Ordering::Relaxed));
    assert!(!report.ok() && report.completed.is_empty());
    assert_eq!(fs::read(&path).unwrap(), b"original");
    assert_eq!(
        fs::read(destination.path().join("photo")).unwrap(),
        b"unrelated"
    );
}
