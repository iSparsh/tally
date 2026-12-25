mod own_home;
mod record;

use std::fs;
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tally_core::archive::{ArchiveFormat, Compression};
use tally_core::journal::{self, Journal};
use tally_core::operations::{ConflictChoice, Drafts, HistoryAction, OpContext};
use tally_core::task::Task;
use tear_pbt::prelude::*;

const LARGE: usize = 20 * 1024 * 1024;
const SHOWN_FROM: u64 = 1024 * 1024;
const STEP: usize = 4096;
const RUNS: usize = 120;
const AGE: u64 = 60;
const PACKED: usize = 3 * 1024 * 1024;
const PACK_STOPS: [u64; 5] = [0, 1, 700_000, 2_000_000, 3_500_000];
const MANY: usize = 400;
const LOCKS_CLEAR: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Arbitrary)]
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

fn transfer(moving: bool, paths: Vec<PathBuf>, folder: &Path) -> Task {
    let dest = folder.to_owned();
    if moving {
        Task::Move { paths, dest }
    } else {
        Task::Copy { paths, dest }
    }
}

fn pausing_after(bytes: u64, task: &Task, records: &Path) -> OpContext {
    let ctx = OpContext {
        journal: Some(Journal::begin_in(records, task).unwrap()),
        ..Default::default()
    };
    let suspended = ctx.suspended.clone();
    suspended.store(bytes == 0, Ordering::Relaxed);
    OpContext {
        drafts: Drafts {
            shown_from: SHOWN_FROM,
            ..Default::default()
        },
        progress: Some(Arc::new(move |progress| {
            if progress.done_bytes >= bytes {
                suspended.store(true, Ordering::Relaxed);
            }
        })),
        ..ctx
    }
}

fn rewrite(records: &Path, change: impl Fn(&mut Vec<String>)) {
    for record in fs::read_dir(records).unwrap() {
        let path = record.unwrap().path();
        let mut lines = record::lines(&fs::read_to_string(&path).unwrap());
        change(&mut lines);
        fs::write(&path, record::checked(&lines)).unwrap();
    }
}

fn as_if_the_source_were_old(records: &Path) {
    rewrite(records, |lines| {
        let mut header: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        header["started"] = (header["started"].as_u64().unwrap() + AGE).into();
        lines[0] = header.to_string();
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
        .filter(|path| path.extension().is_some_and(|kind| kind == "part"))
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
            rewrite(records, |lines| {
                for line in lines {
                    *line = line.replace(&boot, "\"another\"");
                }
            });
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
            let there = tempfile::tempdir_in(own_home::other_drive()).unwrap();
            let private = tempfile::tempdir().unwrap();
            let records = private.path().join("records");
            let source = here.path().join("album");
            fs::create_dir_all(source.join("inner")).unwrap();
            fs::write(source.join("first"), pattern(1, 50_000)).unwrap();
            fs::write(source.join("inner/big"), pattern(2, LARGE)).unwrap();
            fs::write(source.join("last"), pattern(3, 9)).unwrap();
            fs::set_permissions(source.join("last"), fs::Permissions::from_mode(0o400)).unwrap();
            std::os::unix::fs::symlink("first", source.join("link")).unwrap();
            let task = transfer(moving, vec![source.clone()], there.path());
            let ctx = pausing_after(stop, &task, &records);
            let report = task.perform(&ctx);
            let journal = ctx.journal.unwrap();
            if report.suspended {
                assert!(!report.cancelled && report.failed.is_empty());
                assert!(source.join("inner/big").exists());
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
            assert!(record.waiting);
            record.tidy().unwrap();
            let (task, journal) = record.resume().unwrap();
            let ctx = OpContext {
                journal: Some(journal),
                conflict: Some(Arc::new(move |conflict| {
                    assert!(how.edits_source() && !conflict.top_level);
                    ConflictChoice::Replace
                })),
                ..Default::default()
            };
            let report = task.perform(&ctx);
            assert!(report.ok(), "{:?}", report.failed);
            ctx.journal.unwrap().finish();
            let mut found = contents(&there.path().join("album"));
            let swapped = there.path().join("album/inner/big.part/odd");
            if swapped.exists() {
                assert_eq!(how, Meddling::SwapPartial);
                fs::remove_dir_all(swapped.parent().unwrap()).unwrap();
                found = contents(&there.path().join("album"));
            }
            let removed = |path: &Path| path == Path::new("first");
            found.retain(|(path, ..)| how != Meddling::RemoveSource || !removed(path));
            let sizes = |tree: &[(PathBuf, u32, Vec<u8>)]| -> Vec<_> {
                tree.iter()
                    .map(|(path, mode, bytes)| (path.clone(), *mode, bytes.len()))
                    .collect()
            };
            assert_eq!(sizes(&found), sizes(&expected));
            assert!(found == expected);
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
    let there = tempfile::tempdir_in(own_home::other_drive()).unwrap();
    let private = tempfile::tempdir().unwrap();
    let records = private.path().join("records");
    let source = here.path().join("big");
    fs::write(&source, pattern(7, LARGE)).unwrap();
    let task = transfer(false, vec![source], there.path());
    let ctx = pausing_after(1, &task, &records);
    assert!(task.perform(&ctx).suspended);
    ctx.journal.unwrap().paused();
    as_if_the_source_were_old(&records);
    let staged = staged_file(there.path()).unwrap();
    let kept = staged.metadata().unwrap().len();
    assert!(kept > 0 && kept < LARGE as u64);
    let mut record = journal::unfinished_in(&records).remove(0);
    record.tidy().unwrap();
    let (task, journal) = record.resume().unwrap();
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
    assert!(task.perform(&ctx).ok());
    assert_eq!(first.load(Ordering::Relaxed), kept);
}

#[test]
fn undo_after_a_resume_covers_the_items_copied_before_it() {
    let here = tempfile::tempdir().unwrap();
    let there = tempfile::tempdir_in(own_home::other_drive()).unwrap();
    let private = tempfile::tempdir().unwrap();
    let records = private.path().join("records");
    let items: Vec<PathBuf> = (0..4)
        .map(|at| {
            let path = here.path().join(format!("item {at}"));
            fs::write(&path, pattern(at, LARGE / 4)).unwrap();
            path
        })
        .collect();
    let task = transfer(false, items, there.path());
    let ctx = pausing_after(LARGE as u64 / 2 + 1, &task, &records);
    assert!(task.perform(&ctx).suspended);
    ctx.journal.unwrap().paused();
    let record = journal::unfinished_in(&records).remove(0);
    assert!(record.left < 4);
    let (task, journal) = record.resume().unwrap();
    let ctx = OpContext {
        journal: Some(journal),
        ..Default::default()
    };
    let report = task.perform(&ctx);
    assert!(report.ok());
    assert_eq!(report.copied.len(), 4);
    let undo = HistoryAction::Copy {
        copies: report.copy_records(),
    };
    assert!(undo.reverse_with(&OpContext::default()).unwrap().ok());
    assert_eq!(fs::read_dir(there.path()).unwrap().count(), 0);
}

struct Album {
    here: tempfile::TempDir,
    records: PathBuf,
}

impl Album {
    fn new(links: bool) -> Self {
        let here = tempfile::tempdir().unwrap();
        let album = here.path().join("album");
        fs::create_dir_all(album.join("inner")).unwrap();
        fs::write(album.join("first"), pattern(1, 900_001)).unwrap();
        fs::write(album.join("inner/big"), pattern(2, PACKED)).unwrap();
        fs::write(album.join("last"), pattern(3, 9)).unwrap();
        fs::set_permissions(album.join("last"), fs::Permissions::from_mode(0o755)).unwrap();
        if links {
            std::os::unix::fs::symlink("first", album.join("link")).unwrap();
        }
        let records = here.path().join("records");
        Self { here, records }
    }

    fn source(&self) -> PathBuf {
        self.here.path().join("album")
    }

    fn pack(&self, format: ArchiveFormat, name: &str, password: Option<&str>) -> Task {
        Task::Compress {
            sources: vec![self.source()],
            dest: self.here.path().join(name),
            format,
            compression: Compression::Fast,
            password: password.map(Into::into),
        }
    }

    fn unpack(&self, name: &str, password: Option<&str>) -> Task {
        Task::Extract {
            archive: self.here.path().join(name),
            members: None,
            named: Vec::new(),
            dest: self.here.path().join("out"),
            password: password.map(Into::into),
        }
    }

    fn pause(&self, task: &Task, stop: u64) -> bool {
        let ctx = pausing_after(stop, task, &self.records);
        let report = task.perform(&ctx);
        let journal = ctx.journal.unwrap();
        if report.suspended {
            assert!(report.failed.is_empty(), "{:?}", report.failed);
            journal.paused();
            return true;
        }
        assert!(report.ok(), "{:?}", report.failed);
        journal.finish();
        false
    }

    fn carry_on(&self, secret: Option<&str>) -> u64 {
        let mut record = journal::unfinished_in(&self.records).remove(0);
        assert!(record.waiting);
        assert_eq!(record.locked, secret.is_some());
        record.tidy().unwrap();
        let (mut task, journal) = record.resume().unwrap();
        task.unlock(secret.map(Into::into));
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
        let report = task.perform(&ctx);
        assert!(report.ok(), "{:?}", report.failed);
        ctx.journal.unwrap().finish();
        assert_eq!(fs::read_dir(&self.records).unwrap().count(), 0);
        first.load(Ordering::Relaxed)
    }

    fn matches(&self, name: &str, password: Option<&str>) {
        let out = self.here.path().join("out");
        if !out.exists() {
            let task = self.unpack(name, password);
            let report = task.perform(&OpContext::default());
            assert!(report.ok(), "{name}: {:?}", report.failed);
        }
        let found = [out.join("album"), out.clone()]
            .into_iter()
            .find(|root| root.join("first").exists())
            .unwrap();
        assert!(contents(&found) == contents(&self.source()), "{name}");
        let hidden = staged_file(self.here.path());
        assert!(hidden.is_none(), "{name} left {hidden:?}");
    }
}

#[test]
fn a_paused_archive_ends_like_one_that_never_stopped() {
    let formats = [
        (ArchiveFormat::Tar, "a.tar", true),
        (ArchiveFormat::TarGz, "a.tar.gz", true),
        (ArchiveFormat::TarBz2, "a.tar.bz2", true),
        (ArchiveFormat::TarXz, "a.tar.xz", true),
        (ArchiveFormat::TarZst, "a.tar.zst", true),
        (ArchiveFormat::Zip, "a.zip", true),
        (ArchiveFormat::SevenZip, "a.7z", false),
    ];
    std::thread::scope(|scope| {
        for (format, name, keeps) in formats {
            scope.spawn(move || {
                let mut paused = 0;
                for stop in PACK_STOPS {
                    let album = Album::new(format != ArchiveFormat::SevenZip);
                    if album.pause(&album.pack(format, name, None), stop) {
                        paused += 1;
                        let first = album.carry_on(None);
                        assert!(
                            !keeps || stop < 900_001 || first >= 900_001,
                            "{name}: {first}"
                        );
                    }
                    album.matches(name, None);
                }
                assert!(paused > 0, "{name} never paused");
            });
        }
    });
}

#[test]
fn an_archive_paused_twice_keeps_both_parts() {
    for (format, name) in [
        (ArchiveFormat::TarGz, "a.tar.gz"),
        (ArchiveFormat::Zip, "a.zip"),
    ] {
        let album = Album::new(format != ArchiveFormat::SevenZip);
        assert!(album.pause(&album.pack(format, name, None), 1));
        let mut record = journal::unfinished_in(&album.records).remove(0);
        record.tidy().unwrap();
        let (task, journal) = record.resume().unwrap();
        let ctx = OpContext {
            journal: Some(journal),
            ..Default::default()
        };
        let suspended = ctx.suspended.clone();
        let ctx = OpContext {
            progress: Some(Arc::new(move |progress| {
                suspended.fetch_or(progress.done_bytes > 2_000_000, Ordering::Relaxed);
            })),
            ..ctx
        };
        assert!(task.perform(&ctx).suspended);
        ctx.journal.unwrap().paused();
        album.carry_on(None);
        album.matches(name, None);
    }
}

#[test]
fn a_changed_folder_is_packed_again_from_the_start() {
    let album = Album::new(true);
    let task = album.pack(ArchiveFormat::TarGz, "a.tar.gz", None);
    assert!(album.pause(&task, 2_000_000));
    fs::write(album.source().join("early"), "early").unwrap();
    fs::write(album.source().join("inner/big"), pattern(9, PACKED)).unwrap();
    album.carry_on(None);
    album.matches("a.tar.gz", None);
}

#[test]
fn a_paused_extraction_ends_like_one_that_never_stopped() {
    let formats = [
        (ArchiveFormat::TarGz, "a.tar.gz"),
        (ArchiveFormat::Zip, "a.zip"),
        (ArchiveFormat::SevenZip, "a.7z"),
    ];
    for (format, name) in formats {
        let mut paused = 0;
        for stop in PACK_STOPS {
            let album = Album::new(format != ArchiveFormat::SevenZip);
            let packed = album
                .pack(format, name, None)
                .perform(&OpContext::default());
            assert!(packed.ok(), "{:?}", packed.failed);
            if album.pause(&album.unpack(name, None), stop) {
                paused += 1;
                album.carry_on(None);
            }
            album.matches(name, None);
        }
        assert!(paused > 0, "{name} never paused");
    }
}

#[test]
fn a_paused_extraction_of_many_files_keeps_the_ones_already_out() {
    let album = Album::new(true);
    for at in 0..MANY {
        fs::write(
            album.source().join(format!("n{at}")),
            pattern(at as u8, 9_000),
        )
        .unwrap();
    }
    let packed = album
        .pack(ArchiveFormat::TarGz, "a.tar.gz", None)
        .perform(&OpContext::default());
    assert!(packed.ok());
    assert!(album.pause(&album.unpack("a.tar.gz", None), 5_000_000));
    album.carry_on(None);
    album.matches("a.tar.gz", None);
}

#[test]
fn a_locked_archive_never_writes_its_password_down() {
    const SECRET: &str = "correct horse";
    let album = Album::new(false);
    assert!(album.pause(
        &album.pack(ArchiveFormat::SevenZip, "a.7z", Some(SECRET)),
        0
    ));
    let record = fs::read_dir(&album.records).unwrap().next().unwrap();
    let text = fs::read_to_string(record.unwrap().path()).unwrap();
    assert!(!text.contains(SECRET));
    album.carry_on(Some(SECRET));
    album.matches("a.7z", Some(SECRET));
}

#[test]
fn queued_jobs_come_back_in_the_order_they_were_asked_for() {
    let private = tempfile::tempdir().unwrap();
    let names: Vec<String> = (0..12).map(|at| format!("folder {at}")).collect();
    for name in &names {
        let task = Task::CreateDir {
            parent: private.path().into(),
            name: name.clone(),
        };
        let journal = Journal::begin_in(&private.path().join("records"), &task).unwrap();
        journal.queued().unwrap();
    }
    let asked = std::time::Instant::now();
    let found = loop {
        let found = journal::unfinished_in(&private.path().join("records"));
        if found.len() == names.len() || asked.elapsed() > LOCKS_CLEAR {
            break found;
        }
        std::thread::yield_now();
    };
    let order: Vec<String> = found
        .iter()
        .map(|record| match &record.task {
            Task::CreateDir { name, .. } => name.clone(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(order, names);
    assert!(
        found
            .iter()
            .all(|record| record.waiting && !record.finished())
    );
}

#[test]
fn dismissing_a_job_removes_its_part_and_keeps_what_finished() {
    for finished in [true, false] {
        let here = tempfile::tempdir().unwrap();
        let there = tempfile::tempdir_in(own_home::other_drive()).unwrap();
        let private = tempfile::tempdir().unwrap();
        let records = private.path().join("records");
        let album = here.path().join("album");
        fs::create_dir_all(album.join("inner")).unwrap();
        fs::write(album.join("inner/big"), pattern(2, LARGE)).unwrap();
        let small = here.path().join("small");
        fs::write(&small, pattern(1, 9)).unwrap();
        let mut paths = vec![album.clone()];
        if finished {
            paths.insert(0, small);
        }
        let task = transfer(false, paths, there.path());
        let ctx = pausing_after(STEP as u64, &task, &records);
        assert!(task.perform(&ctx).suspended);
        ctx.journal.unwrap().paused();
        assert!(staged_file(there.path()).is_some());
        journal::unfinished_in(&records)
            .remove(0)
            .dismiss()
            .unwrap();
        let kept: Vec<_> = contents(there.path())
            .into_iter()
            .map(|(path, ..)| path)
            .collect();
        let expected: Vec<PathBuf> = finished.then(|| "small".into()).into_iter().collect();
        assert_eq!(kept, expected);
        assert_eq!(fs::read_dir(&records).unwrap().count(), 0);
    }
}
