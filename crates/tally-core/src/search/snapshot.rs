use std::io::{BufWriter, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crc32fast::Hasher;
use ring::digest::{Context, SHA256};

use super::blocks::Blocks;
use super::index::Index;
use super::names::{Names, SLAB};
use super::row::Row;

const MAGIC: &[u8; 8] = b"TLYIDX01";
const VERSION: u32 = 2;
const SNAPSHOT_DIR: &str = "search-index";
const MAX_SNAPSHOT_BYTES: u64 = 512 * 1024 * 1024;
const MAX_SNAPSHOT_NAMES: u32 = 20_000_000;
const MAX_SNAPSHOT_DIRS: u32 = 10_000_000;
const MAX_SNAPSHOT_ROWS: u32 = 50_000_000;
const MAX_SNAPSHOT_SLABS: u32 = 16_384;
const MAX_SNAPSHOT_FILES: usize = 8;
const WRITE_CHUNK: usize = 256 * 1024;

pub(crate) fn snapshot_path(
    cache_dir: &Path,
    root: &Path,
    show_hidden: bool,
    rules_fingerprint: u64,
) -> PathBuf {
    let mut hasher = Context::new(&SHA256);
    hasher.update(root.as_os_str().as_bytes());
    hasher.update(&[u8::from(show_hidden)]);
    hasher.update(&rules_fingerprint.to_le_bytes());
    let digest = hasher.finish();
    let mut hex = String::with_capacity(16);
    for byte in &digest.as_ref()[..8] {
        hex.push_str(&format!("{byte:02x}"));
    }
    cache_dir.join(SNAPSHOT_DIR).join(format!("{hex}.bin"))
}

pub(crate) fn clear_snapshots(cache_dir: &Path) {
    let dir = cache_dir.join(SNAPSHOT_DIR);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("bin") {
            let _ = std::fs::remove_file(path);
        }
    }
}

struct ChunkWriter<W> {
    inner: W,
    buf: Vec<u8>,
    hasher: Hasher,
}

impl<W: Write> ChunkWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            buf: Vec::with_capacity(WRITE_CHUNK),
            hasher: Hasher::new(),
        }
    }

    fn flush_buf(&mut self) -> std::io::Result<()> {
        if !self.buf.is_empty() {
            self.hasher.update(&self.buf);
            self.inner.write_all(&self.buf)?;
            self.buf.clear();
        }
        Ok(())
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        if bytes.len() >= WRITE_CHUNK {
            self.flush_buf()?;
            self.hasher.update(bytes);
            return self.inner.write_all(bytes);
        }
        if self.buf.len() + bytes.len() > WRITE_CHUNK {
            self.flush_buf()?;
        }
        self.buf.extend_from_slice(bytes);
        Ok(())
    }

    fn write_u32(&mut self, v: u32) -> std::io::Result<()> {
        self.write_bytes(&v.to_le_bytes())
    }

    fn write_u64(&mut self, v: u64) -> std::io::Result<()> {
        self.write_bytes(&v.to_le_bytes())
    }

    fn finish(mut self) -> std::io::Result<()> {
        self.flush_buf()?;
        let crc = self.hasher.finalize();
        self.inner.write_all(&crc.to_le_bytes())?;
        self.inner.flush()
    }
}

struct SliceCursor<'a> {
    data: &'a [u8],
}

impl<'a> SliceCursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.data.split_at_checked(n)?;
        self.data = tail;
        Some(head)
    }

    fn read_u32(&mut self) -> Option<u32> {
        let bytes: [u8; 4] = self.take(4)?.try_into().ok()?;
        Some(u32::from_le_bytes(bytes))
    }

    fn read_u64(&mut self) -> Option<u64> {
        let bytes: [u8; 8] = self.take(8)?.try_into().ok()?;
        Some(u64::from_le_bytes(bytes))
    }

    fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
}

pub(crate) fn save_snapshot(
    path: &Path,
    root: &Path,
    show_hidden: bool,
    rules_fingerprint: u64,
    index: &Index,
) -> std::io::Result<()> {
    if index.partial.is_some() || index.is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = crate::safe_fs::temp_sibling(path);
    let file = crate::safe_fs::create_new_private(&temp)?;
    let write_res = (|| -> std::io::Result<()> {
        let mut w = ChunkWriter::new(BufWriter::with_capacity(WRITE_CHUNK, file));
        w.write_bytes(MAGIC)?;
        w.write_u32(VERSION)?;
        w.write_u32(u32::from(show_hidden))?;
        w.write_u64(rules_fingerprint)?;
        let root_bytes = root.as_os_str().as_bytes();
        w.write_u32(u32::try_from(root_bytes.len()).map_err(|_| std::io::ErrorKind::InvalidData)?)?;
        w.write_bytes(root_bytes)?;

        let slabs = index.names.slabs();
        w.write_u32(u32::try_from(slabs.len()).map_err(|_| std::io::ErrorKind::InvalidData)?)?;
        for slab in slabs {
            w.write_u32(u32::try_from(slab.len()).map_err(|_| std::io::ErrorKind::InvalidData)?)?;
            w.write_bytes(slab)?;
        }

        w.write_u32(
            u32::try_from(index.names.len()).map_err(|_| std::io::ErrorKind::InvalidData)?,
        )?;
        for (off, len, bits) in index.names.raw_refs() {
            w.write_u32(off)?;
            w.write_u32(len)?;
            w.write_u64(bits)?;
        }

        let (root_start, root_end, root_child) = index.blocks.raw_root();
        w.write_u32(root_start)?;
        w.write_u32(root_end)?;
        w.write_u32(root_child)?;
        w.write_u32(
            u32::try_from(index.blocks.len()).map_err(|_| std::io::ErrorKind::InvalidData)?,
        )?;
        for dir in index.blocks.raw_dirs() {
            for word in dir {
                w.write_u32(word)?;
            }
        }
        for &bits in index.blocks.raw_bits() {
            w.write_u64(bits)?;
        }

        w.write_u32(u32::try_from(index.rows.len()).map_err(|_| std::io::ErrorKind::InvalidData)?)?;
        for row in &index.rows {
            let (name, parent_flags) = row.raw_parts();
            w.write_u32(name)?;
            w.write_u32(parent_flags)?;
        }
        w.finish()
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&temp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(err);
    }
    if let Some(dir) = path.parent() {
        prune_old_snapshots(dir);
    }
    Ok(())
}

fn prune_old_snapshots(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("bin") {
                return None;
            }
            let modified = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(std::time::UNIX_EPOCH);
            Some((modified, path))
        })
        .collect();
    if files.len() <= MAX_SNAPSHOT_FILES {
        return;
    }
    files.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (_, old) in files.into_iter().skip(MAX_SNAPSHOT_FILES) {
        let _ = std::fs::remove_file(old);
    }
}

pub(crate) fn load_snapshot(
    path: &Path,
    expected_root: &Path,
    expected_hidden: bool,
    expected_rules_fingerprint: u64,
) -> Option<Index> {
    let file = crate::safe_fs::open_regular(path).ok()?;
    let meta_len = file.metadata().ok()?.len();
    if !(16..=MAX_SNAPSHOT_BYTES).contains(&meta_len) {
        return None;
    }
    let mut bytes = Vec::with_capacity(meta_len as usize);
    file.take(MAX_SNAPSHOT_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() < 16 || bytes.len() as u64 > MAX_SNAPSHOT_BYTES {
        return None;
    }
    let (payload, trailer) = bytes.split_at(bytes.len() - 4);
    let expected_crc = u32::from_le_bytes(trailer.try_into().ok()?);
    if crc32fast::hash(payload) != expected_crc {
        return None;
    }

    let mut r = SliceCursor::new(payload);
    if r.take(8)? != MAGIC {
        return None;
    }
    if r.read_u32()? != VERSION {
        return None;
    }
    if r.read_u32()? != u32::from(expected_hidden) {
        return None;
    }
    if r.read_u64()? != expected_rules_fingerprint {
        return None;
    }
    let root_len = r.read_u32()? as usize;
    if root_len > 8192 {
        return None;
    }
    if r.take(root_len)? != expected_root.as_os_str().as_bytes() {
        return None;
    }

    let slab_count = r.read_u32()?;
    if slab_count > MAX_SNAPSHOT_SLABS {
        return None;
    }
    let mut slabs = Vec::with_capacity(slab_count as usize);
    for _ in 0..slab_count {
        let len = r.read_u32()? as usize;
        if len > SLAB {
            return None;
        }
        slabs.push(r.take(len)?.to_vec());
    }

    let name_count = r.read_u32()?;
    if name_count > MAX_SNAPSHOT_NAMES {
        return None;
    }
    let name_bytes = r.take((name_count as usize).checked_mul(16)?)?;
    let names = Names::from_snapshot_bytes(slabs, name_count as usize, name_bytes)?;

    let root_start = r.read_u32()?;
    let root_end = r.read_u32()?;
    let root_child = r.read_u32()?;
    let dir_count = r.read_u32()?;
    if dir_count > MAX_SNAPSHOT_DIRS {
        return None;
    }
    let dir_bytes = r.take((dir_count as usize).checked_mul(28)?)?;
    let mut raw_dirs = Vec::with_capacity(dir_count as usize);
    for chunk in dir_bytes.as_chunks::<28>().0 {
        raw_dirs.push([
            u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]),
            u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]),
            u32::from_le_bytes([chunk[8], chunk[9], chunk[10], chunk[11]]),
            u32::from_le_bytes([chunk[12], chunk[13], chunk[14], chunk[15]]),
            u32::from_le_bytes([chunk[16], chunk[17], chunk[18], chunk[19]]),
            u32::from_le_bytes([chunk[20], chunk[21], chunk[22], chunk[23]]),
            u32::from_le_bytes([chunk[24], chunk[25], chunk[26], chunk[27]]),
        ]);
    }
    let bits_bytes = r.take((dir_count as usize).checked_mul(8)?)?;
    let mut dir_bits = Vec::with_capacity(dir_count as usize);
    for chunk in bits_bytes.as_chunks::<8>().0 {
        dir_bits.push(u64::from_le_bytes(*chunk));
    }
    let blocks = Blocks::from_snapshot(raw_dirs, dir_bits, (root_start, root_end), root_child)?;

    let row_count = r.read_u32()?;
    if row_count > MAX_SNAPSHOT_ROWS {
        return None;
    }
    let row_bytes = r.take((row_count as usize).checked_mul(8)?)?;
    let mut rows = Vec::with_capacity(row_count as usize);
    let max_name = names.len();
    for chunk in row_bytes.as_chunks::<8>().0 {
        let name = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let parent_flags = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        if (name as usize) >= max_name {
            return None;
        }
        rows.push(Row::from_raw_parts(name, parent_flags));
    }
    if !r.is_empty() {
        return None;
    }
    drop(bytes);

    let mut index = Index::from_parts(names, blocks, rows);
    index.finish();
    Some(index)
}
