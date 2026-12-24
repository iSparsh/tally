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

use crate::location::{file_uri, uri_to_path};
use crate::operations::{CopyRecord, OpReport, is_remote, written};
use crate::safe_fs::{create_new_private, ensure_real_dir, random_token, rename_new};

pub const STAGE_PREFIX: &str = ".tally";
pub(crate) const STAGED_ITEM: &str = "item";
pub(crate) const REPLACED_NAME: &str = "replaced";
const FOLDER: &str = "unfinished";
const EXTENSION: &str = "jsonl";
const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";
const EMPTY_KEPT: Duration = Duration::from_secs(24 * 60 * 60);
const VERSION: u32 = 1;
const MOUNT_ID: u32 = 0x4000;
const HAND_OVER_LIMIT: Duration = Duration::from_secs(8);
const KILL_LIMIT: Duration = Duration::from_secs(2);
const RECORD_KEPT: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Copy,
    Move,
    Trash,
    Extract,
    Compress,
    Delete,
    Rename,
    History,
}

impl Kind {
    pub fn repeatable(self) -> bool {
        matches!(self, Self::Copy | Self::Move | Self::Trash)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub kind: Kind,
    #[serde(with = "written")]
    pub items: Vec<PathBuf>,
    #[serde(with = "written")]
    pub destination: Option<PathBuf>,
}

impl Plan {
    pub fn pausable(&self) -> bool {
        matches!(self.kind, Kind::Copy | Kind::Move)
            && !self
                .items
                .iter()
                .chain(&self.destination)
                .any(|path| is_remote(path))
    }

    pub fn left_over(&self, report: &OpReport) -> Option<Plan> {
        if !self.kind.repeatable() {
            return None;
        }
        let failed: HashSet<&PathBuf> = report.failed.iter().map(|(path, _)| path).collect();
        let items: Vec<PathBuf> = self
            .items
            .iter()
            .filter(|item| failed.contains(item) || report.untried.contains(item))
            .cloned()
            .collect();
        (!items.is_empty()).then(|| Plan {
            items,
            ..self.clone()
        })
    }
}

#[derive(Serialize, Deserialize)]
struct Header {
    #[serde(default)]
    version: u32,
    kind: Kind,
    items: Vec<String>,
    destination: Option<String>,
    boot: String,
    started: u64,
}

#[derive(Serialize, Deserialize)]
enum Step {
    Stage(String),
    Parked(String, String),
    Kept(String),
    Done(String),
    Holds {
        stage: String,
        source: String,
        mount: Option<u64>,
    },
    Copied(Box<CopyRecord>),
    Moved(String, String),
    Paused,
    Detached(i32),
    Left,
    Resumed(String),
    Flushed,
    Lost,
    Closed,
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

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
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
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Trust {
    #[default]
    Compare,
    Before(u64),
}

#[derive(Debug, Default)]
pub(crate) struct Earlier {
    partials: HashMap<PathBuf, (PathBuf, Trust)>,
    pub copied: Vec<CopyRecord>,
    pub moved: Vec<(PathBuf, PathBuf)>,
}

#[derive(Debug, Default)]
struct Leftovers {
    stages: BTreeSet<PathBuf>,
    parked: BTreeMap<PathBuf, PathBuf>,
}

impl Journal {
    pub fn begin(plan: &Plan) -> Result<Self> {
        Self::begin_in(&folder(), plan)
    }

    pub fn begin_in(folder: &Path, plan: &Plan) -> Result<Self> {
        ensure_real_dir(folder)?;
        let path = folder.join(format!("{}.{EXTENSION}", random_token()));
        let file = create_new_private(&path)?;
        flock(&file, FlockOperation::LockExclusive)?;
        let journal = Self {
            path,
            file: Mutex::new(file),
            open: Mutex::default(),
            earlier: Mutex::default(),
        };
        journal.write(&Header {
            version: VERSION,
            kind: plan.kind,
            items: plan.items.iter().map(|path| encode(path)).collect(),
            destination: plan.destination.as_deref().map(encode),
            boot: boot_id(),
            started: now(),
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
        let mut earlier = self.earlier.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *earlier)
    }

    pub fn paused(self) {
        let _ = self.write(&Step::Paused);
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
    }

    pub fn leave(self) {
        let _ = self.write(&Step::Left);
    }

    pub fn detached(&self) {
        let _ = self.write(&Step::Detached(std::process::id() as i32));
    }

    pub fn share(&self) -> io::Result<File> {
        self.file
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .try_clone()
    }

    pub fn conclude(self, plan: &Plan, report: &OpReport, away: bool) {
        let gone = plan
            .destination
            .as_deref()
            .is_some_and(|folder| !is_remote(folder) && !folder.is_dir());
        if report.suspended {
            self.paused();
        } else if report.again.is_some() && gone {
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
    pub plan: Plan,
    pub total: usize,
    pub closed: bool,
    pub paused: bool,
    open: Leftovers,
    earlier: Earlier,
    kept: u64,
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
    if header.version > VERSION {
        return None;
    }
    let pid = steps.iter().fold(None, |holder, step| match step {
        Step::Detached(pid) => Some(*pid),
        Step::Resumed(_) => None,
        _ => holder,
    })?;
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
        Self::read(path, held, false)
    }

    pub fn adopt(held: File) -> Result<Self> {
        let path = fs::read_link(format!("/proc/self/fd/{}", held.as_raw_fd()))?;
        let (_, mut record) =
            Self::read(path, held, true)?.context("the record could not be read")?;
        record.tidy()?;
        Ok(record)
    }

    fn read(path: PathBuf, held: File, handed: bool) -> Result<Option<(u64, Self)>> {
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
        let mut record = Self {
            path,
            paused: false,
            earlier: Earlier::default(),
            kept,
            held,
            total: header.items.len(),
            plan: Plan {
                kind: header.kind,
                items: header.items.iter().map(|item| decode(item)).collect(),
                destination: header.destination.as_deref().map(decode),
            },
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
        let untouched = handed && steps.is_empty();
        for step in steps {
            match step {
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
                Step::Done(item) => unsettled.push(decode(&item)),
                Step::Flushed => {
                    done.extend(unsettled.drain(..));
                    record.earlier.copied.append(&mut made);
                }
                Step::Holds {
                    stage,
                    source,
                    mount,
                } => holds.push((decode(&stage), decode(&source), mount, boot.clone())),
                Step::Copied(copy) => made.push(*copy),
                Step::Moved(from, to) => {
                    let pair = (decode(&from), decode(&to));
                    if moved.insert(pair.clone()) {
                        record.earlier.moved.push(pair);
                    }
                }
                Step::Paused | Step::Detached(_) => record.paused = true,
                Step::Left => record.paused = false,
                Step::Resumed(at) => {
                    if at != boot {
                        unsettled.clear();
                        made.clear();
                    }
                    boot = at;
                    record.paused = false;
                }
                Step::Lost => lost = true,
                Step::Closed => record.closed = true,
            }
        }
        let trusted = !lost && boot == now;
        if trusted {
            done.extend(unsettled);
            record.earlier.copied.append(&mut made);
        }
        record
            .earlier
            .moved
            .retain(|(from, to)| from.symlink_metadata().is_err() && to.symlink_metadata().is_ok());
        if matches!(record.plan.kind, Kind::Copy | Kind::Move) {
            for (stage, source, mount, boot) in holds {
                if record.open.stages.contains(&stage) && resumable(&stage) {
                    let same = !lost && boot == now && mount.is_some() && mount == mount_of(&stage);
                    let trust = if same {
                        Trust::Before(header.started)
                    } else {
                        Trust::Compare
                    };
                    record.earlier.partials.insert(source, (stage, trust));
                }
            }
        }
        let kept = matches!(record.plan.kind, Kind::Copy);
        record.plan.items.retain(|item| {
            untouched
                || !done.contains(item)
                    && (kept || is_remote(item) || item.symlink_metadata().is_ok())
        });
        if age > RECORD_KEPT && record.clean().is_ok() {
            record.forget();
            return Ok(None);
        }
        Ok(Some((header.started, record)))
    }

    pub fn reachable(&self) -> bool {
        self.open
            .stages
            .iter()
            .chain(self.open.parked.keys())
            .filter_map(|path| path.parent())
            .chain(self.plan.destination.as_deref())
            .all(|folder| is_remote(folder) || folder.is_dir())
    }

    pub fn clean(&self) -> Result<()> {
        self.open.clean()
    }

    pub fn tidy(&mut self) -> Result<()> {
        let partials: BTreeSet<_> = self
            .earlier
            .partials
            .values()
            .map(|(stage, _)| stage.clone())
            .collect();
        let settled = Leftovers {
            stages: self.open.stages.difference(&partials).cloned().collect(),
            parked: std::mem::take(&mut self.open.parked),
        };
        self.open.stages = partials;
        settled.clean()
    }

    pub fn resume(self) -> Result<(Plan, Journal)> {
        let mut file = self.held;
        file.set_len(self.kept)?;
        file.seek(SeekFrom::End(0))?;
        let journal = Journal {
            path: self.path,
            file: Mutex::new(file),
            open: Mutex::new(self.open),
            earlier: Mutex::new(self.earlier),
        };
        journal.write(&Step::Resumed(boot_id()))?;
        Ok((self.plan, journal))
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
