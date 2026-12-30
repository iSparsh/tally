mod access;
mod batch;
pub(crate) mod draft;
mod flush;
mod target;
pub use access::{Access, AccessChange, SET_OWNER, SET_PERMISSIONS, set_owner, set_permissions};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, Read, Seek};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};
pub(crate) use target::CHANGED;
pub use target::DeleteTarget;

use anyhow::{Context, Result, bail};
use gio::glib::{Checksum, ChecksumType};
use gio::prelude::*;
use serde::{Deserialize, Serialize};

use crate::entry::format_size;
use crate::journal::{Claim, Earlier, Journal, Landing, Trust};
use crate::named;
use crate::trash::{self, TrashItem};
use batch::{Batch, Staged};
use draft::{Draft, Spot};
use flush::{SteadyWriter, Unflushed};

pub const NAME_MAX_BYTES: usize = 255;
const EXTENSION_KEPT_BYTES: usize = 64;
const STAT_BLOCK: u64 = 512;
const BTRFS: u64 = 0x9123_683E;
const XFS: u64 = 0x5846_5342;
const F2FS: u64 = 0xF2F5_2010;
const BCACHEFS: u64 = 0xCA45_1A4E;
const ZFS: u64 = 0x2FC1_2FC1;
const SHARES_OR_SHRINKS: [u64; 5] = [BTRFS, XFS, F2FS, BCACHEFS, ZFS];
const FAT: u64 = 0x4D44;
const FAT_FILE_LIMIT: u64 = u32::MAX as u64;
const COMPARE_CHUNK: usize = 1024 * 1024;
const TRUST_MARGIN: u64 = 2;
const COPY_CHUNK: u64 = 8 * 1024 * 1024;
const SHOWN_FROM: u64 = 256 << 20;
const OWNER_ONLY: u32 = 0o700;
const REFUSED_IN_NAMES: &[u8] = br#"\:*?"<>|"#;
const NAME_STAND_IN: u8 = b'_';
const PERMISSIONS: u32 = 0o777;
const FOLDER_PERMISSIONS: u32 = 0o1777;
const OWNER_WRITES: u32 = 0o200;
const NEW_FILE_MODE: u32 = 0o666;
const PERMISSION_BITS: u32 = 0o777;
const RENAMES_ITSELF: [&str; 10] = [
    "file", "sftp", "smb", "ftp", "ftps", "ftpis", "dav", "davs", "nfs", "afp",
];
const CONTROL_RECHECK: Duration = Duration::from_secs(1);
pub(crate) const STOPPED: &str = "stopped";
const NEW_FOLDER: &str = "New Folder";
const NEW_FILE: &str = "New File";
const NESTING_LIMIT: usize = 256;
const NESTED_TOO_DEEP: &str = "folder nesting limit exceeded";
const GIO_KIND_ATTRIBUTES: &str = "standard::type,standard::is-symlink";
const GIO_CAN_WRITE: &str = "access::can-write";
const GIO_CONFLICT_ATTRIBUTES: &str = "standard::type,etag::value,id::file";
const GIO_DIRECTORY_ATTRIBUTES: &str = "unix::mode,time::modified,time::modified-usec";
const COPY_IDENTITY_ATTRIBUTES: &str =
    "standard::type,standard::size,time::modified,time::modified-usec,id::file,etag::value";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConflictChoice {
    Replace,
    Skip,
    KeepBoth,
    Merge,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Conflict {
    #[serde(with = "written")]
    pub source: PathBuf,
    #[serde(with = "written")]
    pub destination: PathBuf,
    pub is_dir: bool,
    pub top_level: bool,
}

pub const PASSED_KEPT: usize = 64;

pub type ProgressFn = Arc<dyn Fn(Progress) + Send + Sync>;
pub type ConflictFn = Arc<dyn Fn(&Conflict) -> ConflictChoice + Send + Sync>;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Progress {
    pub operation: String,
    #[serde(with = "written")]
    pub current: PathBuf,
    pub done_items: u64,
    pub total_items: u64,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub paused: bool,
    #[serde(default, with = "written", skip_serializing_if = "Vec::is_empty")]
    pub passed: Vec<PathBuf>,
}

impl Progress {
    pub fn after(mut self, earlier: Progress) -> Self {
        let mut passed = earlier.passed;
        if earlier.current != self.current && !earlier.current.as_os_str().is_empty() {
            passed.push(earlier.current);
        }
        passed.append(&mut self.passed);
        if passed.len() > PASSED_KEPT {
            passed.drain(..passed.len() - PASSED_KEPT);
        }
        self.passed = passed;
        self
    }
}

pub struct OpContext {
    pub cancel: Arc<AtomicBool>,
    pub paused: Arc<AtomicBool>,
    pub suspended: Arc<AtomicBool>,
    pub progress: Option<ProgressFn>,
    pub conflict: Option<ConflictFn>,
    pub replace_all: Arc<AtomicBool>,
    pub journal: Option<Journal>,
    pub drafts: Drafts,
    pub windows_names_only: fn(&Path) -> bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Drafts {
    pub shown_from: u64,
    pub nameless: bool,
}

impl Default for Drafts {
    fn default() -> Self {
        Self {
            shown_from: SHOWN_FROM,
            nameless: true,
        }
    }
}

impl Default for OpContext {
    fn default() -> Self {
        Self {
            cancel: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(false)),
            suspended: Arc::new(AtomicBool::new(false)),
            progress: None,
            conflict: None,
            replace_all: Arc::default(),
            journal: None,
            drafts: Drafts::default(),
            windows_names_only: crate::mounts::takes_windows_names_only,
        }
    }
}

static CONTROL: Mutex<()> = Mutex::new(());
static CONTROLLED: Condvar = Condvar::new();

pub fn control_changed() {
    drop(CONTROL.lock().unwrap_or_else(PoisonError::into_inner));
    CONTROLLED.notify_all();
}

impl OpContext {
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn suspended(&self) -> bool {
        self.suspended.load(Ordering::Relaxed)
    }

    fn refuses_names(&self, folder: &Path) -> bool {
        !is_remote(folder) && (self.windows_names_only)(folder)
    }

    fn fitted(&self, folder: &Path, name: String) -> String {
        if !self.refuses_names(folder) {
            return name;
        }
        fitted_name(name.as_ref()).to_string_lossy().into_owned()
    }

    pub fn halted(&self) -> bool {
        self.cancelled() || self.suspended()
    }

    pub fn wait_here(&self) -> bool {
        if self.paused() {
            let mut held = CONTROL.lock().unwrap_or_else(PoisonError::into_inner);
            while self.paused() && !self.halted() {
                held = CONTROLLED
                    .wait_timeout(held, CONTROL_RECHECK)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
        }
        !self.halted()
    }

    pub(crate) fn follow_control(&self, mut changed: impl FnMut() -> bool) {
        let mut held = CONTROL.lock().unwrap_or_else(PoisonError::into_inner);
        while changed() {
            held = CONTROLLED
                .wait_timeout(held, CONTROL_RECHECK)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    pub(crate) fn cancellable<T>(&self, run: impl FnOnce(&gio::Cancellable) -> T) -> T {
        let cancel = gio::Cancellable::new();
        let over = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                self.follow_control(|| {
                    if self.cancelled() {
                        cancel.cancel();
                    }
                    !cancel.is_cancelled() && !over.load(Ordering::Acquire)
                });
            });
            let result = run(&cancel);
            over.store(true, Ordering::Release);
            control_changed();
            result
        })
    }

    pub(crate) fn settled(&self, part: &Path) {
        let _ = self.note(|journal| journal.settled(part));
    }

    fn resting(&self) -> bool {
        self.suspended() && !self.cancelled() && self.journal.is_some()
    }

    pub(crate) fn done(&self, item: &Path) {
        let _ = self.note(|journal| journal.done(item));
    }

    pub(crate) fn finished(&self, item: &Path) -> bool {
        self.journal
            .as_ref()
            .is_some_and(|journal| journal.finished(item))
    }

    pub(crate) fn earlier(&self) -> Earlier {
        self.journal
            .as_ref()
            .map(Journal::earlier)
            .unwrap_or_default()
    }

    pub(crate) fn report_so_far(&self, operation: &str) -> OpReport {
        let mut report = OpReport {
            operation: operation.into(),
            ..OpReport::default()
        };
        for (_, part) in self.earlier().parts {
            report.absorb(part);
        }
        report
    }

    pub(crate) fn halt(&self, report: &mut OpReport) -> bool {
        report.cancelled |= self.cancelled();
        report.suspended |= !self.cancelled() && self.suspended();
        self.halted()
    }

    pub(crate) fn part(&self, item: &Path, part: OpReport, report: &mut OpReport) {
        let _ = self.note(|journal| journal.part(item, None, &part));
        report.absorb(part);
    }

    pub(crate) fn expect(
        &self,
        item: &Path,
        change: (Option<&Path>, &Path),
        part: OpReport,
    ) -> io::Result<()> {
        self.note(|journal| journal.part(item, Some(change), &part))
    }

    pub(crate) fn note(&self, write: impl FnOnce(&Journal) -> io::Result<()>) -> io::Result<()> {
        self.journal.as_ref().map_or(Ok(()), write)
    }

    pub fn report(&self, progress: Progress) {
        if let Some(f) = &self.progress {
            f(Progress {
                paused: self.paused.load(Ordering::Relaxed),
                ..progress
            });
        }
    }

    fn resolve(&self, conflict: Conflict) -> ConflictChoice {
        match &self.conflict {
            Some(f) => f(&conflict),
            None => ConflictChoice::KeepBoth,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
enum NodeKind {
    File,
    Directory,
    Symlink,
    Other,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct TreeStamp {
    digest: [u8; 16],
    sum: u64,
    count: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum DestinationIdentity {
    Local {
        device: u64,
        kind: NodeKind,
        size: u64,
        modified: Option<std::time::SystemTime>,
        #[serde(with = "written")]
        link: Option<PathBuf>,
        tree: Option<TreeStamp>,
    },
    Remote {
        id: Option<String>,
        etag: Option<String>,
        kind: NodeKind,
        size: Option<u64>,
        modified: Option<(u64, u32)>,
    },
    Unknown,
}

pub(crate) mod written {
    use super::PathBuf;
    use crate::journal::{decode, encode};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub trait Written: Sized {
        type Text: Serialize + for<'de> Deserialize<'de>;
        fn text(&self) -> Self::Text;
        fn read(text: Self::Text) -> Self;
    }

    impl Written for PathBuf {
        type Text = String;
        fn text(&self) -> String {
            encode(self)
        }
        fn read(text: String) -> Self {
            decode(&text)
        }
    }

    impl Written for String {
        type Text = String;
        fn text(&self) -> String {
            self.clone()
        }
        fn read(text: String) -> Self {
            text
        }
    }

    impl<A: Written, B: Written> Written for (A, B) {
        type Text = (A::Text, B::Text);
        fn text(&self) -> Self::Text {
            (self.0.text(), self.1.text())
        }
        fn read((first, second): Self::Text) -> Self {
            (A::read(first), B::read(second))
        }
    }

    impl<T: Written> Written for Vec<T> {
        type Text = Vec<T::Text>;
        fn text(&self) -> Self::Text {
            self.iter().map(T::text).collect()
        }
        fn read(text: Self::Text) -> Self {
            text.into_iter().map(T::read).collect()
        }
    }

    impl Written for std::sync::Arc<[u8]> {
        type Text = String;
        fn text(&self) -> String {
            use std::fmt::Write;
            self.iter()
                .fold(String::with_capacity(self.len() * 2), |mut text, byte| {
                    let _ = write!(text, "{byte:02x}");
                    text
                })
        }
        fn read(text: String) -> Self {
            text.as_bytes()
                .chunks(2)
                .filter_map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
                .collect()
        }
    }

    impl Written for Option<PathBuf> {
        type Text = Option<Vec<u8>>;
        fn text(&self) -> Self::Text {
            use std::os::unix::ffi::OsStrExt;
            self.as_ref()
                .map(|path| path.as_os_str().as_bytes().to_vec())
        }
        fn read(text: Self::Text) -> Self {
            use std::os::unix::ffi::OsStringExt;
            text.map(|bytes| std::ffi::OsString::from_vec(bytes).into())
        }
    }

    pub fn serialize<T: Written, S: Serializer>(path: &T, to: S) -> Result<S::Ok, S::Error> {
        path.text().serialize(to)
    }

    pub fn deserialize<'de, T: Written, D: Deserializer<'de>>(from: D) -> Result<T, D::Error> {
        T::Text::deserialize(from).map(T::read)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Witness {
    device: u64,
    inode: u64,
    kind: NodeKind,
    mode: u32,
    size: u64,
    modified: Option<std::time::SystemTime>,
    #[serde(with = "written")]
    link: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tree: Option<TreeStamp>,
}

impl Witness {
    fn from_parts(
        meta: &fs::Metadata,
        kind: NodeKind,
        link: Option<PathBuf>,
        tree: Option<TreeStamp>,
    ) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            kind,
            mode: meta.mode() & 0o7777,
            size: if matches!(kind, NodeKind::File | NodeKind::Other) {
                meta.size()
            } else {
                0
            },
            modified: (kind != NodeKind::Symlink)
                .then(|| meta.modified().ok())
                .flatten(),
            link,
            tree,
        }
    }

    fn of(path: &Path) -> Option<Self> {
        let meta = fs::symlink_metadata(path).ok()?;
        let kind = node_kind(&meta);
        let link = (kind == NodeKind::Symlink)
            .then(|| fs::read_link(path).ok())
            .flatten();
        let tree = (kind == NodeKind::Directory)
            .then(|| tree_stamp(path).ok())
            .flatten();
        Some(Self::from_parts(&meta, kind, link, tree))
    }

    fn matches_same(&self, path: &Path) -> bool {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return false;
        };
        let kind = node_kind(&meta);
        if self.kind == NodeKind::Directory {
            return kind == NodeKind::Directory
                && self.device == meta.dev()
                && self.inode == meta.ino()
                && self.mode == meta.mode() & 0o7777
                && self.tree == tree_stamp(path).ok();
        }
        let link = (kind == NodeKind::Symlink)
            .then(|| fs::read_link(path).ok())
            .flatten();
        self.device == meta.dev()
            && self.inode == meta.ino()
            && self.kind == kind
            && self.mode == meta.mode() & 0o7777
            && self.size
                == if matches!(kind, NodeKind::File | NodeKind::Other) {
                    meta.size()
                } else {
                    0
                }
            && self.modified
                == (kind != NodeKind::Symlink)
                    .then(|| meta.modified().ok())
                    .flatten()
            && self.link == link
    }

    fn matches(&self, path: &Path) -> bool {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return false;
        };
        if self.kind == NodeKind::Directory {
            if node_kind(&meta) != NodeKind::Directory || meta.mode() & 0o7777 != self.mode {
                return false;
            }
            if meta.dev() == self.device {
                return self.tree == tree_stamp(path).ok();
            }
            return meta.modified().ok() == self.modified;
        }
        if meta.dev() == self.device && meta.ino() == self.inode {
            return node_kind(&meta) == self.kind;
        }
        if meta.dev() == self.device {
            return false;
        }
        let kind = node_kind(&meta);
        let size = if matches!(kind, NodeKind::File | NodeKind::Other) {
            meta.size()
        } else {
            0
        };
        let modified = (kind != NodeKind::Symlink)
            .then(|| meta.modified().ok())
            .flatten();
        let link = (kind == NodeKind::Symlink)
            .then(|| fs::read_link(path).ok())
            .flatten();
        kind == self.kind
            && meta.mode() & 0o7777 == self.mode
            && size == self.size
            && modified == self.modified
            && link == self.link
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CopyRecord {
    #[serde(with = "written")]
    pub source: PathBuf,
    #[serde(with = "written")]
    pub destination: PathBuf,
    identity: DestinationIdentity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    witness: Option<Witness>,
    #[serde(default, skip_serializing_if = "Vec::is_empty", with = "written")]
    pub(crate) made_dirs: Vec<PathBuf>,
}

impl CopyRecord {
    pub fn unverified(source: PathBuf, destination: PathBuf) -> Self {
        Self {
            source,
            destination,
            identity: DestinationIdentity::Unknown,
            witness: None,
            made_dirs: Vec::new(),
        }
    }

    pub(crate) fn capture(source: &Path, destination: &Path) -> Self {
        let (identity, witness) = capture_destination(destination);
        Self {
            source: source.to_path_buf(),
            destination: destination.to_path_buf(),
            identity,
            witness,
            made_dirs: Vec::new(),
        }
    }

    pub(crate) fn before(source: &Path, destination: &Path) -> Self {
        Self {
            source: source.to_path_buf(),
            destination: destination.to_path_buf(),
            identity: DestinationIdentity::Unknown,
            witness: Witness::of(source),
            made_dirs: Vec::new(),
        }
    }

    pub(crate) fn matches_at(&self, path: &Path) -> bool {
        if let Some(witness) = &self.witness {
            return witness.matches(path);
        }
        read_identity(path)
            .ok()
            .flatten()
            .is_some_and(|identity| identity == self.identity)
    }

    pub(crate) fn source_matches(&self, path: &Path) -> bool {
        self.witness
            .as_ref()
            .is_some_and(|witness| witness.matches_same(path))
    }

    pub(crate) fn same_object(&self, path: &Path) -> bool {
        let Some(witness) = &self.witness else {
            return false;
        };
        fs::symlink_metadata(path).is_ok_and(|meta| {
            meta.dev() == witness.device
                && meta.ino() == witness.inode
                && node_kind(&meta) == witness.kind
        })
    }

    pub(crate) fn has_witness(&self) -> bool {
        self.witness.is_some()
    }

    fn same_file(&self, other: &Self) -> bool {
        match (&self.witness, &other.witness) {
            (Some(a), Some(b)) => (a.device, a.inode) == (b.device, b.inode),
            _ => true,
        }
    }

    pub(crate) fn at(&self, destination: &Path) -> Self {
        Self {
            destination: destination.to_path_buf(),
            ..self.clone()
        }
    }

    pub(crate) fn track(
        source: &Path,
        relocate: impl FnOnce(&Self) -> Result<PathBuf>,
    ) -> Result<Self> {
        let before = source.symlink_metadata().ok();
        let identity = read_identity(source).ok().flatten();
        let destination = relocate(&Self {
            source: source.to_path_buf(),
            destination: source.to_path_buf(),
            identity: identity.clone().unwrap_or(DestinationIdentity::Unknown),
            witness: None,
            made_dirs: Vec::new(),
        })?;
        let same = before
            .zip(destination.symlink_metadata().ok())
            .is_some_and(|(before, after)| unchanged(&before, &after));
        let identity = identity
            .filter(|_| same)
            .unwrap_or(DestinationIdentity::Unknown);
        Ok(Self {
            source: source.to_path_buf(),
            destination,
            identity,
            witness: None,
            made_dirs: Vec::new(),
        })
    }

    fn check(&self) -> Result<Check> {
        Ok(match read_identity(&self.destination)? {
            None => Check::Missing,
            Some(_) if matches!(self.identity, DestinationIdentity::Unknown) => Check::Unverifiable,
            Some(identity)
                if identity == self.identity
                    && self.witness.as_ref().is_none_or(|witness| {
                        witness.kind == NodeKind::Directory || witness.matches(&self.destination)
                    }) =>
            {
                Check::Intact
            }
            Some(_) => Check::Changed,
        })
    }

    fn intact_at(&self, path: &Path) -> bool {
        read_identity(path)
            .ok()
            .flatten()
            .is_some_and(|identity| identity == self.identity)
            && self
                .witness
                .as_ref()
                .is_none_or(|witness| witness.kind == NodeKind::Directory || witness.matches(path))
    }

    fn verify(&self) -> Result<bool> {
        match self.check()? {
            Check::Missing => Ok(false),
            Check::Intact => Ok(true),
            Check::Unverifiable => bail!("the copy cannot be verified"),
            Check::Changed => bail!("the copy changed since it was made"),
        }
    }
}

enum Check {
    Missing,
    Intact,
    Unverifiable,
    Changed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Emptied {
    #[serde(with = "written")]
    path: PathBuf,
    mode: u32,
    #[serde(default)]
    group: Option<u32>,
    #[serde(default)]
    modified: Option<std::time::SystemTime>,
    #[serde(default)]
    attributes: Vec<(Vec<u8>, Vec<u8>)>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct OpReport {
    #[serde(skip_serializing_if = "blank")]
    pub operation: String,
    #[serde(skip_serializing_if = "blank")]
    pub succeeded: usize,
    #[serde(skip_serializing_if = "blank")]
    pub skipped: usize,
    #[serde(skip_serializing_if = "blank")]
    pub replaced: usize,
    #[serde(with = "written", skip_serializing_if = "Vec::is_empty")]
    pub untried: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub again: Option<Box<crate::task::Retry>>,
    #[serde(with = "written", skip_serializing_if = "Vec::is_empty")]
    pub begun: Vec<(PathBuf, PathBuf)>,
    #[serde(with = "written", skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<(PathBuf, String)>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub no_trash: Vec<DeleteTarget>,
    #[serde(with = "written", skip_serializing_if = "Vec::is_empty")]
    pub created: Vec<PathBuf>,
    #[serde(with = "written", skip_serializing_if = "Vec::is_empty")]
    pub completed: Vec<(PathBuf, PathBuf)>,
    #[serde(with = "written", skip_serializing_if = "Vec::is_empty")]
    pub moved: Vec<(PathBuf, PathBuf)>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub emptied: Vec<Emptied>,
    #[serde(with = "written", skip_serializing_if = "Vec::is_empty")]
    pub copied: Vec<(PathBuf, PathBuf)>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub receipts: Vec<CopyRecord>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub trashed: Vec<TrashItem>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub restored: Vec<trash::Restored>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub access: Vec<AccessChange>,
    #[serde(skip_serializing_if = "blank")]
    pub bytes: u64,
    #[serde(skip_serializing_if = "blank")]
    pub items: u64,
    #[serde(skip_serializing_if = "blank")]
    pub cancelled: bool,
    #[serde(skip_serializing_if = "blank")]
    pub suspended: bool,
    #[serde(skip_serializing_if = "blank")]
    pub locked: bool,
    #[serde(skip_serializing_if = "blank")]
    pub elapsed: Duration,
}

fn blank<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

impl OpReport {
    pub(crate) fn absorb(&mut self, part: OpReport) {
        self.succeeded += part.succeeded;
        self.skipped += part.skipped;
        self.replaced += part.replaced;
        self.items += part.items;
        self.bytes += part.bytes;
        self.failed.extend(part.failed);
        self.no_trash.extend(part.no_trash);
        self.created.extend(part.created);
        self.completed.extend(part.completed);
        self.moved.extend(part.moved);
        self.emptied.extend(part.emptied);
        self.copied.extend(part.copied);
        self.receipts.extend(part.receipts);
        self.trashed.extend(part.trashed);
        self.restored.extend(part.restored);
        self.access.extend(part.access);
    }

    pub(crate) fn one() -> Self {
        Self {
            succeeded: 1,
            items: 1,
            ..Self::default()
        }
    }

    pub fn ok(&self) -> bool {
        self.failed.is_empty() && !self.cancelled && !self.suspended
    }

    pub fn copy_records(&self) -> Vec<CopyRecord> {
        self.copied
            .iter()
            .enumerate()
            .map(|(index, (source, destination))| {
                self.receipts
                    .get(index)
                    .filter(|record| &record.source == source && &record.destination == destination)
                    .cloned()
                    .unwrap_or_else(|| CopyRecord::unverified(source.clone(), destination.clone()))
            })
            .collect()
    }

    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.cancelled {
            parts.push("Cancelled".to_string());
        }
        if !self.failed.is_empty() {
            parts.push(format!("{} failed", self.failed.len()));
        }
        if parts.is_empty() {
            let noun = if self.items == 1 { "item" } else { "items" };
            parts.push(format!("{} {noun}", self.items));
        } else if self.items > 0 {
            parts.push(format!("{} done", self.items));
        }
        if self.skipped > 0 {
            parts.push(format!("{} skipped", self.skipped));
        }
        if !self.untried.is_empty() {
            parts.push(format!("{} not started", self.untried.len()));
        }
        parts.join(" · ")
    }
}

pub fn copy(paths: &[PathBuf], destination: &Path, ctx: &OpContext) -> OpReport {
    transfer(paths, destination, false, ctx)
}

pub fn move_paths(paths: &[PathBuf], destination: &Path, ctx: &OpContext) -> OpReport {
    transfer(paths, destination, true, ctx)
}

struct Original {
    path: PathBuf,
    copy: PathBuf,
    found: fs::Metadata,
    copied: fs::Metadata,
}

#[derive(Default)]
struct Tree {
    originals: Vec<Original>,
    links: HashMap<(u64, u64), PathBuf>,
    ancestors: HashSet<(u64, u64)>,
    open: Vec<PathBuf>,
    staying: Vec<PathBuf>,
    resumed: Option<Trust>,
    exact: bool,
    unclean: bool,
}

enum Place {
    Free,
    Whole(fs::Metadata),
    Folder,
    Over(fs::Metadata),
}

struct Transfer<'a> {
    refreshed_ftp: HashSet<gio::glib::GString>,
    ctx: &'a OpContext,
    moving: bool,
    total: u64,
    total_items: u64,
    report: OpReport,
    unflushed: Unflushed,
    earlier: Earlier,
    published: HashSet<PathBuf>,
    passed: Vec<PathBuf>,
    finished_items: u64,
    fit_names: bool,
    batch: Batch<'a>,
}

fn fitted_name(name: &std::ffi::OsStr) -> std::ffi::OsString {
    use std::os::unix::ffi::OsStringExt;
    let mut bytes: Vec<u8> = name
        .as_bytes()
        .iter()
        .map(|&byte| {
            if byte < b' ' || REFUSED_IN_NAMES.contains(&byte) {
                NAME_STAND_IN
            } else {
                byte
            }
        })
        .collect();
    let kept = bytes.iter().rposition(|&byte| byte != b' ');
    bytes.truncate(kept.map_or(0, |last| last + 1));
    match bytes.last_mut() {
        Some(last) if *last == b'.' => *last = NAME_STAND_IN,
        Some(_) => {}
        None => bytes.push(NAME_STAND_IN),
    }
    std::ffi::OsString::from_vec(bytes)
}

fn arriving_name(source: &Path) -> Option<std::ffi::OsString> {
    trash::name_before(source).or_else(|| source.file_name().map(ToOwned::to_owned))
}

fn transfer(paths: &[PathBuf], destination: &Path, moving: bool, ctx: &OpContext) -> OpReport {
    if paths.iter().any(|p| is_remote(p)) || is_remote(destination) {
        return gio_transfer(paths, destination, moving, ctx);
    }
    let start = Instant::now();
    let mut job = Transfer::new(ctx, moving);
    job.fit_names = ctx.refuses_names(destination);
    let landed = |(_, to): &&(PathBuf, PathBuf)| to.parent() == Some(destination);
    let landed: Vec<_> = job.report.moved.iter().filter(landed).cloned().collect();
    job.report.completed.extend(landed);
    if !destination.is_dir() {
        job.report
            .failed
            .push((destination.into(), "destination is not a folder".into()));
        return job.report;
    }
    if !moving {
        let mut stored = 0u64;
        for path in paths {
            let work = estimate_work(path, ctx);
            job.total = job.total.saturating_add(work.bytes);
            job.total_items = job.total_items.saturating_add(work.items);
            let held = job.earlier.stored(path);
            if held > 0
                || arriving_name(path)
                    .is_some_and(|name| destination.join(name).symlink_metadata().is_err())
            {
                stored = stored.saturating_add(work.stored.saturating_sub(held));
            }
        }
        if let Err(e) = ensure_room(destination, stored) {
            job.report
                .failed
                .extend(paths.first().map(|path| (path.clone(), format!("{e:#}"))));
            job.report.untried = paths.iter().skip(1).cloned().collect();
            return job.report;
        }
    }
    let mut taken = HashSet::new();
    for (index, source) in paths.iter().enumerate() {
        let Some(name) = arriving_name(source) else {
            job.report
                .failed
                .push((source.clone(), "has no file name".into()));
            continue;
        };
        let mut wanted = destination.join(job.fit(&name));
        if source.file_name() != Some(&name) {
            wanted = unused_path(&wanted, |path| taken.contains(path));
        }
        taken.insert(wanted.clone());
        let failures = job.report.failed.len();
        let result = job.item(source, &wanted, true, false);
        if job.batch.has_children() {
            job.land_batch();
        }
        if let Err(e) = result {
            if ctx.halt(&mut job.report) {
                break;
            }
            let repeats = stops_everything(&e) || !destination.is_dir();
            job.report.failed.push((source.clone(), format!("{e:#}")));
            if repeats {
                job.report.untried = paths[index + 1..].to_vec();
                break;
            }
        } else if !job.batch.holds(source)
            && !job.report.failed[failures..]
                .iter()
                .any(|(item, _)| item.starts_with(source))
            && !job.report.suspended
            && !job.report.cancelled
        {
            job.done(source);
        }
    }
    job.finish(start, destination)
}

impl<'a> Transfer<'a> {
    fn new(ctx: &'a OpContext, moving: bool) -> Self {
        let mut earlier = ctx.earlier();
        let mut report = OpReport {
            operation: if moving { "Move" } else { "Copy" }.into(),
            ..Default::default()
        };
        let mut published = HashSet::new();
        let mut passed = Vec::new();
        for record in std::mem::take(&mut earlier.copied) {
            if !matches!(record.check(), Ok(Check::Intact)) {
                continue;
            }
            let (source, target) = (record.source.clone(), record.destination.clone());
            published.insert(source.clone());
            report.copied.push((source, target.clone()));
            report.created.push(target);
            report.receipts.push(record);
        }
        report.moved = std::mem::take(&mut earlier.moved);
        published.extend(report.moved.iter().map(|(from, _)| from.clone()));
        report.succeeded = report.copied.len() + report.moved.len();
        report.items = report.succeeded as u64;
        for (item, part) in std::mem::take(&mut earlier.parts) {
            if part.skipped > 0 {
                passed.push(item);
            }
            report.absorb(part);
        }
        Self {
            ctx,
            moving,
            refreshed_ftp: HashSet::new(),
            total: 0,
            total_items: report.items,
            report,
            unflushed: Unflushed::default(),
            earlier,
            published,
            passed,
            finished_items: 0,
            fit_names: false,
            batch: Batch::new(ctx),
        }
    }

    fn fit(&self, name: &std::ffi::OsStr) -> std::ffi::OsString {
        if self.fit_names {
            fitted_name(name)
        } else {
            name.to_owned()
        }
    }

    fn stays(&self, source: &Path, skipped: usize) -> bool {
        self.report.skipped != skipped || self.passed.iter().any(|path| path.starts_with(source))
    }

    fn check(&self) -> Result<()> {
        anyhow::ensure!(self.ctx.wait_here(), STOPPED);
        Ok(())
    }

    fn done(&self, source: &Path) {
        self.ctx.done(source);
        if self.unflushed.settled() {
            let _ = self.ctx.note(Journal::flushed);
        }
    }

    fn finish(mut self, start: Instant, destination: &Path) -> OpReport {
        self.land_batch();
        if let Err(e) = self.unflushed.settle() {
            self.report
                .failed
                .push((destination.into(), format!("{e:#}")));
        } else {
            let _ = self.ctx.note(Journal::flushed);
        }
        self.report.elapsed = start.elapsed();
        self.report
    }

    fn item(&mut self, source: &Path, wanted: &Path, top: bool, exact: bool) -> Result<()> {
        self.check()?;
        if self.published.remove(source) || self.ctx.finished(source) {
            return Ok(());
        }
        if self.batch.full()
            || [source, wanted]
                .into_iter()
                .any(|path| self.batch.waits_on(path))
        {
            self.land_batch();
            self.check()?;
        }
        let meta = source.symlink_metadata()?;
        let parent = wanted.parent().context("missing destination folder")?;
        if let Some(landing) = self.earlier.landings.remove(source)
            && self.finish_landing(source, &meta, &landing)?
        {
            let Landing {
                target, replaces, ..
            } = landing;
            self.arrived(source, target, None, (top, exact, replaces));
            return Ok(());
        }
        if meta.is_dir() {
            let folder = source.canonicalize()?;
            if parent.canonicalize()?.starts_with(&folder) {
                bail!("cannot transfer a folder into itself");
            }
            if self.moving && top && crate::mounts::MountTable::read()?.contains_mount(&folder) {
                bail!("unmount the volumes inside this folder before moving it");
            }
        }
        let mut target = wanted.to_owned();
        let mut replaced = None;
        let mut replace = false;
        let mut place = None;
        let mut resumed = None;
        if let Some(filling) = self.earlier.filling.remove(source)
            && filling.target.parent() == Some(parent)
        {
            let trust = if filling.replaces {
                Trust::Compare
            } else {
                filling.trust
            };
            place = match filling.target.symlink_metadata() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Some(Place::Free),
                found => self
                    .standing(source, &meta, &filling.target, found?, trust)?
                    .filter(|place| !(filling.replaces && matches!(place, Place::Over(_)))),
            };
            if place.is_some() {
                target.clone_from(&filling.target);
                replace = filling.replaces;
                resumed = Some(trust);
            }
        }
        match wanted.symlink_metadata() {
            _ if place.is_some() => {}
            Ok(dest) => {
                if exact {
                    bail!("the destination already exists");
                }
                let both_dirs = meta.is_dir() && dest.is_dir();
                let choice = if same_file(source, wanted) {
                    if self.moving {
                        ConflictChoice::Skip
                    } else {
                        ConflictChoice::KeepBoth
                    }
                } else {
                    self.ctx.resolve(Conflict {
                        source: source.into(),
                        destination: wanted.into(),
                        is_dir: both_dirs,
                        top_level: top,
                    })
                };
                self.check()?;
                let writes = choice == ConflictChoice::KeepBoth
                    || choice == ConflictChoice::Replace && !dest.is_dir();
                if writes && !self.moving {
                    ensure_room(parent, estimate_work(source, self.ctx).stored)?;
                }
                match choice {
                    ConflictChoice::Skip => {
                        let part = OpReport {
                            skipped: 1,
                            ..Default::default()
                        };
                        self.ctx.part(source, part, &mut self.report);
                        return Ok(());
                    }
                    ConflictChoice::KeepBoth => target = unique_target(wanted, meta.is_dir()),
                    ConflictChoice::Merge if both_dirs => {
                        if !unchanged(&dest, &wanted.symlink_metadata()?)
                            || !unchanged(&meta, &source.symlink_metadata()?)
                        {
                            bail!("the folders changed during the merge");
                        }
                        if source.canonicalize()?.starts_with(wanted.canonicalize()?) {
                            bail!("cannot merge a folder into its ancestor");
                        }
                        let skipped = self.report.skipped;
                        for child in fs::read_dir(source)? {
                            let child = child?;
                            self.item(
                                &child.path(),
                                &wanted.join(self.fit(&child.file_name())),
                                false,
                                false,
                            )?;
                        }
                        if self.moving && !self.stays(source, skipped) {
                            anyhow::ensure!(
                                same_identity(&meta, &source.symlink_metadata()?),
                                "the source changed during the merge"
                            );
                            let mut part = OpReport {
                                emptied: vec![Emptied::capture(source, &meta)?],
                                ..Default::default()
                            };
                            if top {
                                part.completed.push((source.into(), wanted.into()));
                            }
                            self.ctx
                                .expect(source, (Some(source), wanted), part.clone())?;
                            fs::remove_dir(source)?;
                            self.report.absorb(part);
                        }
                        return Ok(());
                    }
                    ConflictChoice::Merge => bail!("only folders can be merged"),
                    ConflictChoice::Replace if dest.is_dir() => {
                        bail!("cannot replace an existing folder")
                    }
                    ConflictChoice::Replace => replaced = Some(dest),
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        self.check()?;
        anyhow::ensure!(
            unchanged(&meta, &source.symlink_metadata()?),
            "the source changed during the transfer"
        );
        replace |= replaced.is_some();
        let renamed = if self.moving && place.is_none() && !(replace && meta.is_dir()) {
            if let Some(original) = &replaced {
                still_there(original, &target)?;
            }
            self.check()?;
            anyhow::ensure!(
                unchanged(&meta, &source.symlink_metadata()?),
                "the source changed during the move"
            );
            self.note_moved(source, &target, replace)?;
            match publish(source, &target, replace) {
                Ok(()) => true,
                Err(e) if crosses_devices(&e) => {
                    let work = estimate_work(source, self.ctx);
                    ensure_room(parent, work.stored)?;
                    self.add_work(work);
                    false
                }
                Err(e) => return Err(e.into()),
            }
        } else {
            if self.moving {
                self.add_work(estimate_work(source, self.ctx));
            }
            false
        };
        if renamed {
            anyhow::ensure!(
                same_identity(&meta, &target.symlink_metadata()?),
                "the destination changed during the move"
            );
            self.report.items += 1;
            self.progress(source);
            self.arrived(source, target, None, (top, exact, replace));
            return Ok(());
        }
        let place = place.unwrap_or_else(|| replaced.map_or(Place::Free, Place::Over));
        let destination = open_folder(parent)?;
        let above = destination.metadata()?;
        let small = !self.moving
            && !exact
            && replace
            && self.ctx.replace_all.load(Ordering::Acquire)
            && !self.ctx.journal.as_ref().is_some_and(Journal::resumed)
            && meta.is_file()
            && meta.len() <= batch::FILE_BYTES
            && matches!(place, Place::Over(_));
        if !small || !self.batch.fits(above.dev(), meta.len()) {
            self.land_batch();
            self.check()?;
        }
        self.unflushed.begin(&destination)?;
        self.ctx
            .note(|journal| journal.filling(source, &target, replace))?;
        if small
            && self.unflushed.together()
            && self.batch.accepts(&destination)
            && let Place::Over(old) = &place
        {
            let (draft, copied) = self.write_draft(source, &meta, &target)?;
            self.report.items += 1;
            self.progress(source);
            self.batch.push(Staged {
                copied,
                draft,
                source: source.into(),
                target,
                old: old.clone(),
                meta,
                above,
                top,
            });
            return Ok(());
        }
        let mut tree = Tree {
            ancestors: HashSet::from([(above.dev(), above.ino())]),
            resumed,
            exact,
            ..Default::default()
        };
        let (base_items, base_bytes) = (self.report.items, self.report.bytes);
        let copied = match place {
            Place::Over(old) if meta.is_dir() => self.folder_over(source, &target, &old, &mut tree),
            place => self.copy_new(source, &target, &mut tree, Some(place)),
        }
        .and_then(|()| {
            self.verify_move(&tree)?;
            anyhow::ensure!(
                same_identity(&above, &parent.metadata()?),
                "the destination folder changed during the transfer"
            );
            anyhow::ensure!(
                unchanged(&meta, &source.symlink_metadata()?),
                "the source changed during the transfer"
            );
            Ok(())
        });
        if let Err(e) = copied {
            if self.ctx.resting() {
                return Err(e);
            }
            if exact {
                take_back(&tree);
                (self.report.items, self.report.bytes) = (base_items, base_bytes);
            }
            for folder in tree.open.iter().rev() {
                let _ = fs::remove_dir(folder);
            }
            if meta.is_dir() && !replace && !exact {
                self.keep_finished(source, &target, tree.unclean);
            }
            return Err(e);
        }
        if self.moving {
            self.remove_originals(source, &target, &destination, &tree, replace)?;
        } else {
            self.unflushed.add_folder(parent, &destination)?;
        }
        let mut receipt = None;
        if !self.moving && !replace {
            let copy = if tree.unclean {
                CopyRecord::unverified(source.into(), target.clone())
            } else {
                CopyRecord::capture(source, &target)
            };
            self.ctx.note(|journal| journal.copied(&copy))?;
            receipt = Some(copy);
        }
        self.arrived(source, target, receipt, (top, exact, replace));
        Ok(())
    }

    fn land_batch(&mut self) {
        let staged = self.batch.take();
        if staged.is_empty() {
            return;
        }
        let synced = if staged.len() > 1
            && staged
                .iter()
                .all(|entry| entry.copied.dev() == entry.above.dev())
            && self.ctx.wait_here()
        {
            self.unflushed
                .sync_batch(&staged[0].draft.file)
                .map_err(|e| format!("{e:#}"))
        } else {
            Ok(false)
        };
        for mut entry in staged {
            let landed = if self.ctx.wait_here() {
                match &synced {
                    Ok(synced) => self
                        .land_staged(&mut entry, *synced)
                        .map_err(|e| Some(format!("{e:#}"))),
                    Err(e) => Err(Some(e.clone())),
                }
            } else {
                self.ctx.halt(&mut self.report);
                Err(None)
            };
            match landed {
                Ok(folder) => {
                    let Staged {
                        source,
                        target,
                        draft,
                        top,
                        ..
                    } = entry;
                    let parent = target.parent().unwrap_or(&target);
                    let flushed = self
                        .unflushed
                        .add(&source, draft.file)
                        .and_then(|()| self.unflushed.add_folder(parent, &folder));
                    self.arrived(&source, target, None, (top, false, true));
                    if let Err(e) = flushed {
                        self.report.failed.push((source, format!("{e:#}")));
                        continue;
                    }
                    if top {
                        self.done(&source);
                    }
                }
                Err(error) => {
                    self.report.items -= 1;
                    self.report.bytes = self.report.bytes.saturating_sub(entry.meta.len());
                    if let Some(error) = error {
                        self.report.failed.push((entry.source.clone(), error));
                    }
                    entry.discard(self.ctx);
                }
            }
        }
    }

    fn land_staged(&self, staged: &mut Staged, synced: bool) -> Result<fs::File> {
        let Staged {
            source,
            target,
            draft,
            copied,
            meta,
            old,
            above,
            ..
        } = staged;
        if !synced {
            flush::flush(target, &draft.file)?;
        }
        still_there(old, target)?;
        let folder = open_folder(target.parent().context("missing destination folder")?)?;
        anyhow::ensure!(
            same_identity(above, &folder.metadata()?),
            "the destination folder changed during the transfer"
        );
        anyhow::ensure!(
            unchanged(meta, &source.symlink_metadata()?),
            "the source changed during the transfer"
        );
        let found = match draft.path() {
            Some(path) => path.symlink_metadata()?,
            None => draft.file.metadata()?,
        };
        anyhow::ensure!(
            unchanged(copied, &found),
            "the partial copy changed during the transfer"
        );
        draft.land(&Spot::at(target), true, source, self.ctx)?;
        Ok(folder)
    }

    fn add_work(&mut self, work: Work) {
        self.total = self.total.saturating_add(work.bytes);
        self.total_items = self.report.items.saturating_add(work.items);
    }

    fn keep_finished(&mut self, source: &Path, target: &Path, unclean: bool) {
        let filled = fs::read_dir(target).is_ok_and(|mut inside| inside.next().is_some());
        if filled {
            let copy = if unclean {
                CopyRecord::unverified(source.into(), target.into())
            } else {
                CopyRecord::capture(source, target)
            };
            self.report.copied.push((source.into(), target.into()));
            self.report.receipts.push(copy);
            self.report.created.push(target.into());
            self.report.begun.push((source.into(), target.into()));
        }
    }

    fn folder_over(
        &mut self,
        source: &Path,
        target: &Path,
        old: &fs::Metadata,
        tree: &mut Tree,
    ) -> Result<()> {
        let parent = target.parent().context("missing destination folder")?;
        let (folder, trust) = match self.earlier.partial(source, parent) {
            Some((folder, trust)) if folder.is_dir() => (folder, trust),
            _ => (draft::folder_for(target, source, self.ctx)?, Trust::Compare),
        };
        tree.resumed = Some(trust);
        let swapped = self
            .copy_new(source, &folder, tree, Some(Place::Folder))
            .and_then(|()| {
                self.verify_move(tree)?;
                self.unflushed.settle()?;
                still_there(old, target)?;
                let claim = Claim::Inode(old.ino());
                self.ctx
                    .note(|journal| journal.partial(&folder, source, claim))?;
                exchange(&folder, target)
            });
        if swapped.is_err() && self.ctx.resting() {
            return swapped;
        }
        crate::safe_fs::remove_whole(&folder)?;
        self.ctx.settled(&folder);
        swapped?;
        for original in &mut tree.originals {
            if let Ok(within) = original.copy.strip_prefix(&folder) {
                original.copy = joined(target, within);
            }
        }
        tree.open.clear();
        Ok(())
    }

    fn remove_originals(
        &mut self,
        source: &Path,
        target: &Path,
        destination: &fs::File,
        tree: &Tree,
        replaces: bool,
    ) -> Result<()> {
        let durable = self
            .unflushed
            .settle()?
            .folder(&self.unflushed, destination)?;
        self.ctx.note(|journal| {
            let landing = Landing {
                target: target.to_owned(),
                inode: target.symlink_metadata()?.ino(),
                replaces,
            };
            journal.landing(source, landing)
        })?;
        for original in &tree.originals {
            verify_published(original)?;
            let (path, found) = (&original.path, &original.found);
            let current = path.symlink_metadata()?;
            let same = if found.is_dir() {
                same_identity(found, &current)
            } else {
                unchanged(found, &current)
            };
            anyhow::ensure!(same, "{} changed during the move", path.display());
            if !tree.staying.iter().any(|stays| stays.starts_with(path)) {
                durable.remove(&self.unflushed, path, found.is_dir())?;
            }
        }
        Ok(())
    }

    fn finish_landing(
        &mut self,
        source: &Path,
        meta: &fs::Metadata,
        landing: &Landing,
    ) -> Result<bool> {
        let target = &landing.target;
        let parent = target.parent().context("missing destination folder")?;
        let arrived = target.symlink_metadata().is_ok_and(|found| {
            found.ino() == landing.inode && found.file_type() == meta.file_type()
        });
        if !arrived {
            return Ok(false);
        }
        let mut leaving = Vec::new();
        for entry in walkdir::WalkDir::new(source).contents_first(true) {
            self.check()?;
            let path = entry?.into_path();
            let mut copy = target.clone();
            for name in path.strip_prefix(source)? {
                copy.push(self.fit(name));
            }
            let found = path.symlink_metadata()?;
            anyhow::ensure!(
                same_contents(&path, &copy)?,
                "{} changed during the move",
                path.display()
            );
            leaving.push((path, found));
        }
        let folder = open_folder(parent)?;
        self.unflushed.begin(&folder)?;
        let durable = self.unflushed.settle()?.folder(&self.unflushed, &folder)?;
        for (path, found) in leaving {
            let current = path.symlink_metadata()?;
            anyhow::ensure!(
                same_identity(&found, &current) && (found.is_dir() || unchanged(&found, &current)),
                "{} changed during the move",
                path.display()
            );
            durable.remove(&self.unflushed, &path, found.is_dir())?;
            self.report.items += 1;
        }
        self.progress(source);
        Ok(true)
    }

    fn arrived(
        &mut self,
        source: &Path,
        target: PathBuf,
        receipt: Option<CopyRecord>,
        (top, exact, replace): (bool, bool, bool),
    ) {
        self.report.succeeded += 1;
        if top && self.moving && !exact {
            self.report.completed.push((source.into(), target.clone()));
        }
        if replace {
            self.report.copied.retain(|(_, to)| *to != target);
            self.report.moved.retain(|(_, to)| *to != target);
            self.report.receipts.retain(|r| r.destination != target);
            self.report.replaced += 1;
            if !self.moving {
                self.report.created.push(target.clone());
            }
            let part = OpReport {
                succeeded: 1,
                items: 1,
                replaced: 1,
                created: (!self.moving).then(|| target.clone()).into_iter().collect(),
                completed: (top && self.moving)
                    .then(|| (source.into(), target))
                    .into_iter()
                    .collect(),
                ..Default::default()
            };
            let _ = self.ctx.note(|journal| journal.part(source, None, &part));
            return;
        }
        if self.moving {
            self.report.moved.push((source.into(), target));
        } else {
            self.report.copied.push((source.into(), target.clone()));
            if let Some(receipt) = receipt {
                self.report.receipts.push(receipt);
            }
            self.report.created.push(target);
        }
    }

    fn standing(
        &self,
        source: &Path,
        meta: &fs::Metadata,
        target: &Path,
        found: fs::Metadata,
        trust: Trust,
    ) -> Result<Option<Place>> {
        if found.file_type() != meta.file_type() {
            return Ok(None);
        }
        if meta.is_dir() {
            return Ok(Some(Place::Folder));
        }
        if !meta.is_file() {
            let same = meta.is_symlink() && fs::read_link(source)? == fs::read_link(target)?;
            return Ok(same.then_some(Place::Whole(found)));
        }
        let untouched = self
            .earlier
            .noted
            .is_some_and(|noted| status_changed(&found) < noted);
        let ours = untouched && meta.modified()? == found.modified()?;
        let trusted = ours && matches!(trust, Trust::Before(_));
        if meta.len() == found.len() && (trusted || self.same_bytes(source, target)?) {
            return Ok(Some(Place::Whole(found)));
        }
        Ok(ours.then_some(Place::Over(found)))
    }

    fn same_bytes(&self, path: &Path, copy: &Path) -> Result<bool> {
        let mut from = io::BufReader::with_capacity(COMPARE_CHUNK, fs::File::open(path)?);
        let mut to = io::BufReader::with_capacity(COMPARE_CHUNK, fs::File::open(copy)?);
        loop {
            self.check()?;
            let (left, right) = (from.fill_buf()?, to.fill_buf()?);
            let size = left.len().min(right.len());
            if left[..size] != right[..size] {
                return Ok(false);
            }
            if size == 0 {
                return Ok(left.len() == right.len());
            }
            from.consume(size);
            to.consume(size);
        }
    }

    fn clash(
        &mut self,
        source: &Path,
        target: &mut PathBuf,
        found: fs::Metadata,
        tree: &mut Tree,
    ) -> Result<Option<Place>> {
        anyhow::ensure!(!tree.exact, "the destination already exists");
        let choice = self.ctx.resolve(Conflict {
            source: source.into(),
            destination: target.clone(),
            is_dir: false,
            top_level: false,
        });
        self.check()?;
        match choice {
            ConflictChoice::Skip => {
                let part = OpReport {
                    skipped: 1,
                    ..Default::default()
                };
                self.ctx.part(source, part, &mut self.report);
                tree.staying.push(source.into());
                tree.unclean = true;
                Ok(None)
            }
            ConflictChoice::Replace if !found.is_dir() && !source.is_dir() => {
                Ok(Some(Place::Over(found)))
            }
            ConflictChoice::KeepBoth => {
                *target = unique_target(target, source.is_dir());
                tree.unclean = true;
                Ok(Some(Place::Free))
            }
            _ => bail!("cannot replace {}", target.display()),
        }
    }

    fn copy_new(
        &mut self,
        source: &Path,
        target: &Path,
        tree: &mut Tree,
        place: Option<Place>,
    ) -> Result<()> {
        self.check()?;
        let meta = source.symlink_metadata()?;
        let key = (meta.dev(), meta.ino());
        let mut target = target.to_owned();
        let place = match (place, tree.resumed) {
            (Some(place), _) => place,
            (None, None) => Place::Free,
            (None, Some(trust)) => match target.symlink_metadata() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Place::Free,
                found => {
                    let found = found?;
                    let standing = self.standing(source, &meta, &target, found.clone(), trust)?;
                    match standing {
                        Some(place) => place,
                        None => match self.clash(source, &mut target, found, tree)? {
                            Some(place) => place,
                            None => return Ok(()),
                        },
                    }
                }
            },
        };
        let shares = meta.is_file() && meta.nlink() > 1;
        let copied = if let Place::Whole(found) = place {
            if meta.is_file() {
                self.unflushed.add(source, fs::File::open(&target)?)?;
                self.report.bytes = self.report.bytes.saturating_add(meta.len());
            }
            found
        } else if meta.is_symlink() {
            let points_to = fs::read_link(source)?;
            if let Place::Over(old) = &place {
                still_there(old, &target)?;
                draft::link_over(&points_to, &target, source, self.ctx)?;
            } else {
                std::os::unix::fs::symlink(points_to, &target)?;
            }
            target.symlink_metadata()?
        } else if shares
            && matches!(place, Place::Free)
            && let Some(existing) = tree.links.get(&key)
            && fs::hard_link(existing, &target).is_ok()
        {
            self.report.bytes = self.report.bytes.saturating_add(meta.len());
            target.symlink_metadata()?
        } else if meta.is_dir() {
            anyhow::ensure!(
                tree.ancestors.insert(key),
                "folder loop at {}",
                source.display()
            );
            self.copy_folder(source, &meta, &target, tree, &place)?
        } else if meta.is_file() {
            self.copy_file(source, &meta, &target, &place)?
        } else {
            bail!("cannot copy special file {}", source.display());
        };
        if shares {
            tree.links.entry(key).or_insert_with(|| target.clone());
        }
        if self.moving || tree.exact {
            tree.originals.push(Original {
                path: source.into(),
                copy: target,
                found: meta,
                copied,
            });
        }
        self.report.items += 1;
        self.progress(source);
        Ok(())
    }

    fn copy_folder(
        &mut self,
        source: &Path,
        meta: &fs::Metadata,
        target: &Path,
        tree: &mut Tree,
        place: &Place,
    ) -> Result<fs::Metadata> {
        if !matches!(place, Place::Folder) {
            fs::DirBuilder::new().mode(OWNER_ONLY).create(target)?;
        } else if target.symlink_metadata()?.mode() & OWNER_ONLY != OWNER_ONLY {
            crate::safe_fs::make_writable(target)?;
        }
        tree.open.push(target.to_owned());
        let mut names = HashSet::new();
        for child in fs::read_dir(source)? {
            let child = child?;
            let name = self.fit(&child.file_name());
            let (source, mut to) = (child.path(), target.join(&name));
            let mut place = None;
            if !names.insert(name)
                && let Ok(found) = to.symlink_metadata()
            {
                let unclean = tree.unclean;
                place = self.clash(&source, &mut to, found, tree)?;
                if place.is_none() {
                    continue;
                }
                tree.unclean = unclean;
            }
            if let Some(taken) = to.file_name() {
                names.insert(taken.to_owned());
            }
            self.copy_new(&source, &to, tree, place)?;
        }
        if let Ok(entries) = fs::read_dir(target)
            && entries
                .flatten()
                .any(|entry| !names.contains(&entry.file_name()))
        {
            tree.unclean = true;
        }
        tree.ancestors.remove(&(meta.dev(), meta.ino()));
        let original = fs::File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(source)?;
        anyhow::ensure!(
            unchanged(meta, &original.metadata()?),
            "source folder changed during copy"
        );
        let folder = fs::File::open(target)?;
        let copied = self.dress(&original, &folder, meta)?;
        self.unflushed.add(source, folder)?;
        tree.open.pop();
        Ok(copied)
    }

    fn copy_file(
        &mut self,
        source: &Path,
        meta: &fs::Metadata,
        target: &Path,
        place: &Place,
    ) -> Result<fs::Metadata> {
        let before = self.report.bytes;
        let (mut draft, copied) = self.write_draft(source, meta, target)?;
        let landed = self.check().and_then(|()| {
            if let Place::Over(old) = place {
                draft.file.sync_all()?;
                still_there(old, target)?;
            }
            let replace = matches!(place, Place::Over(_));
            draft.land(&Spot::at(target), replace, source, self.ctx)?;
            Ok(())
        });
        if let Err(e) = landed {
            self.report.bytes = before;
            if !self.ctx.resting() {
                draft.discard(rustix::fs::CWD, self.ctx);
            }
            return Err(e);
        }
        self.unflushed.add(source, draft.file)?;
        Ok(copied)
    }

    fn write_draft(
        &mut self,
        source: &Path,
        meta: &fs::Metadata,
        target: &Path,
    ) -> Result<(Draft, fs::Metadata)> {
        let mut input = fs::File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(source)?;
        if !unchanged(meta, &input.metadata()?) {
            bail!("source changed during copy");
        }
        let spot = Spot::at(target);
        let mode = (meta.mode() & PERMISSIONS) | OWNER_WRITES;
        let (mut draft, offset) = match self.earlier_draft(source, target, &input, meta)? {
            Some(earlier) => earlier,
            None => (
                Draft::begin(&spot, (meta.len(), mode), source, self.ctx)?,
                0,
            ),
        };
        let before = self.report.bytes;
        let written = self
            .fill(source, meta, &mut input, &mut draft.file, offset)
            .and_then(|()| self.dress(&input, &draft.file, meta));
        match written {
            Ok(copied) => Ok((draft, copied)),
            Err(e) => {
                self.report.bytes = before;
                if !self.ctx.resting() {
                    draft.discard(rustix::fs::CWD, self.ctx);
                }
                Err(e)
            }
        }
    }

    fn earlier_draft(
        &mut self,
        source: &Path,
        target: &Path,
        input: &fs::File,
        meta: &fs::Metadata,
    ) -> Result<Option<(Draft, u64)>> {
        let parent = target.parent().context("missing destination folder")?;
        let Some((path, trust)) = self.earlier.partial(source, parent) else {
            return Ok(None);
        };
        if !crate::safe_fs::is_plain_file(&path) {
            return Ok(None);
        }
        crate::safe_fs::make_writable(&path)?;
        let file = fs::File::options().read(true).write(true).open(&path)?;
        let offset = self.kept_bytes(input, meta, &file, trust)?;
        file.set_len(offset)?;
        Ok(Some((Draft::resumed(file, path), offset)))
    }

    fn dress(&self, from: &fs::File, to: &fs::File, meta: &fs::Metadata) -> Result<fs::Metadata> {
        use std::os::unix::fs::PermissionsExt;
        copy_attributes(from, to, self.moving)?;
        if let Ok(time) = meta.modified() {
            let _ = to.set_modified(time);
        }
        let kept = if meta.is_dir() {
            FOLDER_PERMISSIONS
        } else {
            PERMISSIONS
        };
        let dressed = to.metadata()?;
        if dressed.mode() & kept == meta.mode() & kept {
            return Ok(dressed);
        }
        to.set_permissions(fs::Permissions::from_mode(meta.mode() & kept))?;
        Ok(to.metadata()?)
    }

    fn fill(
        &mut self,
        source: &Path,
        meta: &fs::Metadata,
        input: &mut fs::File,
        output: &mut fs::File,
        mut offset: u64,
    ) -> Result<()> {
        use rustix::fs::{SeekFrom, seek};
        ensure_fits(output, meta.len())?;
        if offset > 0 {
            input.seek(io::SeekFrom::Start(offset))?;
            output.seek(io::SeekFrom::Start(offset))?;
            self.report.bytes = self.report.bytes.saturating_add(offset);
            self.progress(source);
        }
        let sparse = meta.blocks().saturating_mul(STAT_BLOCK) < meta.len();
        let mut steady = SteadyWriter::from(offset);
        let mut data_end = 0;
        loop {
            self.check()?;
            let mut limit = COPY_CHUNK;
            if !sparse && offset < meta.len() {
                limit = limit.min(meta.len() - offset);
            } else if !sparse && offset > 0 {
                break;
            }
            if sparse {
                if offset == meta.len() {
                    output.set_len(offset)?;
                    break;
                }
                if offset >= data_end {
                    let next = match seek(&*input, SeekFrom::Data(offset)) {
                        Ok(next) => next,
                        Err(rustix::io::Errno::NXIO) => meta.len(),
                        Err(e) => return Err(e.into()),
                    };
                    if next > offset {
                        let skip = (next - offset).min(COPY_CHUNK);
                        offset += skip;
                        seek(&*output, SeekFrom::Start(offset))?;
                        self.report.bytes = self.report.bytes.saturating_add(skip);
                        self.progress(source);
                        continue;
                    }
                    data_end = seek(&*input, SeekFrom::Hole(offset))?.min(meta.len());
                    anyhow::ensure!(data_end > offset, "source changed during copy");
                    seek(&*input, SeekFrom::Start(offset))?;
                }
                limit = limit.min(data_end - offset);
            }
            let copied = io::copy(&mut input.by_ref().take(limit), output)?;
            offset += copied;
            self.report.bytes = self.report.bytes.saturating_add(copied);
            if copied < limit {
                break;
            }
            steady.wrote(output, offset)?;
            self.progress(source);
        }
        if (self.moving || sparse) && offset != meta.len() {
            bail!("source size changed during transfer")
        }
        if !unchanged(meta, &input.metadata()?) {
            bail!("source changed during copy");
        }
        Ok(())
    }

    fn note_moved(&self, source: &Path, target: &Path, replace: bool) -> Result<()> {
        if !replace {
            self.ctx.note(|journal| journal.moved(source, target))?;
        }
        Ok(())
    }

    fn kept_bytes(
        &self,
        input: &fs::File,
        meta: &fs::Metadata,
        output: &fs::File,
        trust: Trust,
    ) -> Result<u64> {
        use std::os::unix::fs::FileExt;
        let staged = output.metadata()?.len();
        if staged > meta.len() {
            return Ok(0);
        }
        let changed = meta.ctime().max(meta.mtime()).max(0) as u64;
        if matches!(trust, Trust::Before(started) if changed + TRUST_MARGIN < started) {
            return Ok(staged);
        }
        let (mut from, mut to) = (vec![0; COMPARE_CHUNK], vec![0; COMPARE_CHUNK]);
        let mut offset = 0;
        while offset < staged {
            self.check()?;
            let size = (staged - offset).min(COMPARE_CHUNK as u64) as usize;
            input.read_exact_at(&mut from[..size], offset)?;
            if output.read_exact_at(&mut to[..size], offset).is_err() || from[..size] != to[..size]
            {
                break;
            }
            offset += size as u64;
        }
        Ok(offset)
    }

    fn verify_move(&self, tree: &Tree) -> Result<()> {
        if !self.moving {
            return Ok(());
        }
        for original in &tree.originals {
            verify_published(original)?;
            anyhow::ensure!(
                unchanged(&original.found, &original.path.symlink_metadata()?),
                "{} changed during the move",
                original.path.display()
            );
        }
        Ok(())
    }

    fn progress(&self, source: &Path) {
        self.ctx.report(Progress {
            operation: self.report.operation.clone(),
            current: source.into(),
            done_items: self.report.items,
            total_items: self.total_items,
            done_bytes: self.report.bytes,
            total_bytes: self.total,
            ..Default::default()
        });
    }
}

fn open_folder(path: &Path) -> io::Result<fs::File> {
    fs::File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(path)
}

fn joined(folder: &Path, within: &Path) -> PathBuf {
    if within.as_os_str().is_empty() {
        folder.to_owned()
    } else {
        folder.join(within)
    }
}

fn still_there(expected: &fs::Metadata, target: &Path) -> Result<()> {
    anyhow::ensure!(
        unchanged(expected, &target.symlink_metadata()?),
        "the destination changed during the transfer"
    );
    Ok(())
}

fn take_back(tree: &Tree) {
    for Original { copy, copied, .. } in &tree.originals {
        let Ok(found) = copy.symlink_metadata() else {
            continue;
        };
        if found.is_dir() {
            let _ = fs::remove_dir(copy);
        } else if unchanged(copied, &found) {
            let _ = fs::remove_file(copy);
        }
    }
}

fn verify_published(original: &Original) -> Result<()> {
    let Original { copy, copied, .. } = original;
    let found = copy.symlink_metadata()?;
    let same = if copied.is_dir() {
        same_identity(copied, &found)
    } else {
        unchanged(copied, &found)
    };
    anyhow::ensure!(
        same,
        "the copy at {} changed during the move",
        copy.display()
    );
    Ok(())
}

fn status_changed(meta: &fs::Metadata) -> std::time::SystemTime {
    let seconds = Duration::from_secs(meta.ctime().max(0) as u64);
    let nanos = Duration::from_nanos(meta.ctime_nsec().max(0) as u64);
    std::time::UNIX_EPOCH + seconds + nanos
}

fn read_attributes(source: &fs::File) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    use rustix::fs::{fgetxattr, fgetxattr_query, flistxattr, flistxattr_query};
    let len = match flistxattr_query(source) {
        Ok(0) | Err(rustix::io::Errno::NOTSUP) => return Ok(Vec::new()),
        Ok(n) => n,
        Err(e) => return Err(e.into()),
    };
    let mut names = vec![0; len];
    let used = flistxattr(source, &mut names[..])?;
    let mut attributes = Vec::new();
    for name in names[..used].split(|b| *b == 0) {
        let acl = matches!(
            name,
            b"system.posix_acl_access" | b"system.posix_acl_default"
        );
        if !acl && !name.starts_with(b"user.") {
            continue;
        }
        let mut data = vec![0; fgetxattr_query(source, name)?];
        let count = fgetxattr(source, name, &mut data[..])?;
        anyhow::ensure!(
            count <= data.len(),
            "file attributes changed during transfer"
        );
        data.truncate(count);
        attributes.push((name.to_vec(), data));
    }
    Ok(attributes)
}

fn write_attributes(
    target: &fs::File,
    attributes: &[(Vec<u8>, Vec<u8>)],
    moving: bool,
) -> Result<()> {
    use rustix::fs::{XattrFlags, fsetxattr};
    for (name, data) in attributes {
        let acl = matches!(
            name.as_slice(),
            b"system.posix_acl_access" | b"system.posix_acl_default"
        );
        match fsetxattr(target, name.as_slice(), data, XattrFlags::empty()) {
            Ok(()) => (),
            Err(rustix::io::Errno::NOTSUP) if !moving && !acl => (),
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("could not preserve {}", String::from_utf8_lossy(name))
                });
            }
        }
    }
    Ok(())
}

fn copy_attributes(source: &fs::File, target: &fs::File, moving: bool) -> Result<()> {
    let attributes = read_attributes(source)?;
    write_attributes(target, &attributes, moving)
}

fn same_contents(path: &Path, copy: &Path) -> Result<bool> {
    let (from, to) = (path.symlink_metadata()?, copy.symlink_metadata()?);
    if from.file_type() != to.file_type() {
        return Ok(false);
    }
    if from.is_symlink() {
        return Ok(fs::read_link(path)? == fs::read_link(copy)?);
    }
    if !from.is_file() {
        return Ok(true);
    }
    if from.len() != to.len() {
        return Ok(false);
    }
    if from.modified()? == to.modified()? {
        return Ok(true);
    }
    let mut from = io::BufReader::with_capacity(COMPARE_CHUNK, fs::File::open(path)?);
    let mut to = io::BufReader::with_capacity(COMPARE_CHUNK, fs::File::open(copy)?);
    loop {
        let (left, right) = (from.fill_buf()?, to.fill_buf()?);
        let size = left.len().min(right.len());
        if left[..size] != right[..size] {
            return Ok(false);
        }
        if size == 0 {
            return Ok(left.len() == right.len());
        }
        from.consume(size);
        to.consume(size);
    }
}

fn unchanged(before: &fs::Metadata, after: &fs::Metadata) -> bool {
    same_identity(before, after)
        && (before.is_dir() || before.len() == after.len())
        && before.modified().ok() == after.modified().ok()
}

fn same_identity(before: &fs::Metadata, after: &fs::Metadata) -> bool {
    before.dev() == after.dev()
        && before.ino() == after.ino()
        && before.file_type() == after.file_type()
}

fn stops_everything(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<io::Error>())
        .any(|cause| {
            matches!(
                cause.kind(),
                io::ErrorKind::StorageFull
                    | io::ErrorKind::QuotaExceeded
                    | io::ErrorKind::ReadOnlyFilesystem
            )
        })
}

fn crosses_devices(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::CrossesDevices || error.raw_os_error() == Some(libc::EXDEV)
}

fn publish(from: &Path, to: &Path, replace: bool) -> io::Result<()> {
    if replace {
        fs::rename(from, to)
    } else {
        crate::safe_fs::rename_new(from, to)
    }
}

fn exchange(from: &Path, to: &Path) -> Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, from, CWD, to, RenameFlags::EXCHANGE).with_context(|| {
        format!(
            "could not safely exchange {} and {}",
            from.display(),
            to.display()
        )
    })?;
    Ok(())
}

fn node_kind(meta: &fs::Metadata) -> NodeKind {
    if meta.is_symlink() {
        NodeKind::Symlink
    } else if meta.is_dir() {
        NodeKind::Directory
    } else if meta.is_file() {
        NodeKind::File
    } else {
        NodeKind::Other
    }
}

fn node_kind_of(file_type: gio::FileType) -> NodeKind {
    match file_type {
        gio::FileType::Regular => NodeKind::File,
        gio::FileType::Directory => NodeKind::Directory,
        gio::FileType::SymbolicLink => NodeKind::Symlink,
        _ => NodeKind::Other,
    }
}

fn merge_tree_stamp(mut into: TreeStamp, from: TreeStamp) -> TreeStamp {
    for (slot, byte) in into.digest.iter_mut().zip(from.digest) {
        *slot ^= byte;
    }
    into.sum = into.sum.wrapping_add(from.sum);
    into.count = into.count.wrapping_add(from.count);
    into
}

fn tree_stamp(root: &Path) -> io::Result<TreeStamp> {
    fn entry_stamp(path: &Path, relative: &Path, meta: &fs::Metadata) -> io::Result<TreeStamp> {
        let mut data = relative.as_os_str().as_bytes().to_vec();
        data.push(node_kind(meta) as u8);
        data.extend_from_slice(&meta.dev().to_le_bytes());
        if !meta.is_dir() {
            data.extend_from_slice(&meta.size().to_le_bytes());
        }
        if meta.is_file()
            && let Ok(modified) = meta.modified()
            && let Ok(duration) = modified.duration_since(std::time::UNIX_EPOCH)
        {
            data.extend_from_slice(&duration.as_secs().to_le_bytes());
            data.extend_from_slice(&duration.subsec_nanos().to_le_bytes());
        }
        if meta.is_symlink() {
            data.extend_from_slice(fs::read_link(path)?.as_os_str().as_bytes());
        }
        let mut digest = Checksum::new(ChecksumType::Md5)
            .ok_or_else(|| io::Error::other("could not start a checksum"))?;
        digest.update(&data);
        let digest = digest.digest();
        let mut stamp = TreeStamp::default();
        for (slot, byte) in stamp.digest.iter_mut().zip(&digest) {
            *slot = *byte;
        }
        let mut sum = [0u8; 8];
        sum.copy_from_slice(&digest[..8]);
        stamp.sum = u64::from_le_bytes(sum);
        stamp.count = 1;
        Ok(stamp)
    }
    fn walk(dir: &Path, relative: &Path, ancestors: &HashSet<(u64, u64)>) -> io::Result<TreeStamp> {
        use rayon::prelude::*;
        crate::process::cap_parallelism();
        let entries: Vec<fs::DirEntry> = fs::read_dir(dir)?.collect::<io::Result<_>>()?;
        let parts: Vec<io::Result<TreeStamp>> = entries
            .par_iter()
            .map(|entry| {
                let path = entry.path();
                let relative = relative.join(entry.file_name());
                let meta = path.symlink_metadata()?;
                let mut stamp = entry_stamp(&path, &relative, &meta)?;
                if meta.is_dir() {
                    let key = (meta.dev(), meta.ino());
                    if ancestors.contains(&key) {
                        return Err(io::Error::other("folder loop"));
                    }
                    let mut child = ancestors.clone();
                    child.insert(key);
                    stamp = merge_tree_stamp(stamp, walk(&path, &relative, &child)?);
                }
                Ok(stamp)
            })
            .collect();
        let mut stamp = TreeStamp::default();
        for part in parts {
            stamp = merge_tree_stamp(stamp, part?);
        }
        Ok(stamp)
    }
    let root_meta = root.symlink_metadata()?;
    let ancestors = HashSet::from([(root_meta.dev(), root_meta.ino())]);
    walk(root, Path::new(""), &ancestors)
}

fn capture_destination(destination: &Path) -> (DestinationIdentity, Option<Witness>) {
    let Some(path) = native_path(destination) else {
        let identity = read_identity(destination)
            .ok()
            .flatten()
            .unwrap_or(DestinationIdentity::Unknown);
        return (identity, Witness::of(destination));
    };
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return (DestinationIdentity::Unknown, None);
    };
    let kind = node_kind(&meta);
    let link = (kind == NodeKind::Symlink)
        .then(|| fs::read_link(&path))
        .transpose();
    let tree = (kind == NodeKind::Directory)
        .then(|| tree_stamp(&path))
        .transpose();
    let identity = match (&link, &tree) {
        (Ok(link), Ok(tree)) => local_identity_parts(&meta, link.clone(), *tree),
        _ => DestinationIdentity::Unknown,
    };
    let witness = Witness::from_parts(&meta, kind, link.ok().flatten(), tree.ok().flatten());
    (identity, Some(witness))
}

fn local_identity_parts(
    meta: &fs::Metadata,
    link: Option<PathBuf>,
    tree: Option<TreeStamp>,
) -> DestinationIdentity {
    let kind = node_kind(meta);
    let (size, modified) = match kind {
        NodeKind::File | NodeKind::Other => (meta.size(), meta.modified().ok()),
        NodeKind::Directory | NodeKind::Symlink => (0, None),
    };
    DestinationIdentity::Local {
        device: meta.dev(),
        kind,
        size,
        modified,
        link,
        tree,
    }
}

fn local_identity(path: &Path, meta: &fs::Metadata) -> io::Result<DestinationIdentity> {
    let kind = node_kind(meta);
    let link = (kind == NodeKind::Symlink)
        .then(|| fs::read_link(path))
        .transpose()?;
    let tree = (kind == NodeKind::Directory)
        .then(|| tree_stamp(path))
        .transpose()?;
    Ok(local_identity_parts(meta, link, tree))
}

fn native_path(path: &Path) -> Option<PathBuf> {
    if path.is_absolute() {
        return Some(path.to_path_buf());
    }
    gio_file(path).path()
}

fn read_identity(destination: &Path) -> Result<Option<DestinationIdentity>> {
    if let Some(path) = native_path(destination) {
        return match path.symlink_metadata() {
            Ok(meta) => Ok(Some(local_identity(&path, &meta)?)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        };
    }
    let file = gio_file(destination);
    let info = match file.query_info(
        COPY_IDENTITY_ATTRIBUTES,
        gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
        gio::Cancellable::NONE,
    ) {
        Ok(info) => info,
        Err(e) if e.matches(gio::IOErrorEnum::NotFound) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let id = info
        .attribute_string("id::file")
        .map(|id| id.to_string())
        .filter(|id| !id.is_empty());
    let etag = info
        .etag()
        .map(|etag| etag.to_string())
        .filter(|etag| !etag.is_empty());
    if id.is_none() && etag.is_none() {
        return Ok(Some(DestinationIdentity::Unknown));
    }
    let modified = info.has_attribute("time::modified").then(|| {
        (
            info.attribute_uint64("time::modified"),
            info.attribute_uint32("time::modified-usec"),
        )
    });
    Ok(Some(DestinationIdentity::Remote {
        id,
        etag,
        kind: node_kind_of(info.file_type()),
        size: info
            .has_attribute("standard::size")
            .then(|| info.size().max(0) as u64),
        modified,
    }))
}

pub fn can_write_into(folder: &Path) -> bool {
    if needs_gio(folder) {
        return gio_file(folder)
            .query_info(
                GIO_CAN_WRITE,
                gio::FileQueryInfoFlags::NONE,
                gio::Cancellable::NONE,
            )
            .map_or(true, |info| {
                !info.has_attribute(GIO_CAN_WRITE) || info.boolean(GIO_CAN_WRITE)
            });
    }
    match rustix::fs::access(
        folder,
        rustix::fs::Access::WRITE_OK | rustix::fs::Access::EXEC_OK,
    ) {
        Ok(()) => true,
        Err(e) => !matches!(
            e,
            rustix::io::Errno::ACCESS | rustix::io::Errno::PERM | rustix::io::Errno::ROFS
        ),
    }
}

fn write_denied(error: io::Error, folder: &Path) -> anyhow::Error {
    let name = folder.file_name().map_or_else(
        || folder.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    match error.kind() {
        io::ErrorKind::PermissionDenied => {
            anyhow::anyhow!("You do not have permission to change “{name}”")
        }
        io::ErrorKind::ReadOnlyFilesystem => anyhow::anyhow!("“{name}” is on a read-only drive"),
        _ => error.into(),
    }
}

pub fn create_dir(parent: &Path, name: &str) -> Result<PathBuf> {
    first_made(create_dir_in(parent, name, &OpContext::default())?)
}

fn first_made(report: OpReport) -> Result<PathBuf> {
    let made = report.created.into_iter().next();
    made.context("nothing was created")
}

fn made(operation: &str, path: &Path) -> OpReport {
    OpReport {
        operation: operation.into(),
        succeeded: 1,
        items: 1,
        created: vec![path.to_owned()],
        ..OpReport::default()
    }
}

fn make_once(
    operation: &str,
    path: &Path,
    ctx: &OpContext,
    make: impl FnOnce() -> Result<()>,
) -> Result<OpReport> {
    let part = made(operation, path);
    if ctx.finished(path) {
        return Ok(part);
    }
    if path.symlink_metadata().is_ok() {
        return Err(io::Error::from(io::ErrorKind::AlreadyExists).into());
    }
    ctx.expect(path, (None, path), part.clone())?;
    make()?;
    Ok(part)
}

pub fn create_dir_in(parent: &Path, name: &str, ctx: &OpContext) -> Result<OpReport> {
    let name = ctx.fitted(parent, valid_name(name)?);
    if is_remote(parent) {
        let child = gio_file(parent).child_for_display_name(&name)?;
        let path = PathBuf::from(child.uri().as_str());
        let ours = ctx.earlier().making.contains_key(&path);
        if !child.query_exists(gio::Cancellable::NONE) {
            ctx.note(|journal| journal.making(&path, &path))?;
            child.make_directory(gio::Cancellable::NONE)?;
        } else if !ours {
            child.make_directory(gio::Cancellable::NONE)?;
        }
        return Ok(made(NEW_FOLDER, &path));
    }
    let path = parent.join(name);
    make_once(NEW_FOLDER, &path, ctx, || {
        fs::create_dir(&path).map_err(|e| write_denied(e, parent))
    })
}

pub fn new_file_mode() -> u32 {
    NEW_FILE_MODE
}

pub fn created_file(path: PathBuf, contents: Arc<[u8]>, mode: u32) -> HistoryAction {
    let made = path
        .metadata()
        .and_then(|meta| meta.modified())
        .unwrap_or_else(|_| std::time::SystemTime::now());
    HistoryAction::CreateFile {
        paths: vec![path],
        contents,
        made,
        mode,
    }
}

pub fn create_file(parent: &Path, name: &str, contents: &[u8]) -> Result<PathBuf> {
    first_made(create_file_in(
        parent,
        name,
        (contents, NEW_FILE_MODE),
        &OpContext::default(),
    )?)
}

pub fn create_file_in(
    parent: &Path,
    name: &str,
    (contents, mode): (&[u8], u32),
    ctx: &OpContext,
) -> Result<OpReport> {
    if is_remote(parent) {
        bail!("creating files requires a local folder");
    }
    let path = parent.join(ctx.fitted(parent, valid_name(name)?));
    make_once(NEW_FILE, &path, ctx, || {
        place_file(&path, (contents, mode), None, ctx).map_err(|e| write_denied(e, parent))
    })
}

fn place_file(
    path: &Path,
    (contents, mode): (&[u8], u32),
    modified: Option<std::time::SystemTime>,
    ctx: &OpContext,
) -> io::Result<()> {
    use std::io::Write;
    let spot = Spot::at(path);
    let mut draft = Draft::begin(
        &spot,
        (contents.len() as u64, mode & PERMISSION_BITS),
        path,
        ctx,
    )?;
    let placed = draft
        .file
        .write_all(contents)
        .and_then(|()| modified.map_or(Ok(()), |time| draft.file.set_modified(time)))
        .and_then(|()| draft.land(&spot, false, path, ctx));
    if placed.is_err() {
        draft.discard(rustix::fs::CWD, ctx);
    }
    placed
}

pub fn create_link(target: &Path, link: &Path, hard: bool) -> Result<()> {
    create_link_in(target, link, hard, &OpContext::default()).map(|_| ())
}

pub fn create_link_in(target: &Path, link: &Path, hard: bool, ctx: &OpContext) -> Result<OpReport> {
    if is_remote(target) || is_remote(link) {
        bail!("links require local files");
    }
    make_once("Create Link", link, ctx, || {
        if hard {
            fs::hard_link(target, link)?;
        } else {
            std::os::unix::fs::symlink(target, link)?;
        }
        Ok(())
    })
}

pub fn rename_one(path: &Path, new_name: &str) -> Result<PathBuf> {
    let report = rename_in(path, new_name, &OpContext::default())?;
    let (_, to) = report.moved.into_iter().next().context("nothing moved")?;
    Ok(to)
}

pub fn rename_in(path: &Path, new_name: &str, ctx: &OpContext) -> Result<OpReport> {
    let renamed = |to: PathBuf| OpReport {
        operation: "Rename".into(),
        succeeded: 1,
        items: 1,
        moved: vec![(path.to_owned(), to)],
        ..OpReport::default()
    };
    let parent = path.parent().context("item has no parent folder")?;
    let new_name = ctx.fitted(parent, valid_name(new_name)?);
    if is_remote(path) {
        let file = gio_file(path);
        let folder = file.parent().context("item has no parent folder")?;
        let target = folder
            .child_for_display_name(&new_name)
            .or_else(|_| named::child(&folder, &new_name))?;
        if target.equal(&file) {
            return Ok(renamed(path.to_owned()));
        }
        let dest = PathBuf::from(target.uri().as_str());
        if ctx.finished(path) {
            return Ok(renamed(dest));
        }
        let begun = ctx.earlier().making.contains_key(path);
        return ctx.cancellable(|cancel| {
            if target.query_exists(Some(cancel)) {
                if begun && !file.query_exists(Some(cancel)) && !cancel.is_cancelled() {
                    return Ok(renamed(dest));
                }
                bail!("a file of that name already exists");
            }
            ctx.note(|journal| journal.making(path, &dest))?;
            let to = file.set_display_name(&new_name, Some(cancel))?;
            Ok(renamed(PathBuf::from(to.uri().as_str())))
        });
    }
    let dest = parent.join(&new_name);
    if dest == path || ctx.finished(path) {
        return Ok(renamed(dest));
    }
    if dest.symlink_metadata().is_ok() {
        if case_alias(path, &dest)? {
            batch_rename(&[(path.to_owned(), dest.clone())], ctx)?;
            return Ok(renamed(dest));
        }
        bail!("a file of that name already exists");
    }
    ctx.expect(path, (Some(path), &dest), renamed(dest.clone()))?;
    crate::safe_fs::rename_new(path, &dest).map_err(|e| write_denied(e, parent))?;
    Ok(renamed(dest))
}

fn case_alias(from: &Path, to: &Path) -> Result<bool> {
    if !same_file(from, to) || from.parent() != to.parent() {
        return Ok(false);
    }
    let parent = from.parent().context("missing parent")?;
    for entry in fs::read_dir(parent)? {
        if Some(entry?.file_name().as_os_str()) == to.file_name() {
            return Ok(false);
        }
    }
    Ok(true)
}

#[derive(Debug)]
pub struct Refused {
    pub path: PathBuf,
    reason: String,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for Refused {}

pub fn batch_rename(pairs: &[(PathBuf, PathBuf)], ctx: &OpContext) -> Result<OpReport> {
    use crate::safe_fs::{random_token, rename_new};
    let fit = pairs
        .first()
        .and_then(|(_, to)| to.parent())
        .is_some_and(|folder| ctx.refuses_names(folder));
    let pairs: Vec<(PathBuf, PathBuf)> = pairs
        .iter()
        .map(|(from, to)| {
            let fitted = to.file_name().filter(|_| fit).map(fitted_name);
            let to = fitted.map_or_else(|| to.clone(), |name| to.with_file_name(name));
            (from.clone(), to)
        })
        .collect();
    let pairs = pairs.as_slice();
    let complete = || OpReport {
        operation: "Rename".into(),
        moved: pairs.to_vec(),
        succeeded: pairs.len(),
        items: pairs.len() as u64,
        ..Default::default()
    };
    let Some((first, _)) = pairs.first() else {
        return Ok(complete());
    };
    if ctx.earlier().bound.contains(first) {
        return Ok(complete());
    }
    let sources: HashSet<_> = pairs.iter().map(|(from, _)| from).collect();
    let mut targets = HashSet::new();
    if sources.len() != pairs.len() {
        bail!("duplicate source name");
    }
    for (from, to) in pairs {
        let refused = |reason: String| Refused {
            path: from.clone(),
            reason,
        };
        if is_remote(from) || is_remote(to) {
            bail!(refused("batch renaming requires local files".into()));
        }
        if from.parent() != to.parent() || to.file_name().is_none() || !targets.insert(to) {
            bail!(refused(format!(
                "invalid or duplicate name: {}",
                to.display()
            )));
        }
        from.symlink_metadata()
            .map_err(|e| refused(e.to_string()))?;
        if !sources.contains(to) && to.symlink_metadata().is_ok() && !case_alias(from, to)? {
            bail!(refused(format!("{} already exists", to.display())));
        }
    }
    let mut staged = Vec::new();
    let mut published = 0;
    let result = (|| -> io::Result<()> {
        for (from, to) in pairs {
            let temp = from.with_file_name(format!(".tally-{}", random_token()));
            ctx.note(|journal| journal.parked(from, &temp))?;
            rename_new(from, &temp)?;
            staged.push((from, temp, to));
        }
        let landings: Vec<_> = staged
            .iter()
            .map(|(_, temp, to)| ((*to).clone(), temp.clone()))
            .collect();
        ctx.note(|journal| journal.bound(first, &landings))?;
        for (_, temp, to) in &staged {
            rename_new(temp, to)?;
            published += 1;
        }
        Ok(())
    })();
    if let Err(e) = result {
        let mut errors = vec![e.to_string()];
        let _ = ctx.note(|journal| journal.unbound(first));
        for (from, temp, _) in &staged {
            let _ = ctx.note(|journal| journal.parked(from, temp));
        }
        for (_, temp, to) in staged[..published].iter().rev() {
            if let Err(e) = rename_new(to, temp) {
                errors.push(format!("{}: {e}", to.display()));
            }
        }
        for (from, temp, _) in &staged {
            if let Err(e) = rename_new(temp, from) {
                errors.push(format!("{}: {e}", temp.display()));
            }
        }
        bail!(errors.join("\n"));
    }
    Ok(complete())
}

pub fn valid_name(name: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        bail!("The name can’t be empty");
    }
    if trimmed.contains('/') {
        bail!("A name can’t contain “/”");
    }
    if trimmed == "." || trimmed == ".." || trimmed.contains('\0') {
        bail!("That name can’t be used");
    }
    if trimmed.len() > NAME_MAX_BYTES {
        bail!("That name is too long");
    }
    Ok(trimmed.to_string())
}

pub fn delete_confirmed(targets: &[DeleteTarget], ctx: &OpContext) -> OpReport {
    delete_each(targets.iter().map(|t| (t.path.as_path(), Some(t))), ctx)
}

fn delete_each<'a>(
    items: impl ExactSizeIterator<Item = (&'a Path, Option<&'a DeleteTarget>)>,
    ctx: &OpContext,
) -> OpReport {
    let mut report = ctx.report_so_far("Delete");
    let items: Vec<_> = items.collect();
    let local = items.iter().map(|(path, _)| *path);
    let mut sweep = trash::Sweep::new(ctx, "Delete", local.filter(|path| !needs_gio(path)));
    for (path, target) in items {
        if !ctx.wait_here() {
            ctx.halt(&mut report);
            break;
        }
        sweep.starting(path);
        if ctx.halt(&mut report) {
            break;
        }
        if let Some(target) = target
            && let Err(error) = target.verify()
        {
            report.failed.push((path.to_owned(), error.to_string()));
            continue;
        }
        let file = gio_file(path);
        let removed = if !needs_gio(path) {
            trash::sweep_tree(path, target, &mut sweep).map_err(Into::into)
        } else if file.is_native() {
            trash::sweep_tree(&gio_path(&file), None, &mut sweep).map_err(Into::into)
        } else {
            ctx.cancellable(|cancel| sweep_remote(&file, 0, cancel, &mut sweep))
        };
        match removed {
            Ok(()) => ctx.part(path, OpReport::one(), &mut report),
            Err(_) if ctx.halt(&mut report) => break,
            Err(e) => report.failed.push((path.to_owned(), format!("{e:#}"))),
        }
    }
    report
}

fn sweep_remote(
    file: &gio::File,
    depth: usize,
    cancel: &gio::Cancellable,
    sweep: &mut trash::Sweep,
) -> Result<()> {
    let flags = gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS;
    match file.delete(Some(cancel)) {
        Err(e) if e.matches(gio::IOErrorEnum::NotEmpty) => {
            anyhow::ensure!(depth < NESTING_LIMIT, NESTED_TOO_DEEP);
            let info = file.query_info(GIO_KIND_ATTRIBUTES, flags, Some(cancel))?;
            anyhow::ensure!(
                info.file_type() == gio::FileType::Directory && !info.is_symlink(),
                e
            );
            for child in remote_children(file, cancel)? {
                sweep.check()?;
                sweep_remote(&child, depth + 1, cancel, sweep)?;
            }
            file.delete(Some(cancel))?;
        }
        Err(e) if depth > 0 && e.matches(gio::IOErrorEnum::NotFound) => return Ok(()),
        other => other?,
    }
    sweep.removed(&gio_path(file));
    Ok(())
}

fn remote_children(folder: &gio::File, cancel: &gio::Cancellable) -> Result<Vec<gio::File>> {
    let flags = gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS;
    let listing = folder.enumerate_children("standard::name", flags, Some(cancel))?;
    let mut children = Vec::new();
    while let Some(info) = listing.next_file(Some(cancel))? {
        let name = named::name(&info).context("invalid folder entry")?;
        children.push(named::child(folder, name)?);
    }
    Ok(children)
}

fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        if let (Ok(am), Ok(bm)) = (a.symlink_metadata(), b.symlink_metadata()) {
            return am.dev() == bm.dev() && am.ino() == bm.ino();
        }
    }
    false
}

fn duplicate_name(path: &Path, directory: bool, number: u64) -> std::ffi::OsString {
    let ext = path
        .extension()
        .filter(|ext| !directory && ext.len() <= EXTENSION_KEPT_BYTES);
    let stem = if ext.is_some() {
        path.file_stem()
    } else {
        path.file_name()
    };
    let mut tail = std::ffi::OsString::from(format!(" ({number})"));
    if let Some(ext) = ext {
        tail.push(".");
        tail.push(ext);
    }
    name_with_tail(stem.unwrap_or_default(), &tail)
}

pub fn name_with_tail(stem: &std::ffi::OsStr, tail: &std::ffi::OsStr) -> std::ffi::OsString {
    let bytes = stem.as_bytes();
    let mut end = bytes.len().min(NAME_MAX_BYTES.saturating_sub(tail.len()));
    while end < bytes.len() && end > 0 && bytes[end] & 0b1100_0000 == 0b1000_0000 {
        end -= 1;
    }
    let mut name = std::ffi::OsStr::from_bytes(&bytes[..end]).to_owned();
    name.push(tail);
    name
}

pub fn unique_path(wanted: &Path) -> PathBuf {
    unique_target(wanted, false)
}

fn unique_target(wanted: &Path, directory: bool) -> PathBuf {
    unused(wanted, directory, |path| path.symlink_metadata().is_ok())
}

pub fn unused_path(wanted: &Path, used: impl Fn(&Path) -> bool) -> PathBuf {
    unused(wanted, false, used)
}

pub(crate) fn unused(wanted: &Path, directory: bool, used: impl Fn(&Path) -> bool) -> PathBuf {
    if !used(wanted) {
        return wanted.to_path_buf();
    }
    (2..)
        .map(|i| wanted.with_file_name(duplicate_name(wanted, directory, i)))
        .find(|candidate| !used(candidate))
        .unwrap_or_else(|| wanted.to_path_buf())
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Work {
    pub bytes: u64,
    pub items: u64,
    pub stored: u64,
}

impl Work {
    fn add(&mut self, meta: &fs::Metadata) {
        self.items = self.items.saturating_add(1);
        if meta.is_file() {
            let blocks = meta.blocks().saturating_mul(STAT_BLOCK);
            self.bytes = self.bytes.saturating_add(meta.len());
            self.stored = self.stored.saturating_add(meta.len().min(blocks));
        }
    }
}

pub(crate) fn estimate_work(path: &Path, ctx: &OpContext) -> Work {
    let mut work = Work::default();
    for entry in walkdir::WalkDir::new(path)
        .follow_links(false)
        .follow_root_links(false)
        .into_iter()
        .flatten()
    {
        if !ctx.wait_here() {
            break;
        }
        if let Ok(meta) = entry.metadata() {
            work.add(&meta);
        }
    }
    work
}

fn ensure_room(folder: &Path, needed: u64) -> Result<()> {
    let shares =
        rustix::fs::statfs(folder).is_ok_and(|fs| SHARES_OR_SHRINKS.contains(&(fs.f_type as u64)));
    if shares {
        return Ok(());
    }
    if let Some(free) = crate::safe_fs::available_space(folder)
        && free < needed
    {
        bail!(
            "Not enough room: {} needed, {} free",
            format_size(needed),
            format_size(free)
        );
    }
    Ok(())
}

pub(crate) fn keeps_inodes(path: &Path) -> bool {
    let folder = path.parent().unwrap_or(path);
    rustix::fs::statfs(folder).is_ok_and(|fs| flush::FLUSHED_WHOLE.contains(&(fs.f_type as u64)))
}

pub(crate) fn remove_remote(path: &Path) -> Result<()> {
    match gio_file(path).delete(gio::Cancellable::NONE) {
        Err(e) if !e.matches(gio::IOErrorEnum::NotFound) => Err(e.into()),
        _ => Ok(()),
    }
}

fn ensure_fits(file: &fs::File, size: u64) -> Result<()> {
    let too_large =
        size > FAT_FILE_LIMIT && rustix::fs::fstatfs(file).is_ok_and(|fs| fs.f_type as u64 == FAT);
    anyhow::ensure!(
        !too_large,
        "The drive is formatted as FAT32, which can’t hold files over {}",
        format_size(FAT_FILE_LIMIT + 1)
    );
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum HistoryAction {
    Rename {
        #[serde(with = "written")]
        pairs: Vec<(PathBuf, PathBuf)>,
    },
    Copy {
        copies: Vec<CopyRecord>,
    },
    Move {
        #[serde(with = "written")]
        pairs: Vec<(PathBuf, PathBuf)>,
        emptied: Vec<Emptied>,
    },
    Trash {
        items: Vec<TrashItem>,
    },
    Restore {
        items: Vec<TrashItem>,
    },
    CreateDir {
        #[serde(with = "written")]
        paths: Vec<PathBuf>,
    },
    CreateFile {
        #[serde(with = "written")]
        paths: Vec<PathBuf>,
        #[serde(with = "written")]
        contents: Arc<[u8]>,
        made: std::time::SystemTime,
        #[serde(default = "new_file_mode")]
        mode: u32,
    },
    Link {
        #[serde(with = "written")]
        links: Vec<(PathBuf, PathBuf)>,
        hard: bool,
    },
    Chmod {
        change: AccessChange,
    },
    Chown {
        change: AccessChange,
    },
}

impl Emptied {
    fn capture(path: &Path, meta: &fs::Metadata) -> Result<Self> {
        let folder = fs::File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)?;
        let attributes = read_attributes(&folder)?;
        Ok(Self {
            path: path.into(),
            mode: meta.mode() & 0o7777,
            group: Some(meta.gid()),
            modified: meta.modified().ok(),
            attributes,
        })
    }

    fn create(&self) -> Result<()> {
        match fs::symlink_metadata(&self.path) {
            Ok(meta) if meta.is_dir() => return Ok(()),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "the folder is in the way",
                )
                .into());
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(OWNER_ONLY).create(&self.path)?;
        Ok(())
    }

    fn finish(&self) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let folder = fs::File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&self.path)?;
        let current = folder.metadata()?.gid();
        if let Some(group) = self.group.filter(|group| *group != current) {
            std::os::unix::fs::fchown(&folder, None, Some(group))
                .context("could not restore the folder's group")?;
        }
        write_attributes(&folder, &self.attributes, false)?;
        folder.set_permissions(fs::Permissions::from_mode(self.mode))?;
        if let Some(time) = self.modified {
            let _ = folder.set_modified(time);
        }
        Ok(())
    }
}

fn replay<'a>(
    pairs: impl Iterator<Item = (&'a PathBuf, &'a PathBuf)>,
    moving: bool,
    ctx: &OpContext,
) -> Result<OpReport> {
    let start = Instant::now();
    let mut job = Transfer::new(ctx, moving);
    let mut pairs = pairs.peekable();
    let into = pairs.peek().and_then(|(_, to)| to.parent());
    job.fit_names = into.is_some_and(|folder| ctx.refuses_names(folder));
    let mut last = PathBuf::new();
    for (from, to) in pairs {
        last.clone_from(to);
        match job.replay_pair(from, to) {
            Ok(()) => job.report.completed.push((from.clone(), to.clone())),
            Err(e) => {
                job.report.failed.push((from.clone(), format!("{e:#}")));
                if ctx.halt(&mut job.report) {
                    job.report.failed.pop();
                    break;
                }
            }
        }
    }
    Ok(job.finish(start, &last))
}

impl Transfer<'_> {
    fn replay_pair(&mut self, from: &Path, to: &Path) -> Result<()> {
        if needs_gio(from) || needs_gio(to) {
            return self.gio_replay(from, to);
        }
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        self.item(from, to, true, true)
    }
}

fn undo_copy(record: &CopyRecord, ctx: &OpContext) -> Result<bool> {
    if !record.verify()? {
        return Ok(false);
    }
    if needs_gio(&record.destination) {
        if !record.verify()? {
            return Ok(false);
        }
        let file = gio_file(&record.destination);
        ctx.cancellable(|cancel| file.trash(Some(cancel)))?;
        return Ok(true);
    }
    let undone = undone_copy(record, true);
    let about = |item: &TrashItem| {
        let change = (Some(record.destination.as_path()), &*item.trashed_path);
        ctx.expect(&record.destination, change, undone.clone())
    };
    trash_intact(record, "copy", None, &about).map(|_| true)
}

fn undone_copy(record: &CopyRecord, changed: bool) -> OpReport {
    OpReport {
        succeeded: usize::from(changed),
        items: u64::from(changed),
        completed: vec![(record.destination.clone(), record.source.clone())],
        ..OpReport::default()
    }
}

fn trash_intact(
    record: &CopyRecord,
    noun: &str,
    preferred: Option<(&Path, &Path)>,
    about: trash::About,
) -> Result<TrashItem> {
    let item = trash::trash_noted_slot(&record.destination, preferred, about)?;
    let intact = record.intact_at(&item.trashed_path);
    if !intact {
        match trash::restore_paths(std::slice::from_ref(&item)) {
            Ok(_) => bail!("the {noun} changed while it was being removed"),
            Err(e) => {
                bail!("the {noun} changed while it was being removed and is in the Trash: {e:#}")
            }
        }
    }
    Ok(item)
}

fn verified_restore(item: &TrashItem) -> Result<Option<&CopyRecord>> {
    let record = item
        .receipt
        .as_ref()
        .filter(|record| record.destination == item.original_path)
        .context("the restored item cannot be verified")?;
    match record.check()? {
        Check::Missing => Ok(None),
        Check::Intact => Ok(Some(record)),
        Check::Unverifiable => bail!("the restored item cannot be verified"),
        Check::Changed => bail!("the item changed after it was restored"),
    }
}

fn trash_restored_items(items: &[TrashItem], ctx: &OpContext) -> OpReport {
    let mut report = ctx.report_so_far("Move to Trash");
    for (done, item) in items.iter().enumerate() {
        let path = &item.original_path;
        if ctx.finished(path) {
            continue;
        }
        if !ctx.wait_here() {
            ctx.halt(&mut report);
            break;
        }
        ctx.report(Progress {
            operation: report.operation.clone(),
            current: path.clone(),
            done_items: done as u64,
            total_items: items.len() as u64,
            ..Progress::default()
        });
        let verified = verified_restore(item);
        if ctx.halt(&mut report) {
            break;
        }
        let part = |trashed: &TrashItem| OpReport {
            completed: vec![(path.clone(), trashed.trashed_path.clone())],
            trashed: vec![trashed.clone()],
            ..OpReport::one()
        };
        let about = |trashed: &TrashItem| {
            let change = (Some(path.as_path()), &*trashed.trashed_path);
            ctx.expect(path, change, part(trashed))
        };
        let made = item
            .receipt
            .as_ref()
            .map(|record| record.made_dirs.clone())
            .unwrap_or_default();
        let preferred = (!item.trashed_path.as_os_str().is_empty())
            .then_some((item.trashed_path.as_path(), item.info_path.as_path()));
        let trashed = verified.and_then(|record| {
            record
                .map(|r| trash_intact(r, "item", preferred, &about))
                .transpose()
        });
        match trashed {
            Ok(Some(trashed)) => {
                for folder in made.iter().rev() {
                    let _ = fs::remove_dir(folder);
                }
                report.absorb(part(&trashed));
            }
            Ok(None) => {
                report.skipped += 1;
                report.completed.push((path.clone(), path.clone()));
            }
            Err(e) => report.failed.push((path.clone(), format!("{e:#}"))),
        }
    }
    report
}

fn refreshed_copies(copies: Vec<CopyRecord>, report: &OpReport) -> Vec<CopyRecord> {
    let mut fresh = HashMap::new();
    for record in &report.receipts {
        fresh
            .entry((&record.source, &record.destination))
            .or_insert(record);
    }
    copies
        .into_iter()
        .map(|record| {
            fresh
                .get(&(&record.source, &record.destination))
                .map(|&found| found.clone())
                .unwrap_or_else(|| CopyRecord::unverified(record.source, record.destination))
        })
        .collect()
}

fn make_each<'a>(
    operation: &str,
    paths: impl Iterator<Item = &'a PathBuf>,
    ctx: &OpContext,
    make: impl Fn(&Path) -> Result<()>,
) -> Result<OpReport> {
    let mut report = OpReport {
        operation: operation.into(),
        ..OpReport::default()
    };
    for path in paths {
        report.absorb(make_once(operation, path, ctx, || make(path))?);
    }
    Ok(report)
}

fn unmake_each<'a>(
    operation: &str,
    paths: impl Iterator<Item = &'a PathBuf>,
    ctx: &OpContext,
    unmake: impl Fn(&Path) -> Result<()>,
) -> OpReport {
    let mut report = ctx.report_so_far(operation);
    let begun = ctx.earlier().making;
    for path in paths {
        if ctx.finished(path) {
            continue;
        }
        let gone = begun.contains_key(path) && path.symlink_metadata().is_err();
        let removed = if gone {
            Ok(())
        } else {
            ctx.note(|journal| journal.making(path, path))
                .map_err(Into::into)
                .and_then(|()| unmake(path))
        };
        match removed {
            Ok(()) => ctx.part(path, OpReport::one(), &mut report),
            Err(e) => report.failed.push((path.clone(), format!("{e:#}"))),
        }
    }
    report
}

impl HistoryAction {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Rename { .. } => "Rename",
            HistoryAction::Copy { .. } => "Copy",
            HistoryAction::Move { .. } => "Move",
            HistoryAction::Trash { .. } => "Move to Trash",
            HistoryAction::Restore { .. } => "Restore",
            HistoryAction::CreateDir { .. } => "Create Folder",
            HistoryAction::CreateFile { .. } => "Create File",
            HistoryAction::Link { .. } => "Create Link",
            HistoryAction::Chmod { .. } => SET_PERMISSIONS,
            HistoryAction::Chown { .. } => SET_OWNER,
        }
    }

    pub fn follow_trash(waiting: &mut [Self], before: &Self, done: &Self, undo: bool) {
        let (old, new) = match (before, done) {
            (Self::Restore { items: old }, Self::Restore { items: new }) if undo => (old, new),
            (Self::Trash { items: old }, Self::Trash { items: new }) if !undo => (old, new),
            _ => return,
        };
        let mut originals = HashMap::new();
        for old in old {
            originals.entry(&old.original_path).or_insert(old);
        }
        let changes: Vec<_> = new
            .iter()
            .filter_map(|new| Some((*originals.get(&new.original_path)?, new)))
            .collect();
        let mut slots: Vec<_> = waiting
            .iter_mut()
            .rev()
            .filter_map(|action| match action {
                Self::Trash { items } if undo => Some(items),
                Self::Restore { items } if !undo => Some(items),
                _ => None,
            })
            .flatten()
            .collect();
        let mut held: HashMap<&Path, BTreeSet<usize>> = changes
            .iter()
            .map(|(old, _)| (old.trashed_path.as_path(), BTreeSet::new()))
            .collect();
        for (slot, item) in slots.iter().enumerate() {
            if let Some(at) = held.get_mut(item.trashed_path.as_path()) {
                at.insert(slot);
            }
        }
        for (old, new) in changes {
            let Some(at) = held.get_mut(old.trashed_path.as_path()) else {
                continue;
            };
            let found =
                at.iter()
                    .copied()
                    .find(|&slot| match (&slots[slot].receipt, &old.receipt) {
                        (Some(a), Some(b)) => a.same_file(b),
                        _ => true,
                    });
            let Some(slot) = found else {
                continue;
            };
            at.remove(&slot);
            let next = &mut slots[slot];
            next.trashed_path.clone_from(&new.trashed_path);
            next.info_path.clone_from(&new.info_path);
            next.receipt.clone_from(&new.receipt);
            if let Some(at) = held.get_mut(new.trashed_path.as_path()) {
                at.insert(slot);
            }
        }
    }

    pub fn reconciled(self, undo: bool, report: &OpReport) -> (Option<Self>, Option<Self>) {
        if let Self::Restore { items } = self {
            let restore = |action: Option<Self>| match action {
                Some(Self::Trash { items }) => Some(Self::Restore { items }),
                other => other,
            };
            let (done, pending) = Self::Trash { items }.reconciled(!undo, report);
            return (restore(done), restore(pending));
        }
        let mut action = self;
        if let Self::Trash { items } = &mut action {
            let wrap = |items: Vec<TrashItem>| (!items.is_empty()).then_some(Self::Trash { items });
            if !undo {
                let completed: HashSet<_> = report.completed.iter().map(|(from, _)| from).collect();
                items.retain(|item| !completed.contains(&item.original_path));
                return (wrap(report.trashed.clone()), wrap(std::mem::take(items)));
            }
            let restored: HashMap<_, _> = report
                .moved
                .iter()
                .map(|(trashed, target)| (trashed, target))
                .collect();
            let restored_by_original: HashMap<_, _> = report
                .restored
                .iter()
                .map(|restored| (&restored.original, &restored.target))
                .collect();
            let mut receipts = HashMap::new();
            for record in &report.receipts {
                receipts.entry(&record.destination).or_insert(record);
            }
            let mut done = Vec::new();
            let mut pending = Vec::new();
            for mut item in items.drain(..) {
                let target = restored
                    .get(&item.trashed_path)
                    .copied()
                    .or_else(|| restored_by_original.get(&item.original_path).copied());
                match target {
                    Some(target) => {
                        item.receipt = receipts.get(target).map(|&record| record.clone());
                        item.original_path.clone_from(target);
                        done.push(item);
                    }
                    None => pending.push(item),
                }
            }
            return (wrap(done), wrap(pending));
        }
        let action = match action {
            Self::Copy { copies } => {
                if report.ok() {
                    let copies = if undo {
                        copies
                    } else {
                        refreshed_copies(copies, report)
                    };
                    return (Some(Self::Copy { copies }), None);
                }
                let completed: HashSet<_> = report
                    .completed
                    .iter()
                    .map(|(from, to)| if undo { (to, from) } else { (from, to) })
                    .collect();
                let (done, pending): (Vec<_>, Vec<_>) = copies
                    .into_iter()
                    .partition(|record| completed.contains(&(&record.source, &record.destination)));
                let done = if undo {
                    done
                } else {
                    refreshed_copies(done, report)
                };
                let wrap =
                    |copies: Vec<CopyRecord>| (!copies.is_empty()).then_some(Self::Copy { copies });
                return (wrap(done), wrap(pending));
            }
            other => other,
        };
        if report.ok() {
            return (Some(action), None);
        }
        let Self::Move { pairs, emptied } = action else {
            return (None, Some(action));
        };
        let completed: HashSet<_> = report
            .completed
            .iter()
            .map(|(from, to)| if undo { (to, from) } else { (from, to) })
            .collect();
        let (done, pending): (Vec<_>, Vec<_>) = pairs
            .into_iter()
            .partition(|(a, b)| completed.contains(&(a, b)));
        let wrap = |pairs: Vec<_>, emptied: Vec<_>| {
            (!pairs.is_empty()).then_some(Self::Move { pairs, emptied })
        };
        (wrap(done, Vec::new()), wrap(pending, emptied))
    }

    pub fn forward(&self, ctx: &OpContext) -> Result<OpReport> {
        match self {
            Self::Rename { pairs } => batch_rename(pairs, ctx),
            HistoryAction::Copy { copies } => replay(
                copies.iter().map(|copy| (&copy.source, &copy.destination)),
                false,
                ctx,
            ),
            HistoryAction::Move { pairs, emptied } => {
                let report = replay(pairs.iter().map(|(a, b)| (a, b)), true, ctx)?;
                if report.ok() {
                    for folder in emptied {
                        let _ = fs::remove_dir(&folder.path);
                    }
                }
                Ok(report)
            }
            HistoryAction::Trash { items } => Ok(trash_restored_items(items, ctx)),
            HistoryAction::Restore { items } => Ok(OpReport {
                operation: "Restore".into(),
                ..trash::restore_items(items, ctx)
            }),
            HistoryAction::CreateDir { paths } => {
                make_each("Create Folder", paths.iter(), ctx, |path| {
                    Ok(fs::create_dir(path)?)
                })
            }
            HistoryAction::CreateFile {
                paths,
                contents,
                made,
                mode,
            } => make_each("Create File", paths.iter(), ctx, |path| {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                Ok(place_file(path, (contents, *mode), Some(*made), ctx)?)
            }),
            HistoryAction::Link { links, hard } => {
                let mut report = OpReport {
                    operation: "Create Link".into(),
                    ..OpReport::default()
                };
                for (link, target) in links {
                    report.absorb(create_link_in(target, link, *hard, ctx)?);
                }
                Ok(report)
            }
            HistoryAction::Chmod { change } => Ok(change.replay_mode(false, ctx)),
            HistoryAction::Chown { change } => Ok(change.replay_owner(false, ctx)),
        }
    }

    pub fn reverse(&self) -> Result<OpReport> {
        self.reverse_with(&OpContext::default())
    }

    pub fn reverse_with(&self, ctx: &OpContext) -> Result<OpReport> {
        match self {
            Self::Rename { pairs } => batch_rename(
                &pairs
                    .iter()
                    .map(|(from, to)| (to.clone(), from.clone()))
                    .collect::<Vec<_>>(),
                ctx,
            ),
            HistoryAction::Copy { copies } => {
                let mut report = ctx.report_so_far("Undo Copy");
                for (index, record) in copies.iter().rev().enumerate() {
                    if ctx.finished(&record.destination) {
                        continue;
                    }
                    ctx.report(Progress {
                        operation: report.operation.clone(),
                        current: record.destination.clone(),
                        done_items: index as u64,
                        total_items: copies.len() as u64,
                        ..Default::default()
                    });
                    if !ctx.wait_here() {
                        ctx.halt(&mut report);
                        break;
                    }
                    match undo_copy(record, ctx) {
                        Ok(changed) => report.absorb(undone_copy(record, changed)),
                        Err(_) if needs_gio(&record.destination) && ctx.halt(&mut report) => break,
                        Err(e) => report
                            .failed
                            .push((record.destination.clone(), format!("{e:#}"))),
                    }
                }
                Ok(report)
            }
            HistoryAction::Move { pairs, emptied } => {
                for folder in emptied.iter().rev() {
                    folder.create()?;
                }
                let mut report = replay(pairs.iter().rev().map(|(a, b)| (b, a)), true, ctx)?;
                if report.ok() {
                    for folder in emptied {
                        if let Err(error) = folder.finish() {
                            report.failed.push((folder.path.clone(), error.to_string()));
                        }
                    }
                }
                Ok(report)
            }
            HistoryAction::Trash { items } => Ok(trash::restore_items(items, ctx)),
            HistoryAction::Restore { items } => Ok(OpReport {
                operation: "Undo Restore".into(),
                ..Self::Trash {
                    items: items.clone(),
                }
                .forward(ctx)?
            }),
            HistoryAction::CreateDir { paths } => Ok(unmake_each(
                "Undo Create",
                paths.iter().rev(),
                ctx,
                |path| Ok(fs::remove_dir(path)?),
            )),
            HistoryAction::CreateFile {
                paths,
                contents,
                made,
                ..
            } => Ok(unmake_each(
                "Undo Create",
                paths.iter().rev(),
                ctx,
                |path| {
                    match fs::symlink_metadata(path) {
                        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                        Err(e) => return Err(e.into()),
                        Ok(meta) => {
                            anyhow::ensure!(meta.is_file(), "the file has changed");
                            anyhow::ensure!(
                                meta.len() == contents.len() as u64
                                    && meta.modified().ok() == Some(*made)
                                    && fs::read(path)? == contents.as_ref(),
                                "the file has changed"
                            );
                        }
                    }
                    let about = |item: &TrashItem| {
                        ctx.expect(path, (Some(path), &item.trashed_path), OpReport::one())
                    };
                    trash::trash_noted(path, &about).map(|_| ())
                },
            )),
            HistoryAction::Link { links, .. } => {
                let paths: Vec<_> = links.iter().rev().map(|(link, _)| link).collect();
                let targets: HashMap<_, _> = links
                    .iter()
                    .map(|(link, target)| (link.as_path(), target))
                    .collect();
                Ok(unmake_each("Undo Link", paths.into_iter(), ctx, |link| {
                    let target = targets.get(link).context("the link has no target")?;
                    anyhow::ensure!(
                        same_file(target, link)
                            || fs::read_link(link).ok().as_ref() == Some(target),
                        "the link has changed"
                    );
                    Ok(fs::remove_file(link)?)
                }))
            }
            HistoryAction::Chmod { change } => Ok(change.replay_mode(true, ctx)),
            HistoryAction::Chown { change } => Ok(change.replay_owner(true, ctx)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_names_for_long_files_still_fit_the_drive() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            format!("{}.txt", "M".repeat(250)),
            format!("{}.txt", "\u{e9}".repeat(125)),
            format!("a.{}", "x".repeat(250)),
        ] {
            let first = dir.path().join(&name);
            fs::write(&first, "1").unwrap();
            for _ in 0..2 {
                let next = unique_path(&first);
                fs::write(&next, "2").unwrap();
                assert!(next.to_str().is_some());
                assert_eq!(
                    name.ends_with(".txt"),
                    next.extension() == Some("txt".as_ref())
                );
            }
            assert_eq!(fs::read_to_string(&first).unwrap(), "1");
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 9);
    }

    #[test]
    fn a_partial_move_reports_done_skipped_failed_and_cancelled_items() {
        let dir = tempfile::tempdir().unwrap();
        let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
        fs::create_dir(&src).unwrap();
        fs::create_dir(&dst).unwrap();
        for name in ["a", "b"] {
            fs::write(src.join(name), name).unwrap();
        }
        fs::write(dst.join("b"), "kept").unwrap();
        let skip = OpContext {
            conflict: Some(Arc::new(|_| ConflictChoice::Skip)),
            ..Default::default()
        };
        let paths = [src.join("a"), src.join("b"), src.join("gone")];

        let report = move_paths(&paths, &dst, &skip);

        assert_eq!(report.summary(), "1 failed · 1 done · 1 skipped");
        assert_eq!(report.completed, vec![(src.join("a"), dst.join("a"))]);
        assert_eq!(fs::read(dst.join("b")).unwrap(), b"kept");
        skip.cancel.store(true, Ordering::Release);
        let report = move_paths(&[src.join("b")], &dst, &skip);
        assert_eq!(report.summary(), "Cancelled");
    }

    #[test]
    fn a_locked_folder_refuses_new_items_with_a_clear_reason() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("Locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("note.txt"), "x").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        if rustix::process::geteuid().is_root() {
            return;
        }

        assert!(can_write_into(dir.path()));
        assert!(!can_write_into(&locked));
        for error in [
            create_dir(&locked, "New Folder").unwrap_err(),
            create_file(&locked, "new.txt", b"").unwrap_err(),
            rename_one(&locked.join("note.txt"), "renamed.txt").unwrap_err(),
        ] {
            assert_eq!(
                error.to_string(),
                "You do not have permission to change “Locked”"
            );
        }
        assert!(locked.join("note.txt").exists());
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn keep_both_numbers_the_name() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a");
        let dst = dir.path().join("b");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(src.join("x.txt"), "1").unwrap();
        fs::write(dst.join("x.txt"), "2").unwrap();
        let ctx = OpContext {
            conflict: Some(Arc::new(|_| ConflictChoice::KeepBoth)),
            ..OpContext::default()
        };
        copy(&[src.join("x.txt")], &dst, &ctx);
        assert!(dst.join("x (2).txt").exists());
    }

    #[test]
    fn parallel_tree_stamp_matches_sequential_on_nested_hidden_and_links() {
        fn sequential(root: &Path) -> io::Result<TreeStamp> {
            fn walk(
                dir: &Path,
                relative: &Path,
                stamp: &mut TreeStamp,
                ancestors: &mut HashSet<(u64, u64)>,
            ) -> io::Result<()> {
                for entry in fs::read_dir(dir)? {
                    let entry = entry?;
                    let name = entry.file_name();
                    let path = entry.path();
                    let relative = relative.join(&name);
                    let meta = path.symlink_metadata()?;
                    let mut data = relative.as_os_str().as_bytes().to_vec();
                    data.push(node_kind(&meta) as u8);
                    data.extend_from_slice(&meta.dev().to_le_bytes());
                    if !meta.is_dir() {
                        data.extend_from_slice(&meta.size().to_le_bytes());
                    }
                    if meta.is_file()
                        && let Ok(modified) = meta.modified()
                        && let Ok(duration) = modified.duration_since(std::time::UNIX_EPOCH)
                    {
                        data.extend_from_slice(&duration.as_secs().to_le_bytes());
                        data.extend_from_slice(&duration.subsec_nanos().to_le_bytes());
                    }
                    if meta.is_symlink() {
                        data.extend_from_slice(fs::read_link(&path)?.as_os_str().as_bytes());
                    }
                    let mut digest = Checksum::new(ChecksumType::Md5)
                        .ok_or_else(|| io::Error::other("could not start a checksum"))?;
                    digest.update(&data);
                    let digest = digest.digest();
                    for (slot, byte) in stamp.digest.iter_mut().zip(&digest) {
                        *slot ^= byte;
                    }
                    let mut sum = [0u8; 8];
                    sum.copy_from_slice(&digest[..8]);
                    stamp.sum = stamp.sum.wrapping_add(u64::from_le_bytes(sum));
                    stamp.count = stamp.count.wrapping_add(1);
                    if meta.is_dir() {
                        let key = (meta.dev(), meta.ino());
                        if !ancestors.insert(key) {
                            return Err(io::Error::other("folder loop"));
                        }
                        walk(&path, &relative, stamp, ancestors)?;
                        ancestors.remove(&key);
                    }
                }
                Ok(())
            }
            let root_meta = root.symlink_metadata()?;
            let mut stamp = TreeStamp::default();
            let mut ancestors = HashSet::from([(root_meta.dev(), root_meta.ino())]);
            walk(root, Path::new(""), &mut stamp, &mut ancestors)?;
            Ok(stamp)
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("tree");
        fs::create_dir_all(root.join("nested/deep")).unwrap();
        fs::create_dir_all(root.join(".hidden-dir")).unwrap();
        fs::write(root.join("one.txt"), "one").unwrap();
        fs::write(root.join(".hidden"), "hidden").unwrap();
        fs::write(root.join(".hidden-dir/inside"), "inside").unwrap();
        fs::write(root.join("nested/two"), "two").unwrap();
        fs::write(root.join("nested/deep/three"), "three").unwrap();
        std::os::unix::fs::symlink("one.txt", root.join("file-link")).unwrap();
        std::os::unix::fs::symlink("nested", root.join("dir-link")).unwrap();
        std::os::unix::fs::symlink("missing", root.join("broken-link")).unwrap();
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&root, &alias).unwrap();

        let expected = sequential(&root).unwrap();
        assert_eq!(expected.count, 11);
        for _ in 0..8 {
            assert_eq!(tree_stamp(&root).unwrap(), expected);
        }
        assert_eq!(tree_stamp(&alias).unwrap(), sequential(&alias).unwrap());
        let missing = dir.path().join("missing");
        assert!(tree_stamp(&missing).is_err());
        assert!(sequential(&missing).is_err());
    }
}

#[cfg(test)]
mod replace_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicUsize;

    const MANY: usize = 150;
    const STOP_AT: u64 = 100;
    const BATCH: usize = 64;

    fn pair(count: usize) -> (tempfile::TempDir, Vec<PathBuf>, PathBuf) {
        let dir = tempfile::tempdir_in("/var/tmp").unwrap();
        let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
        fs::create_dir(&src).unwrap();
        fs::create_dir(&dst).unwrap();
        let paths = (0..count)
            .map(|i| {
                let path = src.join(i.to_string());
                fs::write(&path, "new").unwrap();
                fs::write(dst.join(i.to_string()), "old").unwrap();
                path
            })
            .collect();
        (dir, paths, dst)
    }

    fn replacing() -> OpContext {
        OpContext {
            replace_all: Arc::new(AtomicBool::new(true)),
            conflict: Some(Arc::new(|conflict: &Conflict| {
                if conflict.is_dir {
                    ConflictChoice::Merge
                } else {
                    ConflictChoice::Replace
                }
            })),
            drafts: Drafts {
                nameless: false,
                ..Drafts::default()
            },
            ..OpContext::default()
        }
    }

    fn names(folder: &Path) -> Vec<String> {
        fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    fn drafts(folder: &Path) -> usize {
        names(folder)
            .iter()
            .filter(|name| name.ends_with(draft::PART_SUFFIX))
            .count()
    }

    fn holding(folder: &Path, text: &str) -> usize {
        names(folder)
            .iter()
            .filter(|name| fs::read_to_string(folder.join(name)).unwrap() == text)
            .count()
    }

    #[test]
    fn replacing_one_or_many_files_keeps_their_mode_and_time() {
        for count in [1, 2, MANY] {
            let (_dir, paths, dst) = pair(count);
            let time = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000);
            for path in &paths {
                fs::set_permissions(path, fs::Permissions::from_mode(0o750)).unwrap();
                let file = fs::File::options().write(true).open(path).unwrap();
                file.set_modified(time).unwrap();
            }

            let report = copy(&paths, &dst, &replacing());

            assert!(report.ok(), "{:?}", report.failed);
            assert_eq!((report.replaced, report.succeeded), (count, count));
            assert_eq!(report.items, count as u64);
            assert_eq!(names(&dst).len(), count);
            assert_eq!(holding(&dst, "new"), count);
            for name in names(&dst) {
                let meta = dst.join(name).metadata().unwrap();
                assert_eq!(meta.mode() & PERMISSIONS, 0o750);
                assert_eq!(meta.modified().unwrap(), time);
            }
        }
    }

    #[test]
    fn cancelling_mid_batch_keeps_the_unreplaced_files_and_leaves_no_drafts() {
        let (_dir, paths, dst) = pair(MANY);
        let mut ctx = replacing();
        let (cancel, watched) = (ctx.cancel.clone(), dst.clone());
        let staged = Arc::new(AtomicUsize::new(0));
        let seen = staged.clone();
        ctx.progress = Some(Arc::new(move |progress: Progress| {
            if progress.done_items == STOP_AT {
                seen.store(drafts(&watched), Ordering::Relaxed);
                cancel.store(true, Ordering::Relaxed);
            }
        }));

        let report = copy(&paths, &dst, &ctx);

        assert_eq!(staged.load(Ordering::Relaxed), STOP_AT as usize - BATCH);
        assert!(report.cancelled);
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert_eq!((report.replaced, report.items), (BATCH, BATCH as u64));
        assert_eq!(drafts(&dst), 0);
        assert_eq!(names(&dst).len(), MANY);
        assert_eq!(holding(&dst, "new"), BATCH);
        assert_eq!(holding(&dst, "old"), MANY - BATCH);
    }

    #[test]
    fn suspending_a_full_batch_leaves_every_unpublished_file_to_resume() {
        let (dir, paths, dst) = pair(BATCH * 2);
        let records = dir.path().join("records");
        let task = crate::task::Task::Copy {
            paths,
            dest: dst.clone(),
        };
        let mut ctx = replacing();
        ctx.journal = Some(Journal::begin_in(&records, &task).unwrap());
        let suspended = ctx.suspended.clone();
        ctx.progress = Some(Arc::new(move |progress| {
            if progress.done_items == (2 * BATCH) as u64 {
                suspended.store(true, Ordering::Release);
            }
        }));

        let first = task.perform(&ctx);
        assert!(first.suspended);
        assert_eq!(first.replaced, BATCH);
        assert_eq!(holding(&dst, "old"), BATCH);
        ctx.journal.unwrap().paused();

        let mut record = crate::journal::unfinished_in(&records).remove(0);
        assert_eq!(record.left, BATCH);
        record.tidy().unwrap();
        let (task, journal) = record.resume().unwrap();
        let ctx = OpContext {
            journal: Some(journal),
            ..replacing()
        };
        let report = task.perform(&ctx);
        assert!(report.ok(), "{:?}", report.failed);
        assert_eq!(report.replaced, BATCH * 2);
        assert_eq!(holding(&dst, "new"), BATCH * 2);
        assert_eq!(drafts(&dst), 0);
    }

    #[test]
    fn a_real_file_named_like_a_pending_draft_is_a_new_copy() {
        let (dir, mut paths, dst) = pair(2);
        let source = dir.path().join("src/0.part");
        fs::write(&source, "third").unwrap();
        paths.push(source.clone());

        let report = copy(&paths, &dst, &replacing());
        assert!(report.ok(), "{:?}", report.failed);
        assert_eq!(report.replaced, 2);
        assert_eq!(report.copied, [(source, dst.join("0.part"))]);
        assert_eq!(fs::read_to_string(dst.join("0.part")).unwrap(), "third");
        assert_eq!(holding(&dst, "new"), 2);
    }

    #[test]
    fn a_swapped_draft_is_neither_published_nor_removed() {
        let (_dir, paths, dst) = pair(2);
        let mut ctx = replacing();
        let part = dst.join("0.part");
        ctx.progress = Some(Arc::new(move |progress| {
            if progress.done_items == 2 {
                fs::remove_file(&part).unwrap();
                fs::write(&part, "unrelated").unwrap();
            }
        }));

        let report = copy(&paths, &dst, &ctx);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].0, paths[0]);
        assert_eq!(report.created, [dst.join("1")]);
        assert_eq!(fs::read_to_string(dst.join("0")).unwrap(), "old");
        assert_eq!(fs::read_to_string(dst.join("0.part")).unwrap(), "unrelated");
        assert_eq!(fs::read_to_string(dst.join("1")).unwrap(), "new");
    }

    #[test]
    fn a_destination_changed_while_waiting_is_kept_and_the_rest_are_replaced() {
        let (_dir, paths, dst) = pair(10);
        let mut ctx = replacing();
        let changed = dst.join("3");
        ctx.progress = Some(Arc::new(move |progress: Progress| {
            if progress.done_items == 5 {
                fs::write(&changed, "edited").unwrap();
            }
        }));

        let report = copy(&paths, &dst, &ctx);

        assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
        assert_eq!(report.failed[0].0, paths[3]);
        assert_eq!((report.replaced, report.items), (9, 9));
        assert_eq!(fs::read_to_string(dst.join("3")).unwrap(), "edited");
        assert_eq!(holding(&dst, "new"), 9);
        assert_eq!(drafts(&dst), 0);
    }

    #[test]
    fn a_locked_folder_mid_batch_fails_alone_and_leaves_no_drafts() {
        if rustix::process::geteuid().is_root() {
            return;
        }
        for after_staging in [false, true] {
            let dir = tempfile::tempdir_in("/var/tmp").unwrap();
            let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
            let folders = ["a", "b", "c"];
            for folder in folders {
                for (root, text) in [(&src, "new"), (&dst, "old")] {
                    let folder = root.join("tree").join(folder);
                    fs::create_dir_all(&folder).unwrap();
                    fs::write(folder.join("file"), text).unwrap();
                }
            }
            let locked = dst.join("tree/b");
            let lock = |path: &Path| {
                fs::set_permissions(path, fs::Permissions::from_mode(0o555)).unwrap();
            };
            let mut ctx = replacing();
            if after_staging {
                ctx.drafts.nameless = true;
                let locked = locked.clone();
                ctx.progress = Some(Arc::new(move |progress: Progress| {
                    if progress.done_items == 3 {
                        lock(&locked);
                    }
                }));
            } else {
                lock(&locked);
            }

            let report = copy(&[src.join("tree")], &dst, &ctx);
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

            assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
            let mut replaced = 0;
            for folder in folders {
                let folder = dst.join("tree").join(folder);
                assert_eq!(names(&folder), ["file"]);
                let wanted = if folder == locked { "old" } else { "new" };
                let text = fs::read_to_string(folder.join("file")).unwrap();
                if after_staging || folder == locked {
                    assert_eq!(text, wanted);
                }
                replaced += usize::from(text == "new");
            }
            assert_eq!(report.replaced, replaced);
        }
    }

    #[test]
    fn replacing_the_same_path_twice_applies_both_in_order() {
        let dir = tempfile::tempdir_in("/var/tmp").unwrap();
        let dst = dir.path().join("dst");
        fs::create_dir(&dst).unwrap();
        fs::write(dst.join("x"), "old").unwrap();
        let mut paths: Vec<_> = ["first", "second"]
            .into_iter()
            .map(|name| {
                let folder = dir.path().join(name);
                fs::create_dir(&folder).unwrap();
                fs::write(folder.join("x"), name).unwrap();
                folder.join("x")
            })
            .collect();
        paths.push(dst.join("x"));

        let report = copy(&paths, &dst, &replacing());

        assert!(report.ok(), "{:?}", report.failed);
        assert_eq!(report.replaced, 2);
        assert_eq!(fs::read_to_string(dst.join("x")).unwrap(), "second");
        assert_eq!(holding(&dst, "second"), 2);
        assert_eq!(drafts(&dst), 0);
    }
}

#[cfg(test)]
mod merge_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn merging_folders_keeps_existing_children() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("new.txt"), "new").unwrap();
        std::fs::write(dst.join("old.txt"), "old").unwrap();
        let ctx = OpContext {
            conflict: Some(Arc::new(|_| ConflictChoice::Merge)),
            ..OpContext::default()
        };
        let report = copy(&[src], &dst, &ctx);
        assert!(report.ok(), "{:?}", report.failed);
        assert!(dst.join("src/new.txt").exists());
        assert!(dst.join("old.txt").exists());
    }

    #[test]
    fn overwritten_items_are_not_recorded_for_undo() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("note");
        let dst = dir.path().join("dst");
        std::fs::create_dir(&dst).unwrap();
        std::fs::write(&src, "new").unwrap();
        std::fs::write(dst.join("note"), "old").unwrap();
        let ctx = OpContext {
            conflict: Some(Arc::new(|_| ConflictChoice::Replace)),
            ..OpContext::default()
        };
        let report = copy(std::slice::from_ref(&src), &dst, &ctx);
        assert!(report.ok(), "{:?}", report.failed);
        assert!(report.copied.is_empty());
        assert_eq!(report.created, vec![dst.join("note")]);
        assert_eq!(std::fs::read_to_string(dst.join("note")).unwrap(), "new");
        let report = move_paths(std::slice::from_ref(&src), &dst, &ctx);
        assert!(report.ok(), "{:?}", report.failed);
        assert!(report.moved.is_empty());
        assert!(!src.exists());
        assert_eq!(std::fs::read_to_string(dst.join("note")).unwrap(), "new");
    }
}

pub(crate) fn is_folder(path: &Path) -> bool {
    if needs_gio(path) {
        let kind =
            gio_file(path).query_file_type(gio::FileQueryInfoFlags::NONE, gio::Cancellable::NONE);
        return kind == gio::FileType::Directory;
    }
    path.is_dir()
}

pub fn is_remote(path: &Path) -> bool {
    if path.is_absolute() {
        return crate::remote::is_gvfs(path);
    }
    path.to_str()
        .and_then(|p| p.split_once("://"))
        .is_some_and(|(scheme, _)| crate::location::is_remote_scheme(scheme))
}

fn is_uri(path: &Path) -> bool {
    !path.is_absolute()
        && path
            .to_str()
            .and_then(|p| p.split_once("://"))
            .is_some_and(|(scheme, rest)| !scheme.is_empty() && !rest.is_empty())
}

fn needs_gio(path: &Path) -> bool {
    is_remote(path) || is_uri(path)
}

pub(crate) fn gio_file(path: &Path) -> gio::File {
    if is_uri(path) {
        gio::File::for_uri(&path.to_string_lossy())
    } else {
        gio::File::for_path(path)
    }
}

fn gio_transfer(paths: &[PathBuf], destination: &Path, moving: bool, ctx: &OpContext) -> OpReport {
    let start = Instant::now();
    let mut job = Transfer::new(ctx, moving);
    job.fit_names = ctx.refuses_names(destination);
    let folder = gio_file(destination);
    let mut earlier = ctx.earlier();
    let blank = OpReport {
        operation: std::mem::take(&mut job.report.operation),
        ..OpReport::default()
    };
    let begun = earlier.under_each(paths);
    let mut report = blank.clone();
    for (_, part) in earlier.parts {
        report.absorb(part);
    }
    for (source, begun) in paths.iter().zip(begun) {
        job.finished_items = report.items;
        job.report = blank.clone();
        job.report.absorb(begun);
        let file = gio_file(source);
        let skipped = job.report.skipped;
        let result = file
            .basename()
            .map(|name| trash::name_before(source).map_or(name, PathBuf::from))
            .context("missing file name")
            .and_then(|name| named::child(&folder, job.fit(name.as_os_str())))
            .and_then(|target| job.gio_item(&file, &target, 0, false, true));
        match result {
            Ok(()) => {
                if job.report.skipped == skipped {
                    job.report.succeeded += 1;
                }
                let _ = ctx.note(|journal| journal.whole(source, &job.report));
            }
            Err(_) if ctx.halt(&mut report) => {
                report.absorb(std::mem::take(&mut job.report));
                break;
            }
            Err(e) => job.report.failed.push((source.clone(), format!("{e:#}"))),
        }
        report.absorb(std::mem::take(&mut job.report));
    }
    report.elapsed = start.elapsed();
    report
}

fn gio_path(file: &gio::File) -> PathBuf {
    if file.is_native()
        && let Some(path) = file.path()
    {
        return path;
    }
    PathBuf::from(file.uri().as_str())
}

fn renames(file: &gio::File) -> bool {
    file.uri_scheme()
        .is_some_and(|scheme| RENAMES_ITSELF.contains(&scheme.as_str()))
}

fn cannot_move_whole(error: &gio::glib::Error) -> bool {
    [
        gio::IOErrorEnum::NotSupported,
        gio::IOErrorEnum::WouldRecurse,
    ]
    .into_iter()
    .any(|kind| error.matches(kind))
}

fn gio_size(file: &gio::File) -> Option<i64> {
    let flags = gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS;
    file.query_info("standard::size", flags, gio::Cancellable::NONE)
        .ok()
        .map(|info| info.size())
}

type GioState = (bool, bool, bool);

#[derive(Clone, Copy, PartialEq, Eq)]
enum GioOutcome {
    Copied,
    Created,
}

impl Transfer<'_> {
    fn gio_attempt(
        &mut self,
        file: &gio::File,
        target: &gio::File,
        overwrite: bool,
    ) -> Result<GioOutcome, gio::glib::Error> {
        let cancel = gio::Cancellable::new();
        let path = gio_path(file);
        let mut flags = gio::FileCopyFlags::NOFOLLOW_SYMLINKS;
        if overwrite {
            flags |= gio::FileCopyFlags::OVERWRITE;
        }
        let whole = flags | gio::FileCopyFlags::NO_FALLBACK_FOR_MOVE;
        if self.moving {
            match file.move_(target, whole, Some(&cancel), None) {
                Ok(()) => return Ok(GioOutcome::Copied),
                Err(e) if cannot_move_whole(&e) => (),
                Err(e) => return Err(e),
            }
        }
        if !overwrite && target.query_exists(Some(&cancel)) {
            return Err(gio::glib::Error::new(
                gio::IOErrorEnum::Exists,
                "the destination already exists",
            ));
        }
        let part = renames(target).then(|| self.gio_part(file, target));
        let part = part.transpose()?;
        let landing = part.as_ref().unwrap_or(target);
        let mut written = 0;
        let result = {
            let mut progress = |done: i64, total: i64| {
                if !self.ctx.wait_here() {
                    cancel.cancel();
                }
                written = written.max(done.max(0) as u64);
                self.ctx.report(Progress {
                    operation: self.report.operation.clone(),
                    current: path.clone(),
                    done_bytes: done.max(0) as u64,
                    total_bytes: total.max(0) as u64,
                    done_items: self.finished_items + self.report.items,
                    ..Default::default()
                });
            };
            let mut how = flags;
            if self.moving {
                how |= gio::FileCopyFlags::ALL_METADATA;
            }
            file.copy(landing, how, Some(&cancel), Some(&mut progress))
        };
        let result = result.and_then(|()| {
            part.as_ref().map_or(Ok(()), |part| {
                part.move_(target, whole, gio::Cancellable::NONE, None)
            })
        });
        if let Some(part) = &part {
            if result.is_err() {
                let _ = part.delete(gio::Cancellable::NONE);
            }
            self.ctx.settled(&gio_path(part));
        }
        match result {
            Err(e) if e.matches(gio::IOErrorEnum::WouldRecurse) => target
                .make_directory(Some(&cancel))
                .map(|_| GioOutcome::Created),
            Ok(()) => {
                if self.moving {
                    file.delete(gio::Cancellable::NONE)?;
                }
                self.report.bytes = self.report.bytes.saturating_add(written);
                Ok(GioOutcome::Copied)
            }
            Err(e) => Err(e),
        }
    }

    fn gio_part(
        &self,
        file: &gio::File,
        target: &gio::File,
    ) -> Result<gio::File, gio::glib::Error> {
        let failed = |why: String| gio::glib::Error::new(gio::IOErrorEnum::Failed, &why);
        let (Some(name), Some(folder)) = (target.basename(), target.parent()) else {
            return Err(failed("missing destination name".into()));
        };
        let mut number = 1;
        loop {
            let part = named::child(&folder, draft::part_name(name.as_os_str(), number))
                .map_err(|e| failed(e.to_string()))?;
            if !part.query_exists(gio::Cancellable::NONE) {
                self.ctx
                    .note(|journal| journal.partial(&gio_path(&part), &gio_path(file), Claim::Name))
                    .map_err(|e| failed(e.to_string()))?;
                return Ok(part);
            }
            number += 1;
        }
    }

    fn gio_directory_snapshot(
        source: &gio::File,
    ) -> Option<(gio::FileInfo, Option<std::time::SystemTime>)> {
        let info = source
            .query_info(
                GIO_DIRECTORY_ATTRIBUTES,
                gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                gio::Cancellable::NONE,
            )
            .ok()?;
        let modified = source
            .path()
            .and_then(|path| fs::symlink_metadata(path).ok())
            .and_then(|meta| meta.modified().ok());
        Some((info, modified))
    }

    fn gio_apply_directory_attributes(
        &self,
        source: &gio::File,
        target: &gio::File,
        info: &gio::FileInfo,
        modified: Option<std::time::SystemTime>,
    ) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        if source.is_native()
            && target.is_native()
            && let (Some(from), Some(to)) = (source.path(), target.path())
        {
            let mut options = fs::File::options();
            options
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW);
            let from = options.open(&from)?;
            let to = options.open(&to)?;
            if info.has_attribute("unix::mode") {
                to.set_permissions(fs::Permissions::from_mode(
                    info.attribute_uint32("unix::mode") & 0o1777,
                ))?;
            }
            copy_attributes(&from, &to, self.moving)?;
            if let Some(time) = modified {
                let _ = to.set_modified(time);
            }
            return Ok(());
        }
        let flags = gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS;
        if info.has_attribute("unix::mode") {
            let mode = info.attribute_uint32("unix::mode") & 0o1777;
            let _ = target.set_attribute_uint32("unix::mode", mode, flags, gio::Cancellable::NONE);
        }
        if info.has_attribute("time::modified") {
            let modified = info.attribute_uint64("time::modified");
            let _ = target.set_attribute_uint64(
                "time::modified",
                modified,
                flags,
                gio::Cancellable::NONE,
            );
        }
        if info.has_attribute("time::modified-usec") {
            let usec = info.attribute_uint32("time::modified-usec");
            let _ = target.set_attribute_uint32(
                "time::modified-usec",
                usec,
                flags,
                gio::Cancellable::NONE,
            );
        }
        Ok(())
    }

    fn gio_begin(&self, from: &Path, target: &gio::File) -> Result<bool> {
        if self.ctx.journal.is_none() || target.query_exists(gio::Cancellable::NONE) {
            return Ok(false);
        }
        let target = gio_path(target);
        self.ctx.note(|journal| journal.making(from, &target))?;
        Ok(true)
    }

    fn gio_begun(&mut self, from: &Path) -> Result<Option<(gio::File, Option<GioState>)>> {
        let Some(target) = self.earlier.making.remove(from) else {
            return Ok(None);
        };
        let kind = |file: &gio::File| {
            file.query_file_type(
                gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                gio::Cancellable::NONE,
            )
        };
        let (file, target) = (gio_file(from), gio_file(&target));
        let state = match (kind(&file), kind(&target)) {
            (_, gio::FileType::Unknown) => None,
            (gio::FileType::Unknown, _) => Some((false, false, true)),
            (gio::FileType::Directory, gio::FileType::Directory) => Some((true, true, true)),
            (_, gio::FileType::Directory) => None,
            _ if !renames(&target) => {
                target.delete(gio::Cancellable::NONE)?;
                None
            }
            _ if gio_size(&file).is_some() && gio_size(&file) == gio_size(&target) => {
                if self.moving {
                    file.delete(gio::Cancellable::NONE)?;
                }
                Some((false, false, true))
            }
            _ => None,
        };
        Ok(Some((target, state)))
    }

    fn gio_item(
        &mut self,
        file: &gio::File,
        wanted: &gio::File,
        depth: usize,
        exact: bool,
        record: bool,
    ) -> Result<()> {
        self.check()?;
        anyhow::ensure!(depth < NESTING_LIMIT, NESTED_TOO_DEEP);
        anyhow::ensure!(
            !wanted.has_prefix(file),
            "cannot transfer a folder into itself"
        );
        let flags = gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS;
        if exact {
            return self.gio_exact(file, wanted, depth);
        }
        let from = gio_path(file);
        if self.ctx.finished(&from) {
            return Ok(());
        }
        let mut target = wanted.clone();
        let skipped = self.report.skipped;
        let mut number = 1;
        let begun = self.gio_begun(&from)?;
        let mut recalled = begun.is_some();
        let done = begun.map(|(earlier, done)| {
            target = earlier;
            done
        });
        let (recurse, created, recorded) = loop {
            self.check()?;
            if let Some(Some(state)) = done {
                break state;
            }
            if !file.equal(&target) {
                let noted = std::mem::take(&mut recalled) || self.gio_begin(&from, &target)?;
                match self.gio_attempt(file, &target, false) {
                    Ok(outcome) => {
                        let created = outcome == GioOutcome::Created;
                        break (created, created, true);
                    }
                    Err(e)
                        if e.matches(gio::IOErrorEnum::Exists)
                            || e.matches(gio::IOErrorEnum::WouldMerge)
                            || e.matches(gio::IOErrorEnum::IsDirectory) =>
                    {
                        if noted {
                            self.ctx.note(|journal| journal.unmade(&from))?;
                        }
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            let directory =
                file.query_file_type(flags, gio::Cancellable::NONE) == gio::FileType::Directory;
            let info = || target.query_info(GIO_CONFLICT_ATTRIBUTES, flags, gio::Cancellable::NONE);
            let dest = info()?;
            let both_dirs = directory && dest.file_type() == gio::FileType::Directory;
            let choice = if number > 1 || (file.equal(&target) && !self.moving) {
                ConflictChoice::KeepBoth
            } else if file.equal(&target) {
                ConflictChoice::Skip
            } else {
                self.ctx.resolve(Conflict {
                    source: gio_path(file),
                    destination: gio_path(&target),
                    is_dir: both_dirs,
                    top_level: depth == 0,
                })
            };
            self.check()?;
            match choice {
                ConflictChoice::Skip => {
                    let part = OpReport {
                        skipped: 1,
                        ..OpReport::default()
                    };
                    self.ctx.part(&from, part, &mut self.report);
                    return Ok(());
                }
                ConflictChoice::KeepBoth => {
                    number += 1;
                    let name = wanted.basename().context("missing destination name")?;
                    let folder = wanted.parent().context("missing destination folder")?;
                    target = named::child(&folder, duplicate_name(&name, directory, number))?;
                }
                ConflictChoice::Merge if both_dirs => {
                    anyhow::ensure!(
                        !file.has_prefix(&target),
                        "cannot merge a folder into its ancestor"
                    );
                    let current = info()?;
                    anyhow::ensure!(
                        current.file_type() == gio::FileType::Directory
                            && current.attribute_string("id::file")
                                == dest.attribute_string("id::file"),
                        "destination changed during merge"
                    );
                    break (true, false, false);
                }
                ConflictChoice::Replace
                    if !directory && dest.file_type() == gio::FileType::Regular =>
                {
                    let current = info()?;
                    anyhow::ensure!(
                        current.file_type() == dest.file_type()
                            && current.etag() == dest.etag()
                            && current.attribute_string("id::file")
                                == dest.attribute_string("id::file"),
                        "destination changed during replacement"
                    );
                    self.gio_attempt(file, &target, true)?;
                    break (false, false, false);
                }
                _ => bail!("cannot replace a folder or special file"),
            }
        };
        if recurse {
            let attributes = if created {
                Self::gio_directory_snapshot(file)
            } else {
                None
            };
            self.gio_children(file, &target, depth, exact, record)?;
            self.check()?;
            if let Some((info, modified)) = attributes {
                self.gio_apply_directory_attributes(file, &target, &info, modified)?;
            }
            if self.moving && !self.stays(&from, skipped) {
                file.delete(gio::Cancellable::NONE)?;
            }
            if recorded && !self.stays(&from, skipped) {
                let apart = |path: &PathBuf| !path.starts_with(&from);
                self.report.moved.retain(|(source, _)| apart(source));
                self.report.copied.retain(|(source, _)| apart(source));
                self.report.receipts.retain(|copy| apart(&copy.source));
            }
        }
        let mut part = OpReport {
            items: 1,
            ..OpReport::default()
        };
        if recorded && record && !self.stays(&from, skipped) {
            let pair = (from.clone(), gio_path(&target));
            if self.moving {
                part.moved.push(pair);
            } else {
                part.receipts.push(CopyRecord::capture(&pair.0, &pair.1));
                part.copied.push(pair);
            }
        }
        if depth > 0 && !recurse {
            self.ctx.part(&from, part, &mut self.report);
        } else {
            self.report.absorb(part);
        }
        if depth == 0 && !self.stays(&from, skipped) {
            if self.moving {
                self.report
                    .completed
                    .push((gio_path(file), gio_path(&target)));
            }
            self.report.created.push(gio_path(&target));
        }
        Ok(())
    }

    fn gio_exact(&mut self, file: &gio::File, target: &gio::File, depth: usize) -> Result<()> {
        let from = gio_path(file);
        if self.ctx.finished(&from) {
            return Ok(());
        }
        let state = match self.gio_begun(&from)? {
            Some((_, state)) => state,
            None => {
                self.gio_begin(&from, target)?;
                None
            }
        };
        let outcome = match state {
            Some((true, ..)) => GioOutcome::Created,
            Some(_) => GioOutcome::Copied,
            None => self.gio_attempt(file, target, false)?,
        };
        if outcome == GioOutcome::Created {
            let attributes = Self::gio_directory_snapshot(file);
            self.gio_children(file, target, depth, true, false)?;
            self.check()?;
            if let Some((info, modified)) = attributes {
                self.gio_apply_directory_attributes(file, target, &info, modified)?;
            }
            if self.moving {
                file.delete(gio::Cancellable::NONE)?;
            }
        }
        let mut part = OpReport {
            items: 1,
            ..OpReport::default()
        };
        if !self.moving && depth == 0 {
            let pair = (from.clone(), gio_path(target));
            part.receipts.push(CopyRecord::capture(&pair.0, &pair.1));
            part.created.push(pair.1.clone());
            part.copied.push(pair);
        }
        self.ctx.part(&from, part, &mut self.report);
        Ok(())
    }

    fn gio_children(
        &mut self,
        file: &gio::File,
        target: &gio::File,
        depth: usize,
        exact: bool,
        record: bool,
    ) -> Result<()> {
        let flags = gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS;
        let children = file.enumerate_children("standard::name", flags, gio::Cancellable::NONE)?;
        let mut entries = Vec::new();
        while let Some(info) = children.next_file(gio::Cancellable::NONE)? {
            self.check()?;
            entries.push(info);
        }
        entries.sort_by_cached_key(named::name);
        for info in entries {
            self.check()?;
            let name = named::name(&info).context("invalid folder entry")?;
            let child = children.child(&info);
            self.gio_item(
                &child,
                &named::child(target, self.fit(name.as_ref()))?,
                depth + 1,
                exact,
                record,
            )
            .with_context(|| gio_path(&child).display().to_string())?;
        }
        if let (_, Some(error)) = children.close(gio::Cancellable::NONE) {
            return Err(error.into());
        }
        Ok(())
    }

    fn gio_replay(&mut self, from: &Path, to: &Path) -> Result<()> {
        if self.ctx.finished(from) {
            return Ok(());
        }
        let source = gio_file(from);
        let target = gio_file(to);
        anyhow::ensure!(!source.equal(&target), "cannot replay an item onto itself");
        self.check()?;
        if let Some(parent) = target.parent() {
            if !parent.query_exists(gio::Cancellable::NONE) {
                parent.make_directory_with_parents(gio::Cancellable::NONE)?;
            }
            if (parent.has_uri_scheme("ftp")
                || parent.has_uri_scheme("ftps")
                || parent.has_uri_scheme("ftpis"))
                && !self.refreshed_ftp.contains(&parent.uri())
            {
                let entries = parent.enumerate_children(
                    "standard::name",
                    gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                    gio::Cancellable::NONE,
                )?;
                if let (_, Some(error)) = entries.close(gio::Cancellable::NONE) {
                    return Err(error.into());
                }
                self.refreshed_ftp.insert(parent.uri());
            }
        }
        self.gio_item(&source, &target, 0, true, false)?;
        self.report.succeeded += 1;
        Ok(())
    }
}

#[cfg(test)]
mod gio_tests {
    use super::*;

    #[test]
    fn merge_moves_only_accepted_children_and_leaves_the_source_when_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source/project");
        let dest = dir.path().join("target");
        let existing = dest.join("project");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&existing).unwrap();
        fs::write(existing.join("old"), "original").unwrap();
        fs::write(source.join("old"), "skipped").unwrap();
        fs::write(source.join("new"), "moved").unwrap();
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
        let report = gio_transfer(std::slice::from_ref(&source), &dest, true, &ctx);
        assert!(report.failed.is_empty(), "{report:?}");
        assert_eq!(report.skipped, 1);
        assert_eq!(fs::read(source.join("old")).unwrap(), b"skipped");
        assert_eq!(fs::read(existing.join("old")).unwrap(), b"original");
        assert_eq!(fs::read(existing.join("new")).unwrap(), b"moved");
        assert!(!source.join("new").exists());
    }

    #[test]
    fn keep_both_preserves_dotted_directory_names_and_file_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let source = root.join("project.v1");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("notes.txt"), "child").unwrap();
        fs::write(root.join("notes.txt"), "file").unwrap();
        let paths = [source.clone(), root.join("notes.txt")];
        let ctx = OpContext::default();
        let report = gio_transfer(&paths, root, false, &ctx);
        assert!(report.ok(), "{report:?}");
        assert_eq!(
            report.copied,
            vec![
                (source.clone(), root.join("project.v1 (2)")),
                (root.join("notes.txt"), root.join("notes (2).txt")),
            ]
        );
        assert_eq!(
            fs::read(root.join("project.v1 (2)/notes.txt")).unwrap(),
            b"child"
        );
        assert_eq!(fs::read(root.join("notes (2).txt")).unwrap(), b"file");
        let report = copy(&paths, root, &ctx);
        assert!(report.ok(), "{report:?}");
        assert_eq!(
            fs::read(root.join("project.v1 (3)/notes.txt")).unwrap(),
            b"child"
        );
        assert_eq!(fs::read(root.join("notes (3).txt")).unwrap(), b"file");
    }

    fn gio_replay_pairs(pairs: &[(PathBuf, PathBuf)], moving: bool) -> OpReport {
        let ctx = OpContext::default();
        let mut job = Transfer::new(&ctx, moving);
        for (from, to) in pairs {
            if let Err(e) = job.gio_replay(from, to) {
                job.report.failed.push((from.clone(), format!("{e:#}")));
            }
        }
        job.report
    }

    #[test]
    fn a_move_stopped_before_clearing_its_source_finds_the_changed_names() {
        let dir = tempfile::tempdir().unwrap();
        let (source, target) = (dir.path().join("a:b"), dir.path().join("a_b"));
        for (folder, name) in [(&source, "c?"), (&target, "c_")] {
            fs::create_dir(folder).unwrap();
            fs::write(folder.join(name), "same").unwrap();
        }
        let landing = Landing {
            target: target.clone(),
            inode: target.symlink_metadata().unwrap().ino(),
            replaces: false,
        };
        let ctx = OpContext::default();
        let mut job = Transfer::new(&ctx, true);
        job.fit_names = true;
        let meta = source.symlink_metadata().unwrap();
        assert!(job.finish_landing(&source, &meta, &landing).unwrap());
        assert!(!source.exists() && target.join("c_").exists());
    }

    fn merge_skipping_files() -> OpContext {
        OpContext {
            conflict: Some(Arc::new(|c| {
                if c.is_dir {
                    ConflictChoice::Merge
                } else {
                    ConflictChoice::Skip
                }
            })),
            ..Default::default()
        }
    }

    #[test]
    fn merged_move_records_only_the_transferred_units() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source/project");
        let dest = dir.path().join("target");
        let existing = dest.join("project");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&existing).unwrap();
        fs::write(existing.join("old"), "kept").unwrap();
        fs::write(source.join("old"), "skipped").unwrap();
        fs::create_dir(source.join("nested")).unwrap();
        fs::write(source.join("nested/leaf"), "leaf").unwrap();
        let report = gio_transfer(
            std::slice::from_ref(&source),
            &dest,
            true,
            &merge_skipping_files(),
        );
        assert!(report.failed.is_empty(), "{report:?}");
        assert_eq!(
            report.moved,
            vec![(source.join("nested"), existing.join("nested"))]
        );
        assert_eq!(report.skipped, 1);
        assert!(source.join("nested").symlink_metadata().is_err());
        assert_eq!(fs::read(existing.join("old")).unwrap(), b"kept");
        assert_eq!(fs::read(source.join("old")).unwrap(), b"skipped");
    }

    #[test]
    fn merged_move_undo_moves_only_the_recorded_children_back_and_redo_applies_it_again() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source/project");
        let dest = dir.path().join("target");
        let existing = dest.join("project");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&existing).unwrap();
        fs::write(existing.join("old"), "kept").unwrap();
        fs::write(source.join("old"), "skipped").unwrap();
        fs::create_dir(source.join("nested")).unwrap();
        fs::write(source.join("nested/leaf"), "leaf").unwrap();
        let report = gio_transfer(
            std::slice::from_ref(&source),
            &dest,
            true,
            &merge_skipping_files(),
        );
        assert!(report.failed.is_empty(), "{report:?}");
        let reversed: Vec<_> = report
            .moved
            .iter()
            .rev()
            .map(|(from, to)| (to.clone(), from.clone()))
            .collect();
        let undone = gio_replay_pairs(&reversed, true);
        assert!(undone.ok(), "{undone:?}");
        assert_eq!(fs::read(source.join("nested/leaf")).unwrap(), b"leaf");
        assert!(existing.join("nested").symlink_metadata().is_err());
        assert_eq!(fs::read(existing.join("old")).unwrap(), b"kept");
        assert_eq!(fs::read(source.join("old")).unwrap(), b"skipped");
        let redone = gio_replay_pairs(&report.moved, true);
        assert!(redone.ok(), "{redone:?}");
        assert_eq!(fs::read(existing.join("nested/leaf")).unwrap(), b"leaf");
        assert!(source.join("nested").symlink_metadata().is_err());
    }

    #[test]
    fn merged_move_undo_rebuilds_a_source_folder_that_was_emptied() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source/project");
        let dest = dir.path().join("target");
        let existing = dest.join("project");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&existing).unwrap();
        fs::write(source.join("first"), "one").unwrap();
        fs::write(source.join("second"), "two").unwrap();
        let report = gio_transfer(
            std::slice::from_ref(&source),
            &dest,
            true,
            &merge_skipping_files(),
        );
        assert!(report.failed.is_empty(), "{report:?}");
        assert_eq!(report.moved.len(), 2);
        assert!(source.symlink_metadata().is_err());
        let reversed: Vec<_> = report
            .moved
            .iter()
            .rev()
            .map(|(from, to)| (to.clone(), from.clone()))
            .collect();
        let undone = gio_replay_pairs(&reversed, true);
        assert!(undone.ok(), "{undone:?}");
        assert_eq!(fs::read(source.join("first")).unwrap(), b"one");
        assert_eq!(fs::read(source.join("second")).unwrap(), b"two");
        assert_eq!(fs::read_dir(&existing).unwrap().count(), 0);
    }

    #[test]
    fn undoing_a_merged_move_gives_the_emptied_folder_its_group_back() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source/project");
        let dest = dir.path().join("target");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(dest.join("project")).unwrap();
        fs::write(source.join("first"), "one").unwrap();
        let made = source.metadata().unwrap();
        let Some((group, _)) = crate::entry::joinable_groups(made.uid())
            .into_iter()
            .find(|(group, _)| *group != made.gid())
        else {
            return;
        };
        std::os::unix::fs::chown(&source, None, Some(group)).unwrap();
        let report = move_paths(
            std::slice::from_ref(&source),
            &dest,
            &merge_skipping_files(),
        );
        assert!(report.ok(), "{report:?}");
        assert!(source.symlink_metadata().is_err());
        let action = HistoryAction::Move {
            pairs: report.moved,
            emptied: report.emptied,
        };
        let undone = action.reverse_with(&OpContext::default()).unwrap();
        assert!(undone.ok(), "{undone:?}");
        assert_eq!(source.metadata().unwrap().gid(), group);
    }

    #[test]
    fn move_undo_refuses_a_recreated_source_and_leaves_both_items() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("note");
        let dst = dir.path().join("dst");
        fs::create_dir(&dst).unwrap();
        fs::write(&src, "moved").unwrap();
        let report = gio_transfer(
            std::slice::from_ref(&src),
            &dst,
            true,
            &OpContext::default(),
        );
        assert!(report.ok(), "{report:?}");
        assert_eq!(report.moved, vec![(src.clone(), dst.join("note"))]);
        fs::write(&src, "mine").unwrap();
        let failed = gio_replay_pairs(&[(dst.join("note"), src.clone())], true);
        assert!(!failed.ok());
        assert_eq!(fs::read(&src).unwrap(), b"mine");
        assert_eq!(fs::read(dst.join("note")).unwrap(), b"moved");
        fs::remove_file(&src).unwrap();
        let undone = gio_replay_pairs(&[(dst.join("note"), src.clone())], true);
        assert!(undone.ok(), "{undone:?}");
        assert_eq!(fs::read(&src).unwrap(), b"moved");
    }

    #[test]
    fn move_redo_refuses_to_overwrite_a_recreated_destination() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("note");
        let dst = dir.path().join("dst");
        fs::create_dir(&dst).unwrap();
        fs::write(&src, "moved").unwrap();
        let report = gio_transfer(
            std::slice::from_ref(&src),
            &dst,
            true,
            &OpContext::default(),
        );
        assert!(report.ok(), "{report:?}");
        let undone = gio_replay_pairs(&[(dst.join("note"), src.clone())], true);
        assert!(undone.ok(), "{undone:?}");
        fs::write(dst.join("note"), "theirs").unwrap();
        let failed = gio_replay_pairs(&report.moved, true);
        assert!(!failed.ok());
        assert_eq!(fs::read(dst.join("note")).unwrap(), b"theirs");
        assert_eq!(fs::read(&src).unwrap(), b"moved");
    }

    #[test]
    fn copy_records_new_items_only_and_never_overwritten_ones() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let dst = root.join("dst");
        fs::create_dir(&dst).unwrap();
        let fresh = root.join("fresh");
        let over = root.join("over");
        fs::write(&fresh, "new").unwrap();
        fs::write(&over, "new").unwrap();
        fs::write(dst.join("over"), "old").unwrap();
        let ctx = OpContext {
            conflict: Some(Arc::new(|_| ConflictChoice::Replace)),
            ..Default::default()
        };
        let report = gio_transfer(&[fresh.clone(), over.clone()], &dst, false, &ctx);
        assert!(report.ok(), "{report:?}");
        assert_eq!(report.copied, vec![(fresh, dst.join("fresh"))]);
        assert_eq!(fs::read(dst.join("over")).unwrap(), b"new");
        let ctx = OpContext {
            conflict: Some(Arc::new(|_| ConflictChoice::Skip)),
            ..Default::default()
        };
        let report = gio_transfer(&[over], &dst, false, &ctx);
        assert_eq!(report.skipped, 1);
        assert!(report.copied.is_empty());
        assert_eq!(fs::read(dst.join("over")).unwrap(), b"new");
    }

    #[test]
    fn copy_redo_restores_the_recorded_destination() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let dst = root.join("dst");
        fs::create_dir(&dst).unwrap();
        let src = root.join("note");
        fs::write(&src, "data").unwrap();
        let report = gio_transfer(
            std::slice::from_ref(&src),
            &dst,
            false,
            &OpContext::default(),
        );
        assert_eq!(report.copied, vec![(src.clone(), dst.join("note"))]);
        assert_eq!(report.copy_records().len(), 1);
        fs::remove_file(dst.join("note")).unwrap();
        let redone = gio_replay_pairs(&report.copied, false);
        assert!(redone.ok(), "{redone:?}");
        assert_eq!(redone.copied, vec![(src.clone(), dst.join("note"))]);
        assert_eq!(redone.copy_records().len(), 1);
        assert_eq!(fs::read(dst.join("note")).unwrap(), b"data");
        let failed = gio_replay_pairs(&report.copied, false);
        assert!(!failed.ok());
        assert_eq!(fs::read(dst.join("note")).unwrap(), b"data");
    }

    fn remote_folder(root: &Path, files: usize) -> gio::File {
        let folder = root.join("folder");
        fs::create_dir_all(folder.join("inner/deep")).unwrap();
        for at in 0..files {
            fs::write(folder.join(format!("inner/deep/{at}")), "gone").unwrap();
        }
        gio::File::for_path(folder)
    }

    #[test]
    fn deleting_a_remote_folder_takes_its_contents_but_not_what_links_point_to() {
        let root = tempfile::tempdir().unwrap();
        let outside = root.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), "keep").unwrap();
        let folder = remote_folder(root.path(), 3);
        let path = folder.path().unwrap();
        std::os::unix::fs::symlink(&outside, path.join("inner/link")).unwrap();
        std::os::unix::fs::symlink("nowhere", path.join("dangling")).unwrap();
        let ctx = OpContext::default();
        let mut sweep = trash::Sweep::new(&ctx, "Delete", std::iter::empty());
        ctx.cancellable(|cancel| sweep_remote(&folder, 0, cancel, &mut sweep))
            .unwrap();
        assert!(path.symlink_metadata().is_err());
        assert_eq!(fs::read(outside.join("keep")).unwrap(), b"keep");
    }

    #[test]
    fn cancelling_a_remote_folder_delete_leaves_the_rest_in_place() {
        let root = tempfile::tempdir().unwrap();
        let folder = remote_folder(root.path(), 200);
        let mut ctx = OpContext::default();
        let cancelled = ctx.cancel.clone();
        ctx.progress = Some(Arc::new(move |_| cancelled.store(true, Ordering::Relaxed)));
        let mut sweep = trash::Sweep::new(&ctx, "Delete", std::iter::empty());
        ctx.cancellable(|cancel| sweep_remote(&folder, 0, cancel, &mut sweep))
            .unwrap_err();
        let left = fs::read_dir(folder.path().unwrap().join("inner/deep")).unwrap();
        assert!((1..200).contains(&left.count()));
    }

    #[test]
    fn cancelling_a_job_interrupts_the_remote_request_it_waits_on() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("note");
        fs::write(&path, "keep").unwrap();
        let ctx = OpContext::default();
        let result = ctx.cancellable(|cancel| {
            let (told, interrupted) = std::sync::mpsc::channel();
            cancel.connect_cancelled(move |_| told.send(()).unwrap());
            ctx.cancel.store(true, Ordering::Relaxed);
            control_changed();
            interrupted.recv().unwrap();
            gio::File::for_path(&path).delete(Some(cancel))
        });
        assert!(result.unwrap_err().matches(gio::IOErrorEnum::Cancelled));
        assert_eq!(fs::read(&path).unwrap(), b"keep");
    }

    fn gio_tree(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut found: Vec<_> = walkdir::WalkDir::new(root)
            .min_depth(1)
            .into_iter()
            .map(|entry| entry.unwrap().into_path())
            .map(|path| {
                let contents = fs::read(&path).unwrap_or_default();
                (path.strip_prefix(root).unwrap().to_owned(), contents)
            })
            .collect();
        found.sort();
        found
    }

    fn gio_paused_at(stop: usize, moving: bool) -> bool {
        let dir = tempfile::tempdir().unwrap();
        let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
        let records = dir.path().join("records");
        fs::create_dir_all(src.join("album/inner")).unwrap();
        fs::create_dir(&dst).unwrap();
        for name in ["album/a", "album/b", "album/inner/c", "single"] {
            fs::write(src.join(name), name.repeat(9_000)).unwrap();
        }
        let expected = gio_tree(&src);
        let paths = vec![src.join("album"), src.join("single")];
        let dest = dst.clone();
        let task = if moving {
            crate::task::Task::Move { paths, dest }
        } else {
            crate::task::Task::Copy { paths, dest }
        };
        let suspended = Arc::new(AtomicBool::new(stop == 0));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut ctx = OpContext {
            journal: Some(Journal::begin_in(&records, &task).unwrap()),
            suspended: suspended.clone(),
            progress: Some(Arc::new(move |_| {
                if calls.fetch_add(1, Ordering::Relaxed) + 1 >= stop {
                    suspended.store(true, Ordering::Release);
                }
            })),
            ..Default::default()
        };
        ctx.journal.as_ref().unwrap().start();
        let first = gio_transfer(&task.items(), &dst, moving, &ctx);
        assert!(first.failed.is_empty(), "{:?}", first.failed);
        let stopped = first.cancelled || first.suspended;
        if stopped {
            ctx.journal.take().unwrap().paused();
            let mut record = crate::journal::unfinished_in(&records).remove(0);
            record.tidy().unwrap();
            let (task, journal) = record.resume().unwrap();
            let left = task.left(&journal.start()).items();
            let ctx = OpContext {
                journal: Some(journal),
                conflict: Some(Arc::new(|conflict| panic!("asked about {conflict:?}"))),
                ..Default::default()
            };
            let report = gio_transfer(&left, &dst, moving, &ctx);
            assert!(report.ok(), "{:?}", report.failed);
        }
        assert!(gio_tree(&dst) == expected, "stopped at {stop}");
        assert_eq!(gio_tree(&src).is_empty(), moving);
        stopped
    }

    #[test]
    fn gio_transfers_continue_from_wherever_they_were_stopped() {
        for (moving, least) in [(false, 3), (true, 1)] {
            let stops = (0..).take_while(|stop| gio_paused_at(*stop, moving));
            assert!(stops.count() >= least);
        }
    }

    #[test]
    fn gio_folder_copies_keep_one_verifiable_receipt_and_detect_nested_edits() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let dst = root.join("dst");
        fs::create_dir(&dst).unwrap();
        let src = root.join("folder");
        fs::create_dir_all(src.join("nested")).unwrap();
        fs::write(src.join("nested/note"), "data").unwrap();
        let report = gio_transfer(
            std::slice::from_ref(&src),
            &dst,
            false,
            &OpContext::default(),
        );
        assert!(report.ok(), "{report:?}");
        assert_eq!(report.copied, vec![(src, dst.join("folder"))]);
        assert_eq!(report.copy_records().len(), 1);
        let record = report.copy_records().pop().unwrap();
        assert!(record.verify().unwrap());
        fs::write(dst.join("folder/nested/note"), "mine").unwrap();
        assert!(record.verify().is_err());
    }

    #[test]
    fn history_replay_routes_uris_through_gio_without_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("note");
        let dst = dir.path().join("moved");
        fs::write(&src, "data").unwrap();
        let from = PathBuf::from(gio_file(&src).uri().as_str());
        let to = PathBuf::from(gio_file(&dst).uri().as_str());
        let ctx = OpContext::default();
        let mut job = Transfer::new(&ctx, true);
        job.replay_pair(&from, &to).unwrap();
        assert!(dst.exists() && !src.exists());
        fs::write(&src, "mine").unwrap();
        assert!(job.replay_pair(&to, &from).is_err());
        assert_eq!(fs::read(&src).unwrap(), b"mine");
        assert_eq!(fs::read(&dst).unwrap(), b"data");
    }

    #[test]
    fn copy_undo_skips_missing_copies_and_refuses_changed_ones() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let src = root.join("note");
        fs::write(&src, "data").unwrap();
        let missing = root.join("missing");
        let record = CopyRecord::capture(&src, &missing);
        assert!(!undo_copy(&record, &OpContext::default()).unwrap());
        let copy = root.join("copy");
        fs::write(&copy, "data").unwrap();
        let undone = HistoryAction::Copy {
            copies: vec![CopyRecord::capture(&src, &copy)],
        }
        .reverse()
        .unwrap();
        assert_eq!((undone.items, copy.exists()), (1, false));
        fs::write(&copy, "data").unwrap();
        let record = CopyRecord::capture(&src, &copy);
        fs::remove_file(&copy).unwrap();
        fs::create_dir(&copy).unwrap();
        fs::write(copy.join("inside"), "keep").unwrap();
        assert!(undo_copy(&record, &OpContext::default()).is_err());
        assert_eq!(fs::read(copy.join("inside")).unwrap(), b"keep");
    }

    #[test]
    fn directory_copy_keeps_permissions_attributes_and_times() {
        use rustix::fs::{XattrFlags, getxattr, getxattr_query, setxattr};
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir(&src).unwrap();
        fs::create_dir(&dst).unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o750)).unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        setxattr(&src, "user.note", b"folder", XattrFlags::empty()).unwrap();
        fs::write(src.join("child.txt"), b"data").unwrap();
        fs::set_permissions(src.join("child.txt"), fs::Permissions::from_mode(0o640)).unwrap();
        fs::File::options()
            .write(true)
            .open(src.join("child.txt"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        setxattr(
            src.join("child.txt"),
            "user.note",
            b"file",
            XattrFlags::empty(),
        )
        .unwrap();
        fs::File::open(&src).unwrap().set_modified(old).unwrap();

        let report = gio_transfer(
            std::slice::from_ref(&src),
            &dst,
            false,
            &OpContext::default(),
        );
        assert!(report.ok(), "{report:?}");
        assert_eq!(report.bytes, 4);
        let out = dst.join("src");
        assert_eq!(
            fs::metadata(&out).unwrap().permissions().mode() & 0o7777,
            0o750
        );
        assert_eq!(fs::metadata(&out).unwrap().modified().unwrap(), old);
        assert_eq!(
            fs::metadata(out.join("child.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o640
        );
        assert_eq!(
            fs::metadata(out.join("child.txt"))
                .unwrap()
                .modified()
                .unwrap(),
            old
        );
        for (path, expected) in [
            (&out, &b"folder"[..]),
            (&out.join("child.txt"), &b"file"[..]),
        ] {
            let len = getxattr_query(path, "user.note").unwrap();
            let mut value = vec![0; len];
            let count = getxattr(path, "user.note", &mut value).unwrap();
            assert_eq!(&value[..count], expected);
        }
    }

    #[test]
    fn cancellation_never_unlinks_a_competing_destination() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let target = dir.path().join("target");
        fs::write(&source, "source").unwrap();
        fs::write(&target, "keep").unwrap();
        let ctx = OpContext::default();
        ctx.cancel.store(true, Ordering::Release);
        let mut transfer = Transfer::new(&ctx, false);
        assert!(
            transfer
                .gio_attempt(&gio_file(&source), &gio_file(&target), false)
                .is_err()
        );
        assert_eq!(fs::read(&target).unwrap(), b"keep");
        assert_eq!(transfer.report.bytes, 0);
    }

    #[test]
    fn partial_directory_move_reports_moved_children_and_the_failing_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir(&src).unwrap();
        fs::create_dir(&dst).unwrap();
        fs::write(src.join("a"), "a").unwrap();
        fs::create_dir(src.join("bdir")).unwrap();
        fs::write(src.join("bdir/leaf"), "leaf").unwrap();
        fs::write(src.join("c"), "c").unwrap();
        fs::create_dir(dst.join("src")).unwrap();
        fs::create_dir(dst.join("src/c")).unwrap();
        let ctx = OpContext {
            conflict: Some(Arc::new(|c| {
                if c.is_dir {
                    ConflictChoice::Merge
                } else {
                    ConflictChoice::Replace
                }
            })),
            ..Default::default()
        };
        let report = gio_transfer(std::slice::from_ref(&src), &dst, true, &ctx);
        assert!(!report.ok());
        assert!(report.completed.is_empty());
        assert_eq!(report.moved.len(), 2);
        assert_eq!(report.failed.len(), 1);
        assert!(report.failed[0].1.contains("src/c"), "{report:?}");
        assert_eq!(fs::read(src.join("c")).unwrap(), b"c");
        assert!(src.join("a").symlink_metadata().is_err());
        assert_eq!(fs::read(dst.join("src/a")).unwrap(), b"a");
        assert_eq!(fs::read(dst.join("src/bdir/leaf")).unwrap(), b"leaf");
        assert_eq!(fs::read_dir(dst.join("src/c")).unwrap().count(), 0);

        let reversed: Vec<_> = report
            .moved
            .iter()
            .rev()
            .map(|(from, to)| (to.clone(), from.clone()))
            .collect();
        let undone = gio_replay_pairs(&reversed, true);
        assert!(undone.ok(), "{undone:?}");
        assert_eq!(fs::read(src.join("a")).unwrap(), b"a");
        assert_eq!(fs::read(src.join("bdir/leaf")).unwrap(), b"leaf");
        assert_eq!(fs::read(src.join("c")).unwrap(), b"c");
        assert!(dst.join("src/a").symlink_metadata().is_err());
        assert!(dst.join("src/bdir").symlink_metadata().is_err());
    }

    #[test]
    fn cancelling_a_merged_move_reports_only_the_children_already_moved() {
        use std::sync::atomic::Ordering;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(dst.join("src")).unwrap();
        fs::create_dir(&src).unwrap();
        fs::write(src.join("first"), "one").unwrap();
        fs::write(src.join("second"), "two").unwrap();
        fs::write(dst.join("src/second"), "theirs").unwrap();
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let trigger = cancel.clone();
        let ctx = OpContext {
            cancel,
            conflict: Some(Arc::new(move |c| {
                if c.is_dir {
                    ConflictChoice::Merge
                } else {
                    trigger.store(true, Ordering::Relaxed);
                    ConflictChoice::Skip
                }
            })),
            ..Default::default()
        };
        let report = gio_transfer(std::slice::from_ref(&src), &dst, true, &ctx);
        assert!(report.cancelled, "{report:?}");
        assert_eq!(
            report.moved,
            vec![(src.join("first"), dst.join("src/first"))]
        );
        assert!(report.completed.is_empty());
        assert_eq!(fs::read(src.join("second")).unwrap(), b"two");
        assert_eq!(fs::read(dst.join("src/second")).unwrap(), b"theirs");
        assert_eq!(fs::read(dst.join("src/first")).unwrap(), b"one");

        let undone = gio_replay_pairs(&[(dst.join("src/first"), src.join("first"))], true);
        assert!(undone.ok(), "{undone:?}");
        assert_eq!(fs::read(src.join("first")).unwrap(), b"one");
        assert_eq!(fs::read(src.join("second")).unwrap(), b"two");
        assert_eq!(fs::read_dir(dst.join("src")).unwrap().count(), 1);
    }

    #[test]
    fn copy_undo_refuses_a_same_type_replacement_without_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let src = root.join("note");
        let dst = root.join("dst");
        fs::create_dir(&dst).unwrap();
        fs::write(&src, "data").unwrap();
        let report = copy(std::slice::from_ref(&src), &dst, &OpContext::default());
        let copy = dst.join("note");
        assert_eq!(report.copied, vec![(src.clone(), copy.clone())]);
        fs::remove_file(&src).unwrap();
        fs::remove_file(&copy).unwrap();
        fs::write(&copy, "mine").unwrap();
        let action = HistoryAction::Copy {
            copies: report.copy_records(),
        };
        assert!(!action.reverse().unwrap().ok());
        assert_eq!(fs::read(&copy).unwrap(), b"mine");
    }

    #[test]
    fn copy_undo_refuses_a_remounted_destination() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let src = root.join("note");
        let copy = root.join("copy");
        fs::write(&src, "data").unwrap();
        fs::write(&copy, "data").unwrap();
        let mut record = CopyRecord::capture(&src, &copy);
        let DestinationIdentity::Local { device, .. } = &mut record.identity else {
            panic!("expected a local identity");
        };
        *device = device.wrapping_add(1);
        assert!(undo_copy(&record, &OpContext::default()).is_err());
        assert_eq!(fs::read(&copy).unwrap(), b"data");
    }

    #[test]
    fn copy_undo_refuses_an_unverifiable_destination() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let src = root.join("note");
        let copy = root.join("copy");
        fs::write(&src, "data").unwrap();
        fs::write(&copy, "data").unwrap();
        let mut record = CopyRecord::capture(&src, &copy);
        record.identity = DestinationIdentity::Unknown;
        assert!(undo_copy(&record, &OpContext::default()).is_err());
        assert_eq!(fs::read(&copy).unwrap(), b"data");
    }

    #[test]
    fn copy_undo_refuses_changed_nested_folder_contents() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let src = root.join("folder");
        let dst = root.join("dst");
        fs::create_dir_all(src.join("nested")).unwrap();
        fs::create_dir(&dst).unwrap();
        fs::write(src.join("nested/note"), "data").unwrap();
        let report = copy(std::slice::from_ref(&src), &dst, &OpContext::default());
        let copy = dst.join("folder");
        fs::write(copy.join("nested/note"), "mine").unwrap();
        let action = HistoryAction::Copy {
            copies: report.copy_records(),
        };
        assert!(!action.reverse().unwrap().ok());
        assert_eq!(fs::read(copy.join("nested/note")).unwrap(), b"mine");
        fs::write(copy.join("added"), "new").unwrap();
        assert!(!action.reverse().unwrap().ok());
        assert_eq!(fs::read(copy.join("added")).unwrap(), b"new");
    }

    #[test]
    fn copy_undo_leaves_a_renamed_copy_alone_and_redo_makes_a_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let src = root.join("note");
        let dst = root.join("dst");
        fs::create_dir(&dst).unwrap();
        fs::write(&src, "data").unwrap();
        let report = copy(std::slice::from_ref(&src), &dst, &OpContext::default());
        let copy = dst.join("note");
        let moved = dst.join("renamed");
        fs::rename(&copy, &moved).unwrap();
        let action = HistoryAction::Copy {
            copies: report.copy_records(),
        };
        let undone = action.reverse().unwrap();
        assert!(undone.ok(), "{undone:?}");
        assert_eq!(fs::read(&moved).unwrap(), b"data");
        assert!(!copy.exists());
        let (redo, retry) = action.reconciled(true, &undone);
        assert!(retry.is_none());
        let redone = redo.unwrap().forward(&OpContext::default()).unwrap();
        assert!(redone.ok(), "{redone:?}");
        assert_eq!(fs::read(&copy).unwrap(), b"data");
        assert_eq!(fs::read(&moved).unwrap(), b"data");
    }

    #[test]
    fn copy_undo_refuses_a_replaced_folder_of_the_same_type() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let src = root.join("folder");
        let dst = root.join("dst");
        fs::create_dir(&src).unwrap();
        fs::create_dir(&dst).unwrap();
        fs::write(src.join("note"), "data").unwrap();
        let report = copy(std::slice::from_ref(&src), &dst, &OpContext::default());
        let copy = dst.join("folder");
        fs::remove_dir_all(&copy).unwrap();
        fs::create_dir(&copy).unwrap();
        fs::write(copy.join("mine"), "keep").unwrap();
        let action = HistoryAction::Copy {
            copies: report.copy_records(),
        };
        assert!(!action.reverse().unwrap().ok());
        assert_eq!(fs::read(copy.join("mine")).unwrap(), b"keep");
    }

    #[test]
    fn replacing_a_link_through_gio_is_refused_and_leaves_the_target_alone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let dst = root.join("dst");
        fs::create_dir(&dst).unwrap();
        let outside = root.join("outside");
        fs::write(&outside, "original").unwrap();
        std::os::unix::fs::symlink(&outside, dst.join("note")).unwrap();
        let src = root.join("note");
        fs::write(&src, "copy").unwrap();
        let ctx = OpContext {
            conflict: Some(Arc::new(|_| ConflictChoice::Replace)),
            ..Default::default()
        };
        let report = gio_transfer(std::slice::from_ref(&src), &dst, false, &ctx);
        assert!(!report.ok());
        assert_eq!(fs::read(&outside).unwrap(), b"original");
        assert_eq!(fs::read(dst.join("note")).unwrap(), b"original");
        assert!(dst.join("note").is_symlink());
        assert_eq!(fs::read(&src).unwrap(), b"copy");
    }

    #[test]
    fn gio_transfer_rejects_root_paths_without_passing_slash_to_child() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("dst");
        fs::create_dir(&dst).unwrap();
        let ctx = OpContext::default();
        for source in [PathBuf::from("/"), PathBuf::from("sftp://host/")] {
            let report = gio_transfer(&[source], &dst, false, &ctx);
            assert!(!report.ok());
            assert_eq!(report.failed.len(), 1);
        }
    }
}
