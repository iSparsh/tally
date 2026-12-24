use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};

use rustix::fs::{FlockOperation, flock};
use tally_core::journal::Journal;
use tally_core::operations::OpContext;
use tally_core::task::Task;

const SCRIPT: &str = include_str!("../src/leftovers.sh");
const LARGE: usize = 8 * 1024 * 1024;
const DAY: u64 = 24 * 60 * 60;
const MINUTES: &str = "43200";
const NAME: &str = "tally-leftovers";
const DEST: &str = "to 100% \"ünï\"";

struct Home {
    root: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        let home = Self {
            root: tempfile::tempdir().unwrap(),
        };
        for folder in ["state/unfinished", "units", "bin", "from/album", DEST] {
            fs::create_dir_all(home.at(folder)).unwrap();
        }
        fs::write(home.at("state/leftovers.sh"), SCRIPT).unwrap();
        for kind in ["timer", "service"] {
            fs::write(home.at("units").join(format!("{NAME}.{kind}")), "").unwrap();
        }
        let systemctl = home.at("bin/systemctl");
        let log = home.at("calls").display().to_string();
        fs::write(&systemctl, format!("#!/bin/sh\necho \"$*\" >> '{log}'\n")).unwrap();
        fs::set_permissions(&systemctl, fs::Permissions::from_mode(0o755)).unwrap();
        home
    }

    fn at(&self, path: &str) -> PathBuf {
        self.root.path().join(path)
    }

    fn dest(&self) -> PathBuf {
        self.at(DEST)
    }

    fn abandon(&self, days: u64) -> (PathBuf, PathBuf) {
        let locked = self.at("from/album/locked");
        fs::create_dir_all(&locked).unwrap();
        fs::write(locked.join("inside"), "inside").unwrap();
        fs::write(self.at("from/album/big"), vec![7; LARGE]).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        let task = Task::Copy {
            paths: vec![self.at("from/album")],
            dest: self.dest(),
        };
        let journal = Journal::begin_in(&self.at("state/unfinished"), &task).unwrap();
        let ctx = OpContext {
            journal: Some(journal),
            ..Default::default()
        };
        let suspended = ctx.suspended.clone();
        let ctx = OpContext {
            progress: Some(Arc::new(move |progress| {
                suspended.fetch_or(progress.done_bytes > 0, Ordering::Relaxed);
            })),
            ..ctx
        };
        assert!(task.perform(&ctx).suspended);
        ctx.journal.unwrap().paused();
        let mut records = fs::read_dir(self.at("state/unfinished")).unwrap();
        let record = records.next().unwrap().unwrap().path();
        age(&record, days);
        let stage = hidden(&self.dest()).remove(0);
        (record, stage)
    }

    fn clean(&self) {
        let path = std::env::var("PATH").unwrap();
        let status = Command::new("bash")
            .arg(self.at("state/leftovers.sh"))
            .args([MINUTES, NAME])
            .arg(self.at("units"))
            .env("PATH", format!("{}:{path}", self.at("bin").display()))
            .status()
            .unwrap();
        assert!(status.success());
    }

    fn standing(&self) -> bool {
        self.at("units").join(format!("{NAME}.timer")).exists()
    }
}

fn age(record: &Path, days: u64) {
    let old = SystemTime::now() - Duration::from_secs(days * DAY);
    let file = fs::File::options().write(true).open(record).unwrap();
    file.set_modified(old).unwrap();
}

fn hidden(folder: &Path) -> Vec<PathBuf> {
    fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.file_name().unwrap().as_encoded_bytes()[0] == b'.')
        .collect()
}

#[test]
fn an_abandoned_copy_is_cleared_and_the_cleaner_removes_itself() {
    let home = Home::new();
    home.abandon(31);
    fs::write(home.dest().join("mine"), "mine").unwrap();
    home.clean();
    assert!(hidden(&home.dest()).is_empty());
    assert!(home.dest().join("mine").exists());
    assert!(home.at("from/album/big").exists());
    assert!(!home.at("state").exists());
    assert!(!home.standing());
    let calls = fs::read_to_string(home.at("calls")).unwrap();
    assert!(calls.contains("disable --now tally-leftovers.timer"));
}

#[test]
fn a_recent_job_is_left_to_continue() {
    let home = Home::new();
    let (record, stage) = home.abandon(29);
    home.clean();
    assert!(stage.exists() && record.exists() && home.standing());
}

#[test]
fn a_job_open_in_a_window_is_left_alone() {
    let home = Home::new();
    let (record, stage) = home.abandon(31);
    let held = fs::File::open(&record).unwrap();
    flock(&held, FlockOperation::LockExclusive).unwrap();
    home.clean();
    assert!(stage.exists() && record.exists() && home.standing());
}

#[test]
fn a_folder_holding_a_replaced_original_is_never_deleted() {
    let home = Home::new();
    let (record, stage) = home.abandon(31);
    fs::write(stage.join("replaced"), "album").unwrap();
    home.clean();
    assert!(stage.exists() && record.exists() && home.standing());
}

#[test]
fn a_drive_that_is_away_is_cleared_once_it_is_back() {
    let home = Home::new();
    let (record, stage) = home.abandon(31);
    let away = home.at("away");
    fs::rename(home.dest(), &away).unwrap();
    home.clean();
    assert!(record.exists() && home.standing());
    fs::rename(&away, home.dest()).unwrap();
    home.clean();
    assert!(!stage.exists() && !home.standing());
}

#[test]
fn a_damaged_record_never_deletes_a_folder_tally_did_not_make() {
    let home = Home::new();
    let (record, stage) = home.abandon(31);
    let text = fs::read_to_string(&record).unwrap();
    let victim = home.at("from/album");
    let changed: String = text
        .lines()
        .map(|line| {
            if line.starts_with("{\"Stage\"") {
                format!("{{\"Stage\":\"file://{}\"}}\n", victim.display())
            } else {
                format!("{line}\n")
            }
        })
        .collect();
    assert_ne!(text, changed);
    fs::write(&record, changed).unwrap();
    age(&record, 31);
    home.clean();
    assert!(victim.join("big").exists() && stage.exists());
}
