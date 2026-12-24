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
use crate::operations::{CopyRecord, OpReport, is_remote, written};
use crate::safe_fs::{create_new_private, ensure_real_dir, random_token, rename_new};
use crate::task::Task;

pub const STAGE_PREFIX: &str = ".tally";
pub(crate) const STAGED_ITEM: &str = "item";
pub(crate) const REPLACED_NAME: &str = "replaced";
const FOLDER: &str = "unfinished";
const EXTENSION: &str = "jsonl";
const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";
const EMPTY_KEPT: Duration = Duration::from_secs(24 * 60 * 60);
const VERSION: u32 = 2;
const LINE_PREFIX: &str = "tally-task-";
const MOUNT_ID: u32 = 0x4000;
const HAND_OVER_LIMIT: Duration = Duration::from_secs(8);
const KILL_LIMIT: Duration = Duration::from_secs(2);
pub(crate) const RECORD_KEPT: Duration = Duration::from_secs(30 * 24 * 60 * 60);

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
            Some((from, to)) => from.as_ref().is_none_or(|from| !there(from)) && there(to),
        }
    }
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

#[derive(Clone, Debug, Default)]
pub(crate) struct Earlier {
    pub landings: HashMap<PathBuf, Landing>,
    partials: HashMap<PathBuf, (PathBuf, Trust)>,
    pub copied: Vec<CopyRecord>,
    pub moved: Vec<(PathBuf, PathBuf)>,
    pub parts: Vec<(PathBuf, OpReport)>,
    pub making: HashMap<PathBuf, PathBuf>,
    pub bound: HashSet<PathBuf>,
    pub reached: usize,
    pub packed: Option<(PathBuf, Saved)>,
}

#[derive(Debug, Default)]
struct Leftovers {
    stages: BTreeSet<PathBuf>,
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
            open: Mutex::default(),
            earlier: Mutex::default(),
            before: Before::default(),
        };
        let now = now();
        journal.write(&Header {
            version: VERSION,
            task: Some(task.clone()),
            locked: task.password().is_some(),
            order: now.as_nanos() as u64,
            kind: None,
            items: Vec::new(),
            destination: None,
            boot: boot_id(),
            started: now.as_secs(),
        })?;
        Ok(journal)
    }

    fn write(&self, line: &impl Serialize) -> io::Result<()> {
        let mut bytes = serde_json::to_vec(line)?;
        bytes.push(b'\n');
        self.file
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write_all(&bytes)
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

    pub fn stage(&self, folder: &Path) -> io::Result<()> {
        self.write(&Step::Stage(encode(folder)))?;
        self.open().stages.insert(folder.to_owned());
        Ok(())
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
        self.write(&Step::Moved(encode(from), encode(to)))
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

    pub fn cleared(&self, folder: &Path) {
        self.open().stages.remove(folder);
    }

    pub fn kept(&self, folder: &Path) -> io::Result<()> {
        self.cleared(folder);
        self.write(&Step::Kept(encode(folder)))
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
            Ok(()) => {
                let _ = fs::remove_file(&self.path);
            }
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
        let gone = task
            .destination()
            .is_some_and(|folder| !is_remote(folder) && !folder.is_dir());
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
}

#[derive(Clone, Debug)]
pub struct Running {
    pub task: Task,
    pub line: String,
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
    let text = fs::read_to_string(path).ok()?;
    let (header, steps, _) = parse(&text)?;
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
    let text = fs::read_to_string(path).ok()?;
    let (header, steps, _) = parse(&text)?;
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
        let age = held.metadata()?.modified()?.elapsed().unwrap_or_default();
        let text = fs::read_to_string(&path)?;
        let Some((header, steps, kept)) = parse(&text) else {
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
                started: header.version < VERSION,
                ..Before::default()
            },
            kept,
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
        let mut lost = false;
        let mut holds = Vec::new();
        let mut made = Vec::new();
        let mut moved = HashSet::new();
        let mut parts: Vec<Part> = Vec::new();
        for step in steps {
            match step {
                Step::Queued | Step::Paused | Step::Detached(_) => record.waiting = true,
                Step::Started => {
                    record.waiting = false;
                    record.before.started = true;
                }
                Step::Attached | Step::Left => record.waiting = false,
                Step::Stage(stage) => {
                    record.open.stages.insert(decode(&stage));
                }
                Step::Kept(stage) => {
                    record.open.stages.remove(&decode(&stage));
                }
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
                } => holds.push((decode(&stage), decode(&source), mount, boot.clone())),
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
        let trusted = !lost && boot == now;
        if trusted {
            done.extend(unsettled);
            record.earlier.copied.append(&mut made);
            parts.iter_mut().for_each(|part| part.settled = true);
        } else {
            record.earlier.reached = 0;
        }
        record
            .earlier
            .moved
            .retain(|(from, to)| !there(from) && there(to));
        let kind = record.task.kind();
        if matches!(
            kind,
            Kind::Copy | Kind::Move | Kind::Redo | Kind::Undo | Kind::Extract
        ) {
            for (stage, source, mount, boot) in holds {
                if record.open.stages.contains(&stage) && resumable(&stage) {
                    let same = !lost && boot == now && mount.is_some() && mount == mount_of(&stage);
                    let trust = if same {
                        Trust::Before(header.started)
                    } else {
                        Trust::Compare
                    };
                    if same || kind != Kind::Extract {
                        record.earlier.partials.insert(source, (stage, trust));
                    }
                }
            }
        }
        if let Some((stage, _)) = &record.earlier.packed
            && !(record.open.stages.contains(stage) && resumable(stage))
        {
            record.earlier.packed = None;
        }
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
        let whole: Vec<PathBuf> = parts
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
            let covered = whole
                .iter()
                .any(|item| part.item != *item && part.item.starts_with(item));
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
            .chain(self.open.parked.keys())
            .filter_map(|path| path.parent())
            .all(Path::is_dir)
            && self.task.reachable()
    }

    pub fn clean(&self) -> Result<()> {
        self.open.clean()
    }

    pub fn tidy(&mut self) -> Result<()> {
        let partials: BTreeSet<_> = self
            .earlier
            .partials
            .values()
            .map(|(stage, _)| stage)
            .chain(self.earlier.packed.iter().map(|(stage, _)| stage))
            .cloned()
            .collect();
        let settled = Leftovers {
            stages: self.open.stages.difference(&partials).cloned().collect(),
            parked: std::mem::take(&mut self.open.parked),
        };
        self.open.stages = partials;
        settled.clean()
    }

    pub fn resume(self) -> Result<(Task, Journal)> {
        let mut file = self.held;
        file.set_len(self.kept)?;
        file.seek(SeekFrom::End(0))?;
        let journal = Journal {
            path: self.path,
            file: Mutex::new(file),
            open: Mutex::new(self.open),
            earlier: Mutex::new(self.earlier),
            before: self.before,
        };
        journal.write(&Step::Resumed(boot_id()))?;
        Ok((self.task, journal))
    }

    pub fn dismiss(self) -> Result<()> {
        self.clean()?;
        self.forget();
        Ok(())
    }

    pub fn forget(self) {
        let _ = fs::remove_file(&self.path);
    }
}

impl Leftovers {
    fn clean(&self) -> Result<()> {
        for (parked, original) in &self.parked {
            unpark(original, parked)?;
        }
        for stage in &self.stages {
            clear_stage(stage)
                .with_context(|| format!("could not clean up {}", stage.display()))?;
        }
        Ok(())
    }
}

fn parse(text: &str) -> Option<(Header, Vec<Step>, u64)> {
    let mut lines = text
        .split_inclusive('\n')
        .filter(|line| line.ends_with('\n'));
    let first = lines.next()?;
    let header = serde_json::from_str(first).ok()?;
    let mut kept = first.len();
    let steps = lines
        .map_while(|line| {
            let step = serde_json::from_str(line).ok()?;
            kept += line.len();
            Some(step)
        })
        .collect();
    Some((header, steps, kept as u64))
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

fn resumable(stage: &Path) -> bool {
    ours(stage).is_ok_and(|meta| meta.is_some_and(|meta| meta.is_dir()))
        && stage.join(REPLACED_NAME).symlink_metadata().is_err()
}

impl Earlier {
    pub fn partial(&mut self, source: &Path, parent: &Path) -> Option<(PathBuf, Trust)> {
        let (stage, trust) = self.partials.remove(source)?;
        (stage.parent() == Some(parent) && resumable(&stage)).then_some((stage, trust))
    }

    pub fn under(&mut self, item: &Path) -> OpReport {
        let mut report = OpReport::default();
        self.parts.retain(|(path, part)| {
            let within = path.starts_with(item);
            if within {
                report.absorb(part.clone());
            }
            !within
        });
        report
    }

    pub fn stored(&self) -> u64 {
        let ctx = crate::operations::OpContext::default();
        self.partials
            .values()
            .map(|(stage, _)| crate::operations::estimate_work(stage, &ctx).stored)
            .sum()
    }
}

fn unpark(original: &Path, parked: &Path) -> Result<()> {
    if ours(parked)?.is_none() {
        return Ok(());
    }
    let result = match rename_new(parked, original) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            rename_new(parked, &crate::operations::unique_path(original))
        }
        other => other,
    };
    result.with_context(|| format!("could not give {} its name back", parked.display()))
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
