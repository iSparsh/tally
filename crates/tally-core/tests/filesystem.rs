use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::Arc;
use tally_core::Entry;
use tally_core::operations::{self, ConflictChoice, HistoryAction, OpContext};
use tally_core::trash;

fn replace() -> OpContext {
    OpContext {
        conflict: Some(Arc::new(|_| ConflictChoice::Replace)),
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
    let other = tempfile::tempdir_in("/dev/shm").unwrap();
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
            HistoryAction::Move { pairs: r.moved }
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
    trash::restore_entry(&Entry::from_path(item.trashed_path, false)).unwrap();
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
    fs::write(&src, "new").unwrap();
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
    assert!(operations::batch_rename(&[(a.clone(), b.clone()), (b.clone(), c.clone())]).is_err());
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
        assert!(trash::restore_entry(&entry).is_err());
        assert!(item.trashed_path.exists());
    }
    fs::write(&item.info_path, format!("{info}Path=wrong\n")).unwrap();
    trash::restore_entry(&entry).unwrap();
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
            .any(|e| e.name == "line\nwith\ttab" && e.size == 5 && e.error.is_none())
    );
    assert!(
        entries
            .iter()
            .any(|e| e.is_symlink() && e.link_target.as_deref() == Some(Path::new("missing")))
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
    let action = HistoryAction::Move { pairs: moved.moved };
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
    let action = HistoryAction::Move { pairs: moved.moved };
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
    let action = HistoryAction::Move { pairs: moved.moved };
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
