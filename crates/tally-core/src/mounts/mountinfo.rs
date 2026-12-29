use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::SystemTime;

use rustix::event::{PollFd, PollFlags, poll};

use super::{NETWORK_FSTYPES, decode_mount};

const MOUNTINFO: &str = "/proc/self/mountinfo";
const MOUNT_NOTES: &str = "/run/mount/utab";
const MOUNT_PLANS: &str = "/etc/fstab";
const NO_TRASH: &[u8] = b"x-gvfs-notrash";
const WATCHER_THREAD_NAME: &str = "tally-mount-watch";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    len: u64,
    modified: Option<SystemTime>,
}

impl FileStamp {
    fn of(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        Some(Self {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

struct NoTrashState {
    utab_stamp: Option<FileStamp>,
    utab_points: HashSet<PathBuf>,
    fstab_stamp: Option<FileStamp>,
    fstab_points: HashSet<PathBuf>,
    combined: Arc<HashSet<PathBuf>>,
}

impl Default for NoTrashState {
    fn default() -> Self {
        Self {
            utab_stamp: None,
            utab_points: HashSet::new(),
            fstab_stamp: None,
            fstab_points: HashSet::new(),
            combined: Arc::new(HashSet::new()),
        }
    }
}

struct NoTrashCache {
    utab_path: PathBuf,
    fstab_path: PathBuf,
    state: RwLock<NoTrashState>,
}

impl NoTrashCache {
    fn new(utab_path: PathBuf, fstab_path: PathBuf) -> Self {
        Self {
            utab_path,
            fstab_path,
            state: RwLock::new(NoTrashState::default()),
        }
    }

    fn points(&self) -> Arc<HashSet<PathBuf>> {
        let utab_stamp = FileStamp::of(&self.utab_path);
        let fstab_stamp = FileStamp::of(&self.fstab_path);
        {
            let state = self.state.read().unwrap_or_else(|e| e.into_inner());
            if state.utab_stamp == utab_stamp && state.fstab_stamp == fstab_stamp {
                return state.combined.clone();
            }
        }
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        let mut changed = false;
        if state.utab_stamp != utab_stamp {
            state.utab_points = if utab_stamp.is_some() {
                let bytes = std::fs::read(&self.utab_path).unwrap_or_default();
                lines(&bytes).filter_map(noted_no_trash).collect()
            } else {
                HashSet::new()
            };
            state.utab_stamp = utab_stamp;
            changed = true;
        }
        if state.fstab_stamp != fstab_stamp {
            state.fstab_points = if fstab_stamp.is_some() {
                let bytes = std::fs::read(&self.fstab_path).unwrap_or_default();
                lines(&bytes).filter_map(planned_no_trash).collect()
            } else {
                HashSet::new()
            };
            state.fstab_stamp = fstab_stamp;
            changed = true;
        }
        if changed {
            let mut combined =
                HashSet::with_capacity(state.utab_points.len() + state.fstab_points.len());
            combined.extend(state.utab_points.iter().cloned());
            combined.extend(state.fstab_points.iter().cloned());
            state.combined = Arc::new(combined);
        }
        state.combined.clone()
    }
}

struct MountCache {
    path: PathBuf,
    generation: AtomicU64,
    watching: AtomicBool,
    entry: RwLock<Option<(u64, Arc<MountTable>)>>,
}

impl MountCache {
    fn start(path: PathBuf) -> Arc<Self> {
        let cache = Arc::new(Self {
            path,
            generation: AtomicU64::new(0),
            watching: AtomicBool::new(false),
            entry: RwLock::new(None),
        });
        let Ok(file) = std::fs::File::open(&cache.path) else {
            return cache;
        };
        let weak = Arc::downgrade(&cache);
        let spawned = std::thread::Builder::new()
            .name(WATCHER_THREAD_NAME.into())
            .spawn(move || {
                while let Some(cache) = weak.upgrade() {
                    let mut watched = [PollFd::new(&file, PollFlags::PRI)];
                    match poll(&mut watched, None) {
                        Ok(_) => {
                            let revents = watched[0].revents();
                            if revents.contains(PollFlags::NVAL) || revents.is_empty() {
                                cache.watching.store(false, AtomicOrdering::Release);
                                break;
                            }
                            if revents.intersects(PollFlags::PRI | PollFlags::ERR) {
                                cache.generation.fetch_add(1, AtomicOrdering::Release);
                            }
                        }
                        Err(rustix::io::Errno::INTR) => {}
                        Err(_) => {
                            cache.watching.store(false, AtomicOrdering::Release);
                            break;
                        }
                    }
                }
            });
        if spawned.is_ok() {
            cache.watching.store(true, AtomicOrdering::Release);
        }
        cache
    }

    fn get(&self) -> std::io::Result<Arc<MountTable>> {
        if !self.watching.load(AtomicOrdering::Acquire) {
            return MountTable::read_path(&self.path).map(Arc::new);
        }
        let current_gen = self.generation.load(AtomicOrdering::Acquire);
        {
            let guard = self.entry.read().unwrap_or_else(|e| e.into_inner());
            if let Some((cached_gen, table)) = guard.as_ref()
                && *cached_gen == current_gen
            {
                return Ok(table.clone());
            }
        }
        let table = Arc::new(MountTable::read_path(&self.path)?);
        let mut guard = self.entry.write().unwrap_or_else(|e| e.into_inner());
        if self.generation.load(AtomicOrdering::Acquire) == current_gen {
            *guard = Some((current_gen, table.clone()));
        }
        Ok(table)
    }
}

fn global_cache() -> &'static Arc<MountCache> {
    static CACHE: OnceLock<Arc<MountCache>> = OnceLock::new();
    CACHE.get_or_init(|| MountCache::start(PathBuf::from(MOUNTINFO)))
}

pub(crate) fn no_trash_points() -> Arc<HashSet<PathBuf>> {
    static OVERLAY: OnceLock<NoTrashCache> = OnceLock::new();
    OVERLAY
        .get_or_init(|| NoTrashCache::new(PathBuf::from(MOUNT_NOTES), PathBuf::from(MOUNT_PLANS)))
        .points()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MountRecord {
    pub id: u64,
    pub parent: u64,
    pub major: u32,
    pub minor: u32,
    pub root: PathBuf,
    pub mountpoint: PathBuf,
    pub fstype: String,
    pub source: PathBuf,
    pub trash_off: bool,
}

impl MountRecord {
    pub fn number(&self) -> u64 {
        libc::makedev(self.major, self.minor)
    }

    pub fn is_local(&self) -> bool {
        let fstype = self.fstype.as_str();
        fstype != "autofs"
            && !NETWORK_FSTYPES.contains(&fstype)
            && fstype != "fuse"
            && !fstype.starts_with("fuse.")
    }

    fn same_mount(&self, other: &Self) -> bool {
        self.mountpoint == other.mountpoint
            && self.major == other.major
            && self.minor == other.minor
            && self.root == other.root
            && self.fstype == other.fstype
            && self.source == other.source
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MountTable {
    records: Vec<MountRecord>,
    by_id: HashMap<u64, usize>,
}

impl MountTable {
    pub fn cached() -> std::io::Result<Arc<Self>> {
        global_cache().get()
    }

    pub fn read() -> std::io::Result<Self> {
        let mut table = Self::read_mountinfo()?;
        let points = no_trash_points();
        for record in &mut table.records {
            record.trash_off |= points.contains(&record.mountpoint);
        }
        Ok(table)
    }

    pub fn read_mountinfo() -> std::io::Result<Self> {
        Self::read_path(Path::new(MOUNTINFO))
    }

    fn read_path(path: &Path) -> std::io::Result<Self> {
        Ok(Self::parse(&std::fs::read(path)?))
    }

    pub fn trash_disabled_at(&self, path: &Path) -> bool {
        let Some(record) = self.holding(path) else {
            return false;
        };
        record.trash_off || no_trash_points().contains(&record.mountpoint)
    }

    #[cfg(test)]
    pub fn keep_trash_off(&mut self, noted: &[u8], planned: &[u8]) {
        let points: HashSet<PathBuf> = lines(noted)
            .filter_map(noted_no_trash)
            .chain(lines(planned).filter_map(planned_no_trash))
            .collect();
        for record in &mut self.records {
            record.trash_off |= points.contains(&record.mountpoint);
        }
    }

    pub fn parse(bytes: &[u8]) -> Self {
        let mut records: Vec<_> = lines(bytes).filter_map(parse_record).collect();
        records.sort_by_key(|record| record.id);
        let by_id = records
            .iter()
            .enumerate()
            .map(|(index, record)| (record.id, index))
            .collect();
        Self { records, by_id }
    }

    pub fn records(&self) -> &[MountRecord] {
        &self.records
    }

    pub fn mountpoints(&self) -> Vec<PathBuf> {
        self.records
            .iter()
            .map(|record| record.mountpoint.clone())
            .collect()
    }

    pub fn holding(&self, path: &Path) -> Option<&MountRecord> {
        self.records
            .iter()
            .filter(|record| path.starts_with(&record.mountpoint))
            .reduce(|best, record| {
                let deeper = record.mountpoint.as_os_str().len();
                match deeper.cmp(&best.mountpoint.as_os_str().len()) {
                    Ordering::Greater => record,
                    Ordering::Equal if best.parent != record.id => record,
                    _ => best,
                }
            })
    }

    pub fn unique_at(&self, path: &Path) -> Option<&MountRecord> {
        let mut matches = self.records.iter().filter(|entry| entry.mountpoint == path);
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    }

    pub fn contains_mount(&self, folder: &Path) -> bool {
        self.records
            .iter()
            .any(|record| record.mountpoint.starts_with(folder))
    }

    pub fn under(&self, root: &Path) -> Vec<&MountRecord> {
        self.records
            .iter()
            .filter(|record| record.mountpoint != root && record.mountpoint.starts_with(root))
            .collect()
    }

    pub fn for_device(
        &self,
        device: &Path,
        parent: Option<&Path>,
        number: u64,
    ) -> Vec<&MountRecord> {
        self.records
            .iter()
            .filter(|record| {
                (number != 0 && record.number() == number)
                    || same_source(&record.source, device)
                    || parent.is_some_and(|parent| same_source(&record.source, parent))
            })
            .collect()
    }

    pub fn removed(&self, current: &Self) -> Vec<PathBuf> {
        self.records
            .iter()
            .filter(|record| record.mountpoint != Path::new("/"))
            .filter(|record| {
                current
                    .by_id
                    .get(&record.id)
                    .map(|&index| !record.same_mount(&current.records[index]))
                    .unwrap_or(true)
            })
            .map(|record| record.mountpoint.clone())
            .collect()
    }
}

fn same_source(left: &Path, right: &Path) -> bool {
    left == right
        || left
            .canonicalize()
            .ok()
            .is_some_and(|left| right.canonicalize().ok().as_deref() == Some(left.as_path()))
}

fn parse_record(line: &[u8]) -> Option<MountRecord> {
    let mut fields = line.split(|&byte| byte == b' ');
    let id = number(fields.next()?)?;
    let parent = number(fields.next()?)?;
    let (major, minor) = device(fields.next()?)?;
    let root = decode_mount(fields.next()?);
    let mountpoint = decode_mount(fields.next()?);
    let options = fields.next()?;
    for field in fields.by_ref() {
        if field == b"-" {
            break;
        }
    }
    let fstype = std::str::from_utf8(fields.next()?).ok()?.to_owned();
    let source = decode_mount(fields.next()?);
    let trash_off = [Some(options), fields.next()]
        .into_iter()
        .flatten()
        .any(turns_trash_off);
    Some(MountRecord {
        id,
        parent,
        major,
        minor,
        root,
        mountpoint,
        fstype,
        source,
        trash_off,
    })
}

fn lines(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes.split(|&byte| byte == b'\n')
}

fn turns_trash_off(options: &[u8]) -> bool {
    options
        .split(|&byte| byte == b',')
        .any(|option| option == NO_TRASH)
}

fn noted_no_trash(line: &[u8]) -> Option<PathBuf> {
    let field = |key: &[u8]| {
        line.split(|&byte| byte == b' ')
            .find_map(|field| field.strip_prefix(key))
    };
    turns_trash_off(field(b"OPTS=")?).then_some(decode_mount(field(b"TARGET=")?))
}

fn planned_no_trash(line: &[u8]) -> Option<PathBuf> {
    let mut fields = line
        .split(u8::is_ascii_whitespace)
        .filter(|field| !field.is_empty());
    let source = fields.next()?;
    let mountpoint = fields.next()?;
    let options = fields.nth(1)?;
    (!source.starts_with(b"#") && turns_trash_off(options)).then(|| decode_mount(mountpoint))
}

fn number(bytes: &[u8]) -> Option<u64> {
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

fn device(bytes: &[u8]) -> Option<(u32, u32)> {
    let (major, minor) = std::str::from_utf8(bytes).ok()?.split_once(':')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &[u8] = b"36 35 98:0 /mnt1 /mnt2 rw,noatime master:1 - ext4 /dev/root rw\n\
        37 36 8:17 / /run/media/me/disk rw,nosuid - ext4 /dev/sdb1 rw\n\
        38 37 8:17 /photos /run/media/me/disk/photos rw,nosuid - ext4 /dev/sdb1 rw\n\
        39 37 0:58 / /run/media/me/other\\040name rw - btrfs /dev/sdc1 rw\n\
        40 37 0:58 /@home /home rw - btrfs /dev/sdc1 rw\n";

    #[test]
    fn mountinfo_keeps_roots_sources_and_escaped_paths() {
        let table = MountTable::parse(SAMPLE);
        assert_eq!(table.records().len(), 5);
        let first = &table.records()[0];
        assert_eq!(first.id, 36);
        assert_eq!(first.parent, 35);
        assert_eq!(first.root, Path::new("/mnt1"));
        assert_eq!(first.mountpoint, Path::new("/mnt2"));
        assert_eq!(first.fstype, "ext4");
        assert_eq!(first.source, Path::new("/dev/root"));
        assert_eq!(
            table.records()[3].mountpoint,
            Path::new("/run/media/me/other name")
        );
    }

    #[test]
    fn bind_and_subvolume_mounts_share_a_device_but_keep_their_roots() {
        let table = MountTable::parse(SAMPLE);
        let mounts = table.for_device(Path::new("/dev/sdb1"), None, 0);
        assert_eq!(mounts.len(), 2);
        assert_eq!(mounts[1].root, Path::new("/photos"));
        let btrfs = table.for_device(Path::new("/dev/sdc1"), None, 0);
        assert_eq!(btrfs.len(), 2);
        assert_eq!(btrfs[1].root, Path::new("/@home"));
    }

    #[test]
    fn device_numbers_match_mounts_whose_source_is_not_the_block_path() {
        let table = MountTable::parse(SAMPLE);
        let mounts = table.for_device(Path::new("/dev/other"), None, libc::makedev(8, 17));
        assert_eq!(mounts.len(), 2);
    }

    #[test]
    fn nested_mounts_are_found_below_a_root() {
        let table = MountTable::parse(SAMPLE);
        let nested = table.under(Path::new("/run/media/me/disk"));
        assert_eq!(
            nested
                .iter()
                .map(|record| record.mountpoint.as_path())
                .collect::<Vec<_>>(),
            [Path::new("/run/media/me/disk/photos")]
        );
    }

    #[test]
    fn a_reused_mount_id_at_a_new_device_invalidates_the_old_mount() {
        let old = MountTable::parse(
            b"42 35 8:17 / /run/media/me/disk rw - ext4 /dev/sdb1 rw\n\
              43 35 8:18 / /run/media/me/old rw - ext4 /dev/sdb2 rw\n",
        );
        let new = MountTable::parse(b"42 35 8:19 / /run/media/me/disk rw - ext4 /dev/sdc1 rw\n");
        assert_eq!(
            old.removed(&new),
            [
                Path::new("/run/media/me/disk").to_path_buf(),
                Path::new("/run/media/me/old").to_path_buf()
            ]
        );
    }

    #[test]
    fn a_device_symlink_matches_the_mount_source() {
        let directory = tempfile::tempdir().unwrap();
        let device = directory.path().join("dm-0");
        let link = directory.path().join("luks");
        std::fs::write(&device, []).unwrap();
        std::os::unix::fs::symlink(&device, &link).unwrap();
        let table = MountTable::parse(
            format!(
                "42 35 253:0 / /run/media/me/disk rw - btrfs {} rw\n",
                link.display()
            )
            .as_bytes(),
        );
        assert_eq!(table.for_device(&device, None, 0).len(), 1);
    }

    #[test]
    fn queued_removal_requires_the_same_unambiguous_mount() {
        let original = b"42 35 8:17 / /media/photos rw - ext4 /dev/sdb1 rw\n";
        let replacement = b"43 35 8:17 / /media/photos rw - ext4 /dev/sdb1 rw\n";
        let root = Path::new("/media/photos");
        let table = MountTable::parse(original);
        let saved = table.unique_at(root).unwrap();
        assert_ne!(MountTable::parse(replacement).unique_at(root), Some(saved));
        assert!(
            MountTable::parse(&[original.as_slice(), replacement.as_slice()].concat())
                .unique_at(root)
                .is_none()
        );
    }

    #[test]
    fn a_mount_that_only_remounts_keeps_its_identity() {
        let old = MountTable::parse(b"42 35 8:17 / /run/media/me/disk rw - ext4 /dev/sdb1 rw\n");
        let new = MountTable::parse(b"42 35 8:17 / /run/media/me/disk ro - ext4 /dev/sdb1 ro\n");
        assert!(old.removed(&new).is_empty());
        assert!(new.removed(&old).is_empty());
    }

    #[test]
    fn mountinfo_parser_handles_damaged_and_arbitrary_bytes() {
        use tear_pbt::prelude::*;

        const RUNS: usize = 300;

        let line_gen = gens::tuple((
            gens::u64_range(0..=1024),
            gens::u64_range(0..=1024),
            gens::u32_range(0..=255),
            gens::u32_range(0..=255),
            gens::bytes_len(0..=24),
            gens::bytes_len(0..=24),
            gens::bool(),
        ))
        .map(|(id, parent, maj, min, mp, src, has_sep)| {
            let mut out = format!("{id} {parent} {maj}:{min} / ").into_bytes();
            out.extend(mp.into_iter().filter(|&b| b != b'\n' && b != b' '));
            if has_sep {
                out.extend_from_slice(b" rw shared:1 - ext4 ");
            } else {
                out.extend_from_slice(b" rw ");
            }
            out.extend(src.into_iter().filter(|&b| b != b'\n' && b != b' '));
            out.extend_from_slice(b" rw\n");
            out
        });

        let payload = gens::frequency([
            (4, gens::vec(line_gen, 0..=8).map(|lines| lines.concat())),
            (
                3,
                gens::tuple((gens::usize_range(0..=SAMPLE.len()), gens::bytes_len(0..=64))).map(
                    |(cut, patch)| {
                        let mut bytes = SAMPLE.to_vec();
                        bytes.truncate(cut.min(bytes.len()));
                        bytes.extend_from_slice(&patch);
                        bytes
                    },
                ),
            ),
            (3, gens::bytes_len(0..=256)),
        ]);

        property((payload.clone(), payload), |_, (first, second)| {
            let a = MountTable::parse(&first);
            let b = MountTable::parse(&second);
            for pair in a.records().windows(2) {
                prop_assert!(pair[0].id <= pair[1].id);
            }
            for rec in a.records() {
                let _ = a.unique_at(&rec.mountpoint);
                let _ = a.contains_mount(&rec.mountpoint);
                let _ = a.under(&rec.mountpoint);
                let _ = a.for_device(&rec.source, None, rec.number());
            }
            let _ = a.removed(&b);
        })
        .id("fuzz-mountinfo-parse")
        .runs(RUNS)
        .failure_dir("none")
        .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
        .check();
    }

    #[test]
    fn mount_cache_falls_back_to_direct_read_when_watcher_cannot_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mountinfo");
        let cache = MountCache::start(path.clone());
        assert!(!cache.watching.load(AtomicOrdering::Acquire));
        assert!(cache.get().is_err());
        std::fs::write(&path, SAMPLE).unwrap();
        let table = cache.get().unwrap();
        assert_eq!(table.records().len(), 5);
        std::fs::write(&path, &SAMPLE[..0]).unwrap();
        assert!(cache.get().unwrap().records().is_empty());
    }

    #[test]
    fn mount_cache_refreshes_when_generation_advances() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mountinfo");
        std::fs::write(&path, SAMPLE).unwrap();
        let cache = MountCache {
            path: path.clone(),
            generation: AtomicU64::new(0),
            watching: AtomicBool::new(true),
            entry: RwLock::new(None),
        };
        let first = cache.get().unwrap();
        assert_eq!(first.records().len(), 5);
        std::fs::write(&path, b"50 1 8:1 / / rw - ext4 /dev/sda1 rw\n").unwrap();
        assert!(Arc::ptr_eq(&first, &cache.get().unwrap()));
        cache.generation.fetch_add(1, AtomicOrdering::Release);
        let refreshed = cache.get().unwrap();
        assert_eq!(refreshed.records().len(), 1);
        assert_eq!(refreshed.records()[0].id, 50);
    }

    #[test]
    fn no_trash_cache_tracks_updates_comments_and_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        let utab = dir.path().join("utab");
        let fstab = dir.path().join("fstab");
        let cache = NoTrashCache::new(utab.clone(), fstab.clone());
        assert!(cache.points().is_empty());

        std::fs::write(
            &utab,
            b"SRC=/dev/sdb1 TARGET=/media/usb ROOT=/ OPTS=x-gvfs-notrash\n",
        )
        .unwrap();
        let points = cache.points();
        assert!(points.contains(Path::new("/media/usb")));
        assert!(!points.contains(Path::new("/media/card")));

        std::fs::write(
            &fstab,
            b"#UUID=1 /media/ignored ext4 x-gvfs-notrash 0 0\n\
              UUID=2 /media/my\\040card exfat defaults,x-gvfs-notrash 0 0\n",
        )
        .unwrap();
        let updated = cache.points();
        assert!(updated.contains(Path::new("/media/usb")));
        assert!(updated.contains(Path::new("/media/my card")));
        assert!(!updated.contains(Path::new("/media/ignored")));

        std::fs::remove_file(&utab).unwrap();
        let after_remove = cache.points();
        assert!(!after_remove.contains(Path::new("/media/usb")));
        assert!(after_remove.contains(Path::new("/media/my card")));
    }

    #[test]
    fn concurrent_cached_is_local_calls_stay_consistent() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().to_path_buf();
        let missing = dir.path().join("does-not-exist");
        let expected = super::super::is_local(&target);
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let target = target.clone();
                let missing = missing.clone();
                std::thread::spawn(move || {
                    for _ in 0..250 {
                        assert_eq!(super::super::is_local(&target), expected);
                        assert!(!super::super::is_local(&missing));
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
    }
}
