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

#[test]
fn confirmed_trash_and_delete_scope_rejects_replacements_and_new_arrivals() {
    let test = "confirmed_trash_and_delete_scope_rejects_replacements_and_new_arrivals";
    if std::env::var(CHILD).as_deref() != Ok(test) {
        let trash = tempfile::tempdir().unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .env(CHILD, test)
            .env("TALLY_TRASH_DIR", trash.path())
            .args(["--exact", test])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    }
    empty_trash_confirmation_scope_spares_new_arrivals_and_unrelated();
    delete_confirmed_spares_targets_replaced_while_queued();
    restore_all_spares_targets_replaced_or_retargeted_while_queued();
    delete_confirmed_removes_unwritable_directory();
}

fn empty_trash_confirmation_scope_spares_new_arrivals_and_unrelated() {
    use tally_core::trash;

    let work = tempfile::tempdir().unwrap();
    let keep_dir = work.path().join("keep");
    fs::create_dir(&keep_dir).unwrap();
    let confirmed_file = keep_dir.join("confirmed.txt");
    let confirmed_dir = keep_dir.join("confirmed_dir");
    let replaced_file = keep_dir.join("replaced.txt");
    let arrived_file = keep_dir.join("arrived.txt");
    let outside_target = keep_dir.join("outside.txt");
    let unrelated = keep_dir.join("unrelated.txt");

    fs::write(&confirmed_file, "gone").unwrap();
    fs::create_dir(&confirmed_dir).unwrap();
    fs::write(confirmed_dir.join("nested.txt"), "gone-dir").unwrap();
    fs::write(&replaced_file, "old").unwrap();
    fs::write(&arrived_file, "late").unwrap();
    fs::write(&outside_target, "outside").unwrap();
    fs::write(&unrelated, "untouched").unwrap();

    let ctx = OpContext::default();
    let trashed = trash::trash_paths(&[confirmed_file, confirmed_dir, replaced_file], &ctx);
    assert!(trashed.ok(), "{trashed:?}");
    let listed = &trashed.trashed;
    let mut targets: Vec<_> = listed
        .iter()
        .map(|item| operations::DeleteTarget::local(item.trashed_path.clone()).unwrap())
        .collect();
    targets.push(operations::DeleteTarget::local(outside_target.clone()).unwrap());

    let replaced_item = listed
        .iter()
        .find(|item| item.original_path.file_name() == Some("replaced.txt".as_ref()))
        .unwrap();
    let confirmed_item = listed
        .iter()
        .find(|item| item.original_path.file_name() == Some("confirmed.txt".as_ref()))
        .unwrap();
    let confirmed_dir_item = listed
        .iter()
        .find(|item| item.original_path.file_name() == Some("confirmed_dir".as_ref()))
        .unwrap();

    fs::rename(&replaced_item.trashed_path, work.path().join("displaced")).unwrap();
    fs::write(&replaced_item.trashed_path, "replacement").unwrap();

    let late = trash::trash_paths(&[arrived_file], &ctx);
    assert!(late.ok(), "{late:?}");
    let late_item = &late.trashed[0];

    let report = trash::delete_confirmed(&targets, &ctx);
    assert_eq!(report.succeeded, 2, "{report:?}");
    assert_eq!(report.items, 2, "{report:?}");
    assert!(report.moved.is_empty() && report.created.is_empty() && report.restored.is_empty());

    let mut failed_paths: Vec<_> = report.failed.iter().map(|(p, _)| p.clone()).collect();
    failed_paths.sort();
    let mut expected_failed = vec![replaced_item.trashed_path.clone(), outside_target.clone()];
    expected_failed.sort();
    assert_eq!(failed_paths, expected_failed, "{report:?}");

    assert!(!confirmed_item.trashed_path.exists());
    assert!(!confirmed_item.info_path.exists());
    assert!(!confirmed_dir_item.trashed_path.exists());
    assert!(!confirmed_dir_item.info_path.exists());
    assert_eq!(
        fs::read(&replaced_item.trashed_path).unwrap(),
        b"replacement"
    );
    assert!(replaced_item.info_path.exists());
    assert_eq!(fs::read(&late_item.trashed_path).unwrap(), b"late");
    assert!(late_item.info_path.exists());
    assert_eq!(fs::read(&outside_target).unwrap(), b"outside");
    assert_eq!(fs::read(&unrelated).unwrap(), b"untouched");
}

fn delete_confirmed_spares_targets_replaced_while_queued() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let work = tempfile::tempdir().unwrap();
    let first = work.path().join("first.txt");
    let second = work.path().join("second_dir");
    let third = work.path().join("third.txt");
    let unrelated = work.path().join("unrelated.txt");
    fs::write(&first, "one").unwrap();
    fs::create_dir(&second).unwrap();
    fs::write(second.join("old.txt"), "old").unwrap();
    fs::write(&third, "three").unwrap();
    fs::write(&unrelated, "keep").unwrap();

    let targets = vec![
        operations::DeleteTarget::local(first.clone()).unwrap(),
        operations::DeleteTarget::local(second.clone()).unwrap(),
        operations::DeleteTarget::local(third.clone()).unwrap(),
    ];
    let displaced = work.path().join("displaced");
    fs::create_dir(&displaced).unwrap();
    let swapped = Arc::new(AtomicBool::new(false));
    let ctx = OpContext {
        progress: Some(Arc::new({
            let swapped = swapped.clone();
            let second = second.clone();
            let third = third.clone();
            let displaced = displaced.clone();
            move |progress| {
                if progress.current == second && !swapped.swap(true, Ordering::Relaxed) {
                    fs::rename(&second, displaced.join("second_orig")).unwrap();
                    fs::create_dir(&second).unwrap();
                    fs::write(second.join("new.txt"), "keep-dir").unwrap();
                    fs::rename(&third, displaced.join("third_orig")).unwrap();
                    fs::write(&third, "replacement").unwrap();
                }
            }
        })),
        ..Default::default()
    };

    let report = operations::delete_confirmed(&targets, &ctx);
    assert!(swapped.load(Ordering::Relaxed));
    assert_eq!(report.succeeded, 1, "{report:?}");
    assert_eq!(report.items, 1, "{report:?}");
    assert_eq!(
        report
            .failed
            .iter()
            .map(|(p, _)| p.clone())
            .collect::<Vec<_>>(),
        vec![second.clone(), third.clone()],
        "{report:?}"
    );
    assert!(!first.exists());
    assert_eq!(fs::read(second.join("new.txt")).unwrap(), b"keep-dir");
    assert_eq!(fs::read(&third).unwrap(), b"replacement");
    assert_eq!(fs::read(&unrelated).unwrap(), b"keep");
}

fn restore_all_spares_targets_replaced_or_retargeted_while_queued() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tally_core::task::Restoring;
    use tally_core::trash;

    let work = tempfile::tempdir().unwrap();
    let first = work.path().join("first.txt");
    let second = work.path().join("second.txt");
    let third = work.path().join("third.txt");
    let unrelated = work.path().join("unrelated.txt");
    let other_dest = work.path().join("other");
    fs::create_dir(&other_dest).unwrap();
    fs::write(&first, "one").unwrap();
    fs::write(&second, "two").unwrap();
    fs::write(&third, "three").unwrap();
    fs::write(&unrelated, "stay").unwrap();

    let ctx = OpContext::default();
    let trashed = trash::trash_paths(
        &[
            first.clone(),
            second.clone(),
            third.clone(),
            unrelated.clone(),
        ],
        &ctx,
    );
    assert!(trashed.ok(), "{trashed:?}");
    let entries = trash::list_entries().unwrap();
    let find_entry = |name: &str| {
        entries
            .iter()
            .find(|entry| entry.real_path().and_then(Path::file_name) == Some(name.as_ref()))
            .unwrap()
    };
    let items: Vec<Restoring> = ["first.txt", "second.txt", "third.txt"]
        .into_iter()
        .map(|name| Restoring::from(find_entry(name)))
        .collect();
    let second_path = items[1].target.path.clone();
    let third_path = items[2].target.path.clone();
    let third_info = trash::find_info_for(&third_path).unwrap();
    let unrelated_path = find_entry("unrelated.txt").path();

    let displaced = work.path().join("displaced_second");
    let retargeted = other_dest.join("third.txt");
    let swapped = Arc::new(AtomicBool::new(false));
    let ctx = OpContext {
        progress: Some(Arc::new({
            let swapped = swapped.clone();
            let second_path = second_path.clone();
            let third_info = third_info.clone();
            let retargeted = retargeted.clone();
            move |progress| {
                if progress.current == second_path && !swapped.swap(true, Ordering::Relaxed) {
                    fs::rename(&second_path, &displaced).unwrap();
                    fs::write(&second_path, "impostor").unwrap();
                    fs::write(
                        &third_info,
                        format!(
                            "[Trash Info]\nPath={}\nDeletionDate=2024-01-01T00:00:00\n",
                            retargeted.display()
                        ),
                    )
                    .unwrap();
                }
            }
        })),
        ..Default::default()
    };

    let report = trash::restore_all(&items, &ctx);
    assert!(swapped.load(Ordering::Relaxed));
    assert_eq!(report.succeeded, 1, "{report:?}");
    assert_eq!(report.items, 1, "{report:?}");
    assert_eq!(
        report.moved,
        vec![(items[0].target.path.clone(), first.clone())]
    );
    assert_eq!(report.created, vec![first.clone()]);
    assert_eq!(
        report.restored,
        vec![trash::Restored {
            original: first.clone(),
            target: first.clone(),
        }]
    );
    assert_eq!(
        report
            .failed
            .iter()
            .map(|(p, _)| p.clone())
            .collect::<Vec<_>>(),
        vec![second_path.clone(), third_path.clone()],
        "{report:?}"
    );
    assert_eq!(fs::read(&first).unwrap(), b"one");
    assert!(!second.exists());
    assert_eq!(fs::read(&second_path).unwrap(), b"impostor");
    assert!(!third.exists());
    assert!(!retargeted.exists());
    assert_eq!(fs::read(&third_path).unwrap(), b"three");
    assert!(!unrelated.exists());
    assert_eq!(fs::read(&unrelated_path).unwrap(), b"stay");
}

fn delete_confirmed_removes_unwritable_directory() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use tally_core::trash;

    let work = tempfile::tempdir().unwrap();
    if work.path().metadata().unwrap().uid() == 0 {
        return;
    }
    let locked = work.path().join("locked");
    fs::create_dir(&locked).unwrap();
    let trashed = trash::trash_paths(std::slice::from_ref(&locked), &OpContext::default());
    assert!(trashed.ok(), "{trashed:?}");
    let item = &trashed.trashed[0];
    fs::set_permissions(&item.trashed_path, fs::Permissions::from_mode(0o000)).unwrap();
    let target = operations::DeleteTarget::local(item.trashed_path.clone()).unwrap();
    let report = trash::delete_confirmed(&[target], &OpContext::default());
    assert!(report.ok(), "{report:?}");
    assert_eq!(report.succeeded, 1);
    assert!(!item.trashed_path.exists());
    assert!(!item.info_path.exists());
}
