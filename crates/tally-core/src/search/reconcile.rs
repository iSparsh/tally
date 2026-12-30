use std::collections::HashSet;
use std::ffi::OsStr;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::PoisonError;
use std::sync::atomic::Ordering;

use rustix::fs::{AtFlags, CWD, Mode, OFlags, Stat, openat, statat};

use super::index::{IndexedDir, PatchContext, WALK_THREADS};
use super::rules::IgnoreChain;
use super::stamps::{Stamp, now_nanos, rules_mark};
use super::walk::WalkContext;

const CHUNK: usize = 256;
const REWALK_AT_LEAST: usize = 512;
const REWALK_SHARE: usize = 8;
const REFRESH_STAMPS_AT: usize = 256;

pub(crate) enum Reconciled {
    Rewalk,
    Patched {
        save: bool,
        dirs: Vec<IndexedDir>,
        since: i64,
    },
}

#[derive(Default)]
struct Checked {
    stale: Vec<Vec<u8>>,
    seen: Vec<(u64, u64)>,
    reshaped: bool,
}

fn open_root(path: &Path) -> Option<OwnedFd> {
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
    openat(CWD, path, flags, Mode::empty()).ok()
}

fn stat_dir(root: &OwnedFd, rel: &Path) -> Option<Stat> {
    if rel.as_os_str().is_empty() {
        statat(root, ".", AtFlags::empty()).ok()
    } else {
        statat(root, rel, AtFlags::SYMLINK_NOFOLLOW).ok()
    }
}

pub(crate) fn reconcile(ctx: &WalkContext<'_>) -> Reconciled {
    let started = now_nanos();
    let (mut dirs, scanned_at) = {
        let index = ctx.index.lock().unwrap_or_else(PoisonError::into_inner);
        (index.indexed_dirs(), index.stamps.scanned_at)
    };
    let Some(root) = open_root(ctx.root) else {
        return Reconciled::Rewalk;
    };
    let threads = std::thread::available_parallelism()
        .map_or(1, |count| count.get())
        .clamp(1, WALK_THREADS);
    let share = dirs.len().div_ceil(threads).max(1);
    let checked: Option<Vec<Checked>> = std::thread::scope(|scope| {
        let workers: Vec<_> = dirs
            .chunks_mut(share)
            .map(|part| scope.spawn(|| check(ctx, &root, part, scanned_at)))
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().ok())
            .collect()
    });
    let Some(checked) = checked else {
        return Reconciled::Rewalk;
    };
    let mut seen = HashSet::with_capacity(dirs.len());
    let mut stale = Vec::new();
    for part in checked {
        if part.reshaped || !part.seen.into_iter().all(|identity| seen.insert(identity)) {
            return Reconciled::Rewalk;
        }
        stale.extend(part.stale);
    }
    if stale.len() > REWALK_AT_LEAST.max(dirs.len() / REWALK_SHARE) {
        return Reconciled::Rewalk;
    }
    stale.sort_unstable();
    let root_ignore = IgnoreChain::for_root(ctx.root, ctx.rules.respect_gitignore);
    let patch = PatchContext {
        root: ctx.root,
        show_hidden: ctx.show_hidden,
        mounts: ctx.mounts,
        rules: ctx.rules,
        root_ignore: &root_ignore,
        watch: ctx.watch.as_deref(),
    };
    let mut changed = false;
    for rel in &stale {
        if ctx.cancel.load(Ordering::Relaxed) {
            break;
        }
        let mut index = ctx.index.lock().unwrap_or_else(PoisonError::into_inner);
        changed |= index.revalidate(Path::new(OsStr::from_bytes(rel)), &patch);
        ctx.indexed.store(index.len(), Ordering::Release);
    }
    let mut index = ctx.index.lock().unwrap_or_else(PoisonError::into_inner);
    if changed {
        index.restore_postings();
    }
    index.stamps.scanned_at = started;
    drop(index);
    Reconciled::Patched {
        save: !ctx.cancel.load(Ordering::Relaxed) && (changed || stale.len() > REFRESH_STAMPS_AT),
        dirs,
        since: started,
    }
}

fn check(
    ctx: &WalkContext<'_>,
    root: &OwnedFd,
    dirs: &mut [IndexedDir],
    scanned_at: i64,
) -> Checked {
    let mut out = Checked::default();
    for dir in dirs {
        if ctx.cancel.load(Ordering::Relaxed) {
            break;
        }
        let rel = Path::new(OsStr::from_bytes(&dir.rel));
        let full = ctx.root.join(rel);
        let is_root = dir.rel.is_empty();
        if !is_root && ctx.mounts.skip_subdir(&full) {
            if dir.filled {
                out.stale.push(dir.rel.clone());
            }
            continue;
        }
        let Some(stat) = stat_dir(root, rel) else {
            dir.stamp = Stamp::default();
            out.stale.push(dir.rel.clone());
            continue;
        };
        out.seen.push((stat.st_dev, stat.st_ino));
        let now = Stamp::of(&stat);
        let stale = !dir.stamp.unchanged(now, scanned_at);
        if (is_root || stale || dir.stamp.rules != 0)
            && rules_mark(&full, is_root, ctx.rules.respect_gitignore) != dir.stamp.rules
        {
            out.reshaped = true;
        }
        if stale {
            out.stale.push(dir.rel.clone());
        }
        dir.stamp = now;
    }
    out
}

pub(crate) fn watch_checked(ctx: &WalkContext<'_>, dirs: &[IndexedDir], since: i64) {
    let Some(watch) = &ctx.watch else {
        return;
    };
    let Some(root) = open_root(ctx.root) else {
        watch.mark_failed();
        return;
    };
    for chunk in dirs.chunks(CHUNK) {
        if ctx.cancel.load(Ordering::Relaxed) {
            return;
        }
        let mut armed: Vec<_> = chunk
            .iter()
            .filter_map(|dir| {
                let rel = Path::new(OsStr::from_bytes(&dir.rel));
                let full = ctx.root.join(rel);
                let watched = (dir.rel.is_empty() || !ctx.mounts.skip_subdir(&full))
                    && ctx.mounts.can_watch_dir(&full);
                watched.then_some((rel, dir.stamp, false))
            })
            .collect();
        watch.arm_batch(
            armed.iter_mut().map(|(rel, _, failed)| (*rel, failed)),
            ctx.cancel,
        );
        for (rel, seen, failed) in armed {
            if failed {
                watch.mark_failed();
            }
            let moved_on = match stat_dir(&root, rel) {
                Some(stat) => !seen.unchanged(Stamp::of(&stat), since),
                None => seen.ino != 0,
            };
            if moved_on {
                watch.report(rel);
            }
        }
    }
}
