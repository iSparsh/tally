use super::*;
use parking_lot::Condvar;

const RELEASE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Default)]
pub(super) struct Readers {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    active: HashMap<u64, Reader>,
    removing: Option<PathBuf>,
}

struct Reader {
    path: PathBuf,
    cancel: Option<Arc<AtomicBool>>,
}

pub(super) struct Lease<'a> {
    readers: &'a Readers,
    id: u64,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let mut state = self.readers.state.lock();
        state.active.remove(&self.id);
        if state.removing.is_some() {
            self.readers.changed.notify_one();
        }
    }
}

pub(super) struct Exclusive<'a>(&'a Readers);

impl Drop for Exclusive<'_> {
    fn drop(&mut self) {
        self.0.state.lock().removing = None;
    }
}

fn matches_root(root: &Path, path: &Path) -> bool {
    if root.is_absolute() {
        path.starts_with(root)
    } else {
        tally_core::mounts::root_covers(&root.to_string_lossy(), &path.to_string_lossy())
    }
}

impl Readers {
    pub(super) fn enter(
        &self,
        path: &Path,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<Lease<'_>, String> {
        let mut state = self.state.lock();
        if state
            .removing
            .as_deref()
            .is_some_and(|root| matches_root(root, path))
        {
            return Err("The volume is being removed".into());
        }
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        state.active.insert(
            id,
            Reader {
                path: path.to_owned(),
                cancel,
            },
        );
        Ok(Lease { readers: self, id })
    }

    pub(super) fn release(&self, root: &Path) -> Result<Exclusive<'_>, String> {
        let mut state = self.state.lock();
        state.removing = Some(root.to_owned());
        for reader in state.active.values() {
            if let Some(cancel) = &reader.cancel
                && matches_root(root, &reader.path)
            {
                cancel.store(true, Ordering::Release);
            }
        }
        let deadline = Instant::now() + RELEASE_TIMEOUT;
        while state
            .active
            .values()
            .any(|reader| matches_root(root, &reader.path))
        {
            if Instant::now() >= deadline {
                state.removing = None;
                return Err(
                    "Tally is still reading this volume. Close previews or searches and try again."
                        .into(),
                );
            }
            self.changed.wait_until(&mut state, deadline);
        }
        Ok(Exclusive(self))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removal_cancels_matching_scans_and_waits_for_reader_exit() {
        let readers = Readers::default();
        let root = Path::new("/media/usb");
        let cancel = Arc::new(AtomicBool::new(false));
        let scan = readers
            .enter(&root.join("photos"), Some(cancel.clone()))
            .unwrap();
        let other = Arc::new(AtomicBool::new(false));
        let _unrelated = readers
            .enter(Path::new("/media/usb2"), Some(other.clone()))
            .unwrap();
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| readers.release(root));
            let deadline = Instant::now() + Duration::from_secs(3);
            while !cancel.load(Ordering::Acquire) {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
            assert!(!worker.is_finished());
            assert!(readers.enter(root, None).is_err());
            drop(scan);
            let exclusive = worker.join().unwrap().unwrap();
            assert!(!other.load(Ordering::Acquire));
            assert!(readers.enter(root, None).is_err());
            drop(exclusive);
            assert!(readers.enter(root, None).is_ok());
        });
    }
}
