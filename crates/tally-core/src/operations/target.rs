use std::ffi::OsStr;
use std::fs::Metadata;
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use anyhow::{Result, ensure};
use rustix::fs::{AtFlags, Statx, StatxFlags, StatxTimestamp, makedev, statx};
use serde::{Deserialize, Serialize};

use super::written;
use crate::Entry;
use crate::entry::system_time_from_unix;

pub(crate) const CHANGED: &str = "The selected item has changed. Refresh the folder and try again.";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteTarget {
    #[serde(with = "written")]
    pub path: PathBuf,
    identity: Identity,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
enum Identity {
    Local(u64, u64, Option<SystemTime>),
    Remote(Box<crate::remote::Version>),
}

impl DeleteTarget {
    pub fn selected(entry: &Entry) -> Self {
        Self {
            path: entry.path(),
            identity: match entry.remote_version() {
                Some(version) => Identity::Remote(Box::new(version.clone())),
                None => Identity::Local(entry.dev, entry.inode, entry.created),
            },
        }
    }

    pub fn local(path: PathBuf) -> Result<Self> {
        let meta = path.symlink_metadata()?;
        Ok(Self {
            path,
            identity: Identity::Local(meta.dev(), meta.ino(), meta.created().ok()),
        })
    }

    pub(crate) fn found(path: PathBuf) -> Result<Self> {
        if !super::is_remote(&path) {
            return Self::local(path);
        }
        let version = crate::remote::Version::of(&path)?;
        Ok(Self {
            path,
            identity: Identity::Remote(Box::new(version)),
        })
    }

    pub fn verify(&self) -> Result<()> {
        match &self.identity {
            Identity::Remote(version) => version.verify(&self.path)?,
            Identity::Local(..) => {
                ensure!(self.path.is_absolute(), "Cannot verify the selected item");
                self.verify_found(&self.path.symlink_metadata()?)?;
            }
        }
        Ok(())
    }

    pub(super) fn verify_found(&self, meta: &Metadata) -> Result<()> {
        let found = Identity::Local(meta.dev(), meta.ino(), meta.created().ok());
        ensure!(self.identity == found, CHANGED);
        Ok(())
    }

    pub(crate) fn verify_statx(&self, stat: &Statx) -> Result<()> {
        if matches!(self.identity, Identity::Remote(_)) {
            return Ok(());
        }
        let found = statx_identity(stat);
        ensure!(self.identity == found, CHANGED);
        Ok(())
    }

    pub(crate) fn verify_at(&self, dir: &impl AsFd, name: &OsStr) -> Result<()> {
        if matches!(self.identity, Identity::Remote(_)) {
            return Ok(());
        }
        let stat = statx(
            dir,
            name,
            AtFlags::SYMLINK_NOFOLLOW,
            StatxFlags::BASIC_STATS | StatxFlags::BTIME,
        )?;
        self.verify_statx(&stat)
    }

    pub(crate) fn verify_fd(&self, fd: &impl AsFd) -> Result<()> {
        if matches!(self.identity, Identity::Remote(_)) {
            return Ok(());
        }
        let stat = statx(
            fd,
            "",
            AtFlags::EMPTY_PATH,
            StatxFlags::BASIC_STATS | StatxFlags::BTIME,
        )?;
        self.verify_statx(&stat)
    }
}

fn statx_identity(stat: &Statx) -> Identity {
    let known = StatxFlags::from_bits_retain(stat.stx_mask);
    let time = |at: StatxTimestamp| {
        let nanos = Duration::from_nanos(at.tv_nsec.into());
        system_time_from_unix(at.tv_sec).and_then(|time| time.checked_add(nanos))
    };
    let created = known
        .contains(StatxFlags::BTIME)
        .then(|| time(stat.stx_btime))
        .flatten();
    Identity::Local(
        makedev(stat.stx_dev_major, stat.stx_dev_minor),
        stat.stx_ino,
        created,
    )
}
