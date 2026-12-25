#[cfg(test)]
use std::{collections::BTreeMap, time::Duration};

#[cfg(test)]
use parking_lot::Mutex;

#[cfg(test)]
pub const LAG: &str = "TALLY_TEST_LAG";

#[cfg(test)]
static RUNNING: Mutex<BTreeMap<u64, usize>> = Mutex::new(BTreeMap::new());

pub struct Busy(#[cfg(test)] u64);

#[cfg(not(test))]
impl Busy {
    pub fn on(_: u64) -> Self {
        Self()
    }

    pub fn begin(self) -> Self {
        self
    }
}

#[cfg(test)]
impl Busy {
    pub fn on(window: u64) -> Self {
        *RUNNING.lock().entry(window).or_default() += 1;
        Self(window)
    }

    pub fn begin(self) -> Self {
        use std::hash::BuildHasher;

        let lag = std::env::var(LAG).ok().and_then(|most| most.parse().ok());
        if let Some(most) = lag.filter(|most: &u64| *most > 0) {
            let any = std::hash::RandomState::new().hash_one(self.0);
            std::thread::sleep(Duration::from_millis(any % most));
        }
        self
    }

    pub fn is(window: u64) -> bool {
        RUNNING.lock().contains_key(&window)
    }
}

#[cfg(test)]
impl Drop for Busy {
    fn drop(&mut self) {
        let mut running = RUNNING.lock();
        if let Some(count) = running.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                running.remove(&self.0);
            }
        }
    }
}
