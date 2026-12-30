use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use chrono::{Local, TimeZone};
use percent_encoding::{AsciiSet, CONTROLS, percent_decode, percent_decode_str, percent_encode};
use serde::{Deserialize, Serialize};

use crate::entry::Entry;
use crate::journal::Journal;
use crate::mounts::MountTable;
use crate::operations::DeleteTarget;
use crate::operations::{CopyRecord, OpContext, OpReport, Progress, written};
use crate::safe_fs::{create_new_private, rename_new};
use crate::task::Restoring;

const FILES_DIR: &str = "files";
const INFO_DIR: &str = "info";
const INFO_SUFFIX: &str = ".trashinfo";
const INFO_TEMP_SUFFIX: &str = ".trashinfo.tmp";
const DIRECTORY_SIZES: &str = "directorysizes";
const STICKY_BIT: u32 = 0o1000;
const REMOVABLE_DIR_MODE: u32 = 0o700;
const REMOVALS_PER_REPORT: u64 = 64;
const ORPHAN_GRACE: std::time::Duration = std::time::Duration::from_secs(60);

const PATH_ENCODE: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TrashItem {
    #[serde(with = "written")]
    pub trashed_path: PathBuf,
    #[serde(with = "written")]
    pub info_path: PathBuf,
    #[serde(with = "written")]
    pub original_path: PathBuf,
    pub deleted_at: Option<SystemTime>,
    pub is_dir: bool,
    pub size: u64,
    pub volume_device: Option<u64>,
    pub receipt: Option<CopyRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Restored {
    #[serde(with = "written")]
    pub original: PathBuf,
    #[serde(with = "written")]
    pub target: PathBuf,
}

impl Restored {
    pub fn renamed(&self) -> bool {
        self.original != self.target
    }
}

pub fn home_trash() -> PathBuf {
    if let Some(dir) = std::env::var_os("TALLY_TRASH_DIR") {
        return PathBuf::from(dir);
    }
    crate::xdg::data_home().join("Trash")
}

pub fn list_entries() -> Result<Vec<Entry>> {
    let mut out = Vec::new();
    for item in list_items()? {
        let mut entry = Entry::from_path(&item.trashed_path, false);
        let name = item.original_path.file_name();
        entry.rename(name.unwrap_or("Trash item".as_ref()));
        entry.retype();
        entry.set_real_path(Some(item.original_path.clone()));
        entry.modified = item.deleted_at.or(entry.modified);
        entry.size = item.size;
        out.push(entry);
    }
    out.sort_by_key(|entry| std::cmp::Reverse(entry.modified));
    Ok(out)
}

pub fn list_items() -> Result<Vec<TrashItem>> {
    collect_items(&all_trash_roots())
}

pub fn volume_summary(volume: &Path) -> Result<(usize, u64)> {
    if crate::mounts::trash_disabled(volume) {
        return Ok((0, 0));
    }
    let mut count = 0;
    let mut size = 0u64;
    for root in trash_roots_at(volume) {
        let files = root.join(FILES_DIR);
        let read = match fs::read_dir(&files) {
            Ok(read) => read,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(e).with_context(|| format!("reading {}", files.display()));
            }
        };
        for entry in read {
            let entry = entry.with_context(|| format!("reading {}", files.display()))?;
            count += 1;
            size = size.saturating_add(match entry.metadata() {
                Ok(meta) if meta.is_dir() => directory_size(&entry.path()).unwrap_or(0),
                found => found.map_or(0, |meta| meta.len()),
            });
        }
    }
    Ok((count, size))
}

fn collect_items(roots: &[PathBuf]) -> Result<Vec<TrashItem>> {
    let mut out = Vec::new();
    for root in roots {
        let files = root.join(FILES_DIR);
        let info = root.join(INFO_DIR);
        let volume_device = volume_root(root).and_then(|_| root.metadata().ok().map(|m| m.dev()));

        let Ok(read) = fs::read_dir(&files) else {
            continue;
        };
        let mut sizes = DirectorySizes::open(root);
        let mut present = HashSet::new();
        for item in read.flatten() {
            let name = item.file_name();
            present.insert(name.clone());
            let trashed_path = files.join(&name);
            let info_path = info.join(info_file_name(&name));
            let meta = read_info(&info_path).ok();
            let found = item.metadata();
            let is_dir = found.as_ref().is_ok_and(|meta| meta.is_dir());
            let size = if is_dir {
                sizes.size_of(&trashed_path, &info_path)
            } else {
                found.map_or(0, |meta| meta.len())
            };
            out.push(TrashItem {
                trashed_path,
                info_path,
                original_path: meta
                    .as_ref()
                    .map_or_else(|| PathBuf::from(&name), |m| m.path.clone()),
                deleted_at: meta.and_then(|m| m.deleted_at),
                is_dir,
                size,
                volume_device,
                receipt: None,
            });
        }
        sizes.save(&present);
    }
    Ok(out)
}

fn info_file_name(name: &OsStr) -> OsString {
    let mut out = name.to_os_string();
    out.push(INFO_SUFFIX);
    out
}

struct InfoMeta {
    path: PathBuf,
    deleted_at: Option<SystemTime>,
}

fn volume_root(root: &Path) -> Option<&Path> {
    let uid = rustix::process::getuid().as_raw();
    let parent = root.parent()?;
    if root.ends_with(format!(".Trash-{uid}")) {
        Some(parent)
    } else if parent.ends_with(".Trash") && root.ends_with(uid.to_string()) {
        parent.parent()
    } else {
        None
    }
}

fn parse_info(path: &Path) -> Result<InfoMeta> {
    let meta = read_info(path)?;
    let parent = meta.path.parent().unwrap_or(Path::new("/"));
    let root = path.parent().and_then(Path::parent);
    let base = root.and_then(volume_root).unwrap_or(Path::new("/"));
    check_parent_chain(base, parent.strip_prefix(base)?)?;
    Ok(meta)
}

fn read_info(path: &Path) -> Result<InfoMeta> {
    let root = path
        .parent()
        .and_then(Path::parent)
        .context("invalid Trash folder")?;
    if !crate::safe_fs::is_plain_file(path) {
        bail!("invalid trash info");
    }
    let bytes = fs::read(path)?;
    let mut lines = info_lines(&bytes);
    if lines.next() != Some(b"[Trash Info]".as_slice()) {
        bail!("invalid trash info");
    }
    let mut raw = None;
    let mut deleted = None;
    for line in lines {
        if let Some(value) = line.strip_prefix(b"Path=") {
            raw.get_or_insert(value);
        } else if let Some(value) = line.strip_prefix(b"DeletionDate=") {
            deleted.get_or_insert(value);
        }
    }
    let raw = raw.context("trash info has no Path")?;
    let original = PathBuf::from(OsString::from_vec(percent_decode(raw).collect()));
    if original.file_name().is_none()
        || original.components().any(|c| c == Component::ParentDir)
        || original.as_os_str().as_bytes().contains(&0)
    {
        bail!("invalid original path");
    }
    let volume = volume_root(root);
    if original.is_relative() {
        if volume.is_none()
            || original
                .components()
                .any(|c| !matches!(c, Component::Normal(_)))
        {
            bail!("invalid original path");
        }
    } else if volume.is_some() {
        bail!("invalid absolute path in volume Trash");
    }
    let base = volume
        .or_else(|| root.parent())
        .context("missing Trash parent")?;
    if let Some(volume) = volume {
        ensure_volume(root, volume, None)?;
    }
    let path = base.join(&original);
    let deleted_at = deleted
        .and_then(|value| std::str::from_utf8(value).ok())
        .and_then(parse_local_time);
    Ok(InfoMeta { path, deleted_at })
}

fn parse_local_time(value: &str) -> Option<SystemTime> {
    let value = value.trim();
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(date) = chrono::NaiveDateTime::parse_from_str(value, format) {
            return Local
                .from_local_datetime(&date)
                .single()
                .map(SystemTime::from);
        }
    }
    None
}

fn info_lines(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split(|&byte| byte == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
}

fn check_parent_chain(start: &Path, parent: &Path) -> Result<()> {
    let mut current = start.to_owned();
    for component in parent.components() {
        match component {
            Component::Normal(name) => current.push(name),
            _ => bail!("invalid folder in original path"),
        }
        match current.symlink_metadata() {
            Ok(m) if m.is_dir() => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Ok(_) => bail!("{} is not a real folder", current.display()),
            Err(e) => {
                return Err(e).with_context(|| format!("checking {}", current.display()));
            }
        }
    }
    Ok(())
}

fn ensure_volume(root: &Path, volume: &Path, expected: Option<u64>) -> Result<()> {
    let root = root
        .metadata()
        .context("the Trash on this volume is no longer available")?;
    let volume = volume
        .metadata()
        .context("the volume that held this item is no longer mounted")?;
    if root.dev() != volume.dev() {
        bail!("the Trash is on a different volume");
    }
    if expected.is_some_and(|device| device != root.dev()) {
        bail!("the volume that held this item is not the one currently mounted");
    }
    Ok(())
}

pub(crate) type About<'a> = &'a dyn Fn(&TrashItem) -> io::Result<()>;

pub fn trash_paths(paths: &[PathBuf], ctx: &OpContext) -> OpReport {
    let mut report = ctx.report_so_far("Move to Trash");
    let total = report.items + paths.len() as u64;
    let mut batch = TrashBatchCache::new();
    for path in paths {
        if !ctx.wait_here() {
            ctx.halt(&mut report);
            break;
        }
        report_progress(ctx, "Move to Trash", path, report.items, total);
        if ctx.halt(&mut report) {
            break;
        }
        if crate::operations::is_remote(path) {
            use gio::prelude::*;
            let file = crate::operations::gio_file(path);
            match ctx.cancellable(|cancel| file.trash(Some(cancel))) {
                Ok(()) => ctx.part(path, OpReport::one(), &mut report),
                Err(e) if e.matches(gio::IOErrorEnum::Cancelled) && ctx.halt(&mut report) => break,
                Err(e) => {
                    if e.matches(gio::IOErrorEnum::NotSupported) {
                        offer_delete(path, &mut report);
                    }
                    report.failed.push((path.clone(), e.to_string()));
                }
            }
            continue;
        }
        let part = |item: &TrashItem| OpReport {
            trashed: vec![item.clone()],
            ..OpReport::one()
        };
        let about =
            |item: &TrashItem| ctx.expect(path, (Some(path), &item.trashed_path), part(item));
        match trash_noted_cached(path, &mut batch, &about) {
            Ok(item) => report.absorb(part(&item)),
            Err(e) => {
                if e.is::<NoTrash>() {
                    offer_delete(path, &mut report);
                }
                report.failed.push((path.clone(), format!("{e:#}")));
            }
        }
    }
    report
}

fn offer_delete(path: &Path, report: &mut OpReport) {
    if let Ok(target) = DeleteTarget::found(path.to_owned()) {
        report.no_trash.push(target);
    }
}

#[derive(Debug)]
struct NoTrash(String);

impl std::fmt::Display for NoTrash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NoTrash {}

fn no_trash(error: &anyhow::Error) -> bool {
    error.downcast_ref::<io::Error>().is_some_and(|e| {
        matches!(
            e.kind(),
            io::ErrorKind::PermissionDenied
                | io::ErrorKind::Unsupported
                | io::ErrorKind::CrossesDevices
        )
    })
}

pub(crate) fn drop_orphan_info(trashed: &Path) {
    let files = trashed
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == FILES_DIR);
    if files
        && trashed.symlink_metadata().is_err()
        && let Ok(info) = find_info_for(trashed)
    {
        let _ = fs::remove_file(info);
    }
}

pub fn trash_one(path: &Path) -> Result<TrashItem> {
    trash_noted(path, &|_| Ok(()))
}

pub(crate) fn trash_noted(path: &Path, about: About) -> Result<TrashItem> {
    let parent = path
        .parent()
        .context("cannot trash a filesystem root")?
        .canonicalize()?;
    let path = parent.join(path.file_name().context("invalid file name")?);
    anyhow::ensure!(
        !crate::remote::is_gvfs(&path),
        "this network location needs desktop Trash support"
    );
    let root = ensure_trash_root(&topdir_for(&path))?;
    anyhow::ensure!(!path.starts_with(&root), "this item is already in Trash");
    trash_into_slot(&path, &root, None, about)
}

pub(crate) fn trash_noted_slot(
    path: &Path,
    preferred: Option<(&Path, &Path)>,
    about: About,
) -> Result<TrashItem> {
    let parent = path
        .parent()
        .context("cannot trash a filesystem root")?
        .canonicalize()?;
    let path = parent.join(path.file_name().context("invalid file name")?);
    anyhow::ensure!(
        !crate::remote::is_gvfs(&path),
        "this network location needs desktop Trash support"
    );
    let root = ensure_trash_root(&topdir_for(&path))?;
    anyhow::ensure!(!path.starts_with(&root), "this item is already in Trash");
    trash_into_slot(&path, &root, preferred, about)
}

fn prepare(root: &Path) -> Result<()> {
    for path in [root.to_owned(), root.join(FILES_DIR), root.join(INFO_DIR)] {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(REMOVABLE_DIR_MODE)
            .create(&path)?;
        if !real_dir(&path) {
            bail!("{} is not a private Trash folder", path.display());
        }
    }
    Ok(())
}

struct PreparedRoot {
    root: PathBuf,
    volume_top: Option<PathBuf>,
    volume_device: Option<u64>,
}

impl PreparedRoot {
    fn from_root(root: PathBuf) -> Self {
        let volume_top = volume_root(&root).map(Path::to_owned);
        let volume_device = volume_top
            .as_ref()
            .and_then(|_| root.metadata().ok().map(|m| m.dev()));
        Self {
            root,
            volume_top,
            volume_device,
        }
    }
}

enum CachedTrashRoot {
    Ready(PreparedRoot),
    NoTrash(String),
}

struct ParentCache {
    canonical: PathBuf,
    dev: u64,
    topdir: PathBuf,
}

struct TrashBatchCache {
    roots: HashMap<PathBuf, CachedTrashRoot>,
    parents: HashMap<PathBuf, ParentCache>,
    mounts: Option<MountTable>,
    home: PathBuf,
    home_dev: Option<u64>,
    uid: u32,
}

impl TrashBatchCache {
    fn new() -> Self {
        let home = home_trash();
        let home_dev = home
            .ancestors()
            .find(|p| p.exists())
            .and_then(|p| p.metadata().ok())
            .map(|m| m.dev());
        Self {
            roots: HashMap::new(),
            parents: HashMap::new(),
            mounts: None,
            home,
            home_dev,
            uid: rustix::process::getuid().as_raw(),
        }
    }

    fn parent_info(&mut self, parent: &Path) -> Result<(PathBuf, u64, PathBuf)> {
        if !self.parents.contains_key(parent) {
            let canonical = parent.canonicalize()?;
            let dev = canonical.metadata()?.dev();
            let topdir = topdir_for_parent(&canonical, dev);
            self.parents.insert(
                parent.to_owned(),
                ParentCache {
                    canonical,
                    dev,
                    topdir,
                },
            );
        }
        let entry = self
            .parents
            .get(parent)
            .context("missing parent cache entry")?;
        Ok((entry.canonical.clone(), entry.dev, entry.topdir.clone()))
    }

    fn ensure_prepared(&mut self, topdir: &Path) -> Result<()> {
        if self.roots.contains_key(topdir) {
            return Ok(());
        }
        let entry = match ensure_trash_root_with_home(topdir, &self.home, self.home_dev, self.uid) {
            Ok((root, already_prepared)) => {
                let ready = if already_prepared {
                    Ok(())
                } else {
                    prepare(&root)
                };
                match ready {
                    Ok(()) => CachedTrashRoot::Ready(PreparedRoot::from_root(root)),
                    Err(error) => {
                        if volume_root(&root).is_some() && no_trash(&error) {
                            CachedTrashRoot::NoTrash(format!(
                                "There is no Trash on this drive: {error}"
                            ))
                        } else {
                            return Err(error);
                        }
                    }
                }
            }
            Err(error) => {
                if error.is::<NoTrash>() {
                    CachedTrashRoot::NoTrash(error.to_string())
                } else {
                    return Err(error);
                }
            }
        };
        self.roots.insert(topdir.to_owned(), entry);
        Ok(())
    }

    fn prepared(&self, topdir: &Path) -> Result<&PreparedRoot> {
        match self.roots.get(topdir) {
            Some(CachedTrashRoot::Ready(prepared)) => Ok(prepared),
            Some(CachedTrashRoot::NoTrash(message)) => Err(NoTrash(message.clone()).into()),
            None => bail!("missing Trash cache entry"),
        }
    }

    #[cfg(test)]
    fn prepare_for(&mut self, topdir: &Path) -> Result<&PreparedRoot> {
        self.ensure_prepared(topdir)?;
        self.prepared(topdir)
    }

    fn ensure_mounts(&mut self) -> Result<()> {
        if self.mounts.is_none() {
            self.mounts = Some(MountTable::read()?);
        }
        Ok(())
    }

    fn check_unmounted(&self, path: &Path) -> Result<()> {
        if self
            .mounts
            .as_ref()
            .is_some_and(|table| table.contains_mount(path))
        {
            bail!("unmount the volumes in this folder first");
        }
        Ok(())
    }
}

fn trash_noted_cached(path: &Path, batch: &mut TrashBatchCache, about: About) -> Result<TrashItem> {
    let parent = path.parent().context("cannot trash a filesystem root")?;
    let (canonical_parent, parent_dev, parent_topdir) = batch.parent_info(parent)?;
    let path = canonical_parent.join(path.file_name().context("invalid file name")?);
    anyhow::ensure!(
        !crate::remote::is_gvfs(&path),
        "this network location needs desktop Trash support"
    );
    let meta = path.symlink_metadata()?;
    let topdir = if meta.dev() == parent_dev {
        parent_topdir
    } else {
        topdir_for_parent(&canonical_parent, meta.dev())
    };
    batch.ensure_prepared(&topdir)?;
    if meta.is_dir() {
        batch.ensure_mounts()?;
    }
    let prepared = batch.prepared(&topdir)?;
    anyhow::ensure!(
        !path.starts_with(&prepared.root),
        "this item is already in Trash"
    );
    if meta.is_dir() {
        batch.check_unmounted(&path)?;
    }
    trash_into_prepared(&path, &meta, prepared, None, about, true)
}

pub fn trash_one_at(path: &Path, root: &Path) -> Result<TrashItem> {
    trash_into(path, root, &|_| Ok(()))
}

fn trash_into(path: &Path, root: &Path, about: About) -> Result<TrashItem> {
    trash_into_slot(path, root, None, about)
}

fn trash_into_slot(
    path: &Path,
    root: &Path,
    preferred: Option<(&Path, &Path)>,
    about: About,
) -> Result<TrashItem> {
    let path = std::path::absolute(path)?;
    let meta = path.symlink_metadata()?;
    if root.starts_with(&path) {
        bail!("cannot move a folder into itself");
    }
    if meta.is_dir() {
        crate::mounts::check_unmounted(&path)?;
    }
    if let Err(error) = prepare(root) {
        if volume_root(root).is_some() && no_trash(&error) {
            return Err(NoTrash(format!("There is no Trash on this drive: {error}")).into());
        }
        return Err(error);
    }
    let prepared = PreparedRoot::from_root(root.to_owned());
    trash_into_prepared(&path, &meta, &prepared, preferred, about, false)
}

fn trash_into_prepared(
    path: &Path,
    meta: &fs::Metadata,
    prepared: &PreparedRoot,
    preferred: Option<(&Path, &Path)>,
    about: About,
    mounts_checked: bool,
) -> Result<TrashItem> {
    let root = prepared.root.as_path();
    if root.starts_with(path) {
        bail!("cannot move a folder into itself");
    }
    if meta.is_dir() && !mounts_checked {
        crate::mounts::check_unmounted(path)?;
    }
    let files = root.join(FILES_DIR);
    let info = root.join(INFO_DIR);
    let base = path.file_name().context("path has no file name")?;
    let relative = match prepared.volume_top.as_deref() {
        Some(top) => path.strip_prefix(top)?,
        None => path,
    };
    let encoded = percent_encode(relative.as_os_str().as_bytes(), PATH_ENCODE);
    let stamp = Local::now().format("%Y-%m-%dT%H:%M:%S");
    let body = format!("[Trash Info]\nPath={encoded}\nDeletionDate={stamp}\n");
    let preferred_name = preferred.and_then(|(trashed, info_path)| {
        let name = trashed.file_name()?.to_owned();
        (trashed.parent() == Some(files.as_path()) && info_path == info.join(info_file_name(&name)))
            .then_some(name)
    });
    let mut names = preferred_name.into_iter();
    for counter in 1u64.. {
        let mut name = names.next().unwrap_or_else(|| {
            let mut name = base.to_owned();
            if counter > 1 {
                name.push(format!(".{counter}"));
            }
            name
        });
        if name.len() + INFO_SUFFIX.len() > 255 {
            name = crate::safe_fs::random_token().into();
        }
        let info_path = info.join(info_file_name(&name));
        let trashed_path = files.join(&name);
        if info_path.symlink_metadata().is_ok() {
            continue;
        }
        let item = TrashItem {
            trashed_path: trashed_path.clone(),
            info_path: info_path.clone(),
            original_path: path.to_owned(),
            deleted_at: Some(SystemTime::now()),
            is_dir: meta.is_dir(),
            size: meta.len(),
            volume_device: prepared.volume_device,
            receipt: Some(CopyRecord::before(path, &trashed_path)),
        };
        about(&item)?;
        let mut file = match create_new_private(&info_path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        };
        if let Err(e) = file
            .write_all(body.as_bytes())
            .and_then(|_| rename_new(path, &trashed_path))
        {
            let _ = fs::remove_file(&info_path);
            if e.kind() == io::ErrorKind::AlreadyExists {
                continue;
            }
            if e.kind() == io::ErrorKind::CrossesDevices {
                return Err(NoTrash("There is no Trash for this folder".into()).into());
            }
            return Err(e.into());
        }
        return Ok(item);
    }
    bail!("no free Trash name")
}

pub fn restore(items: &[TrashItem]) -> Result<usize> {
    Ok(restore_paths(items)?.len())
}

pub(crate) fn restore_paths(items: &[TrashItem]) -> Result<Vec<PathBuf>> {
    let mut plans = Vec::with_capacity(items.len());
    for item in items {
        plans.push(plan_restore(&item.trashed_path, item.volume_device)?);
    }
    let mut moved: Vec<(DeleteTarget, PathBuf, Vec<PathBuf>)> = Vec::new();
    for plan in &plans {
        match commit_restore(plan) {
            Ok((target, created)) => moved.push((target, plan.trashed.clone(), created)),
            Err(e) => {
                let stuck = rollback_restore(&moved);
                if stuck.is_empty() {
                    return Err(e);
                }
                bail!("{e:#}; items left outside Trash: {}", stuck.join(", "));
            }
        }
    }
    for plan in &plans {
        let _ = fs::remove_file(&plan.info_path);
    }
    Ok(moved
        .into_iter()
        .map(|(target, _, _)| target.path)
        .collect())
}

fn rollback_restore(moved: &[(DeleteTarget, PathBuf, Vec<PathBuf>)]) -> Vec<String> {
    let mut stuck = Vec::new();
    for (target, trashed, created) in moved.iter().rev() {
        let result = target
            .verify()
            .and_then(|()| Ok(rename_new(&target.path, trashed)?));
        match result {
            Ok(()) => {
                for folder in created.iter().rev() {
                    let _ = fs::remove_dir(folder);
                }
            }
            Err(error) => stuck.push(format!("{}: {error}", target.path.display())),
        }
    }
    stuck
}

pub fn restore_items(items: &[TrashItem], ctx: &OpContext) -> OpReport {
    let resolved: Vec<PathBuf> = items
        .iter()
        .map(|item| {
            if ctx.finished(&item.trashed_path) {
                item.trashed_path.clone()
            } else {
                resolve_trashed(item)
            }
        })
        .collect();
    let items = items.iter().zip(&resolved).map(|(item, trashed)| Job {
        trashed: trashed.as_path(),
        volume: item.volume_device,
        verify: None,
        held_at: None,
        wanted: Some(item),
    });
    restore_each("Undo Move to Trash", items, ctx)
}

struct Job<'a> {
    trashed: &'a Path,
    volume: Option<u64>,
    verify: Option<&'a DeleteTarget>,
    held_at: Option<&'a Path>,
    wanted: Option<&'a TrashItem>,
}

fn resolve_trashed(item: &TrashItem) -> PathBuf {
    let usable = |path: &Path| {
        if path.symlink_metadata().is_err() {
            return false;
        }
        if let Some(receipt) = item
            .receipt
            .as_ref()
            .filter(|record| record.destination == item.trashed_path)
            && !receipt.matches_at(path)
        {
            return false;
        }
        find_info_for(path)
            .and_then(|info| parse_info(&info))
            .is_ok_and(|meta| meta.path == item.original_path)
    };
    if usable(&item.trashed_path) {
        return item.trashed_path.clone();
    }
    let trashed_receipt = item
        .receipt
        .as_ref()
        .filter(|record| record.destination == item.trashed_path);
    if item.receipt.is_some() && trashed_receipt.is_none() {
        return item.trashed_path.clone();
    }
    let Ok(all) = list_items() else {
        return item.trashed_path.clone();
    };
    let mut found: Vec<PathBuf> = all
        .into_iter()
        .filter(|candidate| {
            candidate.original_path == item.original_path
                && candidate.trashed_path != item.trashed_path
                && candidate.trashed_path.symlink_metadata().is_ok()
                && trashed_receipt.is_none_or(|receipt| receipt.matches_at(&candidate.trashed_path))
        })
        .map(|candidate| candidate.trashed_path)
        .collect();
    found.sort();
    found
        .into_iter()
        .next()
        .unwrap_or_else(|| item.trashed_path.clone())
}

pub fn restore_all(items: &[Restoring], ctx: &OpContext) -> OpReport {
    let items = items.iter().map(|item| {
        let target = &item.target;
        Job {
            trashed: target.path.as_path(),
            volume: item.volume_device,
            verify: Some(target),
            held_at: item.held_at.as_deref(),
            wanted: None,
        }
    });
    restore_each("Restore", items, ctx)
}

fn restore_each<'a>(
    operation: &str,
    items: impl ExactSizeIterator<Item = Job<'a>>,
    ctx: &OpContext,
) -> OpReport {
    let mut report = ctx.report_so_far(operation);
    let total = items.len() as u64;
    for job in items {
        let trashed = job.trashed;
        if ctx.finished(trashed) {
            continue;
        }
        if !ctx.wait_here() {
            ctx.halt(&mut report);
            break;
        }
        report_progress(ctx, "Restore", trashed, report.items, total);
        if ctx.halt(&mut report) {
            break;
        }
        let restored = job
            .verify
            .map_or(Ok(()), DeleteTarget::verify)
            .and_then(|()| plan_restore(trashed, job.volume))
            .and_then(|mut plan| {
                if let Some(expected) = job.held_at {
                    anyhow::ensure!(plan.target == expected, crate::operations::CHANGED);
                }
                if let Some(wanted) = job.wanted {
                    let known = wanted
                        .receipt
                        .as_ref()
                        .is_some_and(|receipt| receipt.same_object(trashed));
                    let pinned = wanted.receipt.as_ref().is_some_and(|receipt| {
                        receipt.destination == wanted.trashed_path && receipt.has_witness()
                    });
                    anyhow::ensure!(
                        known || (!pinned && plan.target == wanted.original_path),
                        "another item has taken its place in the Trash"
                    );
                    plan.target.clone_from(&wanted.original_path);
                }
                Ok(plan)
            })
            .and_then(|plan| restore_one(&plan, job.verify, ctx));
        match restored {
            Ok(part) => report.absorb(part),
            Err(e) => report.failed.push((trashed.to_owned(), format!("{e:#}"))),
        }
    }
    report
}

fn restore_one(
    plan: &RestorePlan,
    verify: Option<&DeleteTarget>,
    ctx: &OpContext,
) -> Result<OpReport> {
    let part = |receipt: &CopyRecord| OpReport {
        moved: vec![(plan.trashed.clone(), receipt.destination.clone())],
        created: vec![receipt.destination.clone()],
        restored: vec![Restored {
            original: plan.target.clone(),
            target: receipt.destination.clone(),
        }],
        receipts: vec![receipt.clone()],
        ..OpReport::one()
    };
    let mut created = Vec::new();
    if let Err(error) = create_parent_chain(&plan.target, &mut created) {
        for folder in created.iter().rev() {
            let _ = fs::remove_dir(folder);
        }
        return Err(error);
    }
    let mut receipt = match CopyRecord::track(&plan.trashed, |before| {
        move_restored(
            &plan.trashed,
            &plan.target,
            Some(plan.device),
            verify,
            &|target| {
                let mut record = before.at(target);
                record.made_dirs.clone_from(&created);
                let change = (Some(plan.trashed.as_path()), target);
                ctx.expect(&plan.trashed, change, part(&record))
            },
            &mut Vec::new(),
        )
    }) {
        Ok(receipt) => receipt,
        Err(error) => {
            for folder in created.iter().rev() {
                let _ = fs::remove_dir(folder);
            }
            return Err(error);
        }
    };
    receipt.made_dirs = created;
    let _ = fs::remove_file(&plan.info_path);
    Ok(part(&receipt))
}

pub fn restored_item(item: &Restoring, receipt: &CopyRecord) -> Option<TrashItem> {
    let trashed_path = item.target.path.clone();
    let root = trashed_path.parent()?.parent()?;
    Some(TrashItem {
        info_path: root
            .join(INFO_DIR)
            .join(info_file_name(trashed_path.file_name()?)),
        original_path: receipt.destination.clone(),
        deleted_at: None,
        is_dir: item.is_dir,
        size: item.size,
        volume_device: item.volume_device,
        receipt: Some(receipt.clone()),
        trashed_path,
    })
}

pub(crate) fn made_item(receipt: &CopyRecord) -> TrashItem {
    let meta = receipt.destination.symlink_metadata().ok();
    TrashItem {
        trashed_path: PathBuf::new(),
        info_path: PathBuf::new(),
        original_path: receipt.destination.clone(),
        deleted_at: None,
        is_dir: meta.as_ref().is_some_and(std::fs::Metadata::is_dir),
        size: meta.as_ref().map_or(0, std::fs::Metadata::len),
        volume_device: None,
        receipt: Some(receipt.clone()),
    }
}

struct RestorePlan {
    trashed: PathBuf,
    info_path: PathBuf,
    target: PathBuf,
    device: u64,
}

fn plan_restore(trashed: &Path, volume_device: Option<u64>) -> Result<RestorePlan> {
    let info_path = find_info_for(trashed)?;
    let meta = parse_info(&info_path)?;
    let root = info_path
        .parent()
        .and_then(Path::parent)
        .context("invalid Trash folder")?;
    if let Some(volume) = volume_root(root) {
        ensure_volume(root, volume, volume_device)?;
    }
    let device = root
        .metadata()
        .context("the Trash on this volume is no longer available")?
        .dev();
    Ok(RestorePlan {
        trashed: trashed.to_owned(),
        info_path,
        target: meta.path,
        device,
    })
}

fn commit_restore(plan: &RestorePlan) -> Result<(DeleteTarget, Vec<PathBuf>)> {
    let mut item = DeleteTarget::local(plan.trashed.clone())?;
    let mut created = Vec::new();
    match move_restored(
        &plan.trashed,
        &plan.target,
        Some(plan.device),
        Some(&item),
        &|_| Ok(()),
        &mut created,
    ) {
        Ok(target) => {
            item.path = target;
            Ok((item, created))
        }
        Err(error) => {
            for folder in created.iter().rev() {
                let _ = fs::remove_dir(folder);
            }
            Err(error)
        }
    }
}

fn move_restored(
    trashed: &Path,
    original: &Path,
    device: Option<u64>,
    verify: Option<&DeleteTarget>,
    about: &dyn Fn(&Path) -> io::Result<()>,
    created: &mut Vec<PathBuf>,
) -> Result<PathBuf> {
    use rustix::fs::{Mode, OFlags, RenameFlags, fstat, openat, renameat_with};
    use rustix::io::Errno;

    create_parent_chain(original, created)?;
    let source_parent = trashed.parent().context("not inside a Trash folder")?;
    let target_parent = original.parent().context("original path has no parent")?;
    let source_fd = openat(
        rustix::fs::CWD,
        source_parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let target_fd = open_dir_chain(target_parent)?;
    if let Some(device) = device {
        anyhow::ensure!(
            fstat(&target_fd)?.st_dev == device,
            "the original folder is on a different volume than its Trash"
        );
    }
    let source_name = trashed.file_name().context("no Trash name")?;
    let mut last = anyhow::anyhow!("no free name to restore to");
    for _ in 0..32 {
        let target = crate::operations::unique_path(original);
        let name = target.file_name().context("invalid restore name")?;
        about(&target)?;
        if let Some(expected) = verify {
            expected.verify_at(&source_fd, source_name)?;
        }
        match renameat_with(
            &source_fd,
            source_name,
            &target_fd,
            name,
            RenameFlags::NOREPLACE,
        ) {
            Ok(()) => return Ok(target),
            Err(e) if e == Errno::EXIST => last = e.into(),
            Err(e) => {
                return Err(e).with_context(|| format!("restoring to {}", target_parent.display()));
            }
        }
    }
    Err(last)
}

fn open_dir_chain(path: &Path) -> io::Result<rustix::fd::OwnedFd> {
    use rustix::fs::{CWD, Mode, OFlags, openat};

    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut fd = openat(CWD, Path::new("/"), flags, Mode::empty())?;
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => fd = openat(&fd, name, flags, Mode::empty())?,
            _ => return Err(io::Error::other("invalid original path")),
        }
    }
    Ok(fd)
}

fn create_parent_chain(path: &Path, created: &mut Vec<PathBuf>) -> Result<()> {
    let parent = path.parent().context("original path has no parent")?;
    let mut current = PathBuf::new();
    for component in parent.components() {
        match component {
            Component::RootDir => current.push(Path::new("/")),
            Component::Normal(name) => {
                current.push(name);
                match current.symlink_metadata() {
                    Ok(m) if m.is_dir() => (),
                    Ok(_) => bail!("{} is not a real folder", current.display()),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        fs::create_dir(&current)
                            .with_context(|| format!("creating {}", current.display()))?;
                        if !current.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                            bail!("{} is not a real folder", current.display());
                        }
                        created.push(current.clone());
                    }
                    Err(e) => {
                        return Err(e).with_context(|| format!("checking {}", current.display()));
                    }
                }
            }
            _ => bail!("invalid original path"),
        }
    }
    Ok(())
}

pub fn name_before(trashed: &Path) -> Option<OsString> {
    if trashed.parent()?.file_name()? != FILES_DIR {
        return None;
    }
    let meta = read_info(&find_info_for(trashed).ok()?).ok()?;
    meta.path.file_name().map(ToOwned::to_owned)
}

pub fn find_info_for(trashed: &Path) -> Result<PathBuf> {
    let parent = trashed
        .parent()
        .and_then(Path::parent)
        .context("not inside a Trash folder")?;
    let name = trashed.file_name().context("no name")?;
    let info = parent.join("info").join(info_file_name(name));
    if info.exists() {
        Ok(info)
    } else {
        bail!("trash info is missing")
    }
}

#[cfg(test)]
fn delete_items_in(roots: &[PathBuf], paths: &[PathBuf], ctx: &OpContext) -> OpReport {
    delete_checked(roots, paths.iter().map(|p| (p, None)), ctx, true)
}

pub fn delete_confirmed(targets: &[DeleteTarget], ctx: &OpContext) -> OpReport {
    let resumed = ctx.journal.as_ref().is_some_and(Journal::resumed);
    delete_checked(
        &all_trash_roots(),
        targets.iter().map(|t| (&t.path, Some(t))),
        ctx,
        resumed,
    )
}

fn delete_checked<'a>(
    roots: &[PathBuf],
    targets: impl Iterator<Item = (&'a PathBuf, Option<&'a DeleteTarget>)> + Clone,
    ctx: &OpContext,
    allow_missing: bool,
) -> OpReport {
    let mut report = ctx.report_so_far("Delete");
    let mounts = removal_mounts();
    let mut sweep = Sweep::new(
        ctx,
        "Delete",
        targets.clone().map(|(path, _)| path.as_path()),
    )
    .forced();
    let mut forgotten = HashMap::new();
    let mut completed = Vec::new();
    for (path, target) in targets {
        if ctx.finished(path) {
            continue;
        }
        if !ctx.wait_here() {
            ctx.halt(&mut report);
            break;
        }
        sweep.starting(path);
        if ctx.halt(&mut report) {
            break;
        }
        let checked = if allow_missing && gone(path) {
            Ok(())
        } else {
            target.map_or(Ok(()), DeleteTarget::verify)
        };
        match checked.and_then(|_| {
            remove_trashed(
                roots,
                path,
                &mounts,
                &mut sweep,
                &mut forgotten,
                target,
                allow_missing,
            )
        }) {
            Ok(()) => completed.push(path.clone()),
            Err(_) if ctx.halt(&mut report) => break,
            Err(e) => report.failed.push((path.clone(), format!("{e:#}"))),
        }
    }
    forget_directory_sizes(&mut forgotten);
    for path in completed {
        ctx.part(&path, OpReport::one(), &mut report);
    }
    report
}

pub fn empty(ctx: &OpContext) -> OpReport {
    empty_in(&all_trash_roots(), ctx)
}

fn empty_in(roots: &[PathBuf], ctx: &OpContext) -> OpReport {
    let mut report = OpReport {
        operation: "Empty Trash".into(),
        ..OpReport::default()
    };
    let mut work: Vec<DeleteTarget> = Vec::new();
    for root in roots {
        let Ok(read) = fs::read_dir(root.join(FILES_DIR)) else {
            continue;
        };
        for entry in read.flatten() {
            let path = entry.path();
            match DeleteTarget::local(path.clone()) {
                Ok(target) => work.push(target),
                Err(error)
                    if error
                        .downcast_ref::<io::Error>()
                        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound) => {}
                Err(error) => report.failed.push((path, format!("{error:#}"))),
            }
        }
    }
    let mounts = removal_mounts();
    let mut sweep = Sweep::new(ctx, "Empty Trash", work.iter().map(|t| t.path.as_path())).forced();
    let mut forgotten = HashMap::new();
    for target in &work {
        let path = &target.path;
        if !ctx.wait_here() {
            ctx.halt(&mut report);
            forget_directory_sizes(&mut forgotten);
            return report;
        }
        sweep.starting(path);
        if ctx.halt(&mut report) {
            forget_directory_sizes(&mut forgotten);
            return report;
        }
        match target.verify().and_then(|()| {
            remove_trashed(
                roots,
                path,
                &mounts,
                &mut sweep,
                &mut forgotten,
                Some(target),
                false,
            )
        }) {
            Ok(()) => {
                report.succeeded += 1;
                report.items += 1;
            }
            Err(_) if ctx.halt(&mut report) => {
                forget_directory_sizes(&mut forgotten);
                return report;
            }
            Err(e) => report.failed.push((path.clone(), format!("{e:#}"))),
        }
    }
    forget_directory_sizes(&mut forgotten);
    for root in roots {
        report.succeeded += purge_orphan_infos(root);
        if report.failed.is_empty() {
            let _ = fs::remove_file(root.join(DIRECTORY_SIZES));
        }
    }
    report
}

fn report_progress(ctx: &OpContext, operation: &str, current: &Path, done: u64, total: u64) {
    ctx.report(Progress {
        operation: operation.into(),
        current: current.to_path_buf(),
        done_items: done,
        total_items: total,
        ..Progress::default()
    });
}

struct SweepMounts {
    table: MountTable,
    points: Vec<PathBuf>,
}

pub(crate) struct Sweep<'a> {
    ctx: &'a OpContext,
    operation: &'static str,
    forced: bool,
    done: u64,
    total: u64,
    mounts: Option<SweepMounts>,
}

impl<'a> Sweep<'a> {
    pub(crate) fn new<'p>(
        ctx: &'a OpContext,
        operation: &'static str,
        paths: impl Iterator<Item = &'p Path>,
    ) -> Self {
        let mut total = 0;
        for path in paths {
            if ctx.halted() {
                break;
            }
            for _ in walkdir::WalkDir::new(path).follow_links(false) {
                if ctx.halted() {
                    break;
                }
                total += 1;
            }
        }
        Self {
            ctx,
            operation,
            forced: false,
            done: 0,
            total,
            mounts: None,
        }
    }

    fn forced(self) -> Self {
        Self {
            forced: true,
            ..self
        }
    }

    pub(crate) fn starting(&self, path: &Path) {
        report_progress(self.ctx, self.operation, path, self.done, self.total);
    }

    pub(crate) fn removed(&mut self, path: &Path) {
        self.done += 1;
        self.total = self.total.max(self.done);
        if self.done.is_multiple_of(REMOVALS_PER_REPORT) {
            self.starting(path);
        }
    }

    pub(crate) fn check(&self) -> io::Result<()> {
        if self.ctx.wait_here() {
            Ok(())
        } else {
            Err(io::Error::other("cancelled"))
        }
    }

    fn mount_points(&mut self, path: &Path) -> io::Result<Vec<PathBuf>> {
        if self.mounts.is_none() {
            let table = MountTable::read()?;
            let points = table.mountpoints();
            self.mounts = Some(SweepMounts { table, points });
        }
        let Some(mounts) = self.mounts.as_ref() else {
            return Err(io::Error::other("missing mount cache"));
        };
        if mounts.table.contains_mount(&path.canonicalize()?) {
            return Err(io::Error::other("unmount the volumes in this folder first"));
        }
        Ok(mounts.points.clone())
    }
}

pub(crate) fn sweep_tree(
    path: &Path,
    verify: Option<&DeleteTarget>,
    sweep: &mut Sweep,
) -> io::Result<()> {
    use rustix::fs::{Mode, OFlags, openat};

    let meta = path.symlink_metadata()?;
    let mounts = if meta.is_dir() {
        sweep.mount_points(path)?
    } else {
        Vec::new()
    };
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::other("this folder cannot be deleted"));
    };
    let parent = parent.canonicalize()?;
    let path = parent.join(name);
    let parent = openat(
        rustix::fs::CWD,
        &parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    remove_in(&parent, name, &path, &mounts, sweep, verify, false)
}

struct TrashedPath {
    root: PathBuf,
    name: OsString,
    target: PathBuf,
    files: rustix::fd::OwnedFd,
}

fn locate_trashed(roots: &[PathBuf], path: &Path) -> Result<TrashedPath> {
    use rustix::fs::{Mode, OFlags, openat};

    let outside = || anyhow::anyhow!("not inside Trash");
    if !path.is_absolute()
        || path
            .components()
            .any(|c| !matches!(c, Component::Normal(_) | Component::RootDir))
    {
        return Err(outside());
    }
    let name = path.file_name().ok_or_else(outside)?;
    let files = path.parent().ok_or_else(outside)?;
    if files.file_name() != Some(OsStr::new(FILES_DIR)) {
        return Err(outside());
    }
    let files = fs::canonicalize(files).map_err(|_| outside())?;
    let root = roots
        .iter()
        .find(|root| fs::canonicalize(root.join(FILES_DIR)).is_ok_and(|c| c == files))
        .ok_or_else(outside)?;
    let fd = openat(
        rustix::fs::CWD,
        &files,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| outside())?;
    Ok(TrashedPath {
        root: root.clone(),
        name: name.to_os_string(),
        target: root.join(FILES_DIR).join(name),
        files: fd,
    })
}

fn remove_trashed(
    roots: &[PathBuf],
    path: &Path,
    mounts: &[PathBuf],
    sweep: &mut Sweep,
    forgotten: &mut HashMap<PathBuf, HashSet<OsString>>,
    verify: Option<&DeleteTarget>,
    allow_missing: bool,
) -> Result<()> {
    let located = locate_trashed(roots, path)?;
    if let Err(error) = remove_in(
        &located.files,
        &located.name,
        &located.target,
        mounts,
        sweep,
        verify,
        allow_missing,
    ) {
        let message = format!("could not remove {}", located.name.to_string_lossy());
        forgotten
            .entry(located.root)
            .or_default()
            .insert(located.name);
        return Err(error).with_context(|| message);
    }
    match fs::remove_file(
        located
            .root
            .join(INFO_DIR)
            .join(info_file_name(&located.name)),
    ) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    forgotten
        .entry(located.root)
        .or_default()
        .insert(located.name);
    Ok(())
}

fn removal_mounts() -> Vec<PathBuf> {
    MountTable::read()
        .map(|table| table.mountpoints())
        .unwrap_or_default()
}

fn mounted_subtree<'a>(path: &Path, mounts: &'a [PathBuf]) -> Option<&'a Path> {
    mounts
        .iter()
        .map(PathBuf::as_path)
        .find(|mount| *mount == path || mount.starts_with(path))
}

#[cfg(test)]
fn remove_ignoring_missing(path: &Path, mounts: &[PathBuf]) -> io::Result<()> {
    use rustix::fs::{Mode, OFlags, openat};

    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("cannot delete a filesystem root"))?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("invalid Trash folder"))?;
    let parent_fd = openat(
        rustix::fs::CWD,
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let ctx = OpContext::default();
    let mut sweep = Sweep::new(&ctx, "Delete", std::iter::once(path)).forced();
    remove_in(&parent_fd, name, path, mounts, &mut sweep, None, true)
}

fn remove_in(
    dir: &rustix::fd::OwnedFd,
    name: &OsStr,
    path: &Path,
    mounts: &[PathBuf],
    sweep: &mut Sweep,
    verify: Option<&DeleteTarget>,
    allow_missing: bool,
) -> io::Result<()> {
    use rustix::fs::{AtFlags, FileType, StatxFlags, statx};
    use rustix::io::Errno;

    let meta = match statx(
        dir,
        name,
        AtFlags::SYMLINK_NOFOLLOW,
        StatxFlags::BASIC_STATS | StatxFlags::BTIME,
    ) {
        Ok(meta) => meta,
        Err(Errno::NOENT) if allow_missing => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    if let Some(target) = verify {
        target
            .verify_statx(&meta)
            .map_err(|error| io::Error::other(error.to_string()))?;
    }
    if FileType::from_raw_mode(meta.stx_mode.into()) != FileType::Directory {
        unlink_at(dir, name, AtFlags::empty(), sweep.forced)?;
        sweep.removed(path);
        return Ok(());
    }
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if let Some(mount) = mounted_subtree(&resolved, mounts) {
        return Err(io::Error::other(format!(
            "unmount {} before deleting this folder",
            mount.display()
        )));
    }
    let fd = open_dir_at(dir, name, sweep.forced, verify)?;
    if let Some(target) = verify {
        target
            .verify_fd(&fd)
            .map_err(|error| io::Error::other(error.to_string()))?;
    }
    let device = rustix::fs::fstat(&fd)?.st_dev;
    let mount = mount_id(&fd);
    let within: Vec<PathBuf> = mounts
        .iter()
        .filter(|mount| mount.starts_with(path))
        .cloned()
        .collect();
    remove_children(&fd, device, mount, path, &within, sweep)?;
    sweep.check()?;
    if let Some(target) = verify {
        target.verify_at(dir, name).map_err(io::Error::other)?;
    }
    unlink_at(dir, name, AtFlags::REMOVEDIR, sweep.forced)?;
    sweep.removed(path);
    Ok(())
}

fn unlink_at(
    dir: &rustix::fd::OwnedFd,
    name: &OsStr,
    flags: rustix::fs::AtFlags,
    forced: bool,
) -> io::Result<()> {
    use rustix::fs::{Mode, fchmod, unlinkat};
    use rustix::io::Errno;

    match unlinkat(dir, name, flags) {
        Err(e) if forced && (e == Errno::ACCESS || e == Errno::PERM) => {
            fchmod(dir, Mode::RWXU)?;
            Ok(unlinkat(dir, name, flags)?)
        }
        other => Ok(other?),
    }
}

fn open_dir_at(
    parent: &rustix::fd::OwnedFd,
    name: &OsStr,
    forced: bool,
    verify: Option<&DeleteTarget>,
) -> io::Result<rustix::fd::OwnedFd> {
    use rustix::fs::{AtFlags, Mode, OFlags, chmodat, openat};
    use rustix::io::Errno;

    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match openat(parent, name, flags, Mode::empty()) {
        Err(e) if forced && (e == Errno::ACCESS || e == Errno::PERM) => {
            if let Some(target) = verify {
                let held = openat(
                    parent,
                    name,
                    OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )?;
                target
                    .verify_fd(&held)
                    .map_err(|error| io::Error::other(error.to_string()))?;
                let door = format!("/proc/self/fd/{}", rustix::fd::AsRawFd::as_raw_fd(&held));
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(door, fs::Permissions::from_mode(Mode::RWXU.bits()))?;
            } else {
                chmodat(parent, name, Mode::RWXU, AtFlags::empty())?;
            }
            Ok(openat(parent, name, flags, Mode::empty())?)
        }
        other => Ok(other?),
    }
}

fn mount_id(fd: &rustix::fd::OwnedFd) -> Option<u64> {
    use rustix::fs::{AtFlags, StatxFlags, statx};

    match statx(fd, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID) {
        Ok(stat) if stat.stx_mask & StatxFlags::MNT_ID.bits() != 0 => Some(stat.stx_mnt_id),
        _ => None,
    }
}

fn remove_children(
    dir: &rustix::fd::OwnedFd,
    device: u64,
    mount: Option<u64>,
    path: &Path,
    mounts: &[PathBuf],
    sweep: &mut Sweep,
) -> io::Result<()> {
    use rustix::fs::{AtFlags, Dir, FileType, statat};
    use rustix::io::Errno;

    let mut entries = Dir::read_from(dir)?;
    loop {
        let Some(entry) = entries.next() else {
            return Ok(());
        };
        sweep.check()?;
        let entry = entry?;
        let name = entry.file_name();
        let bytes = name.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        let name = OsStr::from_bytes(bytes);
        let child = path.join(name);
        if let Some(mount) = mounted_subtree(&child, mounts) {
            return Err(io::Error::other(format!(
                "unmount {} before deleting this folder",
                mount.display()
            )));
        }
        let meta = match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(meta) => meta,
            Err(Errno::NOENT) => continue,
            Err(e) => return Err(e.into()),
        };
        if FileType::from_raw_mode(meta.st_mode) == FileType::Directory {
            let fd = match open_dir_at(dir, name, sweep.forced, None) {
                Ok(fd) => fd,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if rustix::fs::fstat(&fd)?.st_dev != device
                || mount_id(&fd)
                    .zip(mount)
                    .is_some_and(|(child, root)| child != root)
            {
                return Err(io::Error::other(format!(
                    "{} crosses a mounted volume",
                    child.display()
                )));
            }
            remove_children(&fd, device, mount, &child, mounts, sweep)?;
            match unlink_at(dir, name, AtFlags::REMOVEDIR, sweep.forced) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
                Ok(()) => sweep.removed(&child),
            }
        } else {
            match unlink_at(dir, name, AtFlags::empty(), sweep.forced) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
                Ok(()) => sweep.removed(&child),
            }
        }
    }
}

fn gone(path: &Path) -> bool {
    matches!(path.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound)
}

fn fresh(entry: &fs::DirEntry) -> bool {
    entry
        .metadata()
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age < ORPHAN_GRACE)
}

fn drop_stale_sizes(root: &Path) {
    let suffix = format!("-{DIRECTORY_SIZES}");
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.as_bytes();
        if name.starts_with(b".") && name.ends_with(suffix.as_bytes()) && !fresh(&entry) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn purge_orphan_infos(root: &Path) -> usize {
    let files = root.join(FILES_DIR);
    let Ok(read) = fs::read_dir(root.join(INFO_DIR)) else {
        return 0;
    };
    let mut removed = 0;
    for entry in read.flatten() {
        if fresh(&entry) {
            continue;
        }
        let file_name = entry.file_name();
        let file_name = file_name.as_bytes();
        let stem = file_name
            .strip_suffix(INFO_SUFFIX.as_bytes())
            .or_else(|| file_name.strip_suffix(INFO_TEMP_SUFFIX.as_bytes()));
        let Some(stem) = stem else { continue };
        if gone(&files.join(OsStr::from_bytes(stem))) && fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

struct DirectorySizes {
    cache: PathBuf,
    known: HashMap<Vec<u8>, (u64, u64)>,
    learned: bool,
}

impl DirectorySizes {
    fn open(root: &Path) -> Self {
        let cache = root.join(DIRECTORY_SIZES);
        let text = fs::read_to_string(&cache).unwrap_or_default();
        let known = text
            .lines()
            .filter_map(|line| {
                let mut parts = line.splitn(3, ' ');
                let size = parts.next()?.parse().ok()?;
                let stamp = parts.next()?.parse().ok()?;
                Some((percent_decode_str(parts.next()?).collect(), (size, stamp)))
            })
            .collect();
        Self {
            cache,
            known,
            learned: false,
        }
    }

    fn size_of(&mut self, folder: &Path, info: &Path) -> u64 {
        let stamp = info
            .symlink_metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|at| at.duration_since(SystemTime::UNIX_EPOCH).ok());
        let (Some(stamp), Some(name)) = (stamp, folder.file_name()) else {
            return directory_size(folder).unwrap_or(0);
        };
        let millis = stamp.as_millis() as u64;
        if let Some((size, known)) = self.known.get(name.as_bytes())
            && (*known == millis || *known == stamp.as_secs())
        {
            return *size;
        }
        let size = directory_size(folder).unwrap_or(0);
        self.known.insert(name.as_bytes().to_vec(), (size, millis));
        self.learned = true;
        size
    }

    fn save(mut self, present: &HashSet<OsString>) {
        if !self.learned {
            return;
        }
        self.known
            .retain(|name, _| present.contains(OsStr::from_bytes(name)));
        let mut lines: Vec<String> = self
            .known
            .iter()
            .map(|(name, (size, stamp))| {
                format!("{size} {stamp} {}\n", percent_encode(name, PATH_ENCODE))
            })
            .collect();
        lines.sort();
        let _ = crate::safe_fs::write_atomic(&self.cache, |file| {
            Ok(file.write_all(lines.concat().as_bytes())?)
        });
    }
}

fn forget_directory_sizes(forgotten: &mut HashMap<PathBuf, HashSet<OsString>>) {
    for (root, names) in forgotten.drain() {
        if names.is_empty() {
            continue;
        }
        let cache = root.join(DIRECTORY_SIZES);
        let Ok(text) = fs::read_to_string(&cache) else {
            continue;
        };
        let wanted: HashSet<&[u8]> = names.iter().map(|name| name.as_bytes()).collect();
        let kept: Vec<&str> = text
            .lines()
            .filter(|line| {
                let Some(encoded) = line.splitn(3, ' ').nth(2) else {
                    return true;
                };
                let decoded: Vec<u8> = percent_decode_str(encoded).collect();
                !wanted.contains(decoded.as_slice())
            })
            .collect();
        if kept.len() == text.lines().count() {
            continue;
        }
        drop_stale_sizes(&root);
        let body = kept.iter().map(|l| format!("{l}\n")).collect::<String>();
        let _ = crate::safe_fs::write_atomic(&cache, |f| Ok(f.write_all(body.as_bytes())?));
    }
}

pub fn ensure_trash_root(topdir: &Path) -> Result<PathBuf> {
    let home = home_trash();
    let home_dev = home
        .ancestors()
        .find(|p| p.exists())
        .context("missing data folder")?
        .metadata()?
        .dev();
    let uid = rustix::process::getuid().as_raw();
    ensure_trash_root_with_home(topdir, &home, Some(home_dev), uid).map(|(root, _)| root)
}

fn ensure_trash_root_with_home(
    topdir: &Path,
    home: &Path,
    home_dev: Option<u64>,
    uid: u32,
) -> Result<(PathBuf, bool)> {
    if crate::mounts::trash_disabled(topdir) {
        return Err(NoTrash("Trash is turned off for this location".into()).into());
    }
    let home_dev = home_dev.context("missing data folder")?;
    if topdir.metadata()?.dev() == home_dev {
        return Ok((home.to_owned(), false));
    }
    let shared = topdir.join(".Trash");
    if sticky_real_dir(&shared) {
        let candidate = shared.join(uid.to_string());
        if prepare(&candidate).is_ok() {
            return Ok((candidate, true));
        }
    }
    Ok((topdir.join(format!(".Trash-{uid}")), false))
}

pub fn topdir_for(path: &Path) -> PathBuf {
    let Some(meta) = path.symlink_metadata().ok() else {
        return PathBuf::from("/");
    };
    topdir_for_with_dev(path, meta.dev())
}

fn topdir_for_with_dev(path: &Path, dev: u64) -> PathBuf {
    topdir_for_parent(path.parent().unwrap_or(Path::new("/")), dev)
}

fn topdir_for_parent(parent: &Path, dev: u64) -> PathBuf {
    let mut current = parent;
    while let Some(next) = current.parent() {
        if !next.metadata().is_ok_and(|m| m.dev() == dev) {
            break;
        }
        current = next;
    }
    current.to_owned()
}

fn mounted_trash_dirs() -> Vec<PathBuf> {
    let Ok(table) = MountTable::cached() else {
        return Vec::new();
    };
    let no_trash = crate::mounts::no_trash_points();
    table
        .records()
        .iter()
        .filter(|mount| {
            mount.is_local() && !mount.trash_off && !no_trash.contains(&mount.mountpoint)
        })
        .filter(|mount| !crate::remote::is_gvfs(&mount.mountpoint))
        .flat_map(|mount| trash_roots_at(&mount.mountpoint))
        .collect()
}

fn trash_roots_at(volume: &Path) -> Vec<PathBuf> {
    let uid = rustix::process::getuid().as_raw();
    let mut out = Vec::new();
    let shared = volume.join(".Trash");
    let own = shared.join(uid.to_string());
    if sticky_real_dir(&shared) && real_dir(&own) {
        out.push(own);
    }
    let private = volume.join(format!(".Trash-{uid}"));
    if real_dir(&private) {
        out.push(private);
    }
    out
}

fn real_dir(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|m| m.is_dir() && m.uid() == rustix::process::getuid().as_raw())
}

fn sticky_real_dir(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.symlink_metadata()
        .is_ok_and(|m| m.is_dir() && m.permissions().mode() & STICKY_BIT != 0)
}

fn all_trash_roots() -> Vec<PathBuf> {
    let mut roots = vec![home_trash()];
    roots.extend(mounted_trash_dirs());
    roots.retain(|root| {
        real_dir(root) && real_dir(&root.join(FILES_DIR)) && real_dir(&root.join(INFO_DIR))
    });
    roots.sort();
    roots.dedup();
    roots
}

fn directory_size(path: &Path) -> Result<u64> {
    let mut total = 0;
    for entry in walkdir::WalkDir::new(path)
        .follow_links(false)
        .same_file_system(true)
        .into_iter()
        .flatten()
    {
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            total += meta.len();
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drive_that_takes_no_trash_folder_is_told_apart_from_other_failures() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let drive = dir.path().join("drive");
        fs::create_dir(&drive).unwrap();
        let file = dir.path().join("kept.txt");
        fs::write(&file, "x").unwrap();
        fs::set_permissions(&drive, fs::Permissions::from_mode(0o555)).unwrap();
        if dir.path().metadata().unwrap().uid() == 0 {
            return;
        }
        let root = drive.join(format!(".Trash-{}", rustix::process::getuid().as_raw()));
        let refused = trash_one_at(&file, &root).unwrap_err();
        let missing = trash_one_at(&dir.path().join("gone"), &root).unwrap_err();
        fs::set_permissions(&drive, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(refused.is::<NoTrash>(), "{refused:#}");
        assert!(!missing.is::<NoTrash>(), "{missing:#}");
        assert!(file.exists());
    }

    #[test]
    fn trash_round_trip_with_isolated_home() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Trash");
        fs::create_dir_all(root.join("files")).unwrap();
        fs::create_dir_all(root.join("info")).unwrap();
        let source = dir.path().join("note.txt");
        fs::write(&source, "hello").unwrap();
        let item = trash_one_at(&source, &root).unwrap();
        assert!(!source.exists());
        assert!(item.trashed_path.exists());
        assert!(item.info_path.exists());
        restore(&[item]).unwrap();
        assert!(source.exists());
    }

    #[test]
    fn restoring_onto_an_occupied_name_keeps_both_copies() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Trash");
        fs::create_dir_all(root.join("files")).unwrap();
        fs::create_dir_all(root.join("info")).unwrap();
        let source = dir.path().join("note.txt");
        fs::write(&source, "old").unwrap();
        let item = trash_one_at(&source, &root).unwrap();
        fs::write(&source, "new").unwrap();
        let expected = crate::operations::unique_path(&source);
        assert_eq!(restore(&[item]).unwrap(), 1);
        assert_eq!(fs::read_to_string(&source).unwrap(), "new");
        assert_eq!(fs::read_to_string(&expected).unwrap(), "old");
        assert_eq!(source, dir.path().join("note.txt"));
    }

    #[test]
    fn the_original_place_is_known_after_a_file_takes_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Trash");
        fs::create_dir_all(root.join(FILES_DIR)).unwrap();
        fs::create_dir_all(root.join(INFO_DIR)).unwrap();
        let folder = dir.path().join("p");
        let source = folder.join("note.txt");
        fs::create_dir(&folder).unwrap();
        fs::write(&source, "old").unwrap();
        let item = trash_one_at(&source, &root).unwrap();
        fs::remove_dir(&folder).unwrap();
        fs::write(&folder, "now a file").unwrap();
        let listed = collect_items(std::slice::from_ref(&root)).unwrap();
        assert_eq!(listed[0].original_path, source);
        assert!(listed[0].deleted_at.is_some());
        assert_ne!(restore(&[item]).ok(), Some(1));
        assert!(listed[0].trashed_path.exists());
    }

    #[test]
    fn undoing_a_trash_keeps_a_new_file_at_the_original_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Trash");
        fs::create_dir_all(root.join("files")).unwrap();
        fs::create_dir_all(root.join("info")).unwrap();
        let source = dir.path().join("note.txt");
        fs::write(&source, "old").unwrap();
        let item = trash_one_at(&source, &root).unwrap();
        fs::write(&source, "new").unwrap();
        let expected = crate::operations::unique_path(&source);
        let action = crate::operations::HistoryAction::Trash { items: vec![item] };
        let report = action.reverse().unwrap();
        let (Some(crate::operations::HistoryAction::Trash { items }), None) =
            action.reconciled(true, &report)
        else {
            panic!("missing redo");
        };
        assert_eq!(items[0].original_path, expected);
        let redone = trash_one_at(&items[0].original_path, &root).unwrap();
        assert_eq!(fs::read_to_string(&redone.trashed_path).unwrap(), "old");
        restore(&[redone]).unwrap();
        assert_eq!(fs::read_to_string(&source).unwrap(), "new");
        assert_eq!(fs::read_to_string(&expected).unwrap(), "old");
    }

    #[test]
    fn a_partly_failed_restore_puts_everything_back_in_the_trash() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Trash");
        fs::create_dir_all(root.join("files")).unwrap();
        fs::create_dir_all(root.join("info")).unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        fs::write(&first, "one").unwrap();
        fs::write(&second, "two").unwrap();
        let first = trash_one_at(&first, &root).unwrap();
        let second = trash_one_at(&second, &root).unwrap();
        fs::remove_file(&second.info_path).unwrap();
        assert!(restore(&[first.clone(), second.clone()]).is_err());
        assert!(first.trashed_path.exists());
        assert!(second.trashed_path.exists());
        assert!(!dir.path().join("first").exists());
        assert!(!dir.path().join("second").exists());
    }

    #[test]
    fn a_partial_restore_reports_moved_items_and_keeps_the_rest_trashed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Trash");
        fs::create_dir_all(root.join("files")).unwrap();
        fs::create_dir_all(root.join("info")).unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        fs::write(&first, "one").unwrap();
        fs::write(&second, "two").unwrap();
        let first = trash_one_at(&first, &root).unwrap();
        let second = trash_one_at(&second, &root).unwrap();
        fs::remove_file(&second.info_path).unwrap();
        let report = restore_items(&[first.clone(), second.clone()], &OpContext::default());
        assert_eq!(report.succeeded, 1);
        assert_eq!(report.items, 1);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.created, [dir.path().join("first")]);
        assert_eq!(
            report.moved,
            [(first.trashed_path.clone(), dir.path().join("first"))]
        );
        assert_eq!(fs::read_to_string(dir.path().join("first")).unwrap(), "one");
        assert!(second.trashed_path.exists());
        assert!(!dir.path().join("second").exists());
    }

    #[test]
    fn a_restore_that_cannot_recreate_its_folder_keeps_the_item_trashed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Trash");
        fs::create_dir_all(root.join("files")).unwrap();
        fs::create_dir_all(root.join("info")).unwrap();
        let folder = dir.path().join("Documents");
        fs::create_dir(&folder).unwrap();
        let source = folder.join("note.txt");
        fs::write(&source, "data").unwrap();
        let item = trash_one_at(&source, &root).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o500)).unwrap();
        let report = restore_items(std::slice::from_ref(&item), &OpContext::default());
        assert_eq!(report.succeeded, 0);
        assert_eq!(report.failed.len(), 1);
        assert!(item.trashed_path.exists());
        assert!(item.info_path.exists());
        assert!(!source.exists());
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn a_failed_rollback_keeps_replacements_at_both_ends_and_reports_the_stuck_paths() {
        let (dir, root, _) = fixture();
        let mut moved = Vec::new();
        for name in ["ok", "occupied", "replaced"] {
            let original = dir.path().join(name);
            fs::write(&original, name).unwrap();
            let item = trash_one_at(&original, &root).unwrap();
            let plan = plan_restore(&item.trashed_path, item.volume_device).unwrap();
            let (target, created) = commit_restore(&plan).unwrap();
            moved.push((target, item.trashed_path, created));
        }
        fs::write(&moved[1].1, "new in trash").unwrap();
        fs::rename(&moved[2].0.path, dir.path().join("saved")).unwrap();
        fs::write(&moved[2].0.path, "new outside").unwrap();
        let stuck = rollback_restore(&moved);
        assert_eq!(stuck.len(), 2);
        for (target, _, _) in &moved[1..] {
            assert!(
                stuck
                    .iter()
                    .any(|line| line.starts_with(target.path.to_str().unwrap()))
            );
        }
        assert_eq!(fs::read(&moved[0].1).unwrap(), b"ok");
        assert_eq!(fs::read(&moved[1].1).unwrap(), b"new in trash");
        assert_eq!(fs::read(&moved[1].0.path).unwrap(), b"occupied");
        assert_eq!(fs::read(&moved[2].0.path).unwrap(), b"new outside");
        assert!(!moved[2].1.exists());
    }

    #[test]
    fn a_failed_bulk_restore_returns_moved_items_to_the_trash() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Trash");
        fs::create_dir_all(root.join("files")).unwrap();
        fs::create_dir_all(root.join("info")).unwrap();
        let open = dir.path().join("open");
        let locked = dir.path().join("locked");
        fs::create_dir(&open).unwrap();
        fs::create_dir(&locked).unwrap();
        let first = open.join("first");
        let second = locked.join("second");
        fs::write(&first, "one").unwrap();
        fs::write(&second, "two").unwrap();
        let first = trash_one_at(&first, &root).unwrap();
        let second = trash_one_at(&second, &root).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
        assert!(restore(&[first.clone(), second.clone()]).is_err());
        assert!(first.trashed_path.exists());
        assert!(second.trashed_path.exists());
        assert!(first.info_path.exists());
        assert!(second.info_path.exists());
        assert!(!open.join("first").exists());
        assert!(!locked.join("second").exists());
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn a_cancelled_restore_moves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Trash");
        fs::create_dir_all(root.join("files")).unwrap();
        fs::create_dir_all(root.join("info")).unwrap();
        let source = dir.path().join("note.txt");
        fs::write(&source, "data").unwrap();
        let item = trash_one_at(&source, &root).unwrap();
        let ctx = OpContext::default();
        ctx.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        let report = restore_items(std::slice::from_ref(&item), &ctx);
        assert!(report.cancelled);
        assert!(report.created.is_empty());
        assert!(item.trashed_path.exists());
        assert!(!source.exists());
    }

    #[test]
    fn cancelled_trash_stops_before_the_first_item() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("note.txt");
        fs::write(&source, "data").unwrap();
        let ctx = OpContext::default();
        ctx.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        let report = trash_paths(std::slice::from_ref(&source), &ctx);
        assert!(report.cancelled);
        assert!(report.trashed.is_empty());
        assert_eq!(fs::read_to_string(&source).unwrap(), "data");
    }

    #[test]
    fn restore_refuses_an_original_folder_that_changed_volumes() {
        let Ok(other) = tempfile::tempdir_in(crate::own_home::other_drive()) else {
            return;
        };
        let (dir, root, _roots) = fixture();
        let trashed = root.join("files/note.txt");
        fs::write(&trashed, "data").unwrap();
        add_info_at(&root, "note.txt", &other.path().join("note.txt"));
        let item = TrashItem {
            trashed_path: trashed.clone(),
            info_path: root.join("info/note.txt.trashinfo"),
            original_path: dir.path().join("note.txt"),
            deleted_at: None,
            is_dir: false,
            size: 4,
            volume_device: None,
            receipt: None,
        };
        let error = restore(std::slice::from_ref(&item)).unwrap_err();
        assert!(error.to_string().contains("different volume"), "{error}");
        assert!(trashed.exists());
        assert!(!other.path().join("note.txt").exists());
    }

    #[test]
    fn restoring_never_replaces_or_follows_a_link_at_the_original_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Trash");
        fs::create_dir_all(root.join("files")).unwrap();
        fs::create_dir_all(root.join("info")).unwrap();
        let source = dir.path().join("note.txt");
        fs::write(&source, "old").unwrap();
        let item = trash_one_at(&source, &root).unwrap();
        let outside = dir.path().join("outside.txt");
        fs::write(&outside, "keep").unwrap();
        std::os::unix::fs::symlink(&outside, &source).unwrap();
        let expected = crate::operations::unique_path(&source);
        assert!(restore_items(&[item], &OpContext::default()).ok());
        assert!(source.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "keep");
        assert_eq!(fs::read_to_string(&expected).unwrap(), "old");
    }

    #[test]
    fn trash_info_dates_with_fractional_seconds_are_read() {
        let (_dir, root, _roots) = fixture();
        let info = root.join("info/note.trashinfo");
        fs::write(
            &info,
            "[Trash Info]\nPath=/tmp/note\nDeletionDate=2024-01-01T00:00:00.123\n",
        )
        .unwrap();
        assert!(parse_info(&info).unwrap().deleted_at.is_some());
    }

    #[test]
    fn trash_info_keeps_non_utf8_names_intact() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Trash");
        fs::create_dir_all(root.join("files")).unwrap();
        fs::create_dir_all(root.join("info")).unwrap();
        let source = dir.path().join(OsStr::from_bytes(b"raw\xff name"));
        fs::write(&source, "bytes").unwrap();
        let item = trash_one_at(&source, &root).unwrap();
        let info = fs::read(&item.info_path).unwrap();
        assert!(info.windows(3).any(|window| window == b"%FF"));
        restore(&[item]).unwrap();
        assert_eq!(fs::read_to_string(&source).unwrap(), "bytes");
    }

    #[test]
    fn a_trash_that_cannot_write_its_info_file_leaves_the_source_alone() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, root, _roots) = fixture();
        let source = dir.path().join("note.txt");
        fs::write(&source, "data").unwrap();
        fs::set_permissions(root.join("info"), fs::Permissions::from_mode(0o500)).unwrap();
        assert!(trash_one_at(&source, &root).is_err());
        assert_eq!(fs::read_to_string(&source).unwrap(), "data");
        assert!(names(&root.join("files")).is_empty());
        assert!(names(&root.join("info")).is_empty());
        fs::set_permissions(root.join("info"), fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn a_trash_that_cannot_move_the_item_removes_its_new_info_file() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, root, _roots) = fixture();
        let source = dir.path().join("note.txt");
        fs::write(&source, "data").unwrap();
        fs::set_permissions(root.join("files"), fs::Permissions::from_mode(0o500)).unwrap();
        assert!(trash_one_at(&source, &root).is_err());
        assert_eq!(fs::read_to_string(&source).unwrap(), "data");
        assert!(names(&root.join("files")).is_empty());
        assert!(names(&root.join("info")).is_empty());
        fs::set_permissions(root.join("files"), fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn a_taken_trash_name_is_skipped_without_touching_its_info() {
        let (dir, root, _roots) = fixture();
        let source = dir.path().join("note.txt");
        fs::write(&source, "new").unwrap();
        let stale = root.join("info/note.txt.trashinfo");
        fs::write(&stale, "[Trash Info]\nPath=/elsewhere\n").unwrap();
        let item = trash_one_at(&source, &root).unwrap();
        assert_eq!(item.trashed_path, root.join("files/note.txt.2"));
        assert_eq!(item.info_path, root.join("info/note.txt.2.trashinfo"));
        assert_eq!(
            fs::read_to_string(&stale).unwrap(),
            "[Trash Info]\nPath=/elsewhere\n"
        );
        assert_eq!(fs::read_to_string(item.trashed_path).unwrap(), "new");
    }

    #[test]
    fn restore_refuses_a_symlinked_parent_even_when_absolute() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Trash");
        fs::create_dir_all(root.join("files")).unwrap();
        fs::create_dir_all(root.join("info")).unwrap();
        let source = dir.path().join("Documents/note.txt");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, "data").unwrap();
        let item = trash_one_at(&source, &root).unwrap();
        fs::remove_dir(source.parent().unwrap()).unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, source.parent().unwrap()).unwrap();
        assert!(restore(&[item]).is_err());
        assert!(!outside.join("note.txt").exists());
    }

    #[test]
    fn restore_refuses_a_trash_from_a_different_volume() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir
            .path()
            .join(format!(".Trash-{}", rustix::process::getuid().as_raw()));
        let source = dir.path().join("Documents/note.txt");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, "data").unwrap();
        let mut item = trash_one_at(&source, &root).unwrap();
        item.volume_device = item.volume_device.map(|device| device + 1);
        assert!(restore(&[item]).is_err());
        assert!(!source.exists());
    }

    #[test]
    fn restore_entry_refuses_a_volume_item_seen_on_another_device() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir
            .path()
            .join(format!(".Trash-{}", rustix::process::getuid().as_raw()));
        let source = dir.path().join("Documents/note.txt");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, "data").unwrap();
        let item = trash_one_at(&source, &root).unwrap();
        let mut entry = Entry::from_path(item.trashed_path.clone(), false);
        entry.dev = entry.dev.saturating_add(1);
        let task = crate::task::Task::Restore {
            items: vec![(&entry).into()],
        };
        assert!(!task.perform(&OpContext::default()).ok());
        assert!(item.trashed_path.exists());
    }

    #[test]
    fn volume_summary_only_counts_the_volume_trash() {
        let dir = tempfile::tempdir().unwrap();
        let volume = dir.path().join("disk");
        let other = dir.path().join("other");
        for base in [&volume, &other] {
            let root = base.join(format!(".Trash-{}", rustix::process::getuid().as_raw()));
            fs::create_dir_all(root.join("files")).unwrap();
            fs::create_dir_all(root.join("info")).unwrap();
            fs::write(root.join("files/pending"), "12345").unwrap();
        }
        let (count, size) = volume_summary(&volume).unwrap();
        assert_eq!(count, 1);
        assert_eq!(size, 5);
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, Vec<PathBuf>) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Trash");
        fs::create_dir_all(root.join("files")).unwrap();
        fs::create_dir_all(root.join("info")).unwrap();
        let roots = vec![root.clone()];
        (dir, root, roots)
    }

    fn add_info(root: &Path, name: &str) {
        add_info_at(root, name, Path::new("/tmp/x"));
    }

    fn add_info_at(root: &Path, name: &str, original: &Path) {
        fs::write(
            root.join("info").join(format!("{name}.trashinfo")),
            format!(
                "[Trash Info]\nPath={}\nDeletionDate=2024-01-01T00:00:00\n",
                original.display()
            ),
        )
        .unwrap();
    }

    fn backdate(path: &Path) {
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - std::time::Duration::from_secs(3600))
            .unwrap();
    }

    fn names(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn confirmed_deletion_spares_new_arrivals_and_replacements() {
        let (dir, root, roots) = fixture();
        let path = root.join("files/first");
        fs::write(&path, "first").unwrap();
        add_info(&root, "first");
        let target = DeleteTarget::local(path.clone()).unwrap();
        fs::rename(&path, dir.path().join("elsewhere")).unwrap();
        fs::write(&path, "replacement").unwrap();
        fs::write(root.join("files/later"), "new").unwrap();
        let report = delete_checked(
            &roots,
            [target].iter().map(|t| (&t.path, Some(t))),
            &OpContext::default(),
            false,
        );
        assert_eq!(report.failed.len(), 1);
        assert_eq!(fs::read(&path).unwrap(), b"replacement");
        assert!(root.join("info/first.trashinfo").exists());
        assert!(root.join("files/later").exists());
    }

    #[test]
    fn deleting_a_file_removes_file_and_info() {
        let (_dir, root, roots) = fixture();
        fs::write(root.join("files/a.txt"), "a").unwrap();
        fs::write(root.join("files/b.txt"), "b").unwrap();
        add_info(&root, "a.txt");
        add_info(&root, "b.txt");
        let report = delete_items_in(&roots, &[root.join("files/a.txt")], &OpContext::default());
        assert!(report.ok());
        assert_eq!(report.succeeded, 1);
        assert_eq!(names(&root.join("files")), ["b.txt"]);
        assert_eq!(names(&root.join("info")), ["b.txt.trashinfo"]);
    }

    #[test]
    fn deleting_a_directory_never_follows_symlinks() {
        let (dir, root, roots) = fixture();
        let outside = dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep.txt"), "keep").unwrap();
        let folder = root.join("files/folder");
        fs::create_dir_all(folder.join("inner")).unwrap();
        std::os::unix::fs::symlink(outside.join("keep.txt"), folder.join("link-file")).unwrap();
        std::os::unix::fs::symlink(&outside, folder.join("inner/link-dir")).unwrap();
        add_info(&root, "folder");
        let report = delete_items_in(&roots, std::slice::from_ref(&folder), &OpContext::default());
        assert!(report.ok());
        assert!(folder.symlink_metadata().is_err());
        assert_eq!(
            fs::read_to_string(outside.join("keep.txt")).unwrap(),
            "keep"
        );
        assert!(names(&root.join("info")).is_empty());
    }

    #[test]
    fn deleting_a_trashed_symlink_leaves_its_target() {
        let (dir, root, roots) = fixture();
        let outside = dir.path().join("target.txt");
        fs::write(&outside, "x").unwrap();
        let link = root.join("files/link");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        add_info(&root, "link");
        assert!(delete_items_in(&roots, std::slice::from_ref(&link), &OpContext::default()).ok());
        assert!(link.symlink_metadata().is_err());
        assert!(outside.exists());
    }

    #[test]
    fn deleting_an_entry_whose_file_vanished_removes_the_orphan_info() {
        let (_dir, root, roots) = fixture();
        add_info(&root, "gone.txt");
        let report = delete_items_in(
            &roots,
            &[root.join("files/gone.txt")],
            &OpContext::default(),
        );
        assert!(report.ok());
        assert_eq!(report.succeeded, 1);
        assert!(names(&root.join("info")).is_empty());
    }

    #[test]
    fn deleting_a_file_without_info_works() {
        let (_dir, root, roots) = fixture();
        fs::write(root.join("files/lonely"), "x").unwrap();
        assert!(delete_items_in(&roots, &[root.join("files/lonely")], &OpContext::default()).ok());
        assert!(names(&root.join("files")).is_empty());
    }

    #[test]
    fn empty_clears_files_info_and_orphans_but_keeps_folders() {
        let (_dir, root, roots) = fixture();
        fs::write(root.join("files/a"), "a").unwrap();
        add_info(&root, "a");
        fs::create_dir_all(root.join("files/d/e")).unwrap();
        fs::write(root.join("files/d/e/f"), "f").unwrap();
        add_info(&root, "d");
        fs::write(root.join("files/no-info"), "n").unwrap();
        add_info(&root, "orphan");
        fs::write(root.join("info/half.trashinfo.tmp"), "").unwrap();
        backdate(&root.join("info/orphan.trashinfo"));
        backdate(&root.join("info/half.trashinfo.tmp"));
        fs::write(root.join("directorysizes"), "5 1 d\n").unwrap();
        let report = empty_in(&roots, &OpContext::default());
        assert!(report.ok());
        assert!(names(&root.join("files")).is_empty());
        assert!(names(&root.join("info")).is_empty());
        assert!(root.join("files").is_dir() && root.join("info").is_dir());
        assert!(!root.join("directorysizes").exists());
    }

    #[test]
    fn empty_keeps_a_fresh_orphan_info_from_a_trash_in_progress() {
        let (_dir, root, roots) = fixture();
        add_info(&root, "pending");
        let report = empty_in(&roots, &OpContext::default());
        assert!(report.ok());
        assert_eq!(names(&root.join("info")), ["pending.trashinfo"]);
    }

    #[test]
    fn paths_that_escape_the_trash_are_refused() {
        let (dir, root, roots) = fixture();
        let victim = dir.path().join("victim.txt");
        fs::write(&victim, "v").unwrap();
        let crafted = root.join("files/../../victim.txt");
        let sibling = root.join("files/../victim");
        let elsewhere = victim.clone();
        let relative = PathBuf::from("files/a");
        let report = delete_items_in(
            &roots,
            &[crafted, sibling, elsewhere, relative],
            &OpContext::default(),
        );
        assert_eq!(report.failed.len(), 4);
        assert_eq!(report.succeeded, 0);
        assert!(victim.exists());
    }

    #[test]
    fn deleting_prunes_the_directory_size_cache() {
        let (_dir, root, roots) = fixture();
        fs::create_dir_all(root.join("files/d")).unwrap();
        fs::create_dir_all(root.join("files/keep")).unwrap();
        fs::write(
            root.join("directorysizes"),
            "10 100 d\n20 200 keep%20me\n30 300 keep\n",
        )
        .unwrap();
        delete_items_in(&roots, &[root.join("files/d")], &OpContext::default());
        let cache = fs::read_to_string(root.join("directorysizes")).unwrap();
        assert_eq!(cache, "20 200 keep%20me\n30 300 keep\n");
    }

    #[test]
    fn deleting_several_folders_prunes_the_directory_size_cache_in_one_update() {
        let (_dir, root, roots) = fixture();
        for name in ["a", "b", "keep", "space folder"] {
            fs::create_dir_all(root.join(FILES_DIR).join(name)).unwrap();
        }
        fs::write(
            root.join(DIRECTORY_SIZES),
            "10 100 a\n20 200 b\n30 300 keep\n40 400 space%20folder\n50 500 other\n",
        )
        .unwrap();
        let targets: Vec<PathBuf> = ["a", "b", "space folder"]
            .map(|name| root.join(FILES_DIR).join(name))
            .into_iter()
            .collect();
        let report = delete_items_in(&roots, &targets, &OpContext::default());
        assert!(report.ok(), "{:?}", report.failed);
        assert_eq!(report.succeeded, 3);
        assert_eq!(
            fs::read_to_string(root.join(DIRECTORY_SIZES)).unwrap(),
            "30 300 keep\n50 500 other\n"
        );
        assert_eq!(names(&root.join(FILES_DIR)), ["keep"]);
    }

    #[test]
    fn a_partial_failed_delete_still_prunes_deleted_entries_from_the_size_cache() {
        let (dir, root, roots) = fixture();
        for name in ["a", "b", "keep"] {
            fs::create_dir(root.join(FILES_DIR).join(name)).unwrap();
            add_info(&root, name);
        }
        fs::write(
            root.join(DIRECTORY_SIZES),
            "10 100 a\n20 200 b\n30 300 keep\n",
        )
        .unwrap();
        let report = delete_items_in(
            &roots,
            &[
                root.join(FILES_DIR).join("a"),
                dir.path().join("outside"),
                root.join(FILES_DIR).join("b"),
            ],
            &OpContext::default(),
        );
        assert_eq!(report.succeeded, 2);
        assert_eq!(report.failed.len(), 1);
        assert!(!root.join(FILES_DIR).join("a").exists());
        assert!(!root.join(FILES_DIR).join("b").exists());
        assert!(root.join(FILES_DIR).join("keep").exists());
        assert_eq!(
            fs::read_to_string(root.join(DIRECTORY_SIZES)).unwrap(),
            "30 300 keep\n"
        );
        assert!(root.join(INFO_DIR).join("keep.trashinfo").exists());
        assert!(!root.join(INFO_DIR).join("a.trashinfo").exists());
        assert!(!root.join(INFO_DIR).join("b.trashinfo").exists());
    }

    #[test]
    fn cancelling_a_delete_prunes_finished_entries_from_the_size_cache() {
        let (_dir, root, roots) = fixture();
        for name in ["a", "b", "keep"] {
            fs::create_dir(root.join(FILES_DIR).join(name)).unwrap();
            add_info(&root, name);
        }
        fs::write(
            root.join(DIRECTORY_SIZES),
            "10 100 a\n20 200 b\n30 300 keep\n",
        )
        .unwrap();
        let mut ctx = OpContext::default();
        let cancel = ctx.cancel.clone();
        let second = root.join(FILES_DIR).join("b");
        let cancelled_at = second.clone();
        ctx.progress = Some(std::sync::Arc::new(move |progress: Progress| {
            if progress.current == cancelled_at {
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }));
        let report = delete_items_in(
            &roots,
            &[root.join(FILES_DIR).join("a"), second.clone()],
            &ctx,
        );
        assert!(report.cancelled);
        assert_eq!(report.succeeded, 1);
        assert!(!root.join(FILES_DIR).join("a").exists());
        assert!(second.exists());
        assert_eq!(
            fs::read_to_string(root.join(DIRECTORY_SIZES)).unwrap(),
            "20 200 b\n30 300 keep\n"
        );
        assert!(root.join(INFO_DIR).join("b.trashinfo").exists());
        assert!(root.join(INFO_DIR).join("keep.trashinfo").exists());
        assert!(!root.join(INFO_DIR).join("a.trashinfo").exists());
    }

    #[test]
    fn deleting_succeeds_with_a_missing_or_damaged_directory_size_cache() {
        let (_dir, root, roots) = fixture();
        fs::create_dir(root.join(FILES_DIR).join("no-cache")).unwrap();
        add_info(&root, "no-cache");
        let report = delete_items_in(
            &roots,
            &[root.join(FILES_DIR).join("no-cache")],
            &OpContext::default(),
        );
        assert!(report.ok(), "{:?}", report.failed);
        assert!(!root.join(FILES_DIR).join("no-cache").exists());
        assert!(!root.join(DIRECTORY_SIZES).exists());

        let damaged = b"garbage\n10 1 gone\n\xff\xfe\n";
        fs::write(root.join(DIRECTORY_SIZES), damaged).unwrap();
        fs::create_dir(root.join(FILES_DIR).join("gone")).unwrap();
        add_info(&root, "gone");
        let report = delete_items_in(
            &roots,
            &[root.join(FILES_DIR).join("gone")],
            &OpContext::default(),
        );
        assert!(report.ok(), "{:?}", report.failed);
        assert_eq!(fs::read(root.join(DIRECTORY_SIZES)).unwrap(), damaged);

        fs::write(root.join(DIRECTORY_SIZES), "garbage\n10 1 gone\n").unwrap();
        fs::create_dir(root.join(FILES_DIR).join("gone")).unwrap();
        add_info(&root, "gone");
        let report = delete_items_in(
            &roots,
            &[root.join(FILES_DIR).join("gone")],
            &OpContext::default(),
        );
        assert!(report.ok(), "{:?}", report.failed);
        assert_eq!(
            fs::read_to_string(root.join(DIRECTORY_SIZES)).unwrap(),
            "garbage\n"
        );
    }

    #[test]
    fn cancelled_delete_stops_before_the_next_item() {
        let (_dir, root, roots) = fixture();
        fs::write(root.join("files/a"), "a").unwrap();
        let ctx = OpContext::default();
        ctx.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        let report = delete_items_in(&roots, &[root.join("files/a")], &ctx);
        assert!(report.cancelled);
        assert!(root.join("files/a").exists());
    }

    #[test]
    fn unwritable_directories_are_still_removed() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, root, roots) = fixture();
        let locked = root.join("files/locked");
        fs::create_dir_all(locked.join("sub")).unwrap();
        fs::write(locked.join("sub/f"), "f").unwrap();
        fs::set_permissions(locked.join("sub"), fs::Permissions::from_mode(0o500)).unwrap();
        let report = delete_items_in(&roots, std::slice::from_ref(&locked), &OpContext::default());
        assert!(report.ok(), "{:?}", report.failed);
        assert!(locked.symlink_metadata().is_err());
    }

    #[test]
    fn removing_a_folder_refuses_to_cross_a_mounted_subtree() {
        let (_dir, root, _roots) = fixture();
        let folder = root.join("files/folder");
        fs::create_dir_all(folder.join("volume")).unwrap();
        fs::write(folder.join("volume/keep"), "keep").unwrap();
        let mounts = vec![folder.join("volume")];
        let error = remove_ignoring_missing(&folder, &mounts).unwrap_err();
        assert!(error.to_string().contains("unmount"), "{error}");
        assert_eq!(
            fs::read_to_string(folder.join("volume/keep")).unwrap(),
            "keep"
        );
    }

    #[test]
    fn a_trash_folder_swapped_for_a_link_is_not_followed() {
        use rustix::fs::{Mode, OFlags};

        let (dir, root, _roots) = fixture();
        let victim = dir.path().join("victim");
        fs::create_dir(&victim).unwrap();
        fs::write(victim.join("keep"), "keep").unwrap();
        fs::write(root.join("files/item"), "data").unwrap();
        let files = rustix::fs::openat(
            rustix::fs::CWD,
            root.join("files"),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        fs::rename(root.join("files"), root.join("files-real")).unwrap();
        std::os::unix::fs::symlink(&victim, root.join("files")).unwrap();
        let target = root.join("files/item");
        let ctx = OpContext::default();
        let mut sweep = Sweep::new(&ctx, "Delete", std::iter::once(target.as_path())).forced();
        remove_in(
            &files,
            OsStr::new("item"),
            &target,
            &[],
            &mut sweep,
            None,
            true,
        )
        .unwrap();
        assert!(!root.join("files-real/item").exists());
        assert_eq!(fs::read_to_string(victim.join("keep")).unwrap(), "keep");
        assert!(!victim.join("item").exists());
    }

    #[test]
    fn only_mounts_inside_an_item_count_as_crossings() {
        let item = Path::new("/home/me/.local/share/Trash/files/item");
        let inside = Path::new("/home/me/.local/share/Trash/files/item/volume");
        let sibling = Path::new("/home/me/.local/share/Trash/files/other");
        let mounts = vec![inside.to_path_buf(), sibling.to_path_buf()];
        assert_eq!(mounted_subtree(item, &mounts), Some(inside));
        assert_eq!(mounted_subtree(sibling, &mounts), Some(sibling));
        assert_eq!(mounted_subtree(Path::new("/srv"), &mounts), None);
    }

    #[test]
    fn removing_nested_links_never_reaches_their_targets() {
        let (dir, root, _roots) = fixture();
        let outside = dir.path().join("outside");
        fs::create_dir_all(outside.join("deep")).unwrap();
        fs::write(outside.join("deep/keep.txt"), "keep").unwrap();
        let folder = root.join("files/folder");
        fs::create_dir_all(folder.join("a/b")).unwrap();
        std::os::unix::fs::symlink(&outside, folder.join("a/b/link")).unwrap();
        std::os::unix::fs::symlink(outside.join("deep/keep.txt"), folder.join("a/file")).unwrap();
        remove_ignoring_missing(&folder, &[]).unwrap();
        assert!(folder.symlink_metadata().is_err());
        assert_eq!(
            fs::read_to_string(outside.join("deep/keep.txt")).unwrap(),
            "keep"
        );
    }

    #[test]
    fn trashinfo_and_directorysizes_handle_damaged_and_arbitrary_bytes() {
        use tear_pbt::prelude::*;

        const RUNS: usize = 200;

        let info_structured = gens::tuple((
            gens::bool(),
            gens::bool(),
            gens::bytes_len(0..=48),
            gens::string().max_len(32),
        ))
        .map(|(header, absolute, path_bytes, date)| {
            let mut out = Vec::new();
            if header {
                out.extend_from_slice(b"[Trash Info]\n");
            }
            out.extend_from_slice(b"Path=");
            if absolute {
                out.extend_from_slice(b"/tmp/");
                for &b in &path_bytes {
                    if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_') {
                        out.push(b);
                    } else if b != 0 && b != b'\n' && b != b'\r' {
                        out.extend_from_slice(format!("%{b:02X}").as_bytes());
                    }
                }
            } else {
                out.extend_from_slice(&path_bytes);
            }
            out.extend_from_slice(b"\nDeletionDate=");
            out.extend_from_slice(date.as_bytes());
            out.push(b'\n');
            out
        });
        let info_gen = gens::frequency([(4, info_structured), (3, gens::bytes_len(0..=256))]);

        let sizes_structured = gens::vec(
            gens::tuple((
                gens::string().max_len(12),
                gens::string().max_len(12),
                gens::string().max_len(24),
            )),
            0..=8,
        )
        .map(|rows| {
            rows.into_iter()
                .map(|(a, b, c)| format!("{a} {b} {c}\n"))
                .collect::<String>()
                .into_bytes()
        });
        let sizes_gen = gens::frequency([(4, sizes_structured), (3, gens::bytes_len(0..=256))]);

        property((info_gen, sizes_gen), |_, (info_bytes, sizes_bytes)| {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("Trash");
            fs::create_dir_all(root.join(FILES_DIR)).unwrap();
            fs::create_dir_all(root.join(INFO_DIR)).unwrap();
            let info_path = root.join(INFO_DIR).join("item.trashinfo");
            fs::write(&info_path, &info_bytes).unwrap();
            if let Ok(meta) = parse_info(&info_path) {
                prop_assert!(meta.path.is_absolute());
                prop_assert!(!meta.path.as_os_str().as_bytes().contains(&0));
                prop_assert!(meta.path.components().all(|c| c != Component::ParentDir));
            }
            if let Ok(text) = std::str::from_utf8(&info_bytes) {
                let _ = parse_local_time(text);
            }

            fs::write(root.join(DIRECTORY_SIZES), &sizes_bytes).unwrap();
            let mut sizes = DirectorySizes::open(&root);
            let folder = root.join(FILES_DIR).join("dir");
            fs::create_dir(&folder).unwrap();
            let _ = sizes.size_of(&folder, &info_path);
            let mut present = HashSet::new();
            present.insert(OsString::from("dir"));
            sizes.save(&present);
        })
        .id("fuzz-trash-info-and-directorysizes")
        .runs(RUNS)
        .failure_dir("none")
        .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
        .check();
    }

    #[test]
    fn batch_cache_trashes_directories_with_one_mount_read() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home-trash");
        let mut batch = TrashBatchCache {
            roots: HashMap::new(),
            parents: HashMap::new(),
            mounts: None,
            home: home.clone(),
            home_dev: dir.path().metadata().ok().map(|m| m.dev()),
            uid: rustix::process::getuid().as_raw(),
        };
        let mut paths = Vec::new();
        for parent in 0..2 {
            let folder = dir.path().join(format!("parent-{parent}"));
            for item in 0..3 {
                let path = folder.join(format!("item-{item}"));
                fs::create_dir_all(&path).unwrap();
                paths.push(path);
            }
        }
        for path in &paths {
            let trashed = trash_noted_cached(path, &mut batch, &|_| Ok(())).unwrap();
            assert!(trashed.is_dir);
            assert!(path.symlink_metadata().is_err());
        }
        assert_eq!(batch.parents.len(), 2);
        assert!(batch.mounts.is_some());
        assert_eq!(batch.roots.len(), 1);
        assert_eq!(names(&home.join(FILES_DIR)).len(), paths.len());
        assert_eq!(names(&home.join(INFO_DIR)).len(), paths.len());
    }

    #[test]
    fn batch_cache_refuses_directories_holding_a_mount() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home-trash");
        let blocked = dir.path().join("blocked");
        let volume = blocked.join("volume");
        fs::create_dir_all(&volume).unwrap();
        let table = MountTable::parse(
            format!("50 1 0:1 / {} rw - ext4 /dev/root rw\n", volume.display()).as_bytes(),
        );
        let mut batch = TrashBatchCache {
            roots: HashMap::new(),
            parents: HashMap::new(),
            mounts: Some(table),
            home,
            home_dev: dir.path().metadata().ok().map(|m| m.dev()),
            uid: rustix::process::getuid().as_raw(),
        };
        let allowed = dir.path().join("allowed");
        fs::create_dir(&allowed).unwrap();
        let refused = trash_noted_cached(&blocked, &mut batch, &|_| Ok(())).unwrap_err();
        assert!(refused.to_string().contains("unmount"), "{refused:#}");
        assert!(blocked.exists());
        assert!(batch.mounts.is_some());
        trash_noted_cached(&allowed, &mut batch, &|_| Ok(())).unwrap();
        assert!(allowed.symlink_metadata().is_err());
    }

    #[test]
    fn batch_cache_reuses_prepared_root_and_caches_unwritable_volume() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home-trash");
        let files: Vec<PathBuf> = (0..5)
            .map(|i| {
                let path = dir.path().join(format!("item-{i}.txt"));
                fs::write(&path, format!("data-{i}")).unwrap();
                path
            })
            .collect();
        let mut batch = TrashBatchCache {
            roots: HashMap::new(),
            parents: HashMap::new(),
            mounts: None,
            home: home.clone(),
            home_dev: dir.path().metadata().ok().map(|m| m.dev()),
            uid: rustix::process::getuid().as_raw(),
        };
        for file in &files {
            trash_noted_cached(file, &mut batch, &|_| Ok(())).unwrap();
        }
        assert_eq!(batch.roots.len(), 1);
        assert_eq!(names(&home.join(FILES_DIR)).len(), 5);
        assert_eq!(names(&home.join(INFO_DIR)).len(), 5);

        let locked_vol = dir.path().join("locked-vol");
        fs::create_dir(&locked_vol).unwrap();
        let other_home = dir.path().join("other-trash");
        fs::set_permissions(&locked_vol, fs::Permissions::from_mode(0o555)).unwrap();
        if dir.path().metadata().unwrap().uid() != 0 {
            let mut volume_batch = TrashBatchCache {
                roots: HashMap::new(),
                parents: HashMap::new(),
                mounts: None,
                home: other_home,
                home_dev: dir.path().metadata().ok().map(|m| m.dev() + 1),
                uid: rustix::process::getuid().as_raw(),
            };
            let first_err = volume_batch.prepare_for(&locked_vol).err().unwrap();
            assert!(first_err.is::<NoTrash>(), "{first_err:#}");
            let second_err = volume_batch.prepare_for(&locked_vol).err().unwrap();
            assert!(second_err.is::<NoTrash>(), "{second_err:#}");
        }
        fs::set_permissions(&locked_vol, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn batch_cache_reports_missing_source_without_masking_as_no_trash() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home-trash");
        let mut batch = TrashBatchCache {
            roots: HashMap::new(),
            parents: HashMap::new(),
            mounts: None,
            home,
            home_dev: dir.path().metadata().ok().map(|m| m.dev()),
            uid: rustix::process::getuid().as_raw(),
        };
        let missing = dir.path().join("missing.txt");
        let err = trash_noted_cached(&missing, &mut batch, &|_| Ok(())).unwrap_err();
        assert!(!err.is::<NoTrash>(), "{err:#}");
    }

    #[test]
    fn empty_in_spares_replaced_targets_and_new_arrivals_while_queued() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let (dir, root, roots) = fixture();
        let first = root.join("files/a");
        let second = root.join("files/b");
        let arrived = root.join("files/c");
        let unrelated = dir.path().join("unrelated");
        fs::write(&first, "one").unwrap();
        fs::write(&second, "two").unwrap();
        fs::write(&unrelated, "keep").unwrap();
        add_info(&root, "a");
        add_info(&root, "b");
        fs::write(root.join("directorysizes"), "3 1 b\n").unwrap();

        let mutated = Arc::new(AtomicBool::new(false));
        let displaced = dir.path().join("displaced");
        let second_path = second.clone();
        let arrived_path = arrived.clone();
        let root_copy = root.clone();
        let ctx = OpContext {
            progress: Some(Arc::new({
                let mutated = mutated.clone();
                move |progress| {
                    if progress.operation == "Empty Trash" && !mutated.swap(true, Ordering::Relaxed)
                    {
                        fs::rename(&second_path, &displaced).unwrap();
                        fs::write(&second_path, "replacement").unwrap();
                        fs::write(&arrived_path, "new arrival").unwrap();
                        add_info(&root_copy, "c");
                    }
                }
            })),
            ..Default::default()
        };

        let report = empty_in(&roots, &ctx);
        assert!(mutated.load(Ordering::Relaxed));
        assert_eq!(report.succeeded, 1);
        assert_eq!(report.items, 1);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].0, second);
        assert!(report.failed[0].1.contains(crate::operations::CHANGED));
        assert!(!first.exists());
        assert!(!root.join("info/a.trashinfo").exists());
        assert_eq!(fs::read(&second).unwrap(), b"replacement");
        assert!(root.join("info/b.trashinfo").exists());
        assert_eq!(fs::read(&arrived).unwrap(), b"new arrival");
        assert!(root.join("info/c.trashinfo").exists());
        assert!(root.join("directorysizes").exists());
        assert_eq!(fs::read(&unrelated).unwrap(), b"keep");
    }

    #[test]
    fn cancelling_inside_a_trashed_folder_preserves_the_rest_for_retry() {
        use std::sync::Arc;
        use std::sync::atomic::Ordering;

        let (_dir, root, roots) = fixture();
        let folder = root.join("files/tree");
        fs::create_dir(&folder).unwrap();
        add_info(&root, "tree");
        for n in 0..REMOVALS_PER_REPORT * 4 {
            fs::write(folder.join(n.to_string()), "content").unwrap();
        }
        let mut ctx = OpContext::default();
        let cancel = ctx.cancel.clone();
        ctx.progress = Some(Arc::new(move |progress| {
            if progress.done_items >= REMOVALS_PER_REPORT {
                cancel.store(true, Ordering::Relaxed);
            }
        }));
        let report = empty_in(&roots, &ctx);
        assert!(report.cancelled && report.failed.is_empty());
        assert_eq!(
            fs::read_dir(&folder).unwrap().count() as u64,
            REMOVALS_PER_REPORT * 3
        );
        assert!(root.join("info/tree.trashinfo").exists());
        let retry = empty_in(&roots, &OpContext::default());
        assert!(retry.ok());
        assert!(!folder.exists());
        assert!(!root.join("info/tree.trashinfo").exists());
    }

    #[test]
    fn empty_in_reports_suspended_instead_of_cancelled() {
        let (_dir, root, roots) = fixture();
        let item = root.join("files/a");
        fs::write(&item, "one").unwrap();
        add_info(&root, "a");
        let ctx = OpContext::default();
        ctx.suspended
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let report = empty_in(&roots, &ctx);
        assert!(report.suspended);
        assert!(!report.cancelled);
        assert_eq!(report.succeeded, 0);
        assert_eq!(report.items, 0);
        assert!(report.failed.is_empty());
        assert!(item.exists());
        assert!(root.join("info/a.trashinfo").exists());
    }

    #[test]
    fn remove_in_rejects_missing_or_replaced_confirmed_targets_without_chmod() {
        use rustix::fs::{Mode, OFlags, openat};
        use std::os::unix::fs::PermissionsExt;

        let (dir, root, _roots) = fixture();
        let files_fd = openat(
            rustix::fs::CWD,
            root.join("files"),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        let ctx = OpContext::default();

        let missing = root.join("files/vanished");
        fs::write(&missing, "x").unwrap();
        let missing_target = DeleteTarget::local(missing.clone()).unwrap();
        fs::remove_file(&missing).unwrap();
        let mut sweep = Sweep::new(&ctx, "Delete", std::iter::once(missing.as_path())).forced();
        let err = remove_in(
            &files_fd,
            OsStr::new("vanished"),
            &missing,
            &[],
            &mut sweep,
            Some(&missing_target),
            false,
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);

        let locked = root.join("files/locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let locked_target = DeleteTarget::local(locked.clone()).unwrap();
        let orig_locked = root.join("files/orig-locked");
        fs::rename(&locked, &orig_locked).unwrap();
        let replacement = root.join("files/locked");
        let victim = dir.path().join("victim");
        fs::create_dir(&victim).unwrap();
        fs::set_permissions(&victim, fs::Permissions::from_mode(0o555)).unwrap();
        std::os::unix::fs::symlink(&victim, &replacement).unwrap();
        let mut sweep = Sweep::new(&ctx, "Delete", std::iter::once(locked.as_path())).forced();
        let err = remove_in(
            &files_fd,
            OsStr::new("locked"),
            &locked,
            &[],
            &mut sweep,
            Some(&locked_target),
            false,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains(crate::operations::CHANGED),
            "{err}"
        );
        assert!(replacement.symlink_metadata().unwrap().is_symlink());
        assert_eq!(
            victim.symlink_metadata().unwrap().permissions().mode() & 0o777,
            0o555
        );
        fs::remove_file(&replacement).unwrap();
        fs::create_dir(&replacement).unwrap();
        fs::set_permissions(&replacement, fs::Permissions::from_mode(0o555)).unwrap();
        let err = remove_in(
            &files_fd,
            OsStr::new("locked"),
            &locked,
            &[],
            &mut sweep,
            Some(&locked_target),
            false,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains(crate::operations::CHANGED),
            "{err}"
        );
        assert_eq!(
            replacement.symlink_metadata().unwrap().permissions().mode() & 0o777,
            0o555
        );
        fs::set_permissions(&replacement, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&victim, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&orig_locked, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn move_restored_rejects_a_target_replaced_before_rename() {
        let (dir, root, _roots) = fixture();
        let orig = dir.path().join("note.txt");
        fs::write(&orig, "original").unwrap();
        let item = trash_one_at(&orig, &root).unwrap();
        let stale = DeleteTarget::local(item.trashed_path.clone()).unwrap();
        fs::rename(&item.trashed_path, dir.path().join("saved")).unwrap();
        fs::write(&item.trashed_path, "impostor").unwrap();
        let err = move_restored(
            &item.trashed_path,
            &orig,
            None,
            Some(&stale),
            &|_| Ok(()),
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains(crate::operations::CHANGED),
            "{err}"
        );
        assert!(!orig.exists());
        assert_eq!(fs::read(&item.trashed_path).unwrap(), b"impostor");
    }

    #[test]
    fn restore_items_rejects_a_replaced_file_even_with_the_same_original_path() {
        let (dir, root, _roots) = fixture();
        let orig = dir.path().join("note.txt");
        fs::write(&orig, "original").unwrap();
        let item = trash_one_at(&orig, &root).unwrap();
        fs::rename(&item.trashed_path, dir.path().join("saved")).unwrap();
        fs::write(&item.trashed_path, "impostor").unwrap();
        let report = restore_items(std::slice::from_ref(&item), &OpContext::default());
        assert_eq!(report.succeeded, 0);
        assert_eq!(report.items, 0);
        assert!(report.restored.is_empty());
        assert!(report.moved.is_empty());
        assert!(report.created.is_empty());
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].0, item.trashed_path);
        assert!(report.failed[0].1.contains("another item"));
        assert!(!orig.exists());
        assert_eq!(fs::read(&item.trashed_path).unwrap(), b"impostor");
    }

    #[test]
    fn resumed_delete_checked_rejects_replacement_and_cleans_only_missing() {
        let (dir, root, roots) = fixture();
        let missing = root.join("files/missing");
        let replaced = root.join("files/replaced");
        fs::write(&missing, "one").unwrap();
        fs::write(&replaced, "two").unwrap();
        add_info(&root, "missing");
        add_info(&root, "replaced");
        let targets = [
            DeleteTarget::local(missing.clone()).unwrap(),
            DeleteTarget::local(replaced.clone()).unwrap(),
        ];
        fs::remove_file(&missing).unwrap();
        fs::rename(&replaced, dir.path().join("displaced")).unwrap();
        fs::write(&replaced, "new arrival").unwrap();
        let report = delete_checked(
            &roots,
            targets.iter().map(|t| (&t.path, Some(t))),
            &OpContext::default(),
            true,
        );
        assert_eq!(report.succeeded, 1);
        assert_eq!(report.items, 1);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].0, replaced);
        assert!(report.failed[0].1.contains(crate::operations::CHANGED));
        assert!(!root.join("info/missing.trashinfo").exists());
        assert_eq!(fs::read(&replaced).unwrap(), b"new arrival");
        assert!(root.join("info/replaced.trashinfo").exists());
    }
}
