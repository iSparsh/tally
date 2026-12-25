use std::os::fd::OwnedFd;

use zbus::blocking::{Connection, Proxy};

use super::*;

const NAME: &str = "org.freedesktop.login1";
const PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";
const WHAT: &str = "sleep";
const WHO: &str = "Tally";
const WHY: &str = "Files are being moved";
const MODE: &str = "block";

#[derive(Default)]
pub(super) struct Awake {
    windows: HashSet<u64>,
    held: Option<OwnedFd>,
}

impl Services {
    pub fn stay_awake(&self, window: u64, wanted: bool) {
        let mut awake = self.awake.lock();
        let first = awake.windows.is_empty();
        let changed = if wanted {
            awake.windows.insert(window)
        } else {
            awake.windows.remove(&window)
        };
        if !changed {
            return;
        }
        if awake.windows.is_empty() {
            awake.held = None;
        }
        if !first {
            return;
        }
        drop(awake);
        let services = self.shared();
        self.background(move || match hold() {
            Ok(held) => {
                let mut awake = services.awake.lock();
                if !awake.windows.is_empty() {
                    awake.held = Some(held);
                }
            }
            Err(error) => tracing::debug!("holding off sleep: {error}"),
        });
    }
}

pub fn hold() -> zbus::Result<OwnedFd> {
    let bus = Connection::system()?;
    let held: zbus::zvariant::OwnedFd =
        Proxy::new(&bus, NAME, PATH, MANAGER)?.call("Inhibit", &(WHAT, WHO, WHY, MODE))?;
    Ok(held.into())
}
