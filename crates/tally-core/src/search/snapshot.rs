use std::io::{BufReader, Read, Take, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crc32fast::Hasher;
use ring::digest::{Context, SHA256};

use super::blocks::Blocks;
use super::index::Index;
use super::names::{Names, SLAB};
use super::row::Row;
use super::stamps::{Stamp, Stamps};

const MAGIC: &[u8; 8] = b"TLYIDX01";
const VERSION: u32 = 3;
const SNAPSHOT_DIR: &str = "search-index";
const MAX_SNAPSHOT_BYTES: u64 = 512 * 1024 * 1024;
const MAX_SNAPSHOT_NAMES: u32 = 20_000_000;
const MAX_SNAPSHOT_DIRS: u32 = 10_000_000;
const MAX_SNAPSHOT_ROWS: u32 = 50_000_000;
const MAX_SNAPSHOT_SLABS: u32 = 16_384;
const MAX_SNAPSHOT_FILES: usize = 8;
const CHUNK: usize = 256 * 1024;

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
            buf: Vec::with_capacity(CHUNK),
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
        if bytes.len() >= CHUNK {
            self.flush_buf()?;
            self.hasher.update(bytes);
            return self.inner.write_all(bytes);
        }
        if self.buf.len() + bytes.len() > CHUNK {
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

    fn write_stamp(&mut self, stamp: Stamp) -> std::io::Result<()> {
        self.write_u64(stamp.ino)?;
        self.write_u64(stamp.mtime.cast_unsigned())?;
        self.write_u64(stamp.ctime.cast_unsigned())?;
        self.write_u64(stamp.rules)
    }

    fn finish(mut self) -> std::io::Result<()> {
        self.flush_buf()?;
        let crc = self.hasher.finalize();
        self.inner.write_all(&crc.to_le_bytes())?;
        self.inner.flush()
    }
}

struct Payload {
    file: Take<std::fs::File>,
    hasher: Hasher,
}

impl Read for Payload {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.file.read(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
}

struct SnapshotReader(BufReader<Payload>);

impl SnapshotReader {
    fn new(file: std::fs::File, len: u64) -> Self {
        Self(BufReader::with_capacity(
            CHUNK,
            Payload {
                file: file.take(len - 4),
                hasher: Hasher::new(),
            },
        ))
    }

    fn remaining(&self) -> usize {
        self.0.buffer().len() + self.0.get_ref().file.limit() as usize
    }

    fn read<const N: usize>(&mut self) -> Option<[u8; N]> {
        let mut bytes = [0; N];
        self.0.read_exact(&mut bytes).ok()?;
        Some(bytes)
    }

    fn bytes(&mut self, len: usize) -> Option<Vec<u8>> {
        let mut bytes = vec![0; len];
        self.0.read_exact(&mut bytes).ok()?;
        Some(bytes)
    }

    fn batches(&mut self, count: usize, width: usize) -> impl Iterator<Item = Option<Vec<u8>>> {
        let batch = CHUNK / width;
        (0..count)
            .step_by(batch)
            .map(move |start| self.bytes((count - start).min(batch) * width))
    }

    fn read_u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.read()?))
    }

    fn read_u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.read()?))
    }

    fn read_stamp(&mut self) -> Option<Stamp> {
        Some(Stamp {
            ino: self.read_u64()?,
            mtime: self.read_u64()?.cast_signed(),
            ctime: self.read_u64()?.cast_signed(),
            rules: self.read_u64()?,
        })
    }

    fn finish(self) -> Option<()> {
        if self.remaining() != 0 {
            return None;
        }
        let payload = self.0.into_inner();
        let mut file = payload.file.into_inner();
        let mut trailer = [0; 4];
        file.read_exact(&mut trailer).ok()?;
        (payload.hasher.finalize() == u32::from_le_bytes(trailer) && file.read(&mut [0]).ok()? == 0)
            .then_some(())
    }
}

pub(crate) fn save_snapshot(
    path: &Path,
    root: &Path,
    show_hidden: bool,
    rules_fingerprint: u64,
    index: &Index,
) -> std::io::Result<()> {
    if index.unfinished() || index.is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = crate::safe_fs::temp_sibling(path);
    let file = crate::safe_fs::create_new_private(&temp)?;
    let write_res = (|| -> std::io::Result<()> {
        let mut w = ChunkWriter::new(file);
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

        w.write_u64(index.stamps.scanned_at.cast_unsigned())?;
        w.write_stamp(index.stamps.root)?;
        for dir in 0..index.blocks.len() as u32 {
            w.write_stamp(index.stamps.get(Some(dir)))?;
        }

        let extra = index.blocks.extra_spans();
        w.write_u32(u32::try_from(extra.len()).map_err(|_| std::io::ErrorKind::InvalidData)?)?;
        for (dir, spans) in extra {
            w.write_u32(dir)?;
            w.write_u32(u32::try_from(spans.len()).map_err(|_| std::io::ErrorKind::InvalidData)?)?;
            for &(start, end) in spans {
                w.write_u32(start)?;
                w.write_u32(end)?;
            }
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
    let mut r = SnapshotReader::new(file, meta_len);
    if &r.read::<8>()? != MAGIC {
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
    if r.bytes(root_len)? != expected_root.as_os_str().as_bytes() {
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
        slabs.push(r.bytes(len)?);
    }

    let name_count = r.read_u32()? as usize;
    if name_count > MAX_SNAPSHOT_NAMES as usize || name_count > r.remaining() / 16 {
        return None;
    }
    let names = Names::from_snapshot(slabs, name_count, r.batches(name_count, 16))?;

    let root_start = r.read_u32()?;
    let root_end = r.read_u32()?;
    let root_child = r.read_u32()?;
    let dir_count = r.read_u32()? as usize;
    if dir_count > MAX_SNAPSHOT_DIRS as usize || dir_count > r.remaining() / 36 {
        return None;
    }
    let mut raw_dirs = Vec::with_capacity(dir_count);
    for batch in r.batches(dir_count, 28) {
        for dir in batch?.as_chunks::<28>().0 {
            raw_dirs.push(std::array::from_fn(|i| {
                u32::from_le_bytes(dir.as_chunks::<4>().0[i])
            }));
        }
    }
    let mut dir_bits = Vec::with_capacity(dir_count);
    for batch in r.batches(dir_count, 8) {
        for bits in batch?.as_chunks::<8>().0 {
            dir_bits.push(u64::from_le_bytes(*bits));
        }
    }
    let mut blocks = Blocks::from_snapshot(raw_dirs, dir_bits, (root_start, root_end), root_child)?;

    let scanned_at = r.read_u64()?.cast_signed();
    let root = r.read_stamp()?;
    if dir_count > r.remaining() / 32 {
        return None;
    }
    let mut dirs = Vec::with_capacity(dir_count);
    for _ in 0..dir_count {
        dirs.push(r.read_stamp()?);
    }

    let extra_count = r.read_u32()? as usize;
    if extra_count > r.remaining() / 8 {
        return None;
    }
    for _ in 0..extra_count {
        let dir = r.read_u32()?;
        let span_count = r.read_u32()? as usize;
        if span_count > r.remaining() / 8 {
            return None;
        }
        let mut spans = Vec::with_capacity(span_count);
        for _ in 0..span_count {
            spans.push((r.read_u32()?, r.read_u32()?));
        }
        blocks.restore_extra_spans(dir, spans);
    }

    let row_count = r.read_u32()? as usize;
    if row_count > MAX_SNAPSHOT_ROWS as usize || row_count.checked_mul(8)? != r.remaining() {
        return None;
    }
    let mut rows = Vec::with_capacity(row_count);
    for batch in r.batches(row_count, 8) {
        for row in batch?.as_chunks::<8>().0 {
            let name = u32::from_le_bytes([row[0], row[1], row[2], row[3]]);
            let parent_flags = u32::from_le_bytes([row[4], row[5], row[6], row[7]]);
            if name as usize >= names.len() {
                return None;
            }
            rows.push(Row::from_raw_parts(name, parent_flags));
        }
    }
    r.finish()?;

    let mut index = Index::from_parts(names, blocks, rows);
    index.stamps = Stamps {
        scanned_at,
        root,
        dirs,
    };
    index.finish();
    Some(index)
}
