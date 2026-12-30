use std::collections::{HashSet, VecDeque};
use std::ffi::OsStr;
use std::hash::BuildHasher;
use std::io::Read;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags, RawDir, openat, statat};
use rustix::io::Errno;

use super::bits::mask;
use super::index::{
    DirHint, Index, PreparedBatchView, PreparedDir, PreparedRow, WALK_THREADS, WalkSeeds,
};
use super::mounts::MountGuard;
use super::names::{EMPTY, PreparedName, Refusal};
use super::row::RowFlags;
use super::rules::{CompiledRules, IgnoreChain, SearchRules};
use super::stamps::{Stamp, now_nanos, rules_mark};
use super::watch::WatchCore;

const DENTS_BYTES: usize = 131_072;
const MAX_RETAINED_NAME_BYTES: usize = 64 * 1024;
const MAX_RETAINED_SPANS: usize = 4096;
const DOT_HIDDEN_NAME: &str = ".hidden";
const DOT_HIDDEN_MAX_BYTES: u64 = 1024 * 1024;

const EARLY_ROWS: usize = 10_000;
const BATCH_DIRS: usize = 16;
const BATCH_ROWS: usize = 4096;
const CANCEL_RECHECK: Duration = Duration::from_millis(50);

const LOCAL_LOOKUP_LEN: usize = 4096;
const LOCAL_LOOKUP_MASK: usize = LOCAL_LOOKUP_LEN - 1;
const LOCAL_DEDUP_CAP: usize = 2048;
const MAX_RETAINED_BYTES: usize = 128 * 1024;
const MAX_RETAINED_ITEMS: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    Directory,
    Symlink,
    Other,
}

struct Span {
    start: u32,
    len: u16,
    kind: EntryKind,
}

#[derive(Default)]
pub(crate) struct DirectoryRead {
    names: Vec<u8>,
    spans: Vec<Span>,
    pub(crate) partial: Option<Refusal>,
    pub(crate) watch_failed: bool,
    pub(crate) has_gitignore: bool,
    pub(crate) has_git_dir: bool,
    pub(crate) stamp: Stamp,
    dot_hidden: Option<HashSet<Vec<u8>>>,
}

impl DirectoryRead {
    fn reset(&mut self, watch_failed: bool) {
        self.names.clear();
        if self.names.capacity() > MAX_RETAINED_NAME_BYTES {
            self.names = Vec::new();
        }
        self.spans.clear();
        if self.spans.capacity() > MAX_RETAINED_SPANS {
            self.spans = Vec::new();
        }
        self.partial = None;
        self.watch_failed = watch_failed;
        self.has_gitignore = false;
        self.has_git_dir = false;
        self.stamp = Stamp::default();
        self.dot_hidden = None;
    }

    fn len(&self) -> usize {
        self.spans.len()
    }

    fn mark_rules(&mut self, dir: &Path, is_root: bool, respect_gitignore: bool) {
        let ruled = self.dot_hidden.is_some()
            || (respect_gitignore && (self.has_gitignore || self.has_git_dir));
        if is_root || ruled {
            self.stamp.rules = rules_mark(dir, is_root, respect_gitignore);
        }
    }

    pub(crate) fn visible_entries(
        &self,
        show_hidden: bool,
    ) -> impl Iterator<Item = (&OsStr, RowFlags)> {
        self.spans.iter().filter_map(move |span| {
            let start = span.start as usize;
            let bytes = &self.names[start..start + usize::from(span.len)];
            let name = OsStr::from_bytes(bytes);
            let rule_hidden = self
                .dot_hidden
                .as_ref()
                .is_some_and(|names| names.contains(bytes));
            let flags = RowFlags::new(
                span.kind == EntryKind::Directory,
                rule_hidden,
                span.kind == EntryKind::Symlink,
            );
            (show_hidden || (!rule_hidden && bytes.first() != Some(&b'.'))).then_some((name, flags))
        })
    }

    fn push(&mut self, bytes: &[u8], kind: EntryKind) -> Result<(), Refusal> {
        let start = u32::try_from(self.names.len()).map_err(|_| "capacity")?;
        let len = u16::try_from(bytes.len()).map_err(|_| "capacity")?;
        self.names
            .try_reserve(bytes.len())
            .map_err(|_| "allocation")?;
        self.spans.try_reserve(1).map_err(|_| "allocation")?;
        self.names.extend_from_slice(bytes);
        self.spans.push(Span { start, len, kind });
        Ok(())
    }
}

fn open_dir(dir: &Path, follow: bool) -> std::io::Result<OwnedFd> {
    let mut flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY;
    if !follow {
        flags |= OFlags::NOFOLLOW;
    }
    openat(CWD, dir, flags, Mode::empty()).map_err(std::io::Error::from)
}

fn read_dot_hidden_at(dir_fd: impl AsFd) -> Option<HashSet<Vec<u8>>> {
    let fd = openat(
        dir_fd,
        DOT_HIDDEN_NAME,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .ok()?;
    let file = std::fs::File::from(fd);
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = Vec::new();
    file.take(DOT_HIDDEN_MAX_BYTES + 1)
        .read_to_end(&mut text)
        .ok()?;
    if text.len() as u64 > DOT_HIDDEN_MAX_BYTES {
        return None;
    }
    let mut set = HashSet::new();
    for line in text.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if !line.is_empty() {
            set.insert(line.to_vec());
        }
    }
    Some(set)
}

fn read_fd_into(
    fd: &OwnedFd,
    stop: impl Fn() -> bool,
    watch_failed: bool,
    out: &mut DirectoryRead,
) {
    out.reset(watch_failed);
    let mut has_dot_hidden = false;
    let mut buf = [MaybeUninit::<u8>::uninit(); DENTS_BYTES];
    let mut iter = RawDir::new(fd.as_fd(), &mut buf);
    while let Some(item) = iter.next() {
        if stop() {
            out.partial = Some("cancelled");
            return;
        }
        let entry = match item {
            Ok(entry) => entry,
            Err(Errno::NOENT) => break,
            Err(_) => {
                out.partial.get_or_insert("unreadable");
                return;
            }
        };
        let bytes = entry.file_name().to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        has_dot_hidden |= bytes == DOT_HIDDEN_NAME.as_bytes();
        out.has_gitignore |= bytes == b".gitignore";
        out.has_git_dir |= bytes == b".git";
        let kind = match entry.file_type() {
            FileType::Directory => EntryKind::Directory,
            FileType::Symlink => EntryKind::Symlink,
            FileType::Unknown => {
                match statat(
                    fd.as_fd(),
                    entry.file_name(),
                    AtFlags::SYMLINK_NOFOLLOW | AtFlags::NO_AUTOMOUNT,
                ) {
                    Ok(stat) => match FileType::from_raw_mode(stat.st_mode) {
                        FileType::Directory => EntryKind::Directory,
                        FileType::Symlink => EntryKind::Symlink,
                        _ => EntryKind::Other,
                    },
                    Err(_) => {
                        out.partial.get_or_insert("unreadable");
                        continue;
                    }
                }
            }
            _ => EntryKind::Other,
        };
        if let Err(reason) = out.push(bytes, kind) {
            out.partial = Some(reason);
            return;
        }
    }
    if has_dot_hidden && !stop() {
        out.dot_hidden = read_dot_hidden_at(fd.as_fd());
    }
}

pub(crate) fn read_dir_local(
    dir: &Path,
    is_root: bool,
    respect_gitignore: bool,
) -> std::io::Result<DirectoryRead> {
    let fd = open_dir(dir, is_root)?;
    let stamp = Stamp::of(&rustix::fs::fstat(&fd)?);
    let mut out = DirectoryRead::default();
    read_fd_into(&fd, || false, false, &mut out);
    out.stamp = stamp;
    out.mark_rules(dir, is_root, respect_gitignore);
    Ok(out)
}

struct LocalQueued {
    dir: PathBuf,
    hint: Option<DirHint>,
    ignore: IgnoreChain,
}

struct PreparedSubdir {
    path: PathBuf,
    local_name: u32,
    ignore: IgnoreChain,
}

struct PrepBatch {
    seeds: WalkSeeds,
    bytes: Vec<u8>,
    names: Vec<PreparedName>,
    lookup: Vec<u32>,
    touched: Vec<u16>,
    rows: Vec<PreparedRow>,
    subdirs: Vec<PreparedSubdir>,
    dirs: Vec<PreparedDir>,
    resolved: Vec<u32>,
}

impl PrepBatch {
    fn new(seeds: WalkSeeds) -> Self {
        Self {
            seeds,
            bytes: Vec::new(),
            names: Vec::new(),
            lookup: Vec::new(),
            touched: Vec::new(),
            rows: Vec::new(),
            subdirs: Vec::new(),
            dirs: Vec::new(),
            resolved: Vec::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.dirs.is_empty()
    }

    fn row_count(&self) -> usize {
        self.rows.len()
    }

    fn push_directory(
        &mut self,
        item: OpenedDir,
        read: &DirectoryRead,
        show_hidden: bool,
        rules: &CompiledRules,
    ) -> Result<(), Refusal> {
        self.dirs.try_reserve(1).map_err(|_| "allocation")?;
        let hint = item.hint.map(|h| {
            (
                h,
                self.seeds.block_hash.hash_one((h.parent_block, h.name_id)),
            )
        });
        let name_start = self.names.len();
        let row_start = self.rows.len();
        let subdirs_start = self.subdirs.len();
        let bytes_start = self.bytes.len();
        let touched_start = self.touched.len();
        let max_name_len = match self.stage_rows(&item.dir, read, show_hidden, rules, &item.ignore)
        {
            Ok(max_name_len) => max_name_len,
            Err(reason) => {
                self.reset_lookup(touched_start);
                self.names.truncate(name_start);
                self.resolved.truncate(name_start);
                self.rows.truncate(row_start);
                self.subdirs.truncate(subdirs_start);
                self.bytes.truncate(bytes_start);
                return Err(reason);
            }
        };
        self.dirs.push(PreparedDir {
            rel: item.rel,
            hint,
            name_range: name_start..self.names.len(),
            row_range: row_start..self.rows.len(),
            subdirs_range: subdirs_start..self.subdirs.len(),
            max_name_len,
            partial: read.partial,
            watch_failed: read.watch_failed,
            stamp: read.stamp,
        });
        Ok(())
    }

    fn stage_rows(
        &mut self,
        dir: &Path,
        read: &DirectoryRead,
        show_hidden: bool,
        rules: &CompiledRules,
        dir_ignore: &IgnoreChain,
    ) -> Result<usize, Refusal> {
        let mut max_name_len = 0;
        let use_dedup = !(self.dirs.is_empty() && read.len() >= LOCAL_DEDUP_CAP);
        if use_dedup && self.lookup.is_empty() {
            self.lookup
                .try_reserve_exact(LOCAL_LOOKUP_LEN)
                .map_err(|_| "allocation")?;
            self.lookup.resize(LOCAL_LOOKUP_LEN, EMPTY);
        }
        let child_ignore = if rules.respect_gitignore {
            dir_ignore.enter_dir(dir, read.has_gitignore, read.has_git_dir)
        } else {
            IgnoreChain::default()
        };
        let check_path_excludes = rules.has_path_excludes();
        let check_ignore = !child_ignore.is_empty();
        for (os_name, flags) in read.visible_entries(show_hidden) {
            let bytes = os_name.as_bytes();
            if rules.is_excluded_name(bytes, flags.is_dir()) {
                continue;
            }
            let mut full_path = None;
            if check_path_excludes || check_ignore {
                let path = staged_path(dir, os_name)?;
                if check_path_excludes && rules.is_excluded_path(&path) {
                    continue;
                }
                if check_ignore && child_ignore.is_ignored(&path, flags.is_dir()) {
                    continue;
                }
                full_path = Some(path);
            }
            let hash = self.seeds.name_hash.hash_one(bytes);
            let local_name = self.intern_local(bytes, hash, use_dedup)?;
            self.rows.try_reserve(1).map_err(|_| "allocation")?;
            self.rows.push(PreparedRow { local_name, flags });
            max_name_len = max_name_len.max(bytes.len());
            if flags.is_dir() {
                let path = match full_path {
                    Some(path) => path,
                    None => staged_path(dir, os_name)?,
                };
                self.subdirs.try_reserve(1).map_err(|_| "allocation")?;
                self.subdirs.push(PreparedSubdir {
                    path,
                    local_name,
                    ignore: child_ignore.clone(),
                });
            }
        }
        Ok(max_name_len)
    }

    fn intern_local(&mut self, bytes: &[u8], hash: u64, use_dedup: bool) -> Result<u32, Refusal> {
        if use_dedup {
            let mut at = hash as usize & LOCAL_LOOKUP_MASK;
            loop {
                let id = self.lookup[at];
                if id == EMPTY {
                    break;
                }
                let existing = &self.names[id as usize];
                if existing.hash == hash
                    && existing.len as usize == bytes.len()
                    && &self.bytes[existing.off as usize..existing.off as usize + bytes.len()]
                        == bytes
                {
                    return Ok(id);
                }
                at = (at + 1) & LOCAL_LOOKUP_MASK;
            }
            let track = self.touched.len() < LOCAL_DEDUP_CAP;
            if track {
                self.touched.try_reserve(1).map_err(|_| "allocation")?;
            }
            let id = self.push_local_name(bytes, hash)?;
            if track {
                self.lookup[at] = id;
                self.touched.push(at as u16);
            }
            return Ok(id);
        }
        self.push_local_name(bytes, hash)
    }

    fn push_local_name(&mut self, bytes: &[u8], hash: u64) -> Result<u32, Refusal> {
        let id = u32::try_from(self.names.len())
            .ok()
            .filter(|&id| id != EMPTY)
            .ok_or("capacity")?;
        let off = u32::try_from(self.bytes.len()).map_err(|_| "capacity")?;
        let len = u32::try_from(bytes.len()).map_err(|_| "capacity")?;
        self.bytes
            .try_reserve(bytes.len())
            .map_err(|_| "allocation")?;
        self.names.try_reserve(1).map_err(|_| "allocation")?;
        self.resolved.try_reserve(1).map_err(|_| "allocation")?;
        self.bytes.extend_from_slice(bytes);
        self.names.push(PreparedName {
            off,
            len,
            hash,
            bits: mask(bytes),
        });
        self.resolved.push(EMPTY);
        Ok(id)
    }

    fn publish_parts(
        &mut self,
    ) -> (
        PreparedBatchView<'_>,
        &[PreparedDir],
        &mut [PreparedSubdir],
        &mut [u32],
    ) {
        self.resolved.fill(EMPTY);
        (
            PreparedBatchView {
                epoch: self.seeds.epoch,
                bytes: &self.bytes,
                names: &self.names,
                rows: &self.rows,
            },
            &self.dirs,
            &mut self.subdirs,
            &mut self.resolved,
        )
    }

    fn reset_lookup(&mut self, start: usize) {
        for slot in self.touched.drain(start..) {
            self.lookup[slot as usize] = EMPTY;
        }
    }

    fn clear(&mut self) {
        self.reset_lookup(0);
        self.dirs.clear();
        self.rows.clear();
        self.subdirs.clear();
        self.names.clear();
        self.bytes.clear();
        self.resolved.clear();
        if self.bytes.capacity() > MAX_RETAINED_BYTES {
            self.bytes = Vec::new();
        }
        if self.names.capacity() > MAX_RETAINED_ITEMS {
            self.names = Vec::new();
        }
        if self.rows.capacity() > MAX_RETAINED_ITEMS {
            self.rows = Vec::new();
        }
        if self.subdirs.capacity() > MAX_RETAINED_ITEMS {
            self.subdirs = Vec::new();
        }
        if self.dirs.capacity() > MAX_RETAINED_ITEMS {
            self.dirs = Vec::new();
        }
        if self.resolved.capacity() > MAX_RETAINED_ITEMS {
            self.resolved = Vec::new();
        }
    }
}

fn staged_path(parent: &Path, name: &OsStr) -> Result<PathBuf, Refusal> {
    let size = parent.as_os_str().len() + name.len() + 1;
    let mut path = PathBuf::new();
    path.try_reserve(size).map_err(|_| "allocation")?;
    path.push(parent);
    path.push(name);
    Ok(path)
}

struct Queue<T> {
    state: Mutex<QueueState<T>>,
    ready: Condvar,
}

struct QueueState<T> {
    pending: VecDeque<T>,
    active: usize,
    waiting: usize,
}

impl<T> Queue<T> {
    fn new(pending: Vec<T>) -> Self {
        Self {
            state: Mutex::new(QueueState {
                pending: pending.into(),
                active: 0,
                waiting: 0,
            }),
            ready: Condvar::new(),
        }
    }

    fn take(&self, batch: &mut Vec<T>, limit: usize, cancel: &AtomicBool) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if cancel.load(Ordering::Relaxed) || (state.pending.is_empty() && state.active == 0) {
                return false;
            }
            if !state.pending.is_empty() {
                let count = state.pending.len().div_ceil(state.waiting + 1).min(limit);
                batch.extend(state.pending.drain(..count));
                state.active += 1;
                return true;
            }
            state.waiting += 1;
            let (guard, _) = self
                .ready
                .wait_timeout(state, CANCEL_RECHECK)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state = guard;
            state.waiting -= 1;
        }
    }

    fn complete(&self, children: &mut Vec<T>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let added = children.len();
        state.pending.extend(children.drain(..));
        state.active -= 1;
        let wakes = if state.active == 0 && state.pending.is_empty() {
            state.waiting
        } else {
            state.waiting.min(added)
        };
        for _ in 0..wakes {
            self.ready.notify_one();
        }
    }
}

pub(crate) struct WalkContext<'a> {
    pub(crate) index: &'a Mutex<Index>,
    pub(crate) root: &'a Path,
    pub(crate) show_hidden: bool,
    pub(crate) mounts: &'a MountGuard,
    pub(crate) rules: &'a CompiledRules,
    pub(crate) cancel: &'a AtomicBool,
    pub(crate) indexed: &'a AtomicUsize,
    pub(crate) watch: Option<Arc<WatchCore>>,
}

struct OpenedDir {
    dir: PathBuf,
    rel: PathBuf,
    fd: OwnedFd,
    hint: Option<DirHint>,
    ignore: IgnoreChain,
    watch_failed: bool,
    stamp: Stamp,
}

fn rel_of(root: &Path, dir: &Path) -> PathBuf {
    dir.strip_prefix(root)
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

pub(crate) fn walk_local(ctx: &WalkContext<'_>) -> usize {
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, WALK_THREADS);
    let seeds = {
        let mut index = ctx
            .index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        index.stamps.scanned_at = now_nanos();
        index.walk_seeds()
    };
    let root_ignore = IgnoreChain::for_root(ctx.root, ctx.rules.respect_gitignore);
    let initial = vec![LocalQueued {
        dir: ctx.root.to_path_buf(),
        hint: None,
        ignore: root_ignore,
    }];
    let queue = Queue::new(initial);
    let dirs = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| scope.spawn(|| worker(ctx, &queue, seeds.clone())))
            .collect();
        workers
            .into_iter()
            .map(|handle| handle.join().unwrap_or(0))
            .sum()
    });
    let mut index = ctx
        .index
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if ctx.cancel.load(Ordering::Relaxed) {
        index.mark_partial("cancelled");
    }
    index.finish();
    ctx.indexed.store(index.len(), Ordering::Release);
    dirs
}

pub fn walk_local_sync(root: &Path, show_hidden: bool) -> (Index, usize) {
    let mounts = MountGuard::from_system();
    let rules = CompiledRules::new(root, &SearchRules::default());
    let index = Mutex::new(Index::new());
    let cancel = AtomicBool::new(false);
    let indexed = AtomicUsize::new(0);
    let ctx = WalkContext {
        index: &index,
        root,
        show_hidden,
        mounts: &mounts,
        rules: &rules,
        cancel: &cancel,
        indexed: &indexed,
        watch: None,
    };
    let dirs = walk_local(&ctx);
    let index = index
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    (index, dirs)
}

fn worker(ctx: &WalkContext<'_>, queue: &Queue<LocalQueued>, seeds: WalkSeeds) -> usize {
    let mut pending = Vec::with_capacity(BATCH_DIRS);
    let mut dir_buf = DirectoryRead::default();
    let mut batch = PrepBatch::new(seeds);
    let mut children = Vec::new();
    let mut dirs = 0;
    let mut opened = Vec::with_capacity(BATCH_DIRS);
    loop {
        let limit = if ctx.indexed.load(Ordering::Relaxed) < EARLY_ROWS {
            1
        } else {
            BATCH_DIRS
        };
        if !queue.take(&mut pending, limit, ctx.cancel) {
            return dirs;
        }
        opened.clear();
        for queued in pending.drain(..) {
            if ctx.cancel.load(Ordering::Relaxed) {
                break;
            }
            if queued.dir != ctx.root && ctx.mounts.skip_subdir(&queued.dir) {
                continue;
            }
            let fd = match open_dir(&queued.dir, queued.dir == ctx.root) {
                Ok(fd) => fd,
                Err(error) => {
                    if queued.dir == ctx.root
                        || !matches!(
                            error.raw_os_error(),
                            Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
                        )
                    {
                        ctx.index
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .mark_partial("unreadable");
                    }
                    continue;
                }
            };
            let stamp = match ctx.mounts.visit_fd(&fd) {
                Ok(Some(stat)) => Stamp::of(&stat),
                Ok(None) => continue,
                Err(_) => {
                    ctx.index
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .mark_partial("unreadable");
                    continue;
                }
            };
            opened.push(OpenedDir {
                rel: rel_of(ctx.root, &queued.dir),
                dir: queued.dir,
                fd,
                hint: queued.hint,
                ignore: queued.ignore,
                watch_failed: false,
                stamp,
            });
        }
        if let Some(watch) = &ctx.watch {
            watch.arm_batch(
                opened.iter_mut().filter_map(|item| {
                    ctx.mounts
                        .can_watch_dir(&item.dir)
                        .then_some((item.rel.as_path(), &mut item.watch_failed))
                }),
                ctx.cancel,
            );
        }
        for item in opened.drain(..) {
            if ctx.cancel.load(Ordering::Relaxed) {
                break;
            }
            read_fd_into(
                &item.fd,
                || ctx.cancel.load(Ordering::Relaxed),
                item.watch_failed,
                &mut dir_buf,
            );
            dir_buf.stamp = item.stamp;
            dir_buf.mark_rules(
                &item.dir,
                item.rel.as_os_str().is_empty(),
                ctx.rules.respect_gitignore,
            );
            if let Err(reason) = batch.push_directory(item, &dir_buf, ctx.show_hidden, ctx.rules) {
                ctx.index
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .mark_partial(reason);
                break;
            }
            if batch.row_count() >= BATCH_ROWS {
                dirs += publish(ctx, &mut batch, &mut children);
            }
        }
        dirs += publish(ctx, &mut batch, &mut children);
        queue.complete(&mut children);
    }
}

fn publish(ctx: &WalkContext<'_>, batch: &mut PrepBatch, children: &mut Vec<LocalQueued>) -> usize {
    let mut dirs = 0;
    if !batch.is_empty() && !ctx.cancel.load(Ordering::Relaxed) {
        let (view, prepared_dirs, subdirs, resolved) = batch.publish_parts();
        let mut index = ctx
            .index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut force_slow = false;
        for dir in prepared_dirs {
            if ctx.cancel.load(Ordering::Relaxed) {
                break;
            }
            if children.try_reserve(dir.subdirs_range.len()).is_err() {
                index.mark_partial("allocation");
                break;
            }
            let (pushed, parent) = index.push_prepared_dir(&view, dir, resolved, &mut force_slow);
            if pushed {
                dirs += 1;
                let epoch = index.epoch;
                for sub in &mut subdirs[dir.subdirs_range.clone()] {
                    let name_id = resolved[sub.local_name as usize];
                    let hint = (name_id != EMPTY).then_some(DirHint {
                        epoch,
                        parent_block: parent,
                        name_id,
                    });
                    children.push(LocalQueued {
                        dir: std::mem::take(&mut sub.path),
                        hint,
                        ignore: std::mem::take(&mut sub.ignore),
                    });
                }
            } else {
                force_slow = true;
            }
        }
        ctx.indexed.store(index.len(), Ordering::Release);
    }
    batch.clear();
    dirs
}
