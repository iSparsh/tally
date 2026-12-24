use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::time::SystemTime;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use super::written;
use crate::Entry;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteTarget {
    #[serde(with = "written")]
    pub path: PathBuf,
    identity: Identity,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Identity {
    Local(u64, u64, Option<SystemTime>),
    Remote(Box<crate::remote::Version>),
}

impl DeleteTarget {
    pub fn selected(entry: &Entry) -> Self {
        Self {
            path: entry.path(),
            identity: match &entry.remote_version {
                Some(version) => Identity::Remote(version.clone()),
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
            Identity::Local(dev, ino, created) => {
                ensure!(self.path.is_absolute(), "Cannot verify the selected item");
                let meta = self.path.symlink_metadata()?;
                ensure!(
                    (*dev, *ino, *created) == (meta.dev(), meta.ino(), meta.created().ok()),
                    "The selected item has changed. Refresh the folder and try again."
                );
            }
        }
        Ok(())
    }
}
