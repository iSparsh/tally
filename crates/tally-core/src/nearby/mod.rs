pub mod connect;
pub mod http;
pub mod localsend;
pub mod rclone;
pub mod tailscale;

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const COPY_BUF: usize = 64 * 1024;
const MAX_FILENAME_BYTES: usize = 255;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TransferProgress {
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub done_items: u64,
    pub total_items: u64,
    pub current: String,
    pub phase: String,
}

pub fn default_device_name() -> String {
    if let Ok(name) = fs::read_to_string("/proc/sys/kernel/hostname") {
        let trimmed = clean_display_text(&name);
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("localhost") {
            return trimmed;
        }
    }
    if let Ok(name) = std::env::var("HOSTNAME") {
        let trimmed = clean_display_text(&name);
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("localhost") {
            return trimmed;
        }
    }
    "Linux".to_string()
}

pub fn default_receive_dir() -> PathBuf {
    dirs::download_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

pub fn current_username() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .ok()
        .map(|s| clean_display_text(&s))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "user".to_string())
}

pub fn is_unsafe_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
}

pub fn clean_display_text(input: &str) -> String {
    input
        .chars()
        .filter(|&c| !is_unsafe_char(c))
        .take(256)
        .collect::<String>()
        .trim()
        .to_string()
}

pub fn sanitize_relative_path(raw: &str) -> Option<PathBuf> {
    let normalized = raw.replace('\\', "/");
    let mut out = PathBuf::new();
    for segment in normalized.split('/') {
        let cleaned: String = segment
            .chars()
            .filter(|&c| !is_unsafe_char(c) && c != '\0')
            .collect();
        let trimmed = cleaned.trim();
        if trimmed.is_empty() || trimmed == "." {
            continue;
        }
        if trimmed == ".." {
            return None;
        }
        let capped = truncate_utf8_bytes(trimmed, MAX_FILENAME_BYTES);
        if capped.is_empty() || capped == "." || capped == ".." {
            return None;
        }
        out.push(capped);
    }
    if out.as_os_str().is_empty() {
        return None;
    }
    for component in out.components() {
        if !matches!(component, Component::Normal(_)) {
            return None;
        }
    }
    Some(out)
}

pub fn sanitize_flat_name(raw: &str) -> Option<String> {
    let leaf = raw.rsplit(['/', '\\']).next()?;
    let rel = sanitize_relative_path(leaf)?;
    Some(rel.to_string_lossy().into_owned())
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub fn unique_destination(dir: &Path, relative: &Path) -> io::Result<PathBuf> {
    let candidate = dir.join(relative);
    if !candidate.exists() && candidate.symlink_metadata().is_err() {
        return Ok(candidate);
    }
    let parent = candidate.parent().unwrap_or(dir);
    let file_name = candidate
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let (stem, ext) = split_stem_ext(&file_name);
    for n in 2..=10_000u32 {
        let next_name = if ext.is_empty() {
            format!("{stem} ({n})")
        } else {
            format!("{stem} ({n}).{ext}")
        };
        let next = parent.join(next_name);
        if !next.exists() && next.symlink_metadata().is_err() {
            return Ok(next);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not pick a free file name",
    ))
}

fn split_stem_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(idx) if idx > 0 && idx + 1 < name.len() => (&name[..idx], &name[idx + 1..]),
        _ => (name, ""),
    }
}

pub fn unique_wire_name(used: &mut HashSet<String>, raw: &str) -> String {
    if used.insert(raw.to_string()) {
        return raw.to_string();
    }
    let (prefix, leaf) = match raw.rsplit_once('/') {
        Some((dir, file)) => (Some(dir), file),
        None => (None, raw),
    };
    let (stem, ext) = split_stem_ext(leaf);
    for n in 2..=100_000u32 {
        let leaf_next = if ext.is_empty() {
            format!("{stem} ({n})")
        } else {
            format!("{stem} ({n}).{ext}")
        };
        let candidate = match prefix {
            Some(dir) => format!("{dir}/{leaf_next}"),
            None => leaf_next,
        };
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    raw.to_string()
}

fn ensure_safe_parent(dest_dir: &Path, relative: &Path) -> io::Result<PathBuf> {
    let mut current = dest_dir.to_path_buf();
    if let Some(parent) = relative.parent() {
        for comp in parent.components() {
            let Component::Normal(seg) = comp else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid destination path component",
                ));
            };
            current.push(seg);
            match fs::symlink_metadata(&current) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "destination path traverses a symbolic link",
                        ));
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir(&current)?;
                }
                Err(err) => return Err(err),
            }
        }
    }
    Ok(current)
}

fn publish_without_overwrite(
    temp_path: &Path,
    parent: &Path,
    file_name: &str,
) -> io::Result<PathBuf> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    use rustix::io::Errno;

    let (stem, ext) = split_stem_ext(file_name);
    for n in 1..=10_000u32 {
        let candidate_name = if n == 1 {
            file_name.to_string()
        } else if ext.is_empty() {
            format!("{stem} ({n})")
        } else {
            format!("{stem} ({n}).{ext}")
        };
        let candidate = parent.join(candidate_name);
        match renameat_with(CWD, temp_path, CWD, &candidate, RenameFlags::NOREPLACE) {
            Ok(()) => return Ok(candidate),
            Err(Errno::EXIST) => continue,
            Err(Errno::NOSYS | Errno::INVAL | Errno::OPNOTSUPP) => {
                match fs::hard_link(temp_path, &candidate) {
                    Ok(()) => {
                        let _ = fs::remove_file(temp_path);
                        return Ok(candidate);
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(e),
                }
            }
            Err(err) => return Err(err.into()),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not pick a free file name",
    ))
}

pub fn write_stream_atomically<R: Read>(
    dest_dir: &Path,
    relative: &Path,
    reader: &mut R,
    max_bytes: Option<u64>,
    cancel: &AtomicBool,
    mut on_bytes: impl FnMut(u64),
) -> io::Result<(PathBuf, u64)> {
    fs::create_dir_all(dest_dir)?;
    let parent = ensure_safe_parent(dest_dir, relative)?;
    let file_name = relative
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing destination name"))?;
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_path = parent.join(format!(".tally-incoming-{}-{seq}.part", std::process::id()));
    let mut file = File::create(&temp_path)?;
    let mut buf = vec![0u8; COPY_BUF];
    let mut written = 0u64;
    let copy_result = (|| -> io::Result<()> {
        loop {
            if cancel.load(Ordering::Acquire) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            let remaining = max_bytes.map(|limit| limit.saturating_sub(written));
            let to_read = match remaining {
                Some(0) => {
                    let mut extra = [0u8; 1];
                    match reader.read(&mut extra)? {
                        0 => break,
                        _ => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "incoming file exceeded declared size",
                            ));
                        }
                    }
                }
                Some(rem) => (rem as usize).min(buf.len()),
                None => buf.len(),
            };
            let n = match reader.read(&mut buf[..to_read]) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            file.write_all(&buf[..n])?;
            written = written.saturating_add(n as u64);
            on_bytes(written);
        }
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(err) = copy_result {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }
    let target = match publish_without_overwrite(&temp_path, &parent, &file_name) {
        Ok(path) => path,
        Err(err) => {
            let _ = fs::remove_file(&temp_path);
            return Err(err);
        }
    };
    Ok((target, written))
}

pub fn find_program(name: &str) -> Option<PathBuf> {
    find_program_in(name, std::env::var_os("PATH").as_deref())
}

pub fn find_program_in(name: &str, path_env: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let paths = path_env?;
    for dir in std::env::split_paths(paths) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_relative_path_blocks_traversal_and_control_chars() {
        assert_eq!(
            sanitize_relative_path("Photos/2026/img.jpg"),
            Some(PathBuf::from("Photos/2026/img.jpg"))
        );
        assert_eq!(sanitize_relative_path("../secret.txt"), None);
        assert_eq!(sanitize_relative_path("a/../../etc/passwd"), None);
        assert_eq!(
            sanitize_relative_path("/etc/passwd"),
            Some(PathBuf::from("etc/passwd"))
        );
        assert_eq!(
            sanitize_relative_path("hello\u{202e}world.txt"),
            Some(PathBuf::from("helloworld.txt"))
        );
        assert_eq!(sanitize_relative_path("   "), None);
    }

    #[test]
    fn write_stream_atomically_renames_conflicts_and_enforces_size_cap() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = AtomicBool::new(false);
        let mut first = io::Cursor::new(b"one".to_vec());
        let (p1, n1) = write_stream_atomically(
            dir.path(),
            Path::new("note.txt"),
            &mut first,
            Some(3),
            &cancel,
            |_| {},
        )
        .unwrap();
        assert_eq!(p1, dir.path().join("note.txt"));
        assert_eq!(n1, 3);

        let mut second = io::Cursor::new(b"two".to_vec());
        let (p2, _) = write_stream_atomically(
            dir.path(),
            Path::new("note.txt"),
            &mut second,
            Some(3),
            &cancel,
            |_| {},
        )
        .unwrap();
        assert_eq!(p2, dir.path().join("note (2).txt"));

        let mut oversize = io::Cursor::new(b"too long".to_vec());
        let err = write_stream_atomically(
            dir.path(),
            Path::new("big.txt"),
            &mut oversize,
            Some(3),
            &cancel,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(!dir.path().join("big.txt").exists());
    }

    #[test]
    fn write_stream_atomically_blocks_symlink_escape_and_dangling_symlink_clobber() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("dest");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&dest).unwrap();
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, dest.join("Album")).unwrap();

        let cancel = AtomicBool::new(false);
        let mut body = io::Cursor::new(b"escape".to_vec());
        let err = write_stream_atomically(
            &dest,
            Path::new("Album/evil.txt"),
            &mut body,
            Some(6),
            &cancel,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(!outside.join("evil.txt").exists());

        let dangling_target = outside.join("victim.txt");
        symlink(&dangling_target, dest.join("clash.txt")).unwrap();
        let mut body2 = io::Cursor::new(b"safe".to_vec());
        let (saved, _) = write_stream_atomically(
            &dest,
            Path::new("clash.txt"),
            &mut body2,
            Some(4),
            &cancel,
            |_| {},
        )
        .unwrap();
        assert_eq!(saved, dest.join("clash (2).txt"));
        assert!(!dangling_target.exists());
    }
}
