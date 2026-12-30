use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::BorrowedFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const PRIVATE_DIR_MODE: u32 = 0o700;
const PRIVATE_FILE_MODE: u32 = 0o600;

const DIR_ATTEMPTS: usize = 16;
const NOT_REGULAR: &str = "not a regular file";

pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    rename_new_at(rustix::fs::CWD, from, to)
}

pub fn rename_new_at(at: BorrowedFd, from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{RenameFlags, renameat_with};
    use rustix::io::Errno;
    match renameat_with(at, from, at, to, RenameFlags::NOREPLACE) {
        Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => {
            rename_without_noreplace(at, from, to)
        }
        other => Ok(other?),
    }
}

fn rename_without_noreplace(at: BorrowedFd, from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{AtFlags, linkat, renameat, statat, unlinkat};
    use rustix::io::Errno;
    match linkat(at, from, at, to, AtFlags::empty()) {
        Ok(()) => Ok(unlinkat(at, from, AtFlags::empty()).inspect_err(|_| {
            let _ = unlinkat(at, to, AtFlags::empty());
        })?),
        Err(Errno::EXIST) => Err(io::ErrorKind::AlreadyExists.into()),
        Err(_) => match statat(at, to, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
            Err(Errno::NOENT) => Ok(renameat(at, from, at, to)?),
            Err(e) => Err(e.into()),
        },
    }
}

pub fn random_token() -> String {
    gio::glib::uuid_string_random().to_string()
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

pub fn make_writable(path: &Path) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(PRIVATE_DIR_MODE))
}

pub fn remove_whole(path: &Path) -> io::Result<()> {
    if !path.symlink_metadata()?.is_dir() {
        return fs::remove_file(path);
    }
    if fs::remove_dir_all(path).is_ok() {
        return Ok(());
    }
    for entry in walkdir::WalkDir::new(path).into_iter().flatten() {
        if entry.file_type().is_dir() {
            make_writable(entry.path())?;
        }
    }
    fs::remove_dir_all(path)
}

pub fn open_own(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(open_flags(false))
        .open(path)?;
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
    let owner = rustix::process::geteuid().as_raw();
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

pub fn save(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let permissions = fs::metadata(&target).map(|m| m.permissions()).ok();
    write_atomic(&target, |file| {
        if let Some(permissions) = permissions {
            file.set_permissions(permissions)?;
        }
        file.write_all(contents)?;
        Ok(file.sync_data()?)
    })?;
    if let Some(folder) = target.parent() {
        let _ = File::open(folder).and_then(|folder| folder.sync_all());
    }
    Ok(())
}

pub fn is_plain_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.is_file())
        .unwrap_or(false)
}

pub fn available_space(dir: &Path) -> Option<u64> {
    crate::mounts::capacity(dir).1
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
    fn failed_atomic_write_keeps_the_old_file_and_removes_its_temp() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("notes.txt");
        fs::write(&target, "old").unwrap();
        let result = write_atomic(&target, |file| {
            file.write_all(b"partial")?;
            anyhow::bail!("interrupted")
        });
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "old");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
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

    #[test]
    fn renaming_without_noreplace_keeps_what_has_the_name_already() {
        let dir = tempfile::tempdir().unwrap();
        let at = rustix::fs::CWD;
        let path = |name: &str| dir.path().join(name);
        fs::write(path("file"), "mine").unwrap();
        std::os::unix::fs::symlink("nowhere", path("link")).unwrap();
        fs::create_dir(path("folder")).unwrap();
        fs::write(path("taken"), "theirs").unwrap();
        for name in ["file", "link", "folder"] {
            let refused = rename_without_noreplace(at, &path(name), &path("taken")).unwrap_err();
            assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists);
            let moved = path(&format!("new {name}"));
            rename_without_noreplace(at, &path(name), &moved).unwrap();
            assert!(path(name).symlink_metadata().is_err());
            assert!(moved.symlink_metadata().is_ok());
        }
        assert_eq!(fs::read_to_string(path("taken")).unwrap(), "theirs");
        assert_eq!(fs::read_to_string(path("new file")).unwrap(), "mine");
    }
}
