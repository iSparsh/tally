use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use chrono::{Local, TimeZone};
use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};

use crate::entry::Entry;
use crate::location::Location;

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
    out.sort_by(|a, b| b.modified.cmp(&a.modified));
    Ok(out)
}

pub fn list_items() -> Result<Vec<TrashItem>> {
    let mut out = Vec::new();
    let mut roots: Vec<PathBuf> = vec![home_trash()];
    for mount in mounted_trash_dirs() {
        if !roots.contains(&mount) {
            roots.push(mount);
        }
    }
    for root in roots {
        let files = root.join("files");
        let info = root.join("info");
        let Ok(read) = fs::read_dir(&info) else {
            continue;
        };
        for item in read.flatten() {
            let info_path = item.path();
            if info_path.extension().and_then(|e| e.to_str()) != Some("trashinfo") {
                continue;
            }
            let Some(name) = info_path.file_stem() else {
                continue;
            };
            let trashed_path = files.join(name);
            match parse_info(&info_path) {
                Ok(meta) => {
                    let is_dir = trashed_path
                        .symlink_metadata()
                        .map(|m| m.is_dir())
                        .unwrap_or(false);
                    let size = if is_dir {
                        directory_size(&trashed_path).unwrap_or(0)
                    } else {
                        trashed_path.metadata().map(|m| m.len()).unwrap_or(0)
                    };
                    out.push(TrashItem {
                        trashed_path,
                        info_path,
                        original_path: meta.path,
                        deleted_at: meta.deleted_at,
                        is_dir,
                        size,
                    });
                }
                Err(_) => {
                    let _ = fs::remove_file(&info_path);
                }
            }
        }
    }
    Ok(out)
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

pub fn empty() -> Result<EmptyReport> {
    let mut report = EmptyReport::default();
    for root in all_trash_roots() {
        for dir in ["files", "info"] {
            let path = root.join(dir);
            let Ok(read) = fs::read_dir(&path) else {
                continue;
            };
            for entry in read.flatten() {
                let p = entry.path();
                let result = if p.symlink_metadata().map(|m| m.is_dir()).unwrap_or(false) {
                    fs::remove_dir_all(&p)
                } else {
                    fs::remove_file(&p)
                };
                match result {
                    Ok(()) => report.removed += 1,
                    Err(e) => report.errors.push(format!("{}: {e}", p.display())),
                }
            }
        }
    }
    Ok(report)
}

#[derive(Default, Debug)]
pub struct EmptyReport {
    pub removed: usize,
    pub errors: Vec<String>,
}

pub fn delete_permanently(paths: &[PathBuf]) -> Result<usize> {
    let mut removed = 0;
    for path in paths {
        let meta = path.symlink_metadata()?;
        if meta.is_dir() {
            fs::remove_dir_all(path)?;
        } else {
            fs::remove_file(path)?;
        }
        removed += 1;
    }
    Ok(removed)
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
        let shared = path.join(".Trash").join(uid.to_string());
        if shared.is_dir() {
            out.push(shared);
        } else {
            let private = path.join(format!(".Trash-{uid}"));
            if private.is_dir() {
                out.push(private);
            }
        }
    }
    out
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
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                total += meta.len();
            }
        }
    }
    Ok(total)
}

pub fn trash_location() -> Location {
    Location::Trash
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
}
