use foldhash::quality::RandomState as FoldState;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::index::{Index, Scratch};
use super::names::EMPTY;

const BYTES: usize = 1 << 20;
const RECORDS: usize = 4096;
const PATH_BYTES: usize = 4096;
const ZOXIDE_LIMIT: Duration = Duration::from_secs(2);
const SCALE: i32 = 128;
const CHOICE_BONUS: i32 = 256;
const BESIDE: u8 = 0x80;
const FRECENCY_FILE: &str = "search-frecency.tsv";
const FRECENCY_MAX_ENTRIES: usize = 2048;
const CHOICE_FILE: &str = "search-choices.tsv";
const CHOICE_MAX_ENTRIES: usize = 512;
const CHOICE_OVERRIDE_STREAK: u8 = 2;
const CHOICE_QUERY_MAX_BYTES: usize = 128;
const HALF_LIFE_SECS: f64 = 7.0 * 86_400.0;

static DESKTOP_PRIORS: OnceLock<Arc<RwLock<Priors>>> = OnceLock::new();
static DESKTOP_PRIORS_GEN: AtomicU64 = AtomicU64::new(0);
static STARTED: Once = Once::new();

#[derive(Clone, Default)]
pub struct Priors {
    files: BTreeMap<Vec<u8>, u8>,
    folders: BTreeMap<Vec<u8>, (u8, u8)>,
    file_folders: BTreeSet<Vec<u8>>,
    choices: BTreeMap<String, Vec<u8>>,
    bytes: usize,
}

impl Priors {
    pub fn from_paths(files: Vec<Vec<u8>>, folders: Vec<Vec<u8>>) -> Self {
        let mut out = Self::default();
        for (paths, directory) in [(&folders, true), (&files, false)] {
            for (at, path) in paths.iter().enumerate() {
                let strength = 16 - (at * 16 / paths.len().max(1)).min(15) as u8;
                out.insert(path, directory, strength, strength);
                if !directory && let Some(parent) = parent(path) {
                    out.insert(parent, true, 0, strength);
                }
            }
        }
        out.rebuild_file_folders();
        out
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.folders.is_empty() && self.choices.is_empty()
    }

    fn rebuild_file_folders(&mut self) {
        self.file_folders = self
            .files
            .keys()
            .filter_map(|path| parent(path))
            .map(<[u8]>::to_vec)
            .collect();
    }

    fn insert(&mut self, path: &[u8], directory: bool, direct: u8, context: u8) {
        let exists = if directory {
            self.folders.contains_key(path)
        } else {
            self.files.contains_key(path)
        };
        if !exists
            && (self.files.len() + self.folders.len() >= RECORDS || self.bytes + path.len() > BYTES)
        {
            return;
        }
        if !exists {
            self.bytes += path.len();
        }
        if directory {
            let kept = self.folders.entry(path.to_vec()).or_default();
            kept.0 = kept.0.max(direct);
            kept.1 = kept.1.max(context);
        } else {
            let kept = self.files.entry(path.to_vec()).or_default();
            *kept = (*kept).max(direct);
        }
    }

    fn merge(&mut self, other: &Self) {
        for (path, &direct) in &other.files {
            self.insert(path, false, direct, direct);
            if let Some(dir) = parent(path) {
                self.insert(dir, true, 0, direct);
            }
        }
        for (path, &(direct, context)) in &other.folders {
            self.insert(path, true, direct, context);
        }
        for (query, path) in &other.choices {
            self.choices.insert(query.clone(), path.clone());
        }
        self.rebuild_file_folders();
    }

    fn choice_for(&self, query: &str) -> Option<&[u8]> {
        let normalized = normalize_choice_query(query)?;
        self.choices.get(&normalized).map(Vec::as_slice)
    }

    pub(crate) fn scale(
        priors: Option<&Self>,
        query: &str,
        scope: &Path,
        folder: &Path,
        index: &Index,
        hits: &mut [(i32, u32)],
        matched: usize,
    ) {
        if matched > 1
            && let Some(priors) = priors
        {
            priors.apply(query, scope, folder, index, hits);
        }
    }

    fn apply(
        &self,
        query: &str,
        scope: &Path,
        folder: &Path,
        index: &Index,
        hits: &mut [(i32, u32)],
    ) {
        let base = scope.as_os_str().as_bytes();
        let inside = |path: &[u8]| {
            path.strip_prefix(base).is_some_and(|rest| {
                rest.is_empty() || base.ends_with(b"/") || rest.starts_with(b"/")
            })
        };
        let choice = self.choice_for(query).filter(|p| inside(p));
        let has_near = folder != scope && folder.starts_with(scope);
        let has_priors = self
            .files
            .keys()
            .chain(self.folders.keys())
            .any(|p| inside(p));
        if !has_near && choice.is_none() && !has_priors {
            return;
        }
        let choice_parent = choice.and_then(parent);
        let maps = (hits.len() >= 128).then(|| {
            let mut folder_map: HashMap<&[u8], FolderInfo, FoldState> =
                HashMap::with_capacity_and_hasher(
                    self.folders.len() + self.file_folders.len(),
                    FoldState::default(),
                );
            for (path, &(direct, context)) in &self.folders {
                folder_map.insert(
                    path.as_slice(),
                    FolderInfo {
                        direct,
                        context,
                        files: false,
                    },
                );
            }
            for path in &self.file_folders {
                folder_map
                    .entry(path.as_slice())
                    .and_modify(|info| info.files = true)
                    .or_insert(FolderInfo {
                        direct: 0,
                        context: 0,
                        files: true,
                    });
            }
            let file_map: HashMap<&[u8], u8, FoldState> = self
                .files
                .iter()
                .map(|(path, &strength)| (path.as_slice(), strength))
                .collect();
            (folder_map, file_map)
        });
        let lookup = match &maps {
            Some((folders, files)) => Lookup::Hash { folders, files },
            None => Lookup::Tree(self),
        };
        let mut base_prefix = base.to_vec();
        if !base_prefix.ends_with(b"/") {
            base_prefix.push(b'/');
        }
        let root_ctx = self.context(Some(trimmed_dir(&base_prefix)));
        let folder_bytes = folder.as_os_str().as_bytes();
        let folder_parts: Vec<&[u8]> = folder_bytes
            .split(|&b| b == b'/')
            .filter(|part| !part.is_empty())
            .collect();
        let mut slots = vec![0u8; index.folder_slots()];
        let mut contexts = vec![u8::MAX; index.blocks.len()];
        let mut beside_folders: HashMap<usize, BesideFolder> = HashMap::default();
        let mut chain: Vec<(u32, i32)> = Vec::new();
        let mut path = Vec::new();
        let mut scratch = Scratch::default();
        let block_ctx = BlockContext {
            index,
            lookup,
            base_prefix: &base_prefix,
            root_ctx,
        };
        for (score, row) in hits {
            let row = *row as usize;
            let file = !index.is_dir(row);
            let slot_key = if file { index.folder_slot(row) } else { 0 };
            let slot = if file { slots[slot_key] } else { 0 };
            let (direct, shared, latched) = if slot != 0 && slot & BESIDE == 0 {
                (0, i32::from(slot) - 1, false)
            } else if !file {
                path.clear();
                path.extend_from_slice(&base_prefix);
                path.extend_from_slice(index.raw_into(row, &mut scratch));
                let latched = choice.is_some_and(|target| target == path.as_slice());
                let direct = lookup.folder(path.as_slice()).direct;
                let shared = self.context(Some(path.as_slice()))
                    + parent(&path)
                        .map_or(0, |dir| 7 - distance_to(dir, &folder_parts).min(7) as i32);
                (direct, shared, latched)
            } else if slot == 0 {
                let parent_block = index.rows[row].parent();
                let leaf = index.names.get(index.rows[row].name);
                if parent_block == EMPTY && base_prefix == b"/" && leaf.is_empty() {
                    path.clear();
                    path.extend_from_slice(&base_prefix);
                    path.extend_from_slice(leaf);
                    let latched = choice.is_some_and(|target| target == path.as_slice());
                    let direct = lookup.file(path.as_slice());
                    slots[slot_key] = 1;
                    (direct, 0, latched)
                } else {
                    let (ctx, in_files) =
                        block_ctx.resolve(parent_block, &mut contexts, &mut chain, &mut scratch);
                    let full_dir = trimmed_dir(&scratch.raw);
                    let shared = ctx + 7 - distance_to(full_dir, &folder_parts).min(7) as i32;
                    let choice_here = choice_parent.is_some_and(|dir| dir == full_dir);
                    let beside = in_files || choice_here;
                    let mut direct = 0;
                    let mut latched = false;
                    if beside {
                        path.clear();
                        path.extend_from_slice(&scratch.raw);
                        path.extend_from_slice(leaf);
                        if in_files {
                            direct = lookup.file(path.as_slice());
                        }
                        if choice_here {
                            latched = choice.is_some_and(|target| target == path.as_slice());
                        }
                    }
                    slots[slot_key] = (shared + 1) as u8 | if beside { BESIDE } else { 0 };
                    if beside {
                        beside_folders.insert(
                            slot_key,
                            BesideFolder {
                                prefix: scratch.raw.clone(),
                                files: in_files,
                                choice: choice_here,
                            },
                        );
                    }
                    (direct, shared, latched)
                }
            } else {
                let shared = i32::from(slot & !BESIDE) - 1;
                if let Some(info) = beside_folders.get(&slot_key) {
                    let leaf = index.names.get(index.rows[row].name);
                    path.clear();
                    path.extend_from_slice(&info.prefix);
                    path.extend_from_slice(leaf);
                    let direct = if info.files {
                        lookup.file(path.as_slice())
                    } else {
                        0
                    };
                    let latched =
                        info.choice && choice.is_some_and(|target| target == path.as_slice());
                    (direct, shared, latched)
                } else {
                    (0, shared, false)
                }
            };
            let bonus = if direct > 0 {
                24 + i32::from(direct) * 3
            } else {
                0
            };
            let choice_boost = if latched { CHOICE_BONUS * SCALE } else { 0 };
            *score = *score * SCALE + choice_boost + bonus + shared;
        }
    }

    fn context(&self, mut ancestor: Option<&[u8]>) -> i32 {
        let mut context = 0;
        for dist in 0..8 {
            let Some(dir) = ancestor else { break };
            if let Some((_, strength)) = self.folders.get(dir) {
                context = context.max((i32::from(*strength) * 2 - dist * 4).max(0));
            }
            ancestor = parent(dir);
        }
        context
    }
}

struct BesideFolder {
    prefix: Vec<u8>,
    files: bool,
    choice: bool,
}

#[derive(Clone, Copy)]
struct FolderInfo {
    direct: u8,
    context: u8,
    files: bool,
}

#[derive(Clone, Copy)]
enum Lookup<'a> {
    Tree(&'a Priors),
    Hash {
        folders: &'a HashMap<&'a [u8], FolderInfo, FoldState>,
        files: &'a HashMap<&'a [u8], u8, FoldState>,
    },
}

impl Lookup<'_> {
    fn folder(&self, path: &[u8]) -> FolderInfo {
        match self {
            Self::Tree(priors) => {
                let (direct, context) = priors.folders.get(path).copied().unwrap_or((0, 0));
                FolderInfo {
                    direct,
                    context,
                    files: priors.file_folders.contains(path),
                }
            }
            Self::Hash { folders, .. } => folders.get(path).copied().unwrap_or(FolderInfo {
                direct: 0,
                context: 0,
                files: false,
            }),
        }
    }

    fn file(&self, path: &[u8]) -> u8 {
        match self {
            Self::Tree(priors) => priors.files.get(path).copied().unwrap_or(0),
            Self::Hash { files, .. } => files.get(path).copied().unwrap_or(0),
        }
    }
}

struct BlockContext<'a> {
    index: &'a Index,
    lookup: Lookup<'a>,
    base_prefix: &'a [u8],
    root_ctx: i32,
}

impl BlockContext<'_> {
    fn resolve(
        &self,
        block: u32,
        contexts: &mut [u8],
        chain: &mut Vec<(u32, i32)>,
        scratch: &mut Scratch,
    ) -> (i32, bool) {
        scratch.raw.clear();
        scratch.raw.extend_from_slice(self.base_prefix);
        if block != EMPTY {
            self.index.blocks.ancestors(block, &mut scratch.ancestors);
            for &name in scratch.ancestors.iter().rev() {
                scratch.raw.extend_from_slice(self.index.names.get(name));
                scratch.raw.push(b'/');
            }
        }
        if block == EMPTY {
            let files = self.lookup.folder(trimmed_dir(&scratch.raw)).files;
            return (self.root_ctx, files);
        }
        if contexts[block as usize] != u8::MAX {
            let files = self.lookup.folder(trimmed_dir(&scratch.raw)).files;
            return (i32::from(contexts[block as usize]), files);
        }
        let mut cur = block;
        let mut len = scratch.raw.len();
        let mut block_files = false;
        chain.clear();
        while cur != EMPTY {
            let cached = contexts[cur as usize];
            if cached != u8::MAX {
                let mut ctx = i32::from(cached);
                for &(id, own) in chain.iter().rev() {
                    ctx = own.max(ctx - 4);
                    contexts[id as usize] = ctx as u8;
                }
                return (ctx, block_files);
            }
            let dir = trimmed_dir(&scratch.raw[..len]);
            let info = self.lookup.folder(dir);
            if cur == block {
                block_files = info.files;
            }
            chain.push((cur, i32::from(info.context) * 2));
            let Some((parent, name)) = self.index.blocks.identity(cur) else {
                return (self.root_ctx, block_files);
            };
            len = len.saturating_sub(self.index.names.get(name).len() + 1);
            cur = parent;
        }
        let mut ctx = self.root_ctx;
        for &(id, own) in chain.iter().rev() {
            ctx = own.max(ctx - 4);
            contexts[id as usize] = ctx as u8;
        }
        (ctx, block_files)
    }
}

fn trimmed_dir(prefix: &[u8]) -> &[u8] {
    if prefix.len() > 1 {
        &prefix[..prefix.len() - 1]
    } else {
        prefix
    }
}

fn distance_to(a: &[u8], b: &[&[u8]]) -> usize {
    let mut a = a
        .split(|&byte| byte == b'/')
        .filter(|part| !part.is_empty());
    let mut at = 0;
    while at < b.len() {
        let Some(part) = a.next() else {
            return b.len() - at;
        };
        if part == b[at] {
            at += 1;
        } else {
            return a.count() + b.len() - at + 1;
        }
    }
    a.count()
}

fn parent(path: &[u8]) -> Option<&[u8]> {
    if path == b"/" {
        return None;
    }
    path.iter()
        .rposition(|&b| b == b'/')
        .map(|at| &path[..at.max(1)])
}

#[cfg(test)]
fn distance(a: &[u8], b: &[u8]) -> usize {
    let (mut a, mut b) = (
        a.split(|&c| c == b'/').filter(|p| !p.is_empty()),
        b.split(|&c| c == b'/').filter(|p| !p.is_empty()),
    );
    loop {
        match (a.next(), b.next()) {
            (Some(a), Some(b)) if a == b => {}
            (a_next, b_next) => {
                return a.count()
                    + b.count()
                    + usize::from(a_next.is_some())
                    + usize::from(b_next.is_some());
            }
        }
    }
}

fn local_path(path: &[u8]) -> bool {
    path.starts_with(b"/")
        && path.len() > 1
        && path.len() <= PATH_BYTES
        && !path.iter().any(|&b| b < 32 || b == 127)
        && !path[1..]
            .split(|&b| b == b'/')
            .any(|p| p.is_empty() || p == b"." || p == b"..")
}

fn normalize_choice_query(query: &str) -> Option<String> {
    let trimmed = query.trim();
    if trimmed.chars().count() < 2 || trimmed.len() > CHOICE_QUERY_MAX_BYTES {
        return None;
    }
    if trimmed.bytes().any(|b| b < 32 || b == 127) {
        return None;
    }
    Some(trimmed.to_lowercase())
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

#[derive(Clone, Copy)]
struct FrecencyRecord {
    score: f64,
    last_access: i64,
}

pub struct FrecencyStore {
    path: PathBuf,
    records: Mutex<BTreeMap<Vec<u8>, FrecencyRecord>>,
    save_lock: Mutex<()>,
}

impl FrecencyStore {
    pub fn open(dir: &Path) -> Self {
        let _ = std::fs::create_dir_all(dir);
        let path = dir.join(FRECENCY_FILE);
        let records = load_frecency(&path);
        Self {
            path,
            records: Mutex::new(records),
            save_lock: Mutex::new(()),
        }
    }

    pub fn track_open(&self, path: &Path) {
        if self.record_open(path) {
            self.save();
        }
    }

    pub(crate) fn record_open(&self, path: &Path) -> bool {
        let bytes = path.as_os_str().as_bytes();
        if !local_path(bytes) {
            return false;
        }
        let now = now_unix_secs();
        let mut map = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = map.entry(bytes.to_vec()).or_insert(FrecencyRecord {
            score: 0.0,
            last_access: now,
        });
        let dt = (now - entry.last_access).max(0) as f64;
        let decayed = entry.score * 0.5f64.powf(dt / HALF_LIFE_SECS);
        entry.score = decayed + 1.0;
        entry.last_access = now;
        if map.len() > FRECENCY_MAX_ENTRIES {
            let mut ranked: Vec<(Vec<u8>, f64)> = map
                .iter()
                .map(|(k, v)| (k.clone(), decayed_score(*v, now)))
                .collect();
            ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            ranked.truncate(FRECENCY_MAX_ENTRIES);
            let keep: BTreeSet<Vec<u8>> = ranked.into_iter().map(|(k, _)| k).collect();
            map.retain(|k, _| keep.contains(k));
        }
        true
    }

    pub(crate) fn save(&self) {
        let _guard = self
            .save_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let serialized = serialize_frecency(
            &self
                .records
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let _ = crate::safe_fs::write_atomic(&self.path, |file| {
            file.write_all(serialized.as_bytes())?;
            Ok(())
        });
    }

    pub fn snapshot(&self) -> Priors {
        let now = now_unix_secs();
        let map = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if map.is_empty() {
            return Priors::default();
        }
        let mut ranked: Vec<(Vec<u8>, f64)> = map
            .iter()
            .map(|(k, v)| (k.clone(), decayed_score(*v, now)))
            .collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let max_score = ranked.first().map_or(1.0, |(_, s)| s.max(1e-6));
        let denom = (1.0 + max_score).ln().max(1e-6);
        let mut out = Priors::default();
        for (path, score) in ranked {
            let norm = ((1.0 + score.max(0.0)).ln() / denom).clamp(0.0, 1.0);
            let strength = (1.0 + norm * 15.0).round().clamp(1.0, 16.0) as u8;
            out.insert(&path, false, strength, strength);
            if let Some(dir) = parent(&path) {
                out.insert(dir, true, 0, strength);
            }
        }
        out.rebuild_file_folders();
        out
    }
}

#[derive(Clone)]
struct ChoiceRecord {
    path: Vec<u8>,
    count: u32,
    last_access: i64,
    challenger: Option<Vec<u8>>,
    streak: u8,
}

pub struct ChoiceStore {
    path: PathBuf,
    records: Mutex<BTreeMap<String, ChoiceRecord>>,
    save_lock: Mutex<()>,
}

impl ChoiceStore {
    pub fn open(dir: &Path) -> Self {
        let _ = std::fs::create_dir_all(dir);
        let path = dir.join(CHOICE_FILE);
        let records = load_choices(&path);
        Self {
            path,
            records: Mutex::new(records),
            save_lock: Mutex::new(()),
        }
    }

    pub fn track_choice(&self, query: &str, path: &Path) {
        if self.record_choice(query, path) {
            self.save();
        }
    }

    pub(crate) fn record_choice(&self, query: &str, path: &Path) -> bool {
        let Some(key) = normalize_choice_query(query) else {
            return false;
        };
        let bytes = path.as_os_str().as_bytes();
        if !local_path(bytes) {
            return false;
        }
        let now = now_unix_secs();
        let mut map = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match map.get_mut(&key) {
            Some(entry) if entry.path.as_slice() == bytes => {
                entry.count = entry.count.saturating_add(1);
                entry.last_access = now;
                entry.challenger = None;
                entry.streak = 0;
            }
            Some(entry) => {
                if entry.challenger.as_deref() == Some(bytes) {
                    entry.streak = entry.streak.saturating_add(1);
                    if entry.streak >= CHOICE_OVERRIDE_STREAK {
                        entry.path = bytes.to_vec();
                        entry.count = u32::from(CHOICE_OVERRIDE_STREAK);
                        entry.last_access = now;
                        entry.challenger = None;
                        entry.streak = 0;
                    }
                } else {
                    entry.challenger = Some(bytes.to_vec());
                    entry.streak = 1;
                }
            }
            None => {
                map.insert(
                    key,
                    ChoiceRecord {
                        path: bytes.to_vec(),
                        count: 1,
                        last_access: now,
                        challenger: None,
                        streak: 0,
                    },
                );
            }
        }
        if map.len() > CHOICE_MAX_ENTRIES {
            let mut by_age: Vec<(String, i64)> = map
                .iter()
                .map(|(k, v)| (k.clone(), v.last_access))
                .collect();
            by_age.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            by_age.truncate(CHOICE_MAX_ENTRIES);
            let keep: BTreeSet<String> = by_age.into_iter().map(|(k, _)| k).collect();
            map.retain(|k, _| keep.contains(k));
        }
        true
    }

    pub(crate) fn save(&self) {
        let _guard = self
            .save_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let serialized = serialize_choices(
            &self
                .records
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let _ = crate::safe_fs::write_atomic(&self.path, |file| {
            file.write_all(serialized.as_bytes())?;
            Ok(())
        });
    }

    pub fn snapshot(&self) -> Priors {
        let map = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if map.is_empty() {
            return Priors::default();
        }
        let mut out = Priors::default();
        for (query, rec) in map.iter() {
            out.choices.insert(query.clone(), rec.path.clone());
        }
        out
    }
}

fn decayed_score(record: FrecencyRecord, now: i64) -> f64 {
    let dt = (now - record.last_access).max(0) as f64;
    record.score * 0.5f64.powf(dt / HALF_LIFE_SECS)
}

fn encode_tsv(bytes: &[u8]) -> String {
    percent_encoding::percent_encode(bytes, percent_encoding::CONTROLS)
        .to_string()
        .replace('\t', "%09")
        .replace('\n', "%0A")
}

fn load_frecency(path: &Path) -> BTreeMap<Vec<u8>, FrecencyRecord> {
    let mut out = BTreeMap::new();
    let Ok(bytes) = crate::safe_fs::read_prefix(path, BYTES) else {
        return out;
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return out;
    };
    for line in text.lines() {
        let mut parts = line.splitn(3, '\t');
        let (Some(score_s), Some(time_s), Some(encoded_path)) =
            (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let (Ok(score), Ok(last_access)) = (score_s.parse::<f64>(), time_s.parse::<i64>()) else {
            continue;
        };
        if !score.is_finite() || score <= 0.0 {
            continue;
        }
        let decoded = percent_encoding::percent_decode_str(encoded_path).collect::<Vec<u8>>();
        if local_path(&decoded) {
            out.insert(decoded, FrecencyRecord { score, last_access });
        }
    }
    out
}

fn serialize_frecency(map: &BTreeMap<Vec<u8>, FrecencyRecord>) -> String {
    let mut out = String::new();
    for (path, rec) in map {
        let encoded = encode_tsv(path);
        out.push_str(&format!(
            "{:.4}\t{}\t{}\n",
            rec.score, rec.last_access, encoded
        ));
    }
    out
}

fn load_choices(path: &Path) -> BTreeMap<String, ChoiceRecord> {
    let mut out = BTreeMap::new();
    let Ok(bytes) = crate::safe_fs::read_prefix(path, BYTES) else {
        return out;
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return out;
    };
    for line in text.lines() {
        let mut parts = line.splitn(4, '\t');
        let (Some(count_s), Some(time_s), Some(enc_query), Some(enc_path)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let (Ok(count), Ok(last_access)) = (count_s.parse::<u32>(), time_s.parse::<i64>()) else {
            continue;
        };
        let query_bytes = percent_encoding::percent_decode_str(enc_query).collect::<Vec<u8>>();
        let Ok(query_str) = String::from_utf8(query_bytes) else {
            continue;
        };
        let Some(key) = normalize_choice_query(&query_str) else {
            continue;
        };
        let decoded_path = percent_encoding::percent_decode_str(enc_path).collect::<Vec<u8>>();
        if local_path(&decoded_path) {
            out.insert(
                key,
                ChoiceRecord {
                    path: decoded_path,
                    count: count.max(1),
                    last_access,
                    challenger: None,
                    streak: 0,
                },
            );
        }
    }
    out
}

fn serialize_choices(map: &BTreeMap<String, ChoiceRecord>) -> String {
    let mut out = String::new();
    for (query, rec) in map {
        let eq = encode_tsv(query.as_bytes());
        let ep = encode_tsv(&rec.path);
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\n",
            rec.count, rec.last_access, eq, ep
        ));
    }
    out
}

pub(crate) fn start_desktop_priors() {
    let store = DESKTOP_PRIORS
        .get_or_init(|| Arc::new(RwLock::new(Priors::default())))
        .clone();
    STARTED.call_once(move || {
        let _ = std::thread::Builder::new()
            .name("tally-search-priors".into())
            .spawn(move || {
                let loaded = load_desktop_priors();
                if let Ok(mut guard) = store.write() {
                    *guard = loaded;
                }
                DESKTOP_PRIORS_GEN.fetch_add(1, Ordering::Release);
            });
    });
}

pub(crate) fn desktop_priors_generation() -> u64 {
    DESKTOP_PRIORS_GEN.load(Ordering::Acquire)
}

pub(crate) fn combined_priors(
    frecency: Option<&FrecencyStore>,
    choices: Option<&ChoiceStore>,
) -> Priors {
    let mut merged = DESKTOP_PRIORS
        .get()
        .and_then(|lock| lock.read().ok().map(|guard| guard.clone()))
        .unwrap_or_default();
    if let Some(store) = frecency {
        let local = store.snapshot();
        if !local.is_empty() {
            merged.merge(&local);
        }
    }
    if let Some(store) = choices {
        let latched = store.snapshot();
        if !latched.is_empty() {
            merged.merge(&latched);
        }
    }
    merged
}

fn load_desktop_priors() -> Priors {
    let xbel_files = read_xbel_paths();
    let zoxide_folders = read_zoxide_paths(ZOXIDE_LIMIT).unwrap_or_default();
    Priors::from_paths(xbel_files, zoxide_folders)
}

fn read_xbel_paths() -> Vec<Vec<u8>> {
    let path = crate::recent::xbel_path();
    let Ok(bytes) = crate::safe_fs::read_prefix(&path, BYTES) else {
        return Vec::new();
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Vec::new();
    };
    let options = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let Ok(doc) = roxmltree::Document::parse_with_options(text, options) else {
        return Vec::new();
    };
    let mut items: Vec<(i64, Vec<u8>)> = doc
        .root_element()
        .children()
        .filter(|node| node.has_tag_name("bookmark"))
        .filter_map(|node| {
            let href = node.attribute("href")?;
            let path = crate::location::uri_to_path(href)?;
            let raw = path.as_os_str().as_bytes().to_vec();
            if !local_path(&raw) {
                return None;
            }
            let ts = node
                .attribute("visited")
                .or_else(|| node.attribute("modified"))
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map_or(0, |dt| dt.timestamp());
            Some((ts, raw))
        })
        .collect();
    items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    items.into_iter().map(|(_, path)| path).collect()
}

fn read_zoxide_paths(limit: Duration) -> Option<Vec<Vec<u8>>> {
    let mut child = Command::new("zoxide")
        .args(["query", "--list", "--all", "--score"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + limit;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = crossbeam_channel::bounded(1);
    let _ = std::thread::Builder::new()
        .name("tally-zoxide-read".into())
        .spawn(move || {
            let mut buf = Vec::new();
            let _ = (&mut stdout).take(BYTES as u64 + 1).read_to_end(&mut buf);
            let _ = tx.send(buf);
        });
    let remaining = deadline.saturating_duration_since(Instant::now());
    let text = match rx.recv_timeout(remaining) {
        Ok(bytes) if bytes.len() <= BYTES => bytes,
        _ => {
            let _ = child.kill();
            let _ = std::thread::Builder::new()
                .name("tally-zoxide-reap".into())
                .spawn(move || {
                    let _ = child.wait();
                });
            return None;
        }
    };
    let status = child.wait().ok()?;
    if !status.success() {
        return None;
    }
    let mut rows = Vec::new();
    for line in text.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        let start = line
            .iter()
            .position(|c| !c.is_ascii_whitespace())
            .unwrap_or(line.len());
        let line = &line[start..];
        let at = line.iter().position(|&b| b == b' ')?;
        let score: f64 = std::str::from_utf8(&line[..at]).ok()?.parse().ok()?;
        let path = &line[at + 1..];
        if !score.is_finite() || score < 0.0 || !local_path(path) {
            return None;
        }
        if rows.len() < 1000 {
            rows.push((path.to_vec(), score));
        }
    }
    rows.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Some(rows.into_iter().map(|(path, _)| path).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn only_entry(dir: &Path) -> String {
        let names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
        names.into_iter().next().unwrap()
    }

    #[test]
    fn frecency_store_replaces_atomically_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let first = dir.path().join("first.txt");
        let second = dir.path().join("second.txt");
        let store = FrecencyStore::open(&cache);
        store.track_open(&first);
        store.track_open(&second);
        store.track_open(&first);
        assert_eq!(only_entry(&cache), FRECENCY_FILE);
        let text = fs::read_to_string(cache.join(FRECENCY_FILE)).unwrap();
        assert!(text.contains("first.txt"), "{text}");
        assert!(text.contains("second.txt"), "{text}");
        let reloaded = FrecencyStore::open(&cache);
        let priors = reloaded.snapshot();
        assert!(priors.files.contains_key(first.as_os_str().as_bytes()));
        assert!(priors.files.contains_key(second.as_os_str().as_bytes()));
    }

    #[test]
    fn choice_store_replaces_atomically_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let first = dir.path().join("first.txt");
        let second = dir.path().join("second.txt");
        let store = ChoiceStore::open(&cache);
        store.track_choice("fir", &first);
        store.track_choice("fir", &second);
        store.track_choice("fir", &second);
        assert_eq!(only_entry(&cache), CHOICE_FILE);
        let reloaded = ChoiceStore::open(&cache);
        let priors = reloaded.snapshot();
        assert_eq!(
            priors.choices.get("fir").map(Vec::as_slice),
            Some(second.as_os_str().as_bytes())
        );
    }

    impl Priors {
        pub(crate) fn apply_reference(
            &self,
            query: &str,
            scope: &Path,
            folder: &Path,
            index: &Index,
            hits: &mut [(i32, u32)],
        ) {
            let priors = self;
            let base = scope.as_os_str().as_bytes();
            let inside = |path: &[u8]| {
                path.strip_prefix(base).is_some_and(|rest| {
                    rest.is_empty() || base.ends_with(b"/") || rest.starts_with(b"/")
                })
            };
            let choice = priors.choice_for(query).filter(|p| inside(p));
            let has_near = folder != scope && folder.starts_with(scope);
            let has_priors = priors
                .files
                .keys()
                .chain(priors.folders.keys())
                .any(|p| inside(p));
            if !has_near && choice.is_none() && !has_priors {
                return;
            }
            let choice_parent = choice.and_then(parent);
            let mut path = base.to_vec();
            if !path.ends_with(b"/") {
                path.push(b'/');
            }
            let prefix = path.len();
            let mut scratch = Scratch::default();
            let folder_bytes = folder.as_os_str().as_bytes();
            let mut slots = vec![0u8; index.folder_slots()];
            for (score, row) in hits {
                let row = *row as usize;
                let file = !index.is_dir(row);
                let slot = if file {
                    slots[index.folder_slot(row)]
                } else {
                    0
                };
                let (direct, shared, latched) = if slot != 0 && slot & BESIDE == 0 {
                    (0, i32::from(slot) - 1, false)
                } else {
                    path.truncate(prefix);
                    path.extend_from_slice(index.raw_into(row, &mut scratch));
                    let latched = choice.is_some_and(|target| target == path.as_slice());
                    let direct = if file {
                        priors.files.get(&path).copied()
                    } else {
                        priors.folders.get(&path).map(|v| v.0)
                    }
                    .unwrap_or(0);
                    let shared = if slot != 0 {
                        i32::from(slot & !BESIDE) - 1
                    } else {
                        priors.context(if file {
                            parent(&path)
                        } else {
                            Some(path.as_slice())
                        }) + parent(&path)
                            .map_or(0, |dir| 7 - distance(dir, folder_bytes).min(7) as i32)
                    };
                    if file && slot == 0 {
                        let beside = parent(&path).is_some_and(|dir| {
                            priors.file_folders.contains(dir) || choice_parent == Some(dir)
                        });
                        slots[index.folder_slot(row)] =
                            (shared + 1) as u8 | if beside { BESIDE } else { 0 };
                    }
                    (direct, shared, latched)
                };
                let bonus = if direct > 0 {
                    24 + i32::from(direct) * 3
                } else {
                    0
                };
                let choice_boost = if latched { CHOICE_BONUS * SCALE } else { 0 };
                *score = *score * SCALE + choice_boost + bonus + shared;
            }
        }
    }

    fn test_index() -> Index {
        let mut index = Index::new();
        let paths: &[(&[u8], bool)] = &[
            (b"a", true),
            (b"a/b", true),
            (b"a/b/file.rs", false),
            (b"a/b/other.rs", false),
            (b"a/b/caf\xc3\xa9.txt", false),
            (b"a/c.txt", false),
            (b"caf\xc3\xa9", true),
            (b"caf\xc3\xa9/dup.txt", false),
            (b"caf\xc3\xa9/sub/deep.txt", false),
            (b"root.txt", false),
            (b"src/lib/mod.rs", false),
            (b"src/core/main.rs", false),
            (b"src/other.rs", false),
            (b"d0/d1/d2/d3/d4/d5/d6/d7/d8/d9/d10/d11/deep.rs", false),
            (b"bad/\xff/leaf.rs", false),
        ];
        for &(path, is_dir) in paths {
            assert!(index.push_path(path, is_dir));
        }
        index.finish();
        index
    }

    fn test_priors() -> Priors {
        let files = vec![
            b"/root/tally/a/b/file.rs".to_vec(),
            b"/root/tally/a/c.txt".to_vec(),
            b"/root/tally/caf\xc3\xa9/dup.txt".to_vec(),
            b"/root/tally/src/lib/mod.rs".to_vec(),
            b"/root/tally/d0/d1/d2/d3/d4/d5/d6/d7/d8/d9/d10/d11/deep.rs".to_vec(),
            b"/root/tally/root.txt".to_vec(),
        ];
        let folders = vec![
            b"/root/tally/a".to_vec(),
            b"/root/tally/a/b".to_vec(),
            b"/root/tally/caf\xc3\xa9".to_vec(),
            b"/root/tally/src".to_vec(),
            b"/root/tally/d0/d1".to_vec(),
            b"/root/tally/d0/d1/d2/d3/d4/d5/d6".to_vec(),
            b"/root/tally/d0/d1/d2/d3/d4/d5/d6/d7/d8".to_vec(),
        ];
        let mut priors = Priors::from_paths(files, folders);
        priors
            .choices
            .insert("rep".into(), b"/root/tally/a/b/other.rs".to_vec());
        priors
            .choices
            .insert("café".into(), b"/root/tally/caf\xc3\xa9/dup.txt".to_vec());
        priors
            .choices
            .insert("folder".into(), b"/root/tally/a/b".to_vec());
        priors
            .choices
            .insert("outside".into(), b"/elsewhere/file".to_vec());
        priors
    }

    #[test]
    fn apply_matches_reference_for_folders_files_choices_and_unicode() {
        let index = test_index();
        let priors = test_priors();
        let scope = Path::new("/root/tally");
        let folders = [
            scope,
            Path::new("/root/tally/src"),
            Path::new("/root/tally/none"),
        ];
        let queries = ["rep", "café", "folder", "outside", "nothing"];
        let patterns: &[&[u32]] = &[
            &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14],
            &[14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0],
            &[2, 2, 3, 3, 7, 7, 10, 10, 11, 14],
            &[0, 6, 1, 5, 4, 11, 10, 3, 2, 13],
            &[9, 2, 10, 7, 14, 0, 12, 3, 6, 11, 4, 8, 1, 5, 13],
        ];
        for (case, &pattern) in patterns.iter().enumerate() {
            let hits: Vec<(i32, u32)> = pattern
                .iter()
                .enumerate()
                .map(|(at, &row)| {
                    let score = ((at * 7 + case * 13) % 23) as i32 - 4;
                    (score, row)
                })
                .collect();
            for folder in folders {
                for query in queries {
                    let mut expected = hits.clone();
                    priors.apply_reference(query, scope, folder, &index, &mut expected);
                    let mut actual = hits.clone();
                    priors.apply(query, scope, folder, &index, &mut actual);
                    assert_eq!(actual, expected, "query={query} case={case}");
                }
            }
        }
    }
}
