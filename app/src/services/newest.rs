use std::collections::HashMap;

use parking_lot::Mutex;

use super::{Services, busy::Busy, guarded};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Lane {
    Details,
    Media,
    Page,
    Player,
    Suggestions,
}

type Work = Box<dyn FnOnce() + Send>;

#[derive(Default)]
pub struct Newest {
    waiting: Mutex<HashMap<(u64, Lane), Option<Work>>>,
}

impl Newest {
    fn claim(&self, key: (u64, Lane), work: Work) -> Option<Work> {
        let replaced = {
            let mut waiting = self.waiting.lock();
            match waiting.get_mut(&key) {
                Some(next) => next.replace(work),
                None => {
                    waiting.insert(key, None);
                    return Some(work);
                }
            }
        };
        drop(replaced);
        None
    }

    fn next(&self, key: (u64, Lane)) -> Option<Work> {
        let mut waiting = self.waiting.lock();
        let work = waiting.get_mut(&key).and_then(Option::take);
        if work.is_none() {
            waiting.remove(&key);
        }
        work
    }
}

impl Services {
    pub fn newest(&self, window: u64, lane: Lane, work: impl FnOnce() + Send + 'static) {
        let key = (window, lane);
        let busy = Busy::on(window);
        let work = move || {
            let _busy = busy.begin();
            work();
        };
        let Some(first) = self.newest.claim(key, Box::new(work)) else {
            return;
        };
        let services = self.shared();
        self.background(move || {
            let mut next = Some(first);
            while let Some(work) = next {
                let _ = guarded(work);
                next = services.newest.next(key);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_latest_waiting_work_survives() {
        let lanes = Newest::default();
        let ran = std::sync::Arc::new(Mutex::new(Vec::new()));
        let step = |name: &'static str| -> Work {
            let ran = ran.clone();
            Box::new(move || ran.lock().push(name))
        };
        let key = (1, Lane::Page);
        let first = lanes.claim(key, step("first")).unwrap();
        assert!(lanes.claim(key, step("passed over")).is_none());
        assert!(lanes.claim(key, step("latest")).is_none());
        let other = lanes.claim((2, Lane::Page), step("other window"));
        first();
        other.unwrap()();
        lanes.next(key).unwrap()();
        assert!(lanes.next(key).is_none());
        assert_eq!(*ran.lock(), ["first", "other window", "latest"]);
        assert!(lanes.claim(key, step("again")).is_some());
    }
}
