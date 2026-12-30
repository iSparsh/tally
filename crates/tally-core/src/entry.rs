use std::cmp::Ordering;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::Metadata;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, LazyLock, OnceLock, PoisonError, RwLock};
use std::time::SystemTime;

use chrono::{DateTime, Datelike, Local};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkState {
    Unchecked,
    File,
    Folder,
    Missing,
    Loop,
    Inaccessible,
}

#[derive(Clone, Debug, Default)]
struct DetailsExtra {
    remote_version: Option<crate::remote::Version>,
    error: Option<Box<str>>,
}

#[derive(Clone, Debug, Default)]
pub struct Details {
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub accessed: Option<SystemTime>,
    pub created: Option<SystemTime>,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub inode: u64,
    pub dev: u64,
    extra: Option<Box<DetailsExtra>>,
}

static UNREAD: Details = Details {
    size: 0,
    modified: None,
    accessed: None,
    created: None,
    mode: 0,
    uid: 0,
    gid: 0,
    nlink: 1,
    inode: 0,
    dev: 0,
    extra: None,
};

pub const ROOT: u32 = 0;
const FOLDER_MIME: &str = "inode/directory";
const UNCOUNTED: u64 = u64::MAX;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rights {
    pub permissions: bool,
    pub owner: bool,
    pub group: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Measured {
    pub size: Option<u64>,
    pub items: Option<u64>,
    pub partial: bool,
}

impl Measured {
    pub fn whole(size: u64, items: u64) -> Self {
        Self {
            size: Some(size),
            items: Some(items),
            partial: false,
        }
    }
}

#[derive(Debug, Default)]
struct Flag(AtomicBool);

impl Clone for Flag {
    fn clone(&self) -> Self {
        Self(AtomicBool::new(self.0.load(AtomicOrdering::Relaxed)))
    }
}

#[derive(Debug)]
struct Count(AtomicU64);

#[derive(Debug, Default)]
struct Score(AtomicU32);

impl Clone for Score {
    fn clone(&self) -> Self {
        Self(AtomicU32::new(self.0.load(AtomicOrdering::Relaxed)))
    }
}

impl Default for Count {
    fn default() -> Self {
        Self(AtomicU64::new(UNCOUNTED))
    }
}

impl Clone for Count {
    fn clone(&self) -> Self {
        Self(AtomicU64::new(self.0.load(AtomicOrdering::Relaxed)))
    }
}

impl Count {
    fn get(&self) -> Option<u64> {
        let value = self.0.load(AtomicOrdering::Relaxed);
        (value != UNCOUNTED).then_some(value)
    }

    fn set(&self, value: Option<u64>) {
        self.0
            .store(value.unwrap_or(UNCOUNTED), AtomicOrdering::Relaxed);
    }
}

#[derive(Clone, Debug, Default)]
struct FolderMeasure {
    size: Count,
    items: Count,
    partial: Flag,
}

#[derive(Clone, Debug)]
pub struct Entry {
    folder: Arc<OsString>,
    pub name: Box<str>,
    rare: Option<Box<Rare>>,
    details: OnceLock<Details>,
    mime: OnceLock<Option<&'static Mime>>,
    measured: OnceLock<Box<FolderMeasure>>,
    score: Score,
    pub kind: EntryKind,
    pub link_state: LinkState,
    pub hidden: bool,
    pub backup: bool,
}

#[derive(Clone, Debug, Default)]
struct Rare {
    leaf: Option<Box<OsStr>>,
    raw_name: Option<Box<OsStr>>,
    link_target: Option<PathBuf>,
    archive_index: Option<usize>,
    real_path: Option<PathBuf>,
}

#[derive(Debug)]
struct Mime {
    name: String,
    label: Option<String>,
}

pub(crate) fn split_path(path: &Path) -> (&OsStr, &OsStr) {
    let bytes = path.as_os_str().as_bytes();
    let start = bytes.iter().rposition(|c| *c == b'/').map_or(0, |i| i + 1);
    let (folder, leaf) = bytes.split_at(start);
    (OsStr::from_bytes(folder), OsStr::from_bytes(leaf))
}

impl std::ops::Deref for Entry {
    type Target = Details;

    fn deref(&self) -> &Details {
        self.details.get().unwrap_or(&UNREAD)
    }
}

impl std::ops::DerefMut for Entry {
    fn deref_mut(&mut self) -> &mut Details {
        self.details.get_or_init(|| UNREAD.clone());
        #[expect(clippy::expect_used)]
        self.details.get_mut().expect("details were just filled")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
    Other,
}

impl Entry {
    pub fn is_dir(&self) -> bool {
        self.kind == EntryKind::Dir
    }

    pub fn is_file(&self) -> bool {
        self.kind == EntryKind::File
    }

    pub fn is_symlink(&self) -> bool {
        self.kind == EntryKind::Symlink
    }

    pub fn is_dir_like(&self) -> bool {
        self.kind == EntryKind::Dir || (self.is_symlink() && self.link_state == LinkState::Folder)
    }

    pub fn link_problem(&self) -> Option<&'static str> {
        match self.link_state {
            LinkState::Missing => Some("The link target is missing."),
            LinkState::Loop => Some("The link points back to itself."),
            LinkState::Inaccessible => Some("The link target is inaccessible."),
            _ => None,
        }
    }

    pub fn type_label(&self) -> String {
        type_label(self)
    }

    pub fn known_type_label(&self) -> Option<String> {
        plain_label(self).or_else(|| match self.mime.get()? {
            Some(mime) => Some(mime.label.clone().unwrap_or_else(|| extension_label(self))),
            None => Some(extension_label(self)),
        })
    }

    pub fn size_or_folder(&self) -> Option<u64> {
        if self.is_dir_like() {
            self.folder_size()
        } else {
            Some(self.size)
        }
    }

    pub(crate) fn described(
        path: PathBuf,
        folder: bool,
        size: u64,
        modified: Option<SystemTime>,
    ) -> Entry {
        let mut entry = Self::unlisted(path);
        entry.kind = if folder {
            EntryKind::Dir
        } else {
            EntryKind::File
        };
        entry.size = size;
        entry.modified = modified;
        entry
    }

    pub(crate) fn from_uri(folder: Arc<OsString>, leaf: &OsStr, name: &OsStr) -> Entry {
        let mut entry = Self::named(folder, leaf);
        if name != leaf {
            entry.rename(name);
        }
        entry
    }

    pub(crate) fn unlisted(path: PathBuf) -> Entry {
        let (folder, leaf) = split_path(&path);
        let mut entry = Self::named(Arc::new(folder.to_os_string()), leaf);
        let raw = path.file_name().unwrap_or(path.as_os_str());
        if raw != leaf {
            entry.rename(raw);
        }
        entry
    }

    fn named(folder: Arc<OsString>, leaf: &OsStr) -> Entry {
        let mut entry = Entry {
            folder,
            name: Box::default(),
            rare: None,
            details: OnceLock::new(),
            mime: OnceLock::new(),
            measured: OnceLock::new(),
            score: Score::default(),
            kind: EntryKind::Other,
            link_state: LinkState::Unchecked,
            hidden: false,
            backup: false,
        };
        match leaf.to_str() {
            Some(name) => entry.name = name.into(),
            None => {
                entry.rare().leaf = Some(leaf.into());
                entry.rename(leaf);
            }
        }
        entry.hidden = entry.name.starts_with('.');
        entry.backup = entry.name.ends_with('~') && !entry.hidden;
        entry
    }

    fn rare(&mut self) -> &mut Rare {
        self.rare.get_or_insert_default()
    }

    pub fn rename(&mut self, name: &OsStr) {
        if self.rare.as_ref().is_none_or(|rare| rare.leaf.is_none()) {
            self.rare().leaf = Some(OsStr::new(&*self.name).into());
        }
        self.rare().raw_name = name.to_str().is_none().then(|| name.into());
        self.name = name.to_string_lossy().into();
        self.hidden = self.name.starts_with('.');
        self.backup = self.name.ends_with('~') && !self.hidden;
    }

    fn leaf(&self) -> &OsStr {
        self.rare
            .as_ref()
            .and_then(|rare| rare.leaf.as_deref())
            .unwrap_or_else(|| OsStr::new(&*self.name))
    }

    pub fn path(&self) -> PathBuf {
        let leaf = self.leaf();
        let mut path = OsString::with_capacity(self.folder.len() + leaf.len());
        path.push(self.folder.as_os_str());
        path.push(leaf);
        path.into()
    }

    pub fn is_at(&self, path: &Path) -> bool {
        split_path(path) == (self.folder.as_os_str(), self.leaf())
    }

    pub(crate) fn parts(&self) -> (&OsStr, &OsStr) {
        (self.folder.as_os_str(), self.leaf())
    }

    pub fn link_target(&self) -> Option<&Path> {
        self.rare.as_ref()?.link_target.as_deref()
    }

    pub(crate) fn set_link_target(&mut self, target: Option<PathBuf>) {
        if target.is_some() || self.rare.is_some() {
            self.rare().link_target = target;
        }
    }

    pub fn real_path(&self) -> Option<&Path> {
        self.rare.as_ref()?.real_path.as_deref()
    }

    pub fn place(&self) -> PathBuf {
        match self.real_path() {
            Some(path) => path.to_path_buf(),
            None => self.path(),
        }
    }

    pub fn set_real_path(&mut self, path: Option<PathBuf>) {
        if path.is_some() || self.rare.is_some() {
            self.rare().real_path = path;
        }
    }

    pub fn archive_index(&self) -> Option<usize> {
        self.rare.as_ref()?.archive_index
    }

    pub fn set_archive_index(&mut self, index: Option<usize>) {
        if index.is_some() || self.rare.is_some() {
            self.rare().archive_index = index;
        }
    }

    pub(crate) fn listed(
        folder: Arc<OsString>,
        leaf: &OsStr,
        kind: EntryKind,
        follow_links: bool,
    ) -> Entry {
        let mut entry = Self::named(folder, leaf);
        entry.kind = kind;
        entry.resolve_link(follow_links);
        entry
    }

    pub(crate) fn listed_with_details(
        folder: Arc<OsString>,
        leaf: &OsStr,
        kind: EntryKind,
        details: Details,
        follow_links: bool,
    ) -> Entry {
        let mut entry = Self::listed(folder, leaf, kind, follow_links);
        entry.details = OnceLock::from(details);
        entry.mime();
        entry
    }

    pub fn from_path(path: impl Into<PathBuf>, follow_links: bool) -> Entry {
        let path = path.into();
        let mut entry = Self::unlisted(path.clone());
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                entry.kind = meta.file_type().into();
                entry.details = OnceLock::from(Details::from(&meta));
            }
            Err(e) => entry.set_error(Some(e.to_string().into())),
        }
        entry.resolve_link(follow_links);
        entry.mime();
        entry
    }

    fn resolve_link(&mut self, follow_links: bool) {
        if self.kind != EntryKind::Symlink {
            return;
        }
        let path = self.path();
        self.set_link_target(std::fs::read_link(&path).ok());
        if !follow_links {
            return;
        }
        self.link_state = match std::fs::metadata(&path) {
            Ok(target) if target.is_dir() => LinkState::Folder,
            Ok(_) => LinkState::File,
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => LinkState::Loop,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                LinkState::Missing
            }
            Err(_) => LinkState::Inaccessible,
        };
    }

    pub fn from_archive(
        source: &Path,
        inner: &[String],
        name: String,
        is_dir: bool,
        size: u64,
        modified: Option<SystemTime>,
        index: usize,
    ) -> Entry {
        let mut path = source.to_path_buf();
        for part in inner {
            path.push(part);
        }
        path.push(&name);
        let mut entry = Self::unlisted(path);
        if *entry.name != *name {
            entry.rename(OsStr::new(&name));
        }
        entry.backup = name.ends_with('~');
        entry.kind = if is_dir {
            EntryKind::Dir
        } else {
            EntryKind::File
        };
        entry.size = size;
        entry.modified = modified;
        entry.set_archive_index(Some(index));
        if !is_dir && !entry.name.contains('\0') {
            entry.set_mime(crate::xdg::filename_mime(Path::new(&*entry.name)).as_deref());
        }
        entry
    }

    pub fn has_details(&self) -> bool {
        self.details.get().is_some()
    }

    pub fn has_mime(&self) -> bool {
        self.mime.get().is_some()
    }

    pub fn read_details(&self) {
        self.details
            .get_or_init(|| Details::of(std::fs::symlink_metadata(self.path())));
    }

    pub(crate) fn read_details_at(&self, folder: &impl AsFd) {
        self.details
            .get_or_init(|| Details::at(folder, self.leaf()).unwrap_or_else(Details::failed));
    }

    pub fn mime(&self) -> Option<&str> {
        self.mime
            .get_or_init(|| {
                if self.is_dir_like() {
                    return Some(Mime::of(FOLDER_MIME));
                }
                crate::xdg::with_filename_mime(Path::new(&*self.name), |mime| mime.map(Mime::of))
            })
            .map(|mime| mime.name.as_str())
    }

    pub(crate) fn retype(&mut self) {
        self.mime = OnceLock::new();
        self.mime();
    }

    pub fn known_mime(&self) -> Option<&str> {
        self.mime.get()?.map(|mime| mime.name.as_str())
    }

    pub(crate) fn set_mime(&mut self, mime: Option<&str>) {
        self.mime = OnceLock::from(mime.map(Mime::of));
    }

    #[cfg(test)]
    pub(crate) fn has_rare(&self) -> bool {
        self.rare.is_some()
    }

    #[cfg(test)]
    pub(crate) fn shares_folder(&self, other: &Entry) -> bool {
        Arc::ptr_eq(&self.folder, &other.folder)
    }

    pub fn raw_name(&self) -> &OsStr {
        self.rare
            .as_ref()
            .and_then(|rare| rare.raw_name.as_deref())
            .unwrap_or_else(|| OsStr::new(&*self.name))
    }

    pub fn folder_size(&self) -> Option<u64> {
        self.measured.get().and_then(|m| m.size.get())
    }

    pub fn folder_items(&self) -> Option<u64> {
        self.measured.get().and_then(|m| m.items.get())
    }

    pub fn folder(&self) -> Measured {
        self.measured
            .get()
            .map_or_else(Measured::default, |m| Measured {
                size: m.size.get(),
                items: m.items.get(),
                partial: m.partial.0.load(AtomicOrdering::Relaxed),
            })
    }

    pub fn set_folder(&self, found: Measured) {
        if found == Measured::default() && self.measured.get().is_none() {
            return;
        }
        let m = self
            .measured
            .get_or_init(|| Box::new(FolderMeasure::default()));
        m.size.set(found.size);
        m.items.set(found.items);
        m.partial.0.store(found.partial, AtomicOrdering::Relaxed);
    }

    pub fn score(&self) -> u32 {
        self.score.0.load(AtomicOrdering::Relaxed)
    }

    pub fn set_score(&self, score: u32) {
        self.score.0.store(score, AtomicOrdering::Relaxed);
    }

    pub fn measured_size(&self) -> u64 {
        self.size_or_folder().unwrap_or(0)
    }

    pub fn rights(&self, euid: u32) -> Rights {
        let fixed = !self.has_details()
            || self.error().is_some()
            || self.kind == EntryKind::Symlink
            || self.archive_index().is_some()
            || !self.path().is_absolute();
        if fixed {
            return Rights::default();
        }
        let holds = euid == ROOT || self.uid == euid;
        Rights {
            permissions: holds,
            owner: euid == ROOT,
            group: holds,
        }
    }

    pub fn permissions(&self) -> String {
        mode_string(self.mode, self.kind)
    }

    pub fn owner(&self) -> String {
        user_name(self.uid)
    }

    pub fn group(&self) -> String {
        group_name(self.gid)
    }
}

impl Details {
    pub fn error(&self) -> Option<&str> {
        self.extra.as_ref()?.error.as_deref()
    }

    pub fn set_error(&mut self, error: Option<Box<str>>) {
        if let Some(error) = error {
            self.extra.get_or_insert_default().error = Some(error);
        } else if let Some(extra) = self.extra.as_mut() {
            extra.error = None;
            if extra.remote_version.is_none() {
                self.extra = None;
            }
        }
    }

    pub(crate) fn remote_version(&self) -> Option<&crate::remote::Version> {
        self.extra.as_ref()?.remote_version.as_ref()
    }

    pub(crate) fn set_remote_version(&mut self, version: Option<crate::remote::Version>) {
        if let Some(version) = version {
            self.extra.get_or_insert_default().remote_version = Some(version);
        } else if let Some(extra) = self.extra.as_mut() {
            extra.remote_version = None;
            if extra.error.is_none() {
                self.extra = None;
            }
        }
    }

    fn of(meta: std::io::Result<Metadata>) -> Details {
        match meta {
            Ok(meta) => Details::from(&meta),
            Err(error) => Details::failed(error),
        }
    }

    fn failed(error: impl std::fmt::Display) -> Details {
        let mut details = UNREAD.clone();
        details.set_error(Some(error.to_string().into()));
        details
    }

    pub(crate) fn at(folder: &impl AsFd, name: &OsStr) -> std::io::Result<Details> {
        use rustix::fs::{AtFlags, StatxFlags, StatxTimestamp};
        let stat = rustix::fs::statx(
            folder,
            name,
            AtFlags::SYMLINK_NOFOLLOW,
            StatxFlags::BASIC_STATS | StatxFlags::BTIME,
        )?;
        let known = StatxFlags::from_bits_retain(stat.stx_mask);
        let time = |at: StatxTimestamp| {
            let nanos = std::time::Duration::from_nanos(at.tv_nsec.into());
            system_time_from_unix(at.tv_sec).and_then(|time| time.checked_add(nanos))
        };
        Ok(Details {
            size: stat.stx_size,
            modified: time(stat.stx_mtime),
            accessed: time(stat.stx_atime),
            created: known
                .contains(StatxFlags::BTIME)
                .then(|| time(stat.stx_btime))
                .flatten(),
            mode: stat.stx_mode.into(),
            uid: stat.stx_uid,
            gid: stat.stx_gid,
            nlink: stat.stx_nlink,
            inode: stat.stx_ino,
            dev: rustix::fs::makedev(stat.stx_dev_major, stat.stx_dev_minor),
            extra: None,
        })
    }
}

impl From<&Metadata> for Details {
    fn from(meta: &Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Details {
            size: meta.len(),
            modified: meta.modified().ok(),
            accessed: meta.accessed().ok(),
            created: meta.created().ok(),
            mode: meta.mode(),
            uid: meta.uid(),
            gid: meta.gid(),
            nlink: meta.nlink() as u32,
            inode: meta.ino(),
            dev: meta.dev(),
            extra: None,
        }
    }
}

impl From<std::fs::FileType> for EntryKind {
    fn from(kind: std::fs::FileType) -> Self {
        if kind.is_symlink() {
            EntryKind::Symlink
        } else if kind.is_dir() {
            EntryKind::Dir
        } else if kind.is_file() {
            EntryKind::File
        } else {
            EntryKind::Other
        }
    }
}

pub fn type_label(entry: &Entry) -> String {
    entry.mime();
    entry.known_type_label().unwrap_or_default()
}

fn plain_label(entry: &Entry) -> Option<String> {
    let label = match entry.kind {
        EntryKind::Dir => "Folder",
        EntryKind::Symlink => match entry.link_state {
            LinkState::Folder => "Link to folder",
            LinkState::Missing | LinkState::Loop => "Broken link",
            LinkState::Inaccessible => "Inaccessible link",
            _ => "Symbolic link",
        },
        EntryKind::File if entry.name.ends_with(crate::operations::draft::PART_SUFFIX) => {
            "Unfinished file"
        }
        EntryKind::File | EntryKind::Other => return None,
    };
    Some(label.into())
}

fn extension_label(entry: &Entry) -> String {
    let ext = Path::new(&*entry.name)
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_uppercase())
        .unwrap_or_default();
    if ext.is_empty() {
        "File".into()
    } else {
        format!("{ext} file")
    }
}

static MIMES: LazyLock<RwLock<HashMap<&'static str, &'static Mime>>> =
    LazyLock::new(RwLock::default);

impl Mime {
    fn of(name: &str) -> &'static Mime {
        let known = MIMES.read().unwrap_or_else(PoisonError::into_inner);
        if let Some(mime) = known.get(name) {
            return mime;
        }
        drop(known);
        let valid = !(name.is_empty() || name.contains('\0'));
        if valid {
            crate::xdg::mime_icons(name);
        }
        let named = valid && !gio::content_type_is_unknown(name);
        let label = named.then(|| gio::content_type_get_description(name).to_string());
        let mut known = MIMES.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(mime) = known.get(name) {
            return mime;
        }
        let mime: &'static Mime = Box::leak(Box::new(Mime {
            name: name.to_owned(),
            label,
        }));
        known.insert(&mime.name, mime);
        mime
    }
}

pub fn mode_string(mode: u32, kind: EntryKind) -> String {
    let mut out = String::with_capacity(10);
    out.push(match kind {
        EntryKind::Dir => 'd',
        EntryKind::Symlink => 'l',
        EntryKind::Other => '?',
        EntryKind::File => '-',
    });
    for shift in [6, 3, 0] {
        let bits = (mode >> shift) & 0o7;
        out.push(if bits & 4 != 0 { 'r' } else { '-' });
        out.push(if bits & 2 != 0 { 'w' } else { '-' });
        out.push(if bits & 1 != 0 { 'x' } else { '-' });
    }
    out
}

pub fn user_name(uid: u32) -> String {
    passwd_field(uid, 0).unwrap_or_else(|| uid.to_string())
}

pub fn group_name(gid: u32) -> String {
    passwd_field(gid, 1).unwrap_or_else(|| gid.to_string())
}

pub fn all_users() -> Vec<(u32, String)> {
    by_name(named_ids(0).iter().map(|(id, name)| (*id, name.clone())))
}

pub fn joinable_groups(euid: u32) -> Vec<(u32, String)> {
    if euid == ROOT {
        return by_name(named_ids(1).iter().map(|(id, name)| (*id, name.clone())));
    }
    let mut mine: Vec<u32> = rustix::process::getgroups()
        .unwrap_or_default()
        .into_iter()
        .chain([rustix::process::getegid()])
        .map(rustix::process::Gid::as_raw)
        .collect();
    mine.sort_unstable();
    mine.dedup();
    by_name(mine.into_iter().map(|gid| (gid, group_name(gid))))
}

fn by_name(ids: impl Iterator<Item = (u32, String)>) -> Vec<(u32, String)> {
    let mut ids: Vec<_> = ids.collect();
    ids.sort_by(|(a, first), (b, second)| natural_cmp(first, second).then(a.cmp(b)));
    ids
}

fn passwd_field(id: u32, field: usize) -> Option<String> {
    named_ids(field).get(&id).cloned()
}

fn named_ids(field: usize) -> &'static HashMap<u32, String> {
    static USERS: OnceLock<HashMap<u32, String>> = OnceLock::new();
    static GROUPS: OnceLock<HashMap<u32, String>> = OnceLock::new();
    if field == 0 {
        USERS.get_or_init(|| {
            let mut map = HashMap::new();
            if let Ok(data) = std::fs::read_to_string("/etc/passwd") {
                for line in data.lines() {
                    let parts: Vec<&str> = line.split(':').collect();
                    if let (Some(name), Some(uid)) = (
                        parts.first(),
                        parts.get(2).and_then(|s| s.parse::<u32>().ok()),
                    ) {
                        map.insert(uid, (*name).to_owned());
                    }
                }
            }
            map
        })
    } else {
        GROUPS.get_or_init(|| {
            let mut map = HashMap::new();
            if let Ok(data) = std::fs::read_to_string("/etc/group") {
                for line in data.lines() {
                    let parts: Vec<&str> = line.split(':').collect();
                    if let (Some(name), Some(gid)) = (
                        parts.first(),
                        parts.get(2).and_then(|s| s.parse::<u32>().ok()),
                    ) {
                        map.insert(gid, (*name).to_owned());
                    }
                }
            }
            map
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortKey {
    Name,
    Type,
    Size,
    Modified,
    Accessed,
    Created,
    Owner,
    Group,
    Permissions,
    Location,
    Items,
}

impl SortKey {
    pub fn id(self) -> &'static str {
        match self {
            SortKey::Name => "name",
            SortKey::Type => "type",
            SortKey::Size => "size",
            SortKey::Modified => "modified",
            SortKey::Accessed => "accessed",
            SortKey::Created => "created",
            SortKey::Owner => "owner",
            SortKey::Group => "group",
            SortKey::Permissions => "permissions",
            SortKey::Location => "location",
            SortKey::Items => "items",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SortKey::Name => "Name",
            SortKey::Type => "Type",
            SortKey::Size => "Size",
            SortKey::Modified => "Modified",
            SortKey::Accessed => "Accessed",
            SortKey::Created => "Created",
            SortKey::Owner => "Owner",
            SortKey::Group => "Group",
            SortKey::Permissions => "Permissions",
            SortKey::Location => "Location",
            SortKey::Items => "Items",
        }
    }

    pub fn from_id(id: &str) -> Option<SortKey> {
        Some(match id {
            "name" => SortKey::Name,
            "type" => SortKey::Type,
            "size" => SortKey::Size,
            "modified" => SortKey::Modified,
            "accessed" => SortKey::Accessed,
            "created" => SortKey::Created,
            "owner" => SortKey::Owner,
            "group" => SortKey::Group,
            "permissions" => SortKey::Permissions,
            "location" => SortKey::Location,
            "items" => SortKey::Items,
            _ => return None,
        })
    }
}

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupKey {
    None,
    Type,
    Modified,
}

impl GroupKey {
    pub fn id(self) -> &'static str {
        match self {
            GroupKey::None => "none",
            GroupKey::Type => "type",
            GroupKey::Modified => "modified",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            GroupKey::None => "None",
            GroupKey::Type => "Type",
            GroupKey::Modified => "Modified",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sort {
    pub key: SortKey,
    pub descending: bool,
    pub directories_first: bool,
    pub hidden_last: bool,
}

impl Default for Sort {
    fn default() -> Self {
        Sort {
            key: SortKey::Name,
            descending: false,
            directories_first: true,
            hidden_last: false,
        }
    }
}

pub fn sort_entries(entries: &mut [Entry], sort: Sort) {
    entries.sort_by(|a, b| compare(a, b, sort));
}

pub fn compare(a: &Entry, b: &Entry, sort: Sort) -> Ordering {
    if sort.directories_first {
        let da = a.is_dir_like();
        let db = b.is_dir_like();
        if da != db {
            return if da {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
    }
    if sort.hidden_last {
        let ha = a.hidden && !a.is_dir_like();
        let hb = b.hidden && !b.is_dir_like();
        if ha != hb {
            return if ha {
                Ordering::Greater
            } else {
                Ordering::Less
            };
        }
    }
    let ord = match sort.key {
        SortKey::Name => compare_names(a, b),
        SortKey::Type => natural_cmp(&a.type_label(), &b.type_label()),
        SortKey::Size => a
            .size_or_folder()
            .unwrap_or(0)
            .cmp(&b.size_or_folder().unwrap_or(0)),
        SortKey::Modified => cmp_time(a.modified, b.modified),
        SortKey::Accessed => cmp_time(a.accessed, b.accessed),
        SortKey::Created => cmp_time(a.created, b.created),
        SortKey::Owner => natural_cmp(&a.owner(), &b.owner()),
        SortKey::Group => natural_cmp(&a.group(), &b.group()),
        SortKey::Permissions => natural_cmp(&a.permissions(), &b.permissions()),
        SortKey::Location => compare_places(a, b),
        SortKey::Items => a
            .folder_items()
            .unwrap_or(0)
            .cmp(&b.folder_items().unwrap_or(0)),
    };
    let ord = if sort.descending { ord.reverse() } else { ord };
    if ord == Ordering::Equal {
        let tie = compare_names(a, b);
        if sort.descending { tie.reverse() } else { tie }
    } else {
        ord
    }
}

pub(crate) fn compare_places(a: &Entry, b: &Entry) -> Ordering {
    let (a, b) = (a.place(), b.place());
    let folder = |path: &Path| path.parent().map(|p| p.to_string_lossy().into_owned());
    natural_cmp(
        &folder(&a).unwrap_or_default(),
        &folder(&b).unwrap_or_default(),
    )
}

fn cmp_time(a: Option<SystemTime>, b: Option<SystemTime>) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => a.cmp(&b),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (a_base, a_ext) = split_extension(a);
    let (b_base, b_ext) = split_extension(b);
    natural_text_cmp(a_base, b_base)
        .then_with(|| natural_text_cmp(a_ext, b_ext))
        .then_with(|| a.cmp(b))
}

pub(crate) fn split_extension(name: &str) -> (&str, &str) {
    let bytes = name.as_bytes();
    for (i, c) in name.char_indices().rev() {
        if i == 0 {
            break;
        }
        if c.is_whitespace() {
            return (name, "");
        }
        if c != '.' {
            continue;
        }
        if bytes[i - 1].is_ascii_digit() && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            continue;
        }
        return (&name[..i], &name[i..]);
    }
    (name, "")
}

fn natural_text_cmp(a: &str, b: &str) -> Ordering {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    loop {
        if i >= ab.len() && j >= bb.len() {
            return Ordering::Equal;
        }
        if i >= ab.len() {
            return Ordering::Less;
        }
        if j >= bb.len() {
            return Ordering::Greater;
        }
        let a_digit = ab[i].is_ascii_digit();
        let b_digit = bb[j].is_ascii_digit();
        let ord = match (a_digit, b_digit) {
            (true, false) => return Ordering::Less,
            (false, true) => return Ordering::Greater,
            (true, true) => {
                let (a_end, a_segments) = chain_end(ab, i);
                let (b_end, b_segments) = chain_end(bb, j);
                let ord = chain_cmp(&ab[i..a_end], a_segments, &bb[j..b_end], b_segments);
                i = a_end;
                j = b_end;
                ord
            }
            (false, false) => {
                let a_end = text_run_end(ab, i);
                let b_end = text_run_end(bb, j);
                let ord = folded_cmp(&a[i..a_end], &b[j..b_end]);
                i = a_end;
                j = b_end;
                ord
            }
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
}

fn text_run_end(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && !bytes[i].is_ascii_digit() {
        i += 1;
    }
    i
}

fn digit_run_end(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    i
}

pub(crate) fn chain_end(bytes: &[u8], mut i: usize) -> (usize, usize) {
    let mut segments = 1;
    i = digit_run_end(bytes, i);
    while i + 1 < bytes.len() && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
        i = digit_run_end(bytes, i + 1);
        segments += 1;
    }
    (i, segments)
}

fn chain_cmp(a: &[u8], a_segments: usize, b: &[u8], b_segments: usize) -> Ordering {
    let a_int_end = a.iter().position(|&c| c == b'.').unwrap_or(a.len());
    let b_int_end = b.iter().position(|&c| c == b'.').unwrap_or(b.len());
    let ord = integer_cmp(&a[..a_int_end], &b[..b_int_end]);
    if ord != Ordering::Equal {
        return ord;
    }
    if a_segments != b_segments {
        return a_segments.cmp(&b_segments);
    }
    match a_segments {
        2 => decimal_fraction_cmp(&a[a_int_end + 1..], &b[b_int_end + 1..]),
        3.. => a
            .split(|&c| c == b'.')
            .zip(b.split(|&c| c == b'.'))
            .skip(1)
            .find_map(|(a, b)| {
                let ord = integer_cmp(a, b);
                (ord != Ordering::Equal).then_some(ord)
            })
            .unwrap_or(Ordering::Equal),
        _ => Ordering::Equal,
    }
}

fn integer_cmp(a: &[u8], b: &[u8]) -> Ordering {
    let a = trim_leading_zeroes(a);
    let b = trim_leading_zeroes(b);
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

fn trim_leading_zeroes(mut s: &[u8]) -> &[u8] {
    while let [b'0', rest @ ..] = s {
        s = rest;
    }
    s
}

fn decimal_fraction_cmp(a: &[u8], b: &[u8]) -> Ordering {
    for i in 0..a.len().max(b.len()) {
        let ca = a.get(i).copied().unwrap_or(b'0');
        let cb = b.get(i).copied().unwrap_or(b'0');
        match ca.cmp(&cb) {
            Ordering::Equal => {}
            other => return other,
        }
    }
    Ordering::Equal
}

fn folded_cmp(a: &str, b: &str) -> Ordering {
    if a.is_ascii() && b.is_ascii() {
        for (ca, cb) in a.bytes().zip(b.bytes()) {
            match ca.to_ascii_lowercase().cmp(&cb.to_ascii_lowercase()) {
                Ordering::Equal => {}
                other => return other,
            }
        }
        return a.len().cmp(&b.len());
    }
    a.chars()
        .flat_map(char::to_lowercase)
        .cmp(b.chars().flat_map(char::to_lowercase))
}

pub(crate) fn compare_names(a: &Entry, b: &Entry) -> Ordering {
    natural_cmp(&a.name, &b.name)
        .then_with(|| {
            a.raw_name()
                .as_encoded_bytes()
                .cmp(b.raw_name().as_encoded_bytes())
        })
        .then_with(|| {
            a.path()
                .as_os_str()
                .as_encoded_bytes()
                .cmp(b.path().as_os_str().as_encoded_bytes())
        })
}

#[derive(Clone, Debug)]
pub struct EntryGroup {
    pub label: String,
    pub indices: Vec<usize>,
}

pub fn group_entries<'a>(
    entries: impl IntoIterator<Item = &'a Entry>,
    group: GroupKey,
    now: DateTime<Local>,
) -> Vec<EntryGroup> {
    let mut out: Vec<EntryGroup> = Vec::new();
    let mut lookup: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (i, entry) in entries.into_iter().enumerate() {
        let label = match group {
            GroupKey::None => String::new(),
            GroupKey::Type => entry.type_label(),
            GroupKey::Modified => date_group(entry.modified, now).to_string(),
        };
        match lookup.get(label.as_str()) {
            Some(&index) => out[index].indices.push(i),
            None => {
                lookup.insert(label.clone(), out.len());
                out.push(EntryGroup {
                    label,
                    indices: vec![i],
                });
            }
        }
    }
    if group == GroupKey::Type {
        if let Some(pos) = out.iter().position(|g| g.label == "Folder") {
            let folder = out.remove(pos);
            out.insert(0, folder);
        }
        let rest = out.split_off(if out.first().is_some_and(|g| g.label == "Folder") {
            1
        } else {
            0
        });
        let mut rest = rest;
        rest.sort_by(|a, b| natural_cmp(&a.label, &b.label));
        out.extend(rest);
    } else if group == GroupKey::Modified {
        let order = [
            "Future",
            "Today",
            "Yesterday",
            "Earlier this week",
            "Last week",
            "Earlier this month",
            "Last month",
            "Older",
            "Unknown Date",
        ];
        out.sort_by_key(|g| {
            order
                .iter()
                .position(|o| *o == g.label)
                .unwrap_or(order.len())
        });
    }
    out
}

fn local_time(time: SystemTime) -> Option<DateTime<Local>> {
    use chrono::TimeZone;
    let (secs, nanos) = match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(after) => (i64::try_from(after.as_secs()).ok()?, after.subsec_nanos()),
        Err(before) => {
            let dur = before.duration();
            let secs = i64::try_from(dur.as_secs()).ok()?;
            let nanos = dur.subsec_nanos();
            if nanos == 0 {
                (secs.checked_neg()?, 0)
            } else {
                (secs.checked_neg()?.checked_sub(1)?, 1_000_000_000 - nanos)
            }
        }
    };
    Local.timestamp_opt(secs, nanos).earliest()
}

pub fn date_group(time: Option<SystemTime>, now: DateTime<Local>) -> &'static str {
    let Some(time) = time else {
        return "Unknown Date";
    };
    let Some(dt) = local_time(time) else {
        return if time < SystemTime::UNIX_EPOCH {
            "Older"
        } else {
            "Future"
        };
    };
    let today = now.date_naive();
    let day = dt.date_naive();
    if day > today {
        return "Future";
    }
    if day == today {
        return "Today";
    }
    if day == today.pred_opt().unwrap_or(today) {
        return "Yesterday";
    }
    let monday = today - chrono::Duration::days(today.weekday().num_days_from_monday() as i64);
    if day >= monday {
        return "Earlier this week";
    }
    if day >= monday - chrono::Duration::days(7) {
        return "Last week";
    }
    if day.year() == today.year() && day.month() == today.month() {
        return "Earlier this month";
    }
    let prev_month = if today.month() == 1 {
        NaiveDate::from_ymd_opt(today.year() - 1, 12, 1)
    } else {
        NaiveDate::from_ymd_opt(today.year(), today.month() - 1, 1)
    };
    if prev_month.is_some_and(|start| day >= start) {
        return "Last month";
    }
    "Older"
}

use chrono::NaiveDate;

pub fn relative_time(time: Option<SystemTime>, now: DateTime<Local>) -> String {
    let Some(time) = time else {
        return "Unknown".into();
    };
    let Some(dt) = local_time(time) else {
        return "Unknown".into();
    };
    let secs = (now - dt).num_seconds();
    if secs.abs() < 60 {
        "Just now".into()
    } else if secs < 3600 {
        format!("{} min ago", secs / 60)
    } else if secs < 86_400 {
        format!("{} h ago", secs / 3600)
    } else if secs < 86_400 * 7 {
        format!("{} d ago", secs / 86_400)
    } else if secs < 86_400 * 30 {
        format!("{} weeks ago", secs / (86_400 * 7))
    } else {
        dt.format("%b %-d, %Y").to_string()
    }
}

pub fn format_size(size: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    if size < 1024 {
        return format!("{size} B");
    }
    let mut value = size as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if value >= 10.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

pub fn format_time(
    time: Option<SystemTime>,
    format: crate::config::DateFormat,
    clock: crate::config::TimeFormat,
) -> String {
    let Some(time) = time else {
        return String::new();
    };
    let Some(dt) = local_time(time) else {
        return String::new();
    };
    match format {
        crate::config::DateFormat::Iso => match clock {
            crate::config::TimeFormat::H24 => dt.format("%Y-%m-%d %H:%M").to_string(),
            crate::config::TimeFormat::H12 => dt.format("%Y-%m-%d %-I:%M %p").to_string(),
        },
        crate::config::DateFormat::Friendly => {
            let now = Local::now();
            let day = dt.date_naive();
            let today = now.date_naive();
            let clock = match clock {
                crate::config::TimeFormat::H24 => dt.format("%H:%M").to_string(),
                crate::config::TimeFormat::H12 => dt.format("%-I:%M %p").to_string(),
            };
            if day == today {
                format!("Today, {clock}")
            } else if Some(day) == today.pred_opt() {
                format!("Yesterday, {clock}")
            } else if day.year() == today.year() {
                format!("{}, {clock}", dt.format("%b %-d"))
            } else {
                dt.format("%b %-d, %Y").to_string()
            }
        }
        crate::config::DateFormat::Relative => relative_time(Some(time), Local::now()),
    }
}

pub fn system_time_from_unix(secs: i64) -> Option<SystemTime> {
    if secs >= 0 {
        SystemTime::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(secs as u64))
    } else {
        SystemTime::UNIX_EPOCH.checked_sub(std::time::Duration::from_secs(secs.unsigned_abs()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_mime_uses_the_member_name() {
        for (parent, name, expected) in [
            (vec![], "notes.txt", "text/plain"),
            (vec!["text.txt".into()], "image.png", "image/png"),
        ] {
            let entry = Entry::from_archive(
                Path::new("test.zip"),
                &parent,
                name.into(),
                false,
                1,
                None,
                0,
            );
            assert_eq!(entry.mime(), Some(expected));
        }
    }

    #[test]
    fn natural_order_puts_numbers_in_value_order() {
        let mut names = vec!["file10", "File2", "file1", "banana"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, vec!["banana", "file1", "File2", "file10"]);
    }

    fn item(name: &str, kind: EntryKind) -> Entry {
        let mut entry = Entry::unlisted(PathBuf::from(name));
        entry.kind = kind;
        entry
    }

    fn natural_less(a: &str, b: &str) {
        assert_eq!(natural_cmp(a, b), Ordering::Less, "{a:?} {b:?}");
        assert_eq!(natural_cmp(b, a), Ordering::Greater, "{b:?} {a:?}");
    }

    #[test]
    fn upstream_natural_cases_hold() {
        natural_less("0.09", "0.1");
        natural_less("v1.2.3", "v1.2.10");
        natural_less("v1.2.10", "v1.10.1");
        natural_less("1.09.txt", "1.1.txt");
        natural_less("a.appimage", "a 1.txt");
        natural_less("Ch. 11 - Mr. Eleven", "Ch. 12 - Twelve");
        natural_less(".1", ".09");
    }

    #[test]
    fn numeric_runs_order_by_value_and_break_ties_by_bytes() {
        natural_less("file1", "file9");
        natural_less("file9", "file10");
        natural_less("file01", "file1");
        natural_less("v1.02.3", "v1.2.3");
        natural_less("v1.2.3", "v1.2.30");
        natural_less("1.05.0", "1.5.0");
        natural_less("1.005", "1.05");
        natural_less("1.05", "1.5");
    }

    #[test]
    fn extensions_and_case_are_ordered_after_the_base_name() {
        natural_less("a", "a.txt");
        natural_less("a.txt", "a 1.txt");
        natural_less("archive.tar.bz2", "archive.tar.gz");
        natural_less("A.txt", "a.txt");
        natural_less("a.TXT", "a.txt");
        natural_less("A.b", "a.z");
    }

    #[test]
    fn whitespace_keeps_version_dots_in_the_base_name() {
        natural_less("Ch. 11 - Mr. Eleven", "Ch. 12 - Twelve");
        natural_less("report v1.10", "report v1.2");
        natural_less("report v2", "report v10");
    }

    #[test]
    fn chains_with_different_segment_counts_keep_a_total_order() {
        let mut names = vec!["1.05.0", "1.1", "1.09", "1.2.0", "1.2", "1.9.0", "1.10"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            names,
            ["1.09", "1.1", "1.10", "1.2", "1.2.0", "1.05.0", "1.9.0"]
        );
    }

    #[test]
    fn mixed_names_form_a_total_transitive_order() {
        let names = [
            "0.09",
            "0.1",
            "1.05.0",
            "1.1.0",
            "1.005",
            "1.05",
            "1.5",
            "v1.2.3",
            "v1.2.10",
            "v1.10.1",
            "1.09.txt",
            "1.1.txt",
            "a.appimage",
            "a 1.txt",
            "Ch. 11 - Mr. Eleven",
            "Ch. 12 - Twelve",
            ".1",
            ".09",
            "file01",
            "file1",
            "file10",
            "file9",
            "2024.01.02",
            "2024.1.2",
            "README",
            "readme",
            "Archive.tar.gz",
            "archive.tar.bz2",
            "éclair",
            "Zebra",
            "a",
            "a-b",
            "a.b",
            "10",
            "9",
            "",
        ];
        for &a in &names {
            assert_eq!(natural_cmp(a, a), Ordering::Equal);
        }
        for &a in &names {
            for &b in &names {
                assert_eq!(
                    natural_cmp(a, b),
                    natural_cmp(b, a).reverse(),
                    "{a:?} {b:?}"
                );
            }
        }
        for &a in &names {
            for &b in &names {
                for &c in &names {
                    if natural_cmp(a, b) == Ordering::Less && natural_cmp(b, c) == Ordering::Less {
                        assert_eq!(natural_cmp(a, c), Ordering::Less, "{a:?} {b:?} {c:?}");
                    }
                }
            }
        }
        let mut sorted = names;
        sorted.sort_by(|a, b| natural_cmp(a, b));
        for pair in sorted.windows(2) {
            assert_ne!(natural_cmp(pair[0], pair[1]), Ordering::Greater, "{pair:?}");
        }
    }

    #[test]
    fn long_digit_runs_compare_without_arithmetic() {
        let long = format!("x{}", "9".repeat(8192));
        let shorter = format!("x{}", "9".repeat(8191));
        assert_eq!(natural_cmp(&long, &shorter), Ordering::Greater);
        let zeros = format!("x{}1", "0".repeat(8192));
        assert_eq!(natural_cmp(&zeros, "x1"), Ordering::Less);
        let all_zero = format!("x{}", "0".repeat(8192));
        assert_eq!(natural_cmp(&all_zero, "x0"), Ordering::Greater);
        assert_eq!(natural_cmp(&long, &long), Ordering::Equal);
    }

    #[test]
    fn folders_lead_and_hidden_files_trail_in_both_directions() {
        let mut entries = vec![
            item(".zshrc", EntryKind::File),
            item("notes.txt", EntryKind::File),
            item("Projects", EntryKind::Dir),
            item("archive", EntryKind::Dir),
            item("README", EntryKind::File),
        ];
        let ascending = Sort {
            key: SortKey::Name,
            descending: false,
            directories_first: true,
            hidden_last: true,
        };
        let mut sorted = entries.clone();
        sort_entries(&mut sorted, ascending);
        let names: Vec<&str> = sorted.iter().map(|e| &*e.name).collect();
        assert_eq!(
            names,
            ["archive", "Projects", "notes.txt", "README", ".zshrc"]
        );

        sort_entries(
            &mut entries,
            Sort {
                descending: true,
                ..ascending
            },
        );
        let names: Vec<&str> = entries.iter().map(|e| &*e.name).collect();
        assert_eq!(
            names,
            ["Projects", "archive", "README", "notes.txt", ".zshrc"]
        );
    }

    #[test]
    fn equal_primary_keys_tie_break_by_name() {
        let a = item("b", EntryKind::File);
        let b = item("a", EntryKind::File);
        let sort = Sort {
            key: SortKey::Size,
            ..Sort::default()
        };
        assert_eq!(compare(&a, &b, sort), Ordering::Greater);
        assert_eq!(compare(&b, &a, sort), Ordering::Less);
        assert_eq!(compare(&a, &a, sort), Ordering::Equal);
    }

    #[test]
    fn non_utf8_names_break_ties_on_raw_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir().unwrap();
        let low = tmp.path().join(std::ffi::OsStr::from_bytes(b"same\xfe"));
        let high = tmp.path().join(std::ffi::OsStr::from_bytes(b"same\xff"));
        std::fs::write(&low, b"").unwrap();
        std::fs::write(&high, b"").unwrap();
        let low = Entry::from_path(low, false);
        let high = Entry::from_path(high, false);
        assert_eq!(low.name, high.name);
        assert_eq!(compare(&low, &high, Sort::default()), Ordering::Less);
        assert_eq!(compare(&high, &low, Sort::default()), Ordering::Greater);
    }

    #[test]
    fn grouping_keeps_first_seen_order_and_every_index() {
        let entries = [
            item("a.txt", EntryKind::File),
            item("b.txt", EntryKind::File),
            item("dir", EntryKind::Dir),
            item("c.txt", EntryKind::File),
        ];
        let groups = group_entries(&entries, GroupKey::Type, Local::now());
        let mut seen: Vec<usize> = groups
            .iter()
            .flat_map(|group| group.indices.iter().copied())
            .collect();
        seen.sort();
        assert_eq!(seen, [0, 1, 2, 3]);
        assert_eq!(groups[0].label, "Folder");
        assert_eq!(groups[0].indices, [2]);
    }

    #[test]
    fn sizes_read_naturally() {
        assert_eq!(format_size(999), "999 B");
        assert_eq!(format_size(1024), "1.0 KiB");
        assert_eq!(format_size(10 * 1024 * 1024), "10 MiB");
    }

    #[test]
    fn date_buckets_follow_local_calendar() {
        use chrono::TimeZone;
        let now = Local.with_ymd_and_hms(2026, 12, 8, 12, 0, 0).unwrap();
        let today = now - chrono::Duration::hours(2);
        let yesterday = now - chrono::Duration::days(1);
        assert_eq!(date_group(Some(today.into()), now), "Today");
        assert_eq!(date_group(Some(yesterday.into()), now), "Yesterday");
        assert_eq!(date_group(None, now), "Unknown Date");
    }

    #[test]
    fn entries_keep_the_exact_path_they_were_given() {
        const PIECES: [&[u8]; 10] = [
            b"/",
            b"//",
            b"a",
            b"b c",
            b".",
            b"..",
            b"~",
            b"\xff",
            "é".as_bytes(),
            b".x",
        ];
        let path_of = |mut seed: usize| {
            let mut path = Vec::new();
            while seed > 0 {
                path.extend_from_slice(PIECES[seed % PIECES.len()]);
                seed /= PIECES.len();
            }
            PathBuf::from(OsStr::from_bytes(&path))
        };
        for seed in 1..20_000 {
            let path = path_of(seed);
            let entry = Entry::unlisted(path.clone());
            assert_eq!(entry.path().as_os_str(), path.as_os_str());
            assert!(entry.is_at(&path));
            let expected = path.file_name().unwrap_or(path.as_os_str());
            assert_eq!(entry.raw_name(), expected);
            let mut renamed = entry.clone();
            renamed.rename("shown".as_ref());
            renamed.rename(OsStr::from_bytes(b"\xfe"));
            assert_eq!(renamed.path().as_os_str(), path.as_os_str());
            assert_eq!(renamed.raw_name(), OsStr::from_bytes(b"\xfe"));
        }
    }

    #[test]
    fn archive_nul_names_and_extreme_dates_never_panic() {
        let now = Local::now();
        let far_past = system_time_from_unix(i64::MIN / 2);
        let far_future = system_time_from_unix(i64::MAX / 2);
        let entry = Entry::from_archive(
            Path::new("/z.zip"),
            &[],
            "a\0b.txt".into(),
            false,
            10,
            far_past,
            0,
        );
        assert!(entry.known_mime().is_none());
        assert_eq!(date_group(far_past, now), "Older");
        assert_eq!(date_group(far_future, now), "Future");
        assert_eq!(relative_time(far_past, now), "Unknown");
        assert_eq!(
            format_time(
                far_past,
                crate::config::DateFormat::Iso,
                crate::config::TimeFormat::H24
            ),
            ""
        );
    }
}
