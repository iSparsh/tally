use super::*;
use tear_pbt::prelude::*;

const KEYS: [&str; 2] = ["/dev/tear-a", "/dev/tear-b"];
const ROOTS: [&str; 2] = ["/media/tear-a", "/media/tear-b"];

#[derive(Clone, Debug, Arbitrary)]
enum Step {
    #[arbitrary(weight = 2)]
    Reserve {
        #[arbitrary(with = gens::usize_range(0..=1))]
        key: usize,
        #[arbitrary(with = gens::u64_range(1..=2))]
        window: u64,
    },
    Cancel {
        #[arbitrary(with = gens::usize_range(0..=1))]
        key: usize,
    },
    #[arbitrary(weight = 3)]
    Start {
        #[arbitrary(with = gens::usize_range(0..=1))]
        key: usize,
        #[arbitrary(with = gens::usize_range(0..=3))]
        pick: usize,
    },
    Finish {
        #[arbitrary(with = gens::usize_range(0..=1))]
        key: usize,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Seen {
    id: u64,
    window: u64,
    started: bool,
}

#[tear_pbt::test]
fn only_the_live_request_for_a_key_starts_and_only_once() {
    property(gens::vec(Step::arbitrary(), 1..=10), |cx, steps| {
        let mut pending = Removals::default();
        let mut seen: [Option<Seen>; 2] = [None, None];
        let mut issued: Vec<(usize, u64)> = Vec::new();
        let mut next = 1;
        for step in steps {
            match step {
                Step::Reserve { key, window } => {
                    let id = next;
                    next += 1;
                    issued.push((key, id));
                    let root = Some(PathBuf::from(ROOTS[key]));
                    let reserved = pending.reserve(Path::new(KEYS[key]), root, id, window);
                    prop_assert_eq!(reserved, seen[key].is_none(), "reserve-free-key");
                    if reserved {
                        seen[key] = Some(Seen {
                            id,
                            window,
                            started: false,
                        });
                    }
                }
                Step::Cancel { key } => {
                    let cancelled = pending.cancel(Path::new(KEYS[key]));
                    let expected = seen[key].filter(|s| !s.started).map(|s| s.window);
                    prop_assert_eq!(cancelled, expected, "cancel-unstarted-only");
                    if cancelled.is_some() {
                        cx.collect("cancelled");
                        seen[key] = None;
                    }
                }
                Step::Start { key, pick } => {
                    let mine = issued.iter().rev().filter(|(k, _)| *k == key);
                    let other = issued.iter().rev().find(|(k, _)| *k != key);
                    let id = match pick {
                        3 => other.map_or(next, |(_, id)| *id),
                        _ => mine.map(|(_, id)| *id).nth(pick).unwrap_or(next),
                    };
                    let live = seen[key].is_some_and(|s| s.id == id && !s.started);
                    let replugged = issued.iter().filter(|(k, _)| *k == key).count() > 1;
                    cx.collect(match (live, replugged) {
                        (true, _) => "start-live",
                        (false, true) => "start-stale-after-replug",
                        (false, false) => "start-stale",
                    });
                    let started = pending.start(Path::new(KEYS[key]), id);
                    prop_assert_eq!(started.is_some(), live, "start-live-id-once");
                    if live {
                        prop_assert_eq!(started, Some(None), "start-unblocked");
                        if let Some(s) = seen[key].as_mut() {
                            s.started = true;
                        }
                    }
                }
                Step::Finish { key } => {
                    if seen[key].is_some_and(|s| s.started) {
                        pending.0.remove(Path::new(KEYS[key]));
                        seen[key] = None;
                    }
                }
            }
            for (key, expected) in KEYS.iter().zip(seen) {
                let observed = pending.0.get(Path::new(key)).map(|t| Seen {
                    id: t.id,
                    window: t.window,
                    started: t.started,
                });
                prop_assert_eq!(observed, expected, "ticket-matches-replies");
            }
        }
    })
    .check();
}
