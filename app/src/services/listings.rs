use super::*;
use crossbeam_channel::Receiver;
use std::ffi::OsString;
use tally_core::arrange::{Arrange, Arrangement};
use tally_core::listing::{Entries, Listing, Names};

const FIRST_ROWS: usize = 64;
const FIRST_BUDGET: Duration = Duration::from_millis(8);
const WHOLE_BELOW: usize = 1024;
const WANTED_LIMIT: usize = 4096;

pub struct ListingPatch {
    pub base: Arc<Entries>,
    pub names: Vec<OsString>,
}

pub struct ListRequest {
    pub window: u64,
    pub pane: u64,
    pub generation: u64,
    pub location: Location,
    pub opts: ListOptions,
    pub filter: Option<Arc<crate::state::ChooserFilter>>,
    pub how: Arrange,
    pub whole: bool,
    pub patch: Option<ListingPatch>,
}

#[derive(Debug, Default)]
pub struct Reply {
    pub shown: Option<Arrangement>,
    pub wanted: Option<Sender<u32>>,
    pub missing: bool,
}

pub(super) type Listings = Mutex<HashMap<u64, (u64, Arc<AtomicBool>)>>;

pub fn location_exists(location: &Location) -> bool {
    match location {
        Location::Local(path) => path.is_dir(),
        Location::Archive(archive) => archive.source.is_file(),
        _ => true,
    }
}

pub fn resolve(location: Location, browse_archives: bool) -> (Location, Option<PathBuf>) {
    let Location::Local(path) = &location else {
        return (location, None);
    };
    if !path.is_file() {
        return (location, None);
    }
    if browse_archives && archive::recognise(path).is_some() {
        let archive = ArchiveLocation {
            source: path.clone(),
            inner: Vec::new(),
        };
        return (Location::Archive(archive), None);
    }
    let parent = path.parent().unwrap_or(Path::new("/")).to_path_buf();
    (Location::local(parent), Some(path.clone()))
}

fn reader_path(location: &Location) -> Option<&Path> {
    match location {
        Location::Local(path) => Some(path),
        Location::Remote { uri, .. } => Some(Path::new(uri)),
        Location::Archive(archive) => Some(&archive.source),
        Location::Recent | Location::Trash | Location::Network => None,
    }
}

struct Origin {
    uri: String,
    window: u64,
}

impl Origin {
    fn note(location: &Location, window: u64) -> Option<Self> {
        if !location.is_remote() {
            return None;
        }
        let uri = location.uri();
        crate::auth::note_origin(&uri, window);
        Some(Self { uri, window })
    }
}

impl Drop for Origin {
    fn drop(&mut self) {
        crate::auth::clear_origin(&self.uri, self.window);
    }
}

impl Services {
    pub fn start_listing(&self, request: ListRequest) {
        let cancel = Arc::new(AtomicBool::new(false));
        let owner = (request.window, cancel.clone());
        if let Some((_, previous)) = self.listings.lock().insert(request.pane, owner) {
            previous.store(true, Ordering::Release);
        }
        let services = self.shared();
        let busy = Busy::on(request.window);
        std::thread::Builder::new()
            .name("tally-list".into())
            .spawn(move || {
                let _busy = busy.begin();
                if let Err(error) = guarded(|| services.run_listing(&request, &cancel)) {
                    services.fail_listing(&request, &cancel, error, false);
                }
                services
                    .listings
                    .lock()
                    .retain(|_, (_, held)| !Arc::ptr_eq(held, &cancel));
            })
            .ok();
    }

    pub fn cancel_listing(&self, pane: u64) {
        self.leave(pane);
        if let Some((_, cancel)) = self.listings.lock().remove(&pane) {
            cancel.store(true, Ordering::Release);
        }
    }

    pub(super) fn cancel_listings(&self, window: u64) {
        self.listings.lock().retain(|_, (owner, cancel)| {
            if *owner == window {
                cancel.store(true, Ordering::Release);
            }
            *owner != window
        });
    }

    fn superseded(&self, request: &ListRequest, cancel: &Arc<AtomicBool>) -> bool {
        !self
            .listings
            .lock()
            .get(&request.pane)
            .is_some_and(|(_, held)| Arc::ptr_eq(held, cancel))
    }

    fn deliver(
        &self,
        request: &ListRequest,
        cancel: &Arc<AtomicBool>,
        listing: Listing,
        reply: Reply,
    ) {
        if !self.superseded(request, cancel) {
            self.push(
                request.window,
                Event::Listed {
                    pane: request.pane,
                    generation: request.generation,
                    listing,
                    reply,
                },
            );
        }
    }

    fn fail_listing(
        &self,
        request: &ListRequest,
        cancel: &Arc<AtomicBool>,
        error: String,
        missing: bool,
    ) {
        let mut listing = Listing::empty(request.location.clone());
        listing.error = Some(error);
        let reply = Reply {
            missing,
            ..Default::default()
        };
        self.deliver(request, cancel, listing, reply);
    }

    fn read_names(
        &self,
        request: &ListRequest,
        cancel: &Arc<AtomicBool>,
    ) -> Result<Names, Option<String>> {
        let location = &request.location;
        let read = tally_core::listing::names(location, request.opts.clone());
        let mut names = match read {
            Ok(names) => names,
            Err(error) => {
                let browse = self.config.read().general.browse_archives;
                let (target, select) = resolve(location.clone(), browse);
                if &target == location {
                    return Err(Some(error.to_string()));
                }
                if !self.superseded(request, cancel) {
                    self.push(
                        request.window,
                        Event::Redirected {
                            pane: request.pane,
                            generation: request.generation,
                            location: target,
                            select,
                        },
                    );
                }
                return Err(None);
            }
        };
        if location.is_recent() {
            let folders = self.state.lock().recent_folders();
            tally_core::recent::merge_folders(&mut names.entries, folders);
        }
        if let Some(filter) = &request.filter {
            names.entries.retain(|entry| filter.allows(entry));
        }
        Ok(names)
    }

    fn run_listing(&self, request: &ListRequest, cancel: &Arc<AtomicBool>) {
        let entered = reader_path(&request.location)
            .map(|path| self.readers.enter(path, Some(cancel.clone())))
            .transpose();
        let _lease = match entered {
            Ok(lease) => lease,
            Err(error) => return self.fail_listing(request, cancel, error, false),
        };
        let patched = match (&request.location, &request.patch) {
            (Location::Local(path), Some(patch)) => {
                patch
                    .base
                    .patch(path, &patch.names, &request.opts, |entry| {
                        request
                            .filter
                            .as_ref()
                            .is_none_or(|filter| filter.allows(entry))
                    })
            }
            _ => None,
        };
        let (entries, folder) = if let Some(entries) = patched {
            (entries, None)
        } else {
            let _origin = Origin::note(&request.location, request.window);
            match self.read_names(request, cancel) {
                Ok(names) => (Arc::new(Entries::from(names.entries)), names.folder),
                Err(Some(error)) => {
                    let missing = !location_exists(&request.location);
                    return self.fail_listing(request, cancel, error, missing);
                }
                Err(None) => return,
            }
        };
        if let Location::Local(path) = &request.location {
            WRITABLE.learn(path);
            FREE_SPACE.learn(path);
            DEVICE.learn(path);
        } else if let Some(folder) = request.location.transfer_destination() {
            WRITABLE.get(&folder);
        }
        if cancel.load(Ordering::Acquire) {
            return;
        }
        entries.index();
        let listing = Listing {
            location: request.location.clone(),
            entries: entries.clone(),
            error: None,
        };
        if request.whole || !request.how.ready(&entries) {
            if !entries.detailed() || !entries.typed() {
                entries.fill(folder.as_ref(), &crossbeam_channel::never(), cancel, || ());
            }
            entries.total();
            if !self.superseded(request, cancel) {
                let reply = Reply {
                    shown: Some(request.how.clone().apply(&entries)),
                    ..Default::default()
                };
                self.deliver(request, cancel, listing, reply);
            }
            return;
        }
        let shown = request.how.clone().apply(&entries);
        let first = if entries.len() <= WHOLE_BELOW {
            entries.len()
        } else {
            FIRST_ROWS
        };
        let started = Instant::now();
        let read = shown
            .order
            .iter()
            .take(first)
            .take_while(|_| started.elapsed() < FIRST_BUDGET && !cancel.load(Ordering::Acquire))
            .map(|&row| entries.read(row, folder.as_ref()))
            .count();
        let complete = read == entries.len();
        let (wanted, wants) = crossbeam_channel::bounded(WANTED_LIMIT);
        if complete {
            entries.settle();
            entries.total();
        }
        let reply = Reply {
            shown: Some(shown),
            wanted: (!complete).then_some(wanted),
            missing: false,
        };
        self.deliver(request, cancel, listing, reply);
        if !complete {
            self.fill_listing(request, cancel, &entries, folder, &wants);
        }
    }

    fn fill_listing(
        &self,
        request: &ListRequest,
        cancel: &Arc<AtomicBool>,
        entries: &Entries,
        folder: Option<std::os::fd::OwnedFd>,
        wanted: &Receiver<u32>,
    ) {
        if !(entries.detailed() && entries.typed()) {
            let waker = self.wakers.lock().get(&request.window).cloned();
            entries.fill(folder.as_ref(), wanted, cancel, || {
                if let Some(waker) = &waker {
                    waker();
                }
            });
        }
        entries.total();
        if !self.superseded(request, cancel) {
            self.push(
                request.window,
                Event::Filled {
                    pane: request.pane,
                    generation: request.generation,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tally_core::entry::{GroupKey, Sort, SortKey};

    const FILES: usize = WHOLE_BELOW + 500;
    const WAIT: Duration = Duration::from_secs(10);

    fn first_reply(sort: Sort, folder: &Path) -> (Listing, Reply) {
        const WINDOW: u64 = u64::MAX;
        let services = Services::global();
        services.attach(WINDOW, Arc::new(|| {}));
        services.start_listing(ListRequest {
            window: WINDOW,
            pane: WINDOW,
            generation: 1,
            location: Location::local(folder),
            opts: Default::default(),
            filter: None,
            how: Arrange {
                filter: None,
                sort,
                group: GroupKey::None,
                ranked: false,
            },
            whole: false,
            patch: None,
        });
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            for event in services.drain(WINDOW) {
                if let Event::Listed { listing, reply, .. } = event {
                    return (listing, reply);
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("no listing arrived");
    }

    #[test]
    fn a_size_sort_is_right_the_first_time_it_shows() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..FILES {
            let file = std::fs::File::create(dir.path().join(format!("{i:05}"))).unwrap();
            file.set_len(((i * 7919) % FILES) as u64).unwrap();
        }
        let sort = Sort {
            key: SortKey::Size,
            ..Default::default()
        };
        let (listing, reply) = first_reply(sort, dir.path());
        let sizes: Vec<u64> = reply
            .shown
            .unwrap()
            .order
            .iter()
            .map(|&i| listing.entries[i].size)
            .collect();
        assert_eq!(sizes, (0..FILES as u64).collect::<Vec<_>>());
    }

    #[test]
    fn listing_patch_updates_and_falls_back_above_limit() {
        const WINDOW: u64 = u64::MAX - 1;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), b"alpha").unwrap();
        std::fs::write(dir.path().join("b.txt"), b"beta").unwrap();
        let location = Location::local(dir.path());
        let base = tally_core::listing::list(&location, Default::default()).entries;
        base.index();
        let services = Services::global();
        services.attach(WINDOW, Arc::new(|| {}));

        let send = |generation: u64, names: Vec<OsString>| {
            services.start_listing(ListRequest {
                window: WINDOW,
                pane: WINDOW,
                generation,
                location: location.clone(),
                opts: Default::default(),
                filter: None,
                how: Arrange {
                    filter: None,
                    sort: Sort::default(),
                    group: GroupKey::None,
                    ranked: false,
                },
                whole: true,
                patch: Some(ListingPatch {
                    base: base.clone(),
                    names,
                }),
            });
            let deadline = Instant::now() + WAIT;
            while Instant::now() < deadline {
                for event in services.drain(WINDOW) {
                    if let Event::Listed { listing, .. } = event {
                        return listing;
                    }
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            panic!("no listing arrived");
        };

        std::fs::write(dir.path().join("c.txt"), b"gamma").unwrap();
        let patched = send(1, vec![OsString::from("c.txt")]);
        assert!(patched.entries.find(&dir.path().join("c.txt")).is_some());
        assert_eq!(patched.entries.len(), 3);

        std::fs::write(dir.path().join("d.txt"), b"delta").unwrap();
        let overflow: Vec<OsString> = (0..=tally_core::listing::INCREMENTAL_LIMIT)
            .map(|i| OsString::from(format!("missing-{i}.txt")))
            .collect();
        let full = send(2, overflow);
        assert!(full.entries.find(&dir.path().join("d.txt")).is_some());
        assert_eq!(full.entries.len(), 4);
    }
}
