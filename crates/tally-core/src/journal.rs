use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};

use crate::location::{file_uri, uri_to_path};
use crate::safe_fs::{create_new_private, ensure_real_dir, random_token, rename_new};

pub const STAGE_PREFIX: &str = ".tally";
pub(crate) const STAGED_ITEM: &str = "item";
pub(crate) const REPLACED_NAME: &str = "replaced";
const FOLDER: &str = "unfinished";
const EXTENSION: &str = "jsonl";
const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";
const EMPTY_KEPT: Duration = Duration::from_secs(24 * 60 * 60);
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub kind: Kind,
    pub items: Vec<PathBuf>,
    pub destination: Option<PathBuf>,
}

#[derive(Serialize, Deserialize)]
struct Header {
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
    Flushed,
    Lost,
    Closed,
}

fn encode(path: &Path) -> String {
    if path.is_absolute() {
        file_uri(path)
    } else {
        path.to_string_lossy().into_owned()
    }
}

fn decode(text: &str) -> PathBuf {
    uri_to_path(text).unwrap_or_else(|| PathBuf::from(text))
}

pub(crate) fn boot_id() -> String {
    fs::read_to_string(BOOT_ID).unwrap_or_default()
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
        };
        journal.write(&Header {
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

    pub fn leave(self) {}
}

#[derive(Debug)]
pub struct Unfinished {
    path: PathBuf,
    _held: File,
    pub plan: Plan,
    pub total: usize,
    pub closed: bool,
    open: Leftovers,
}

pub fn unfinished() -> Vec<Unfinished> {
    unfinished_in(&folder())
}

pub fn unfinished_in(folder: &Path) -> Vec<Unfinished> {
    let Ok(entries) = fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut found: Vec<(u64, Unfinished)> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == EXTENSION))
        .filter_map(|path| Unfinished::claim(path).ok().flatten())
        .collect();
    found.sort_by_key(|(started, _)| *started);
    found.into_iter().map(|(_, record)| record).collect()
}

impl Unfinished {
    fn claim(path: PathBuf) -> Result<Option<(u64, Self)>> {
        let held = crate::safe_fs::open_regular(&path)?;
        if flock(&held, FlockOperation::NonBlockingLockExclusive).is_err() {
            return Ok(None);
        }
        let age = held.metadata()?.modified()?.elapsed().unwrap_or_default();
        let text = fs::read_to_string(&path)?;
        let Some((header, steps)) = parse(&text) else {
            if age > EMPTY_KEPT {
                fs::remove_file(&path)?;
            }
            return Ok(None);
        };
        let mut record = Self {
            path,
            _held: held,
            total: header.items.len(),
            plan: Plan {
                kind: header.kind,
                items: header.items.iter().map(|item| decode(item)).collect(),
                destination: header.destination.as_deref().map(decode),
            },
            closed: false,
            open: Leftovers::default(),
        };
        let mut done = std::collections::HashSet::new();
        let mut unsettled = Vec::new();
        let mut trusted = header.boot == boot_id();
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
                Step::Flushed => done.extend(unsettled.drain(..)),
                Step::Lost => trusted = false,
                Step::Closed => record.closed = true,
            }
        }
        if trusted {
            done.extend(unsettled);
        }
        let kept = matches!(record.plan.kind, Kind::Copy);
        record.plan.items.retain(|item| {
            !done.contains(item)
                && (kept || crate::operations::is_remote(item) || item.symlink_metadata().is_ok())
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
            .all(|folder| crate::operations::is_remote(folder) || folder.is_dir())
    }

    pub fn clean(&self) -> Result<()> {
        self.open.clean()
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

fn parse(text: &str) -> Option<(Header, Vec<Step>)> {
    let mut lines = text
        .split_inclusive('\n')
        .filter(|line| line.ends_with('\n'));
    let header = serde_json::from_str(lines.next()?).ok()?;
    let steps = lines
        .map_while(|line| serde_json::from_str(line).ok())
        .collect();
    Some((header, steps))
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
    fs::remove_dir_all(stage)?;
    Ok(())
}
