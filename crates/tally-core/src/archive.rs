mod pack;
pub(crate) use pack::Saved;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};

use crate::entry::{Entry, system_time_from_unix};
use crate::journal::Journal;
use crate::listing::ListOptions;
use crate::location::ArchiveLocation;
use crate::operations::draft::{self, Draft, Spot};
use crate::operations::{CopyRecord, OpContext, OpReport};

pub const MAX_EXTRACT_BYTES: u64 = 8 << 30;
pub const MAX_ENTRIES: u64 = 100_000;
pub const MAX_EXPANSION_RATIO: u64 = 1000;
pub const MIN_EXPANSION_ALLOWANCE: u64 = 256 << 20;
pub const SCAN_MAX_BYTES: u64 = 2 * MAX_EXTRACT_BYTES;
pub const SCAN_MAX_TIME: Duration = Duration::from_secs(30 * 60);
pub const LIST_MAX_BYTES: u64 = 4 << 30;
pub const LIST_MAX_TIME: Duration = Duration::from_secs(30);
pub const XZ_MEMORY_LIMIT: u64 = 256 << 20;
pub const ZSTD_WINDOW_LOG_MAX: u32 = 27;
pub const TEMP_MEMBER_MAX_BYTES: u64 = 2 << 30;
pub const NESTED_ARCHIVE_DEPTH: u32 = 3;
pub const SEVEN_LIST_TIMEOUT: Duration = Duration::from_secs(30);
pub const SEVEN_LIST_BYTES: usize = 64 << 20;
pub const SEVEN_EXTRACT_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const SEVEN_POLL: Duration = Duration::from_millis(250);
const REPORT_BYTES: u64 = 4 << 20;
const SEVEN_SIZE_CHECK: Duration = Duration::from_millis(500);
const SEVEN_CHECK_REST: u32 = 20;
pub const PASSWORD_NEEDED: &str = "This archive needs a password";
const CATALOGS_KEPT: usize = 16;
const TEMP_PREFIX: &str = "tally-extract";
const TEMP_MEMBER_PREFIX: &str = "member";
const SEVEN_ERROR: &str = "ERROR: ";
const SEVEN_STOPPED: &str = "System ERROR:";
const SEVEN_SEPARATOR: &str = " : ";
const NAMED_DIR: &str = ".tally-named";
const NOTED_ENTRIES: usize = 64;
const NOTED_BYTES: u64 = 16 << 20;
const COPY_CHUNK: usize = 64 * 1024;
const MAX_LINK_HOPS: u32 = 40;
const SIGNATURE_REACH: u64 = 262;
const SIGNATURES: [(usize, &[u8], ArchiveFormat); 5] = [
    (0, b"PK\x03\x04", ArchiveFormat::Zip),
    (0, b"PK\x05\x06", ArchiveFormat::Zip),
    (0, b"7z\xbc\xaf\x27\x1c", ArchiveFormat::SevenZip),
    (0, b"Rar!\x1a\x07", ArchiveFormat::Rar),
    (257, b"ustar", ArchiveFormat::Tar),
];
const UNSAFE_PATH: &str = "the archive contains an unsafe path";
const LINK_OUTSIDE: &str = "the link points outside the folder";
const LINK_TARGET_MAX: u64 = 4096;
const FILE_MODE_KEEP: u32 = 0o755;
const FILE_MODE_FLOOR: u32 = 0o600;
const FOLDER_IN_WAY: &str = "a folder is in the way";
const RUNS_AS_OWNER: u32 = 0o6000;
const DEFAULT_FILE_MODE: u32 = 0o644;
const DEFAULT_FOLDER_MODE: u32 = 0o755;
const S_IFMT: u32 = 0o170000;
const S_IFREG: u32 = 0o100000;
const S_IFLNK: u32 = 0o120000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ArchiveFormat {
    Zip,
    Tar,
    TarGz,
    TarBz2,
    TarXz,
    TarZst,
    SevenZip,
    Rar,
    Gzip,
    Bzip2,
    Xz,
    Zstd,
}

impl ArchiveFormat {
    pub fn label(self) -> &'static str {
        match self {
            ArchiveFormat::Zip => "ZIP",
            ArchiveFormat::Tar => "TAR",
            ArchiveFormat::TarGz => "TAR.GZ",
            ArchiveFormat::TarBz2 => "TAR.BZ2",
            ArchiveFormat::TarXz => "TAR.XZ",
            ArchiveFormat::TarZst => "TAR.ZST",
            ArchiveFormat::SevenZip => "7Z",
            ArchiveFormat::Rar => "RAR",
            ArchiveFormat::Gzip => "GZ",
            ArchiveFormat::Bzip2 => "BZ2",
            ArchiveFormat::Xz => "XZ",
            ArchiveFormat::Zstd => "ZST",
        }
    }

    pub fn is_tar(self) -> bool {
        matches!(
            self,
            ArchiveFormat::Tar
                | ArchiveFormat::TarGz
                | ArchiveFormat::TarBz2
                | ArchiveFormat::TarXz
                | ArchiveFormat::TarZst
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Compression {
    Fast,
    Balanced,
    Maximum,
    None,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Member {
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub encrypted: bool,
    pub index: usize,
}

#[derive(Clone, Debug)]
pub struct Catalog {
    pub source: PathBuf,
    pub format: ArchiveFormat,
    pub members: Vec<Member>,
    pub files: usize,
    pub modified: Option<SystemTime>,
    pub compressed_size: u64,
    pub encrypted: bool,
}

struct Kept {
    modified: Option<SystemTime>,
    len: u64,
    catalog: Arc<Catalog>,
    used: Instant,
}

type CatalogCache = HashMap<PathBuf, Kept>;

static RECOGNISED: OnceLock<Mutex<HashMap<PathBuf, ArchiveFormat>>> = OnceLock::new();
static CACHE: OnceLock<Mutex<CatalogCache>> = OnceLock::new();

pub fn format_for(path: &Path) -> Option<ArchiveFormat> {
    named_format(path).or_else(|| recognised().get(path).copied())
}

fn recognised() -> std::sync::MutexGuard<'static, HashMap<PathBuf, ArchiveFormat>> {
    RECOGNISED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

pub fn recognise(path: &Path) -> Option<ArchiveFormat> {
    if let Some(format) = named_format(path) {
        return Some(format);
    }
    if crate::xdg::filename_mime(path).is_some() || !path.is_file() {
        return None;
    }
    let mut head = Vec::new();
    File::open(path)
        .ok()?
        .take(SIGNATURE_REACH)
        .read_to_end(&mut head)
        .ok()?;
    let found = SIGNATURES
        .iter()
        .find(|(at, bytes, _)| head.get(*at..).is_some_and(|rest| rest.starts_with(bytes)))
        .map(|&(_, _, format)| format);
    match found {
        Some(format) => recognised().insert(path.to_path_buf(), format),
        None => recognised().remove(path),
    };
    found
}

fn named_format(path: &Path) -> Option<ArchiveFormat> {
    let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
    Some(if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        ArchiveFormat::TarGz
    } else if name.ends_with(".tar.bz2") || name.ends_with(".tbz2") || name.ends_with(".tbz") {
        ArchiveFormat::TarBz2
    } else if name.ends_with(".tar.xz") || name.ends_with(".txz") {
        ArchiveFormat::TarXz
    } else if name.ends_with(".tar.zst") || name.ends_with(".tzst") {
        ArchiveFormat::TarZst
    } else if name.ends_with(".tar") {
        ArchiveFormat::Tar
    } else if name.ends_with(".zip") {
        ArchiveFormat::Zip
    } else if name.ends_with(".7z") {
        ArchiveFormat::SevenZip
    } else if name.ends_with(".rar") {
        ArchiveFormat::Rar
    } else if name.ends_with(".gz") {
        ArchiveFormat::Gzip
    } else if name.ends_with(".bz2") {
        ArchiveFormat::Bzip2
    } else if name.ends_with(".xz") {
        ArchiveFormat::Xz
    } else if name.ends_with(".zst") {
        ArchiveFormat::Zstd
    } else {
        return None;
    })
}

pub fn catalog(path: &Path) -> Result<Arc<Catalog>> {
    catalog_with_password(path, None)
}

pub fn cached_catalog(path: &Path) -> Option<Arc<Catalog>> {
    let mut cache = CACHE.get()?.lock().ok()?;
    let kept = cache.get_mut(path)?;
    kept.used = Instant::now();
    Some(kept.catalog.clone())
}

pub fn catalog_with_password(path: &Path, password: Option<&str>) -> Result<Arc<Catalog>> {
    let modified = path.metadata().and_then(|m| m.modified()).ok();
    let len = path.metadata().map(|m| m.len()).unwrap_or(0);
    if password.is_some() {
        return read_catalog(path, modified, password).map(Arc::new);
    }
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(kept) = cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_mut(path)
        && kept.modified == modified
        && kept.len == len
    {
        kept.used = Instant::now();
        return Ok(kept.catalog.clone());
    }
    let catalog = Arc::new(read_catalog(path, modified, password)?);
    let kept = Kept {
        modified,
        len,
        catalog: catalog.clone(),
        used: Instant::now(),
    };
    let mut cache = cache.lock().unwrap_or_else(PoisonError::into_inner);
    cache.insert(path.to_path_buf(), kept);
    if cache.len() > CATALOGS_KEPT
        && let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, kept)| kept.used)
            .map(|(path, _)| path.clone())
    {
        cache.remove(&oldest);
    }
    Ok(catalog)
}

fn read_catalog(
    path: &Path,
    modified: Option<SystemTime>,
    password: Option<&str>,
) -> Result<Catalog> {
    let format = recognise(path).context("not an archive")?;
    let compressed_size = path.metadata().map(|m| m.len()).unwrap_or(0);
    let members = match format {
        ArchiveFormat::Zip
        | ArchiveFormat::Tar
        | ArchiveFormat::TarGz
        | ArchiveFormat::TarBz2
        | ArchiveFormat::TarXz
        | ArchiveFormat::TarZst => {
            let mut members = crate::worker::archive_members(path, format)?;
            if format == ArchiveFormat::Zip {
                for member in &mut members {
                    member.modified = member.modified.and_then(wall_clock_here);
                }
            }
            members
        }
        ArchiveFormat::Gzip | ArchiveFormat::Bzip2 | ArchiveFormat::Xz | ArchiveFormat::Zstd => {
            let name = name_without_suffix(path);
            vec![Member {
                path: name,
                is_dir: false,
                size: 0,
                modified,
                encrypted: false,
                index: 0,
            }]
        }
        ArchiveFormat::SevenZip | ArchiveFormat::Rar => read_seven(path, password)?,
    };
    let encrypted = members.iter().any(|m| m.encrypted);
    Ok(Catalog {
        source: path.to_path_buf(),
        format,
        files: members.iter().filter(|m| !m.is_dir).count(),
        members,
        modified,
        compressed_size,
        encrypted,
    })
}

fn name_without_suffix(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    for suffix in [".gz", ".bz2", ".xz", ".zst"] {
        if let Some(stem) = name.strip_suffix(suffix) {
            return stem.to_string();
        }
    }
    name
}

pub fn folder_name(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (stem, _) = name.rsplit_once('.').unwrap_or((&name, ""));
    let bare = if format_for(path).is_some_and(ArchiveFormat::is_tar)
        && stem.to_ascii_lowercase().ends_with(".tar")
    {
        &stem[..stem.len() - ".tar".len()]
    } else {
        stem
    };
    if bare.is_empty() {
        "Extracted".into()
    } else {
        bare.into()
    }
}

pub fn read_members(file: File, format: ArchiveFormat) -> Result<Vec<Member>> {
    match format {
        ArchiveFormat::Zip => read_zip(file),
        f if f.is_tar() => read_tar(file, f),
        _ => bail!("this archive is listed by 7-Zip"),
    }
}

fn is_zip_folder(entry: &zip::read::ZipFile<'_, impl Read>) -> bool {
    let plain = entry
        .unix_mode()
        .is_some_and(|mode| mode & S_IFMT == S_IFREG);
    entry.is_dir() && (entry.name_raw().ends_with(b"/") || !plain)
}

fn read_zip(file: File) -> Result<Vec<Member>> {
    let mut archive = zip::ZipArchive::new(BufReader::new(file))?;
    if archive.len() as u64 > MAX_ENTRIES {
        bail!("the archive has too many files to list");
    }
    let mut out = Vec::new();
    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i)?;
        let name = entry.name()?.into_owned();
        if name.is_empty() {
            continue;
        }
        out.push(Member {
            is_dir: is_zip_folder(&entry),
            path: normalize_member(&name),
            size: entry.size(),
            modified: entry
                .last_modified()
                .and_then(zip_wall_clock)
                .map(|at| at.and_utc().into()),
            encrypted: entry.encrypted(),
            index: i,
        });
    }
    Ok(out)
}

fn tar_members<R: Read>(entries: io::Result<tar::Entries<'_, R>>) -> Result<Vec<Member>> {
    let mut out = Vec::new();
    for (i, entry) in entries?.enumerate() {
        if i as u64 >= MAX_ENTRIES {
            bail!("the archive has too many files to list");
        }
        let entry = entry?;
        let header = entry.header();
        let path = entry.path()?.to_string_lossy().into_owned();
        if path.is_empty() {
            continue;
        }
        let modified = header
            .mtime()
            .ok()
            .and_then(|s| system_time_from_unix(s as i64));
        out.push(Member {
            is_dir: header.entry_type().is_dir(),
            path: normalize_member(&path),
            size: header.size().unwrap_or(0),
            modified,
            encrypted: false,
            index: i,
        });
    }
    Ok(out)
}

fn read_tar(file: File, format: ArchiveFormat) -> Result<Vec<Member>> {
    if format == ArchiveFormat::Tar {
        let reader = SeekGuard::new(file, LIST_MAX_BYTES, LIST_MAX_TIME)?;
        let mut archive = tar::Archive::new(reader);
        return tar_members(archive.entries_with_seek());
    }
    let reader = stream_from(file, format, LIST_MAX_BYTES, LIST_MAX_TIME)?;
    let mut archive = tar::Archive::new(reader);
    tar_members(archive.entries())
}

fn read_seven(path: &Path, password: Option<&str>) -> Result<Vec<Member>> {
    let Some(seven) = seven_tool() else {
        bail!("7-Zip is needed to open this archive");
    };
    let mut command = std::process::Command::new(seven);
    command.arg("l").arg("-slt");
    if password.is_none() {
        command.arg("-p");
    }
    command.arg("--").arg(path);
    let output = crate::process::run_with_input(
        &mut command,
        &crate::process::Limits::default(),
        SEVEN_LIST_TIMEOUT,
        SEVEN_LIST_BYTES,
        seven_input(password)?,
    )
    .context("listing the archive")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let told = anyhow::anyhow!(
            "{}",
            if stderr.trim().is_empty() {
                stdout.trim()
            } else {
                stderr.trim()
            }
        );
        if is_password_error(&told) {
            bail!(PASSWORD_NEEDED);
        }
        return Err(told);
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut members = Vec::new();
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut after_separator = false;
    let mut index = 0usize;
    let flush = |fields: &mut BTreeMap<String, String>,
                 index: &mut usize,
                 after: bool,
                 out: &mut Vec<Member>| {
        if !after {
            fields.clear();
            return;
        }
        if let Some(path) = fields.get("Path").cloned() {
            let attributes = fields.get("Attributes").map(String::as_str).unwrap_or("");
            let is_dir = fields.get("Folder").is_some_and(|v| v == "+")
                || attributes.starts_with('D')
                || path.ends_with('/');
            let size = fields
                .get("Size")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let modified = fields
                .get("Modified")
                .and_then(|s| {
                    chrono::NaiveDateTime::parse_from_str(s.trim(), "%Y-%m-%d %H:%M:%S%.f")
                        .ok()
                        .or_else(|| {
                            chrono::NaiveDateTime::parse_from_str(s.trim(), "%Y-%m-%d %H:%M:%S")
                                .ok()
                        })
                })
                .and_then(local_system_time);
            let encrypted = fields.get("Encrypted").is_some_and(|v| v == "+");
            out.push(Member {
                path: normalize_member(&path),
                is_dir,
                size,
                modified,
                encrypted,
                index: *index,
            });
            *index += 1;
        }
        fields.clear();
    };
    for line in text.lines() {
        let line = line.trim_end();
        if line.starts_with("----------") {
            after_separator = true;
            continue;
        }
        if line.is_empty() {
            flush(&mut fields, &mut index, after_separator, &mut members);
            continue;
        }
        if let Some((key, value)) = line.split_once(" = ") {
            fields.insert(key.trim().to_string(), value.trim().to_string());
        }
    }
    flush(&mut fields, &mut index, after_separator, &mut members);
    if members.is_empty() {
        bail!("the archive is empty or unreadable");
    }
    if members.len() as u64 > MAX_ENTRIES {
        bail!("the archive has too many files to list");
    }
    Ok(members)
}

fn normalize_member(name: &str) -> String {
    let mut parts = Vec::new();
    for component in Path::new(name).components() {
        match component {
            Component::Normal(p) => parts.push(p.to_string_lossy().into_owned()),
            Component::CurDir => {}
            _ => {}
        }
    }
    parts.join("/")
}

pub fn list_folder(location: &ArchiveLocation, opts: ListOptions) -> Result<Vec<Entry>> {
    let catalog = catalog_with_password(&location.source, opts.archive_password.as_deref())?;
    let prefix: String = location
        .inner
        .iter()
        .map(|part| format!("{part}/"))
        .collect();
    let mut entries: BTreeMap<String, Entry> = BTreeMap::new();
    let mut inside: HashMap<&str, (u64, HashSet<&str>)> = HashMap::new();
    for member in &catalog.members {
        let Some(rest) = member.path.strip_prefix(prefix.as_str()) else {
            continue;
        };
        if rest.is_empty() {
            continue;
        }
        let mut parts = rest.splitn(2, '/');
        let name = parts.next().unwrap_or(rest);
        if name.is_empty() {
            continue;
        }
        let below = parts.next();
        let child_is_dir = below.is_some() || member.is_dir;
        if !opts.show_hidden && name.starts_with('.') {
            continue;
        }
        if !opts.show_backups && name.ends_with('~') {
            continue;
        }
        if child_is_dir {
            let (size, held) = inside.entry(name).or_default();
            *size = size.saturating_add(member.size);
            if let Some(below) = below.filter(|below| !below.is_empty()) {
                held.extend(below.match_indices('/').map(|(end, _)| &below[..end]));
                held.insert(below);
            }
            entries.entry(name.to_string()).or_insert_with(|| {
                Entry::from_archive(
                    &location.source,
                    &location.inner,
                    name.to_string(),
                    true,
                    0,
                    None,
                    member.index,
                )
            });
        } else {
            entries.insert(
                name.to_string(),
                Entry::from_archive(
                    &location.source,
                    &location.inner,
                    name.to_string(),
                    false,
                    member.size,
                    member.modified,
                    member.index,
                ),
            );
        }
    }
    for (name, (size, held)) in inside {
        if let Some(entry) = entries.get(name) {
            entry.set_folder(crate::entry::Measured::whole(size, held.len() as u64));
        }
    }
    let mut out: Vec<Entry> = entries.into_values().collect();
    out.sort_by(|a, b| {
        b.is_dir()
            .cmp(&a.is_dir())
            .then_with(|| crate::entry::natural_cmp(&a.name, &b.name))
    });
    Ok(out)
}

pub fn find_member<'a>(catalog: &'a Catalog, inner: &[String], name: &str) -> Option<&'a Member> {
    let mut full = inner.join("/");
    if !full.is_empty() {
        full.push('/');
    }
    full.push_str(name);
    catalog
        .members
        .iter()
        .find(|m| m.path == full || m.path.trim_end_matches('/') == full)
}

fn safe_relative(name: &str) -> Result<PathBuf> {
    safe_relative_path(Path::new(name))
}

fn safe_relative_path(path: &Path) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            _ => bail!(UNSAFE_PATH),
        }
    }
    Ok(out)
}

fn open_dir_at(dir: &std::os::fd::OwnedFd, name: &std::ffi::OsStr) -> Result<std::os::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags, mkdirat, openat};
    use rustix::io::Errno;

    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let opened = openat(dir, name, flags, Mode::empty());
    match opened {
        Ok(fd) => Ok(fd),
        Err(Errno::NOENT) => {
            match mkdirat(dir, name, Mode::RWXU | Mode::RWXG | Mode::RWXO) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(e) => return Err(e.into()),
            }
            match openat(dir, name, flags, Mode::empty()) {
                Ok(fd) => Ok(fd),
                Err(Errno::LOOP | Errno::NOTDIR) => {
                    bail!("the archive tries to write through a link or a file")
                }
                Err(e) => Err(e.into()),
            }
        }
        Err(Errno::LOOP | Errno::NOTDIR) => {
            bail!("the archive tries to write through a link or a file")
        }
        Err(e) => Err(e.into()),
    }
}

fn open_relative_dir(root: &std::os::fd::OwnedFd, relative: &Path) -> Result<std::os::fd::OwnedFd> {
    let mut current = rustix::io::dup(root)?;
    for component in relative.components() {
        match component {
            Component::Normal(name) => current = open_dir_at(&current, name)?,
            Component::CurDir => {}
            _ => bail!(UNSAFE_PATH),
        }
    }
    Ok(current)
}

fn clear_at(dir: &std::os::fd::OwnedFd, name: &std::ffi::OsStr) -> Result<()> {
    use rustix::fs::{AtFlags, FileType, statat, unlinkat};
    use rustix::io::Errno;

    match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(meta) if FileType::from_raw_mode(meta.st_mode) == FileType::Directory => {
            bail!(FOLDER_IN_WAY)
        }
        Ok(_) => {
            unlinkat(dir, name, AtFlags::empty())?;
            Ok(())
        }
        Err(Errno::NOENT) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn remove_at(dir: &std::os::fd::OwnedFd, name: &std::ffi::OsStr) {
    let _ = rustix::fs::unlinkat(dir, name, rustix::fs::AtFlags::empty());
}

enum Hop {
    Up,
    Name(std::ffi::OsString),
}

fn hops(path: &Path) -> Option<Vec<Hop>> {
    let mut out = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => out.push(Hop::Name(name.to_os_string())),
            Component::ParentDir => out.push(Hop::Up),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(out)
}

fn resolves_inside(root: &Path, base: &Path, target: &Path) -> bool {
    let Some(first) = hops(target) else {
        return false;
    };
    let mut queue: std::collections::VecDeque<Hop> = first.into();
    let mut current = base.to_path_buf();
    let mut followed = 0;
    while let Some(hop) = queue.pop_front() {
        match hop {
            Hop::Up => {
                if !current.pop() || !current.starts_with(root) {
                    return false;
                }
            }
            Hop::Name(name) => {
                let next = current.join(name);
                match fs::symlink_metadata(&next) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        followed += 1;
                        let Ok(link) = fs::read_link(&next) else {
                            return false;
                        };
                        let Some(more) = hops(&link) else {
                            return false;
                        };
                        if followed > MAX_LINK_HOPS || link.is_absolute() {
                            return false;
                        }
                        for hop in more.into_iter().rev() {
                            queue.push_front(hop);
                        }
                    }
                    _ => current = next,
                }
            }
        }
    }
    true
}

#[derive(Clone, Copy, Debug)]
pub struct ExtractLimits {
    pub bytes: u64,
    pub entries: u64,
    pub scan_bytes: u64,
    pub time: Duration,
    pub ratio: u64,
    pub ratio_floor: u64,
}

impl Default for ExtractLimits {
    fn default() -> Self {
        ExtractLimits {
            bytes: MAX_EXTRACT_BYTES,
            entries: MAX_ENTRIES,
            scan_bytes: SCAN_MAX_BYTES,
            time: SCAN_MAX_TIME,
            ratio: MAX_EXPANSION_RATIO,
            ratio_floor: MIN_EXPANSION_ALLOWANCE,
        }
    }
}

impl ExtractLimits {
    fn allowance(&self, compressed: u64) -> u64 {
        compressed.saturating_mul(self.ratio).max(self.ratio_floor)
    }
}

struct Guard<R> {
    inner: R,
    left: u64,
    deadline: Instant,
}

impl<R: Read> Read for Guard<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if Instant::now() > self.deadline {
            return Err(io::Error::other("reading the archive took too long"));
        }
        if self.left == 0 {
            return Err(io::Error::other("the archive is too large to read"));
        }
        let want = buf.len().min(self.left.min(usize::MAX as u64) as usize);
        let n = self.inner.read(&mut buf[..want])?;
        self.left -= n as u64;
        Ok(n)
    }
}

struct SeekGuard {
    inner: File,
    pos: u64,
    len: u64,
    limit: u64,
    deadline: Instant,
}

impl SeekGuard {
    fn new(file: File, limit: u64, time: Duration) -> Result<Self> {
        let len = file.metadata()?.len();
        let pos = (&file).stream_position()?;
        Ok(Self {
            inner: file,
            pos,
            len,
            limit,
            deadline: Instant::now() + time,
        })
    }

    fn check(&self) -> io::Result<()> {
        if Instant::now() > self.deadline {
            return Err(io::Error::other("reading the archive took too long"));
        }
        Ok(())
    }
}

impl Read for SeekGuard {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.check()?;
        if self.pos >= self.limit {
            return Err(io::Error::other("the archive is too large to read"));
        }
        let want = buf
            .len()
            .min((self.limit - self.pos).min(usize::MAX as u64) as usize);
        let n = self.inner.read(&mut buf[..want])?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for SeekGuard {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.check()?;
        let next = match to {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(offset) => self.len.checked_add_signed(offset),
            SeekFrom::Current(offset) => self.pos.checked_add_signed(offset),
        };
        let Some(next) = next else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek position out of bounds",
            ));
        };
        if next > self.limit {
            return Err(io::Error::other("the archive is too large to read"));
        }
        if next > self.len {
            return Err(io::Error::other("unexpected EOF during skip"));
        }
        if next == self.pos {
            return Ok(next);
        }
        self.inner.seek(SeekFrom::Start(next))?;
        self.pos = next;
        Ok(next)
    }
}

fn open_stream(
    path: &Path,
    format: ArchiveFormat,
    scan_bytes: u64,
    time: Duration,
) -> Result<Box<dyn Read>> {
    stream_from(
        crate::safe_fs::open_regular(path)?,
        format,
        scan_bytes,
        time,
    )
}

fn stream_from(
    file: File,
    format: ArchiveFormat,
    scan_bytes: u64,
    time: Duration,
) -> Result<Box<dyn Read>> {
    let raw = BufReader::new(file);
    let stream: Box<dyn Read> = match format {
        ArchiveFormat::Tar => Box::new(raw),
        ArchiveFormat::TarGz | ArchiveFormat::Gzip => {
            Box::new(flate2::read::MultiGzDecoder::new(raw))
        }
        ArchiveFormat::TarBz2 | ArchiveFormat::Bzip2 => {
            Box::new(bzip2::read::MultiBzDecoder::new(raw))
        }
        ArchiveFormat::TarXz | ArchiveFormat::Xz => {
            let decoder = xz2::stream::Stream::new_stream_decoder(
                XZ_MEMORY_LIMIT,
                xz2::stream::CONCATENATED,
            )?;
            Box::new(xz2::read::XzDecoder::new_stream(raw, decoder))
        }
        ArchiveFormat::TarZst | ArchiveFormat::Zstd => {
            let mut decoder = zstd::stream::read::Decoder::new(raw)?;
            decoder.window_log_max(ZSTD_WINDOW_LOG_MAX)?;
            Box::new(decoder)
        }
        _ => bail!("not a stream format"),
    };
    Ok(Box::new(Guard {
        inner: stream,
        left: scan_bytes,
        deadline: Instant::now() + time,
    }))
}

#[derive(Default)]
struct Budget {
    cap: u64,
    bytes_left: u64,
    entries_left: u64,
}

impl Budget {
    fn take_bytes(&mut self, n: u64) -> Result<()> {
        if n > self.bytes_left {
            bail!(
                "the archive expands to more than {}",
                crate::entry::format_size(self.cap)
            );
        }
        self.bytes_left -= n;
        Ok(())
    }

    fn take_entry(&mut self) -> Result<()> {
        if self.entries_left == 0 {
            bail!("the archive has too many files");
        }
        self.entries_left -= 1;
        Ok(())
    }
}

enum Fill {
    Done(u64),
    Cancelled,
    WriteFailed(io::Error),
}

fn copy_capped(
    reader: &mut dyn Read,
    writer: &mut dyn Write,
    budget: &mut Budget,
    entry_cap: u64,
    ctx: &OpContext,
    tell: &dyn Fn(u64),
) -> Result<Fill> {
    let mut buf = vec![0u8; COPY_CHUNK];
    let mut total = 0u64;
    let mut told = 0u64;
    loop {
        if !ctx.wait_here() {
            return Ok(Fill::Cancelled);
        }
        let n = reader.read(&mut buf)?;
        if n == 0 {
            return Ok(Fill::Done(total));
        }
        total += n as u64;
        if total > entry_cap {
            bail!("a file in the archive expands far more than it should");
        }
        budget.take_bytes(n as u64)?;
        if let Err(e) = writer.write_all(&buf[..n]) {
            return Ok(Fill::WriteFailed(e));
        }
        if total - told >= REPORT_BYTES {
            told = total;
            tell(total);
        }
    }
}

enum EntryOutcome {
    Done,
    Cancelled,
}

struct FileMeta {
    mode: u32,
    modified: Option<SystemTime>,
    size: Option<u64>,
}

struct Extractor<'a> {
    dest: PathBuf,
    dest_fd: std::os::fd::OwnedFd,
    ctx: &'a OpContext,
    budget: Budget,
    report: OpReport,
    written: HashSet<PathBuf>,
    links: Vec<(PathBuf, PathBuf)>,
    folders: HashMap<PathBuf, (u32, Option<SystemTime>)>,
    named: HashMap<PathBuf, PathBuf>,
    at: usize,
    reached: usize,
    noted: (usize, u64),
    total_items: u64,
    total_bytes: u64,
}

impl<'a> Extractor<'a> {
    fn new(dest: &Path, limits: &ExtractLimits, ctx: &'a OpContext) -> Result<Self> {
        fs::create_dir_all(dest)?;
        let dest = fs::canonicalize(dest)?;
        let dest_fd = rustix::fs::openat(
            rustix::fs::CWD,
            &dest,
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )?;
        let free = crate::safe_fs::available_space(&dest).unwrap_or(u64::MAX);
        let cap = limits.bytes.min(free);
        Ok(Extractor {
            dest,
            dest_fd,
            ctx,
            budget: Budget {
                cap,
                bytes_left: cap,
                entries_left: limits.entries,
            },
            report: OpReport {
                operation: "Extract".into(),
                ..OpReport::default()
            },
            written: Default::default(),
            links: Vec::new(),
            folders: HashMap::new(),
            named: HashMap::new(),
            at: 0,
            reached: ctx.earlier().reached,
            noted: (0, 0),
            total_items: 0,
            total_bytes: 0,
        })
    }

    fn name_as(&mut self, named: &[(String, String)]) -> Result<()> {
        for (member, name) in named {
            let name = safe_relative(name)?;
            if name.components().count() != 1 {
                bail!(UNSAFE_PATH);
            }
            self.named.insert(safe_relative(member)?, name);
        }
        Ok(())
    }

    fn placed(&self, relative: PathBuf) -> PathBuf {
        if self.named.is_empty() {
            return relative;
        }
        relative
            .ancestors()
            .find_map(|folder| {
                let name = self.named.get(folder)?;
                let rest = relative.strip_prefix(folder).ok()?;
                Some(if rest.as_os_str().is_empty() {
                    name.clone()
                } else {
                    name.join(rest)
                })
            })
            .unwrap_or(relative)
    }

    fn tell(&self, current: PathBuf, more: u64) {
        self.ctx.report(crate::operations::Progress {
            operation: "Extract".into(),
            current,
            done_items: self.report.items,
            total_items: self.total_items,
            done_bytes: self.report.bytes.saturating_add(more),
            total_bytes: self.total_bytes,
            ..Default::default()
        });
    }

    fn fail(&mut self, relative: &Path, reason: impl ToString) {
        self.report
            .failed
            .push((self.dest.join(relative), reason.to_string()));
    }

    fn drop_links(&mut self, links: Vec<PathBuf>) {
        for link in links {
            let placed = self.placed(link);
            self.fail(&placed, LINK_OUTSIDE);
        }
    }

    fn directory(
        &mut self,
        relative: &Path,
        meta: Option<(u32, Option<SystemTime>)>,
    ) -> Result<()> {
        let fd = open_relative_dir(&self.dest_fd, relative)?;
        drop(fd);
        if let Some((mode, modified)) = meta {
            self.folders.insert(relative.to_owned(), (mode, modified));
        }
        Ok(())
    }

    fn parent_of(&self, relative: &Path) -> Result<(std::os::fd::OwnedFd, std::ffi::OsString)> {
        let name = relative
            .file_name()
            .context("the archive has an empty name")?
            .to_os_string();
        let parent = open_relative_dir(&self.dest_fd, relative.parent().unwrap_or(Path::new("")))?;
        Ok((parent, name))
    }

    fn file(
        &mut self,
        relative: &Path,
        reader: &mut dyn Read,
        meta: FileMeta,
        entry_cap: u64,
    ) -> Result<EntryOutcome> {
        if self.at < self.reached {
            let existing = self.dest.join(relative);
            match existing.symlink_metadata() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    self.fail(relative, e);
                    return Ok(EntryOutcome::Done);
                }
                Ok(found) => {
                    let same = if found.is_file() && meta.size == Some(found.len()) {
                        self.reader_matches(&existing, reader, found.len())?
                    } else {
                        let mut buffer = vec![0u8; COPY_CHUNK];
                        while reader.read(&mut buffer)? > 0 {}
                        false
                    };
                    if same {
                        self.landed(relative, meta.size.unwrap_or_default());
                    } else {
                        self.fail(relative, "the extracted file changed");
                    }
                    return Ok(EntryOutcome::Done);
                }
            }
        }
        let (parent, name) = match self.parent_of(relative) {
            Ok(parts) => parts,
            Err(e) => {
                self.fail(relative, e);
                return Ok(EntryOutcome::Done);
            }
        };
        let mode = (meta.mode & FILE_MODE_KEEP) | FILE_MODE_FLOOR;
        let shown = self.dest.join(relative);
        let spot = Spot::within(&parent, &name, &shown);
        let size = meta.size.unwrap_or_default();
        let mut draft = match Draft::begin(&spot, (size, mode), &shown, self.ctx) {
            Ok(draft) => draft,
            Err(e) => {
                self.fail(relative, e);
                return Ok(EntryOutcome::Done);
            }
        };
        let mut budget = std::mem::take(&mut self.budget);
        let current = shown.clone();
        let filled = copy_capped(
            reader,
            &mut draft.file,
            &mut budget,
            entry_cap,
            self.ctx,
            &|more| self.tell(current.clone(), more),
        );
        self.budget = budget;
        let size = match filled {
            Ok(Fill::Done(size)) => size,
            Ok(Fill::Cancelled) => {
                draft.discard(parent.as_fd(), self.ctx);
                self.halted();
                return Ok(EntryOutcome::Cancelled);
            }
            Ok(Fill::WriteFailed(e)) => {
                draft.discard(parent.as_fd(), self.ctx);
                self.fail(relative, e);
                return Ok(EntryOutcome::Done);
            }
            Err(e) => {
                draft.discard(parent.as_fd(), self.ctx);
                return Err(e);
            }
        };
        if let Some(modified) = meta.modified {
            let _ = draft.file.set_modified(modified);
        }
        if let Err(e) = draft.land(&spot, true, &shown, self.ctx) {
            draft.discard(parent.as_fd(), self.ctx);
            if e.kind() == io::ErrorKind::IsADirectory {
                self.fail(relative, FOLDER_IN_WAY);
            } else {
                self.fail(relative, e);
            }
            return Ok(EntryOutcome::Done);
        }
        self.landed(relative, size);
        Ok(EntryOutcome::Done)
    }

    fn reader_matches(
        &self,
        existing: &Path,
        reader: &mut dyn Read,
        size: u64,
    ) -> io::Result<bool> {
        let mut file = fs::File::open(existing)?;
        let mut from = vec![0u8; COPY_CHUNK];
        let mut to = vec![0u8; COPY_CHUNK];
        let mut total = 0u64;
        let mut same = true;
        loop {
            let got = reader.read(&mut from)?;
            if got == 0 {
                break;
            }
            total += got as u64;
            if total > size {
                same = false;
            }
            if same {
                let mut read = 0;
                while read < got {
                    match file.read(&mut to[read..got]) {
                        Ok(0) => {
                            same = false;
                            break;
                        }
                        Ok(n) => read += n,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) => return Err(e),
                    }
                }
                if read < got || to[..got] != from[..got] {
                    same = false;
                }
            }
        }
        if same && total != size {
            same = false;
        }
        Ok(same)
    }

    fn landed(&mut self, relative: &Path, size: u64) {
        self.report.items += 1;
        self.report.bytes = self.report.bytes.saturating_add(size);
        self.report.created.push(self.dest.join(relative));
        self.written.insert(relative.to_path_buf());
    }

    fn passed_to(&mut self, at: usize) {
        self.at = at;
        let (entries, bytes) = self.noted;
        let due = self.at >= entries + NOTED_ENTRIES || self.report.bytes >= bytes + NOTED_BYTES;
        if self.at > self.reached && due {
            self.note_reached();
        }
    }

    fn note_reached(&mut self) {
        self.noted = (self.at, self.report.bytes);
        let _ = self.ctx.note(|journal| journal.reached(self.at));
    }

    fn halted(&mut self) {
        self.ctx.halt(&mut self.report);
        if self.at > self.reached {
            self.note_reached();
        }
    }

    fn symlink(&mut self, relative: PathBuf, target: PathBuf) {
        self.links.push((relative, target));
    }

    fn hardlink(&mut self, relative: &Path, target: &Path) -> Result<()> {
        let source_relative = self.placed(safe_relative_path(target)?);
        if !self.written.contains(&source_relative) {
            bail!("the archive links to a file it does not contain");
        }
        let source = self.dest.join(&source_relative);
        if !crate::safe_fs::is_plain_file(&source) {
            bail!("the archive links to something that is not a file");
        }
        let (parent, name) = self.parent_of(relative)?;
        clear_at(&parent, &name)?;
        rustix::fs::linkat(
            rustix::fs::CWD,
            &source,
            &parent,
            &name,
            rustix::fs::AtFlags::empty(),
        )?;
        self.report.items += 1;
        self.report.created.push(self.dest.join(relative));
        self.written.insert(relative.to_path_buf());
        Ok(())
    }

    fn place_link(&mut self, relative: &Path, target: &Path) -> Result<()> {
        if target.is_absolute() || target.as_os_str().is_empty() {
            bail!(LINK_OUTSIDE);
        }
        let base = self.dest.join(relative.parent().unwrap_or(Path::new("")));
        if !resolves_inside(&self.dest, &base, target) {
            bail!(LINK_OUTSIDE);
        }
        let (parent, name) = self.parent_of(relative)?;
        clear_at(&parent, &name)?;
        rustix::fs::symlinkat(target, &parent, &name)?;
        Ok(())
    }

    fn finish(mut self) -> OpReport {
        let mut placed = Vec::new();
        if !self.report.cancelled && !self.report.suspended {
            for (relative, target) in std::mem::take(&mut self.links) {
                match self.place_link(&relative, &target) {
                    Ok(()) => placed.push(relative),
                    Err(e) => self.fail(&relative, e),
                }
            }
        }
        for relative in placed {
            let out = self.dest.join(&relative);
            let inside = out
                .parent()
                .zip(fs::read_link(&out).ok())
                .is_some_and(|(parent, target)| resolves_inside(&self.dest, parent, &target));
            if inside {
                self.report.items += 1;
                self.report.created.push(out);
            } else {
                if let Ok((parent, name)) = self.parent_of(&relative) {
                    remove_at(&parent, &name);
                }
                self.fail(&relative, LINK_OUTSIDE);
            }
        }
        if !self.report.suspended {
            use std::os::unix::fs::PermissionsExt;
            let mut folders: Vec<_> = std::mem::take(&mut self.folders).into_iter().collect();
            folders.sort_by_key(|(relative, ..)| std::cmp::Reverse(relative.components().count()));
            for (relative, (mode, modified)) in folders {
                let applied = (|| -> Result<()> {
                    let fd = open_relative_dir(&self.dest_fd, &relative)?;
                    let file = fs::File::from(fd);
                    file.set_permissions(fs::Permissions::from_mode(mode))?;
                    if let Some(time) = modified {
                        let _ = file.set_modified(time);
                    }
                    Ok(())
                })();
                if let Err(e) = applied {
                    self.fail(&relative, e);
                }
            }
        }
        self.report.succeeded = self.report.items as usize;
        self.report
    }
}

fn selected_set<'a>(catalog: &'a Catalog, members: Option<&[String]>) -> HashSet<&'a str> {
    match members {
        Some(chosen) => {
            let chosen: HashSet<&Path> = chosen.iter().map(Path::new).collect();
            catalog
                .members
                .iter()
                .filter(|member| {
                    Path::new(&member.path)
                        .ancestors()
                        .any(|folder| chosen.contains(folder))
                })
                .map(|member| member.path.as_str())
                .collect()
        }
        None => catalog.members.iter().map(|m| m.path.as_str()).collect(),
    }
}

fn wall_clock_here(at: SystemTime) -> Option<SystemTime> {
    local_system_time(chrono::DateTime::<chrono::Utc>::from(at).naive_utc())
}

fn zip_system_time(time: zip::DateTime) -> Option<SystemTime> {
    zip_wall_clock(time).and_then(local_system_time)
}

fn zip_wall_clock(time: zip::DateTime) -> Option<chrono::NaiveDateTime> {
    let date = chrono::NaiveDate::from_ymd_opt(
        i32::from(time.year()),
        u32::from(time.month()),
        u32::from(time.day()),
    )?;
    date.and_hms_opt(
        u32::from(time.hour()),
        u32::from(time.minute()),
        u32::from(time.second()),
    )
}

fn local_system_time(naive: chrono::NaiveDateTime) -> Option<SystemTime> {
    use chrono::{Local, TimeZone};
    Local
        .from_local_datetime(&naive)
        .earliest()
        .map(SystemTime::from)
}

fn extract_zip(
    catalog: &Catalog,
    selected: &HashSet<&str>,
    limits: &ExtractLimits,
    x: &mut Extractor,
) -> Result<()> {
    let file = crate::safe_fs::open_regular(&catalog.source)?;
    let mut archive = zip::ZipArchive::new(BufReader::new(file))?;
    if archive.len() as u64 > limits.entries {
        bail!("the archive has too many files");
    }
    for i in 0..archive.len() {
        x.passed_to(i);
        if !x.ctx.wait_here() {
            x.halted();
            break;
        }
        let mut entry = match archive.by_index(i) {
            Ok(entry) => entry,
            Err(zip::result::ZipError::UnsupportedArchive(_)) => {
                bail!(PASSWORD_NEEDED)
            }
            Err(e) => return Err(e.into()),
        };
        let name = entry.name()?.into_owned();
        if !selected.contains(normalize_member(&name).as_str()) {
            continue;
        }
        if name.contains('\0') {
            bail!(UNSAFE_PATH);
        }
        let relative = x.placed(safe_relative(&name)?);
        if relative.as_os_str().is_empty() {
            continue;
        }
        x.budget.take_entry()?;
        let modified = entry.last_modified().and_then(zip_system_time);
        if is_zip_folder(&entry) {
            let meta = Some((
                entry
                    .unix_mode()
                    .map(|mode| (mode & FILE_MODE_KEEP) | (mode & 0o1000) | 0o500)
                    .unwrap_or(DEFAULT_FOLDER_MODE),
                modified,
            ));
            if let Err(e) = x.directory(&relative, meta) {
                x.fail(&relative, e);
            }
            continue;
        }
        let mode = entry.unix_mode().unwrap_or(DEFAULT_FILE_MODE);
        if mode & S_IFMT == S_IFLNK {
            let mut target = Vec::new();
            (&mut entry)
                .take(LINK_TARGET_MAX)
                .read_to_end(&mut target)?;
            let target = PathBuf::from(std::ffi::OsString::from_vec(target));
            x.symlink(relative, target);
            continue;
        }
        let cap = limits.allowance(entry.compressed_size());
        let meta = FileMeta {
            mode,
            modified,
            size: Some(entry.size()),
        };
        if let EntryOutcome::Cancelled = x.file(&relative, &mut entry, meta, cap)? {
            break;
        }
        x.tell(x.dest.join(&relative), 0);
    }
    Ok(())
}

fn extract_tar_entries<R: Read>(
    entries: io::Result<tar::Entries<'_, R>>,
    selected: &HashSet<&str>,
    stop: Option<usize>,
    x: &mut Extractor,
) -> Result<()> {
    for (i, entry) in entries?.enumerate() {
        x.passed_to(i);
        if !x.ctx.wait_here() {
            x.halted();
            break;
        }
        let mut entry = entry?;
        let raw_path = entry.path()?.into_owned();
        let raw = raw_path.to_string_lossy();
        if selected.contains(normalize_member(&raw).as_str()) {
            let relative = x.placed(safe_relative_path(&raw_path)?);
            if !relative.as_os_str().is_empty() {
                x.budget.take_entry()?;
                let kind = entry.header().entry_type();
                let mode = entry.header().mode().unwrap_or(if kind.is_dir() {
                    DEFAULT_FOLDER_MODE
                } else {
                    DEFAULT_FILE_MODE
                });
                let modified = entry
                    .header()
                    .mtime()
                    .ok()
                    .filter(|t| *t > 0)
                    .and_then(|t| system_time_from_unix(t as i64));
                if kind.is_dir() || raw.ends_with('/') {
                    let meta = Some(((mode & FILE_MODE_KEEP) | (mode & 0o1000) | 0o500, modified));
                    if let Err(e) = x.directory(&relative, meta) {
                        x.fail(&relative, e);
                    }
                } else if kind.is_file() || kind.is_contiguous() {
                    let meta = FileMeta {
                        mode,
                        modified,
                        size: Some(entry.size()),
                    };
                    if let EntryOutcome::Cancelled =
                        x.file(&relative, &mut entry, meta, u64::MAX)?
                    {
                        break;
                    }
                } else if kind.is_symlink() {
                    match entry.link_name()? {
                        Some(target) => x.symlink(relative.clone(), target.into_owned()),
                        None => x.fail(&relative, "the link has no target"),
                    }
                } else if kind.is_hard_link() {
                    let target = entry.link_name()?.map(|t| t.into_owned());
                    let linked = match target {
                        Some(target) => x.hardlink(&relative, &target),
                        None => Err(anyhow::anyhow!("the link has no target")),
                    };
                    if let Err(e) = linked {
                        x.fail(&relative, e);
                    }
                } else {
                    x.report.skipped += 1;
                }
                x.tell(x.dest.join(&relative), 0);
            }
        }
        if stop == Some(i) {
            break;
        }
    }
    Ok(())
}

fn extract_tar(
    catalog: &Catalog,
    selected: &HashSet<&str>,
    partial: bool,
    limits: &ExtractLimits,
    x: &mut Extractor,
) -> Result<()> {
    let stop = if partial {
        let last = catalog
            .members
            .iter()
            .filter(|member| selected.contains(member.path.as_str()))
            .map(|member| member.index)
            .max();
        let Some(last) = last else {
            return Ok(());
        };
        Some(last)
    } else {
        None
    };
    if catalog.format == ArchiveFormat::Tar {
        let reader = SeekGuard::new(
            crate::safe_fs::open_regular(&catalog.source)?,
            limits.scan_bytes,
            limits.time,
        )?;
        let mut archive = tar::Archive::new(reader);
        return extract_tar_entries(archive.entries_with_seek(), selected, stop, x);
    }
    let stream = open_stream(
        &catalog.source,
        catalog.format,
        limits.scan_bytes,
        limits.time,
    )?;
    let mut archive = tar::Archive::new(stream);
    extract_tar_entries(archive.entries(), selected, stop, x)
}

fn extract_stream(catalog: &Catalog, limits: &ExtractLimits, x: &mut Extractor) -> Result<()> {
    let mut reader = open_stream(
        &catalog.source,
        catalog.format,
        limits.scan_bytes,
        limits.time,
    )?;
    let name = name_without_suffix(&catalog.source);
    let relative = x.placed(safe_relative(&name)?);
    x.budget.take_entry()?;
    let meta = FileMeta {
        mode: DEFAULT_FILE_MODE,
        modified: catalog.modified,
        size: None,
    };
    x.file(
        &relative,
        &mut reader,
        meta,
        limits.allowance(catalog.compressed_size),
    )?;
    Ok(())
}

struct Staging<'a> {
    path: PathBuf,
    ctx: &'a OpContext,
    kept: bool,
}

impl<'a> Staging<'a> {
    fn over(path: PathBuf, ctx: &'a OpContext) -> Self {
        Self {
            path,
            ctx,
            kept: false,
        }
    }
}

impl Drop for Staging<'_> {
    fn drop(&mut self) {
        if self.kept {
            return;
        }
        match crate::safe_fs::remove_whole(&self.path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => (),
            _ => self.ctx.settled(&self.path),
        }
    }
}

fn measure_tree(root: &Path, max_bytes: u64, max_entries: u64) -> Result<(u64, u64)> {
    let mut bytes = 0u64;
    let mut count = 0u64;
    for entry in walkdir::WalkDir::new(root).min_depth(1).follow_links(false) {
        let Ok(entry) = entry else { continue };
        count += 1;
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            bytes = bytes.saturating_add(meta.len());
        }
        if bytes > max_bytes || count > max_entries {
            bail!("the archive expands to more than it is allowed to");
        }
    }
    Ok((bytes, count))
}

fn clean_staging(root: &Path) -> Result<Vec<PathBuf>> {
    use std::os::unix::fs::PermissionsExt;

    let found: Vec<PathBuf> = walkdir::WalkDir::new(root)
        .min_depth(1)
        .follow_links(false)
        .into_iter()
        .map(|entry| entry.map(walkdir::DirEntry::into_path))
        .collect::<Result<_, _>>()?;
    let mut dropped = Vec::new();
    for path in found {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let kind = meta.file_type();
        let keep = if kind.is_symlink() {
            let parent = path.parent().unwrap_or(root);
            fs::read_link(&path)
                .ok()
                .is_some_and(|target| resolves_inside(root, parent, &target))
        } else {
            kind.is_file() || kind.is_dir()
        };
        if keep {
            let mode = meta.permissions().mode();
            if kind.is_file() && mode & RUNS_AS_OWNER != 0 {
                fs::set_permissions(&path, fs::Permissions::from_mode(mode & !RUNS_AS_OWNER))?;
            }
            continue;
        }
        let _ = fs::remove_file(&path);
        dropped.push(path.strip_prefix(root).unwrap_or(&path).to_path_buf());
    }
    Ok(dropped)
}

fn count_files(root: &Path) -> (u64, u64) {
    walkdir::WalkDir::new(root)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.metadata().ok())
        .filter(fs::Metadata::is_file)
        .fold((0, 0), |(items, bytes), meta| {
            (items + 1, bytes.saturating_add(meta.len()))
        })
}

fn merge_into(
    from_dir: &Path,
    to_dir: &std::os::fd::OwnedFd,
    to_path: &Path,
    top: bool,
    report: &mut OpReport,
) -> Result<()> {
    for child in fs::read_dir(from_dir)? {
        let child = child?;
        let to = to_path.join(child.file_name());
        match merge_child(&child, to_dir, &to, report) {
            Ok(()) if top => report.created.push(to),
            Ok(()) => {}
            Err(e) => report.failed.push((to, e.to_string())),
        }
    }
    Ok(())
}

fn merge_child(
    child: &fs::DirEntry,
    to_dir: &std::os::fd::OwnedFd,
    to: &Path,
    report: &mut OpReport,
) -> Result<()> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, openat, renameat, statat};
    use rustix::io::Errno;

    let from = child.path();
    let name = child.file_name();
    let folder = child.file_type()?.is_dir();
    let existing = match statat(to_dir, &name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(meta) => Some(FileType::from_raw_mode(meta.st_mode)),
        Err(Errno::NOENT) => None,
        Err(e) => return Err(e.into()),
    };
    match existing {
        None => {}
        Some(FileType::Directory) if folder => {
            let child_fd = openat(
                to_dir,
                &name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            return merge_into(&from, &child_fd, to, false, report);
        }
        Some(FileType::Directory) => bail!(FOLDER_IN_WAY),
        Some(_) if folder => clear_at(to_dir, &name)?,
        Some(_) => {}
    }
    Ok(renameat(rustix::fs::CWD, &from, to_dir, &name)?)
}

fn seven_input(password: Option<&str>) -> Result<std::process::Stdio> {
    let Some(password) = password else {
        return Ok(std::process::Stdio::null());
    };
    if password.is_empty() || password.contains(['\r', '\n', '\0']) {
        bail!("Use a nonempty, single-line archive password");
    }
    if password.len() >= libc::PIPE_BUF {
        bail!("The archive password is too long");
    }
    let (reader, mut writer) = io::pipe()?;
    writeln!(writer, "{password}")?;
    Ok(reader.into())
}

fn seven_tool() -> Option<PathBuf> {
    crate::process::first_tool(&["7z", "7zz", "7za"])
}

fn hold_while_paused(seven: &crate::process::Watched, ctx: &OpContext) -> bool {
    if !ctx.paused() {
        return !ctx.halted();
    }
    seven.hold(true);
    let going = ctx.wait_here();
    seven.hold(false);
    going
}

fn extract_seven(
    catalog: &Catalog,
    members: Option<&[String]>,
    password: Option<&str>,
    limits: &ExtractLimits,
    x: &mut Extractor,
) -> Result<()> {
    let seven = seven_tool().context("7-Zip is needed for this archive")?;
    let selected = selected_set(catalog, members);
    let declared: u64 = catalog
        .members
        .iter()
        .filter(|m| !m.is_dir && selected.contains(m.path.as_str()))
        .map(|m| m.size)
        .fold(0u64, u64::saturating_add);
    if declared > x.budget.cap {
        bail!(
            "the archive expands to more than {}",
            crate::entry::format_size(x.budget.cap)
        );
    }
    if let Some(unpacked) = x.ctx.earlier().unpacked {
        let staging = Staging::over(unpacked, x.ctx);
        x.drop_links(clean_staging(&staging.path)?);
        return settle_seven(&staging, x);
    }
    let target = x.dest.join(name_without_suffix(&catalog.source));
    let folder = draft::folder_for(&target, &catalog.source, x.ctx)?;
    let staging = Staging::over(folder, x.ctx);
    let mut command = std::process::Command::new(seven);
    command
        .arg("x")
        .arg("-y")
        .arg("-bd")
        .arg("-spd")
        .arg("-bso0")
        .arg("-bse1")
        .arg(format!("-o{}", staging.path.display()));
    if password.is_none() {
        command.arg("-p");
    }
    for member in members.unwrap_or_default() {
        command.arg(format!("-i!{member}"));
    }
    command.arg("--").arg(&catalog.source);
    let process_limits = crate::process::Limits {
        cpu_seconds: None,
        data_bytes: None,
        file_bytes: Some(x.budget.cap),
        ..crate::process::Limits::default()
    };
    crate::process::harden(&mut command, &process_limits);
    command
        .stdin(seven_input(password)?)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut seven =
        crate::process::Watched::new(command.spawn().context("7-Zip could not start")?)?;
    let mut printed = Vec::new();
    let mut complaints = Vec::new();
    let started = Instant::now();
    let mut last_check = Instant::now();
    let mut checking = Duration::ZERO;
    let status = loop {
        if !hold_while_paused(&seven, x.ctx) {
            x.ctx.halt(&mut x.report);
            if x.report.cancelled {
                x.report.skipped += catalog
                    .members
                    .iter()
                    .filter(|m| !m.is_dir && selected.contains(m.path.as_str()))
                    .count();
            }
            return Ok(());
        }
        let ended = seven.step(SEVEN_POLL, &mut printed)?;
        if complaints.len() < SEVEN_LIST_BYTES {
            complaints.extend_from_slice(&printed);
        }
        if let Some(status) = ended {
            break status;
        }
        if started.elapsed() > SEVEN_EXTRACT_TIMEOUT {
            bail!("7-Zip took too long");
        }
        if last_check.elapsed() > SEVEN_SIZE_CHECK.max(checking * SEVEN_CHECK_REST) {
            let began = Instant::now();
            let (bytes, _) = measure_tree(&staging.path, x.budget.cap, limits.entries)?;
            checking = began.elapsed();
            last_check = Instant::now();
            x.tell(catalog.source.clone(), bytes);
        }
    };
    let (_, extracted) = measure_tree(&staging.path, x.budget.cap, limits.entries)?;
    let complaints = String::from_utf8_lossy(&complaints);
    if !status.success() {
        if complaints.contains("Wrong password") {
            bail!("The password is wrong");
        }
        if extracted == 0 {
            bail!("7-Zip could not extract the archive");
        }
    }
    x.drop_links(clean_staging(&staging.path)?);
    if !status.success() {
        drop_unfinished(&staging.path, catalog, &selected, &complaints, x);
    }
    x.ctx
        .note(|journal| journal.holds(&staging.path, &catalog.source))?;
    settle_seven(&staging, x)
}

fn drop_unfinished(
    root: &Path,
    catalog: &Catalog,
    selected: &HashSet<&str>,
    complaints: &str,
    x: &mut Extractor,
) {
    let blamed: HashMap<String, &str> = complaints
        .lines()
        .filter_map(|line| line.strip_prefix(SEVEN_ERROR))
        .flat_map(|line| {
            line.match_indices(SEVEN_SEPARATOR).map(|(at, _)| {
                let name = &line[at + SEVEN_SEPARATOR.len()..];
                (normalize_member(name), &line[..at])
            })
        })
        .collect();
    let stopped = complaints
        .split_once(SEVEN_STOPPED)
        .and_then(|(_, rest)| rest.split_once(SEVEN_SEPARATOR))
        .and_then(|(_, reason)| reason.lines().next());
    let known: HashSet<PathBuf> = x
        .report
        .failed
        .iter()
        .map(|(path, _)| path.clone())
        .collect();
    for member in &catalog.members {
        if member.is_dir || !selected.contains(member.path.as_str()) {
            continue;
        }
        let relative = PathBuf::from(&member.path);
        let out = root.join(&relative);
        let placed = x.placed(relative);
        if known.contains(&x.dest.join(&placed)) {
            continue;
        }
        let found = out.symlink_metadata();
        let reason = match (blamed.get(&member.path), &found) {
            (Some(reason), _) => reason,
            (None, Err(_)) => stopped.unwrap_or("7-Zip skipped this item"),
            (None, Ok(meta)) if meta.is_file() && meta.len() < member.size => {
                stopped.unwrap_or("7-Zip extracted only part of this item")
            }
            _ => continue,
        };
        if out.canonicalize().is_ok_and(|real| real == out) {
            let _ = fs::remove_file(&out);
        }
        x.fail(&placed, reason);
    }
    if x.report.failed.is_empty() {
        let reason = stopped.unwrap_or("7-Zip reported a problem with this archive");
        x.report
            .failed
            .push((catalog.source.clone(), reason.to_owned()));
    }
}

fn settle_seven(staging: &Staging, x: &mut Extractor) -> Result<()> {
    let mut from = staging.path.clone();
    if !x.named.is_empty() {
        from.push(NAMED_DIR);
        fs::create_dir_all(&from)?;
        for (member, name) in &x.named {
            match fs::rename(staging.path.join(member), from.join(name)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        for link in clean_staging(&from)? {
            x.fail(&link, LINK_OUTSIDE);
        }
    }
    let staged = count_files(&from);
    let merged = merge_into(&from, &x.dest_fd, &x.dest, true, &mut x.report);
    let left = count_files(&from);
    x.report.items += staged.0.saturating_sub(left.0);
    x.report.bytes = x
        .report
        .bytes
        .saturating_add(staged.1.saturating_sub(left.1));
    merged
}

pub fn extract(
    path: &Path,
    members: Option<&[String]>,
    dest: &Path,
    password: Option<&str>,
    ctx: &OpContext,
) -> Result<OpReport> {
    let catalog = catalog_with_password(path, password)?;
    let limits = ExtractLimits::default();
    extract_into(&catalog, members, dest, password, ctx, &limits)
}

pub fn extract_named(
    path: &Path,
    named: &[(String, String)],
    dest: &Path,
    password: Option<&str>,
    ctx: &OpContext,
) -> Result<OpReport> {
    let catalog = catalog_with_password(path, password)?;
    let limits = ExtractLimits::default();
    unpack(&catalog, Wanted::Named(named), dest, password, ctx, &limits)
}

enum Wanted<'a> {
    Members(Option<&'a [String]>),
    Named(&'a [(String, String)]),
}

fn extract_into(
    catalog: &Catalog,
    members: Option<&[String]>,
    dest: &Path,
    password: Option<&str>,
    ctx: &OpContext,
    limits: &ExtractLimits,
) -> Result<OpReport> {
    let wanted = Wanted::Members(members);
    unpack(catalog, wanted, dest, password, ctx, limits)
}

fn unpack(
    catalog: &Catalog,
    wanted: Wanted,
    dest: &Path,
    password: Option<&str>,
    ctx: &OpContext,
    limits: &ExtractLimits,
) -> Result<OpReport> {
    let chosen: Vec<String>;
    let (members, named) = match wanted {
        Wanted::Members(members) => (members, &[][..]),
        Wanted::Named(named) => {
            chosen = named.iter().map(|(member, _)| member.clone()).collect();
            (Some(&chosen[..]), named)
        }
    };
    let start = Instant::now();
    let selected = selected_set(catalog, members);
    let sealed = catalog
        .members
        .iter()
        .any(|member| member.encrypted && selected.contains(member.path.as_str()));
    if sealed && password.is_none() {
        bail!(PASSWORD_NEEDED);
    }
    let existed = dest.exists();
    let mut x = Extractor::new(dest, limits, ctx)?;
    x.name_as(named)?;
    x.total_items = selected.len() as u64;
    x.total_bytes = catalog
        .members
        .iter()
        .filter(|m| !m.is_dir && selected.contains(m.path.as_str()))
        .map(|m| m.size)
        .fold(0u64, u64::saturating_add);
    let outcome = match catalog.format {
        ArchiveFormat::Zip if !sealed => extract_zip(catalog, &selected, limits, &mut x),
        f if f.is_tar() => extract_tar(catalog, &selected, members.is_some(), limits, &mut x),
        ArchiveFormat::Zip | ArchiveFormat::SevenZip | ArchiveFormat::Rar => {
            extract_seven(catalog, members, password, limits, &mut x)
        }
        _ => extract_stream(catalog, limits, &mut x),
    };
    if outcome.is_err() {
        x.links.clear();
    }
    let mut report = x.finish();
    report.elapsed = start.elapsed();
    for (_, name) in named {
        let made = dest.join(name);
        if report.created.iter().any(|path| path.starts_with(&made)) {
            report.receipts.push(CopyRecord::capture(&made, &made));
        }
    }
    if let Err(error) = outcome {
        if !existed {
            let _ = fs::remove_dir(dest);
        }
        return Err(InterruptedExtract { error, report }.into());
    }
    Ok(report)
}

#[derive(Debug)]
struct InterruptedExtract {
    error: anyhow::Error,
    report: OpReport,
}

impl std::fmt::Display for InterruptedExtract {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for InterruptedExtract {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.error.source()
    }
}

pub(crate) fn stopped_report(error: &anyhow::Error, archive: PathBuf, dest: &Path) -> OpReport {
    let mut partial = interrupted_report(error).cloned().unwrap_or_default();
    partial.locked = partial.created.is_empty() && partial.items == 0 && is_password_error(error);
    partial.operation = "Extract".into();
    let message = if partial.items == 0 {
        format!("{error:#}")
    } else {
        format!(
            "{error:#}. {} items were already extracted to {}.",
            partial.items,
            dest.display()
        )
    };
    partial.failed.insert(0, (archive, message));
    partial
}

pub fn interrupted_report(error: &anyhow::Error) -> Option<&OpReport> {
    error
        .downcast_ref::<InterruptedExtract>()
        .map(|stopped| &stopped.report)
}

#[derive(Default)]
struct TempArea {
    root: Option<PathBuf>,
    opened: HashMap<PathBuf, ArchiveLocation>,
}

impl TempArea {
    fn depth(&self, source: &Path) -> u32 {
        std::iter::successors(self.opened.get(source), |outer| {
            self.opened.get(&outer.source)
        })
        .count() as u32
    }
}

pub fn opened_from(source: &Path) -> Option<ArchiveLocation> {
    let area = temp_area().lock().unwrap_or_else(PoisonError::into_inner);
    area.opened.get(source).cloned()
}

pub fn shown_path(path: &Path) -> PathBuf {
    let area = temp_area().lock().unwrap_or_else(PoisonError::into_inner);
    let mut shown = path.to_path_buf();
    while let Some((source, outer)) = shown
        .ancestors()
        .find_map(|source| area.opened.get_key_value(source))
    {
        let mut path = outer.source.clone();
        path.extend(&outer.inner);
        path.extend(source.file_name());
        path.extend(shown.strip_prefix(source).ok());
        shown = path;
    }
    shown
}

pub fn folder_beside(source: &Path) -> PathBuf {
    let area = temp_area().lock().unwrap_or_else(PoisonError::into_inner);
    let mut source = source;
    while let Some(outer) = area.opened.get(source) {
        source = &outer.source;
    }
    source.parent().unwrap_or(Path::new("/")).to_path_buf()
}

static TEMP: OnceLock<Mutex<TempArea>> = OnceLock::new();

fn temp_area() -> &'static Mutex<TempArea> {
    TEMP.get_or_init(|| Mutex::new(TempArea::default()))
}

fn temp_base() -> PathBuf {
    crate::xdg::runtime_dir()
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir)
}

fn temp_root(area: &mut TempArea) -> Result<PathBuf> {
    if let Some(root) = &area.root {
        return Ok(root.clone());
    }
    let prefix = format!("{TEMP_PREFIX}-{}", std::process::id());
    let root = crate::safe_fs::create_private_dir(&temp_base(), &prefix)?;
    area.root = Some(root.clone());
    Ok(root)
}

pub fn cleanup_temp() {
    let mut area = temp_area().lock().unwrap_or_else(PoisonError::into_inner);
    area.opened.clear();
    if let Some(root) = area.root.take() {
        let _ = fs::remove_dir_all(root);
    }
}

pub fn extract_member_to_temp(
    location: &ArchiveLocation,
    name: &str,
    password: Option<&str>,
) -> Result<PathBuf> {
    let catalog = catalog_with_password(&location.source, password)?;
    let member =
        find_member(&catalog, &location.inner, name).context("the archive member is missing")?;
    if member.is_dir {
        bail!("that member is a folder");
    }
    let relative = safe_relative(&member.path)?;
    let dir = {
        let mut area = temp_area().lock().unwrap_or_else(PoisonError::into_inner);
        let depth = area.depth(&location.source) + 1;
        if depth > NESTED_ARCHIVE_DEPTH {
            bail!("these archives are nested too deeply to open");
        }
        let root = temp_root(&mut area)?;
        crate::safe_fs::create_private_dir(&root, TEMP_MEMBER_PREFIX)?
    };
    let limits = ExtractLimits {
        bytes: TEMP_MEMBER_MAX_BYTES,
        ..ExtractLimits::default()
    };
    let outcome = extract_into(
        &catalog,
        Some(std::slice::from_ref(&member.path)),
        &dir,
        password,
        &OpContext::default(),
        &limits,
    );
    let dest = dir.join(relative);
    let ready =
        outcome.as_ref().is_ok_and(|r| r.failed.is_empty()) && crate::safe_fs::is_plain_file(&dest);
    if !ready {
        let _ = fs::remove_dir_all(&dir);
        outcome?;
        bail!("the archive member could not be extracted");
    }
    temp_area()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .opened
        .insert(dest.clone(), location.clone());
    Ok(dest)
}

pub fn create(
    sources: &[PathBuf],
    destination: &Path,
    format: ArchiveFormat,
    compression: Compression,
    password: Option<&str>,
    ctx: &OpContext,
) -> Result<OpReport> {
    let start = Instant::now();
    let mut report = OpReport {
        operation: "Compress".into(),
        ..OpReport::default()
    };
    if ctx.finished(destination) {
        return Ok(ctx.report_so_far("Compress"));
    }
    if sources.is_empty() {
        bail!("nothing to compress");
    }
    if password.is_some() && format != ArchiveFormat::SevenZip {
        bail!("Choose 7z to protect the archive with a password");
    }
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let parent = parent.canonicalize()?;
    for source in sources {
        if source.is_dir() && parent.starts_with(source.canonicalize()?) {
            bail!("Choose a destination outside the folders being compressed");
        }
    }
    if destination.symlink_metadata().is_ok() {
        bail!("An item with that name already exists");
    }
    anyhow::ensure!(destination.file_name().is_some(), "missing archive name");
    let target = parent.join(destination.file_name().unwrap_or_default());
    let mut meter = Meter::new(sources, ctx);
    let mut resumed = None;
    if let Some((part, saved)) = ctx.journal.as_ref().and_then(Journal::saved) {
        let staging = Staging::over(part, ctx);
        let packed = pack::resume(
            sources,
            &staging.path,
            (format, compression),
            saved,
            &mut meter,
        );
        if packed.is_ok() || ctx.halted() {
            resumed = Some((staging, packed));
        }
    }
    let (mut staging, made) = match resumed {
        Some(resumed) => resumed,
        None => {
            (meter.items, meter.bytes) = (0, 0);
            if format == ArchiveFormat::SevenZip {
                let staging = Staging::over(draft::name_for(&target, &target, ctx)?, ctx);
                let made = {
                    let paths = (staging.path.as_path(), target.as_path());
                    create_seven(sources, paths, compression, password, &mut meter)
                };
                (staging, made)
            } else if format.is_tar() || format == ArchiveFormat::Zip {
                let (draft, part) = Draft::shown(&target, ctx)?;
                let staging = Staging::over(part, ctx);
                let how = (format, compression);
                let made = pack::pack(sources, &staging.path, draft.file, how, &mut meter);
                (staging, made)
            } else {
                bail!("this archive format cannot be created");
            }
        }
    };
    if made.is_err() && ctx.halt(&mut report) {
        staging.kept =
            report.suspended && ctx.journal.is_some() && format != ArchiveFormat::SevenZip;
        report.elapsed = start.elapsed();
        return Ok(report);
    }
    made?;
    report.items = if format == ArchiveFormat::SevenZip {
        sources.len() as u64
    } else {
        meter.items
    };
    report.bytes = meter.bytes;
    report.succeeded = report.items as usize;
    report.created.push(destination.to_path_buf());
    ctx.expect(
        destination,
        (Some(&staging.path), destination),
        report.clone(),
    )?;
    crate::safe_fs::rename_new(&staging.path, destination)?;
    report.elapsed = start.elapsed();
    Ok(report)
}

struct Meter<'a> {
    ctx: &'a OpContext,
    items: u64,
    bytes: u64,
    told: u64,
    total_items: u64,
    total_bytes: u64,
}

impl<'a> Meter<'a> {
    fn new(sources: &[PathBuf], ctx: &'a OpContext) -> Self {
        let (mut total_bytes, mut total_items) = (0u64, 0u64);
        for source in sources {
            let crate::operations::Work { bytes, items, .. } =
                crate::operations::estimate_work(source, ctx);
            total_bytes = total_bytes.saturating_add(bytes);
            total_items = total_items.saturating_add(items);
        }
        Self {
            ctx,
            items: 0,
            bytes: 0,
            told: 0,
            total_items,
            total_bytes,
        }
    }

    fn read(&mut self, bytes: u64, current: &Path) {
        self.bytes += bytes;
        if self.bytes - self.told >= REPORT_BYTES {
            self.tell(current);
        }
    }

    fn tell(&mut self, current: &Path) {
        self.told = self.bytes;
        self.ctx.report(crate::operations::Progress {
            operation: "Compress".into(),
            current: current.to_owned(),
            done_items: self.items,
            total_items: self.total_items,
            done_bytes: self.bytes,
            total_bytes: self.total_bytes,
            ..Default::default()
        });
    }

    fn finished(&mut self, current: &Path) {
        self.items += 1;
        self.tell(current);
    }
}

struct Metered<'m, 'a> {
    file: io::Take<File>,
    path: &'m Path,
    meter: &'m mut Meter<'a>,
}

impl<'m, 'a> Metered<'m, 'a> {
    fn new(file: File, length: u64, path: &'m Path, meter: &'m mut Meter<'a>) -> Self {
        Self {
            file: file.take(length),
            path,
            meter,
        }
    }
}

impl Read for Metered<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !self.meter.ctx.wait_here() {
            return Err(io::Error::other("cancelled"));
        }
        let read = self.file.read(buf)?;
        if read == 0 && self.file.limit() > 0 && !buf.is_empty() {
            return Err(io::Error::other(format!(
                "{} changed while it was being compressed",
                self.path.display()
            )));
        }
        self.meter.read(read as u64, self.path);
        Ok(read)
    }
}

fn percent_printed(output: &[u8]) -> Option<u64> {
    let end = output.iter().rposition(|byte| *byte == b'%')?;
    let start = output[..end]
        .iter()
        .rposition(|byte| !byte.is_ascii_digit())
        .map_or(0, |at| at + 1);
    std::str::from_utf8(&output[start..end])
        .ok()?
        .parse()
        .ok()
        .filter(|percent| *percent <= 100)
}

fn top_names(sources: &[PathBuf]) -> Vec<PathBuf> {
    let own: Vec<PathBuf> = sources
        .iter()
        .map(|source| PathBuf::from(source.file_name().unwrap_or_default()))
        .collect();
    let mut taken: HashSet<PathBuf> = own.iter().cloned().collect();
    let mut placed = HashSet::new();
    own.into_iter()
        .zip(sources)
        .map(|(name, source)| {
            if placed.insert(name.clone()) {
                return name;
            }
            let folder = source.is_dir() && !source.is_symlink();
            let free = crate::operations::unused(&name, folder, |name| taken.contains(name));
            taken.insert(free.clone());
            free
        })
        .collect()
}

struct Links(PathBuf);

impl Links {
    fn new() -> Result<Self> {
        let prefix = format!("{TEMP_PREFIX}-{}", std::process::id());
        let folder = crate::safe_fs::create_private_dir(&temp_base(), &prefix)?;
        Ok(Self(folder))
    }
}

impl Drop for Links {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn renamed_beside(sources: &[PathBuf]) -> Result<(Option<Links>, Vec<PathBuf>)> {
    let mut links = None;
    let mut given = Vec::with_capacity(sources.len());
    for (source, name) in sources.iter().zip(top_names(sources)) {
        if source.file_name() == Some(name.as_os_str()) {
            given.push(source.clone());
            continue;
        }
        let folder = match &mut links {
            Some(folder) => folder,
            none => none.insert(Links::new()?),
        };
        let link = folder.0.join(name);
        std::os::unix::fs::symlink(std::path::absolute(source)?, &link)?;
        given.push(link);
    }
    Ok((links, given))
}

fn create_seven(
    sources: &[PathBuf],
    (output, shown): (&Path, &Path),
    compression: Compression,
    password: Option<&str>,
    meter: &mut Meter,
) -> Result<()> {
    let seven = seven_tool().context("7-Zip is needed to create 7z archives")?;
    let (_links, sources) = renamed_beside(sources)?;
    let mut command = std::process::Command::new(seven);
    command
        .args(["a", "-y", "-spd", "-bso0", "-bsp1"])
        .arg(match compression {
            Compression::Fast => "-mx=1",
            Compression::Balanced => "-mx=5",
            Compression::Maximum => "-mx=9",
            Compression::None => "-mx=0",
        });
    if password.is_some() {
        command.args(["-p", "-mhe=on"]);
    }
    command
        .args(["-t7z", "--"])
        .arg(crate::process::path_arg(output))
        .current_dir("/");
    for source in &sources {
        command.arg(crate::process::path_arg(source));
    }
    command
        .process_group(0)
        .stdin(seven_input(password)?)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut seven =
        crate::process::Watched::new(command.spawn().context("7-Zip could not start")?)?;
    let mut printed = Vec::new();
    meter.tell(shown);
    loop {
        anyhow::ensure!(hold_while_paused(&seven, meter.ctx), "cancelled");
        let status = seven.step(SEVEN_POLL, &mut printed)?;
        if let Some(percent) = percent_printed(&printed) {
            meter.bytes = (u128::from(meter.total_bytes) * u128::from(percent) / 100) as u64;
            meter.tell(shown);
        }
        if let Some(status) = status {
            anyhow::ensure!(status.success(), "7-Zip could not create the archive");
            meter.bytes = meter.total_bytes;
            return Ok(());
        }
    }
}

pub fn suggested_name(
    single: Option<(&Path, bool)>,
    format: ArchiveFormat,
    taken: impl Fn(&str) -> bool,
) -> String {
    let stem = single
        .and_then(|(path, folder)| {
            if folder {
                path.file_name()
            } else {
                path.file_stem()
            }
        })
        .map_or_else(
            || "Archive".into(),
            |name| name.to_string_lossy().into_owned(),
        );
    let extension = format.label().to_ascii_lowercase();
    let plain = format!("{stem}.{extension}");
    if !taken(&plain) {
        return plain;
    }
    (2..)
        .map(|number| format!("{stem} ({number}).{extension}"))
        .find(|name| !taken(name))
        .unwrap_or(plain)
}

pub fn is_password_error(error: &anyhow::Error) -> bool {
    let text = error.to_string().to_ascii_lowercase();
    text.contains("password") || text.contains("encrypted") || text.contains("wrong passphrase")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip_round_trip_and_browse() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("a.txt"), "alpha").unwrap();
        fs::write(src.join("sub/b.txt"), "beta").unwrap();
        let zip_path = dir.path().join("test.zip");
        let report = create(
            std::slice::from_ref(&src),
            &zip_path,
            ArchiveFormat::Zip,
            Compression::Fast,
            None,
            &OpContext::default(),
        )
        .unwrap();
        assert!(report.ok());
        let catalog = catalog(&zip_path).unwrap();
        assert!(catalog.members.iter().any(|m| m.path == "src/a.txt"));
        let out = dir.path().join("out");
        extract(&zip_path, None, &out, None, &OpContext::default()).unwrap();
        assert_eq!(fs::read_to_string(out.join("src/a.txt")).unwrap(), "alpha");
    }
}

#[cfg(test)]
mod clash_tests {
    use super::*;

    #[test]
    fn sources_with_the_same_name_are_all_kept() {
        let dir = tempfile::tempdir().unwrap();
        let mut sources = Vec::new();
        for (parent, name) in [
            ("a", "note.txt"),
            ("b", "note.txt"),
            ("c", "note (2).txt"),
            ("a", "v1.2"),
            ("b", "v1.2"),
        ] {
            let path = dir.path().join(parent).join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            if name.ends_with(".txt") {
                fs::write(&path, parent).unwrap();
            } else {
                fs::create_dir(&path).unwrap();
                fs::write(path.join("inside"), parent).unwrap();
            }
            sources.push(path);
        }
        for (name, format) in [
            ("t.zip", ArchiveFormat::Zip),
            ("t.tar.gz", ArchiveFormat::TarGz),
            ("t.7z", ArchiveFormat::SevenZip),
        ] {
            if format == ArchiveFormat::SevenZip && seven_tool().is_none() {
                continue;
            }
            let made = dir.path().join(name);
            let ctx = OpContext::default();
            let report = create(&sources, &made, format, Compression::Fast, None, &ctx);
            assert!(report.unwrap().ok(), "{name}");
            let out = dir.path().join(format!("{name}-out"));
            extract(&made, None, &out, None, &OpContext::default()).unwrap();
            for (path, held) in [
                ("note.txt", "a"),
                ("note (3).txt", "b"),
                ("note (2).txt", "c"),
                ("v1.2/inside", "a"),
                ("v1.2 (2)/inside", "b"),
            ] {
                let found = fs::read_to_string(out.join(path)).unwrap_or_default();
                assert_eq!(found, held, "{name} {path}");
            }
        }
    }
}

#[cfg(test)]
mod seven_tests {
    use super::*;
    #[test]
    fn zip_keeps_backslashes_in_names() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        fs::create_dir(&src).unwrap();
        for name in ["a\\b.txt", "end\\"] {
            fs::write(src.join(name), name).unwrap();
        }
        let zip_path = dir.path().join("test.zip");
        let format = ArchiveFormat::Zip;
        let ctx = OpContext::default();
        let sources = std::slice::from_ref(&src);
        create(sources, &zip_path, format, Compression::Fast, None, &ctx).unwrap();
        let out = dir.path().join("out");
        extract(&zip_path, None, &out, None, &ctx).unwrap();
        for name in ["a\\b.txt", "end\\"] {
            assert_eq!(
                fs::read_to_string(out.join("src").join(name)).unwrap(),
                name
            );
        }
    }

    #[test]
    fn a_name_that_looks_like_a_pattern_packs_only_itself() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["*", "v?.txt", "v2.txt", "private.txt"] {
            fs::write(dir.path().join(name), name).unwrap();
        }
        for format in [ArchiveFormat::Zip, ArchiveFormat::SevenZip] {
            if format == ArchiveFormat::SevenZip && seven_tool().is_none() {
                continue;
            }
            for (at, name) in ["*", "v?.txt"].into_iter().enumerate() {
                let archive = dir.path().join(format!("{name}{at}.{}", format.label()));
                create(
                    &[dir.path().join(name)],
                    &archive,
                    format,
                    Compression::Fast,
                    None,
                    &OpContext::default(),
                )
                .unwrap();
                let catalog = catalog(&archive).unwrap();
                let packed: Vec<_> = catalog.members.iter().map(|m| m.path.as_str()).collect();
                assert_eq!(packed, [name], "{format:?}");
            }
        }
    }

    #[test]
    fn seven_zip_marks_folders() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src/sub")).unwrap();
        std::fs::write(dir.path().join("src/a.txt"), "a").unwrap();
        if crate::xdg::which("7z").is_none() {
            return;
        }
        let archive = dir.path().join("test.7z");
        let status = std::process::Command::new("7z")
            .arg("a")
            .arg(&archive)
            .arg(dir.path().join("src"))
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
        let catalog = catalog(&archive).unwrap();
        assert!(catalog.members.iter().any(|m| m.path == "src" && m.is_dir));
    }

    #[test]
    fn chosen_items_land_under_the_names_they_were_given() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("pack");
        fs::create_dir_all(pack.join("deep/box")).unwrap();
        fs::write(pack.join("deep/box/one.txt"), "one").unwrap();
        fs::write(pack.join("deep/two.txt"), "two").unwrap();
        fs::write(pack.join("left.txt"), "left").unwrap();
        std::os::unix::fs::symlink("two.txt", pack.join("deep/near")).unwrap();
        std::os::unix::fs::symlink("../left.txt", pack.join("deep/far")).unwrap();
        let named = [
            ("pack/deep/box", "box (2)"),
            ("pack/deep/two.txt", "two.txt"),
            ("pack/deep/near", "near"),
            ("pack/deep/far", "far"),
        ]
        .map(|(member, name)| (member.to_owned(), name.to_owned()));
        for format in [
            ArchiveFormat::Zip,
            ArchiveFormat::Tar,
            ArchiveFormat::SevenZip,
        ] {
            if format == ArchiveFormat::SevenZip && seven_tool().is_none() {
                continue;
            }
            let archive = dir.path().join(format!("out.{}", format.label()));
            let ctx = OpContext::default();
            create(
                std::slice::from_ref(&pack),
                &archive,
                format,
                Compression::Fast,
                None,
                &ctx,
            )
            .unwrap();
            let dest = dir.path().join(format!("to-{}", format.label()));
            fs::create_dir_all(dest.join("box")).unwrap();
            fs::write(dest.join("box/mine.txt"), "mine").unwrap();
            let report = extract_named(&archive, &named, &dest, None, &ctx).unwrap();
            let mut found: Vec<_> = fs::read_dir(&dest)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            found.retain(|name| name != "far");
            found.sort();
            assert!(!dest.join("far").is_symlink(), "{format:?}");
            assert_eq!(
                found,
                ["box", "box (2)", "near", "two.txt"],
                "{format:?}: {:?}",
                report.failed
            );
            assert_eq!(
                fs::read_to_string(dest.join("box (2)/one.txt")).unwrap(),
                "one"
            );
            assert_eq!(fs::read_to_string(dest.join("near")).unwrap(), "two");
            assert_eq!(fs::read_dir(dest.join("box")).unwrap().count(), 1);
        }
    }

    #[test]
    fn listed_times_match_the_packed_files() {
        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("note.txt");
        fs::write(&note, "alpha").unwrap();
        let packed = fs::metadata(&note).unwrap().modified().unwrap();
        for format in [
            ArchiveFormat::Zip,
            ArchiveFormat::Tar,
            ArchiveFormat::SevenZip,
        ] {
            if format == ArchiveFormat::SevenZip && seven_tool().is_none() {
                continue;
            }
            let archive = dir.path().join(format!("out.{}", format.label()));
            create(
                std::slice::from_ref(&note),
                &archive,
                format,
                Compression::Fast,
                None,
                &OpContext::default(),
            )
            .unwrap();
            let listed = catalog(&archive).unwrap().members[0].modified.unwrap();
            let apart = packed
                .duration_since(listed)
                .unwrap_or_else(|e| e.duration());
            assert!(apart <= Duration::from_secs(2), "{format:?}: {apart:?}");
        }
    }

    #[test]
    fn protected_archives_open_only_with_the_right_password() {
        let Some(seven) = seven_tool() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("Documents")).unwrap();
        fs::write(dir.path().join("Documents/note.md"), "alpha").unwrap();
        fs::write(dir.path().join("[a].txt"), "beta").unwrap();
        for (name, method) in [
            ("a.zip", "-mem=AES256"),
            ("b.zip", "-mem=ZipCrypto"),
            ("c.7z", "-mhe=off"),
        ] {
            let made = std::process::Command::new(&seven)
                .current_dir(dir.path())
                .args(["a", "-psecret", method, name, "Documents", "[a].txt"])
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(made.success(), "{name}");
            let archive = dir.path().join(name);
            let out = dir.path().join(format!("{name} out"));
            let open = |password, members: Option<&[String]>| {
                extract(&archive, members, &out, password, &OpContext::default())
            };
            for password in [None, Some("nope")] {
                let error = open(password, None).unwrap_err();
                assert!(is_password_error(&error), "{name}: {error:#}");
                assert!(stopped_report(&error, archive.clone(), &out).locked);
                assert!(!out.exists(), "{name} left a folder behind");
            }
            open(Some("secret"), Some(&["Documents".into()])).unwrap();
            assert!(!out.join("[a].txt").exists());
            assert_eq!(fs::read(out.join("Documents/note.md")).unwrap(), b"alpha");
            open(Some("secret"), Some(&["[a].txt".into()])).unwrap();
            assert_eq!(fs::read(out.join("[a].txt")).unwrap(), b"beta");
        }
    }

    #[test]
    fn folders_inside_an_archive_say_what_they_hold() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src/deep")).unwrap();
        fs::write(dir.path().join("src/deep/a"), "12345").unwrap();
        fs::write(dir.path().join("src/b"), "123").unwrap();
        let archive = dir.path().join("photos.tar.gz");
        create(
            &[dir.path().join("src")],
            &archive,
            ArchiveFormat::TarGz,
            Compression::Fast,
            None,
            &OpContext::default(),
        )
        .unwrap();
        let place = ArchiveLocation {
            source: archive.clone(),
            inner: Vec::new(),
        };
        let listed = list_folder(&place, ListOptions::default()).unwrap();
        assert_eq!(listed[0].folder_items(), Some(3));
        assert_eq!(listed[0].folder_size(), Some(8));
        assert_eq!(folder_name(&archive), "photos");
        assert_eq!(folder_name(Path::new("/x/v1.2.zip")), "v1.2");
        assert_eq!(folder_name(Path::new("/x/a.tgz")), "a");
        let out = dir.path().join("out");
        extract(
            &archive,
            Some(&["src/deep".into()]),
            &out,
            None,
            &OpContext::default(),
        )
        .unwrap();
        assert!(out.join("src/deep/a").exists());
        assert!(!out.join("src/b").exists());
    }

    #[test]
    fn compression_refuses_unprotected_output_and_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("a");
        fs::write(&source, "data").unwrap();
        let archive = dir.path().join("a.zip");
        let compress = |password| {
            create(
                std::slice::from_ref(&source),
                &archive,
                ArchiveFormat::Zip,
                Compression::Fast,
                password,
                &OpContext::default(),
            )
        };
        assert!(compress(Some("secret")).is_err());
        assert!(!archive.exists());
        fs::write(&archive, "existing").unwrap();
        assert!(compress(None).is_err());
        assert_eq!(fs::read(archive).unwrap(), b"existing");
    }

    #[test]
    fn encrypted_seven_zip_opens_with_password() {
        if crate::xdg::which("7z").is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.txt"), "alpha").unwrap();
        let archive = dir.path().join("secret.7z");
        let password = "tést with spaces #";
        create(
            &[dir.path().join("src")],
            &archive,
            ArchiveFormat::SevenZip,
            Compression::Fast,
            Some(password),
            &OpContext::default(),
        )
        .unwrap();
        assert!(catalog(&archive).is_err());
        assert!(catalog_with_password(&archive, Some("wrong")).is_err());
        let catalog = catalog_with_password(&archive, Some(password)).unwrap();
        assert!(cached_catalog(&archive).is_none());
        assert!(catalog_with_password(&archive, Some("wrong")).is_err());
        assert!(catalog.members.iter().any(|m| m.path == "src/a.txt"));
        let out = dir.path().join("out");
        extract(&archive, None, &out, Some(password), &OpContext::default()).unwrap();
        assert_eq!(
            std::fs::read_to_string(out.join("src/a.txt")).unwrap(),
            "alpha"
        );
    }
}

#[cfg(test)]
mod hostile_tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    const BLOCK: usize = 512;

    fn raw_header(name: &str, kind: tar::EntryType, link: &str, size: u64) -> tar::Header {
        let mut header = tar::Header::new_old();
        header.set_entry_type(kind);
        header.set_mode(0o644);
        header.set_size(size);
        {
            let old = header.as_old_mut();
            old.name[..name.len()].copy_from_slice(name.as_bytes());
            old.linkname[..link.len()].copy_from_slice(link.as_bytes());
        }
        header.set_cksum();
        header
    }

    struct Tarball(tar::Builder<Vec<u8>>);

    impl Tarball {
        fn new() -> Self {
            Tarball(tar::Builder::new(Vec::new()))
        }

        fn file(mut self, name: &str, data: &[u8]) -> Self {
            let header = raw_header(name, tar::EntryType::Regular, "", data.len() as u64);
            self.0.append(&header, data).unwrap();
            self
        }

        fn dir(mut self, name: &str) -> Self {
            let header = raw_header(name, tar::EntryType::Directory, "", 0);
            self.0.append(&header, &[][..]).unwrap();
            self
        }

        fn symlink(mut self, name: &str, target: &str) -> Self {
            let header = raw_header(name, tar::EntryType::Symlink, target, 0);
            self.0.append(&header, &[][..]).unwrap();
            self
        }

        fn hardlink(mut self, name: &str, target: &str) -> Self {
            let header = raw_header(name, tar::EntryType::Link, target, 0);
            self.0.append(&header, &[][..]).unwrap();
            self
        }

        fn write(self, path: &Path) {
            fs::write(path, self.0.into_inner().unwrap()).unwrap();
        }
    }

    struct Scene {
        _dir: tempfile::TempDir,
        root: PathBuf,
        outside: PathBuf,
        dest: PathBuf,
        archive: PathBuf,
    }

    fn scene(name: &str) -> Scene {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let outside = root.join("outside");
        fs::create_dir(&outside).unwrap();
        Scene {
            dest: root.join("dest"),
            archive: root.join(name),
            root,
            outside,
            _dir: dir,
        }
    }

    fn run(scene: &Scene) -> Result<OpReport> {
        extract(
            &scene.archive,
            None,
            &scene.dest,
            None,
            &OpContext::default(),
        )
    }

    fn exists(path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok()
    }

    #[test]
    fn symlink_then_file_cannot_write_outside() {
        let s = scene("evil.tar");
        Tarball::new()
            .symlink("a", s.outside.to_str().unwrap())
            .file("a/x", b"pwned")
            .write(&s.archive);
        let _ = run(&s);
        assert!(!exists(&s.outside.join("x")));
        assert!(!fs::symlink_metadata(s.dest.join("a")).is_ok_and(|m| m.file_type().is_symlink()));
    }

    #[test]
    fn relative_links_that_leave_the_folder_are_dropped() {
        let s = scene("rel.tar");
        Tarball::new()
            .symlink("up", "../outside")
            .dir("d")
            .symlink("d/deep", "../../outside")
            .file("ok.txt", b"fine")
            .write(&s.archive);
        let report = run(&s).unwrap();
        assert!(!exists(&s.dest.join("up")));
        assert!(!exists(&s.dest.join("d/deep")));
        assert_eq!(report.failed.len(), 2);
        assert_eq!(fs::read(s.dest.join("ok.txt")).unwrap(), b"fine");
    }

    #[test]
    fn links_made_to_escape_later_are_removed() {
        let s = scene("later.tar");
        Tarball::new()
            .symlink("a", "b/..")
            .symlink("b", ".")
            .write(&s.archive);
        let report = run(&s).unwrap();
        assert!(!exists(&s.dest.join("a")));
        assert!(exists(&s.dest.join("b")));
        assert_eq!(report.failed.len(), 1);
    }

    #[test]
    fn links_staying_inside_are_kept() {
        let s = scene("inside.tar");
        Tarball::new()
            .dir("d")
            .file("d/real.txt", b"data")
            .symlink("d/alias", "real.txt")
            .write(&s.archive);
        run(&s).unwrap();
        assert_eq!(fs::read(s.dest.join("d/alias")).unwrap(), b"data");
    }

    #[test]
    fn compressing_what_cannot_be_read_names_it_plainly() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let sealed = dir.path().join("sealed");
        fs::create_dir(&sealed).unwrap();
        fs::write(sealed.join("inside"), "x").unwrap();
        for (path, open) in [(sealed.join("inside"), 0o644), (sealed.clone(), 0o755)] {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
            for (name, format) in [("a.zip", ArchiveFormat::Zip), ("a.tar", ArchiveFormat::Tar)] {
                let error = create(
                    std::slice::from_ref(&sealed),
                    &dir.path().join(name),
                    format,
                    Compression::Fast,
                    None,
                    &Default::default(),
                )
                .unwrap_err();
                let name = path.file_name().unwrap().display();
                let said = format!("You don’t have permission to read “{name}”");
                assert_eq!(format!("{error:#}"), said);
            }
            fs::set_permissions(&path, fs::Permissions::from_mode(open)).unwrap();
        }
    }

    #[test]
    fn a_blocked_member_is_reported_without_stopping_the_rest() {
        let s = scene("blocked.tar");
        Tarball::new()
            .file("a.txt", b"a")
            .file("b.txt", b"b")
            .write(&s.archive);
        fs::create_dir_all(s.dest.join("b.txt")).unwrap();
        let report = run(&s).unwrap();
        assert_eq!(report.items, 1);
        assert_eq!(report.created, [s.dest.join("a.txt")]);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].0, s.dest.join("b.txt"));
        assert_eq!(fs::read(s.dest.join("a.txt")).unwrap(), b"a");
        assert!(s.dest.join("b.txt").is_dir());
    }

    #[test]
    fn cancelling_extraction_keeps_finished_files_without_partials() {
        use std::sync::atomic::Ordering;
        let s = scene("cancel.tar");
        Tarball::new()
            .file("a", b"a")
            .file("b", &vec![7u8; 4096])
            .file("c", b"c")
            .write(&s.archive);
        let mut ctx = OpContext::default();
        let cancel = ctx.cancel.clone();
        ctx.progress = Some(Arc::new(move |_| {
            cancel.store(true, Ordering::Relaxed);
        }));
        let catalog = catalog(&s.archive).unwrap();
        let report = extract_into(
            &catalog,
            None,
            &s.dest,
            None,
            &ctx,
            &ExtractLimits::default(),
        )
        .unwrap();
        assert!(report.cancelled);
        assert_eq!(report.items, 1);
        assert_eq!(report.created, [s.dest.join("a")]);
        assert_eq!(fs::read(s.dest.join("a")).unwrap(), b"a");
        assert!(!exists(&s.dest.join("b")));
        assert!(!exists(&s.dest.join("c")));
    }

    #[test]
    fn cancelling_extraction_does_not_create_pending_links() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let s = scene("cancel-links.tar");
        Tarball::new()
            .symlink("alias", "a")
            .file("a", b"a")
            .file("c", b"c")
            .write(&s.archive);
        let mut ctx = OpContext::default();
        let cancel = ctx.cancel.clone();
        let calls = AtomicUsize::new(0);
        ctx.progress = Some(Arc::new(move |_| {
            if calls.fetch_add(1, Ordering::Relaxed) == 1 {
                cancel.store(true, Ordering::Relaxed);
            }
        }));
        let catalog = catalog(&s.archive).unwrap();
        let report = extract_into(
            &catalog,
            None,
            &s.dest,
            None,
            &ctx,
            &ExtractLimits::default(),
        )
        .unwrap();
        assert!(report.cancelled);
        assert_eq!(fs::read(s.dest.join("a")).unwrap(), b"a");
        assert!(!exists(&s.dest.join("alias")));
        assert!(!exists(&s.dest.join("c")));
    }

    #[test]
    fn a_full_disk_while_writing_a_file_is_not_treated_as_corruption() {
        struct Full;
        impl Write for Full {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::from_raw_os_error(libc::ENOSPC))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut input = io::Cursor::new(vec![7u8; 32]);
        let mut budget = Budget {
            cap: 1024,
            bytes_left: 1024,
            entries_left: 1,
        };
        match copy_capped(
            &mut input,
            &mut Full,
            &mut budget,
            1024,
            &OpContext::default(),
            &|_| {},
        )
        .unwrap()
        {
            Fill::WriteFailed(e) => assert_eq!(e.raw_os_error(), Some(libc::ENOSPC)),
            _ => panic!("expected a write failure"),
        }
    }

    #[test]
    fn hardlinks_to_outside_paths_are_refused() {
        let s = scene("hard.tar");
        let secret = s.outside.join("secret.txt");
        fs::write(&secret, "secret").unwrap();
        Tarball::new()
            .hardlink("h", secret.to_str().unwrap())
            .hardlink("g", "../outside/secret.txt")
            .hardlink("m", "missing.txt")
            .write(&s.archive);
        let result = run(&s);
        assert!(!exists(&s.dest.join("h")));
        assert!(!exists(&s.dest.join("g")));
        assert!(!exists(&s.dest.join("m")));
        assert_eq!(fs::metadata(&secret).unwrap().nlink(), 1);
        if let Ok(report) = result {
            assert_eq!(report.failed.len(), 3);
        }
    }

    #[test]
    fn hardlinks_between_extracted_files_work() {
        let s = scene("hard-ok.tar");
        Tarball::new()
            .file("one.txt", b"same")
            .hardlink("two.txt", "one.txt")
            .write(&s.archive);
        run(&s).unwrap();
        assert_eq!(fs::read(s.dest.join("two.txt")).unwrap(), b"same");
    }

    #[test]
    fn parent_directory_names_are_refused() {
        let s = scene("dots.tar");
        Tarball::new()
            .file("../outside/evil.txt", b"x")
            .write(&s.archive);
        assert!(run(&s).is_err());
        assert!(!exists(&s.outside.join("evil.txt")));
        let s = scene("abs.tar");
        let target = s.outside.join("abs.txt");
        Tarball::new()
            .file(target.to_str().unwrap(), b"x")
            .write(&s.archive);
        assert!(run(&s).is_err());
        assert!(!exists(&target));
    }

    #[test]
    fn existing_links_in_the_destination_are_not_written_through() {
        let s = scene("through.tar");
        fs::create_dir(&s.dest).unwrap();
        std::os::unix::fs::symlink(&s.outside, s.dest.join("dir")).unwrap();
        let victim = s.outside.join("victim.txt");
        fs::write(&victim, "original").unwrap();
        std::os::unix::fs::symlink(&victim, s.dest.join("file.txt")).unwrap();
        Tarball::new()
            .file("dir/x", b"pwned")
            .file("file.txt", b"pwned")
            .write(&s.archive);
        let report = run(&s).unwrap();
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].0, s.dest.join("dir/x"));
        assert!(!exists(&s.outside.join("x")));
        assert_eq!(fs::read_to_string(&victim).unwrap(), "original");
        assert_eq!(
            fs::read_to_string(s.dest.join("file.txt")).unwrap(),
            "pwned"
        );
    }

    #[test]
    fn entry_counts_are_capped() {
        let s = scene("many.tar");
        let mut tarball = Tarball::new();
        for i in 0..10 {
            tarball = tarball.file(&format!("f{i}"), b"x");
        }
        tarball.write(&s.archive);
        let catalog = catalog(&s.archive).unwrap();
        let limits = ExtractLimits {
            entries: 3,
            ..ExtractLimits::default()
        };
        let result = extract_into(
            &catalog,
            None,
            &s.dest,
            None,
            &OpContext::default(),
            &limits,
        );
        assert!(result.unwrap_err().to_string().contains("too many files"));
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn packed(data: &[u8], format: ArchiveFormat) -> Vec<u8> {
        match format {
            ArchiveFormat::TarGz => gzip(data),
            ArchiveFormat::TarZst => {
                let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
                encoder.write_all(data).unwrap();
                encoder.finish().unwrap()
            }
            _ => unreachable!(),
        }
    }

    fn compressed_tar_formats() -> [(&'static str, ArchiveFormat); 2] {
        [
            ("archive.tar.gz", ArchiveFormat::TarGz),
            ("archive.tar.zst", ArchiveFormat::TarZst),
        ]
    }

    #[test]
    fn single_streams_that_expand_too_much_stop() {
        let s = scene("zeros.gz");
        fs::write(&s.archive, gzip(&vec![0u8; 8 << 20])).unwrap();
        let catalog = catalog(&s.archive).unwrap();
        let limits = ExtractLimits {
            ratio: 10,
            ratio_floor: 4096,
            ..ExtractLimits::default()
        };
        let result = extract_into(
            &catalog,
            None,
            &s.dest,
            None,
            &OpContext::default(),
            &limits,
        );
        assert!(result.unwrap_err().to_string().contains("expands"));
        assert!(!exists(&s.dest.join("zeros")));
    }

    #[test]
    fn single_streams_within_the_ratio_extract() {
        let s = scene("text.txt.gz");
        fs::write(&s.archive, gzip(b"hello hello hello")).unwrap();
        run(&s).unwrap();
        assert_eq!(
            fs::read_to_string(s.dest.join("text.txt")).unwrap(),
            "hello hello hello"
        );
    }

    #[test]
    fn total_bytes_are_capped_for_tar_streams() {
        let s = scene("big.tar.gz");
        let mut tarball = Tarball::new();
        for i in 0..4 {
            tarball = tarball.file(&format!("f{i}"), &vec![7u8; 400 * 1024]);
        }
        let bytes = tarball.0.into_inner().unwrap();
        fs::write(&s.archive, gzip(&bytes)).unwrap();
        let catalog = catalog(&s.archive).unwrap();
        let limits = ExtractLimits {
            bytes: 1 << 20,
            ..ExtractLimits::default()
        };
        let result = extract_into(
            &catalog,
            None,
            &s.dest,
            None,
            &OpContext::default(),
            &limits,
        );
        assert!(result.unwrap_err().to_string().contains("expands"));
    }

    #[test]
    fn a_limit_stops_extraction_but_keeps_the_finished_report() {
        let s = scene("partial.tar");
        Tarball::new()
            .file("a", b"small")
            .file("b", &vec![7u8; 8192])
            .write(&s.archive);
        let catalog = catalog(&s.archive).unwrap();
        let limits = ExtractLimits {
            bytes: 4096,
            ..ExtractLimits::default()
        };
        let error = extract_into(
            &catalog,
            None,
            &s.dest,
            None,
            &OpContext::default(),
            &limits,
        )
        .unwrap_err();
        assert!(error.to_string().contains("expands"), "{error}");
        let report = interrupted_report(&error).unwrap();
        assert_eq!(report.items, 1);
        assert_eq!(report.created, [s.dest.join("a")]);
        assert_eq!(fs::read(s.dest.join("a")).unwrap(), b"small");
        assert!(!exists(&s.dest.join("b")));
    }

    #[test]
    fn scanning_stops_at_the_byte_limit() {
        let s = scene("scan.tar.gz");
        let mut tarball = Tarball::new();
        for i in 0..8 {
            tarball = tarball.file(&format!("f{i}"), &vec![1u8; 64 * BLOCK]);
        }
        fs::write(&s.archive, gzip(&tarball.0.into_inner().unwrap())).unwrap();
        let reader = open_stream(
            &s.archive,
            ArchiveFormat::TarGz,
            100 * BLOCK as u64,
            Duration::from_secs(3600),
        )
        .unwrap();
        let mut archive = tar::Archive::new(reader);
        let walked: Result<Vec<_>, _> = archive.entries().unwrap().collect();
        assert!(walked.is_err());
    }

    fn zip_with(path: &Path, entries: &[(&str, &[u8])]) {
        let file = File::create(path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in entries {
            writer.start_file(*name, options).unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap();
    }

    #[test]
    fn zip_names_outside_the_folder_are_refused() {
        let s = scene("evil.zip");
        zip_with(&s.archive, &[("../outside/evil.txt", b"x")]);
        assert!(run(&s).is_err());
        assert!(!exists(&s.outside.join("evil.txt")));
    }

    #[test]
    fn zip_bombs_stop_at_the_byte_cap_and_leave_nothing() {
        let s = scene("bomb.zip");
        zip_with(&s.archive, &[("zeros.bin", &vec![0u8; 8 << 20])]);
        let catalog = catalog(&s.archive).unwrap();
        let limits = ExtractLimits {
            bytes: 1 << 20,
            ..ExtractLimits::default()
        };
        let result = extract_into(
            &catalog,
            None,
            &s.dest,
            None,
            &OpContext::default(),
            &limits,
        );
        assert!(result.unwrap_err().to_string().contains("expands"));
        assert!(!exists(&s.dest.join("zeros.bin")));
        let ratio = ExtractLimits {
            ratio: 10,
            ratio_floor: 4096,
            ..ExtractLimits::default()
        };
        let result = extract_into(&catalog, None, &s.dest, None, &OpContext::default(), &ratio);
        assert!(result.is_err());
        assert!(!exists(&s.dest.join("zeros.bin")));
    }

    #[test]
    fn zip_links_are_checked_like_tar_links() {
        let s = scene("links.zip");
        let file = File::create(&s.archive).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let plain = zip::write::SimpleFileOptions::default();
        writer.start_file("real.txt", plain).unwrap();
        writer.write_all(b"data").unwrap();
        writer.add_symlink("alias", "real.txt", plain).unwrap();
        writer.add_symlink("escape", "../outside", plain).unwrap();
        writer.finish().unwrap();
        run(&s).unwrap();
        assert_eq!(fs::read(s.dest.join("alias")).unwrap(), b"data");
        assert!(!exists(&s.dest.join("escape")));
    }

    #[test]
    fn xz_streams_extract_under_the_memory_limit() {
        let s = scene("note.txt.xz");
        let mut encoder = xz2::write::XzEncoder::new(Vec::new(), 3);
        encoder.write_all(b"xz text").unwrap();
        fs::write(&s.archive, encoder.finish().unwrap()).unwrap();
        run(&s).unwrap();
        assert_eq!(
            fs::read_to_string(s.dest.join("note.txt")).unwrap(),
            "xz text"
        );
    }

    #[test]
    fn tar_listing_stops_at_the_entry_cap() {
        let s = scene("list.tar");
        Tarball::new()
            .file("a", b"1")
            .file("b", b"2")
            .write(&s.archive);
        assert_eq!(
            read_tar(File::open(&s.archive).unwrap(), ArchiveFormat::Tar)
                .unwrap()
                .len(),
            2
        );
    }

    fn members_open_from_private_unique_folders() {
        let s = scene("outer.zip");
        zip_with(&s.archive, &[("docs/a.txt", b"alpha"), ("b.txt", b"beta")]);
        let location = ArchiveLocation {
            source: s.archive.clone(),
            inner: vec!["docs".into()],
        };
        let first = extract_member_to_temp(&location, "a.txt", None).unwrap();
        let again = extract_member_to_temp(&location, "a.txt", None).unwrap();
        assert_ne!(first, again);
        assert_eq!(fs::read(&first).unwrap(), b"alpha");
        assert_eq!(first.file_name().unwrap(), "a.txt");
        let private = first.parent().unwrap().parent().unwrap();
        assert_eq!(fs::metadata(private).unwrap().mode() & 0o777, 0o700);
        assert_eq!(
            fs::metadata(private.parent().unwrap()).unwrap().mode() & 0o777,
            0o700
        );
        let folder = ArchiveLocation {
            source: s.archive.clone(),
            inner: Vec::new(),
        };
        assert!(extract_member_to_temp(&folder, "docs", None).is_err());
        assert!(extract_member_to_temp(&folder, "nope.txt", None).is_err());
    }

    fn nested_archives_stop_at_the_depth_limit() {
        let s = scene("level0.zip");
        let mut inner = fs::read({
            let leaf = s.root.join("leaf.zip");
            zip_with(&leaf, &[("leaf.txt", b"bottom")]);
            leaf
        })
        .unwrap();
        for level in 1..=NESTED_ARCHIVE_DEPTH {
            let path = s.root.join(format!("wrap{level}.zip"));
            zip_with(&path, &[("next.zip", &inner)]);
            inner = fs::read(path).unwrap();
        }
        fs::write(&s.archive, &inner).unwrap();
        let mut source = s.archive.clone();
        let mut opened = 0;
        loop {
            let location = ArchiveLocation {
                source: source.clone(),
                inner: Vec::new(),
            };
            let name = if opened < NESTED_ARCHIVE_DEPTH {
                "next.zip"
            } else {
                "leaf.txt"
            };
            match extract_member_to_temp(&location, name, None) {
                Ok(next) => {
                    opened += 1;
                    source = next;
                }
                Err(e) => {
                    assert!(e.to_string().contains("nested too deeply"), "{e}");
                    break;
                }
            }
            assert!(opened <= NESTED_ARCHIVE_DEPTH + 1);
        }
        assert_eq!(opened, NESTED_ARCHIVE_DEPTH);
    }

    fn temp_cleanup_removes_every_extracted_file() {
        let s = scene("clean.zip");
        zip_with(&s.archive, &[("a.txt", b"alpha")]);
        let location = ArchiveLocation {
            source: s.archive.clone(),
            inner: Vec::new(),
        };
        let path = extract_member_to_temp(&location, "a.txt", None).unwrap();
        assert!(path.exists());
        let nested = crate::Location::Archive(ArchiveLocation {
            source: path.clone(),
            inner: Vec::new(),
        });
        let outer = crate::Location::Archive(location.clone());
        assert_eq!(nested.parent(), Some(outer.clone()));
        let crumbs = nested.breadcrumbs();
        assert_eq!(crumbs.last().unwrap(), &("a.txt".into(), nested));
        assert_eq!(crumbs[..crumbs.len() - 1], outer.breadcrumbs());
        assert_eq!(folder_beside(&path), s.archive.parent().unwrap());
        let mut shown = s.archive.clone();
        shown.extend(&location.inner);
        assert_eq!(
            shown_path(&path.join("deep/b.txt")),
            shown.join("a.txt/deep/b.txt")
        );
        cleanup_temp();
        assert!(!path.exists());
    }

    #[test]
    fn temporary_members_are_private_bounded_and_cleaned_up() {
        members_open_from_private_unique_folders();
        nested_archives_stop_at_the_depth_limit();
        temp_cleanup_removes_every_extracted_file();
    }

    fn seven_available() -> bool {
        seven_tool().is_some()
    }

    fn pack_seven(s: &Scene, files: &[(&str, &[u8])]) {
        let src = s.root.join("src");
        for (name, contents) in files {
            let path = src.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
        let status = std::process::Command::new(seven_tool().unwrap())
            .current_dir(&src)
            .args(["a", "-bso0", "-mx=0", "-ms=off"])
            .arg(&s.archive)
            .arg(".")
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn a_damaged_seven_zip_member_is_named_and_the_rest_still_land() {
        if !seven_available() {
            return;
        }
        let s = scene("damaged.7z");
        let torn = b"these bytes will be damaged";
        pack_seven(&s, &[("fine", b"fine"), ("inner/torn : one", torn)]);
        let mut bytes = fs::read(&s.archive).unwrap();
        let at = bytes.windows(torn.len()).position(|part| part == torn);
        bytes[at.unwrap()] ^= 0xff;
        fs::write(&s.archive, bytes).unwrap();
        let report = run(&s).unwrap();
        let failed: Vec<_> = report.failed.iter().map(|(path, _)| path).collect();
        assert_eq!(failed, [&s.dest.join("inner/torn : one")]);
        assert_eq!((report.items, report.bytes), (1, 4));
        assert_eq!(fs::read(s.dest.join("fine")).unwrap(), b"fine");
        assert!(!exists(&s.dest.join("inner/torn : one")));
    }

    #[test]
    fn a_blocked_seven_zip_member_is_reported_without_stopping_the_rest() {
        if !seven_available() {
            return;
        }
        let s = scene("blocked.7z");
        pack_seven(
            &s,
            &[
                ("a", b"a"),
                ("b", b"b"),
                ("inner/c", b"c"),
                ("inner/d", b"d"),
            ],
        );
        for taken in ["a", "inner/c"] {
            fs::create_dir_all(s.dest.join(taken)).unwrap();
            fs::write(s.dest.join(taken).join("mine"), "mine").unwrap();
        }
        let report = run(&s).unwrap();
        let mut failed: Vec<_> = report.failed.iter().map(|(path, _)| path.clone()).collect();
        failed.sort();
        assert_eq!(failed, [s.dest.join("a"), s.dest.join("inner/c")]);
        assert_eq!(report.items, 2);
        assert!(!report.created.contains(&s.dest.join("a")));
        assert_eq!(fs::read(s.dest.join("b")).unwrap(), b"b");
        assert_eq!(fs::read(s.dest.join("inner/d")).unwrap(), b"d");
        assert_eq!(fs::read(s.dest.join("a/mine")).unwrap(), b"mine");
    }

    #[test]
    fn cancelling_a_seven_zip_extraction_reports_every_file_as_skipped() {
        if !seven_available() {
            return;
        }
        let s = scene("cancelled.7z");
        pack_seven(&s, &[("a", b"a"), ("inner/b", b"b")]);
        let ctx = OpContext::default();
        ctx.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        let report = extract(&s.archive, None, &s.dest, None, &ctx).unwrap();
        assert!(report.cancelled);
        assert_eq!((report.items, report.skipped), (0, 2));
        assert!(report.created.is_empty());
        assert_eq!(fs::read_dir(&s.dest).unwrap().count(), 0);
    }

    #[test]
    fn seven_zip_members_named_like_list_files_extract_only_themselves() {
        if !seven_available() {
            return;
        }
        let s = scene("lists.7z");
        pack_seven(&s, &[("@list", b"list"), ("@inner/a", b"a"), ("b", b"b")]);
        let chosen = ["@list".to_owned(), "@inner".to_owned()];
        let ctx = OpContext::default();
        let report = extract(&s.archive, Some(&chosen), &s.dest, None, &ctx).unwrap();
        assert!(report.ok(), "{:?}", report.failed);
        assert_eq!(fs::read(s.dest.join("@list")).unwrap(), b"list");
        assert_eq!(fs::read(s.dest.join("@inner/a")).unwrap(), b"a");
        assert!(!exists(&s.dest.join("b")));
    }

    #[test]
    fn staged_files_never_run_as_their_owner() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tool");
        fs::write(&file, "tool").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o6755)).unwrap();
        assert!(clean_staging(dir.path()).unwrap().is_empty());
        let mode = fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o755);
    }

    #[test]
    fn seven_zip_links_cannot_escape_the_folder() {
        if !seven_available() {
            return;
        }
        let s = scene("links.7z");
        let src = s.root.join("src");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("a.txt"), "a").unwrap();
        std::os::unix::fs::symlink(&s.outside, src.join("abs")).unwrap();
        std::os::unix::fs::symlink("../../outside", src.join("rel")).unwrap();
        std::os::unix::fs::symlink("a.txt", src.join("fine")).unwrap();
        let status = std::process::Command::new(seven_tool().unwrap())
            .current_dir(&src)
            .args(["a", "-snl", "-bd"])
            .arg(&s.archive)
            .args(["a.txt", "abs", "rel", "fine"])
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
        run(&s).unwrap();
        for name in ["abs", "rel"] {
            let link = s.dest.join(name);
            if let Ok(target) = fs::read_link(&link) {
                assert!(resolves_inside(&s.dest, &s.dest, &target), "{name} escaped");
            }
        }
        assert_eq!(fs::read_to_string(s.dest.join("a.txt")).unwrap(), "a");
        assert!(
            fs::read_dir(&s.dest)
                .unwrap()
                .flatten()
                .all(|e| !e.file_name().to_string_lossy().starts_with(".tally"))
        );
    }

    #[test]
    fn duplicate_folders_keep_the_last_mode_and_time() {
        use std::os::unix::fs::PermissionsExt;
        let s = scene("duplicate.tar");
        let mut builder = tar::Builder::new(Vec::new());
        for (mode, mtime) in [(0o700, 1_600_000_000), (0o750, 1_600_000_600)] {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            header.set_mode(mode);
            header.set_mtime(mtime);
            header.set_cksum();
            builder.append_data(&mut header, "d", &[][..]).unwrap();
        }
        let mut header = tar::Header::new_gnu();
        header.set_size(4);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "d/note.txt", &b"note"[..])
            .unwrap();
        fs::write(&s.archive, builder.into_inner().unwrap()).unwrap();
        run(&s).unwrap();
        let meta = fs::metadata(s.dest.join("d")).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o750);
        let expected = system_time_from_unix(1_600_000_600).unwrap();
        let apart = meta
            .modified()
            .unwrap()
            .duration_since(expected)
            .unwrap_or_else(|e| e.duration());
        assert!(apart <= Duration::from_secs(2), "{apart:?}");
        assert_eq!(fs::read(s.dest.join("d/note.txt")).unwrap(), b"note");
    }

    #[test]
    fn nested_read_only_folders_are_restored_deepest_first() {
        use std::os::unix::fs::PermissionsExt;
        let s = scene("deep-dirs.tar");
        let mut builder = tar::Builder::new(Vec::new());
        let mut folders = Vec::new();
        for i in 0..128 {
            folders.push(format!("d{i:03}"));
        }
        let mut deep = String::new();
        for _ in 0..32 {
            if !deep.is_empty() {
                deep.push('/');
            }
            deep.push('n');
            folders.push(deep.clone());
        }
        for name in &folders {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            header.set_mode(0o555);
            header.set_cksum();
            builder.append_data(&mut header, name, &[][..]).unwrap();
        }
        let path = format!("{deep}/note.txt");
        let mut header = tar::Header::new_gnu();
        header.set_size(4);
        header.set_mode(0o444);
        header.set_cksum();
        builder
            .append_data(&mut header, &path, &b"deep"[..])
            .unwrap();
        fs::write(&s.archive, builder.into_inner().unwrap()).unwrap();
        run(&s).unwrap();
        for name in &folders {
            let path = s.dest.join(name);
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o555,
                "{name}"
            );
        }
        assert_eq!(fs::read(s.dest.join(&path)).unwrap(), b"deep");
        for name in folders.iter().rev() {
            let path = s.dest.join(name);
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn compressed_tar_partial_extracts_stop_after_the_last_chosen_entry() {
        for (name, format) in compressed_tar_formats() {
            let s = scene(name);
            let tarball = Tarball::new()
                .file("first", b"one")
                .file("second", &vec![9u8; 64 * BLOCK])
                .file("third", b"three");
            fs::write(&s.archive, packed(&tarball.0.into_inner().unwrap(), format)).unwrap();
            let catalog = catalog(&s.archive).unwrap();
            let limits = ExtractLimits {
                scan_bytes: 8 * BLOCK as u64,
                ..ExtractLimits::default()
            };
            let chosen = ["first".to_owned()];
            extract_into(
                &catalog,
                Some(&chosen),
                &s.dest,
                None,
                &OpContext::default(),
                &limits,
            )
            .unwrap();
            assert_eq!(fs::read(s.dest.join("first")).unwrap(), b"one");
            assert!(!exists(&s.dest.join("second")), "{name}");
            assert!(!exists(&s.dest.join("third")), "{name}");
            let _ = fs::remove_dir_all(&s.dest);
            let error = extract_into(
                &catalog,
                None,
                &s.dest,
                None,
                &OpContext::default(),
                &limits,
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("too large to read"),
                "{name}: {error}"
            );
        }
    }

    #[test]
    fn compressed_tar_duplicate_members_keep_the_last_copy() {
        for (name, format) in compressed_tar_formats() {
            let s = scene(name);
            let tarball = Tarball::new()
                .file("dup.txt", b"older")
                .file("dup.txt", b"newer")
                .file("tail", &vec![1u8; 64 * BLOCK]);
            fs::write(&s.archive, packed(&tarball.0.into_inner().unwrap(), format)).unwrap();
            let catalog = catalog(&s.archive).unwrap();
            let chosen = ["dup.txt".to_owned()];
            extract_into(
                &catalog,
                Some(&chosen),
                &s.dest,
                None,
                &OpContext::default(),
                &ExtractLimits::default(),
            )
            .unwrap();
            assert_eq!(
                fs::read(s.dest.join("dup.txt")).unwrap(),
                b"newer",
                "{name}"
            );
            assert!(!exists(&s.dest.join("tail")), "{name}");
        }
    }

    #[test]
    fn compressed_tar_full_extracts_still_read_to_the_end() {
        for (name, format) in compressed_tar_formats() {
            let s = scene(name);
            let tarball = Tarball::new()
                .file("a", &vec![3u8; 32 * BLOCK])
                .file("b", &vec![4u8; 32 * BLOCK]);
            let whole = packed(&tarball.0.into_inner().unwrap(), format);
            fs::write(&s.archive, &whole).unwrap();
            let catalog = catalog(&s.archive).unwrap();
            fs::write(&s.archive, &whole[..whole.len() - 32]).unwrap();
            let error = extract_into(
                &catalog,
                None,
                &s.dest,
                None,
                &OpContext::default(),
                &ExtractLimits::default(),
            )
            .unwrap_err();
            assert!(!error.to_string().is_empty(), "{name}");
        }
    }

    #[test]
    fn compressed_tar_nested_directory_members_keep_their_folder_metadata() {
        use std::os::unix::fs::PermissionsExt;
        for (name, format) in compressed_tar_formats() {
            let s = scene(name);
            let mut builder = tar::Builder::new(Vec::new());
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            header.set_mode(0o750);
            header.set_mtime(1_600_000_600);
            header.set_cksum();
            builder
                .append_data(&mut header, "top/nested", &[][..])
                .unwrap();
            let mut header = tar::Header::new_gnu();
            header.set_size(5);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "top/nested/inside.txt", &b"inner"[..])
                .unwrap();
            let mut header = tar::Header::new_gnu();
            header.set_size(5);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "top/outside.txt", &b"outer"[..])
                .unwrap();
            fs::write(&s.archive, packed(&builder.into_inner().unwrap(), format)).unwrap();
            let catalog = catalog(&s.archive).unwrap();
            let chosen = ["top/nested".to_owned()];
            extract_into(
                &catalog,
                Some(&chosen),
                &s.dest,
                None,
                &OpContext::default(),
                &ExtractLimits::default(),
            )
            .unwrap();
            assert_eq!(
                fs::read(s.dest.join("top/nested/inside.txt")).unwrap(),
                b"inner",
                "{name}"
            );
            assert!(!exists(&s.dest.join("top/outside.txt")), "{name}");
            let meta = fs::metadata(s.dest.join("top/nested")).unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o750, "{name}");
            let expected = system_time_from_unix(1_600_000_600).unwrap();
            let apart = meta
                .modified()
                .unwrap()
                .duration_since(expected)
                .unwrap_or_else(|e| e.duration());
            assert!(apart <= Duration::from_secs(2), "{name}: {apart:?}");
        }
    }

    #[test]
    fn truncated_and_corrupt_plain_tar_is_rejected() {
        let s = scene("truncated.tar");
        Tarball::new().file("a", &vec![7u8; 4096]).write(&s.archive);
        let whole = fs::read(&s.archive).unwrap();
        fs::write(&s.archive, &whole[..600]).unwrap();
        assert!(read_members(File::open(&s.archive).unwrap(), ArchiveFormat::Tar).is_err());
        assert!(extract(&s.archive, None, &s.dest, None, &OpContext::default()).is_err());
        fs::write(&s.archive, &whole).unwrap();
        let catalog = Catalog {
            source: s.archive.clone(),
            format: ArchiveFormat::Tar,
            members: vec![Member {
                path: "a".into(),
                is_dir: false,
                size: 4096,
                modified: None,
                encrypted: false,
                index: 0,
            }],
            files: 1,
            modified: None,
            compressed_size: whole.len() as u64,
            encrypted: false,
        };
        fs::write(&s.archive, &whole[..600]).unwrap();
        let error = extract_into(
            &catalog,
            None,
            &s.dest,
            None,
            &OpContext::default(),
            &ExtractLimits::default(),
        )
        .unwrap_err();
        assert!(!error.to_string().is_empty());
        let _ = fs::remove_dir_all(&s.dest);
        let mut corrupt = whole.clone();
        corrupt[0] ^= 0xff;
        fs::write(&s.archive, corrupt).unwrap();
        assert!(read_members(File::open(&s.archive).unwrap(), ArchiveFormat::Tar).is_err());
    }

    #[test]
    fn plain_tar_listing_stops_at_the_entry_cap() {
        let s = scene("too-many.tar");
        let mut header = tar::Header::new_old();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_mode(0o644);
        header.set_size(0);
        header.set_cksum();
        let block = header.as_bytes().to_vec();
        let file = File::create(&s.archive).unwrap();
        let mut out = std::io::BufWriter::new(file);
        for _ in 0..=MAX_ENTRIES {
            out.write_all(&block).unwrap();
        }
        out.flush().unwrap();
        let error = read_members(File::open(&s.archive).unwrap(), ArchiveFormat::Tar).unwrap_err();
        assert!(error.to_string().contains("too many files"), "{error}");
    }

    #[test]
    fn plain_tar_scan_limit_stops_reads_and_skips() {
        let s = scene("scan-limit.tar");
        Tarball::new()
            .file("big", &vec![9u8; 64 * BLOCK])
            .file("tiny", b"ok")
            .write(&s.archive);
        let catalog = catalog(&s.archive).unwrap();
        let limits = ExtractLimits {
            scan_bytes: 8 * BLOCK as u64,
            ..ExtractLimits::default()
        };
        let chosen = ["tiny".to_owned()];
        let error = extract_into(
            &catalog,
            Some(&chosen),
            &s.dest,
            None,
            &OpContext::default(),
            &limits,
        )
        .unwrap_err();
        assert!(error.to_string().contains("too large to read"), "{error}");
        let _ = fs::remove_dir_all(&s.dest);
        let error = extract_into(
            &catalog,
            None,
            &s.dest,
            None,
            &OpContext::default(),
            &limits,
        )
        .unwrap_err();
        assert!(error.to_string().contains("too large to read"), "{error}");
        let _ = fs::remove_dir_all(&s.dest);
    }

    #[test]
    fn plain_tar_reading_honours_the_deadline() {
        let s = scene("slow.tar");
        Tarball::new().file("a", b"a").write(&s.archive);
        let guard = SeekGuard::new(
            File::open(&s.archive).unwrap(),
            u64::MAX,
            Duration::from_millis(1),
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(5));
        let mut archive = tar::Archive::new(guard);
        let mut entries = archive.entries_with_seek().unwrap();
        match entries.next().unwrap() {
            Ok(_) => panic!("expected a deadline error"),
            Err(error) => assert!(error.to_string().contains("took too long"), "{error}"),
        }
    }

    #[test]
    fn zip_compression_levels_change_size_and_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("text");
        fs::create_dir(&src).unwrap();
        let words = [
            "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india",
            "juliet", "kilo", "lima", "mike", "november", "oscar", "papa",
        ];
        let mut data = Vec::new();
        let mut state = 0x1234_5678u64;
        while data.len() < 512 * 1024 {
            for _ in 0..12 {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let word = words[((state >> 33) as usize) % words.len()];
                data.extend_from_slice(word.as_bytes());
                data.push(b' ');
            }
            data.extend_from_slice(b"\n");
        }
        fs::write(src.join("words.txt"), &data).unwrap();
        let mut sizes = Vec::new();
        for compression in [
            Compression::Fast,
            Compression::Balanced,
            Compression::Maximum,
            Compression::None,
        ] {
            let out = dir.path().join(format!("out-{compression:?}.zip"));
            let report = create(
                std::slice::from_ref(&src),
                &out,
                ArchiveFormat::Zip,
                compression,
                None,
                &OpContext::default(),
            )
            .unwrap();
            assert!(report.ok());
            sizes.push((compression, fs::metadata(&out).unwrap().len()));
            let dest = dir.path().join(format!("out-{compression:?}"));
            extract(&out, None, &dest, None, &OpContext::default()).unwrap();
            assert_eq!(fs::read(dest.join("text/words.txt")).unwrap(), data);
        }
        let size = |compression| {
            sizes
                .iter()
                .find(|(kind, _)| *kind == compression)
                .unwrap()
                .1
        };
        assert!(
            size(Compression::Maximum) < size(Compression::Fast),
            "maximum {} fast {}",
            size(Compression::Maximum),
            size(Compression::Fast)
        );
        assert!(size(Compression::Fast) < size(Compression::None));
        assert!(size(Compression::Maximum) <= size(Compression::Balanced));
    }
}
