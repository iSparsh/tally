use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const PRIVATE_DIR_MODE: u32 = 0o700;
const PRIVATE_FILE_MODE: u32 = 0o600;
const TOKEN_BYTES: usize = 8;
const DIR_ATTEMPTS: usize = 16;
const NOT_REGULAR: &str = "not a regular file";

static COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn random_token() -> String {
    let mut bytes = [0u8; TOKEN_BYTES];
    let filled = unsafe { libc::getrandom(bytes.as_mut_ptr().cast(), bytes.len(), 0) };
    if filled != bytes.len() as isize {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let seed = nanos
            ^ (u64::from(std::process::id()) << 32)
            ^ COUNTER.fetch_add(1, Ordering::Relaxed).rotate_left(17);
        bytes = seed.to_le_bytes();
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn open_flags(follow: bool) -> i32 {
    let base = libc::O_NONBLOCK | libc::O_CLOEXEC;
    if follow {
        base
    } else {
        base | libc::O_NOFOLLOW
    }
}

fn open_read(path: &Path, follow: bool) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(open_flags(follow))
        .open(path)
}

pub fn open_regular(path: &Path) -> io::Result<File> {
    let file = match open_read(path, false) {
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            open_read(&fs::canonicalize(path)?, false)
        }
        other => other,
    }?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, NOT_REGULAR));
    }
    Ok(file)
}

pub fn read_prefix(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let file = open_regular(path)?;
    let mut buf = Vec::with_capacity(limit.min(64 * 1024));
    file.take(limit as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

pub fn create_private_dir(parent: &Path, prefix: &str) -> io::Result<PathBuf> {
    let mut last = io::Error::other("no directory name was free");
    for _ in 0..DIR_ATTEMPTS {
        let dir = parent.join(format!("{prefix}-{}", random_token()));
        match DirBuilder::new().mode(PRIVATE_DIR_MODE).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => last = e,
            Err(e) => return Err(e),
        }
    }
    Err(last)
}

pub fn ensure_real_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(PRIVATE_DIR_MODE)
        .create(dir)?;
    let owner = unsafe { libc::geteuid() };
    let mut level = Some(dir);
    for _ in 0..2 {
        let Some(current) = level else { break };
        let meta = fs::symlink_metadata(current)?;
        if meta.file_type().is_symlink() || !meta.is_dir() || meta.uid() != owner {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{} is not a private folder", current.display()),
            ));
        }
        level = current.parent();
    }
    Ok(())
}

pub fn temp_sibling(target: &Path) -> PathBuf {
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    target.with_file_name(format!(".{}-{name}", random_token()))
}

pub fn create_new_private(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(PRIVATE_FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

pub fn write_atomic(
    target: &Path,
    write: impl FnOnce(&mut File) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let temp = temp_sibling(target);
    let mut file = create_new_private(&temp)?;
    let outcome = write(&mut file).and_then(|()| Ok(fs::rename(&temp, target)?));
    if outcome.is_err() {
        let _ = fs::remove_file(&temp);
    }
    outcome
}

pub fn publish_temp(temp: &Path, target: &Path, max_bytes: u64) -> bool {
    let valid = fs::symlink_metadata(temp)
        .map(|m| m.is_file() && m.len() > 0 && m.len() <= max_bytes)
        .unwrap_or(false);
    if valid && fs::rename(temp, target).is_ok() {
        return true;
    }
    let _ = fs::remove_file(temp);
    false
}

pub fn is_plain_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.is_file())
        .unwrap_or(false)
}

pub fn available_space(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    fn mkfifo(path: &Path) {
        let c = CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    }

    #[test]
    fn fifos_and_directories_are_refused_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe.txt");
        mkfifo(&fifo);
        assert!(open_regular(&fifo).is_err());
        assert!(read_prefix(&fifo, 16).is_err());
        assert!(open_regular(dir.path()).is_err());
    }

    #[test]
    fn prefix_reads_stop_at_the_limit_and_follow_links_to_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("big.txt");
        fs::write(&file, vec![b'a'; 10_000]).unwrap();
        assert_eq!(read_prefix(&file, 100).unwrap().len(), 100);
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert_eq!(read_prefix(&link, 50).unwrap().len(), 50);
    }

    #[test]
    fn atomic_writes_replace_links_instead_of_following_them() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside.txt");
        fs::write(&outside, "keep").unwrap();
        let target = dir.path().join("thumb.png");
        std::os::unix::fs::symlink(&outside, &target).unwrap();
        write_atomic(&target, |f| {
            use std::io::Write;
            f.write_all(b"new")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(fs::read_to_string(&outside).unwrap(), "keep");
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn real_dir_check_rejects_symlinked_folders() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(ensure_real_dir(&real).is_ok());
        assert!(ensure_real_dir(&link).is_err());
    }

    #[test]
    fn private_dirs_are_unique_and_closed() {
        let dir = tempfile::tempdir().unwrap();
        let a = create_private_dir(dir.path(), "x").unwrap();
        let b = create_private_dir(dir.path(), "x").unwrap();
        assert_ne!(a, b);
        assert_eq!(fs::metadata(&a).unwrap().mode() & 0o777, 0o700);
    }
}
