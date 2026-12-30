use std::collections::HashMap;
use std::hash::BuildHasher;

use super::bits;
use super::names::{EMPTY, Names, Refusal, Seeded, lookup_len, slot, table};

pub(crate) const MAX_DIR_ID: u32 = (1 << 29) - 2;

struct Directory {
    name: u32,
    parent: u32,
    text_len: u32,
    start: u32,
    end: u32,
    child: u32,
    sibling: u32,
}

const _: () = assert!(std::mem::size_of::<Directory>() == 28);

type Spans = HashMap<u32, Vec<(u32, u32)>, Seeded>;

pub(crate) struct Blocks {
    dirs: Vec<Directory>,
    bits: Vec<u64>,
    lookup: Vec<u32>,
    hash: Seeded,
    root: (u32, u32),
    extra: Spans,
    child: u32,
}

impl Blocks {
    pub(crate) fn new() -> Self {
        Self {
            dirs: Vec::new(),
            bits: Vec::new(),
            lookup: Vec::new(),
            hash: Seeded::default(),
            root: (0, 0),
            extra: HashMap::default(),
            child: EMPTY,
        }
    }

    fn rebuild_lookup(&mut self, count: usize) -> Result<(), Refusal> {
        let mut lookup = table(lookup_len(count)?)?;
        for (id, dir) in self.dirs.iter().enumerate() {
            let at = slot(&lookup, self.hash.hash_one((dir.parent, dir.name)), |_| {
                false
            });
            lookup[at] = id as u32;
        }
        self.lookup = lookup;
        Ok(())
    }

    pub(crate) fn hasher(&self) -> Seeded {
        self.hash.clone()
    }

    pub(crate) fn directory(
        &mut self,
        names: &Names,
        parent: u32,
        name: u32,
    ) -> Result<u32, Refusal> {
        let hash = self.hash.hash_one((parent, name));
        self.directory_hashed(names, parent, name, hash)
    }

    pub(crate) fn directory_hashed(
        &mut self,
        names: &Names,
        parent: u32,
        name: u32,
        hash: u64,
    ) -> Result<u32, Refusal> {
        debug_assert_eq!(hash, self.hash.hash_one((parent, name)));
        if self.lookup.is_empty() && !self.dirs.is_empty() {
            self.rebuild_lookup(self.dirs.len() + 1)?;
        }
        let mut at = if !self.lookup.is_empty() {
            let at = slot(&self.lookup, hash, |id| {
                let dir = &self.dirs[id as usize];
                (dir.parent, dir.name) == (parent, name)
            });
            if self.lookup[at] != EMPTY {
                return Ok(self.lookup[at]);
            }
            Some(at)
        } else {
            None
        };
        let id = u32::try_from(self.dirs.len())
            .ok()
            .filter(|&id| id <= MAX_DIR_ID)
            .ok_or("capacity")?;
        let name_bits = names.bits(name as usize);
        let name_display_len = if name_bits & bits::UNKNOWN == 0 {
            names.byte_len(name)
        } else {
            display_len(names.get(name))
        };
        let text_len = self
            .text_len(parent)
            .checked_add(u32::from(parent != EMPTY))
            .and_then(|len| len.checked_add(name_display_len as u32))
            .ok_or("capacity")?;
        if (self.dirs.len() + 1) * 4 > self.lookup.len() * 3 {
            self.rebuild_lookup(self.dirs.len() + 1)?;
            at = None;
        }
        self.dirs.try_reserve(1).map_err(|_| "allocation")?;
        self.bits.try_reserve(1).map_err(|_| "allocation")?;
        let at = at.unwrap_or_else(|| slot(&self.lookup, hash, |_| false));
        let sibling = if parent == EMPTY {
            self.child
        } else {
            self.dirs[parent as usize].child
        };
        let dir_bits = name_bits | bits::mask(b"/") | self.bits(parent);
        self.dirs.push(Directory {
            name,
            parent,
            text_len,
            start: 0,
            end: 0,
            child: EMPTY,
            sibling,
        });
        self.bits.push(dir_bits);
        if parent == EMPTY {
            self.child = id;
        } else {
            self.dirs[parent as usize].child = id;
        }
        self.lookup[at] = id;
        Ok(id)
    }

    pub(crate) fn compact(
        &self,
        count: usize,
        block_map: &[u32],
        name_map: &[u32],
    ) -> Result<Self, Refusal> {
        let mut dirs = Vec::new();
        dirs.try_reserve_exact(count).map_err(|_| "allocation")?;
        let mut bits = Vec::new();
        bits.try_reserve_exact(count).map_err(|_| "allocation")?;
        for (old, dir) in self.dirs.iter().enumerate() {
            if block_map[old] == EMPTY {
                continue;
            }
            let parent = if dir.parent == EMPTY {
                EMPTY
            } else {
                block_map[dir.parent as usize]
            };
            dirs.push(Directory {
                name: name_map[dir.name as usize],
                parent,
                text_len: dir.text_len,
                start: 0,
                end: 0,
                child: EMPTY,
                sibling: EMPTY,
            });
            bits.push(self.bits[old]);
        }
        let mut root_child = EMPTY;
        for id in 0..dirs.len() {
            let id = id as u32;
            let parent = dirs[id as usize].parent;
            if parent == EMPTY {
                dirs[id as usize].sibling = root_child;
                root_child = id;
            } else {
                let sibling = dirs[parent as usize].child;
                dirs[id as usize].sibling = sibling;
                dirs[parent as usize].child = id;
            }
        }
        Ok(Self {
            dirs,
            bits,
            lookup: Vec::new(),
            hash: Seeded::default(),
            root: (0, 0),
            extra: HashMap::default(),
            child: root_child,
        })
    }

    pub(crate) fn finish(&mut self) {
        self.lookup = Vec::new();
        self.dirs.shrink_to_fit();
        self.bits.shrink_to_fit();
        self.extra.shrink_to_fit();
    }

    pub(crate) fn text_len(&self, dir: u32) -> u32 {
        if dir == EMPTY {
            0
        } else {
            self.dirs[dir as usize].text_len
        }
    }

    pub(crate) fn bits(&self, dir: u32) -> u64 {
        if dir == EMPTY {
            0
        } else {
            self.bits[dir as usize]
        }
    }

    pub(crate) fn identity(&self, dir: u32) -> Option<(u32, u32)> {
        if dir == EMPTY {
            return None;
        }
        let dir = &self.dirs[dir as usize];
        Some((dir.parent, dir.name))
    }

    pub(crate) fn try_extend_children(&self, dir: u32, out: &mut Vec<u32>) -> Result<(), Refusal> {
        let head = if dir == EMPTY {
            self.child
        } else {
            self.dirs[dir as usize].child
        };
        let mut count = 0usize;
        let mut child = head;
        while child != EMPTY {
            count += 1;
            child = self.dirs[child as usize].sibling;
        }
        if count == 0 {
            return Ok(());
        }
        out.try_reserve(count).map_err(|_| "allocation")?;
        let mut child = head;
        while child != EMPTY {
            out.push(child);
            child = self.dirs[child as usize].sibling;
        }
        Ok(())
    }

    pub(crate) fn ancestors(&self, mut dir: u32, into: &mut Vec<u32>) {
        into.clear();
        while dir != EMPTY {
            let record = &self.dirs[dir as usize];
            into.push(record.name);
            dir = record.parent;
        }
    }

    pub(crate) fn raw_dirs(&self) -> impl Iterator<Item = [u32; 7]> + '_ {
        self.dirs.iter().map(|d| {
            [
                d.name, d.parent, d.text_len, d.start, d.end, d.child, d.sibling,
            ]
        })
    }

    pub(crate) fn raw_bits(&self) -> &[u64] {
        &self.bits
    }

    pub(crate) fn raw_root(&self) -> (u32, u32, u32) {
        (self.root.0, self.root.1, self.child)
    }

    pub(crate) fn extra_spans(&self) -> impl ExactSizeIterator<Item = (u32, &[(u32, u32)])> {
        self.extra
            .iter()
            .map(|(&dir, spans)| (dir, spans.as_slice()))
    }

    pub(crate) fn restore_extra_spans(&mut self, dir: u32, spans: Vec<(u32, u32)>) {
        self.extra.insert(dir, spans);
    }

    pub(crate) fn from_snapshot(
        raw_dirs: Vec<[u32; 7]>,
        bits: Vec<u64>,
        root: (u32, u32),
        child: u32,
    ) -> Option<Self> {
        if raw_dirs.len() != bits.len() {
            return None;
        }
        let dirs = raw_dirs
            .into_iter()
            .map(|r| Directory {
                name: r[0],
                parent: r[1],
                text_len: r[2],
                start: r[3],
                end: r[4],
                child: r[5],
                sibling: r[6],
            })
            .collect();
        Some(Self {
            dirs,
            bits,
            lookup: Vec::new(),
            hash: Seeded::default(),
            root,
            extra: HashMap::default(),
            child,
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.dirs.len()
    }

    pub(crate) fn record(&self, dir: u32) -> (u32, u32) {
        let dir = &self.dirs[dir as usize];
        (dir.name, dir.parent)
    }

    pub(crate) fn bytes(&self, allocated: bool) -> usize {
        let count = |len, capacity| if allocated { capacity } else { len };
        let extra = self
            .extra
            .values()
            .map(|spans| count(spans.len(), spans.capacity()) * std::mem::size_of::<(u32, u32)>())
            .sum::<usize>()
            + count(self.extra.len(), self.extra.capacity())
                * std::mem::size_of::<(u32, Vec<(u32, u32)>)>();
        count(self.dirs.len(), self.dirs.capacity()) * std::mem::size_of::<Directory>()
            + count(self.bits.len(), self.bits.capacity()) * std::mem::size_of::<u64>()
            + self.lookup.capacity() * std::mem::size_of::<u32>()
            + extra
    }

    fn span(&self, dir: u32) -> (u32, u32) {
        if dir == EMPTY {
            self.root
        } else {
            let dir = &self.dirs[dir as usize];
            (dir.start, dir.end)
        }
    }

    fn set_span(&mut self, dir: u32, span: (u32, u32)) {
        if dir == EMPTY {
            self.root = span;
        } else {
            let dir = &mut self.dirs[dir as usize];
            (dir.start, dir.end) = span;
        }
    }

    fn take_extra(&mut self, dir: u32, prune_empty: bool) -> (u32, u32) {
        let Some(spans) = self.extra.get_mut(&dir) else {
            return (0, 0);
        };
        let next = spans.pop().unwrap_or((0, 0));
        if prune_empty && spans.is_empty() {
            self.extra.remove(&dir);
        }
        next
    }

    fn reserve_extra_vec(
        &mut self,
        dir: u32,
        cap: usize,
    ) -> Result<Option<Vec<(u32, u32)>>, Refusal> {
        if let Some(spans) = self.extra.get_mut(&dir) {
            spans.try_reserve(cap).map_err(|_| "allocation")?;
            return Ok(None);
        }
        let mut spans = Vec::new();
        spans.try_reserve(cap).map_err(|_| "allocation")?;
        Ok(Some(spans))
    }

    fn push_extra_reserved(
        &mut self,
        dir: u32,
        span: (u32, u32),
        spare: &mut Option<Vec<(u32, u32)>>,
    ) {
        if let Some(spans) = self.extra.get_mut(&dir) {
            spans.push(span);
        } else if let Some(mut spans) = spare.take() {
            spans.push(span);
            self.extra.insert(dir, spans);
        }
    }

    fn add_row_in_place(&mut self, dir: u32, row: u32) -> bool {
        let (start, end) = self.span(dir);
        if start == end {
            self.set_span(dir, (row, row + 1));
            return true;
        }
        if row == end {
            self.set_span(dir, (start, end + 1));
            return true;
        }
        if row + 1 == start {
            self.set_span(dir, (row, end));
            return true;
        }
        if let Some(spans) = self.extra.get_mut(&dir)
            && let Some((ls, le)) = spans.last_mut()
        {
            if row == *le {
                *le += 1;
                return true;
            }
            if row + 1 == *ls {
                *ls = row;
                return true;
            }
        }
        false
    }

    fn add_row_reserved(&mut self, dir: u32, row: u32, spare: &mut Option<Vec<(u32, u32)>>) {
        if self.add_row_in_place(dir, row) {
            return;
        }
        self.push_extra_reserved(dir, (row, row + 1), spare);
    }

    pub(crate) fn add_row(&mut self, dir: u32, row: u32) -> Result<(), Refusal> {
        if self.add_row_in_place(dir, row) {
            return Ok(());
        }
        if !self.extra.contains_key(&dir) {
            self.extra.try_reserve(1).map_err(|_| "allocation")?;
        }
        let mut spare = self.reserve_extra_vec(dir, 1)?;
        self.push_extra_reserved(dir, (row, row + 1), &mut spare);
        Ok(())
    }

    pub(crate) fn add_row_range(&mut self, dir: u32, start: u32, end: u32) -> Result<(), Refusal> {
        if start >= end {
            return Ok(());
        }
        let (cur_start, cur_end) = self.span(dir);
        if cur_start == cur_end {
            self.set_span(dir, (start, end));
            return Ok(());
        }
        if start == cur_end {
            self.set_span(dir, (cur_start, end));
            return Ok(());
        }
        if end == cur_start {
            self.set_span(dir, (start, cur_end));
            return Ok(());
        }
        if let Some(spans) = self.extra.get_mut(&dir)
            && let Some((ls, le)) = spans.last_mut()
        {
            if start == *le {
                *le = end;
                return Ok(());
            }
            if end == *ls {
                *ls = start;
                return Ok(());
            }
        }
        if !self.extra.contains_key(&dir) {
            self.extra.try_reserve(1).map_err(|_| "allocation")?;
        }
        let mut spare = self.reserve_extra_vec(dir, 1)?;
        self.push_extra_reserved(dir, (start, end), &mut spare);
        Ok(())
    }

    fn span_splits(&self, dir: u32, row: u32) -> bool {
        let (start, end) = self.span(dir);
        if start <= row && row < end {
            return start < row && row + 1 < end;
        }
        self.extra
            .get(&dir)
            .is_some_and(|spans| spans.iter().any(|&(s, e)| s < row && row + 1 < e))
    }

    fn move_needs_extra(&self, dir: u32, from: u32, to: u32) -> bool {
        let (start, end) = self.span(dir);
        if start == from && from + 1 == end {
            false
        } else if from + 1 == end {
            to + 1 != start
        } else if from == start {
            to != end
        } else {
            true
        }
    }

    fn remove_row_inner(
        &mut self,
        dir: u32,
        row: u32,
        prune_empty: bool,
        spare: &mut Option<Vec<(u32, u32)>>,
    ) {
        let (start, end) = self.span(dir);
        if start <= row && row < end {
            if row + 1 == end {
                let next = if start == row {
                    self.take_extra(dir, prune_empty)
                } else {
                    (start, row)
                };
                self.set_span(dir, next);
            } else if row == start {
                self.set_span(dir, (start + 1, end));
            } else {
                self.set_span(dir, (start, row));
                self.push_extra_reserved(dir, (row + 1, end), spare);
            }
            return;
        }
        let Some(spans) = self.extra.get_mut(&dir) else {
            return;
        };
        let Some(at) = spans.iter().position(|&(s, e)| s <= row && row < e) else {
            return;
        };
        let (s, e) = spans[at];
        if s == row && row + 1 == e {
            spans.swap_remove(at);
            if prune_empty && spans.is_empty() {
                self.extra.remove(&dir);
            }
        } else if row + 1 == e {
            spans[at] = (s, row);
        } else if row == s {
            spans[at] = (row + 1, e);
        } else {
            spans[at] = (s, row);
            spans.push((row + 1, e));
        }
    }

    pub(crate) fn remove_row(&mut self, dir: u32, row: u32) -> Result<(), Refusal> {
        let mut spare = if self.span_splits(dir, row) {
            if !self.extra.contains_key(&dir) {
                self.extra.try_reserve(1).map_err(|_| "allocation")?;
            }
            self.reserve_extra_vec(dir, 1)?
        } else {
            None
        };
        self.remove_row_inner(dir, row, true, &mut spare);
        Ok(())
    }

    pub(crate) fn swap_remove_row(
        &mut self,
        parent: u32,
        at: u32,
        last_parent: u32,
        last: u32,
    ) -> Result<(), Refusal> {
        debug_assert_ne!(parent, last_parent);
        let parent_splits = self.span_splits(parent, at);
        let last_extra =
            self.extra.contains_key(&last_parent) || self.move_needs_extra(last_parent, last, at);
        let new_keys = usize::from(parent_splits && !self.extra.contains_key(&parent))
            + usize::from(last_extra && !self.extra.contains_key(&last_parent));
        if new_keys > 0 {
            self.extra.try_reserve(new_keys).map_err(|_| "allocation")?;
        }
        let mut spare_parent = if parent_splits {
            self.reserve_extra_vec(parent, 1)?
        } else {
            None
        };
        let mut spare_last = if last_extra {
            self.reserve_extra_vec(last_parent, 2)?
        } else {
            None
        };
        self.remove_row_inner(parent, at, true, &mut spare_parent);
        self.remove_row_inner(last_parent, last, false, &mut spare_last);
        self.add_row_reserved(last_parent, at, &mut spare_last);
        if self.extra.get(&last_parent).is_some_and(Vec::is_empty) {
            self.extra.remove(&last_parent);
        }
        Ok(())
    }

    pub(crate) fn first_row(&self, dir: u32) -> Option<u32> {
        let (start, end) = self.span(dir);
        (start < end).then_some(start)
    }

    pub(crate) fn dir_rows(&self, dir: u32) -> impl Iterator<Item = u32> + '_ {
        let (start, end) = self.span(dir);
        let extra = self.extra.get(&dir).map_or(&[][..], Vec::as_slice);
        (start..end).chain(extra.iter().flat_map(|&(s, e)| s..e))
    }

    pub(crate) fn dir_spans_desc(&self, dir: u32) -> Result<Vec<(u32, u32)>, Refusal> {
        let (start, end) = self.span(dir);
        if start == end {
            return Ok(Vec::new());
        }
        let extra = self.extra.get(&dir).map_or(&[][..], Vec::as_slice);
        let mut spans = Vec::new();
        spans
            .try_reserve(1 + extra.len())
            .map_err(|_| "allocation")?;
        spans.push((start, end));
        spans.extend_from_slice(extra);
        spans.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
        Ok(spans)
    }
}

pub(crate) fn display_len(mut bytes: &[u8]) -> usize {
    let mut len = 0;
    loop {
        match std::str::from_utf8(bytes) {
            Ok(valid) => return len + valid.len(),
            Err(error) => {
                len += error.valid_up_to() + char::REPLACEMENT_CHARACTER.len_utf8();
                let Some(invalid) = error.error_len() else {
                    return len;
                };
                bytes = &bytes[error.valid_up_to() + invalid..];
            }
        }
    }
}
