use std::collections::HashSet;
use std::fs::{self, File, Metadata};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rustix::io::Errno;

use super::OpContext;
use super::draft::Draft;

pub const FILE_BYTES: u64 = 8 << 20;
const FILES: usize = 64;
const BYTES: u64 = 64 << 20;
const ROOM: u64 = 4 * BYTES;
const WITHOUT_SYNCFS: [Errno; 3] = [Errno::NOSYS, Errno::PERM, Errno::OPNOTSUPP];

pub struct Staged {
    pub source: PathBuf,
    pub target: PathBuf,
    pub draft: Draft,
    pub meta: Metadata,
    pub old: Metadata,
    pub above: Metadata,
    pub top: bool,
}

impl Staged {
    pub fn discard(self, ctx: &OpContext) {
        if !ctx.resting() {
            self.draft.discard(rustix::fs::CWD, ctx);
        }
    }
}

pub struct Batch<'a> {
    ctx: &'a OpContext,
    staged: Vec<Staged>,
    replaced: HashSet<(u64, u64)>,
    bytes: u64,
}

impl<'a> Batch<'a> {
    pub fn new(ctx: &'a OpContext) -> Self {
        Self {
            ctx,
            staged: Vec::new(),
            replaced: HashSet::new(),
            bytes: 0,
        }
    }

    pub fn holds(&self, source: &Path) -> bool {
        self.staged.iter().any(|staged| staged.source == source)
    }

    pub fn waits_on(&self, path: &Path) -> bool {
        !self.replaced.is_empty()
            && path
                .symlink_metadata()
                .is_ok_and(|found| self.replaced.contains(&(found.dev(), found.ino())))
    }

    pub fn fits(&self, device: u64, size: u64) -> bool {
        self.staged
            .first()
            .is_none_or(|first| first.above.dev() == device && self.bytes + size <= BYTES)
    }

    pub fn accepts(&self, folder: &File) -> bool {
        !self.staged.is_empty()
            || rustix::fs::fstatvfs(folder)
                .is_ok_and(|fs| fs.f_bavail.saturating_mul(fs.f_frsize) >= ROOM)
    }

    pub fn push(&mut self, staged: Staged) {
        self.replaced.insert((staged.old.dev(), staged.old.ino()));
        self.bytes += staged.meta.len();
        self.staged.push(staged);
    }

    pub fn full(&self) -> bool {
        self.staged.len() >= FILES || self.bytes >= BYTES
    }

    pub fn take(&mut self) -> Vec<Staged> {
        self.replaced.clear();
        self.bytes = 0;
        std::mem::take(&mut self.staged)
    }
}

impl Drop for Batch<'_> {
    fn drop(&mut self) {
        for staged in self.take() {
            staged.discard(self.ctx);
        }
    }
}

pub fn sync_together(staged: &[Staged]) -> Result<bool> {
    let [first, _, ..] = staged else {
        return Ok(false);
    };
    match rustix::fs::syncfs(&first.draft.file) {
        Ok(()) => Ok(true),
        Err(e) if WITHOUT_SYNCFS.contains(&e) => Ok(false),
        Err(e) => Err(e).context("could not flush the copies to the disk"),
    }
}

pub fn sync_alone(path: &Path, file: &fs::File) -> Result<()> {
    file.sync_all()
        .with_context(|| format!("could not flush {} to the disk", path.display()))
}
