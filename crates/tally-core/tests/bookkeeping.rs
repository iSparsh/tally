use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tally_core::operations::{self, CopyRecord, DeleteTarget, HistoryAction, OpContext, OpReport};
use tally_core::task::{Restoring, Task};
use tally_core::trash::{self, Restored, TrashItem};

const LARGE: usize = 6_000;
const REPEATS_EVERY: usize = 7;
const MISSING_EVERY: usize = 11;

fn path(kind: &str, i: usize) -> PathBuf {
    PathBuf::from(format!("/nowhere/{kind}/{i}"))
}

fn value(item: &impl serde::Serialize) -> Value {
    serde_json::to_value(item).unwrap()
}

fn record(source: PathBuf, destination: PathBuf, mark: &str) -> CopyRecord {
    let mut written = value(&CopyRecord::unverified(source, destination));
    written["made_dirs"] = json!([mark]);
    serde_json::from_value(written).unwrap()
}

fn item(original: PathBuf, trashed: PathBuf, receipt: Option<CopyRecord>) -> TrashItem {
    TrashItem {
        info_path: trashed.with_extension("trashinfo"),
        trashed_path: trashed,
        original_path: original,
        deleted_at: None,
        is_dir: false,
        size: 1,
        volume_device: None,
        receipt,
    }
}

fn plain(original: &str, trashed: &str) -> TrashItem {
    item(path(original, 0), path(trashed, 0), None)
}

fn trash_items(action: Option<HistoryAction>) -> Vec<TrashItem> {
    match action {
        Some(HistoryAction::Trash { items } | HistoryAction::Restore { items }) => items,
        None => Vec::new(),
        Some(other) => panic!("unexpected {other:?}"),
    }
}

fn copies(action: Option<HistoryAction>) -> Vec<CopyRecord> {
    match action {
        Some(HistoryAction::Copy { copies }) => copies,
        None => Vec::new(),
        Some(other) => panic!("unexpected {other:?}"),
    }
}

fn restoring(target: PathBuf, size: u64) -> Restoring {
    let seed = tempfile::NamedTempFile::new().unwrap();
    let mut selected = DeleteTarget::local(seed.path().to_owned()).unwrap();
    selected.path = target;
    Restoring {
        target: selected,
        is_dir: false,
        size,
        volume_device: None,
        held_at: None,
    }
}

#[test]
fn undoing_a_trash_takes_the_first_receipt_for_a_target() {
    let items = vec![
        plain("a", "ta"),
        plain("b", "tb"),
        plain("c", "tc"),
        plain("d", "td"),
    ];
    let report = OpReport {
        moved: vec![
            (path("ta", 0), path("a", 0)),
            (path("tb", 0), path("b-renamed", 0)),
        ],
        restored: vec![Restored {
            original: path("c", 0),
            target: path("c", 0),
        }],
        receipts: vec![
            record(path("ta", 0), path("a", 0), "/first"),
            record(path("ta", 0), path("a", 0), "/second"),
        ],
        ..OpReport::default()
    };

    for restore in [false, true] {
        let action = if restore {
            HistoryAction::Restore {
                items: items.clone(),
            }
        } else {
            HistoryAction::Trash {
                items: items.clone(),
            }
        };
        let (done, pending) = action.reconciled(!restore, &report);
        let (done, pending) = (trash_items(done), trash_items(pending));

        assert_eq!(done.len(), 3);
        assert_eq!(value(&done[0].receipt), value(&Some(&report.receipts[0])));
        assert_eq!(done[1].original_path, path("b-renamed", 0));
        assert!(done[1].receipt.is_none());
        assert!(done[2].receipt.is_none());
        assert_eq!(value(&pending), value(&[&items[3]]));
    }
}

#[test]
fn redoing_a_copy_takes_the_first_fresh_receipt_and_never_trusts_a_missing_one() {
    let old = ["a", "b", "c"]
        .map(|name| record(path(name, 0), path(name, 1), "/old"))
        .to_vec();
    let mut report = OpReport {
        receipts: vec![
            record(path("a", 0), path("elsewhere", 1), "/wrong-target"),
            record(path("a", 0), path("a", 1), "/first"),
            record(path("a", 0), path("a", 1), "/second"),
        ],
        ..OpReport::default()
    };
    let unverified = |name| value(&CopyRecord::unverified(path(name, 0), path(name, 1)));

    let action = HistoryAction::Copy {
        copies: old.clone(),
    };
    let done = copies(action.clone().reconciled(false, &report).0);
    assert_eq!(value(&done[0]), value(&report.receipts[1]));
    assert_eq!(value(&done[1]), unverified("b"));
    assert_eq!(value(&done[2]), unverified("c"));

    report.completed = vec![(path("a", 0), path("a", 1)), (path("c", 0), path("c", 1))];
    report.failed = vec![(path("b", 0), "refused".into())];
    let (done, pending) = action.clone().reconciled(false, &report);
    let (done, pending) = (copies(done), copies(pending));
    assert_eq!(value(&done), value(&[&report.receipts[1], &done[1]]));
    assert_eq!(value(&done[1]), unverified("c"));
    assert_eq!(value(&pending), value(&[&old[1]]));

    report.completed = vec![(path("a", 1), path("a", 0))];
    let (done, pending) = action.reconciled(true, &report);
    assert_eq!(value(&copies(done)), value(&[&old[0]]));
    assert_eq!(value(&copies(pending)), value(&[&old[1], &old[2]]));
}

#[test]
fn a_restore_is_remembered_from_the_first_selected_item_for_each_receipt() {
    let task = Task::Restore {
        items: vec![
            restoring(path("trash/files", 1), 10),
            restoring(path("trash/files", 1), 20),
            restoring(path("trash/files", 2), 30),
        ],
    };
    let mut report = OpReport {
        receipts: vec![
            record(path("unknown", 0), path("x", 0), "/unknown"),
            record(path("trash/files", 1), path("one", 0), "/one"),
        ],
        ..OpReport::default()
    };
    let Some(HistoryAction::Restore { items }) = task.undoable(&report) else {
        panic!("one item was restored");
    };
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].size, 10);
    assert_eq!(items[0].original_path, path("one", 0));

    report.receipts.truncate(1);
    assert!(task.undoable(&report).is_none());
}

fn follow(waiting: &mut [HistoryAction], old: Vec<TrashItem>, new: Vec<TrashItem>) {
    HistoryAction::follow_trash(
        waiting,
        &HistoryAction::Trash { items: old },
        &HistoryAction::Trash { items: new },
        false,
    );
}

#[test]
fn following_the_trash_updates_one_item_and_prefers_the_latest_action() {
    let shared = || item(path("a", 0), path("slot", 0), None);
    let restore = |items| HistoryAction::Restore { items };
    let mut waiting = vec![
        restore(vec![shared()]),
        HistoryAction::Trash {
            items: vec![shared()],
        },
        restore(vec![shared(), shared()]),
    ];
    let before = value(&waiting);

    follow(
        &mut waiting,
        vec![plain("other", "slot")],
        vec![plain("a", "new")],
    );
    assert_eq!(value(&waiting), before);

    follow(
        &mut waiting,
        vec![plain("a", "slot"), plain("a", "ignored")],
        vec![plain("a", "new")],
    );
    let after = value(&waiting);
    assert_eq!(after[0], before[0]);
    assert_eq!(after[1], before[1]);
    assert_eq!(
        after[2]["Restore"]["items"][1],
        before[2]["Restore"]["items"][1]
    );
    let moved = trash_items(waiting.pop());
    assert_eq!(moved[0].trashed_path, path("new", 0));
}

#[test]
fn following_the_trash_sees_the_slots_it_has_already_moved() {
    let mut waiting = vec![HistoryAction::Restore {
        items: vec![plain("x", "one"), plain("y", "two")],
    }];
    follow(
        &mut waiting,
        vec![plain("x", "one"), plain("y", "two"), plain("z", "gone")],
        vec![plain("x", "two"), plain("y", "three"), plain("z", "four")],
    );
    let HistoryAction::Restore { items } = &waiting[0] else {
        panic!("the action keeps its kind");
    };
    assert_eq!(items[0].trashed_path, path("three", 0));
    assert_eq!(items[1].trashed_path, path("two", 0));
}

#[test]
fn following_the_trash_leaves_a_slot_that_now_holds_another_file() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("dest");
    fs::create_dir(&dest).unwrap();
    let paths = ["mine", "theirs"].map(|name| dir.path().join(name));
    for file in &paths {
        fs::write(file, "data").unwrap();
    }
    let report = operations::copy(&paths, &dest, &OpContext::default());
    let [mine, theirs] = report.copy_records().try_into().unwrap();
    let held = |record: &CopyRecord| item(path("a", 0), path("slot", 0), Some(record.clone()));
    let mut waiting = vec![
        HistoryAction::Restore {
            items: vec![held(&mine)],
        },
        HistoryAction::Restore {
            items: vec![held(&theirs)],
        },
    ];
    let theirs_before = value(&waiting[1]);

    follow(&mut waiting, vec![held(&mine)], vec![plain("a", "new")]);

    assert_eq!(value(&waiting[1]), theirs_before);
    let HistoryAction::Restore { items } = &waiting[0] else {
        panic!("the action keeps its kind");
    };
    assert_eq!(items[0].trashed_path, path("new", 0));
    assert!(items[0].receipt.is_none());
}

fn scrambled(i: usize) -> usize {
    (i * 7_919) % LARGE
}

#[test]
fn large_batches_match_a_search_of_every_receipt() {
    let items: Vec<_> = (0..LARGE)
        .map(|i| item(path("original", i), path("trashed", i), None))
        .collect();
    let mut report = OpReport::default();
    for i in (0..LARGE).map(scrambled) {
        if i % MISSING_EVERY == 0 {
            continue;
        }
        report.moved.push((path("trashed", i), path("original", i)));
        for mark in ["/first", "/second"] {
            report
                .receipts
                .push(record(path("trashed", i), path("original", i), mark));
            if i % REPEATS_EVERY != 0 {
                break;
            }
        }
    }
    let first = |target: &Path| report.receipts.iter().find(|r| r.destination == target);

    let action = HistoryAction::Trash {
        items: items.clone(),
    };
    let done = trash_items(action.reconciled(true, &report).0);
    assert_eq!(done.len(), report.moved.len());
    for done in &done {
        assert_eq!(value(&done.receipt), value(&first(&done.original_path)));
    }

    let old: Vec<_> = (0..LARGE)
        .map(|i| record(path("trashed", i), path("original", i), "/old"))
        .collect();
    let redone = copies(
        HistoryAction::Copy {
            copies: old.clone(),
        }
        .reconciled(false, &report)
        .0,
    );
    for (old, redone) in old.iter().zip(&redone) {
        let expected = first(&old.destination)
            .cloned()
            .unwrap_or_else(|| CopyRecord::unverified(old.source.clone(), old.destination.clone()));
        assert_eq!(value(redone), value(&expected));
    }

    let selected = restoring(path("trash/files", 0), 0);
    let selected: Vec<_> = (0..LARGE)
        .map(|i| {
            let mut next = selected.clone();
            next.target.path = path("trashed", i - usize::from(i % REPEATS_EVERY == 1));
            next.size = i as u64;
            next
        })
        .collect();
    let expected: Vec<_> = report
        .receipts
        .iter()
        .filter_map(|receipt| {
            selected
                .iter()
                .find(|item| item.target.path == receipt.source)
                .and_then(|item| trash::restored_item(item, receipt))
        })
        .collect();
    let task = Task::Restore { items: selected };
    assert_eq!(
        value(&trash_items(task.undoable(&report))),
        value(&expected)
    );
}

#[test]
fn large_trash_histories_are_followed_as_a_search_of_every_item_would() {
    let slot = |i: usize| path("slot", i - usize::from(i % REPEATS_EVERY == 1));
    let old: Vec<_> = (0..LARGE)
        .map(|i| {
            let i = i - usize::from(i % REPEATS_EVERY == 3);
            item(path("original", i), slot(i), None)
        })
        .collect();
    let new: Vec<_> = (0..LARGE)
        .map(scrambled)
        .map(|i| {
            let next = if i % MISSING_EVERY == 0 {
                slot(scrambled(i))
            } else {
                path("new", i)
            };
            item(path("original", i), next, None)
        })
        .collect();
    let part = |from: usize| -> Vec<TrashItem> {
        (from..LARGE)
            .step_by(2)
            .map(|i| item(path("held", i), slot(i), None))
            .collect()
    };
    let mut waiting = vec![
        HistoryAction::Restore { items: part(0) },
        HistoryAction::Restore { items: part(1) },
        HistoryAction::Restore { items: part(0) },
    ];
    let mut expected = waiting.clone();
    for new in &new {
        let Some(old) = old.iter().find(|o| o.original_path == new.original_path) else {
            continue;
        };
        let next = expected
            .iter_mut()
            .rev()
            .filter_map(|action| match action {
                HistoryAction::Restore { items } => Some(items),
                _ => None,
            })
            .flatten()
            .find(|item| item.trashed_path == old.trashed_path);
        if let Some(next) = next {
            next.trashed_path.clone_from(&new.trashed_path);
            next.info_path.clone_from(&new.info_path);
            next.receipt.clone_from(&new.receipt);
        }
    }

    follow(&mut waiting, old, new);

    assert_eq!(value(&waiting), value(&expected));
}
