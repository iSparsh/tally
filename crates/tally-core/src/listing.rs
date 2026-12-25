use std::collections::hash_map::DefaultHasher;
use std::ffi::OsStr;
use std::hash::{Hash, Hasher};
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use crossbeam_channel::Receiver;
use rayon::prelude::*;
use rustix::fs::{FileType, Mode, OFlags, RawDir};

use crate::entry::{Entry, EntryKind, split_path};
use crate::location::Location;

const READ_BUFFER: usize = 256 * 1024;
const FILL_WORKERS: usize = 8;
const FILL_CHUNK: usize = 256;
pub const PARALLEL_FROM: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListOptions {
    pub show_hidden: bool,
    pub show_backups: bool,
    pub follow_links: bool,
    pub archive_password: Option<String>,
}

impl Default for ListOptions {
    fn default() -> Self {
        Self {
            show_hidden: false,
            show_backups: true,
            follow_links: true,
            archive_password: None,
        }
    }
}

impl ListOptions {
    fn keeps(&self, name: &[u8]) -> bool {
        (self.show_hidden || !name.starts_with(b"."))
            && (self.show_backups || !name.ends_with(b"~"))
    }
}

#[derive(Debug, Default)]
pub struct Entries {
    list: Vec<Entry>,
    keys: OnceLock<Vec<u64>>,
    places: OnceLock<Vec<u32>>,
    unread: AtomicUsize,
    untyped: AtomicUsize,
    total: OnceLock<u64>,
}

fn parts_key(parts: (&OsStr, &OsStr)) -> u64 {
    let mut hasher = DefaultHasher::new();
    parts.hash(&mut hasher);
    hasher.finish()
}

pub fn path_key(path: &Path) -> u64 {
    parts_key(split_path(path))
}

impl From<Vec<Entry>> for Entries {
    fn from(list: Vec<Entry>) -> Self {
        Self {
            unread: AtomicUsize::new(list.iter().filter(|entry| !entry.has_details()).count()),
            untyped: AtomicUsize::new(list.iter().filter(|entry| !entry.has_mime()).count()),
            keys: OnceLock::new(),
            places: OnceLock::new(),
            total: OnceLock::new(),
            list,
        }
    }
}

impl Clone for Entries {
    fn clone(&self) -> Self {
        self.list.clone().into()
    }
}

impl std::ops::Deref for Entries {
    type Target = [Entry];

    fn deref(&self) -> &[Entry] {
        &self.list
    }
}

impl<'a> IntoIterator for &'a Entries {
    type Item = &'a Entry;
    type IntoIter = std::slice::Iter<'a, Entry>;

    fn into_iter(self) -> Self::IntoIter {
        self.list.iter()
    }
}

impl Entries {
    pub fn keys(&self) -> &[u64] {
        self.keys.get_or_init(|| {
            if self.list.len() < PARALLEL_FROM {
                self.list.iter().map(|e| parts_key(e.parts())).collect()
            } else {
                self.list.par_iter().map(|e| parts_key(e.parts())).collect()
            }
        })
    }

    pub fn index(&self) -> &[u32] {
        self.places.get_or_init(|| {
            let mut places: Vec<(u64, u32)> = self
                .keys()
                .iter()
                .enumerate()
                .map(|(i, key)| (*key, i as u32))
                .collect();
            if places.len() < PARALLEL_FROM {
                places.sort_unstable();
            } else {
                places.par_sort_unstable();
            }
            places.into_iter().map(|place| place.1).collect()
        })
    }

    pub fn position(&self, path: &Path) -> Option<usize> {
        let hash = path_key(path);
        let (keys, places) = (self.keys(), self.index());
        places[places.partition_point(|&i| keys[i as usize] < hash)..]
            .iter()
            .map(|&i| i as usize)
            .take_while(|&i| keys[i] == hash)
            .find(|&i| self.list[i].is_at(path))
    }

    pub fn find(&self, path: &Path) -> Option<&Entry> {
        self.position(path).map(|i| &self.list[i])
    }

    pub fn detailed(&self) -> bool {
        self.unread.load(Ordering::Acquire) == 0
    }

    pub fn typed(&self) -> bool {
        self.untyped.load(Ordering::Acquire) == 0
    }

    fn stat(&self, i: usize, folder: Option<&OwnedFd>) {
        let entry = &self.list[i];
        if entry.has_details() {
            return;
        }
        match folder {
            Some(folder) => entry.read_details_at(folder),
            None => entry.read_details(),
        }
    }

    pub fn read(&self, i: usize, folder: Option<&OwnedFd>) {
        self.stat(i, folder);
        self.list[i].mime();
    }

    pub fn total(&self) -> Option<u64> {
        self.detailed().then(|| {
            *self
                .total
                .get_or_init(|| self.list.iter().map(|e| e.size).sum())
        })
    }

    pub fn settle(&self) {
        let unread = self.list.iter().filter(|entry| !entry.has_details());
        let untyped = self.list.iter().filter(|entry| !entry.has_mime());
        self.unread.store(unread.count(), Ordering::Release);
        self.untyped.store(untyped.count(), Ordering::Release);
    }

    pub fn fill(
        &self,
        folder: Option<&OwnedFd>,
        wanted: &Receiver<u32>,
        cancel: &AtomicBool,
        shown: impl Fn() + Sync,
    ) {
        let serve = || {
            let mut served = false;
            while let Ok(i) = wanted.try_recv() {
                let i = i as usize;
                if i < self.list.len() && !cancel.load(Ordering::Relaxed) {
                    self.read(i, folder);
                    served = true;
                }
            }
            if served {
                shown();
            }
        };
        let sweep = |next: &AtomicUsize, visit: &(dyn Fn(usize) + Sync)| {
            loop {
                let start = next.fetch_add(FILL_CHUNK, Ordering::Relaxed);
                for i in start..(start + FILL_CHUNK).min(self.list.len()) {
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    if !wanted.is_empty() {
                        serve();
                    }
                    visit(i);
                }
                if start >= self.list.len() {
                    return;
                }
            }
        };
        let details = AtomicUsize::new(0);
        let read = |i| self.stat(i, folder);
        let types = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            if self.list.len() > FILL_CHUNK {
                for _ in 0..FILL_WORKERS.min(self.list.len().div_ceil(FILL_CHUNK)) {
                    scope.spawn(|| sweep(&details, &read));
                }
            } else {
                sweep(&details, &read);
            }
            sweep(&types, &|i| {
                self.list[i].mime();
            });
        });
        if !cancel.load(Ordering::Relaxed) {
            self.unread.store(0, Ordering::Release);
            self.untyped.store(0, Ordering::Release);
        }
    }
}

#[derive(Clone, Debug)]
pub struct Listing {
    pub location: Location,
    pub entries: Arc<Entries>,
    pub error: Option<String>,
}

impl Listing {
    pub fn empty(location: Location) -> Listing {
        Listing {
            location,
            entries: Arc::default(),
            error: None,
        }
    }
}

pub struct Names {
    pub entries: Vec<Entry>,
    pub folder: Option<OwnedFd>,
}

impl From<Vec<Entry>> for Names {
    fn from(entries: Vec<Entry>) -> Self {
        Names {
            entries,
            folder: None,
        }
    }
}

pub fn names(location: &Location, opts: ListOptions) -> anyhow::Result<Names> {
    Ok(match location {
        Location::Local(path) => local_names(path, &opts)?,
        Location::Trash => crate::trash::list_entries()?.into(),
        Location::Recent => crate::recent::list_entries()?.into(),
        Location::Network => Vec::new().into(),
        Location::Archive(archive) => crate::archive::list_folder(archive, opts)?.into(),
        Location::Remote { uri, .. } => {
            if let Some(need) = crate::needs::for_address(uri) {
                anyhow::bail!("{} is not installed", need.label());
            }
            let mut entries = crate::remote::list(uri)?;
            entries.retain(|entry| {
                (opts.show_hidden || !entry.hidden) && (opts.show_backups || !entry.backup)
            });
            entries.into()
        }
    })
}

pub fn list(location: &Location, opts: ListOptions) -> Listing {
    let mut listing = Listing::empty(location.clone());
    match names(location, opts) {
        Ok(names) => {
            let entries = Entries::from(names.entries);
            entries.fill(
                names.folder.as_ref(),
                &crossbeam_channel::never(),
                &AtomicBool::new(false),
                || (),
            );
            listing.entries = Arc::new(entries);
        }
        Err(e) => listing.error = Some(e.to_string()),
    }
    listing
}

fn kind_of(kind: FileType) -> Option<EntryKind> {
    match kind {
        FileType::RegularFile => Some(EntryKind::File),
        FileType::Directory => Some(EntryKind::Dir),
        FileType::Symlink => Some(EntryKind::Symlink),
        FileType::Unknown => None,
        _ => Some(EntryKind::Other),
    }
}

fn local_names(path: &Path, opts: &ListOptions) -> anyhow::Result<Names> {
    let folder = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(std::io::Error::from)?;
    let mut buffer = vec![MaybeUninit::uninit(); READ_BUFFER];
    let mut text: Vec<u8> = Vec::new();
    let mut found: Vec<(usize, Option<EntryKind>)> = Vec::new();
    let mut failure = None;
    let mut read = RawDir::new(&folder, &mut buffer);
    while let Some(item) = read.next() {
        let item = match item {
            Ok(item) => item,
            Err(e) => {
                failure = Some(std::io::Error::from(e));
                break;
            }
        };
        let name = item.file_name().to_bytes();
        if name == b"." || name == b".." || !opts.keeps(name) {
            continue;
        }
        text.extend_from_slice(name);
        found.push((text.len(), kind_of(item.file_type())));
    }
    let mut parent = path.as_os_str().to_owned();
    if !parent.as_bytes().ends_with(b"/") {
        parent.push("/");
    }
    let parent: Arc<OsStr> = parent.into();
    let build = |i: usize| {
        let start = i.checked_sub(1).map_or(0, |last| found[last].0);
        let (end, kind) = found[i];
        let name = OsStr::from_bytes(&text[start..end]);
        match kind {
            Some(kind) => Entry::listed(parent.clone(), name, kind, opts.follow_links),
            None => Entry::from_path(path.join(name), opts.follow_links),
        }
    };
    let mut entries: Vec<Entry> = if found.len() < PARALLEL_FROM {
        (0..found.len()).map(build).collect()
    } else {
        (0..found.len()).into_par_iter().map(build).collect()
    };
    if let Some(error) = failure {
        let mut entry = Entry::unlisted(path.join("<unreadable>"));
        entry.error = Some(error.to_string().into());
        entries.push(entry);
    }
    Ok(Names {
        entries,
        folder: Some(folder),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn everything() -> ListOptions {
        ListOptions {
            show_hidden: true,
            ..ListOptions::default()
        }
    }

    #[test]
    fn hidden_and_backup_names_follow_options() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "a").unwrap();
        std::fs::write(dir.path().join(".hidden"), "h").unwrap();
        std::fs::write(dir.path().join("b.txt~"), "b").unwrap();
        let location = Location::local(dir.path());
        let count = |opts| list(&location, opts).entries.len();
        assert_eq!(count(ListOptions::default()), 2);
        assert_eq!(count(everything()), 3);
        assert_eq!(
            count(ListOptions {
                show_backups: false,
                ..everything()
            }),
            2
        );
    }

    #[test]
    fn a_filled_listing_matches_reading_each_path() {
        use std::os::unix::ffi::OsStringExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for i in 0..FILL_CHUNK * 3 {
            std::fs::write(root.join(format!("file {i}.txt")), vec![b'x'; i]).unwrap();
        }
        std::fs::create_dir(root.join("folder")).unwrap();
        std::fs::write(
            root.join(std::ffi::OsString::from_vec(b"bad\xff.bin".to_vec())),
            "x",
        )
        .unwrap();
        std::os::unix::fs::symlink("folder", root.join("to-folder")).unwrap();
        std::os::unix::fs::symlink("nowhere", root.join("broken")).unwrap();
        let listing = list(&Location::local(root), everything());
        assert!(listing.entries.detailed() && listing.entries.typed());
        assert_eq!(listing.entries.len(), FILL_CHUNK * 3 + 4);
        for entry in &*listing.entries {
            let direct = Entry::from_path(entry.path(), true);
            assert_eq!(entry.kind, direct.kind);
            assert_eq!(entry.link_state, direct.link_state);
            assert_eq!(entry.link_target(), direct.link_target());
            assert_eq!(entry.raw_name(), direct.raw_name());
            assert_eq!(entry.mime(), direct.mime());
            assert_eq!(
                (entry.size, entry.modified, entry.created, entry.mode),
                (direct.size, direct.modified, direct.created, direct.mode)
            );
            assert_eq!(
                (entry.uid, entry.gid, entry.nlink, entry.inode, entry.dev),
                (
                    direct.uid,
                    direct.gid,
                    direct.nlink,
                    direct.inode,
                    direct.dev
                )
            );
            assert_eq!(
                listing.entries.find(&entry.path()).unwrap().path(),
                entry.path()
            );
        }
        assert!(listing.entries.find(&root.join("absent")).is_none());
    }

    #[test]
    fn a_cancelled_fill_leaves_the_listing_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), "a").unwrap();
        let names = names(&Location::local(dir.path()), ListOptions::default()).unwrap();
        let entries = Entries::from(names.entries);
        let (send, wanted) = crossbeam_channel::unbounded();
        send.send(0).unwrap();
        entries.fill(
            names.folder.as_ref(),
            &wanted,
            &AtomicBool::new(true),
            || (),
        );
        assert!(!entries.detailed() && !entries[0].has_details());
    }
}
