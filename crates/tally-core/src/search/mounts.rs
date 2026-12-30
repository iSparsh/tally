use std::collections::{BTreeMap, HashSet};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::mounts::{MountTable, NETWORK_FSTYPES};

const VIRTUAL_FSTYPES: &[&str] = &[
    "proc",
    "sysfs",
    "devtmpfs",
    "devpts",
    "cgroup",
    "cgroup2",
    "pstore",
    "bpf",
    "tracefs",
    "debugfs",
    "securityfs",
    "configfs",
    "efivarfs",
    "hugetlbfs",
    "mqueue",
    "autofs",
    "rpc_pipefs",
    "fusectl",
    "binfmt_misc",
    "nsfs",
    "ramfs",
];

const SHARED_DISK_FSTYPES: &[&str] = &["smb2", "gpfs", "beegfs", "pvfs2", "gfs2", "ocfs2"];

const INOTIFY_BLIND_FSTYPES: &[&str] = &["virtiofs", "vboxsf", "prl_fs", "vmhgfs"];

pub(crate) fn is_virtual_fstype(kind: &str) -> bool {
    VIRTUAL_FSTYPES
        .iter()
        .any(|entry| entry.eq_ignore_ascii_case(kind))
}

pub(crate) fn is_network_or_fuse_fstype(kind: &str) -> bool {
    NETWORK_FSTYPES
        .iter()
        .chain(SHARED_DISK_FSTYPES)
        .any(|entry| entry.eq_ignore_ascii_case(kind))
        || kind.eq_ignore_ascii_case("fuse")
        || kind.eq_ignore_ascii_case("fuseblk")
        || kind.to_ascii_lowercase().starts_with("fuse.")
}

pub(crate) fn is_inotify_blind_fstype(kind: &str) -> bool {
    is_network_or_fuse_fstype(kind)
        || is_virtual_fstype(kind)
        || INOTIFY_BLIND_FSTYPES
            .iter()
            .any(|entry| entry.eq_ignore_ascii_case(kind))
}

pub struct MountGuard {
    points: Vec<PathBuf>,
    kinds: BTreeMap<PathBuf, String>,
    autofs_maps: HashSet<PathBuf>,
    real_mounts: Vec<PathBuf>,
    blocked_mounts: HashSet<PathBuf>,
    visited: Mutex<HashSet<(u64, u64)>>,
}

impl MountGuard {
    pub fn from_system() -> Self {
        Self::from_table(&MountTable::read().unwrap_or_default())
    }

    pub(crate) fn from_table(table: &MountTable) -> Self {
        let kinds: BTreeMap<PathBuf, String> = table
            .records()
            .iter()
            .map(|record| (record.mountpoint.clone(), record.fstype.clone()))
            .collect();
        let points: Vec<PathBuf> = kinds.keys().cloned().collect();
        let mut autofs_maps = HashSet::new();
        let mut real_mounts = Vec::new();
        let mut blocked_mounts = HashSet::new();
        for (point, kind) in &kinds {
            if kind.eq_ignore_ascii_case("autofs") {
                autofs_maps.insert(point.clone());
            } else if is_virtual_fstype(kind) || is_network_or_fuse_fstype(kind) {
                blocked_mounts.insert(point.clone());
            } else {
                real_mounts.push(point.clone());
            }
        }
        Self {
            points,
            kinds,
            autofs_maps,
            real_mounts,
            blocked_mounts,
            visited: Mutex::new(HashSet::new()),
        }
    }

    pub fn is_indexable(&self, root: &Path) -> bool {
        if has_gvfs_segment(root) {
            return false;
        }
        let resolved = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        if has_gvfs_segment(&resolved) {
            return false;
        }
        let Some(kind) = self.enclosing_fstype(&resolved) else {
            return true;
        };
        !is_virtual_fstype(kind) && !is_network_or_fuse_fstype(kind)
    }

    pub fn supports_inotify(&self, root: &Path) -> bool {
        let resolved = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        match self.enclosing_fstype(&resolved) {
            Some(kind) => !is_inotify_blind_fstype(kind),
            None => true,
        }
    }

    pub fn skip_subdir(&self, dir: &Path) -> bool {
        if has_gvfs_segment(dir) || self.blocked_mounts.contains(dir) {
            return true;
        }
        if !self.autofs_maps.is_empty() && self.autofs_maps.iter().any(|p| dir.starts_with(p)) {
            let owner = dir.ancestors().find(|path| self.is_mount_point(path));
            if owner.is_some_and(|point| self.autofs_maps.contains(point)) {
                let first = self
                    .real_mounts
                    .partition_point(|point| point.as_path() < dir);
                if !self
                    .real_mounts
                    .get(first)
                    .is_some_and(|point| point.starts_with(dir))
                {
                    return true;
                }
            }
        }
        if self.is_mount_point(dir)
            && let Some(kind) = self.kinds.get(dir)
            && (is_virtual_fstype(kind) || is_network_or_fuse_fstype(kind))
        {
            return true;
        }
        false
    }

    pub fn can_watch_dir(&self, dir: &Path) -> bool {
        if has_gvfs_segment(dir) {
            return false;
        }
        match self.enclosing_fstype(dir) {
            Some(kind) => !is_inotify_blind_fstype(kind),
            None => true,
        }
    }

    pub(crate) fn visit_fd(&self, fd: impl AsFd) -> std::io::Result<Option<rustix::fs::Stat>> {
        let stat = rustix::fs::fstat(fd).map_err(std::io::Error::from)?;
        let identity = (stat.st_dev, stat.st_ino);
        let mut guard = self
            .visited
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard.insert(identity).then_some(stat))
    }

    fn is_mount_point(&self, dir: &Path) -> bool {
        self.points
            .binary_search_by(|point| point.as_path().cmp(dir))
            .is_ok()
    }

    fn enclosing_fstype(&self, path: &Path) -> Option<&str> {
        path.ancestors()
            .find_map(|ancestor| self.kinds.get(ancestor).map(String::as_str))
    }
}

fn has_gvfs_segment(path: &Path) -> bool {
    path.as_os_str()
        .as_bytes()
        .split(|&b| b == b'/')
        .any(|part| part == b"gvfs")
}
