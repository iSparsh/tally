use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use chrono::{Local, TimeZone};
use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};

use crate::entry::Entry;
use crate::operations::{OpContext, OpReport, Progress};

const FILES_DIR: &str = "files";
const INFO_DIR: &str = "info";
const INFO_SUFFIX: &str = ".trashinfo";
const INFO_TEMP_SUFFIX: &str = ".trashinfo.tmp";
const DIRECTORY_SIZES: &str = "directorysizes";
const STICKY_BIT: u32 = 0o1000;
const REMOVABLE_DIR_MODE: u32 = 0o700;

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

#[derive(Clone, Debug)]
pub struct TrashItem {
    pub trashed_path: PathBuf,
    pub info_path: PathBuf,
    pub original_path: PathBuf,
    pub deleted_at: Option<SystemTime>,
    pub is_dir: bool,
    pub size: u64,
}

pub fn home_trash() -> PathBuf {
    if let Some(dir) = std::env::var_os("TALLY_TRASH_DIR") {
        return PathBuf::from(dir);
    }
    dirs::data_dir()
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".local/share"))
        .join("Trash")
}

pub fn list_entries() -> Result<Vec<Entry>> {
    let mut out = Vec::new();
    for item in list_items()? {
        let mut entry = Entry::from_path(&item.trashed_path, true);
        entry.name = item
            .original_path
            .file_name()
            .map_or_else(|| "Trash item".into(), |n| n.to_string_lossy().into_owned());
        entry.raw_name = OsString::from(&entry.name);
        entry.hidden = entry.name.starts_with('.');
        entry.real_path = Some(item.original_path.clone());
        entry.modified = item.deleted_at.or(entry.modified);
        entry.size = item.size;
        entry.kind = if item.is_dir {
            crate::entry::EntryKind::Dir
        } else {
            crate::entry::EntryKind::File
        };
        out.push(entry);
    }
    out.sort_by_key(|entry| std::cmp::Reverse(entry.modified));
    Ok(out)
}

pub fn list_items() -> Result<Vec<TrashItem>> {
    let mut out = Vec::new();
    for root in all_trash_roots() {
        let files = root.join(FILES_DIR);
        let info = root.join(INFO_DIR);
        purge_orphan_infos(&root, false);
        let Ok(read) = fs::read_dir(&files) else {
            continue;
        };
        for item in read.flatten() {
            let name = item.file_name();
            let trashed_path = files.join(&name);
            let info_path = info.join(info_file_name(&name));
            let meta = parse_info(&info_path).ok();
            let is_dir = trashed_path
                .symlink_metadata()
                .map(|m| m.is_dir())
                .unwrap_or(false);
            let size = if is_dir {
                directory_size(&trashed_path).unwrap_or(0)
            } else {
                trashed_path
                    .symlink_metadata()
                    .map(|m| m.len())
                    .unwrap_or(0)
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
            });
        }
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

fn parse_info(path: &Path) -> Result<InfoMeta> {
    let text = fs::read_to_string(path)?;
    let mut original = None;
    let mut deleted = None;
    let mut in_section = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_section = line.eq_ignore_ascii_case("[Trash Info]");
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            match key {
                "Path" => {
                    let decoded = percent_decode_str(value).decode_utf8_lossy();
                    original = Some(PathBuf::from(decoded.into_owned()));
                }
                "DeletionDate" => {
                    deleted = chrono::NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S")
                        .ok()
                        .and_then(|dt| Local.from_local_datetime(&dt).single())
                        .map(SystemTime::from);
                }
                _ => {}
            }
        }
    }
    Ok(InfoMeta {
        path: original.context("trash info has no Path")?,
        deleted_at: deleted,
    })
}

pub fn trash_paths(paths: &[PathBuf]) -> Result<Vec<TrashItem>> {
    let mut done = Vec::new();
    let mut errors = Vec::new();
    for path in paths {
        match trash_one(path) {
            Ok(item) => done.push(item),
            Err(e) => errors.push(format!("{}: {e}", path.display())),
        }
    }
    if done.is_empty() && !errors.is_empty() {
        bail!(errors.join("\n"));
    }
    Ok(done)
}

pub fn trash_one(path: &Path) -> Result<TrashItem> {
    let topdir = topdir_for(path);
    let root = ensure_trash_root(&topdir)?;
    trash_one_at(path, &root)
}

pub fn trash_one_at(path: &Path, root: &Path) -> Result<TrashItem> {
    if !path.exists() && path.symlink_metadata().is_err() {
        bail!("no longer exists");
    }
    let topdir = topdir_for(path);
    let files = root.join("files");
    let info = root.join("info");
    fs::create_dir_all(&files)?;
    fs::create_dir_all(&info)?;
    let base = path.file_name().context("path has no file name")?;
    let (name, info_path) = unique_trash_name(&files, &info, base);
    let trashed_path = files.join(&name);
    let relative = original_relative(path, &topdir);
    let encoded = utf8_percent_encode(&relative.to_string_lossy(), PATH_ENCODE).to_string();
    let stamp = Local::now().format("%Y-%m-%dT%H:%M:%S").to_string();
    let info_text = format!("[Trash Info]\nPath={encoded}\nDeletionDate={stamp}\n");
    let tmp = info_path.with_extension("trashinfo.tmp");
    fs::write(&tmp, info_text)?;
    if let Err(e) = fs::rename(path, &trashed_path) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    fs::rename(&tmp, &info_path)?;
    Ok(TrashItem {
        trashed_path,
        info_path,
        original_path: path.to_path_buf(),
        deleted_at: Some(SystemTime::now()),
        is_dir: path_is_dir(path),
        size: 0,
    })
}

fn path_is_dir(path: &Path) -> bool {
    path.symlink_metadata().map(|m| m.is_dir()).unwrap_or(false)
}

fn unique_trash_name(files: &Path, info: &Path, base: &std::ffi::OsStr) -> (OsString, PathBuf) {
    let mut name = base.to_os_string();
    let mut counter = 1u32;
    loop {
        let trashed = files.join(&name);
        let info_path = info.join(format!("{}.trashinfo", name.to_string_lossy()));
        if trashed.symlink_metadata().is_err() && info_path.symlink_metadata().is_err() {
            return (name, info_path);
        }
        counter += 1;
        let mut candidate = base.to_os_string();
        candidate.push(format!(".{counter}"));
        name = candidate;
    }
}

fn original_relative(path: &Path, topdir: &Path) -> PathBuf {
    path.strip_prefix(topdir)
        .map(Path::to_path_buf)
        .unwrap_or_else(|_| path.to_path_buf())
}

pub fn restore(items: &[TrashItem]) -> Result<usize> {
    let mut restored = 0;
    for item in items {
        let parent = item
            .original_path
            .parent()
            .context("original path has no parent")?;
        if !parent.exists() {
            bail!("{} no longer exists", parent.display());
        }
        let target = unique_restore_path(&item.original_path);
        fs::rename(&item.trashed_path, &target)
            .with_context(|| format!("restoring {}", item.trashed_path.display()))?;
        let _ = fs::remove_file(&item.info_path);
        restored += 1;
    }
    Ok(restored)
}

fn unique_restore_path(wanted: &Path) -> PathBuf {
    if wanted.symlink_metadata().is_err() {
        return wanted.to_path_buf();
    }
    let parent = wanted.parent().unwrap_or_else(|| Path::new("/"));
    let stem = wanted
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let ext = wanted
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    for i in 2.. {
        let candidate = parent.join(format!("{stem} ({i}){ext}"));
        if candidate.symlink_metadata().is_err() {
            return candidate;
        }
    }
    wanted.to_path_buf()
}

pub fn restore_entry(entry: &Entry) -> Result<()> {
    let info_path = find_info_for(&entry.path)?;
    let meta = parse_info(&info_path)?;
    let parent = meta.path.parent().context("original path has no parent")?;
    fs::create_dir_all(parent).ok();
    let target = unique_restore_path(&meta.path);
    fs::rename(&entry.path, &target)?;
    let _ = fs::remove_file(&info_path);
    Ok(())
}

pub fn find_info_for(trashed: &Path) -> Result<PathBuf> {
    let parent = trashed
        .parent()
        .and_then(Path::parent)
        .context("not inside a Trash folder")?;
    let name = trashed.file_name().context("no name")?;
    let info = parent
        .join("info")
        .join(format!("{}.trashinfo", name.to_string_lossy()));
    if info.exists() {
        Ok(info)
    } else {
        bail!("trash info is missing")
    }
}

pub fn delete_items(paths: &[PathBuf], ctx: &OpContext) -> OpReport {
    delete_items_in(&all_trash_roots(), paths, ctx)
}

fn delete_items_in(roots: &[PathBuf], paths: &[PathBuf], ctx: &OpContext) -> OpReport {
    let mut report = OpReport {
        operation: "Delete".into(),
        ..OpReport::default()
    };
    let total = paths.len() as u64;
    for path in paths {
        if !ctx.wait_here() {
            report.cancelled = true;
            break;
        }
        report_progress(ctx, "Delete", path, report.items, total);
        match remove_trashed(roots, path) {
            Ok(()) => {
                report.succeeded += 1;
                report.items += 1;
            }
            Err(e) => report.failed.push((path.clone(), format!("{e:#}"))),
        }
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
    let mut work: Vec<PathBuf> = Vec::new();
    for root in roots {
        let Ok(read) = fs::read_dir(root.join(FILES_DIR)) else {
            continue;
        };
        work.extend(read.flatten().map(|e| e.path()));
    }
    let total = work.len() as u64;
    for path in &work {
        if !ctx.wait_here() {
            report.cancelled = true;
            return report;
        }
        report_progress(ctx, "Empty Trash", path, report.items, total);
        match remove_trashed(roots, path) {
            Ok(()) => {
                report.succeeded += 1;
                report.items += 1;
            }
            Err(e) => report.failed.push((path.clone(), format!("{e:#}"))),
        }
    }
    for root in roots {
        report.succeeded += purge_orphan_infos(root, true);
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

fn locate_trashed(roots: &[PathBuf], path: &Path) -> Result<(PathBuf, OsString)> {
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
    roots
        .iter()
        .find(|root| fs::canonicalize(root.join(FILES_DIR)).is_ok_and(|c| c == files))
        .map(|root| (root.clone(), name.to_os_string()))
        .ok_or_else(outside)
}

fn remove_trashed(roots: &[PathBuf], path: &Path) -> Result<()> {
    let (root, name) = locate_trashed(roots, path)?;
    let target = root.join(FILES_DIR).join(&name);
    remove_ignoring_missing(&target)
        .with_context(|| format!("could not remove {}", name.to_string_lossy()))?;
    match fs::remove_file(root.join(INFO_DIR).join(info_file_name(&name))) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    forget_directory_size(&root, &name);
    Ok(())
}

fn remove_ignoring_missing(path: &Path) -> io::Result<()> {
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let result = if meta.is_dir() {
        fs::remove_dir_all(path).or_else(|e| {
            if e.kind() != io::ErrorKind::PermissionDenied {
                return Err(e);
            }
            make_removable(path);
            fs::remove_dir_all(path)
        })
    } else {
        fs::remove_file(path)
    };
    match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn make_removable(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if fs::set_permissions(dir, fs::Permissions::from_mode(REMOVABLE_DIR_MODE)).is_err() {
        return;
    }
    let Ok(read) = fs::read_dir(dir) else {
        return;
    };
    for entry in read.flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            make_removable(&entry.path());
        }
    }
}

fn purge_orphan_infos(root: &Path, include_temp: bool) -> usize {
    let files = root.join(FILES_DIR);
    let Ok(read) = fs::read_dir(root.join(INFO_DIR)) else {
        return 0;
    };
    let mut removed = 0;
    for entry in read.flatten() {
        let file_name = entry.file_name();
        let file_name = file_name.to_string_lossy();
        let stem = file_name.strip_suffix(INFO_SUFFIX).or_else(|| {
            include_temp
                .then(|| file_name.strip_suffix(INFO_TEMP_SUFFIX))
                .flatten()
        });
        let Some(stem) = stem else { continue };
        let missing = matches!(
            files.join(stem).symlink_metadata(),
            Err(e) if e.kind() == io::ErrorKind::NotFound
        );
        if missing && fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn forget_directory_size(root: &Path, name: &OsStr) {
    let cache = root.join(DIRECTORY_SIZES);
    let Ok(text) = fs::read_to_string(&cache) else {
        return;
    };
    let wanted = name.to_string_lossy();
    let kept: Vec<&str> = text
        .lines()
        .filter(|line| {
            line.splitn(3, ' ')
                .nth(2)
                .is_none_or(|encoded| percent_decode_str(encoded).decode_utf8_lossy() != wanted)
        })
        .collect();
    if kept.len() == text.lines().count() {
        return;
    }
    let tmp = cache.with_extension("tmp");
    let body = kept.iter().map(|l| format!("{l}\n")).collect::<String>();
    if fs::write(&tmp, body).is_err() || fs::rename(&tmp, &cache).is_err() {
        let _ = fs::remove_file(&tmp);
        let _ = fs::remove_file(&cache);
    }
}

pub fn ensure_trash_root(topdir: &Path) -> Result<PathBuf> {
    if topdir == dirs::data_dir().unwrap_or_default()
        || topdir == Path::new("/")
        || is_home_fs(topdir)
    {
        let home = home_trash();
        fs::create_dir_all(home.join("files"))?;
        fs::create_dir_all(home.join("info"))?;
        return Ok(home);
    }
    let uid = unsafe { libc::getuid() };
    let shared = topdir.join(".Trash");
    if shared.is_dir() {
        let candidate = shared.join(uid.to_string());
        if fs::create_dir_all(&candidate).is_ok() {
            return Ok(candidate);
        }
    }
    let private = topdir.join(format!(".Trash-{uid}"));
    fs::create_dir_all(private.join("files"))?;
    fs::create_dir_all(private.join("info"))?;
    Ok(private)
}

fn is_home_fs(topdir: &Path) -> bool {
    dirs::home_dir()
        .is_some_and(|home| topdir == home || topdir.starts_with(&home) || home.starts_with(topdir))
}

pub fn topdir_for(path: &Path) -> PathBuf {
    let Some(meta) = path.symlink_metadata().ok() else {
        return PathBuf::from("/");
    };
    #[cfg(unix)]
    let dev = {
        use std::os::unix::fs::MetadataExt;
        meta.dev()
    };
    #[cfg(not(unix))]
    let dev = 0;
    let mut current = if meta.is_dir() {
        path.to_path_buf()
    } else {
        path.parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("/"))
    };
    loop {
        let Some(parent) = current.parent() else {
            return current;
        };
        let same = parent
            .symlink_metadata()
            .map(|m| {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    m.dev() == dev
                }
                #[cfg(not(unix))]
                {
                    let _ = m;
                    true
                }
            })
            .unwrap_or(false);
        if !same {
            return current;
        }
        current = parent.to_path_buf();
    }
}

fn mounted_trash_dirs() -> Vec<PathBuf> {
    let uid = unsafe { libc::getuid() };
    let mut out = Vec::new();
    let Ok(text) = fs::read_to_string("/proc/self/mounts") else {
        return out;
    };
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let _dev = parts.next();
        let Some(mount) = parts.next() else { continue };
        let mount = mount.replace("\\040", " ");
        let path = PathBuf::from(mount);
        let top = path.join(".Trash");
        let shared = top.join(uid.to_string());
        if sticky_real_dir(&top) && real_dir(&shared) {
            out.push(shared);
        } else {
            let private = path.join(format!(".Trash-{uid}"));
            if real_dir(&private) {
                out.push(private);
            }
        }
    }
    out
}

fn real_dir(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| m.is_dir())
}

fn sticky_real_dir(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.symlink_metadata()
        .is_ok_and(|m| m.is_dir() && m.permissions().mode() & STICKY_BIT != 0)
}

fn all_trash_roots() -> Vec<PathBuf> {
    let mut roots = vec![home_trash()];
    roots.extend(mounted_trash_dirs());
    roots.sort();
    roots.dedup();
    roots
}

fn directory_size(path: &Path) -> Result<u64> {
    let mut total = 0;
    for entry in walkdir::WalkDir::new(path)
        .follow_links(false)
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

    fn fixture() -> (tempfile::TempDir, PathBuf, Vec<PathBuf>) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Trash");
        fs::create_dir_all(root.join("files")).unwrap();
        fs::create_dir_all(root.join("info")).unwrap();
        let roots = vec![root.clone()];
        (dir, root, roots)
    }

    fn add_info(root: &Path, name: &str) {
        fs::write(
            root.join("info").join(format!("{name}.trashinfo")),
            "[Trash Info]\nPath=/tmp/x\nDeletionDate=2024-01-01T00:00:00\n",
        )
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
        fs::write(root.join("directorysizes"), "5 1 d\n").unwrap();
        let report = empty_in(&roots, &OpContext::default());
        assert!(report.ok());
        assert!(names(&root.join("files")).is_empty());
        assert!(names(&root.join("info")).is_empty());
        assert!(root.join("files").is_dir() && root.join("info").is_dir());
        assert!(!root.join("directorysizes").exists());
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
}
