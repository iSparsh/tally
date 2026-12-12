use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::time::SystemTime;

use anyhow::{Result, ensure};

use crate::Entry;

#[derive(Debug, Clone)]
pub struct DeleteTarget {
    pub path: PathBuf,
    identity: Option<(u64, u64, Option<SystemTime>)>,
}

impl DeleteTarget {
    pub fn selected(entry: &Entry) -> Self {
        Self {
            path: entry.path.clone(),
            identity: entry
                .path
                .is_absolute()
                .then_some((entry.dev, entry.inode, entry.created)),
        }
    }

    pub fn local(path: PathBuf) -> Result<Self> {
        let meta = path.symlink_metadata()?;
        Ok(Self {
            path,
            identity: Some((meta.dev(), meta.ino(), meta.created().ok())),
        })
    }

    pub fn verify(&self) -> Result<()> {
        if let Some(identity) = self.identity {
            let meta = self.path.symlink_metadata()?;
            ensure!(
                identity == (meta.dev(), meta.ino(), meta.created().ok()),
                "The selected item has changed. Refresh the folder and try again."
            );
        } else {
            ensure!(
                super::is_remote(&self.path),
                "Cannot verify the selected item"
            );
        }
        Ok(())
    }
}
