use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::ffi::{OsStr, OsString};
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

use crate::entry::{Details, Entry, EntryKind, split_path};
use crate::location::Location;

const READ_BUFFER: usize = 256 * 1024;
const FILL_WORKERS: usize = 8;
const FILL_CHUNK: usize = 256;
pub const PARALLEL_FROM: usize = 4096;
pub const INCREMENTAL_LIMIT: usize = 64;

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
                crate::process::cap_parallelism();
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
                crate::process::cap_parallelism();
                places.par_sort_unstable();
            }
            places.into_iter().map(|place| place.1).collect()
        })
    }

    fn position_in(&self, parent: &OsStr, leaf: &OsStr) -> Option<usize> {
        let hash = parts_key((parent, leaf));
        let (keys, places) = (self.keys(), self.index());
        places[places.partition_point(|&i| keys[i as usize] < hash)..]
            .iter()
            .map(|&i| i as usize)
            .take_while(|&i| keys[i] == hash)
            .find(|&i| self.list[i].parts() == (parent, leaf))
    }

    pub fn position(&self, path: &Path) -> Option<usize> {
        let (parent, leaf) = split_path(path);
        self.position_in(parent, leaf)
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

fn place_of_pair(places: &[u32], keys: &[u64], key: u64, idx: u32) -> usize {
    places.partition_point(|&i| (keys[i as usize], i) < (key, idx))
}

fn folder_prefix(path: &Path) -> Arc<OsString> {
    let mut parent = path.as_os_str().to_owned();
    if !parent.as_bytes().ends_with(b"/") {
        parent.push("/");
    }
    Arc::new(parent)
}

impl Entries {
    pub fn patch(
        self: &Arc<Self>,
        path: &Path,
        changed: &[OsString],
        opts: &ListOptions,
        allow: impl Fn(&Entry) -> bool,
    ) -> Option<Arc<Entries>> {
        if changed.is_empty() || changed.len() > INCREMENTAL_LIMIT {
            return None;
        }
        if !self.detailed() || !self.typed() {
            return None;
        }
        let folder = rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok()?;
        let parent = folder_prefix(path);

        let mut seen = HashSet::with_capacity(changed.len());
        let mut replace: Vec<(usize, Entry)> = Vec::new();
        let mut remove: Vec<usize> = Vec::new();
        let mut add: Vec<Entry> = Vec::new();

        let links = self
            .iter()
            .filter(|entry| opts.follow_links && entry.is_symlink())
            .map(Entry::raw_name);
        for name in changed.iter().map(OsString::as_os_str).chain(links) {
            let bytes = name.as_bytes();
            if bytes.is_empty() || bytes == b"." || bytes == b".." || bytes.contains(&b'/') {
                return None;
            }
            if !seen.insert(bytes) {
                continue;
            }
            if seen.len() > INCREMENTAL_LIMIT {
                return None;
            }
            let existing = self.position_in(&parent, name);
            if existing.is_some_and(|i| !self[i].is_dir() && self[i].nlink > 1) {
                return None;
            }
            if !opts.keeps(bytes) {
                if let Some(pos) = existing {
                    remove.push(pos);
                }
                continue;
            }
            let details = match Details::at(&folder, name) {
                Ok(details) => details,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    if let Some(pos) = existing {
                        remove.push(pos);
                    }
                    continue;
                }
                Err(_) => return None,
            };
            let kind = kind_of(FileType::from_raw_mode(details.mode))?;
            if kind != EntryKind::Dir && details.nlink > 1 {
                return None;
            }
            let entry =
                Entry::listed_with_details(parent.clone(), name, kind, details, opts.follow_links);
            if !allow(&entry) {
                if let Some(pos) = existing {
                    remove.push(pos);
                }
                continue;
            }
            match existing {
                Some(pos) => replace.push((pos, entry)),
                None => add.push(entry),
            }
        }

        if replace.is_empty() && remove.is_empty() && add.is_empty() {
            return Some(self.clone());
        }

        let target_cap = self.list.len() + add.len().saturating_sub(remove.len());
        let mut list = Vec::with_capacity(target_cap);
        list.extend_from_slice(&self.list);
        let mut keys = Vec::with_capacity(target_cap);
        keys.extend_from_slice(self.keys());
        let mut places = Vec::with_capacity(target_cap);
        places.extend_from_slice(self.index());
        let mut total = self.total.get().copied();

        for (pos, entry) in replace {
            total = total
                .and_then(|sum| sum.checked_sub(list[pos].size))
                .and_then(|rest| rest.checked_add(entry.size));
            list[pos] = entry;
        }

        remove.sort_unstable_by(|a, b| b.cmp(a));
        for pos in remove {
            let last = list.len() - 1;
            total = total.and_then(|sum| sum.checked_sub(list[pos].size));
            let old_key = keys[pos];
            let old_at = place_of_pair(&places, &keys, old_key, pos as u32);
            places.remove(old_at);
            if pos != last {
                let swapped_key = keys[last];
                let swapped_at = place_of_pair(&places, &keys, swapped_key, last as u32);
                places.remove(swapped_at);
                list.swap_remove(pos);
                keys.swap_remove(pos);
                let insert_at = place_of_pair(&places, &keys, swapped_key, pos as u32);
                places.insert(insert_at, pos as u32);
            } else {
                list.pop();
                keys.pop();
            }
        }

        for entry in add {
            let idx = list.len() as u32;
            total = total.and_then(|sum| sum.checked_add(entry.size));
            let key = parts_key(entry.parts());
            list.push(entry);
            keys.push(key);
            let at = place_of_pair(&places, &keys, key, idx);
            places.insert(at, idx);
        }

        let total_lock = match total {
            Some(total) => OnceLock::from(total),
            None => OnceLock::new(),
        };
        Some(Arc::new(Entries {
            list,
            keys: OnceLock::from(keys),
            places: OnceLock::from(places),
            unread: AtomicUsize::new(0),
            untyped: AtomicUsize::new(0),
            total: total_lock,
        }))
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
    let parent = folder_prefix(path);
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
        crate::process::cap_parallelism();
        (0..found.len()).into_par_iter().map(build).collect()
    };
    if let Some(error) = failure {
        let mut entry = Entry::unlisted(path.join("<unreadable>"));
        entry.set_error(Some(error.to_string().into()));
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

    fn assert_entries_match(actual: &Entries, expected: &Entries) {
        assert_eq!(actual.len(), expected.len());
        assert!(actual.detailed() && actual.typed());
        assert_eq!(actual.total(), expected.total());
        for i in 0..expected.len() {
            let direct = &expected[i];
            let found = actual
                .find(&direct.path())
                .unwrap_or_else(|| panic!("missing {:?}", direct.path()));
            assert_eq!(found.kind, direct.kind);
            assert_eq!(found.link_state, direct.link_state);
            assert_eq!(found.link_target(), direct.link_target());
            assert_eq!(found.raw_name(), direct.raw_name());
            assert_eq!(found.hidden, direct.hidden);
            assert_eq!(found.backup, direct.backup);
            assert_eq!(found.mime(), direct.mime());
            assert_eq!(
                (found.size, found.modified, found.created, found.mode),
                (direct.size, direct.modified, direct.created, direct.mode)
            );
            assert_eq!(
                (found.uid, found.gid, found.nlink, found.inode, found.dev),
                (
                    direct.uid,
                    direct.gid,
                    direct.nlink,
                    direct.inode,
                    direct.dev
                )
            );
        }
        let keys = actual.keys();
        let places = actual.index();
        assert_eq!(places.len(), actual.len());
        for pair in places.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            assert!((keys[a as usize], a) < (keys[b as usize], b));
        }
    }

    #[test]
    fn incremental_patch_matches_full_listing_for_create_modify_rename_delete() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for i in 0..16 {
            std::fs::write(root.join(format!("file-{i:02}.txt")), vec![b'a'; i + 1]).unwrap();
        }
        let opts = ListOptions::default();
        let location = Location::local(root);
        let initial = list(&location, opts.clone()).entries;
        initial.index();
        initial.total();

        std::fs::write(root.join("created.md"), b"hello world").unwrap();
        let after_create = initial
            .patch(root, &[OsString::from("created.md")], &opts, |_| true)
            .unwrap();
        assert_entries_match(&after_create, &list(&location, opts.clone()).entries);

        let untouched_ptr = after_create.find(&root.join("file-03.txt")).unwrap();
        assert!(untouched_ptr.has_details() && untouched_ptr.has_mime());

        let mod_path = root.join("file-05.txt");
        std::fs::write(&mod_path, vec![b'z'; 1024]).unwrap();
        let file = std::fs::File::open(&mod_path).unwrap();
        file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000))
            .unwrap();
        drop(file);
        let after_modify = after_create
            .patch(root, &[OsString::from("file-05.txt")], &opts, |_| true)
            .unwrap();
        assert_entries_match(&after_modify, &list(&location, opts.clone()).entries);

        std::fs::rename(root.join("file-02.txt"), root.join("renamed.txt")).unwrap();
        let after_rename = after_modify
            .patch(
                root,
                &[OsString::from("file-02.txt"), OsString::from("renamed.txt")],
                &opts,
                |_| true,
            )
            .unwrap();
        assert!(after_rename.find(&root.join("file-02.txt")).is_none());
        assert_entries_match(&after_rename, &list(&location, opts.clone()).entries);

        std::fs::remove_file(root.join("file-00.txt")).unwrap();
        let after_delete = after_rename
            .patch(root, &[OsString::from("file-00.txt")], &opts, |_| true)
            .unwrap();
        assert!(after_delete.find(&root.join("file-00.txt")).is_none());
        assert_entries_match(&after_delete, &list(&location, opts).entries);
    }

    #[test]
    fn a_batch_of_renames_at_the_limit_keeps_raw_names_and_positions() {
        use std::os::unix::ffi::OsStringExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let location = Location::local(root);
        let opts = ListOptions::default();
        for i in 0..INCREMENTAL_LIMIT {
            std::fs::write(root.join(i.to_string()), i.to_string()).unwrap();
        }
        let base = list(&location, opts.clone()).entries;
        base.total();
        let mut changed = Vec::new();
        for i in (0..INCREMENTAL_LIMIT).step_by(2) {
            let old = OsString::from(i.to_string());
            let mut new = OsString::from_vec(vec![0xff]);
            new.push(&old);
            std::fs::rename(root.join(&old), root.join(&new)).unwrap();
            changed.extend([old, new]);
        }
        let patched = base.patch(root, &changed, &opts, |_| true).unwrap();
        assert_entries_match(&patched, &list(&location, opts).entries);
    }

    #[test]
    fn incremental_patch_handles_symlinks_permissions_and_dotfiles() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("seed.txt"), b"seed").unwrap();
        std::fs::create_dir(root.join("target_dir")).unwrap();
        let opts_hidden = everything();
        let opts_no_hidden = ListOptions::default();
        let location = Location::local(root);

        let base_hidden = list(&location, opts_hidden.clone()).entries;
        base_hidden.index();
        base_hidden.total();
        let base_no_hidden = list(&location, opts_no_hidden.clone()).entries;
        base_no_hidden.index();
        base_no_hidden.total();

        std::os::unix::fs::symlink("missing_target", root.join("broken_link")).unwrap();
        std::os::unix::fs::symlink("target_dir", root.join("dir_link")).unwrap();
        let locked = root.join("locked.txt");
        std::fs::write(&locked, b"secret").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let dotfile = root.join(".secret");
        std::fs::write(&dotfile, b"hidden").unwrap();

        let names = vec![
            OsString::from("broken_link"),
            OsString::from("dir_link"),
            OsString::from("locked.txt"),
            OsString::from(".secret"),
        ];

        let patched_hidden = base_hidden
            .patch(root, &names, &opts_hidden, |_| true)
            .unwrap();
        assert_entries_match(
            &patched_hidden,
            &list(&location, opts_hidden.clone()).entries,
        );
        assert_eq!(
            patched_hidden
                .find(&root.join("broken_link"))
                .unwrap()
                .link_state,
            crate::entry::LinkState::Missing
        );
        assert_eq!(
            patched_hidden
                .find(&root.join("dir_link"))
                .unwrap()
                .link_state,
            crate::entry::LinkState::Folder
        );
        assert!(patched_hidden.find(&dotfile).is_some());

        let patched_no_hidden = base_no_hidden
            .patch(root, &names, &opts_no_hidden, |_| true)
            .unwrap();
        assert_entries_match(&patched_no_hidden, &list(&location, opts_no_hidden).entries);
        assert!(patched_no_hidden.find(&dotfile).is_none());

        let _ = std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644));
    }

    #[test]
    fn a_link_tracks_its_target_even_when_only_the_target_changed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let location = Location::local(root);
        let opts = ListOptions::default();
        let target = root.join(".target");
        std::os::unix::fs::symlink(".target", root.join("link")).unwrap();
        let base = list(&location, opts.clone()).entries;
        let changed = [OsString::from(".target")];
        std::fs::create_dir(&target).unwrap();
        let live = base.patch(root, &changed, &opts, |_| true).unwrap();
        assert_entries_match(&live, &list(&location, opts.clone()).entries);
        std::fs::remove_dir(target).unwrap();
        let broken = live.patch(root, &changed, &opts, |_| true).unwrap();
        assert_entries_match(&broken, &list(&location, opts).entries);
    }

    #[test]
    fn incremental_patch_falls_back_above_limit_and_on_bad_conditions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("a.txt"), b"a").unwrap();
        let opts = ListOptions::default();
        let base = list(&Location::local(root), opts.clone()).entries;
        base.index();

        let too_many: Vec<OsString> = (0..=INCREMENTAL_LIMIT)
            .map(|i| OsString::from(format!("f{i}.txt")))
            .collect();
        assert!(base.patch(root, &too_many, &opts, |_| true).is_none());
        assert!(base.patch(root, &[], &opts, |_| true).is_none());
        assert!(
            base.patch(root, &[OsString::from("..")], &opts, |_| true)
                .is_none()
        );
        assert!(
            base.patch(root, &[OsString::from("sub/a")], &opts, |_| true)
                .is_none()
        );

        let incomplete =
            Entries::from(names(&Location::local(root), opts.clone()).unwrap().entries);
        let incomplete = Arc::new(incomplete);
        assert!(
            incomplete
                .patch(root, &[OsString::from("a.txt")], &opts, |_| { true })
                .is_none()
        );
    }

    #[test]
    fn incremental_patch_no_op_returns_same_arc_and_respects_filter() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("keep.txt"), b"keep").unwrap();
        let opts = ListOptions::default();
        let location = Location::local(root);
        let base = list(&location, opts.clone()).entries;
        base.index();

        let unchanged = base
            .patch(root, &[OsString::from(".ignored")], &opts, |_| true)
            .unwrap();
        assert!(Arc::ptr_eq(&base, &unchanged));

        std::fs::write(root.join("skip.bin"), b"skip").unwrap();
        let filtered = base
            .patch(root, &[OsString::from("skip.bin")], &opts, |e| {
                e.name.ends_with(".txt")
            })
            .unwrap();
        assert!(filtered.find(&root.join("skip.bin")).is_none());
        assert_eq!(filtered.len(), 1);
    }

    #[test]
    fn incremental_patch_handles_file_replaced_by_dir_and_delete_then_recreate() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let target = root.join("item");
        std::fs::write(&target, b"file").unwrap();
        std::fs::write(root.join("other"), b"other").unwrap();
        let opts = ListOptions::default();
        let location = Location::local(root);
        let base = list(&location, opts.clone()).entries;
        base.index();
        base.total();

        std::fs::remove_file(&target).unwrap();
        std::fs::create_dir(&target).unwrap();
        let patched = base
            .patch(root, &[OsString::from("item")], &opts, |_| true)
            .unwrap();
        assert!(patched.find(&target).unwrap().is_dir());
        assert_entries_match(&patched, &list(&location, opts).entries);
    }
}
