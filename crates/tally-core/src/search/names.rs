use std::hash::BuildHasher;

use super::bits;
use super::name_bits::{Filter, NameBits};

pub(crate) type Seeded = foldhash::quality::RandomState;

pub(crate) const SLAB: usize = 64 * 1024;
pub(crate) const GROUP_NAMES: usize = u64::BITS as usize;
pub(crate) const EMPTY: u32 = u32::MAX;
pub(crate) type Refusal = &'static str;

const BATCH_CHUNK: usize = 64;

#[derive(Clone, Copy)]
pub(crate) struct PreparedName {
    pub(crate) off: u32,
    pub(crate) len: u32,
    pub(crate) hash: u64,
    pub(crate) bits: u64,
}

#[derive(Clone, Copy)]
struct Name {
    off: u32,
    len: u32,
    bits: u64,
}

pub(crate) struct Names {
    slabs: Vec<Vec<u8>>,
    refs: Vec<Name>,
    lookup: Vec<u32>,
    hash: Seeded,
    columns: NameBits,
}

pub(crate) fn lookup_len(count: usize) -> Result<usize, Refusal> {
    let needed = count
        .checked_mul(4)
        .and_then(|n| n.checked_add(2))
        .map(|n| n / 3)
        .ok_or("capacity")?;
    needed.max(16).checked_next_power_of_two().ok_or("capacity")
}

pub(crate) fn table(len: usize) -> Result<Vec<u32>, Refusal> {
    let mut slots = Vec::new();
    slots.try_reserve_exact(len).map_err(|_| "allocation")?;
    slots.resize(len, EMPTY);
    Ok(slots)
}

pub(crate) fn slot(slots: &[u32], hash: u64, same: impl Fn(u32) -> bool) -> usize {
    let mask = slots.len() - 1;
    let mut at = hash as usize & mask;
    while slots[at] != EMPTY && !same(slots[at]) {
        at = (at + 1) & mask;
    }
    at
}

impl Names {
    pub(crate) fn new() -> Self {
        Self {
            slabs: Vec::new(),
            refs: Vec::new(),
            lookup: Vec::new(),
            hash: Seeded::default(),
            columns: NameBits::new(),
        }
    }

    pub(crate) fn hasher(&self) -> Seeded {
        self.hash.clone()
    }

    #[inline]
    fn slice(&self, name: Name) -> &[u8] {
        let off = name.off as usize;
        &self.slabs[off / SLAB][off % SLAB..off % SLAB + name.len as usize]
    }

    pub(crate) fn get(&self, id: u32) -> &[u8] {
        self.slice(self.refs[id as usize])
    }

    fn rebuild_lookup(&mut self, count: usize) -> Result<(), Refusal> {
        let mut lookup = table(lookup_len(count)?)?;
        for name in 0..self.refs.len() as u32 {
            let at = slot(&lookup, self.hash.hash_one(self.get(name)), |_| false);
            lookup[at] = name;
        }
        self.lookup = lookup;
        Ok(())
    }

    pub(crate) fn intern(&mut self, bytes: &[u8]) -> Result<u32, Refusal> {
        if bytes.len() > SLAB {
            return Err("capacity");
        }
        let hash = self.hash.hash_one(bytes);
        let bits = bits::mask(bytes);
        self.intern_prepared(bytes, hash, bits)
    }

    pub(crate) fn intern_prepared(
        &mut self,
        bytes: &[u8],
        hash: u64,
        bits: u64,
    ) -> Result<u32, Refusal> {
        debug_assert_eq!(bits, bits::mask(bytes));
        if bytes.len() > SLAB {
            return Err("capacity");
        }
        if self.lookup.is_empty() && !self.refs.is_empty() {
            self.rebuild_lookup(self.refs.len() + 1)?;
        }
        let mut at = if !self.lookup.is_empty() {
            let at = slot(&self.lookup, hash, |id| {
                let entry = self.refs[id as usize];
                entry.len as usize == bytes.len()
                    && entry.bits == bits
                    && self.slice(entry) == bytes
            });
            if self.lookup[at] != EMPTY {
                return Ok(self.lookup[at]);
            }
            Some(at)
        } else {
            None
        };
        let id = u32::try_from(self.refs.len())
            .ok()
            .filter(|&id| id != EMPTY)
            .ok_or("capacity")?;
        if (self.refs.len() + 1) * 4 > self.lookup.len() * 3 {
            self.rebuild_lookup(self.refs.len() + 1)?;
            at = None;
        }
        if (id as usize).is_multiple_of(GROUP_NAMES) {
            self.columns.reserve_groups(1)?;
        }
        self.refs.try_reserve(1).map_err(|_| "allocation")?;
        let at = at.unwrap_or_else(|| slot(&self.lookup, hash, |_| false));
        self.insert_miss(id, at, bytes, bits)?;
        Ok(id)
    }

    fn insert_miss(&mut self, id: u32, at: usize, bytes: &[u8], bits: u64) -> Result<(), Refusal> {
        if self
            .slabs
            .last()
            .is_none_or(|slab| slab.len() + bytes.len() > SLAB)
        {
            self.slabs.try_reserve(1).map_err(|_| "allocation")?;
            let mut slab = Vec::new();
            slab.try_reserve_exact(SLAB).map_err(|_| "allocation")?;
            self.slabs.push(slab);
        }
        let Some(slab) = self.slabs.last() else {
            return Err("allocation");
        };
        let off = (self.slabs.len() - 1)
            .checked_mul(SLAB)
            .and_then(|off| off.checked_add(slab.len()))
            .and_then(|off| u32::try_from(off).ok())
            .ok_or("capacity")?;
        let Some(slab) = self.slabs.last_mut() else {
            return Err("allocation");
        };
        if slab.capacity() < slab.len() + bytes.len() {
            slab.try_reserve_exact(SLAB - slab.len())
                .map_err(|_| "allocation")?;
        }
        slab.extend_from_slice(bytes);
        self.refs.push(Name {
            off,
            len: bytes.len() as u32,
            bits,
        });
        self.columns.insert(id as usize, bits);
        self.lookup[at] = id;
        Ok(())
    }

    pub(crate) fn intern_prepared_batch(
        &mut self,
        bytes_buf: &[u8],
        names: &[PreparedName],
        resolved: &mut [u32],
    ) -> Result<(), Refusal> {
        if self.lookup.is_empty() && !self.refs.is_empty() {
            self.rebuild_lookup(self.refs.len() + 1)?;
        }
        let mut offset = 0;
        while offset < names.len() {
            let end = (offset + BATCH_CHUNK).min(names.len());
            let chunk = &names[offset..end];
            let out = &mut resolved[offset..end];
            if !self.lookup.is_empty()
                && (self.refs.len() + chunk.len()) * 4 <= self.lookup.len() * 3
            {
                let mut slots = [0usize; BATCH_CHUNK];
                let mut misses = 0usize;
                for (i, name) in chunk.iter().enumerate() {
                    let bytes =
                        &bytes_buf[name.off as usize..name.off as usize + name.len as usize];
                    if bytes.len() > SLAB {
                        return Err("capacity");
                    }
                    let at = slot(&self.lookup, name.hash, |id| {
                        let entry = self.refs[id as usize];
                        entry.len == name.len
                            && entry.bits == name.bits
                            && self.slice(entry) == bytes
                    });
                    out[i] = self.lookup[at];
                    if out[i] == EMPTY {
                        slots[i] = at;
                        misses += 1;
                    }
                }
                if misses > 0 {
                    let final_len = self.refs.len().checked_add(misses).ok_or("capacity")?;
                    if final_len > EMPTY as usize {
                        return Err("capacity");
                    }
                    let cur_groups = self.refs.len().div_ceil(GROUP_NAMES);
                    let end_groups = final_len.div_ceil(GROUP_NAMES);
                    if end_groups > cur_groups {
                        self.columns.reserve_groups(end_groups - cur_groups)?;
                    }
                    self.refs.try_reserve(misses).map_err(|_| "allocation")?;
                    for (i, name) in chunk.iter().enumerate() {
                        if out[i] != EMPTY {
                            continue;
                        }
                        let bytes =
                            &bytes_buf[name.off as usize..name.off as usize + name.len as usize];
                        let at = slots[i];
                        if self.lookup[at] == EMPTY {
                            let id = self.refs.len() as u32;
                            self.insert_miss(id, at, bytes, name.bits)?;
                            out[i] = id;
                        } else {
                            out[i] = self.intern_prepared(bytes, name.hash, name.bits)?;
                        }
                    }
                }
            } else {
                for (i, name) in chunk.iter().enumerate() {
                    let bytes =
                        &bytes_buf[name.off as usize..name.off as usize + name.len as usize];
                    out[i] = self.intern_prepared(bytes, name.hash, name.bits)?;
                }
            }
            offset = end;
        }
        Ok(())
    }

    pub(crate) fn compact(&self, map: &[u32], count: usize) -> Result<Self, Refusal> {
        let mut out = Self::new();
        let groups = count.div_ceil(GROUP_NAMES);
        if groups > 0 {
            out.columns.reserve_groups(groups)?;
        }
        out.refs
            .try_reserve_exact(count)
            .map_err(|_| "allocation")?;
        for (old, name) in self.refs.iter().enumerate() {
            if map[old] == EMPTY {
                continue;
            }
            let bytes = self.slice(*name);
            if out
                .slabs
                .last()
                .is_none_or(|slab| slab.len() + bytes.len() > SLAB)
            {
                out.slabs.try_reserve(1).map_err(|_| "allocation")?;
                let mut slab = Vec::new();
                slab.try_reserve_exact(SLAB).map_err(|_| "allocation")?;
                out.slabs.push(slab);
            }
            let slab_index = out.slabs.len() - 1;
            let slab = out.slabs.last_mut().ok_or("allocation")?;
            let off = slab_index
                .checked_mul(SLAB)
                .and_then(|off| off.checked_add(slab.len()))
                .and_then(|off| u32::try_from(off).ok())
                .ok_or("capacity")?;
            slab.extend_from_slice(bytes);
            let id = out.refs.len();
            out.refs.push(Name {
                off,
                len: bytes.len() as u32,
                bits: name.bits,
            });
            out.columns.insert(id, name.bits);
        }
        Ok(out)
    }

    pub(crate) fn finish(&mut self) {
        self.lookup = Vec::new();
        self.refs.shrink_to_fit();
        self.slabs.shrink_to_fit();
        if let Some(slab) = self.slabs.last_mut() {
            slab.shrink_to_fit();
        }
        self.columns.shrink_to_fit();
    }

    pub(crate) fn bytes(&self, allocated: bool) -> usize {
        let count = |len, capacity| if allocated { capacity } else { len };
        self.slabs.iter().map(Vec::capacity).sum::<usize>()
            + count(self.slabs.len(), self.slabs.capacity()) * std::mem::size_of::<Vec<u8>>()
            + count(self.refs.len(), self.refs.capacity()) * std::mem::size_of::<Name>()
            + self.lookup.capacity() * std::mem::size_of::<u32>()
            + self.columns.bytes(allocated)
    }

    pub(crate) fn bits(&self, id: usize) -> u64 {
        self.refs[id].bits
    }

    pub(crate) fn byte_len(&self, id: u32) -> usize {
        self.refs[id as usize].len as usize
    }

    pub(crate) fn filter_unknown(
        &self,
        query: u64,
        budget: usize,
        unknown: bits::Unknown,
    ) -> Filter<'_> {
        self.columns.filter_unknown(query, budget, unknown)
    }

    pub(crate) fn slabs(&self) -> &[Vec<u8>] {
        &self.slabs
    }

    pub(crate) fn raw_refs(&self) -> impl Iterator<Item = (u32, u32, u64)> + '_ {
        self.refs.iter().map(|n| (n.off, n.len, n.bits))
    }

    pub(crate) fn from_snapshot(
        slabs: Vec<Vec<u8>>,
        count: usize,
        batches: impl Iterator<Item = Option<Vec<u8>>>,
    ) -> Option<Self> {
        let mut columns = NameBits::new();
        let groups = count.div_ceil(GROUP_NAMES);
        if groups > 0 {
            columns.reserve_groups(groups).ok()?;
        }
        let mut refs = Vec::with_capacity(count);
        for batch in batches {
            for chunk in batch?.as_chunks::<16>().0 {
                let id = refs.len();
                let off = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                let len = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
                let bits = u64::from_le_bytes([
                    chunk[8], chunk[9], chunk[10], chunk[11], chunk[12], chunk[13], chunk[14],
                    chunk[15],
                ]);
                let slab_idx = off as usize / SLAB;
                let start = off as usize % SLAB;
                let end = start.checked_add(len as usize)?;
                if slabs.get(slab_idx).is_none_or(|slab| end > slab.len()) {
                    return None;
                }
                refs.push(Name { off, len, bits });
                columns.insert(id, bits);
            }
        }
        columns.shrink_to_fit();
        Some(Self {
            slabs,
            refs,
            lookup: Vec::new(),
            hash: Seeded::default(),
            columns,
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.refs.len()
    }
}
