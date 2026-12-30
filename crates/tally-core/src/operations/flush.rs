use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rustix::io::Errno;

use super::{BCACHEFS, BTRFS, F2FS, XFS};

const ONE_BY_ONE: usize = 16;
const WITHOUT_SYNCFS: [Errno; 3] = [Errno::NOSYS, Errno::PERM, Errno::OPNOTSUPP];
const WRITE_WINDOW: u64 = 64 << 20;
const EXT4: u64 = 0xEF53;
const TMPFS: u64 = 0x0102_1994;
pub const FLUSHED_WHOLE: [u64; 6] = [BTRFS, EXT4, XFS, F2FS, BCACHEFS, TMPFS];

#[derive(Default)]
pub struct Unflushed {
    volume: Option<(u64, File)>,
    together: bool,
    files: Vec<(PathBuf, File)>,
    many: bool,
    folder: Option<(u64, u64)>,
    writes: u64,
}

pub struct Settled(u64);

pub struct Durable(u64);

impl Settled {
    pub fn folder(self, written: &Unflushed, folder: &File) -> Result<Durable> {
        written.unchanged_since(self.0)?;
        folder
            .sync_all()
            .context("could not flush the destination folder")?;
        Ok(Durable(self.0))
    }
}

impl Durable {
    pub fn remove(&self, written: &Unflushed, path: &Path, directory: bool) -> Result<()> {
        written.unchanged_since(self.0)?;
        if directory {
            std::fs::remove_dir(path)?;
        } else {
            std::fs::remove_file(path)?;
        }
        Ok(())
    }
}

impl Unflushed {
    fn unchanged_since(&self, writes: u64) -> Result<()> {
        anyhow::ensure!(self.writes == writes, "the copy is not on the disk yet");
        Ok(())
    }

    pub fn settled(&self) -> bool {
        !self.many && self.files.is_empty()
    }

    pub fn together(&self) -> bool {
        self.together
    }

    pub fn sync_batch(&mut self, file: &File) -> Result<bool> {
        match rustix::fs::syncfs(file) {
            Ok(()) => Ok(true),
            Err(e) if WITHOUT_SYNCFS.contains(&e) => {
                self.settle()?;
                self.together = false;
                Ok(false)
            }
            Err(e) => Err(e).context("could not flush the copies to the disk"),
        }
    }

    pub fn begin(&mut self, folder: &File) -> Result<()> {
        let device = folder.metadata()?.dev();
        if self.volume.as_ref().is_some_and(|(on, _)| *on == device) {
            return Ok(());
        }
        self.settle()?;
        self.together =
            rustix::fs::fstatfs(folder).is_ok_and(|fs| FLUSHED_WHOLE.contains(&(fs.f_type as u64)));
        self.volume = Some((device, folder.try_clone()?));
        Ok(())
    }

    pub fn add(&mut self, path: &Path, file: File) -> Result<()> {
        self.writes += 1;
        if !self.together {
            return flush(path, &file);
        }
        if self.many {
            return Ok(());
        }
        if self.files.len() == ONE_BY_ONE {
            self.files.clear();
            self.many = true;
        } else {
            self.files.push((path.to_owned(), file));
        }
        Ok(())
    }

    pub fn add_folder(&mut self, path: &Path, folder: &File) -> Result<()> {
        let meta = folder.metadata()?;
        let key = (meta.dev(), meta.ino());
        if self.together && self.folder == Some(key) {
            return Ok(());
        }
        self.folder = Some(key);
        self.add(path, folder.try_clone()?)
    }

    pub fn settle(&mut self) -> Result<Settled> {
        let files = std::mem::take(&mut self.files);
        self.folder = None;
        if std::mem::take(&mut self.many) {
            let (_, volume) = self.volume.as_ref().context("nothing was written")?;
            rustix::fs::syncfs(volume).context("could not flush the copies to the disk")?;
        }
        for (path, file) in &files {
            flush(path, file)?;
        }
        Ok(Settled(self.writes))
    }
}

pub(super) fn flush(path: &Path, file: &File) -> Result<()> {
    file.sync_all()
        .with_context(|| format!("could not flush {} to the disk", path.display()))
}

#[derive(Default)]
pub struct SteadyWriter {
    settled: u64,
    started: u64,
}

impl SteadyWriter {
    pub fn from(start: u64) -> Self {
        Self {
            settled: start,
            started: start,
        }
    }

    pub fn wrote(&mut self, file: &File, end: u64) -> io::Result<()> {
        if end - self.started < WRITE_WINDOW {
            return Ok(());
        }
        push_out(file, self.started, end, libc::SYNC_FILE_RANGE_WRITE)?;
        push_out(
            file,
            self.settled,
            self.started,
            libc::SYNC_FILE_RANGE_WAIT_BEFORE
                | libc::SYNC_FILE_RANGE_WRITE
                | libc::SYNC_FILE_RANGE_WAIT_AFTER,
        )?;
        self.settled = self.started;
        self.started = end;
        Ok(())
    }
}

#[cfg_attr(not(test), expect(unsafe_code))]
fn push_out(file: &File, start: u64, end: u64, flags: libc::c_uint) -> io::Result<()> {
    if end <= start {
        return Ok(());
    }
    let done = unsafe {
        libc::sync_file_range(
            file.as_raw_fd(),
            start as libc::off64_t,
            (end - start) as libc::off64_t,
            flags,
        )
    };
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        _ if done == 0 => Ok(()),
        Some(libc::ENOSYS | libc::EINVAL | libc::ESPIPE | libc::EOPNOTSUPP) => Ok(()),
        _ => Err(error),
    }
}
