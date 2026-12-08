use std::cmp::Ordering;
use std::ffi::OsString;
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, Datelike, Local, TimeZone};

#[derive(Clone, Debug)]
pub struct Entry {
    pub path: PathBuf,
    pub name: String,
    pub raw_name: OsString,
    pub kind: EntryKind,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub accessed: Option<SystemTime>,
    pub created: Option<SystemTime>,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u64,
    pub inode: u64,
    pub dev: u64,
    pub link_target: Option<PathBuf>,
    pub link_ok: bool,
    pub mime: Option<String>,
    pub hidden: bool,
    pub backup: bool,
    pub folder_size: Option<u64>,
    pub folder_items: Option<u64>,
    pub archive_index: Option<usize>,
    pub real_path: Option<PathBuf>,
    pub error: Option<String>,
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
        self.kind == EntryKind::Dir
            || (self.kind == EntryKind::Symlink
                && self.link_ok
                && self.link_target.as_deref().is_some_and(Path::is_dir))
    }

    pub fn type_label(&self) -> String {
        type_label(self)
    }

    pub fn size_or_folder(&self) -> Option<u64> {
        if self.is_dir_like() {
            self.folder_size
        } else {
            Some(self.size)
        }
    }

    pub fn from_path(path: impl Into<PathBuf>, follow_links: bool) -> Entry {
        let path = path.into();
        let raw_name = path
            .file_name()
            .map(OsString::from)
            .unwrap_or_else(|| path.as_os_str().to_owned());
        let name = raw_name.to_string_lossy().into_owned();
        let mut entry = Entry {
            path: path.clone(),
            hidden: name.starts_with('.'),
            backup: name.ends_with('~') && !name.starts_with('.'),
            name,
            raw_name,
            kind: EntryKind::Other,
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
            link_target: None,
            link_ok: false,
            mime: None,
            folder_size: None,
            folder_items: None,
            archive_index: None,
            real_path: None,
            error: None,
        };
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => entry.apply_metadata(&meta),
            Err(e) => entry.error = Some(e.to_string()),
        }
        if entry.kind == EntryKind::Symlink {
            entry.link_target = std::fs::read_link(&path).ok();
            entry.link_ok = follow_links && std::fs::metadata(&path).is_ok();
            if follow_links {
                if let Ok(target) = std::fs::metadata(&path) {
                    if target.is_dir() {
                        entry.mime = Some("inode/directory".into());
                    }
                }
            }
        }
        entry.mime = entry
            .mime
            .or_else(|| mime_guess::from_path(&path).first_raw().map(str::to_owned));
        entry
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
        let raw_name = OsString::from(&name);
        Entry {
            path,
            hidden: name.starts_with('.'),
            backup: name.ends_with('~'),
            name,
            raw_name,
            kind: if is_dir {
                EntryKind::Dir
            } else {
                EntryKind::File
            },
            size,
            modified,
            accessed: None,
            created: None,
            mode: 0,
            uid: 0,
            gid: 0,
            nlink: 1,
            inode: 0,
            dev: 0,
            link_target: None,
            link_ok: false,
            mime: if is_dir {
                Some("inode/directory".into())
            } else {
                mime_guess::from_path(&inner.join("x"))
                    .first_raw()
                    .map(str::to_owned)
            },
            folder_size: None,
            folder_items: None,
            archive_index: Some(index),
            real_path: None,
            error: None,
        }
    }

    pub fn from_virtual(path: PathBuf, real: PathBuf, modified: Option<SystemTime>) -> Entry {
        let mut entry = Entry::from_path(&real, true);
        entry.real_path = Some(real);
        entry.path = path;
        entry.modified = modified.or(entry.modified);
        entry
    }

    fn apply_metadata(&mut self, meta: &Metadata) {
        self.size = meta.len();
        self.modified = meta.modified().ok();
        self.accessed = meta.accessed().ok();
        self.created = meta.created().ok();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            self.mode = meta.mode();
            self.uid = meta.uid();
            self.gid = meta.gid();
            self.nlink = meta.nlink();
            self.inode = meta.ino();
            self.dev = meta.dev();
        }
        let ft = meta.file_type();
        self.kind = if ft.is_symlink() {
            EntryKind::Symlink
        } else if ft.is_dir() {
            EntryKind::Dir
        } else if ft.is_file() {
            EntryKind::File
        } else {
            EntryKind::Other
        };
        if ft.is_dir() {
            self.mime = Some("inode/directory".into());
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

pub fn type_label(entry: &Entry) -> String {
    if entry.kind == EntryKind::Dir {
        return "Folder".into();
    }
    if entry.kind == EntryKind::Symlink {
        if entry.link_target.as_deref().is_some_and(Path::is_dir) {
            return "Link to folder".into();
        }
        return "Symbolic link".into();
    }
    if let Some(mime) = &entry.mime {
        if let Some(label) = mime_label(mime) {
            return label.into();
        }
    }
    let ext = entry
        .path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_uppercase())
        .unwrap_or_default();
    if ext.is_empty() {
        "File".into()
    } else {
        format!("{ext} file")
    }
}

pub fn mime_label(mime: &str) -> Option<&'static str> {
    Some(match mime {
        "image/png" => "PNG image",
        "image/jpeg" => "JPEG image",
        "image/gif" => "GIF image",
        "image/webp" => "WebP image",
        "image/svg+xml" => "SVG image",
        "image/bmp" => "BMP image",
        "image/tiff" => "TIFF image",
        "image/avif" => "AVIF image",
        "image/heic" | "image/heif" => "HEIC image",
        "image/x-icon" => "Icon",
        "video/mp4" => "MP4 video",
        "video/x-matroska" => "Matroska video",
        "video/webm" => "WebM video",
        "video/quicktime" => "QuickTime video",
        "video/x-msvideo" => "AVI video",
        "video/mpeg" => "MPEG video",
        "audio/mpeg" => "MP3 audio",
        "audio/flac" => "FLAC audio",
        "audio/ogg" => "Ogg audio",
        "audio/wav" | "audio/x-wav" => "WAV audio",
        "audio/mp4" | "audio/x-m4a" => "M4A audio",
        "application/pdf" => "PDF document",
        "application/zip" => "ZIP archive",
        "application/x-tar" => "TAR archive",
        "application/x-7z-compressed" => "7z archive",
        "application/vnd.rar" | "application/x-rar" => "RAR archive",
        "application/gzip" | "application/x-gzip" => "Gzip archive",
        "application/x-bzip2" => "Bzip2 archive",
        "application/x-xz" => "XZ archive",
        "application/zstd" => "Zstandard archive",
        "application/json" => "JSON document",
        "application/xml" => "XML document",
        "application/toml" => "TOML document",
        "application/javascript" | "text/javascript" => "JavaScript file",
        "text/plain" => "Plain text document",
        "text/markdown" => "Markdown document",
        "text/html" => "HTML document",
        "text/css" => "CSS document",
        "text/x-rust" => "Rust source",
        "text/x-csrc" => "C source",
        "text/x-c++src" => "C++ source",
        "text/x-python" => "Python source",
        "text/x-shellscript" => "Shell script",
        "text/x-desktop" | "application/x-desktop" => "Desktop entry",
        "inode/directory" => "Folder",
        _ => return None,
    })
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

fn passwd_field(id: u32, field: usize) -> Option<String> {
    use std::collections::HashMap;
    use std::sync::OnceLock;
    static USERS: OnceLock<HashMap<u32, String>> = OnceLock::new();
    static GROUPS: OnceLock<HashMap<u32, String>> = OnceLock::new();
    let map = if field == 0 {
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
    };
    map.get(&id).cloned()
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
            GroupKey::Modified => "Date Modified",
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

fn compare(a: &Entry, b: &Entry, sort: Sort) -> Ordering {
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
        SortKey::Name => natural_cmp(&a.name, &b.name),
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
        SortKey::Location => natural_cmp(&a.path.to_string_lossy(), &b.path.to_string_lossy()),
        SortKey::Items => a
            .folder_items
            .unwrap_or(0)
            .cmp(&b.folder_items.unwrap_or(0)),
    };
    let ord = if sort.descending { ord.reverse() } else { ord };
    if ord == Ordering::Equal {
        let tie = natural_cmp(&a.name, &b.name);
        if sort.descending { tie.reverse() } else { tie }
    } else {
        ord
    }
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
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    loop {
        if i >= a.len() && j >= b.len() {
            return a.cmp(b);
        }
        if i >= a.len() {
            return Ordering::Less;
        }
        if j >= b.len() {
            return Ordering::Greater;
        }
        let (ca, cb) = (a[i], b[j]);
        if ca.is_ascii_digit() && cb.is_ascii_digit() {
            let si = i;
            let sj = j;
            while i < a.len() && a[i].is_ascii_digit() {
                i += 1;
            }
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let na = trim_zeroes(&a[si..i]);
            let nb = trim_zeroes(&b[sj..j]);
            match na.len().cmp(&nb.len()).then_with(|| na.cmp(nb)) {
                Ordering::Equal => {}
                other => return other,
            }
        } else {
            let la = ca.to_ascii_lowercase();
            let lb = cb.to_ascii_lowercase();
            if la != lb {
                return la.cmp(&lb);
            }
            i += 1;
            j += 1;
        }
    }
}

fn trim_zeroes(mut s: &[u8]) -> &[u8] {
    while s.len() > 1 && s[0] == b'0' {
        s = &s[1..];
    }
    s
}

#[derive(Clone, Debug)]
pub struct EntryGroup {
    pub label: String,
    pub indices: Vec<usize>,
}

pub fn group_entries(entries: &[Entry], group: GroupKey, now: DateTime<Local>) -> Vec<EntryGroup> {
    if group == GroupKey::None {
        return vec![EntryGroup {
            label: String::new(),
            indices: (0..entries.len()).collect(),
        }];
    }
    let mut out: Vec<EntryGroup> = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        let label = match group {
            GroupKey::None => String::new(),
            GroupKey::Type => entry.type_label(),
            GroupKey::Modified => date_group(entry.modified, now).to_string(),
        };
        match out.iter_mut().find(|g| g.label == label) {
            Some(group) => group.indices.push(i),
            None => out.push(EntryGroup {
                label,
                indices: vec![i],
            }),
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

pub fn date_group(time: Option<SystemTime>, now: DateTime<Local>) -> &'static str {
    let Some(time) = time else {
        return "Unknown Date";
    };
    let dt: DateTime<Local> = time.into();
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
    let dt: DateTime<Local> = time.into();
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
    let dt: DateTime<Local> = time.into();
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
                dt.format("%b %-d, %H:%M").to_string()
            } else {
                dt.format("%b %-d, %Y").to_string()
            }
        }
        crate::config::DateFormat::Relative => relative_time(Some(time), Local::now()),
    }
}

pub fn format_short_time(time: Option<SystemTime>, clock: crate::config::TimeFormat) -> String {
    let Some(time) = time else {
        return String::new();
    };
    let dt: DateTime<Local> = time.into();
    match clock {
        crate::config::TimeFormat::H24 => dt.format("%H:%M").to_string(),
        crate::config::TimeFormat::H12 => dt.format("%-I:%M %p").to_string(),
    }
}

pub fn system_time_from_unix(secs: i64) -> Option<SystemTime> {
    if secs >= 0 {
        SystemTime::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(secs as u64))
    } else {
        SystemTime::UNIX_EPOCH.checked_sub(std::time::Duration::from_secs(secs.unsigned_abs()))
    }
}

pub fn local_datetime(time: Option<SystemTime>) -> Option<DateTime<Local>> {
    time.map(|t| t.into())
}

pub fn start_of_day(now: DateTime<Local>, days_ago: i64) -> DateTime<Local> {
    let date = now.date_naive() - chrono::Duration::days(days_ago);
    Local
        .from_local_datetime(&date.and_hms_opt(0, 0, 0).unwrap())
        .single()
        .unwrap_or(now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_order_puts_numbers_in_value_order() {
        let mut names = vec!["file10", "File2", "file1", "banana"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, vec!["banana", "file1", "File2", "file10"]);
    }

    #[test]
    fn sizes_read_naturally() {
        assert_eq!(format_size(999), "999 B");
        assert_eq!(format_size(1024), "1.0 KiB");
        assert_eq!(format_size(10 * 1024 * 1024), "10 MiB");
    }

    #[test]
    fn date_buckets_follow_local_calendar() {
        let now = Local.with_ymd_and_hms(2026, 12, 8, 12, 0, 0).unwrap();
        let today = now - chrono::Duration::hours(2);
        let yesterday = now - chrono::Duration::days(1);
        assert_eq!(date_group(Some(today.into()), now), "Today");
        assert_eq!(date_group(Some(yesterday.into()), now), "Yesterday");
        assert_eq!(date_group(None, now), "Unknown Date");
    }
}
