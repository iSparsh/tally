use std::collections::HashMap;
use std::ffi::OsStr;
use std::ops::Range;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use super::bits;
use super::blocks::{Blocks, display_len};
use super::mounts::MountGuard;
use super::names::{EMPTY, Names, PreparedName, Refusal, SLAB, Seeded};
use super::row::{Row, RowFlags};
use super::rules::{CompiledRules, IgnoreChain};
use super::stamps::{Stamp, Stamps};
use super::walk::{DirectoryRead, read_dir_local};
use super::watch::WatchCore;

pub(crate) const WALK_THREADS: usize = 4;
pub(crate) const PARALLEL_SCORE_AT: usize = 2048;

const LOSSY_DIR_EXPANSION: usize = 4;
const RAW_LEAF_EXPANSION: usize = 6;
const RECLAIM_MIN_BYTES: usize = 1024 * 1024;
const RECLAIM_DIVISOR: usize = 100;

#[derive(Clone)]
pub(crate) struct WalkSeeds {
    pub(crate) epoch: u64,
    pub(crate) name_hash: Seeded,
    pub(crate) block_hash: Seeded,
}

#[derive(Clone, Copy)]
pub(crate) struct DirHint {
    pub(crate) epoch: u64,
    pub(crate) parent_block: u32,
    pub(crate) name_id: u32,
}

#[derive(Clone, Copy)]
pub(crate) struct PreparedRow {
    pub(crate) local_name: u32,
    pub(crate) flags: RowFlags,
}

pub(crate) struct PreparedDir {
    pub(crate) rel: PathBuf,
    pub(crate) hint: Option<(DirHint, u64)>,
    pub(crate) name_range: Range<usize>,
    pub(crate) row_range: Range<usize>,
    pub(crate) subdirs_range: Range<usize>,
    pub(crate) max_name_len: usize,
    pub(crate) partial: Option<Refusal>,
    pub(crate) watch_failed: bool,
    pub(crate) stamp: Stamp,
}

pub(crate) struct IndexedDir {
    pub(crate) rel: Vec<u8>,
    pub(crate) stamp: Stamp,
    pub(crate) filled: bool,
}

pub(crate) struct PreparedBatchView<'a> {
    pub(crate) epoch: u64,
    pub(crate) bytes: &'a [u8],
    pub(crate) names: &'a [PreparedName],
    pub(crate) rows: &'a [PreparedRow],
}

impl PreparedBatchView<'_> {
    #[inline]
    pub(crate) fn name_bytes(&self, name: &PreparedName) -> &[u8] {
        let start = name.off as usize;
        &self.bytes[start..start + name.len as usize]
    }
}

#[derive(Default)]
pub(crate) struct Scratch {
    pub(crate) ancestors: Vec<u32>,
    pub(crate) raw: Vec<u8>,
}

#[derive(Default)]
pub(crate) struct Siblings {
    scratch: Scratch,
    parent: Option<u32>,
    prefix: usize,
}

pub(crate) struct Postings {
    name_rows_off: Vec<u32>,
    name_rows: Vec<u32>,
    leaf_bits: Vec<u64>,
}

impl Postings {
    fn build(index: &Index) -> Result<Self, Refusal> {
        let mut name_rows_off = zeroed(index.names.len() + 1)?;
        let mut name_rows = zeroed(index.len())?;
        let mut leaf_bits = zeroed(index.blocks.len())?;
        for row in &index.rows {
            let parent = row.parent();
            name_rows_off[row.name as usize] += 1;
            if parent != EMPTY {
                leaf_bits[parent as usize] |= index.names.bits(row.name as usize);
            }
        }
        let mut end = 0;
        for offset in &mut name_rows_off {
            end += *offset;
            *offset = end;
        }
        for (id, row) in index.rows.iter().enumerate().rev() {
            let offset = &mut name_rows_off[row.name as usize];
            *offset -= 1;
            name_rows[*offset as usize] = id as u32;
        }
        Ok(Self {
            name_rows_off,
            name_rows,
            leaf_bits,
        })
    }

    pub(crate) fn rows(&self, name: usize) -> &[u32] {
        let Some(bounds) = self.name_rows_off.get(name..=name + 1) else {
            return &[];
        };
        &self.name_rows[bounds[0] as usize..bounds[1] as usize]
    }

    pub(crate) fn leaf_bits(&self, dir: usize) -> u64 {
        self.leaf_bits.get(dir).copied().unwrap_or(0)
    }

    fn bytes(&self, allocated: bool) -> usize {
        let count = |len, capacity| if allocated { capacity } else { len };
        (count(self.name_rows_off.len(), self.name_rows_off.capacity())
            + count(self.name_rows.len(), self.name_rows.capacity()))
            * std::mem::size_of::<u32>()
            + count(self.leaf_bits.len(), self.leaf_bits.capacity()) * std::mem::size_of::<u64>()
    }
}

fn zeroed<T: Copy + Default>(len: usize) -> Result<Vec<T>, Refusal> {
    let mut values = Vec::new();
    values.try_reserve_exact(len).map_err(|_| "allocation")?;
    values.resize(len, T::default());
    Ok(values)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Patch {
    Skipped,
    Unchanged,
    Unreadable,
    Changed,
}

pub(crate) struct PatchContext<'a> {
    pub(crate) root: &'a Path,
    pub(crate) show_hidden: bool,
    pub(crate) mounts: &'a MountGuard,
    pub(crate) rules: &'a CompiledRules,
    pub(crate) root_ignore: &'a IgnoreChain,
    pub(crate) watch: Option<&'a WatchCore>,
}

pub struct Index {
    pub(crate) names: Names,
    pub(crate) blocks: Blocks,
    pub(crate) rows: Vec<Row>,
    pub(crate) postings: Option<Postings>,
    pub(crate) partial: Option<Refusal>,
    pub(crate) watch_degraded: bool,
    pub(crate) epoch: u64,
    pub(crate) stamps: Stamps,
    retired_bytes: usize,
}

impl Default for Index {
    fn default() -> Self {
        Self::new()
    }
}

impl Index {
    pub fn new() -> Self {
        Self {
            names: Names::new(),
            blocks: Blocks::new(),
            rows: Vec::new(),
            postings: None,
            partial: None,
            watch_degraded: false,
            epoch: 0,
            stamps: Stamps::default(),
            retired_bytes: 0,
        }
    }

    pub(crate) fn from_parts(names: Names, blocks: Blocks, rows: Vec<Row>) -> Self {
        Self {
            names,
            blocks,
            rows,
            postings: None,
            partial: None,
            watch_degraded: false,
            epoch: 0,
            stamps: Stamps::default(),
            retired_bytes: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn partial_reason(&self) -> Option<&'static str> {
        self.partial
    }

    pub(crate) fn mark_partial(&mut self, reason: Refusal) {
        if matches!(reason, "capacity" | "allocation") {
            self.partial = Some(reason);
        } else {
            self.partial.get_or_insert(reason);
        }
    }

    pub(crate) fn unfinished(&self) -> bool {
        self.storage_refused() || self.partial == Some("cancelled")
    }

    fn storage_refused(&self) -> bool {
        matches!(self.partial, Some("allocation" | "capacity"))
    }

    pub(crate) fn walk_seeds(&self) -> WalkSeeds {
        WalkSeeds {
            epoch: self.epoch,
            name_hash: self.names.hasher(),
            block_hash: self.blocks.hasher(),
        }
    }

    pub fn raw(&self, row: usize) -> Vec<u8> {
        let mut scratch = Scratch::default();
        self.reconstruct(row, &mut scratch);
        scratch.raw
    }

    pub(crate) fn raw_into<'a>(&self, row: usize, scratch: &'a mut Scratch) -> &'a [u8] {
        self.reconstruct(row, scratch);
        &scratch.raw
    }

    pub(crate) fn sibling_raw<'a>(&self, row: usize, siblings: &'a mut Siblings) -> &'a [u8] {
        let entry = self.rows[row];
        let name = self.names.get(entry.name);
        if siblings.parent == Some(entry.parent()) {
            siblings.scratch.raw.truncate(siblings.prefix);
            siblings.scratch.raw.extend_from_slice(name);
        } else {
            self.reconstruct(row, &mut siblings.scratch);
            siblings.parent = Some(entry.parent());
            siblings.prefix = siblings.scratch.raw.len() - name.len();
        }
        &siblings.scratch.raw
    }

    pub(crate) fn directory_path_into<'a>(&self, dir: u32, scratch: &'a mut Scratch) -> &'a [u8] {
        scratch.raw.clear();
        if dir == EMPTY {
            return &scratch.raw;
        }
        self.blocks.ancestors(dir, &mut scratch.ancestors);
        for &name in scratch.ancestors.iter().rev() {
            scratch.raw.extend_from_slice(self.names.get(name));
            scratch.raw.push(b'/');
        }
        &scratch.raw
    }

    fn reconstruct(&self, row: usize, scratch: &mut Scratch) {
        let entry = self.rows[row];
        self.directory_path_into(entry.parent(), scratch);
        scratch.raw.extend_from_slice(self.names.get(entry.name));
    }

    pub(crate) fn path_len(&self, row: usize) -> usize {
        let row = self.rows[row];
        let parent = row.parent();
        let name = self.names.get(row.name);
        let name_len = if self.names.bits(row.name as usize) & bits::UNKNOWN == 0 {
            name.len()
        } else {
            display_len(name)
        };
        self.blocks.text_len(parent) as usize + usize::from(parent != EMPTY) + name_len
    }

    pub fn is_dir(&self, row: usize) -> bool {
        self.rows[row].flags().is_dir()
    }

    pub(crate) fn row_flags(&self, row: usize) -> RowFlags {
        self.rows[row].flags()
    }

    fn set_flags(&mut self, row: usize, flags: RowFlags) {
        self.rows[row].set_flags(flags);
    }

    pub(crate) fn folder_slot(&self, row: usize) -> usize {
        let parent = self.rows[row].parent();
        if parent == EMPTY {
            self.blocks.len()
        } else {
            parent as usize
        }
    }

    pub(crate) fn folder_slots(&self) -> usize {
        self.blocks.len() + 1
    }

    pub fn push_path(&mut self, path: &[u8], is_dir: bool) -> bool {
        self.push_path_flags(path, RowFlags::new(is_dir, false, false))
    }

    fn push_path_flags(&mut self, path: &[u8], flags: RowFlags) -> bool {
        if self.storage_refused() {
            return false;
        }
        if let Err(reason) = self.try_push(path, flags) {
            self.mark_partial(reason);
            return false;
        }
        true
    }

    pub(crate) fn parent(&mut self, path: &[u8]) -> Result<u32, Refusal> {
        let mut parent = EMPTY;
        if !path.is_empty() {
            for part in path.split(|&byte| byte == b'/') {
                let name = self.names.intern(part)?;
                parent = self.blocks.directory(&self.names, parent, name)?;
            }
        }
        Ok(parent)
    }

    fn try_push(&mut self, path: &[u8], flags: RowFlags) -> Result<(), Refusal> {
        let (directory, name) = match path.iter().rposition(|&byte| byte == b'/') {
            Some(at) => (&path[..at], &path[at + 1..]),
            None => (&b""[..], path),
        };
        let parent = self.parent(directory)?;
        self.push_name(parent, name, flags)
    }

    fn listing_bound_fits(&self, parent: u32, leaf_len: usize) -> bool {
        let dir_bound = (self.blocks.text_len(parent) as usize).saturating_mul(LOSSY_DIR_EXPANSION);
        let leaf_bound = leaf_len.saturating_mul(RAW_LEAF_EXPANSION);
        dir_bound.saturating_add(leaf_bound) < usize::from(u16::MAX)
    }

    fn listing_name_fits(&self, mut parent: u32, name: &[u8]) -> bool {
        if self.listing_bound_fits(parent, name.len()) {
            return true;
        }
        let mut bytes = display_len(name);
        let max = usize::from(u16::MAX);
        while parent != EMPTY && bytes <= max {
            let (name_id, next) = self.blocks.record(parent);
            bytes += 1 + display_len(self.names.get(name_id));
            parent = next;
        }
        bytes <= max
    }

    fn push_name(&mut self, parent: u32, name: &[u8], flags: RowFlags) -> Result<(), Refusal> {
        let row = u32::try_from(self.rows.len())
            .ok()
            .filter(|&row| row != EMPTY)
            .ok_or("capacity")?;
        if !self.listing_name_fits(parent, name) {
            if name.len() > SLAB {
                return Err("capacity");
            }
            self.mark_partial("path-length");
            return Ok(());
        }
        let name = self.names.intern(name)?;
        let entry = Row::new(name, parent, flags)?;
        self.rows.try_reserve(1).map_err(|_| "allocation")?;
        self.blocks.add_row(parent, row)?;
        self.postings = None;
        self.rows.push(entry);
        Ok(())
    }

    pub(crate) fn push_directory_read(
        &mut self,
        root: &Path,
        rel: &Path,
        read: &DirectoryRead,
        show_hidden: bool,
        rules: &CompiledRules,
        ignore: &IgnoreChain,
    ) -> bool {
        let dir = root.join(rel);
        let result = (|| {
            let parent = self.parent(rel.as_os_str().as_bytes())?;
            for (name, flags) in read.visible_entries(show_hidden) {
                if !allowed_entry(&dir, name, flags.is_dir(), rules, ignore) {
                    continue;
                }
                self.push_name(parent, name.as_bytes(), flags)?;
            }
            Ok::<(), Refusal>(())
        })();
        if let Err(reason) = result {
            self.mark_partial(reason);
            return false;
        }
        true
    }

    pub(crate) fn push_prepared_dir(
        &mut self,
        batch: &PreparedBatchView<'_>,
        dir: &PreparedDir,
        resolved: &mut [u32],
        force_slow: &mut bool,
    ) -> (bool, u32) {
        if let Some(reason) = dir.partial {
            self.mark_partial(reason);
        }
        if dir.watch_failed {
            self.watch_degraded = true;
        }
        let same_hasher = batch.epoch == self.epoch;
        let parent = match dir.hint {
            Some((hint, block_hash)) if same_hasher && hint.epoch == self.epoch => self
                .blocks
                .directory_hashed(&self.names, hint.parent_block, hint.name_id, block_hash),
            _ => self.parent(dir.rel.as_os_str().as_bytes()),
        };
        let parent = match parent {
            Ok(parent) => parent,
            Err(reason) => {
                self.mark_partial(reason);
                return (false, EMPTY);
            }
        };
        let row_count = dir.row_range.len();
        let stamped = (parent != EMPTY).then_some(parent);
        if dir.partial.is_none() {
            self.stamps.set(stamped, dir.stamp);
        }
        if row_count == 0 {
            return (true, parent);
        }
        let rows_fit = self
            .rows
            .len()
            .checked_add(row_count)
            .is_some_and(|end| end <= EMPTY as usize);
        let names_fit = self.listing_bound_fits(parent, dir.max_name_len);
        let result = if !*force_slow && same_hasher && rows_fit && names_fit {
            self.push_prepared_fast(batch, dir, parent, resolved)
        } else {
            self.push_prepared_slow(batch, dir, parent, resolved, same_hasher, force_slow)
        };
        if let Err(reason) = result {
            self.mark_partial(reason);
            return (false, parent);
        }
        (true, parent)
    }

    fn push_prepared_fast(
        &mut self,
        batch: &PreparedBatchView<'_>,
        dir: &PreparedDir,
        parent: u32,
        resolved: &mut [u32],
    ) -> Result<(), Refusal> {
        let encoded_parent = Row::encode_parent(parent)?;
        self.names.intern_prepared_batch(
            batch.bytes,
            &batch.names[dir.name_range.clone()],
            &mut resolved[dir.name_range.clone()],
        )?;
        let rows = &batch.rows[dir.row_range.clone()];
        self.rows
            .try_reserve(rows.len())
            .map_err(|_| "allocation")?;
        let start_row = self.rows.len() as u32;
        let end_row = start_row + rows.len() as u32;
        self.blocks.add_row_range(parent, start_row, end_row)?;
        self.postings = None;
        for &row in rows {
            let global_name = resolved[row.local_name as usize];
            self.rows.push(Row::new_with_encoded_parent(
                global_name,
                encoded_parent,
                row.flags,
            ));
        }
        Ok(())
    }

    fn push_prepared_slow(
        &mut self,
        batch: &PreparedBatchView<'_>,
        dir: &PreparedDir,
        parent: u32,
        resolved: &mut [u32],
        same_hasher: bool,
        force_slow: &mut bool,
    ) -> Result<(), Refusal> {
        for &row in &batch.rows[dir.row_range.clone()] {
            let local_idx = row.local_name as usize;
            let name = &batch.names[local_idx];
            let bytes = batch.name_bytes(name);
            let id =
                self.push_name_slow(parent, bytes, name.hash, name.bits, row.flags, same_hasher)?;
            if let Some(id) = id {
                resolved[local_idx] = id;
            } else {
                *force_slow = true;
            }
        }
        Ok(())
    }

    fn push_name_slow(
        &mut self,
        parent: u32,
        name: &[u8],
        hash: u64,
        bits_mask: u64,
        flags: RowFlags,
        same_hasher: bool,
    ) -> Result<Option<u32>, Refusal> {
        let row = u32::try_from(self.rows.len())
            .ok()
            .filter(|&row| row != EMPTY)
            .ok_or("capacity")?;
        if !self.listing_name_fits(parent, name) {
            if name.len() > SLAB {
                return Err("capacity");
            }
            self.mark_partial("path-length");
            return Ok(None);
        }
        let id = if same_hasher {
            self.names.intern_prepared(name, hash, bits_mask)?
        } else {
            self.names.intern(name)?
        };
        let entry = Row::new(id, parent, flags)?;
        self.rows.try_reserve(1).map_err(|_| "allocation")?;
        self.blocks.add_row(parent, row)?;
        self.postings = None;
        self.rows.push(entry);
        Ok(Some(id))
    }

    pub fn finish(&mut self) {
        self.names.finish();
        self.blocks.finish();
        self.rows.shrink_to_fit();
        self.stamps.dirs.shrink_to_fit();
        if self.len() >= PARALLEL_SCORE_AT && self.partial != Some("cancelled") {
            self.postings = Postings::build(self).ok();
        }
    }

    pub(crate) fn restore_postings(&mut self) {
        if self.postings.is_none() && self.len() >= PARALLEL_SCORE_AT {
            self.postings = Postings::build(self).ok();
        }
    }

    pub fn bytes(&self, allocated: bool) -> usize {
        let count = |len, capacity| if allocated { capacity } else { len };
        std::mem::size_of::<Self>()
            + self.names.bytes(allocated)
            + self
                .postings
                .as_ref()
                .map_or(0, |postings| postings.bytes(allocated))
            + self.blocks.bytes(allocated)
            + count(self.rows.len(), self.rows.capacity()) * std::mem::size_of::<Row>()
            + count(self.stamps.dirs.len(), self.stamps.dirs.capacity())
                * std::mem::size_of::<Stamp>()
    }

    fn remove_row(&mut self, at: usize) -> Result<(), Refusal> {
        let last = self.rows.len() - 1;
        let row = self.rows[at];
        let parent = row.parent();
        let last_parent = self.rows[last].parent();
        if at == last {
            self.blocks.remove_row(parent, at as u32)?;
        } else if parent == last_parent {
            self.blocks.remove_row(parent, last as u32)?;
        } else {
            self.blocks
                .swap_remove_row(parent, at as u32, last_parent, last as u32)?;
        }
        self.postings = None;
        self.retired_bytes = self
            .retired_bytes
            .saturating_add(self.names.get(row.name).len() + std::mem::size_of::<Row>());
        self.rows.swap_remove(at);
        Ok(())
    }

    fn drop_block(&mut self, parent: u32) -> Result<(), Refusal> {
        let mut dirs = Vec::new();
        dirs.try_reserve(1).map_err(|_| "allocation")?;
        dirs.push(parent);
        let mut i = 0;
        while i < dirs.len() {
            let dir = dirs[i];
            i += 1;
            self.blocks.try_extend_children(dir, &mut dirs)?;
        }
        for dir in dirs {
            self.stamps
                .set((dir != EMPTY).then_some(dir), Stamp::default());
            while let Some(row) = self.blocks.first_row(dir) {
                self.remove_row(row as usize)?;
            }
        }
        Ok(())
    }

    fn needs_reclaim(&self) -> bool {
        self.retired_bytes >= RECLAIM_MIN_BYTES.max(self.bytes(false) / RECLAIM_DIVISOR)
    }

    fn reclaim(&mut self) {
        if !self.needs_reclaim() {
            return;
        }
        match self.compact() {
            Ok(mut next) => {
                next.carry_stamps(self);
                next.finish();
                next.partial = self.partial;
                next.epoch = self.epoch.wrapping_add(1);
                *self = next;
            }
            Err(reason) => self.mark_partial(reason),
        }
    }

    fn compact(&self) -> Result<Index, Refusal> {
        let old_blocks = self.blocks.len();
        let old_names = self.names.len();
        let mut live_blocks = Vec::new();
        live_blocks
            .try_reserve_exact(old_blocks)
            .map_err(|_| "allocation")?;
        live_blocks.resize(old_blocks, 0u8);
        for row in &self.rows {
            let mut parent = row.parent();
            while parent != EMPTY && live_blocks[parent as usize] == 0 {
                live_blocks[parent as usize] = 1;
                parent = self
                    .blocks
                    .identity(parent)
                    .map_or(EMPTY, |(above, _)| above);
            }
        }
        let mut block_map = Vec::new();
        block_map
            .try_reserve_exact(old_blocks)
            .map_err(|_| "allocation")?;
        block_map.resize(old_blocks, EMPTY);
        let mut block_count = 0u32;
        for (old, live) in live_blocks.iter().enumerate() {
            if *live == 0 {
                continue;
            }
            if block_count == EMPTY {
                return Err("capacity");
            }
            block_map[old] = block_count;
            block_count += 1;
        }
        let mut live_names = Vec::new();
        live_names
            .try_reserve_exact(old_names)
            .map_err(|_| "allocation")?;
        live_names.resize(old_names, 0u8);
        for row in &self.rows {
            live_names[row.name as usize] = 1;
        }
        for (old, live) in live_blocks.iter().enumerate() {
            if *live == 0 {
                continue;
            }
            let (_, name) = self.blocks.identity(old as u32).ok_or("capacity")?;
            live_names[name as usize] = 1;
        }
        let mut name_map = Vec::new();
        name_map
            .try_reserve_exact(old_names)
            .map_err(|_| "allocation")?;
        name_map.resize(old_names, EMPTY);
        let mut name_count = 0u32;
        for (old, live) in live_names.iter().enumerate() {
            if *live == 0 {
                continue;
            }
            if name_count == EMPTY {
                return Err("capacity");
            }
            name_map[old] = name_count;
            name_count += 1;
        }
        let names = self.names.compact(&name_map, name_count as usize)?;
        let mut blocks = self
            .blocks
            .compact(block_count as usize, &block_map, &name_map)?;
        let mut rows = Vec::new();
        rows.try_reserve_exact(self.rows.len())
            .map_err(|_| "allocation")?;
        for row in &self.rows {
            let parent = row.parent();
            let parent = if parent == EMPTY {
                EMPTY
            } else {
                block_map[parent as usize]
            };
            rows.push(Row::new(name_map[row.name as usize], parent, row.flags())?);
        }
        for (id, row) in rows.iter().enumerate() {
            let id = u32::try_from(id).map_err(|_| "capacity")?;
            blocks.add_row(row.parent(), id)?;
        }
        Ok(Index::from_parts(names, blocks, rows))
    }

    fn directory_rows(&self) -> impl Iterator<Item = (usize, Option<u32>)> + '_ {
        let blocks: HashMap<(u32, u32), u32> = (0..self.blocks.len() as u32)
            .map(|dir| {
                let (name, parent) = self.blocks.record(dir);
                ((parent, name), dir)
            })
            .collect();
        self.rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.flags().is_dir())
            .map(move |(at, row)| (at, blocks.get(&(row.parent(), row.name)).copied()))
    }

    pub(crate) fn indexed_dirs(&self) -> Vec<IndexedDir> {
        let mut siblings = Siblings::default();
        let root = IndexedDir {
            rel: Vec::new(),
            stamp: self.stamps.root,
            filled: false,
        };
        std::iter::once(root)
            .chain(self.directory_rows().map(|(row, dir)| IndexedDir {
                rel: self.sibling_raw(row, &mut siblings).to_vec(),
                stamp: dir.map_or_else(Stamp::default, |dir| self.stamps.get(Some(dir))),
                filled: dir.is_some_and(|dir| self.blocks.first_row(dir).is_some()),
            }))
            .collect()
    }

    fn carry_stamps(&mut self, old: &Index) {
        self.stamps.scanned_at = old.stamps.scanned_at;
        self.stamps.root = old.stamps.root;
        for (row, dir) in old.directory_rows() {
            let Some(dir) = dir else {
                continue;
            };
            if let Ok(next) = self.parent(&old.raw(row)) {
                self.stamps.set(Some(next), old.stamps.get(Some(dir)));
            }
        }
    }

    pub(crate) fn revalidate(&mut self, rel: &Path, ctx: &PatchContext<'_>) -> bool {
        let skipped = !rel.as_os_str().is_empty() && ctx.mounts.skip_subdir(&ctx.root.join(rel));
        if !skipped {
            match self.patch_dir(rel, ctx) {
                Patch::Changed => return true,
                Patch::Skipped | Patch::Unchanged => return false,
                Patch::Unreadable => {}
            }
        }
        let filled = self
            .parent(rel.as_os_str().as_bytes())
            .is_ok_and(|dir| self.blocks.first_row(dir).is_some());
        filled && self.reset_tree(rel, ctx)
    }

    fn has_directory(&self, dir: u32) -> bool {
        let Some((parent, name)) = self.blocks.identity(dir) else {
            return true;
        };
        self.blocks.dir_rows(parent).any(|row| {
            let entry = self.rows[row as usize];
            entry.name == name && entry.flags().is_dir()
        })
    }

    pub(crate) fn reset_tree(&mut self, rel: &Path, ctx: &PatchContext<'_>) -> bool {
        let parent = match self.parent(rel.as_os_str().as_bytes()) {
            Ok(parent) => parent,
            Err(reason) => {
                self.mark_partial(reason);
                return false;
            }
        };
        if !self.has_directory(parent) {
            return false;
        }
        self.epoch = self.epoch.wrapping_add(1);
        if let Err(reason) = self.drop_block(parent) {
            self.mark_partial(reason);
            return true;
        }
        let full = ctx.root.join(rel);
        if !rel.as_os_str().is_empty() && ctx.mounts.skip_subdir(&full) {
            self.reclaim();
            return true;
        }
        if full.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
            let parent_ignore = if ctx.rules.respect_gitignore {
                ctx.root_ignore.for_parent(ctx.root, rel)
            } else {
                IgnoreChain::default()
            };
            self.fill_subtrees(&[rel.as_os_str().as_bytes().to_vec()], &parent_ignore, ctx);
        }
        self.reclaim();
        true
    }

    pub(crate) fn patch_dir(&mut self, rel: &Path, ctx: &PatchContext<'_>) -> Patch {
        let parent = match self.parent(rel.as_os_str().as_bytes()) {
            Ok(parent) => parent,
            Err(reason) => {
                self.mark_partial(reason);
                return Patch::Skipped;
            }
        };
        if !self.has_directory(parent) {
            return Patch::Skipped;
        }
        let full = ctx.root.join(rel);
        if !rel.as_os_str().is_empty() && ctx.mounts.skip_subdir(&full) {
            return Patch::Skipped;
        }
        if let Some(watch) = ctx.watch
            && ctx.mounts.can_watch_dir(&full)
        {
            let _ = watch.arm(rel);
        }
        let listing = match read_dir_local(
            &full,
            rel.as_os_str().is_empty(),
            ctx.rules.respect_gitignore,
        ) {
            Ok(read) => Some(read),
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
                ) =>
            {
                None
            }
            Err(_) => {
                self.mark_partial("unreadable");
                return Patch::Unreadable;
            }
        };
        if let Some(reason) = listing.as_ref().and_then(|l| l.partial) {
            self.mark_partial(reason);
            return Patch::Skipped;
        }
        let epoch_before = self.epoch;
        let partial_before = self.partial;
        self.epoch = self.epoch.wrapping_add(1);
        let rows_before = self.len();
        let Some(listing) = listing else {
            if let Err(reason) = self.drop_block(parent) {
                self.mark_partial(reason);
                return Patch::Changed;
            }
            if let Some((container, name)) = self.blocks.identity(parent) {
                let found = self
                    .blocks
                    .dir_rows(container)
                    .find(|&row| self.rows[row as usize].name == name);
                if let Some(row) = found
                    && let Err(reason) = self.remove_row(row as usize)
                {
                    self.mark_partial(reason);
                    return Patch::Changed;
                }
            }
            if self.len() == rows_before && !self.needs_reclaim() && self.partial == partial_before
            {
                self.epoch = epoch_before;
                return Patch::Unchanged;
            }
            self.reclaim();
            return Patch::Changed;
        };

        let dir_ignore = if ctx.rules.respect_gitignore {
            ctx.root_ignore.for_parent(ctx.root, rel).enter_dir(
                &full,
                listing.has_gitignore,
                listing.has_git_dir,
            )
        } else {
            IgnoreChain::default()
        };
        let mut wanted = HashMap::new();
        for (name, flags) in listing.visible_entries(ctx.show_hidden) {
            if !allowed_entry(&full, name, flags.is_dir(), ctx.rules, &dir_ignore) {
                continue;
            }
            match self.names.intern(name.as_bytes()) {
                Ok(id) => {
                    wanted.insert(id, flags);
                }
                Err(reason) => {
                    self.mark_partial(reason);
                    return Patch::Skipped;
                }
            }
        }
        self.stamps
            .set((parent != EMPTY).then_some(parent), listing.stamp);
        let mut removed_trees = Vec::new();
        for row in self.blocks.dir_rows(parent) {
            let entry = self.rows[row as usize];
            if entry.flags().is_dir()
                && !wanted.get(&entry.name).is_some_and(|flags| flags.is_dir())
            {
                removed_trees.push(entry.name);
            }
        }
        let mut mutated = !removed_trees.is_empty();
        for name in removed_trees {
            if let Some(watch) = ctx.watch {
                watch.forget(&rel.join(OsStr::from_bytes(self.names.get(name))));
            }
            let dir = match self.blocks.directory(&self.names, parent, name) {
                Ok(dir) => dir,
                Err(reason) => {
                    self.mark_partial(reason);
                    return Patch::Changed;
                }
            };
            if let Err(reason) = self.drop_block(dir) {
                self.mark_partial(reason);
                return Patch::Changed;
            }
        }
        let spans = match self.blocks.dir_spans_desc(parent) {
            Ok(spans) => spans,
            Err(reason) => {
                self.mark_partial(reason);
                return Patch::Changed;
            }
        };
        for (start, end) in spans {
            for row in (start..end).rev() {
                let entry = self.rows[row as usize];
                let name = entry.name;
                if let Some(&flags) = wanted
                    .get(&name)
                    .filter(|flags| flags.is_dir() == entry.flags().is_dir())
                {
                    if entry.flags() != flags {
                        self.set_flags(row as usize, flags);
                        mutated = true;
                    }
                    wanted.remove(&name);
                } else {
                    if let Err(reason) = self.remove_row(row as usize) {
                        self.mark_partial(reason);
                        return Patch::Changed;
                    }
                    mutated = true;
                }
            }
        }
        mutated |= !wanted.is_empty();
        let mut added_dirs = Vec::new();
        for (name, flags) in wanted {
            let bytes = self.names.get(name).to_vec();
            if let Err(reason) = self.push_name(parent, &bytes, flags) {
                self.mark_partial(reason);
                break;
            }
            if flags.is_dir() {
                added_dirs.push(
                    rel.join(OsStr::from_bytes(&bytes))
                        .as_os_str()
                        .as_bytes()
                        .to_vec(),
                );
            }
        }
        if !mutated && !self.needs_reclaim() && self.partial == partial_before {
            self.epoch = epoch_before;
            return Patch::Unchanged;
        }
        self.fill_subtrees(&added_dirs, &dir_ignore, ctx);
        self.reclaim();
        Patch::Changed
    }

    fn fill_subtrees(
        &mut self,
        added: &[Vec<u8>],
        parent_ignore: &IgnoreChain,
        ctx: &PatchContext<'_>,
    ) {
        let mut pending: Vec<(Vec<u8>, IgnoreChain)> = added
            .iter()
            .map(|raw| (raw.clone(), parent_ignore.clone()))
            .collect();
        while let Some((raw, parent)) = pending.pop() {
            if self.storage_refused() {
                return;
            }
            let rel = Path::new(OsStr::from_bytes(&raw));
            let full = ctx.root.join(rel);
            if !rel.as_os_str().is_empty() && ctx.mounts.skip_subdir(&full) {
                continue;
            }
            if let Some(watch) = ctx.watch
                && ctx.mounts.can_watch_dir(&full)
            {
                let _ = watch.arm(rel);
            }
            let entries = match read_dir_local(
                &full,
                rel.as_os_str().is_empty(),
                ctx.rules.respect_gitignore,
            ) {
                Ok(read) => read,
                Err(error)
                    if !rel.as_os_str().is_empty()
                        && matches!(
                            error.raw_os_error(),
                            Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
                        ) =>
                {
                    continue;
                }
                Err(_) => {
                    self.mark_partial("unreadable");
                    continue;
                }
            };
            if let Some(reason) = entries.partial {
                self.mark_partial(reason);
            }
            let dir_ignore = if ctx.rules.respect_gitignore {
                parent.enter_dir(&full, entries.has_gitignore, entries.has_git_dir)
            } else {
                IgnoreChain::default()
            };
            if !self.push_directory_read(
                ctx.root,
                rel,
                &entries,
                ctx.show_hidden,
                ctx.rules,
                &dir_ignore,
            ) {
                return;
            }
            if entries.partial.is_none()
                && let Ok(dir) = self.parent(&raw)
            {
                self.stamps
                    .set((dir != EMPTY).then_some(dir), entries.stamp);
            }
            for (name, flags) in entries.visible_entries(ctx.show_hidden) {
                if flags.is_dir() && allowed_entry(&full, name, true, ctx.rules, &dir_ignore) {
                    pending.push((
                        rel.join(name).as_os_str().as_bytes().to_vec(),
                        dir_ignore.clone(),
                    ));
                }
            }
        }
    }
}

fn allowed_entry(
    dir: &Path,
    name: &OsStr,
    is_dir: bool,
    rules: &CompiledRules,
    ignore: &IgnoreChain,
) -> bool {
    if rules.is_excluded_name(name.as_bytes(), is_dir) {
        return false;
    }
    if rules.has_path_excludes() || !ignore.is_empty() {
        let path = dir.join(name);
        if rules.has_path_excludes() && rules.is_excluded_path(&path) {
            return false;
        }
        if !ignore.is_empty() && ignore.is_ignored(&path, is_dir) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::super::session::SearchSession;
    use super::super::snapshot::{load_snapshot, save_snapshot};
    use super::*;

    fn sample_paths() -> Vec<(Vec<u8>, RowFlags)> {
        let mut paths = Vec::new();
        let live: &[(&[u8], bool, bool)] = &[
            (b"root.txt", false, false),
            (b"a", true, false),
            (b"a/one.txt", false, false),
            (b"a/two.rs", false, true),
            (b"a/b", true, false),
            (b"a/b/file.rs", false, false),
            (b"a/b/test_file.txt", false, false),
            (b"a/b/caf\xc3\xa9.md", false, false),
            (b"caf\xc3\xa9", true, false),
            (b"caf\xc3\xa9/dup.rs", false, true),
            (b"caf\xc3\xa9/sub/deep.txt", false, false),
            (b"src", true, false),
            (b"src/core", true, false),
            (b"src/core/main.rs", false, false),
            (b"src/lib/mod.rs", false, false),
            (b"src/lib/other.rs", false, true),
            (b"test/deep/file.md", false, false),
            (b"bad/\xff/leaf.rs", false, false),
            (b"bad/\xff/test.rs", false, false),
        ];
        for &(path, is_dir, hidden) in live {
            paths.push((path.to_vec(), RowFlags::new(is_dir, hidden, false)));
        }
        paths
    }

    #[test]
    fn reclaim_matches_pre_compaction_paths_and_queries() {
        let mut index = Index::new();
        let paths = sample_paths();
        for &(ref path, flags) in &paths {
            assert!(index.push_path_flags(path, flags));
        }
        for i in 0..64 {
            let dead = format!("dead/d{i}/gone_{i}.bin");
            assert!(index.push_path(dead.as_bytes(), false));
        }
        index.finish();
        let dead_start = paths.len();
        while index.len() > dead_start {
            index.remove_row(index.len() - 1).unwrap();
        }
        let mut row = index.len();
        while row > 0 {
            row -= 1;
            if row % 7 == 0 && !index.is_dir(row) {
                index.remove_row(row).unwrap();
            }
        }
        index.finish();
        index.retired_bytes = RECLAIM_MIN_BYTES.max(index.bytes(false) / RECLAIM_DIVISOR);
        assert!(index.needs_reclaim());
        let old_names = index.names.len();
        let old_blocks = index.blocks.len();
        let old_bytes = index.bytes(false);
        let pre_rows: Vec<_> = (0..index.len())
            .map(|row| (index.raw(row), index.row_flags(row), index.path_len(row)))
            .collect();
        let root = Path::new("/root/tally");
        let temp = tempfile::tempdir().unwrap();
        let snapshot = temp.path().join("pre.bin");
        save_snapshot(&snapshot, root, false, 7, &index).unwrap();
        let pre_index = load_snapshot(&snapshot, root, false, 7).unwrap();
        index.reclaim();
        assert_eq!(index.len(), pre_rows.len());
        for (row, (raw, flags, len)) in pre_rows.iter().enumerate() {
            assert_eq!(index.raw(row), *raw);
            assert_eq!(index.row_flags(row).0, flags.0);
            assert_eq!(index.path_len(row), *len);
        }
        assert!(index.names.len() < old_names);
        assert!(index.blocks.len() < old_blocks);
        assert!(index.bytes(false) < old_bytes);
        assert_eq!(index.retired_bytes, 0);
        let queries = [
            "file",
            "test",
            "dir:",
            "!test",
            "!a/b",
            "ext:rs",
            "café",
            "café/sub",
            "file: !test !rs",
            "no-such-file",
        ];
        let mut pre_session = SearchSession::from_index(root.to_path_buf(), false, pre_index);
        let mut post_session = SearchSession::from_index(root.to_path_buf(), false, index);
        for query in queries {
            let before = pre_session.query(query, 1000, root, None);
            let after = post_session.query(query, 1000, root, None);
            assert_eq!(after.total, before.total, "query={query}");
            assert_eq!(after.indexed, before.indexed, "query={query}");
            let before: Vec<_> = before
                .hits
                .into_iter()
                .map(|hit| (hit.rel_path, hit.is_dir, hit.rule_hidden, hit.score))
                .collect();
            let after: Vec<_> = after
                .hits
                .into_iter()
                .map(|hit| (hit.rel_path, hit.is_dir, hit.rule_hidden, hit.score))
                .collect();
            assert_eq!(after, before, "query={query}");
        }
    }
}
