use std::io::Read;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use ignore::gitignore::gitconfig_excludes_path;
use ring::digest::{Context, SHA256};
use rustix::fs::{CWD, Mode, OFlags, Stat, openat};

const SETTLE_NANOS: i64 = 2_000_000_000;
const MAX_RULE_FILE_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Copy, Default)]
pub(crate) struct Stamp {
    pub(crate) ino: u64,
    pub(crate) mtime: i64,
    pub(crate) ctime: i64,
    pub(crate) rules: u64,
}

impl Stamp {
    pub(crate) fn of(stat: &Stat) -> Self {
        Self {
            ino: stat.st_ino,
            mtime: nanos(stat.st_mtime, stat.st_mtime_nsec as i64),
            ctime: nanos(stat.st_ctime, stat.st_ctime_nsec as i64),
            rules: 0,
        }
    }

    pub(crate) fn unchanged(self, now: Stamp, scanned_at: i64) -> bool {
        let settled_before = scanned_at.saturating_sub(SETTLE_NANOS);
        self.ino != 0
            && (self.ino, self.mtime, self.ctime) == (now.ino, now.mtime, now.ctime)
            && self.mtime < settled_before
            && self.ctime < settled_before
    }
}

#[derive(Default)]
pub(crate) struct Stamps {
    pub(crate) scanned_at: i64,
    pub(crate) root: Stamp,
    pub(crate) dirs: Vec<Stamp>,
}

impl Stamps {
    pub(crate) fn get(&self, dir: Option<u32>) -> Stamp {
        match dir {
            Some(dir) => self.dirs.get(dir as usize).copied().unwrap_or_default(),
            None => self.root,
        }
    }

    pub(crate) fn set(&mut self, dir: Option<u32>, stamp: Stamp) {
        let Some(dir) = dir else {
            self.root = stamp;
            return;
        };
        let at = dir as usize;
        if at >= self.dirs.len() {
            if self.dirs.try_reserve(at + 1 - self.dirs.len()).is_err() {
                return;
            }
            self.dirs.resize(at + 1, Stamp::default());
        }
        self.dirs[at] = stamp;
    }
}

fn nanos(seconds: i64, nanos: i64) -> i64 {
    seconds.saturating_mul(1_000_000_000).saturating_add(nanos)
}

pub(crate) fn now_nanos() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_nanos()).unwrap_or(i64::MAX)
        })
}

fn hash_file(hasher: &mut Context, path: &Path, follow: bool) -> bool {
    let mut flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK;
    if !follow {
        flags |= OFlags::NOFOLLOW;
    }
    let Ok(fd) = openat(CWD, path, flags, Mode::empty()) else {
        return false;
    };
    let file = std::fs::File::from(fd);
    let Ok(meta) = file.metadata() else {
        return false;
    };
    let mut text = Vec::new();
    if !meta.is_file()
        || file
            .take(MAX_RULE_FILE_BYTES)
            .read_to_end(&mut text)
            .is_err()
    {
        return false;
    }
    hasher.update(path.as_os_str().as_encoded_bytes());
    hasher.update(&meta.len().to_le_bytes());
    hasher.update(&text);
    true
}

fn hash_git_rules(hasher: &mut Context, dir: &Path) -> bool {
    let ignore = hash_file(hasher, &dir.join(".gitignore"), true);
    let exclude = hash_file(hasher, &dir.join(".git/info/exclude"), true);
    ignore || exclude
}

pub(crate) fn rules_mark(dir: &Path, is_root: bool, respect_gitignore: bool) -> u64 {
    let mut hasher = Context::new(&SHA256);
    let mut found = hash_file(&mut hasher, &dir.join(".hidden"), false);
    if respect_gitignore {
        found |= hash_git_rules(&mut hasher, dir);
        if is_root {
            if let Some(global) = gitconfig_excludes_path() {
                found |= hash_file(&mut hasher, &global, true);
            }
            for above in dir.ancestors().skip(1) {
                found |= hash_git_rules(&mut hasher, above);
                if above.join(".git").exists() {
                    break;
                }
            }
        }
    }
    if !found {
        return 0;
    }
    hasher
        .finish()
        .as_ref()
        .first_chunk()
        .copied()
        .map_or(0, u64::from_le_bytes)
}
