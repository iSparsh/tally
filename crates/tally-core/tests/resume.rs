use std::fs;
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tally_core::journal::{self, Journal, Kind, Plan};
use tally_core::operations::{self, HistoryAction, OpContext, OpReport};
use tear_pbt::prelude::*;

const OTHER_DRIVE: &str = "/dev/shm";
const LARGE: usize = 20 * 1024 * 1024;
const STEP: usize = 4096;
const RUNS: usize = 120;
const AGE: u64 = 60;

#[derive(Clone, Copy, Debug, Arbitrary)]
enum Meddling {
    Nothing,
    Reboot,
    Truncate(u16),
    Corrupt(u16),
    EditSource(u16),
    ShrinkSource,
    RemoveSource,
    AddSource,
    SwapPartial,
}

impl Meddling {
    fn edits_source(self) -> bool {
        matches!(
            self,
            Self::EditSource(_) | Self::ShrinkSource | Self::RemoveSource | Self::AddSource
        )
    }
}

fn pattern(seed: u8, length: usize) -> Vec<u8> {
    let mut bytes = vec![seed; length];
    for (at, chunk) in bytes.chunks_mut(STEP).enumerate() {
        let mark = (at as u64 + 1).to_le_bytes();
        let size = chunk.len().min(mark.len());
        chunk[..size].copy_from_slice(&mark[..size]);
    }
    bytes
}

fn contents(root: &Path) -> Vec<(PathBuf, u32, Vec<u8>)> {
    let mut found: Vec<_> = walkdir::WalkDir::new(root)
        .min_depth(1)
        .into_iter()
        .map(|entry| {
            let entry = entry.unwrap();
            let bytes = if entry.file_type().is_file() {
                fs::read(entry.path()).unwrap()
            } else {
                Vec::new()
            };
            let mode = entry.metadata().unwrap().permissions().mode();
            (
                entry.path().strip_prefix(root).unwrap().to_owned(),
                mode,
                bytes,
            )
        })
        .collect();
    found.sort();
    found
}

fn run(kind: Kind, plan: &Plan, ctx: &OpContext) -> OpReport {
    let folder = plan.destination.as_ref().unwrap();
    match kind {
        Kind::Move => operations::move_paths(&plan.items, folder, ctx),
        _ => operations::copy(&plan.items, folder, ctx),
    }
}

fn pausing_after(bytes: u64, plan: &Plan, records: &Path) -> OpContext {
    let ctx = OpContext {
        journal: Some(Journal::begin_in(records, plan).unwrap()),
        ..Default::default()
    };
    let suspended = ctx.suspended.clone();
    OpContext {
        progress: Some(Arc::new(move |progress| {
            if progress.done_bytes >= bytes {
                suspended.store(true, Ordering::Relaxed);
            }
        })),
        ..ctx
    }
}

fn rewrite(records: &Path, change: impl Fn(String) -> String) {
    for record in fs::read_dir(records).unwrap() {
        let path = record.unwrap().path();
        let text = fs::read_to_string(&path).unwrap();
        fs::write(&path, change(text)).unwrap();
    }
}

fn as_if_the_source_were_old(records: &Path) {
    rewrite(records, |text| {
        let (header, steps) = text.split_once('\n').unwrap();
        let mut header: serde_json::Value = serde_json::from_str(header).unwrap();
        header["started"] = (header["started"].as_u64().unwrap() + AGE).into();
        format!("{header}\n{steps}")
    });
}

fn opened(staged: &Path) -> fs::File {
    fs::set_permissions(staged, fs::Permissions::from_mode(0o600)).unwrap();
    fs::File::options().write(true).open(staged).unwrap()
}

fn staged_file(folder: &Path) -> Option<PathBuf> {
    walkdir::WalkDir::new(folder)
        .into_iter()
        .flatten()
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| entry.into_path())
        .filter(|path| path.to_string_lossy().contains("/.tally"))
        .max_by_key(|path| path.metadata().map_or(0, |meta| meta.len()))
}

fn meddle(how: Meddling, source: &Path, folder: &Path, records: &Path) {
    let big = source.join("inner/big");
    let staged = staged_file(folder);
    let place = |amount: u16, length: u64| length * u64::from(amount) / (u64::from(u16::MAX) + 1);
    match how {
        Meddling::Nothing => (),
        Meddling::Reboot => {
            let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
            let boot = serde_json::to_string(&boot).unwrap();
            rewrite(records, |text| text.replace(&boot, "\"another\""));
        }
        Meddling::Truncate(amount) => {
            if let Some(staged) = staged {
                let file = opened(&staged);
                let length = file.metadata().unwrap().len();
                file.set_len(place(amount, length)).unwrap();
            }
        }
        Meddling::Corrupt(amount) => {
            meddle(Meddling::Reboot, source, folder, records);
            if let Some(staged) = staged {
                let file = opened(&staged);
                let length = file.metadata().unwrap().len();
                file.write_all_at(b"damage", place(amount, length)).unwrap();
            }
        }
        Meddling::EditSource(amount) => {
            let file = fs::File::options().write(true).open(&big).unwrap();
            file.write_all_at(b"edited", place(amount, LARGE as u64))
                .unwrap();
        }
        Meddling::ShrinkSource => fs::write(&big, "short now").unwrap(),
        Meddling::RemoveSource => fs::remove_file(source.join("first")).unwrap(),
        Meddling::AddSource => fs::write(source.join("late"), "late").unwrap(),
        Meddling::SwapPartial => {
            if let Some(staged) = staged {
                fs::remove_file(&staged).unwrap();
                fs::create_dir(&staged).unwrap();
                fs::write(staged.join("odd"), "odd").unwrap();
            }
        }
    }
}

#[test]
fn a_paused_transfer_ends_like_one_that_never_stopped() {
    let stops = gens::usize_range(0..=LARGE + 100_000);
    property(
        (bool::arbitrary(), stops, Meddling::arbitrary()),
        |_, (moving, stop, how)| {
            let stop = stop as u64;
            let here = tempfile::tempdir().unwrap();
            let there = tempfile::tempdir_in(OTHER_DRIVE).unwrap();
            let private = tempfile::tempdir().unwrap();
            let records = private.path().join("records");
            let source = here.path().join("album");
            fs::create_dir_all(source.join("inner")).unwrap();
            fs::write(source.join("first"), pattern(1, 50_000)).unwrap();
            fs::write(source.join("inner/big"), pattern(2, LARGE)).unwrap();
            fs::write(source.join("last"), pattern(3, 9)).unwrap();
            fs::set_permissions(source.join("last"), fs::Permissions::from_mode(0o400)).unwrap();
            std::os::unix::fs::symlink("first", source.join("link")).unwrap();
            let kind = if moving { Kind::Move } else { Kind::Copy };
            let plan = Plan {
                kind,
                items: vec![source.clone()],
                destination: Some(there.path().to_owned()),
            };
            let ctx = pausing_after(stop, &plan, &records);
            let report = run(kind, &plan, &ctx);
            let journal = ctx.journal.unwrap();
            if report.suspended {
                assert!(!report.cancelled && report.failed.is_empty());
                assert!(source.join("inner/big").exists());
                assert!(!there.path().join("album").exists());
                journal.paused();
            } else {
                assert!(report.ok(), "{:?}", report.failed);
                journal.finish();
                return;
            }
            if !how.edits_source() {
                as_if_the_source_were_old(&records);
            }
            meddle(how, &source, there.path(), &records);
            let expected = contents(&source);
            let mut found = journal::unfinished_in(&records);
            assert_eq!(found.len(), 1);
            let mut record = found.remove(0);
            assert!(record.paused);
            record.tidy().unwrap();
            let (plan, journal) = record.resume().unwrap();
            let ctx = OpContext {
                journal: Some(journal),
                ..Default::default()
            };
            let report = run(kind, &plan, &ctx);
            assert!(report.ok(), "{:?}", report.failed);
            ctx.journal.unwrap().finish();
            assert!(contents(&there.path().join("album")) == expected);
            assert_eq!(source.exists(), !moving);
            assert_eq!(fs::read_dir(there.path()).unwrap().count(), 1);
            assert_eq!(fs::read_dir(&records).unwrap().count(), 0);
        },
    )
    .runs(RUNS)
    .check();
}

#[test]
fn resuming_does_not_write_the_finished_part_again() {
    let here = tempfile::tempdir().unwrap();
    let there = tempfile::tempdir_in(OTHER_DRIVE).unwrap();
    let private = tempfile::tempdir().unwrap();
    let records = private.path().join("records");
    let source = here.path().join("big");
    fs::write(&source, pattern(7, LARGE)).unwrap();
    let plan = Plan {
        kind: Kind::Copy,
        items: vec![source],
        destination: Some(there.path().to_owned()),
    };
    let ctx = pausing_after(1, &plan, &records);
    assert!(run(Kind::Copy, &plan, &ctx).suspended);
    ctx.journal.unwrap().paused();
    as_if_the_source_were_old(&records);
    let staged = staged_file(there.path()).unwrap();
    let kept = staged.metadata().unwrap().len();
    assert!(kept > 0 && kept < LARGE as u64);
    let mut record = journal::unfinished_in(&records).remove(0);
    record.tidy().unwrap();
    let (plan, journal) = record.resume().unwrap();
    let first = Arc::new(AtomicU64::new(u64::MAX));
    let ctx = OpContext {
        journal: Some(journal),
        progress: Some(Arc::new({
            let first = first.clone();
            move |progress| {
                first.fetch_min(progress.done_bytes, Ordering::Relaxed);
            }
        })),
        ..Default::default()
    };
    assert!(run(Kind::Copy, &plan, &ctx).ok());
    assert_eq!(first.load(Ordering::Relaxed), kept);
}

#[test]
fn undo_after_a_resume_covers_the_items_copied_before_it() {
    let here = tempfile::tempdir().unwrap();
    let there = tempfile::tempdir_in(OTHER_DRIVE).unwrap();
    let private = tempfile::tempdir().unwrap();
    let records = private.path().join("records");
    let items: Vec<PathBuf> = (0..4)
        .map(|at| {
            let path = here.path().join(format!("item {at}"));
            fs::write(&path, pattern(at, LARGE / 4)).unwrap();
            path
        })
        .collect();
    let plan = Plan {
        kind: Kind::Copy,
        items,
        destination: Some(there.path().to_owned()),
    };
    let ctx = pausing_after(LARGE as u64 / 2 + 1, &plan, &records);
    assert!(run(Kind::Copy, &plan, &ctx).suspended);
    ctx.journal.unwrap().paused();
    let (plan, journal) = journal::unfinished_in(&records).remove(0).resume().unwrap();
    assert!(plan.items.len() < 4);
    let ctx = OpContext {
        journal: Some(journal),
        ..Default::default()
    };
    let report = run(Kind::Copy, &plan, &ctx);
    assert!(report.ok());
    assert_eq!(report.copied.len(), 4);
    let undo = HistoryAction::Copy {
        copies: report.copy_records(),
    };
    assert!(undo.reverse_with(&OpContext::default()).unwrap().ok());
    assert_eq!(fs::read_dir(there.path()).unwrap().count(), 0);
}
