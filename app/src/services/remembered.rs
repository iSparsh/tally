use super::*;
use std::sync::LazyLock;

const LIMIT: usize = 1024;

pub static WRITABLE: Remembered<bool> = Remembered::new(operations::can_write_into, 2);
pub static CHANGEABLE: Remembered<bool> = Remembered::new(tally_core::mounts::takes_changes, 2);
pub static FREE_SPACE: Remembered<Option<u64>> =
    Remembered::new(|path| tally_core::mounts::capacity(path).1, 2);
pub static DEVICE: Remembered<Option<u64>> = Remembered::new(device_of, 5);
pub static IS_FOLDER: Remembered<bool> = Remembered::new(Path::is_dir, 5);

fn device_of(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    if operations::is_remote(path) {
        return None;
    }
    path.metadata().ok().map(|meta| meta.dev())
}

struct Known<T> {
    at: Instant,
    asked: bool,
    value: Option<T>,
}

pub struct Remembered<T: 'static> {
    known: LazyLock<Mutex<HashMap<PathBuf, Known<T>>>>,
    read: fn(&Path) -> T,
    fresh: Duration,
}

impl<T: Copy + PartialEq + Send + 'static> Remembered<T> {
    const fn new(read: fn(&Path) -> T, seconds: u64) -> Self {
        Self {
            known: LazyLock::new(Mutex::default),
            read,
            fresh: Duration::from_secs(seconds),
        }
    }

    pub fn learn(&self, path: &Path) -> T {
        let value = (self.read)(path);
        let mut known = self.known.lock();
        if known.len() >= LIMIT {
            known.retain(|_, item| item.at.elapsed() < self.fresh);
        }
        known.insert(
            path.to_path_buf(),
            Known {
                at: Instant::now(),
                asked: false,
                value: Some(value),
            },
        );
        value
    }

    pub fn get(&'static self, path: &Path) -> Option<T> {
        let mut known = self.known.lock();
        let previous = match known.get_mut(path) {
            Some(item) if item.asked || item.at.elapsed() < self.fresh => return item.value,
            Some(item) => {
                item.asked = true;
                item.value
            }
            None => {
                known.insert(
                    path.to_path_buf(),
                    Known {
                        at: Instant::now(),
                        asked: true,
                        value: None,
                    },
                );
                None
            }
        };
        drop(known);
        let path = path.to_path_buf();
        detached(move || {
            if previous != Some(self.learn(&path))
                && let Some(services) = SERVICES.get()
            {
                services.wake();
            }
        });
        previous
    }

    pub fn expire(&self) {
        let old = Instant::now() - self.fresh;
        for item in self.known.lock().values_mut() {
            item.at = item.at.min(old);
        }
    }
}
