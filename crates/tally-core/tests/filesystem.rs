mod own_home;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::Arc;
use tally_core::Entry;
use tally_core::journal::Journal;
use tally_core::operations::{self, ConflictChoice, Drafts, HistoryAction, OpContext};
use tally_core::task::Task;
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

fn replace() -> OpContext {
    OpContext {
        conflict: Some(Arc::new(|_| ConflictChoice::Replace)),
        ..Default::default()
    }
}

const LARGE: usize = 24 * 1024 * 1024;

fn in_the_open() -> Drafts {
    Drafts {
        shown_from: 0,
        ..Default::default()
    }
}

#[test]
fn relative_folder_links_use_their_parent() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir(tmp.path().join("relative-folder")).unwrap();
    let link = tmp.path().join("alias");
    symlink("relative-folder", &link).unwrap();
    assert!(Entry::from_path(&link, true).is_dir_like());
    assert!(!Entry::from_path(&link, false).is_dir_like());
}

#[test]
fn replacing_a_link_never_writes_through_it() {
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("dst");
    fs::create_dir(&dst).unwrap();
    let outside = tmp.path().join("outside");
    fs::write(&outside, "original").unwrap();
    symlink(&outside, dst.join("file")).unwrap();
    let file = tmp.path().join("file");
    fs::write(&file, "copy").unwrap();
    assert!(operations::copy(&[file], &dst, &replace()).ok());
    assert_eq!(fs::read_to_string(outside).unwrap(), "original");
    assert_eq!(fs::read_to_string(dst.join("file")).unwrap(), "copy");
}

#[test]
fn move_merge_keeps_skipped_files_and_undo_preserves_existing_children() {
    let tmp = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir_in(own_home::other_drive()).unwrap();
    for dst in [tmp.path().join("local"), other.path().join("cross")] {
        let src = tmp.path().join("folder");
        let target = dst.join("folder");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&target).unwrap();
        fs::write(src.join("keep"), "mine").unwrap();
        fs::write(target.join("keep"), "theirs").unwrap();
        fs::write(src.join("move"), "moved").unwrap();
        let ctx = OpContext {
            conflict: Some(Arc::new(|c| {
                if c.is_dir {
                    ConflictChoice::Merge
                } else {
                    ConflictChoice::Skip
                }
            })),
            ..Default::default()
        };
        let r = operations::move_paths(std::slice::from_ref(&src), &dst, &ctx);
        assert!(r.ok(), "{:?}", r.failed);
        assert_eq!(r.skipped, 1);
        assert_eq!(fs::read_to_string(src.join("keep")).unwrap(), "mine");
        assert_eq!(fs::read_to_string(target.join("move")).unwrap(), "moved");
        assert!(
            HistoryAction::Move {
                pairs: r.moved,
                emptied: r.emptied
            }
            .reverse()
            .unwrap()
            .ok()
        );
        assert_eq!(fs::read_to_string(target.join("keep")).unwrap(), "theirs");
        assert_eq!(fs::read_to_string(src.join("move")).unwrap(), "moved");
    }
}

#[test]
fn trash_info_round_trips_raw_bytes_after_reopening() {
    use std::os::unix::ffi::OsStrExt;
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join(std::ffi::OsStr::from_bytes(b"raw\xff #%"));
    symlink("missing", &src).unwrap();
    let item = trash::trash_one_at(&src, &tmp.path().join("Trash")).unwrap();
    let info = fs::read_to_string(&item.info_path).unwrap();
    assert!(
        info.contains("Path=/") && info.contains("%FF%20%23%25"),
        "{info}"
    );
    restore_entry(&Entry::from_path(item.trashed_path, false)).unwrap();
    assert_eq!(fs::read_link(src).unwrap(), Path::new("missing"));
}

#[test]
fn a_destination_inside_the_source_is_refused_even_through_a_link() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let alias = tmp.path().join("alias");
    fs::create_dir_all(src.join("sub")).unwrap();
    symlink(src.join("sub"), &alias).unwrap();
    for transfer in [operations::copy, operations::move_paths] {
        let r = transfer(std::slice::from_ref(&src), &alias, &replace());
        assert!(!r.ok());
        assert_eq!(fs::read_dir(&alias).unwrap().count(), 0);
    }
}

#[test]
fn copy_cancellation_preserves_existing_target_and_cleans_up() {
    use std::sync::atomic::Ordering;
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("item");
    let dst = tmp.path().join("dst");
    fs::create_dir(&dst).unwrap();
    fs::write(&src, vec![7; LARGE]).unwrap();
    fs::write(dst.join("item"), "old").unwrap();
    let mut ctx = replace();
    let cancel = ctx.cancel.clone();
    ctx.progress = Some(Arc::new(move |_| cancel.store(true, Ordering::Relaxed)));
    let r = operations::copy(&[src], &dst, &ctx);
    assert!(r.cancelled);
    assert_eq!(fs::read_to_string(dst.join("item")).unwrap(), "old");
    assert_eq!(fs::read_dir(dst).unwrap().count(), 1);
}

#[test]
fn rename_cycles_and_dangling_link_collisions_are_lossless() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    let c = tmp.path().join("c");
    fs::write(&a, "a").unwrap();
    fs::write(&b, "b").unwrap();
    symlink("missing", &c).unwrap();
    assert!(
        operations::batch_rename(
            &[(a.clone(), b.clone()), (b.clone(), c.clone())],
            &OpContext::default()
        )
        .is_err()
    );
    assert_eq!(fs::read_link(&c).unwrap(), Path::new("missing"));
    let action = HistoryAction::Rename {
        pairs: vec![(a.clone(), b.clone()), (b.clone(), a.clone())],
    };
    assert!(action.forward(&OpContext::default()).unwrap().ok());
    assert_eq!(fs::read_to_string(&b).unwrap(), "a");
    action.reverse().unwrap();
    assert_eq!(fs::read_to_string(a).unwrap(), "a");
    assert_eq!(fs::read_to_string(b).unwrap(), "b");
}

#[test]
fn a_refused_batch_rename_names_the_file_that_clashes() {
    let tmp = tempfile::tempdir().unwrap();
    let path = |name: &str| tmp.path().join(name);
    for name in ["img_1", "img_2", "pic_2"] {
        fs::write(path(name), name).unwrap();
    }
    let pairs = [1, 2]
        .map(|n| (path(&format!("img_{n}")), path(&format!("pic_{n}"))))
        .to_vec();
    let report = Task::BatchRename { pairs }.perform(&OpContext::default());
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].0, path("img_2"));
    assert!(path("img_1").exists() && !path("pic_1").exists());
}

#[test]
fn files_taken_out_of_trash_get_their_own_names_back() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("Trash");
    let out = tmp.path().join("out");
    fs::create_dir(&out).unwrap();
    let trashed: Vec<_> = ["one", "two", "three"]
        .into_iter()
        .map(|folder| {
            let file = tmp.path().join(folder).join("memo.txt");
            fs::create_dir(file.parent().unwrap()).unwrap();
            fs::write(&file, folder).unwrap();
            trash::trash_one_at(&file, &root).unwrap().trashed_path
        })
        .collect();
    let copied = operations::copy(&trashed[1..2], &out, &OpContext::default());
    assert!(copied.ok(), "{copied:?}");
    let read = |name: &str| fs::read_to_string(out.join(name)).unwrap();
    assert_eq!(read("memo.txt"), "two");
    fs::remove_file(out.join("memo.txt")).unwrap();
    let moved = operations::move_paths(&trashed, &out, &OpContext::default());
    assert!(moved.ok(), "{moved:?}");
    assert_eq!(read("memo.txt"), "one");
    assert_eq!(read("memo (2).txt"), "two");
    assert_eq!(read("memo (3).txt"), "three");
}

#[test]
fn a_copy_replaced_within_its_own_job_is_left_out_of_undo() {
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("out");
    fs::create_dir(&out).unwrap();
    let files: Vec<_> = ["a", "b"]
        .into_iter()
        .map(|folder| {
            let file = tmp.path().join(folder).join("same.txt");
            fs::create_dir(file.parent().unwrap()).unwrap();
            fs::write(&file, folder).unwrap();
            file
        })
        .collect();
    for moving in [false, true] {
        let ctx = OpContext {
            conflict: Some(Arc::new(|_| ConflictChoice::Replace)),
            ..OpContext::default()
        };
        let report = if moving {
            operations::move_paths(&files, &out, &ctx)
        } else {
            operations::copy(&files, &out, &ctx)
        };
        assert!(report.ok(), "{report:?}");
        assert!(report.copied.is_empty() && report.receipts.is_empty());
        assert!(report.moved.iter().all(|(from, _)| *from != files[0]));
        assert_eq!(fs::read_to_string(out.join("same.txt")).unwrap(), "b");
        fs::remove_file(out.join("same.txt")).unwrap();
    }
}

#[test]
fn volume_trash_uses_top_directory_and_rejects_escaping_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp
        .path()
        .join(format!(".Trash-{}", rustix::process::getuid().as_raw()));
    let folder = tmp.path().join("Documents");
    fs::create_dir(&folder).unwrap();
    let src = folder.join("a");
    fs::write(&src, "data").unwrap();
    let item = trash::trash_one_at(&src, &root).unwrap();
    let info = fs::read_to_string(&item.info_path).unwrap();
    assert!(info.contains("Path=Documents/a\n"));
    let entry = Entry::from_path(&item.trashed_path, false);
    for path in ["%2e%2e/outside", "/tmp/absolute", "alias/file"] {
        if path.starts_with("alias") {
            symlink(&folder, tmp.path().join("alias")).unwrap();
        }
        fs::write(&item.info_path, format!("[Trash Info]\nPath={path}\n")).unwrap();
        assert!(restore_entry(&entry).is_err());
        assert!(item.trashed_path.exists());
    }
    fs::write(&item.info_path, format!("{info}Path=wrong\n")).unwrap();
    restore_entry(&entry).unwrap();
    assert_eq!(fs::read_to_string(&src).unwrap(), "data");
}

#[test]
fn gio_enumeration_preserves_newlines_tabs_and_link_identity() {
    use tally_core::location::file_uri;
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("line\nwith\ttab"), "bytes").unwrap();
    symlink("missing", tmp.path().join("alias")).unwrap();
    let entries = tally_core::remote::list(&file_uri(tmp.path())).unwrap();
    assert_eq!(entries.len(), 2);
    assert!(
        entries
            .iter()
            .any(|e| &*e.name == "line\nwith\ttab" && e.size == 5 && e.error().is_none())
    );
    assert!(
        entries
            .iter()
            .any(|e| e.is_symlink() && e.link_target() == Some(Path::new("missing")))
    );
}

#[test]
fn local_file_uris_are_byte_preserving_and_reject_foreign_hosts() {
    use std::os::unix::ffi::OsStrExt;
    use tally_core::location::{file_uri, uri_to_path};
    let path = Path::new(std::ffi::OsStr::from_bytes(b"/tmp/raw\xff %"));
    assert_eq!(uri_to_path(&file_uri(path)).as_deref(), Some(path));
    assert_eq!(
        uri_to_path("file://localhost/tmp/raw%FF%20%25").as_deref(),
        Some(path)
    );
    for invalid in [
        "file://host/tmp/x",
        "file:///tmp/x%00",
        "file:///tmp/a%2fb",
        "file:///tmp/%",
    ] {
        assert!(uri_to_path(invalid).is_none());
    }
}

#[test]
fn loops_and_dangling_links_remain_links_after_copy() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("links");
    let dst = tmp.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    symlink("loop", src.join("loop")).unwrap();
    symlink("../missing", src.join("dangling")).unwrap();
    assert!(operations::copy(&[src], &dst, &OpContext::default()).ok());
    for (link, target) in [("loop", "loop"), ("dangling", "../missing")] {
        let path = dst.join("links").join(link);
        assert_eq!(fs::read_link(&path).unwrap(), Path::new(target));
        assert!(Entry::from_path(&path, true).link_problem().is_some());
        assert!(Entry::from_path(&path, false).link_problem().is_none());
    }
}

#[test]
fn undo_move_never_replaces_a_new_file_at_the_source() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("link");
    let dst = tmp.path().join("dst");
    fs::create_dir(&dst).unwrap();
    symlink("missing", &src).unwrap();
    let moved = operations::move_paths(std::slice::from_ref(&src), &dst, &OpContext::default());
    let action = HistoryAction::Move {
        pairs: moved.moved,
        emptied: moved.emptied,
    };
    fs::write(&src, "new").unwrap();
    assert!(!action.reverse().unwrap().ok());
    assert_eq!(fs::read_to_string(&src).unwrap(), "new");
    fs::remove_file(&src).unwrap();
    assert!(action.reverse().unwrap().ok());
    assert_eq!(fs::read_link(&src).unwrap(), Path::new("missing"));
}

#[test]
fn create_file_requires_a_free_name_even_for_a_broken_link() {
    let tmp = tempfile::tempdir().unwrap();
    symlink("other", tmp.path().join("link")).unwrap();
    assert!(operations::create_file(tmp.path(), "link", b"data").is_err());
    assert!(!tmp.path().join("other").exists());
}

#[test]
fn a_copy_merge_records_only_the_new_children() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("folder");
    let dest = tmp.path().join("dest");
    let target = dest.join("folder");
    fs::create_dir_all(&target).unwrap();
    fs::create_dir(&src).unwrap();
    fs::write(target.join("keep"), "theirs").unwrap();
    fs::write(src.join("new"), "mine").unwrap();
    let ctx = OpContext {
        conflict: Some(Arc::new(|_| ConflictChoice::Merge)),
        ..Default::default()
    };
    let r = operations::copy(std::slice::from_ref(&src), &dest, &ctx);
    assert_eq!(r.copied, vec![(src.join("new"), target.join("new"))]);
    assert_eq!(fs::read_to_string(target.join("keep")).unwrap(), "theirs");
}

#[test]
fn copied_hard_links_share_a_new_inode_independent_of_the_source() {
    use std::os::unix::fs::MetadataExt;
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("source");
    let dest = tmp.path().join("dest");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dest).unwrap();
    fs::write(src.join("a"), "old").unwrap();
    fs::hard_link(src.join("a"), src.join("b")).unwrap();
    assert!(operations::copy(std::slice::from_ref(&src), &dest, &OpContext::default()).ok());
    let a = dest.join("source/a");
    let b = dest.join("source/b");
    assert_eq!(a.metadata().unwrap().ino(), b.metadata().unwrap().ino());
    fs::write(a, "new").unwrap();
    assert_eq!(fs::read_to_string(b).unwrap(), "new");
    assert_eq!(fs::read_to_string(src.join("a")).unwrap(), "old");
}

#[test]
fn losing_write_access_mid_copy_keeps_the_source_and_reports_the_path() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("large");
    let dest = tmp.path().join("dest");
    fs::create_dir(&dest).unwrap();
    let size = 32 * 1024 * 1024;
    fs::File::create(&source).unwrap().set_len(size).unwrap();
    let changed = Arc::new(AtomicBool::new(false));
    let ctx = OpContext {
        progress: Some(Arc::new({
            let changed = changed.clone();
            let dest = dest.clone();
            move |progress| {
                if progress.done_bytes > 0
                    && progress.done_bytes < size
                    && !changed.swap(true, Ordering::Relaxed)
                {
                    fs::set_permissions(&dest, fs::Permissions::from_mode(0o555)).unwrap();
                }
            }
        })),
        ..Default::default()
    };
    let report = operations::copy(std::slice::from_ref(&source), &dest, &ctx);
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(changed.load(Ordering::Relaxed));
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert_eq!(report.failed[0].0, source);
    assert_eq!(report.succeeded, 0);
    assert_eq!(source.metadata().unwrap().len(), size);
    assert!(!dest.join("large").exists());
}

#[test]
fn cancelling_mid_file_leaves_no_partial_destination() {
    use std::sync::atomic::Ordering;
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("large");
    let dest = tmp.path().join("dest");
    fs::create_dir(&dest).unwrap();
    fs::File::create(&src)
        .unwrap()
        .set_len(32 * 1024 * 1024)
        .unwrap();
    let mut ctx = OpContext::default();
    let cancel = ctx.cancel.clone();
    ctx.progress = Some(Arc::new(move |progress| {
        if progress.done_bytes > 0 && progress.done_bytes < progress.total_bytes {
            cancel.store(true, Ordering::Relaxed);
        }
    }));
    assert!(operations::copy(std::slice::from_ref(&src), &dest, &ctx).cancelled);
    assert!(src.exists());
    assert_eq!(fs::read_dir(dest).unwrap().count(), 0);
}

#[test]
fn a_replacement_decision_does_not_apply_to_a_different_file() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("dest");
    fs::create_dir(&dest).unwrap();
    let src = tmp.path().join("file");
    fs::write(&src, "source").unwrap();
    fs::write(dest.join("file"), "before").unwrap();
    let ctx = OpContext {
        conflict: Some(Arc::new(|conflict| {
            fs::rename(
                &conflict.destination,
                conflict.destination.with_extension("old"),
            )
            .unwrap();
            fs::write(&conflict.destination, "after").unwrap();
            ConflictChoice::Replace
        })),
        ..Default::default()
    };
    assert!(!operations::copy(&[src], &dest, &ctx).ok());
    assert_eq!(fs::read_to_string(dest.join("file")).unwrap(), "after");
}

fn acl_blob(entries: &[(u16, u16, u32)]) -> Vec<u8> {
    let mut blob = 2u32.to_le_bytes().to_vec();
    for (tag, perm, id) in entries {
        blob.extend_from_slice(&tag.to_le_bytes());
        blob.extend_from_slice(&perm.to_le_bytes());
        blob.extend_from_slice(&id.to_le_bytes());
    }
    blob
}

fn read_xattr(path: &Path, name: &str) -> Vec<u8> {
    use rustix::fs::{getxattr, getxattr_query};
    let len = getxattr_query(path, name).unwrap();
    let mut value = vec![0; len];
    let count = getxattr(path, name, &mut value).unwrap();
    value.truncate(count);
    value
}

#[test]
fn copies_keep_access_and_default_acls() {
    use rustix::fs::{XattrFlags, setxattr};
    const NONE: u32 = u32::MAX;
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir(&src).unwrap();
    fs::create_dir(&dst).unwrap();
    let access = acl_blob(&[
        (1, 6, NONE),
        (2, 4, 0),
        (4, 4, NONE),
        (16, 4, NONE),
        (32, 0, NONE),
    ]);
    let default = acl_blob(&[(1, 7, NONE), (4, 5, NONE), (32, 0, NONE)]);
    let file = src.join("file");
    fs::write(&file, "data").unwrap();
    setxattr(
        &file,
        "system.posix_acl_access",
        &access,
        XattrFlags::empty(),
    )
    .unwrap();
    let folder = src.join("folder");
    fs::create_dir(&folder).unwrap();
    setxattr(
        &folder,
        "system.posix_acl_default",
        &default,
        XattrFlags::empty(),
    )
    .unwrap();
    assert!(operations::copy(&[file], &dst, &OpContext::default()).ok());
    assert!(operations::copy(&[folder], &dst, &OpContext::default()).ok());
    assert_eq!(
        read_xattr(&dst.join("file"), "system.posix_acl_access"),
        access
    );
    assert_eq!(
        read_xattr(&dst.join("folder"), "system.posix_acl_default"),
        default
    );
}

#[test]
fn copies_keep_sticky_directories_without_granting_setid_privileges() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    fs::create_dir_all(src.join("shared")).unwrap();
    fs::create_dir(&dst).unwrap();
    let program = src.join("program");
    fs::write(&program, "binary").unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o6755)).unwrap();
    fs::set_permissions(src.join("shared"), fs::Permissions::from_mode(0o1777)).unwrap();
    assert!(operations::copy(&[src], &dst, &OpContext::default()).ok());
    let copied = dst.join("src");
    for (path, mode) in [
        (copied.join("program"), 0o755),
        (copied.join("shared"), 0o1777),
    ] {
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o7777,
            mode
        );
    }
}

#[test]
fn sparse_transfer_keeps_holes_and_user_attributes() {
    use rustix::fs::{XattrFlags, fgetxattr, fsetxattr};
    use std::os::unix::fs::{FileExt, MetadataExt};
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("sparse");
    let output = tmp.path().join("out");
    fs::create_dir(&output).unwrap();
    let file = fs::File::create(&src).unwrap();
    file.set_len(24 << 20).unwrap();
    file.write_all_at(b"middle", 12 << 20).unwrap();
    fsetxattr(&file, "user.note", b"hello", XattrFlags::empty()).unwrap();
    let report = operations::copy(&[src], &output, &OpContext::default());
    assert!(report.ok(), "{:?}", report.failed);
    let result = fs::File::open(output.join("sparse")).unwrap();
    let meta = result.metadata().unwrap();
    assert_eq!(meta.len(), 24 << 20);
    assert!(meta.blocks() * 512 < meta.len());
    let mut buf = [0; 6];
    result.read_exact_at(&mut buf, 12 << 20).unwrap();
    assert_eq!(&buf, b"middle");
    let n = fgetxattr(&result, "user.note", &mut buf[..]).unwrap();
    assert_eq!(&buf[..n], b"hello");
}

#[test]
fn case_only_rename_does_not_collapse_distinct_hardlinks() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("foo");
    fs::write(&src, "data").unwrap();
    fs::hard_link(&src, tmp.path().join("FOO")).unwrap();
    assert!(operations::rename_one(&src, "FOO").is_err());
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2);
}

#[test]
fn a_replace_move_finishes_cut_without_offering_destructive_undo() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("note");
    let dest = dir.path().join("folder");
    fs::create_dir(&dest).unwrap();
    fs::write(&source, "new").unwrap();
    fs::write(dest.join("note"), "old").unwrap();
    let report = operations::move_paths(std::slice::from_ref(&source), &dest, &replace());
    assert!(report.ok(), "{report:?}");
    assert!(report.moved.is_empty());
    assert!(!source.exists());
    assert_eq!(fs::read(dest.join("note")).unwrap(), b"new");
    assert_eq!(report.completed, [(source, dest.join("note"))]);
}

#[test]
fn partial_undo_splits_redo_from_retry_without_moving_the_wrong_files() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a");
    let b = dir.path().join("b");
    let dest = dir.path().join("folder");
    fs::create_dir(&dest).unwrap();
    fs::write(&a, "one").unwrap();
    fs::write(&b, "two").unwrap();
    let ctx = OpContext::default();
    let moved = operations::move_paths(&[a.clone(), b.clone()], &dest, &ctx);
    let action = HistoryAction::Move {
        pairs: moved.moved,
        emptied: moved.emptied,
    };
    fs::write(&a, "occupied").unwrap();
    let result = action.reverse().unwrap();
    assert!(!result.ok());
    let (redo, retry) = action.reconciled(true, &result);
    assert_eq!(fs::read(&a).unwrap(), b"occupied");
    assert_eq!(fs::read(&b).unwrap(), b"two");
    assert!(redo.unwrap().forward(&ctx).unwrap().ok());
    fs::remove_file(&a).unwrap();
    assert!(retry.unwrap().reverse().unwrap().ok());
    assert_eq!(fs::read(&a).unwrap(), b"one");
    assert_eq!(fs::read(dest.join("b")).unwrap(), b"two");
}

#[test]
#[ignore = "requires an isolated session with GVfs and a writable anonymous loopback FTP fixture on TALLY_TEST_FTP_PORT"]
fn ftp_move_redoes_immediately_without_a_view_refresh() {
    let port: u16 = std::env::var("TALLY_TEST_FTP_PORT")
        .unwrap()
        .parse()
        .unwrap();
    let url = format!("ftp://127.0.0.1:{port}/");
    let folder = tempfile::tempdir().unwrap();
    let source = folder.path().join(format!(
        "{} # café.txt",
        folder.path().file_name().unwrap().to_string_lossy()
    ));
    fs::write(&source, b"original").unwrap();
    tally_core::remote::mount(&url).unwrap();
    let ctx = OpContext::default();
    let moved = operations::move_paths(std::slice::from_ref(&source), Path::new(&url), &ctx);
    assert!(moved.ok() && moved.moved.len() == 1, "{moved:?}");
    let action = HistoryAction::Move {
        pairs: moved.moved,
        emptied: moved.emptied,
    };
    fs::write(&source, b"occupied").unwrap();
    assert!(!action.reverse().unwrap().ok());
    assert_eq!(fs::read(&source).unwrap(), b"occupied");
    fs::remove_file(&source).unwrap();
    assert!(action.reverse().unwrap().ok());
    assert_eq!(fs::read(&source).unwrap(), b"original");
    let redo = action.forward(&ctx).unwrap();
    assert!(redo.ok(), "{redo:?}");
    assert!(!source.exists());
    assert!(action.reverse().unwrap().ok());
    assert_eq!(fs::read(&source).unwrap(), b"original");
    tally_core::remote::unmount(&url).unwrap();
}

#[test]
#[ignore = "requires an isolated session with GVfs and a writable anonymous loopback FTP fixture on TALLY_TEST_FTP_PORT"]
fn ftp_rename_history_and_unavailable_trash_preserve_the_file() {
    let port: u16 = std::env::var("TALLY_TEST_FTP_PORT")
        .unwrap()
        .parse()
        .unwrap();
    let url = format!("ftp://127.0.0.1:{port}/");
    let folder = tempfile::tempdir().unwrap();
    let source = folder.path().join("before.txt");
    fs::write(&source, b"original").unwrap();
    tally_core::remote::mount(&url).unwrap();
    let ctx = OpContext::default();
    let copied = operations::copy(std::slice::from_ref(&source), Path::new(&url), &ctx);
    assert!(copied.ok(), "{copied:?}");
    let path = copied.copied[0].1.clone();
    let rename = Task::Rename {
        path: path.clone(),
        name: "after # café.txt".into(),
    };
    let report = rename.perform(&ctx);
    assert!(report.ok(), "{report:?}");
    let renamed = report.moved[0].1.clone();
    let trash = Task::Trash {
        paths: vec![renamed.clone()],
    };
    let failed = trash.perform(&ctx);
    assert!(
        !failed.ok() && trash.undoable(&failed).is_none(),
        "{failed:?}"
    );
    assert_eq!(failed.failed[0].0, renamed);
    let history = rename.undoable(&report).expect("rename history");
    fs::write(&source, b"occupied").unwrap();
    let replacement = operations::copy(std::slice::from_ref(&source), Path::new(&url), &ctx);
    assert!(replacement.ok(), "{replacement:?}");
    assert!(!history.reverse().unwrap().ok());
    let old_copy = HistoryAction::Copy {
        copies: copied.copy_records(),
    };
    assert!(!old_copy.reverse().unwrap().ok());
    let occupied = folder.path().join("occupied");
    fs::create_dir(&occupied).unwrap();
    let kept = operations::move_paths(&[path], &occupied, &ctx);
    assert!(kept.ok(), "{kept:?}");
    assert_eq!(fs::read(occupied.join("before.txt")).unwrap(), b"occupied");
    let undo = history.reverse().unwrap();
    assert!(undo.ok(), "{undo:?}");
    let redo = history.forward(&ctx).unwrap();
    assert!(redo.ok(), "{redo:?}");
    let back = folder.path().join("back");
    fs::create_dir(&back).unwrap();
    let result = operations::move_paths(&[renamed], &back, &ctx);
    assert!(result.ok(), "{result:?}");
    assert_eq!(
        fs::read(back.join("after # café.txt")).unwrap(),
        b"original"
    );
    tally_core::remote::unmount(&url).unwrap();
}

#[test]
fn move_refuses_a_source_replaced_during_the_conflict_decision() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("note");
    let dest = tmp.path().join("dest");
    fs::create_dir(&dest).unwrap();
    fs::write(&source, "mine").unwrap();
    fs::write(dest.join("note"), "theirs").unwrap();
    let ctx = OpContext {
        conflict: Some(Arc::new({
            let source = source.clone();
            move |_| {
                fs::write(&source, "raced").unwrap();
                ConflictChoice::Replace
            }
        })),
        ..Default::default()
    };
    let report = operations::move_paths(std::slice::from_ref(&source), &dest, &ctx);
    assert!(!report.ok(), "{report:?}");
    assert_eq!(report.items, 0);
    assert_eq!(fs::read_to_string(&source).unwrap(), "raced");
    assert_eq!(fs::read_to_string(dest.join("note")).unwrap(), "theirs");
}

#[test]
fn copy_refuses_a_source_replaced_during_the_conflict_decision() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("note");
    let dest = tmp.path().join("dest");
    let outside = tmp.path().join("outside");
    fs::create_dir(&dest).unwrap();
    fs::write(&source, "mine").unwrap();
    fs::write(&outside, "outside").unwrap();
    fs::write(dest.join("note"), "theirs").unwrap();
    let ctx = OpContext {
        conflict: Some(Arc::new({
            let source = source.clone();
            let outside = outside.clone();
            move |_| {
                fs::remove_file(&source).unwrap();
                symlink(&outside, &source).unwrap();
                ConflictChoice::Replace
            }
        })),
        ..Default::default()
    };
    let report = operations::copy(std::slice::from_ref(&source), &dest, &ctx);
    assert!(!report.ok(), "{report:?}");
    assert!(source.is_symlink());
    assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
    assert_eq!(fs::read_to_string(dest.join("note")).unwrap(), "theirs");
}

#[test]
fn move_refuses_a_destination_replaced_by_a_link_during_the_conflict_decision() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("note");
    let dest = tmp.path().join("dest");
    let outside = tmp.path().join("outside");
    fs::create_dir(&dest).unwrap();
    fs::write(&source, "mine").unwrap();
    fs::write(dest.join("note"), "theirs").unwrap();
    fs::write(&outside, "outside").unwrap();
    let ctx = OpContext {
        conflict: Some(Arc::new({
            let dest = dest.join("note");
            let outside = outside.clone();
            move |_| {
                fs::remove_file(&dest).unwrap();
                symlink(&outside, &dest).unwrap();
                ConflictChoice::Replace
            }
        })),
        ..Default::default()
    };
    let report = operations::move_paths(std::slice::from_ref(&source), &dest, &ctx);
    assert!(!report.ok(), "{report:?}");
    assert_eq!(fs::read_to_string(&source).unwrap(), "mine");
    assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
    assert!(dest.join("note").is_symlink());
}

#[test]
fn a_failed_folder_copy_keeps_the_finished_file_and_can_be_undone() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("folder");
    let dest = tmp.path().join("dest");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&dest).unwrap();
    fs::write(source.join("a"), "a").unwrap();
    fs::write(source.join("b"), "b").unwrap();
    let first = Arc::new(AtomicBool::new(true));
    let ctx = OpContext {
        progress: Some(Arc::new({
            let source = source.clone();
            let first = first.clone();
            move |progress| {
                if first.swap(false, Ordering::Relaxed) {
                    let other = if progress.current.ends_with("a") {
                        "b"
                    } else {
                        "a"
                    };
                    fs::remove_file(source.join(other)).unwrap();
                }
            }
        })),
        ..Default::default()
    };
    let report = operations::copy(std::slice::from_ref(&source), &dest, &ctx);
    assert!(!report.ok(), "{report:?}");
    assert_eq!((report.succeeded, report.items, report.bytes), (0, 1, 1));
    assert_eq!(fs::read_dir(dest.join("folder")).unwrap().count(), 1);
    let undo = operations::HistoryAction::Copy {
        copies: report.copy_records(),
    };
    assert!(undo.reverse().unwrap().ok());
    assert_eq!(fs::read_dir(&dest).unwrap().count(), 0);
}

#[test]
fn a_cross_device_move_refuses_a_folder_changed_while_it_copies() {
    let tmp = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir_in(own_home::other_drive()).unwrap();
    let source = tmp.path().join("folder");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("a"), "a").unwrap();
    fs::write(source.join("b"), "b").unwrap();
    let ctx = OpContext {
        progress: Some(Arc::new({
            let source = source.clone();
            move |progress| {
                if progress.current.ends_with("a") {
                    fs::write(source.join("c"), "c").unwrap();
                }
            }
        })),
        ..Default::default()
    };
    let report = operations::move_paths(std::slice::from_ref(&source), other.path(), &ctx);
    assert!(!report.ok() && report.moved.is_empty(), "{report:?}");
    assert_eq!(fs::read_dir(&source).unwrap().count(), 3);
    assert!(fs::read_dir(other.path().join("folder")).unwrap().count() >= 2);
}

#[test]
fn cancelling_at_the_end_of_a_cross_device_move_keeps_the_source() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let tmp = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir_in(own_home::other_drive()).unwrap();
    let source = tmp.path().join("large");
    fs::File::create(&source)
        .unwrap()
        .set_len(16 * 1024 * 1024)
        .unwrap();
    let mut ctx = OpContext::default();
    let cancel = ctx.cancel.clone();
    let reached = Arc::new(AtomicBool::new(false));
    let total_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let total_items = Arc::new(std::sync::atomic::AtomicU64::new(0));
    ctx.progress = Some(Arc::new({
        let reached = reached.clone();
        let total_bytes = total_bytes.clone();
        let total_items = total_items.clone();
        move |progress| {
            total_bytes.store(progress.total_bytes, Ordering::Relaxed);
            total_items.store(progress.total_items, Ordering::Relaxed);
            if progress.done_bytes == progress.total_bytes && progress.done_bytes > 0 {
                reached.store(true, Ordering::Relaxed);
                cancel.store(true, Ordering::Relaxed);
            }
        }
    }));
    let report = operations::move_paths(std::slice::from_ref(&source), other.path(), &ctx);
    assert!(report.cancelled, "{report:?}");
    assert!(reached.load(Ordering::Relaxed));
    assert_eq!(total_bytes.load(Ordering::Relaxed), 16 * 1024 * 1024);
    assert_eq!(total_items.load(Ordering::Relaxed), 1);
    assert_eq!(report.items, 0);
    assert_eq!(report.bytes, 0);
    assert_eq!(fs::read_dir(other.path()).unwrap().count(), 0);
    assert!(source.exists());
}

#[test]
fn a_cross_device_move_keeps_the_source_when_it_cannot_be_removed() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if rustix::process::geteuid().as_raw() == 0 {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir_in(own_home::other_drive()).unwrap();
    if tmp.path().metadata().unwrap().dev() == other.path().metadata().unwrap().dev() {
        return;
    }
    let source_dir = tmp.path().join("folder");
    let source = source_dir.join("note");
    fs::create_dir(&source_dir).unwrap();
    fs::write(&source, "data").unwrap();
    fs::set_permissions(&source_dir, fs::Permissions::from_mode(0o555)).unwrap();
    let report = operations::move_paths(
        std::slice::from_ref(&source),
        other.path(),
        &OpContext::default(),
    );
    fs::set_permissions(&source_dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!report.ok(), "{report:?}");
    assert_eq!(fs::read(&source).unwrap(), b"data");
    assert_eq!(fs::read(other.path().join("note")).unwrap(), b"data");
    assert_eq!(fs::read_dir(other.path()).unwrap().count(), 1);
}

#[test]
fn cross_device_move_replaces_a_file_with_a_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir_in(own_home::other_drive()).unwrap();
    let source = tmp.path().join("folder");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("inside"), "data").unwrap();
    fs::write(other.path().join("folder"), "old").unwrap();
    let report = operations::move_paths(std::slice::from_ref(&source), other.path(), &replace());
    assert!(report.ok(), "{report:?}");
    assert_eq!(
        fs::read_to_string(other.path().join("folder/inside")).unwrap(),
        "data"
    );
    assert!(!source.exists());
    assert_eq!(fs::read_dir(other.path()).unwrap().count(), 1);
}

#[test]
fn cross_device_move_replaces_a_link_with_a_folder_without_touching_its_target() {
    let tmp = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir_in(own_home::other_drive()).unwrap();
    let outside = tmp.path().join("outside");
    fs::write(&outside, "outside").unwrap();
    let source = tmp.path().join("folder");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("inside"), "data").unwrap();
    symlink(&outside, other.path().join("folder")).unwrap();
    let report = operations::move_paths(std::slice::from_ref(&source), other.path(), &replace());
    assert!(report.ok(), "{report:?}");
    assert_eq!(fs::read(&outside).unwrap(), b"outside");
    assert_eq!(
        fs::read_to_string(other.path().join("folder/inside")).unwrap(),
        "data"
    );
    assert!(!source.exists());
    assert_eq!(fs::read_dir(other.path()).unwrap().count(), 1);
}

#[test]
fn copy_progress_reports_the_estimated_total_bytes_and_items() {
    use std::sync::Mutex;
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("folder");
    let dest = tmp.path().join("dest");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&dest).unwrap();
    fs::write(source.join("a"), "12345").unwrap();
    fs::write(source.join("b"), "678").unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let ctx = OpContext {
        progress: Some(Arc::new({
            let seen = seen.clone();
            move |progress| seen.lock().unwrap().push(progress)
        })),
        ..Default::default()
    };
    let report = operations::copy(std::slice::from_ref(&source), &dest, &ctx);
    assert!(report.ok(), "{report:?}");
    let seen = seen.lock().unwrap();
    assert!(
        seen.iter()
            .all(|p| p.total_bytes == 8 && p.total_items == 3),
        "{seen:?}"
    );
    let last = seen.last().unwrap();
    assert_eq!(last.done_bytes, 8);
    assert_eq!(last.done_items, 3);
}

#[test]
fn cross_device_move_keeps_a_symlink_link_only() {
    let tmp = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir_in(own_home::other_drive()).unwrap();
    let target = tmp.path().join("target");
    let link = tmp.path().join("link");
    fs::write(&target, "data").unwrap();
    symlink(&target, &link).unwrap();
    let report = operations::move_paths(
        std::slice::from_ref(&link),
        other.path(),
        &OpContext::default(),
    );
    assert!(report.ok(), "{report:?}");
    assert_eq!(fs::read(&target).unwrap(), b"data");
    assert!(link.symlink_metadata().is_err());
    assert_eq!(fs::read_link(other.path().join("link")).unwrap(), target);
}

#[test]
fn a_cancelled_folder_copy_keeps_finished_files_and_drops_the_part() {
    use std::sync::atomic::Ordering;
    for moving in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir_in(own_home::other_drive()).unwrap();
        let source = tmp.path().join("album");
        fs::create_dir_all(source.join("deep")).unwrap();
        for name in ["one", "two", "deep/three"] {
            fs::write(source.join(name), vec![5; LARGE]).unwrap();
        }
        let whole = LARGE as u64;
        let ctx = OpContext {
            drafts: in_the_open(),
            ..Default::default()
        };
        let cancel = ctx.cancel.clone();
        let ctx = OpContext {
            progress: Some(Arc::new(move |progress| {
                cancel.store(progress.done_bytes > whole, Ordering::Relaxed)
            })),
            ..ctx
        };
        let (paths, dest) = (vec![source.clone()], other.path().to_owned());
        let task = if moving {
            Task::Move { paths, dest }
        } else {
            Task::Copy { paths, dest }
        };
        let report = task.perform(&ctx);
        assert!(report.cancelled && report.failed.is_empty(), "{report:?}");
        let files = |root: &Path| -> Vec<_> {
            walkdir::WalkDir::new(root)
                .into_iter()
                .flatten()
                .filter(|entry| entry.file_type().is_file())
                .map(|entry| {
                    (
                        entry.file_name().to_owned(),
                        entry.metadata().unwrap().len(),
                    )
                })
                .collect()
        };
        assert_eq!(files(&source).len(), 3);
        let kept = files(&other.path().join("album"));
        assert!(kept.len() == 1 && kept[0].1 == whole, "{kept:?}");
        let with_folder = u64::from(kept[0].0 == "three");
        assert_eq!((report.items, report.bytes), (1 + with_folder, whole));
        let undo = task.undoable(&report).unwrap();
        assert!(undo.reverse().unwrap().ok());
        assert_eq!(fs::read_dir(other.path()).unwrap().count(), 0);
    }
}

#[test]
fn a_part_that_belongs_to_another_app_is_left_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("dest");
    fs::create_dir(&dest).unwrap();
    let long = "n".repeat(255);
    for name in ["movie.mkv", long.as_str()] {
        let source = tmp.path().join(name);
        fs::write(&source, "whole").unwrap();
        let theirs = dest.join("movie.mkv.part");
        fs::write(&theirs, "a download").unwrap();
        let ctx = OpContext {
            drafts: in_the_open(),
            ..Default::default()
        };
        let report = operations::copy(std::slice::from_ref(&source), &dest, &ctx);
        assert!(report.ok(), "{:?}", report.failed);
        assert_eq!(fs::read(dest.join(name)).unwrap(), b"whole");
        assert_eq!(fs::read(&theirs).unwrap(), b"a download");
    }
    assert_eq!(fs::read_dir(&dest).unwrap().count(), 3);
}

#[test]
fn trying_a_failed_folder_again_fills_in_what_is_missing_without_asking() {
    use std::os::unix::fs::PermissionsExt;
    if rustix::process::geteuid().as_raw() == 0 {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (source, dest) = (tmp.path().join("album"), tmp.path().join("dest"));
    fs::create_dir(&dest).unwrap();
    fs::create_dir(&source).unwrap();
    for name in ["one", "two", "three", "four"] {
        fs::write(source.join(name), name).unwrap();
    }
    let last = fs::read_dir(&source).unwrap().last().unwrap().unwrap();
    let access = |mode| fs::set_permissions(last.path(), fs::Permissions::from_mode(mode));
    access(0).unwrap();
    let task = Task::Copy {
        paths: vec![source.clone()],
        dest: dest.clone(),
    };
    let report = task.perform(&OpContext::default());
    assert_eq!((report.failed.len(), report.items), (1, 3));
    access(0o600).unwrap();
    let retry = report.again.unwrap();
    let journal = Journal::begin_in(&tmp.path().join("records"), &retry.task).unwrap();
    journal.begun(retry.begun).unwrap();
    let ctx = OpContext {
        journal: Some(journal),
        conflict: Some(Arc::new(|conflict| panic!("asked about {conflict:?}"))),
        ..Default::default()
    };
    let report = retry.task.perform(&ctx);
    assert!(report.ok(), "{:?}", report.failed);
    assert_eq!(fs::read_dir(&dest).unwrap().count(), 1);
    assert_eq!(fs::read_dir(dest.join("album")).unwrap().count(), 4);
}
