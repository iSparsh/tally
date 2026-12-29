use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{FlockOperation, flock};
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use serde::{Deserialize, Serialize};

use crate::archive::Saved;
use crate::location::{file_uri, uri_to_path};
use crate::operations::draft::PART_SUFFIX;
use crate::operations::{CopyRecord, OpReport, is_remote, written};
use crate::safe_fs::{create_new_private, ensure_real_dir, random_token, read_prefix, rename_new};
use crate::task::Task;

pub const STAGE_PREFIX: &str = ".tally";
const STAGED_ITEM: &str = "item";
const REPLACED_NAME: &str = "replaced";
const FOLDER: &str = "unfinished";
const EXTENSION: &str = "jsonl";
const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";
const EMPTY_KEPT: Duration = Duration::from_secs(24 * 60 * 60);
const VERSION: u32 = 4;
const CHECKED: u32 = 4;
const CHECK_MARK: char = '\t';
const STARTS_NOTED: u32 = 2;
const SAVED_AS: &str = "index";
const LINE_PREFIX: &str = "tally-task-";
const MOUNT_ID: u32 = 0x4000;
const HAND_OVER_LIMIT: Duration = Duration::from_secs(8);
const KILL_LIMIT: Duration = Duration::from_secs(2);
const RECORD_LIMIT: usize = 128 << 20;
const RECORD_KEPT: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Copy,
    Move,
    Trash,
    Restore,
    Extract,
    Compress,
    Delete,
    Create,
    Rename,
    Chmod,
    Chown,
    History,
    Undo,
    Redo,
}

#[derive(Serialize, Deserialize)]
struct Header {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    task: Option<Task>,
    #[serde(default)]
    locked: bool,
    #[serde(default)]
    order: u64,
    #[serde(default, skip_serializing)]
    kind: Option<Kind>,
    #[serde(default, skip_serializing)]
    items: Vec<String>,
    #[serde(default, skip_serializing)]
    destination: Option<String>,
    boot: String,
    started: u64,
}

impl Header {
    fn task(&self) -> Option<Task> {
        if self.task.is_some() {
            return self.task.clone();
        }
        let paths = self.items.iter().map(|item| decode(item)).collect();
        let dest = self.destination.as_deref().map(decode);
        match (self.kind?, dest) {
            (Kind::Copy, Some(dest)) => Some(Task::Copy { paths, dest }),
            (Kind::Move, Some(dest)) => Some(Task::Move { paths, dest }),
            (Kind::Trash, _) => Some(Task::Trash { paths }),
            _ => None,
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Step {
    Begun,
    Queued,
    Started,
    Stage(String),
    Parked(String, String),
    Bound(String, Vec<(String, String)>),
    Unbound(String),
    Kept(String),
    Done(String),
    Part {
        item: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        change: Option<(Option<String>, String)>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        whole: bool,
        report: Box<OpReport>,
    },
    Making(String, String),
    Unmade(String),
    Partial {
        path: String,
        source: String,
        claim: Claim,
        mount: Option<u64>,
    },
    Filling {
        source: String,
        target: String,
        replaces: bool,
        mount: Option<u64>,
    },
    Reached(usize),
    Packed(String, Box<Saved>),
    Holds {
        stage: String,
        source: String,
        mount: Option<u64>,
    },
    Copied(Box<CopyRecord>),
    Landing(String, Landing),
    Moved(String, String),
    MovedCheck(String, String, Box<CopyRecord>),
    Paused,
    Detached(i32),
    Attached,
    Left,
    Resumed(String),
    Flushed,
    Lost,
    Closed,
}

struct Part {
    item: PathBuf,
    change: Option<(Option<PathBuf>, PathBuf)>,
    whole: bool,
    report: OpReport,
    settled: bool,
}

impl Part {
    fn stands(&self) -> bool {
        match &self.change {
            None => self.settled,
            Some((from, to)) => {
                let trashed = self.report.trashed.first();
                if !there(to) {
                    return from.as_ref().is_some_and(|from| {
                        there(from)
                            && trashed.is_some_and(|item| {
                                item.receipt
                                    .as_ref()
                                    .is_some_and(|record| !record.source_matches(from))
                            })
                    });
                }
                if from.as_ref().is_none_or(|from| !there(from)) {
                    return true;
                }
                if let Some(item) = trashed
                    && item.trashed_path == *to
                {
                    if item
                        .receipt
                        .as_ref()
                        .is_some_and(|record| record.matches_at(to))
                    {
                        return true;
                    }
                    if let Some(from) = from
                        && there(from)
                        && item
                            .receipt
                            .as_ref()
                            .is_some_and(|record| !record.source_matches(from))
                    {
                        return true;
                    }
                }
                self.report
                    .receipts
                    .iter()
                    .any(|record| record.destination == *to && record.matches_at(to))
            }
        }
    }
}

fn within(path: &Path) -> impl Iterator<Item = &Path> {
    path.ancestors().chain([Path::new("")])
}

fn there(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

pub(crate) fn encode(path: &Path) -> String {
    if path.is_absolute() {
        file_uri(path)
    } else {
        path.to_string_lossy().into_owned()
    }
}

pub(crate) fn decode(text: &str) -> PathBuf {
    uri_to_path(text).unwrap_or_else(|| PathBuf::from(text))
}

pub(crate) fn boot_id() -> String {
    fs::read_to_string(BOOT_ID).unwrap_or_default()
}

fn mount_of(path: &Path) -> Option<u64> {
    use rustix::fs::{AtFlags, CWD, StatxFlags, statx};
    let wanted = StatxFlags::from_bits_retain(MOUNT_ID);
    let stat = statx(CWD, path, AtFlags::SYMLINK_NOFOLLOW, wanted).ok()?;
    (stat.stx_mask & MOUNT_ID != 0).then_some(stat.stx_mnt_id)
}

fn now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

pub fn folder() -> PathBuf {
    crate::config::state_dir().join(FOLDER)
}

#[derive(Debug)]
pub struct Journal {
    path: PathBuf,
    file: Mutex<File>,
    check: Mutex<Option<u32>>,
    open: Mutex<Leftovers>,
    earlier: Mutex<Earlier>,
    before: Before,
}

#[derive(Clone, Debug, Default)]
pub struct Before {
    pub started: bool,
    pub done: HashSet<PathBuf>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Trust {
    #[default]
    Compare,
    Before(u64),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Landing {
    #[serde(with = "written")]
    pub target: PathBuf,
    pub inode: u64,
    pub replaces: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Claim {
    Empty,
    Inode(u64),
    Name,
}

#[derive(Clone, Debug)]
pub(crate) struct Filling {
    pub target: PathBuf,
    pub replaces: bool,
    pub trust: Trust,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Earlier {
    pub noted: Option<SystemTime>,
    pub landings: HashMap<PathBuf, Landing>,
    pub filling: HashMap<PathBuf, Filling>,
    partials: HashMap<PathBuf, (PathBuf, Trust)>,
    pub copied: Vec<CopyRecord>,
    pub moved: Vec<(PathBuf, PathBuf)>,
    pub parts: Vec<(PathBuf, OpReport)>,
    pub making: HashMap<PathBuf, PathBuf>,
    pub bound: HashSet<PathBuf>,
    pub reached: usize,
    pub packed: Option<(PathBuf, Saved)>,
    pub unpacked: Option<PathBuf>,
}

#[derive(Debug, Default)]
struct Leftovers {
    stages: BTreeSet<PathBuf>,
    parts: BTreeMap<PathBuf, Vec<Claim>>,
    parked: BTreeMap<PathBuf, PathBuf>,
}

impl Journal {
    pub fn begin(task: &Task) -> Result<Self> {
        Self::begin_in(&folder(), task)
    }

    pub fn begin_in(folder: &Path, task: &Task) -> Result<Self> {
        ensure_real_dir(folder)?;
        let path = folder.join(format!("{}.{EXTENSION}", random_token()));
        let file = create_new_private(&path)?;
        flock(&file, FlockOperation::LockExclusive)?;
        let journal = Self {
            path,
            file: Mutex::new(file),
            check: Mutex::default(),
            open: Mutex::default(),
            earlier: Mutex::default(),
            before: Before::default(),
        };
        let now = now();
        let header = Header {
            version: VERSION,
            task: Some(task.clone()),
            locked: task.password().is_some(),
            order: now.as_nanos() as u64,
            kind: None,
            items: Vec::new(),
            destination: None,
            boot: boot_id(),
            started: now.as_secs(),
        };
        journal.open_with(&header)?;
        Ok(journal)
    }

    fn open_with(&self, header: &Header) -> io::Result<()> {
        let mut text = serde_json::to_string(header)?;
        let (line, check) = checked_line(checked(0, &text), &Step::Begun)?;
        text = format!("{text}\n{line}");
        self.file
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write_all(text.as_bytes())?;
        *self.check.lock().unwrap_or_else(PoisonError::into_inner) = Some(check);
        Ok(())
    }

    fn write(&self, step: &Step) -> io::Result<()> {
        let mut check = self.check.lock().unwrap_or_else(PoisonError::into_inner);
        let (line, next) = match *check {
            Some(before) => {
                let (line, next) = checked_line(before, step)?;
                (line, Some(next))
            }
            None => (serde_json::to_string(step)? + "\n", None),
        };
        self.file
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write_all(line.as_bytes())?;
        *check = next;
        Ok(())
    }

    pub fn queued(&self) -> io::Result<()> {
        self.write(&Step::Queued)
    }

    pub(crate) fn start(&self) -> Before {
        let _ = self.write(&Step::Started);
        self.before.clone()
    }

    pub(crate) fn resumed(&self) -> bool {
        self.before.started
    }

    pub(crate) fn finished(&self, item: &Path) -> bool {
        self.before.done.contains(item)
    }

    pub(crate) fn part(
        &self,
        item: &Path,
        change: Option<(Option<&Path>, &Path)>,
        report: &OpReport,
    ) -> io::Result<()> {
        self.write(&Step::Part {
            item: encode(item),
            change: change.map(|(from, to)| (from.map(encode), encode(to))),
            whole: false,
            report: Box::new(report.clone()),
        })
    }

    pub(crate) fn whole(&self, item: &Path, report: &OpReport) -> io::Result<()> {
        self.write(&Step::Part {
            item: encode(item),
            change: None,
            whole: true,
            report: Box::new(report.clone()),
        })
    }

    pub(crate) fn making(&self, source: &Path, target: &Path) -> io::Result<()> {
        self.write(&Step::Making(encode(source), encode(target)))
    }

    pub(crate) fn unmade(&self, source: &Path) -> io::Result<()> {
        self.write(&Step::Unmade(encode(source)))
    }

    pub(crate) fn reached(&self, entries: usize) -> io::Result<()> {
        self.write(&Step::Reached(entries))
    }

    pub(crate) fn partial(&self, path: &Path, source: &Path, claim: Claim) -> io::Result<()> {
        self.write(&Step::Partial {
            path: encode(path),
            source: encode(source),
            claim,
            mount: parent_mount(path),
        })?;
        self.open()
            .parts
            .entry(path.to_owned())
            .or_default()
            .push(claim);
        Ok(())
    }

    pub(crate) fn settled(&self, path: &Path) -> io::Result<()> {
        self.open().parts.remove(path);
        self.write(&Step::Kept(encode(path)))
    }

    pub(crate) fn filling(&self, source: &Path, target: &Path, replaces: bool) -> io::Result<()> {
        self.write(&Step::Filling {
            source: encode(source),
            target: encode(target),
            replaces,
            mount: parent_mount(target),
        })
    }

    pub fn begun(&self, folders: Vec<(PathBuf, PathBuf)>) -> io::Result<()> {
        for (source, target) in folders {
            self.filling(&source, &target, false)?;
            let filling = Filling {
                target,
                replaces: false,
                trust: Trust::Compare,
            };
            let mut earlier = self.earlier.lock().unwrap_or_else(PoisonError::into_inner);
            earlier.filling.insert(source, filling);
        }
        Ok(())
    }

    pub(crate) fn aside(&self) -> PathBuf {
        aside(&self.path)
    }

    pub(crate) fn packed(&self, stage: &Path, saved: &Saved) -> io::Result<()> {
        self.write(&Step::Packed(encode(stage), Box::new(saved.clone())))
    }

    pub(crate) fn saved(&self) -> Option<(PathBuf, Saved)> {
        self.earlier().packed
    }

    pub(crate) fn bound(&self, item: &Path, landings: &[(PathBuf, PathBuf)]) -> io::Result<()> {
        let written = landings
            .iter()
            .map(|(target, parked)| (encode(target), encode(parked)))
            .collect();
        self.write(&Step::Bound(encode(item), written))?;
        let mut open = self.open();
        for (target, parked) in landings {
            open.parked.insert(parked.clone(), target.clone());
        }
        Ok(())
    }

    pub(crate) fn landing(&self, source: &Path, landing: Landing) -> io::Result<()> {
        self.write(&Step::Landing(encode(source), landing))
    }

    pub(crate) fn unbound(&self, item: &Path) -> io::Result<()> {
        self.write(&Step::Unbound(encode(item)))
    }

    fn open(&self) -> std::sync::MutexGuard<'_, Leftovers> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn holds(&self, stage: &Path, source: &Path) -> io::Result<()> {
        self.write(&Step::Holds {
            stage: encode(stage),
            source: encode(source),
            mount: mount_of(stage),
        })
    }

    pub(crate) fn copied(&self, record: &CopyRecord) -> io::Result<()> {
        self.write(&Step::Copied(Box::new(record.clone())))
    }

    pub(crate) fn moved(&self, from: &Path, to: &Path) -> io::Result<()> {
        let check = CopyRecord::before(from, to);
        self.write(&Step::MovedCheck(encode(from), encode(to), Box::new(check)))
    }

    pub(crate) fn earlier(&self) -> Earlier {
        self.earlier
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn release(&self) {
        let file = self.file.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = flock(&*file, FlockOperation::Unlock);
    }

    pub fn paused(self) {
        let _ = self.write(&Step::Paused);
        self.release();
    }

    pub fn parked(&self, original: &Path, parked: &Path) -> io::Result<()> {
        self.write(&Step::Parked(encode(original), encode(parked)))?;
        self.open()
            .parked
            .insert(parked.to_owned(), original.to_owned());
        Ok(())
    }

    pub fn done(&self, item: &Path) -> io::Result<()> {
        self.write(&Step::Done(encode(item)))
    }

    pub fn flushed(&self) -> io::Result<()> {
        self.write(&Step::Flushed)
    }

    pub fn finish(self) {
        let clean = self.open().clean();
        match clean {
            Ok(()) => forget(&self.path),
            Err(_) => {
                let _ = self.write(&Step::Closed);
            }
        }
    }

    pub fn lost(self) {
        let _ = self.write(&Step::Lost);
        self.release();
    }

    pub fn leave(self) {
        let _ = self.write(&Step::Left);
        self.release();
    }

    pub fn detached(&self) {
        let _ = self.write(&Step::Detached(std::process::id() as i32));
    }

    pub fn attached(&self) {
        let _ = self.write(&Step::Attached);
    }

    pub(crate) fn line(&self) -> String {
        line_for(&self.path)
    }

    pub fn share(&self) -> io::Result<File> {
        self.file
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .try_clone()
    }

    pub fn conclude(self, task: &Task, report: &OpReport, away: bool) {
        let gone = task.destination().is_some_and(|folder| {
            let made_here = matches!(task, Task::Extract { .. });
            let present = folder.is_dir() || made_here && folder.parent().is_some_and(Path::is_dir);
            !is_remote(folder) && !present
        });
        if report.suspended {
            self.paused();
        } else if !report.failed.is_empty() && gone {
            self.lost();
        } else if report.again.is_some() && away {
            self.leave();
        } else {
            self.finish();
        }
    }
}

#[derive(Debug)]
pub struct Unfinished {
    path: PathBuf,
    held: File,
    pub task: Task,
    pub total: usize,
    pub left: usize,
    pub closed: bool,
    pub waiting: bool,
    pub locked: bool,
    open: Leftovers,
    earlier: Earlier,
    before: Before,
    kept: u64,
    check: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct Running {
    pub task: Task,
    pub line: String,
}

fn aside(record: &Path) -> PathBuf {
    record.with_extension(SAVED_AS)
}

fn forget(record: &Path) {
    let _ = fs::remove_dir_all(aside(record));
    let _ = fs::remove_file(record);
}

fn line_for(record: &Path) -> String {
    let token = record.file_stem().unwrap_or_default().to_string_lossy();
    format!("{LINE_PREFIX}{token}")
}

pub fn running() -> Vec<Running> {
    running_in(&folder())
}

pub fn running_in(folder: &Path) -> Vec<Running> {
    let mut found: Vec<_> = records(folder)
        .filter_map(|path| {
            let (order, task) = held_open(&path)?;
            let line = line_for(&path);
            Some((order, Running { task, line }))
        })
        .collect();
    found.sort_by_key(|(order, _)| *order);
    found.into_iter().map(|(_, running)| running).collect()
}

fn held_open(path: &Path) -> Option<(u64, Task)> {
    let record = crate::safe_fs::open_own(path).ok()?;
    if flock(&record, FlockOperation::NonBlockingLockExclusive).is_ok() {
        return None;
    }
    let (text, _) = read_record(path).ok()?;
    let (header, steps, ..) = parse(&text)?;
    let task = header.task().filter(Task::keeps_running)?;
    (header.version == VERSION && holder(&steps).is_some()).then_some((header.order, task))
}

fn holder(steps: &[Step]) -> Option<i32> {
    steps.iter().fold(None, |holder, step| match step {
        Step::Detached(pid) => Some(*pid),
        Step::Resumed(_) | Step::Attached => None,
        _ => holder,
    })
}

pub fn unfinished() -> Vec<Unfinished> {
    unfinished_in(&folder())
}

pub fn take_over() {
    take_over_in(&folder());
}

pub fn take_over_in(folder: &Path) {
    let holders: Vec<OwnedFd> = records(folder)
        .filter_map(|path| ask_to_pause(&path))
        .collect();
    let deadline = Instant::now() + HAND_OVER_LIMIT;
    for holder in holders {
        if !exits(&holder, deadline.saturating_duration_since(Instant::now())) {
            let _ = pidfd_send_signal(&holder, Signal::KILL);
            exits(&holder, KILL_LIMIT);
        }
    }
}

fn ask_to_pause(path: &Path) -> Option<OwnedFd> {
    let record = crate::safe_fs::open_own(path).ok()?;
    let (text, _) = read_record(path).ok()?;
    let (header, steps, ..) = parse(&text)?;
    let stays = header.version == VERSION && header.task().is_some_and(|task| task.keeps_running());
    if header.version > VERSION || stays {
        return None;
    }
    let pid = holder(&steps)?;
    let holder = pidfd_open(Pid::from_raw(pid)?, PidfdFlags::empty()).ok()?;
    if flock(&record, FlockOperation::NonBlockingLockExclusive).is_ok() {
        return None;
    }
    pidfd_send_signal(&holder, Signal::TERM).ok()?;
    Some(holder)
}

fn exits(process: &OwnedFd, limit: Duration) -> bool {
    let limit = Timespec::try_from(limit).ok();
    let mut watched = [PollFd::new(process, PollFlags::IN)];
    poll(&mut watched, limit.as_ref()).is_ok_and(|ready| ready > 0)
}

fn records(folder: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == EXTENSION))
}

pub fn unfinished_in(folder: &Path) -> Vec<Unfinished> {
    let mut found: Vec<(u64, Unfinished)> = records(folder)
        .filter_map(|path| Unfinished::claim(path).ok().flatten())
        .collect();
    found.sort_by_key(|(started, _)| *started);
    found.into_iter().map(|(_, record)| record).collect()
}

impl Unfinished {
    fn claim(path: PathBuf) -> Result<Option<(u64, Self)>> {
        let held = crate::safe_fs::open_own(&path)?;
        if flock(&held, FlockOperation::NonBlockingLockExclusive).is_err() {
            return Ok(None);
        }
        Self::read(path, held)
    }

    pub fn adopt(held: File) -> Result<Self> {
        let path = fs::read_link(format!("/proc/self/fd/{}", held.as_raw_fd()))?;
        let (_, mut record) = Self::read(path, held)?.context("the record could not be read")?;
        record.tidy()?;
        Ok(record)
    }

    fn read(path: PathBuf, held: File) -> Result<Option<(u64, Self)>> {
        let noted = held.metadata()?.modified()?;
        let age = noted.elapsed().unwrap_or_default();
        let (text, cut) = read_record(&path)?;
        let Some((header, steps, kept, check)) = parse(&text) else {
            if age > EMPTY_KEPT {
                fs::remove_file(&path)?;
            }
            return Ok(None);
        };
        if header.version > VERSION {
            return Ok(None);
        }
        let known = header.task();
        let mut record = Self {
            path,
            waiting: false,
            locked: header.locked,
            earlier: Earlier::default(),
            before: Before {
                started: header.version < STARTS_NOTED,
                ..Before::default()
            },
            kept,
            check,
            held,
            total: 0,
            left: 0,
            task: known.clone().unwrap_or(Task::Trash { paths: Vec::new() }),
            closed: false,
            open: Leftovers::default(),
        };
        let mut done = HashSet::new();
        let mut unsettled = Vec::new();
        let now = boot_id();
        let mut boot = header.boot;
        let mut lost = cut;
        let mut holds = Vec::new();
        let mut partials = Vec::new();
        let mut fillings = Vec::new();
        let mut made = Vec::new();
        let mut moved = HashSet::new();
        let mut moved_checks = HashMap::new();
        let mut parts: Vec<Part> = Vec::new();
        for step in steps {
            match step {
                Step::Begun => (),
                Step::Queued | Step::Paused | Step::Detached(_) => record.waiting = true,
                Step::Started => {
                    record.waiting = false;
                    record.before.started = true;
                }
                Step::Attached | Step::Left => record.waiting = false,
                Step::Stage(stage) => {
                    record.open.stages.insert(decode(&stage));
                }
                Step::Kept(path) => {
                    let path = decode(&path);
                    record.open.stages.remove(&path);
                    record.open.parts.remove(&path);
                }
                Step::Partial {
                    path,
                    source,
                    claim,
                    mount,
                } => {
                    let path = decode(&path);
                    let claims = record.open.parts.entry(path.clone()).or_default();
                    claims.push(claim);
                    partials.push((path, decode(&source), Place::new(mount, &boot)));
                }
                Step::Filling {
                    source,
                    target,
                    replaces,
                    mount,
                } => fillings.push((
                    decode(&source),
                    decode(&target),
                    replaces,
                    Place::new(mount, &boot),
                )),
                Step::Parked(original, parked) => {
                    record
                        .open
                        .parked
                        .insert(decode(&parked), decode(&original));
                }
                Step::Bound(item, landings) => {
                    for (target, parked) in landings {
                        record.open.parked.insert(decode(&parked), decode(&target));
                    }
                    record.earlier.bound.insert(decode(&item));
                }
                Step::Unbound(item) => {
                    record.earlier.bound.remove(&decode(&item));
                }
                Step::Done(item) => unsettled.push(decode(&item)),
                Step::Part {
                    item,
                    change,
                    whole,
                    report,
                } => parts.push(Part {
                    item: decode(&item),
                    change: change.map(|(from, to)| (from.as_deref().map(decode), decode(&to))),
                    whole,
                    report: *report,
                    settled: false,
                }),
                Step::Making(source, target) => {
                    record
                        .earlier
                        .making
                        .insert(decode(&source), decode(&target));
                }
                Step::Unmade(source) => {
                    record.earlier.making.remove(&decode(&source));
                }
                Step::Reached(entries) => record.earlier.reached = entries,
                Step::Packed(stage, saved) => {
                    record.earlier.packed = Some((decode(&stage), *saved));
                }
                Step::Flushed => {
                    done.extend(unsettled.drain(..));
                    record.earlier.copied.append(&mut made);
                    parts.iter_mut().for_each(|part| part.settled = true);
                }
                Step::Holds {
                    stage,
                    source,
                    mount,
                } => holds.push((decode(&stage), decode(&source), Place::new(mount, &boot))),
                Step::Copied(copy) => made.push(*copy),
                Step::Landing(source, landing) => {
                    record.earlier.landings.insert(decode(&source), landing);
                }
                Step::Moved(from, to) => {
                    let pair = (decode(&from), decode(&to));
                    if moved.insert(pair.clone()) {
                        record.earlier.moved.push(pair);
                    }
                }
                Step::MovedCheck(from, to, check) => {
                    let pair = (decode(&from), decode(&to));
                    moved_checks.insert(pair.clone(), *check);
                    if moved.insert(pair.clone()) {
                        record.earlier.moved.push(pair);
                    }
                }
                Step::Resumed(at) => {
                    if at != boot {
                        unsettled.clear();
                        made.clear();
                        parts.retain(|part| part.settled || part.change.is_some());
                        record.earlier.reached = 0;
                    }
                    boot = at;
                    record.waiting = false;
                }
                Step::Lost => lost = true,
                Step::Closed => record.closed = true,
            }
        }
        record.earlier.noted = Some(noted);
        let trusted = !lost && boot == now;
        if trusted {
            done.extend(unsettled);
            record.earlier.copied.append(&mut made);
            parts.iter_mut().for_each(|part| part.settled = true);
        } else {
            record.earlier.reached = 0;
        }
        record.earlier.moved.retain(|pair| {
            if let Some(check) = moved_checks.get(pair) {
                check.matches_at(&pair.1) && (!there(&pair.0) || !check.same_object(&pair.0))
            } else {
                !there(&pair.0) && there(&pair.1)
            }
        });
        let trust = |place: &Place, path: &Path| {
            let same = !lost && place.boot == now && place.mount.is_some();
            if same && place.mount == parent_mount(path) {
                Trust::Before(header.started)
            } else {
                Trust::Compare
            }
        };
        let continues = matches!(
            record.task.kind(),
            Kind::Copy | Kind::Move | Kind::Undo | Kind::Redo
        );
        for (path, source, place) in partials {
            if continues && record.open.holds(&path) {
                let trust = trust(&place, &path);
                record.earlier.partials.insert(source, (path, trust));
            }
        }
        for (source, target, replaces, place) in fillings {
            let filling = Filling {
                trust: trust(&place, &target),
                target,
                replaces,
            };
            record.earlier.filling.insert(source, filling);
        }
        record.earlier.unpacked = holds
            .into_iter()
            .map(|(stage, _, place)| (trust(&place, &stage), stage))
            .find(|(trust, stage)| *trust != Trust::Compare && record.open.holds(stage))
            .map(|(_, stage)| stage);
        let packed = |(part, _): &(PathBuf, Saved)| record.open.holds(part);
        record.earlier.packed = record.earlier.packed.take().filter(packed);
        record.settle(parts, &mut done);
        record.before.done = done;
        let items = record.task.items();
        record.total = items.len();
        let left = record.task.left(&record.before).items();
        let done = &record.before.done;
        record.left = left.iter().filter(|item| !done.contains(*item)).count();
        if (age > RECORD_KEPT || known.is_none()) && record.clean().is_ok() {
            record.forget();
            return Ok(None);
        }
        let order = if header.order > 0 {
            header.order
        } else {
            Duration::from_secs(header.started).as_nanos() as u64
        };
        Ok(known.map(|_| (order, record)))
    }

    fn settle(&mut self, parts: Vec<Part>, done: &mut HashSet<PathBuf>) {
        let last: HashMap<PathBuf, usize> = parts
            .iter()
            .enumerate()
            .map(|(at, part)| (part.item.clone(), at))
            .collect();
        let whole: HashSet<PathBuf> = parts
            .iter()
            .filter(|part| part.whole && part.stands())
            .map(|part| part.item.clone())
            .collect();
        let trashing = matches!(
            self.task.kind(),
            Kind::Trash | Kind::Restore | Kind::Undo | Kind::Redo
        );
        for (at, part) in parts.into_iter().enumerate() {
            if trashing && let Some((from, to)) = &part.change {
                from.iter()
                    .chain([to])
                    .for_each(|path| crate::trash::drop_orphan_info(path));
            }
            let covered = !whole.is_empty()
                && within(&part.item).any(|folder| whole.contains(folder) && folder != part.item);
            if last[&part.item] == at && !covered && part.stands() {
                done.insert(part.item.clone());
                self.earlier.parts.push((part.item, part.report));
            }
        }
    }

    pub fn name(&self) -> &Path {
        &self.path
    }

    pub fn finished(&self) -> bool {
        self.closed || (!self.waiting && self.total > 0 && self.left == 0)
    }

    pub fn reachable(&self) -> bool {
        self.open
            .stages
            .iter()
            .chain(self.open.parts.keys())
            .chain(self.open.parked.keys())
            .filter_map(|path| path.parent())
            .all(crate::operations::is_folder)
            && self.task.reachable()
    }

    pub fn clean(&self) -> Result<()> {
        self.open.clean()
    }

    pub fn tidy(&mut self) -> Result<()> {
        let resumed: BTreeSet<_> = self
            .earlier
            .partials
            .values()
            .map(|(path, _)| path)
            .chain(self.earlier.packed.iter().map(|(path, _)| path))
            .chain(&self.earlier.unpacked)
            .cloned()
            .collect();
        let (kept, dropped) = std::mem::take(&mut self.open.parts)
            .into_iter()
            .partition(|(path, _)| resumed.contains(path));
        let settled = Leftovers {
            parts: dropped,
            ..std::mem::take(&mut self.open)
        };
        self.open.parts = kept;
        settled.clean()
    }

    pub fn resume(self) -> Result<(Task, Journal)> {
        let mut file = self.held;
        file.set_len(self.kept)?;
        file.seek(SeekFrom::End(0))?;
        let journal = Journal {
            path: self.path,
            file: Mutex::new(file),
            check: Mutex::new(self.check),
            open: Mutex::new(self.open),
            earlier: Mutex::new(self.earlier),
            before: self.before,
        };
        journal.write(&Step::Resumed(boot_id()))?;
        Ok((self.task, journal))
    }

    pub fn dismiss(self) -> Result<()> {
        self.clean()?;
        for part in self.open.parts.keys() {
            for filling in self.earlier.filling.values() {
                part.ancestors()
                    .skip(1)
                    .take_while(|folder| folder.starts_with(&filling.target))
                    .all(|folder| fs::remove_dir(folder).is_ok());
            }
        }
        self.forget();
        Ok(())
    }

    pub fn forget(self) {
        forget(&self.path);
    }
}

struct Place {
    mount: Option<u64>,
    boot: String,
}

impl Place {
    fn new(mount: Option<u64>, boot: &str) -> Self {
        Self {
            mount,
            boot: boot.to_owned(),
        }
    }
}

impl Leftovers {
    fn holds(&self, part: &Path) -> bool {
        self.parts
            .get(part)
            .is_some_and(|claims| claimed(part, claims).is_ok_and(|found| found.is_some()))
    }

    fn clean(&self) -> Result<()> {
        for (parked, original) in &self.parked {
            unpark(original, parked)?;
        }
        for (part, claims) in &self.parts {
            clear_part(part, claims)
                .with_context(|| format!("could not remove {}", part.display()))?;
        }
        for stage in &self.stages {
            clear_stage(stage)
                .with_context(|| format!("could not clean up {}", stage.display()))?;
        }
        Ok(())
    }
}

fn checked(before: u32, text: &str) -> u32 {
    let mut hasher = crc32fast::Hasher::new_with_initial(before);
    hasher.update(text.as_bytes());
    hasher.finalize()
}

fn checked_line(before: u32, step: &Step) -> io::Result<(String, u32)> {
    let text = serde_json::to_string(step)?;
    let check = checked(before, &text);
    Ok((format!("{text}{CHECK_MARK}{check:08x}\n"), check))
}

fn proven(before: u32, line: &str) -> Option<(&str, u32)> {
    let (text, written) = line.strip_suffix('\n')?.rsplit_once(CHECK_MARK)?;
    let check = checked(before, text);
    (written == format!("{check:08x}")).then_some((text, check))
}

fn read_record(path: &Path) -> io::Result<(String, bool)> {
    let mut bytes = read_prefix(path, RECORD_LIMIT)?;
    let cut = bytes.len() == RECORD_LIMIT;
    if cut {
        let whole = bytes.iter().rposition(|byte| *byte == b'\n');
        bytes.truncate(whole.map_or(0, |end| end + 1));
    }
    let text = String::from_utf8(bytes).map_err(io::Error::other)?;
    Ok((text, cut))
}

fn parse(text: &str) -> Option<(Header, Vec<Step>, u64, Option<u32>)> {
    let mut lines = text
        .split_inclusive('\n')
        .filter(|line| line.ends_with('\n'));
    let first = lines.next()?;
    let header: Header = serde_json::from_str(first).ok()?;
    let mut check = (header.version >= CHECKED).then(|| checked(0, first.trim_end_matches('\n')));
    let mut kept = first.len();
    let steps: Vec<Step> = lines
        .map_while(|line| {
            let mut text = line;
            if let Some(before) = check {
                let (proven, next) = proven(before, line)?;
                text = proven;
                check = Some(next);
            }
            let step = serde_json::from_str(text).ok()?;
            kept += line.len();
            Some(step)
        })
        .collect();
    if (CHECKED..=VERSION).contains(&header.version) && steps.is_empty() {
        return None;
    }
    Some((header, steps, kept as u64, check))
}

fn ours(path: &Path) -> io::Result<Option<fs::Metadata>> {
    let named = path
        .file_name()
        .is_some_and(|name| name.as_bytes().starts_with(STAGE_PREFIX.as_bytes()));
    if !named {
        return Ok(None);
    }
    match path.symlink_metadata() {
        Ok(meta) => Ok((meta.uid() == rustix::process::geteuid().as_raw()).then_some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn is_part(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.as_bytes().ends_with(PART_SUFFIX.as_bytes()))
}

fn claimed(part: &Path, claims: &[Claim]) -> io::Result<Option<fs::Metadata>> {
    if !is_part(part) {
        return Ok(None);
    }
    let found = match part.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        found => found?,
    };
    let known = claims.iter().any(|claim| match claim {
        Claim::Empty => !found.is_file() || found.len() == 0,
        Claim::Inode(inode) => found.ino() == *inode || !crate::operations::keeps_inodes(part),
        Claim::Name => true,
    });
    Ok(known.then_some(found))
}

fn clear_part(part: &Path, claims: &[Claim]) -> Result<()> {
    if is_remote(part) && is_part(part) {
        return crate::operations::remove_remote(part);
    }
    let Some(found) = claimed(part, claims)? else {
        return Ok(());
    };
    if found.is_dir() && claims == [Claim::Empty] {
        let _ = fs::remove_dir(part);
        return Ok(());
    }
    Ok(crate::safe_fs::remove_whole(part)?)
}

fn parent_mount(path: &Path) -> Option<u64> {
    if is_remote(path) {
        return None;
    }
    path.parent().and_then(mount_of)
}

impl Earlier {
    pub fn partial(&mut self, source: &Path, parent: &Path) -> Option<(PathBuf, Trust)> {
        let (part, trust) = self.partials.remove(source)?;
        (part.parent() == Some(parent)).then_some((part, trust))
    }

    pub fn under_each(&mut self, items: &[PathBuf]) -> Vec<OpReport> {
        let mut first = HashMap::new();
        for (index, item) in items.iter().enumerate() {
            first.entry(item.as_path()).or_insert(index);
        }
        let mut reports = vec![OpReport::default(); items.len()];
        for (path, part) in std::mem::take(&mut self.parts) {
            match within(&path).filter_map(|folder| first.get(folder)).min() {
                Some(&index) => reports[index].absorb(part),
                None => self.parts.push((path, part)),
            }
        }
        reports
    }

    pub fn stored(&self, source: &Path) -> u64 {
        let ctx = crate::operations::OpContext::default();
        let stored = |path: &Path| crate::operations::estimate_work(path, &ctx).stored;
        let filled = self.filling.get(source).map(|filling| &filling.target);
        let apart = self
            .partials
            .get(source)
            .filter(|(part, _)| filled.is_none_or(|target| !part.starts_with(target)));
        filled.map_or(0, |target| stored(target)) + apart.map_or(0, |(part, _)| stored(part))
    }
}

fn unpark(original: &Path, parked: &Path) -> Result<()> {
    if ours(parked)?.is_none() {
        return Ok(());
    }
    let failed = || format!("could not give {} its name back", parked.display());
    let original = parked.with_file_name(original.file_name().with_context(failed)?);
    let result = match rename_new(parked, &original) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            rename_new(parked, &crate::operations::unique_path(&original))
        }
        other => other,
    };
    result.with_context(failed)
}

fn clear_stage(stage: &Path) -> Result<()> {
    let Some(meta) = ours(stage)? else {
        return Ok(());
    };
    if meta.is_file() {
        return Ok(fs::remove_file(stage)?);
    }
    if !meta.is_dir() {
        return Ok(());
    }
    let marker = stage.join(REPLACED_NAME);
    let item = stage.join(STAGED_ITEM);
    if let Ok(name) = fs::read(&marker)
        && item.symlink_metadata().is_ok()
    {
        let named = stage.join(OsStr::from_bytes(&name));
        let named = match rename_new(&item, &named) {
            Ok(()) => named,
            Err(_) => item,
        };
        crate::trash::trash_one(&named)?;
    }
    crate::safe_fs::remove_whole(stage)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counted(succeeded: usize) -> OpReport {
        OpReport {
            succeeded,
            ..OpReport::default()
        }
    }

    fn written(folder: &Path, parts: &[(&str, bool)]) -> PathBuf {
        let task = Task::Copy {
            paths: parts.iter().map(|(item, _)| item.into()).collect(),
            dest: "/nowhere/dest".into(),
        };
        let journal = Journal::begin_in(folder, &task).unwrap();
        for (index, (item, whole)) in parts.iter().enumerate() {
            let report = counted(index + 1);
            if *whole {
                journal.whole(Path::new(item), &report).unwrap();
            } else {
                journal.part(Path::new(item), None, &report).unwrap();
            }
        }
        journal.path.clone()
    }

    fn kept(file: PathBuf) -> Vec<(PathBuf, usize)> {
        let held = File::options().read(true).write(true).open(&file).unwrap();
        let (_, record) = Unfinished::read(file, held).unwrap().unwrap();
        record
            .earlier
            .parts
            .iter()
            .map(|(item, report)| (item.clone(), report.succeeded))
            .collect()
    }

    fn expected(parts: &[(&str, usize)]) -> Vec<(PathBuf, usize)> {
        parts
            .iter()
            .map(|(item, count)| (item.into(), *count))
            .collect()
    }

    #[test]
    fn a_finished_folder_replaces_only_what_was_inside_it() {
        let folder = tempfile::tempdir().unwrap();
        let file = written(
            folder.path(),
            &[
                ("/nowhere/a/b/c/deep", false),
                ("/nowhere/a/b/c", true),
                ("/nowhere/a/b", true),
                ("/nowhere/a/bc", false),
                ("/nowhere/a/b.txt", false),
                ("/nowhere/a", false),
                ("/nowhere/a/b/late", false),
                ("/nowhere/x/y", false),
                ("/nowhere/x", false),
            ],
        );
        assert_eq!(
            kept(file),
            expected(&[
                ("/nowhere/a/b", 3),
                ("/nowhere/a/bc", 4),
                ("/nowhere/a/b.txt", 5),
                ("/nowhere/a", 6),
                ("/nowhere/x/y", 8),
                ("/nowhere/x", 9),
            ])
        );
    }

    #[test]
    fn only_the_last_entry_for_a_folder_counts() {
        let folder = tempfile::tempdir().unwrap();
        let file = written(
            folder.path(),
            &[
                ("/nowhere/a", false),
                ("/nowhere/a/b", false),
                ("/nowhere/a", true),
            ],
        );
        assert_eq!(kept(file), expected(&[("/nowhere/a", 3)]));
    }

    #[test]
    fn a_damaged_end_never_lets_a_folder_hide_its_contents() {
        let folder = tempfile::tempdir().unwrap();
        let parts = [("/nowhere/a/one", false), ("/nowhere/a", true)];
        let torn = written(folder.path(), &parts);
        let length = fs::metadata(&torn).unwrap().len();
        let file = File::options().write(true).open(&torn).unwrap();
        file.set_len(length - 5).unwrap();
        assert_eq!(kept(torn), expected(&[("/nowhere/a/one", 1)]));

        let altered = written(folder.path(), &parts);
        let text = fs::read_to_string(&altered).unwrap();
        let at = text.rfind("\"whole\":true").unwrap();
        let mut bytes = text.into_bytes();
        bytes[at + 1] = b'W';
        fs::write(&altered, bytes).unwrap();
        assert_eq!(kept(altered), expected(&[("/nowhere/a/one", 1)]));
    }

    #[test]
    fn each_saved_part_goes_to_the_first_source_that_holds_it() {
        let saved = [
            "/a/b/c",
            "/a/bc",
            "/a/b",
            "/a/z",
            "/q/r",
            "/q/rs",
            "sftp://host/d/e",
            "sftp://host/de",
        ];
        let mut earlier = Earlier {
            parts: saved
                .iter()
                .enumerate()
                .map(|(index, path)| (path.into(), counted(1 << index)))
                .collect(),
            ..Earlier::default()
        };
        let sources = [
            "/a/b/",
            "/a",
            "/a/b/c",
            "/a",
            "/q/r",
            "sftp://host/d",
            "/none",
        ]
        .map(PathBuf::from);
        let taken: Vec<_> = earlier
            .under_each(&sources)
            .iter()
            .map(|report| report.succeeded)
            .collect();
        assert_eq!(taken, [0b101, 0b1010, 0, 0, 0b1_0000, 0b100_0000, 0]);
        let left: Vec<_> = earlier.parts.into_iter().map(|(path, _)| path).collect();
        assert_eq!(left, ["/q/rs", "sftp://host/de"].map(PathBuf::from));
    }
}
