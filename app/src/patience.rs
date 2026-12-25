use std::time::{Duration, Instant};

pub const PATIENCE: Duration = Duration::from_secs(90);
pub const REST: Duration = Duration::from_millis(2);

pub fn wait(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < deadline, "waited too long for {what}");
        std::thread::sleep(REST);
    }
}

pub fn wait_shown(what: &str, mut quiet_after_a_frame: impl FnMut() -> bool) {
    let mut before = false;
    wait(what, || {
        let now = quiet_after_a_frame();
        std::mem::replace(&mut before, now) && now
    });
}
