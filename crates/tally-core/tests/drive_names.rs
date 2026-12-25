mod own_home;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use tally_core::journal::{self, Journal};
use tally_core::operations::{
    ConflictChoice, Drafts, OpContext, create_dir_in, create_file_in, rename_in,
};
use tally_core::task::Task;

const LARGE: usize = 20 * 1024 * 1024;
const SHOWN_FROM: u64 = 1024 * 1024;

fn picky() -> OpContext {
    OpContext {
        windows_names_only: |_| true,
        conflict: Some(Arc::new(|_| ConflictChoice::KeepBoth)),
        ..Default::default()
    }
}

fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<_> = walkdir::WalkDir::new(folder)
        .min_depth(1)
        .into_iter()
        .map(|entry| {
            let path = entry.unwrap().into_path();
            path.strip_prefix(folder)
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

fn awkward(folder: &Path) -> Vec<PathBuf> {
    fs::create_dir(folder.join("why?")).unwrap();
    for name in ["why?/a:b", "why?/a*b", "why?/end.", "why?/tab\there"] {
        fs::write(folder.join(name), name).unwrap();
    }
    fs::write(folder.join("02:11 "), "x").unwrap();
    vec![folder.join("why?"), folder.join("02:11 ")]
}

#[test]
fn names_the_drive_refuses_change_and_their_clashes_are_asked_about() {
    for moving in [false, true] {
        let here = tempfile::tempdir().unwrap();
        let there = tempfile::tempdir_in(own_home::other_drive()).unwrap();
        let paths = awkward(here.path());
        let dest = there.path().to_owned();
        let task = if moving {
            Task::Move { paths, dest }
        } else {
            Task::Copy { paths, dest }
        };
        let report = task.perform(&picky());
        assert!(report.ok(), "{:?}", report.failed);
        let found = names(there.path());
        assert_eq!(
            found,
            [
                "02_11",
                "why_",
                "why_/a_b",
                "why_/a_b (2)",
                "why_/end_",
                "why_/tab_here"
            ]
        );
        assert_eq!(names(here.path()).is_empty(), moving);
        let undo = task
            .undoable(&report)
            .unwrap()
            .reverse_with(&picky())
            .unwrap();
        assert!(undo.ok(), "{:?}", undo.failed);
        assert!(names(there.path()).is_empty(), "{:?}", names(there.path()));
        assert!(here.path().join("02:11 ").exists() || moving);
        assert_eq!(names(here.path()).len(), found.len());
    }
}

#[test]
fn new_and_renamed_items_take_the_changed_name() {
    let folder = tempfile::tempdir().unwrap();
    let ctx = picky();
    create_dir_in(folder.path(), "one|two", &ctx).unwrap();
    let report = create_file_in(
        folder.path(),
        "what?.",
        (b"", tally_core::operations::new_file_mode()),
        &ctx,
    )
    .unwrap();
    let made = report.created[0].clone();
    assert_eq!(made, folder.path().join("what__"));
    let report = rename_in(&made, "<done>", &ctx).unwrap();
    assert_eq!(report.moved[0].1, folder.path().join("_done_"));
    assert_eq!(names(folder.path()), ["_done_", "one_two"]);
}

#[test]
fn an_interrupted_copy_is_finished_under_the_changed_names() {
    let here = tempfile::tempdir().unwrap();
    let there = tempfile::tempdir_in(own_home::other_drive()).unwrap();
    let private = tempfile::tempdir().unwrap();
    let records = private.path().join("records");
    fs::create_dir(here.path().join("set:1")).unwrap();
    fs::write(here.path().join("set:1/big?"), vec![7; LARGE]).unwrap();
    let task = Task::Copy {
        paths: vec![here.path().join("set:1")],
        dest: there.path().to_owned(),
    };
    let first = OpContext {
        journal: Some(Journal::begin_in(&records, &task).unwrap()),
        drafts: Drafts {
            shown_from: SHOWN_FROM,
            ..Default::default()
        },
        ..picky()
    };
    let suspended = first.suspended.clone();
    let first = OpContext {
        progress: Some(Arc::new(move |progress| {
            if progress.done_bytes > 0 {
                suspended.store(true, Ordering::Relaxed);
            }
        })),
        ..first
    };
    assert!(task.perform(&first).suspended);
    first.journal.unwrap().paused();
    let mut record = journal::unfinished_in(&records).remove(0);
    record.tidy().unwrap();
    let (task, journal) = record.resume().unwrap();
    let second = OpContext {
        journal: Some(journal),
        ..picky()
    };
    let report = task.perform(&second);
    assert!(report.ok(), "{:?}", report.failed);
    assert_eq!(names(there.path()), ["set_1", "set_1/big_"]);
    assert_eq!(
        fs::read(there.path().join("set_1/big_")).unwrap().len(),
        LARGE
    );
}
