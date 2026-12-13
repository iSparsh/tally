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

const VOLUMES: [(&str, &str, &str); 4] = [
    ("/dev/tear-a", "/media/tear/a", "/media/tear"),
    ("/dev/tear-b", "/run/tear/b", "/run/tear"),
    (
        "sftp://tear.invalid/a/",
        "sftp://tear.invalid/a/",
        "sftp://tear.invalid/",
    ),
    (
        "smb://tear.invalid/b/",
        "smb://tear.invalid/b/",
        "smb://tear.invalid/",
    ),
];
const ROOTLESS: &str = "/dev/tear-rootless";

#[derive(Clone, Copy, Debug, Arbitrary)]
enum Place {
    Home,
    Inside(#[arbitrary(with = gens::usize_range(0..=3))] usize),
    Exact(#[arbitrary(with = gens::usize_range(0..=3))] usize),
    Sibling(#[arbitrary(with = gens::usize_range(0..=3))] usize),
}

impl Place {
    fn path(self) -> PathBuf {
        let root = |i: usize| VOLUMES[i].1.trim_end_matches('/');
        match self {
            Self::Home => "/home/tear/x".into(),
            Self::Inside(i) => format!("{}/x", root(i)).into(),
            Self::Exact(i) => VOLUMES[i].1.into(),
            Self::Sibling(i) => format!("{}-old/x", root(i)).into(),
        }
    }

    fn on(self, volume: usize) -> bool {
        matches!(self, Self::Inside(i) | Self::Exact(i) if i == volume)
    }
}

#[derive(Clone, Copy, Debug, Arbitrary)]
enum Scope {
    Unknown,
    History,
    Copy { from: Place, to: Place },
    Trash(Place),
}

impl Scope {
    fn operation(self) -> Option<Operation> {
        match self {
            Self::Unknown => None,
            Self::History => Some(Operation::History {
                action: tally_core::operations::HistoryAction::Rename { pairs: Vec::new() },
                direction: HistoryDirection::Undo,
            }),
            Self::Copy { from, to } => Some(Operation::Copy {
                paths: vec![from.path()],
                dest: to.path(),
            }),
            Self::Trash(place) => Some(Operation::Trash {
                paths: vec![place.path()],
            }),
        }
    }

    fn relevant(self, volume: Option<usize>) -> bool {
        match (self, volume) {
            (Self::Unknown | Self::History, _) | (_, None) => true,
            (Self::Copy { from, to }, Some(v)) => from.on(v) || to.on(v),
            (Self::Trash(place), Some(v)) => place.on(v),
        }
    }
}

#[derive(Clone, Debug, Arbitrary)]
enum Event {
    Reserve(#[arbitrary(with = gens::usize_range(0..=4))] usize),
    #[arbitrary(weight = 2)]
    Submit(Scope),
    #[arbitrary(weight = 2)]
    Fail(#[arbitrary(with = gens::usize_range(0..=2))] usize),
    Probe(Scope),
    #[arbitrary(weight = 2)]
    Start(#[arbitrary(with = gens::usize_range(0..=4))] usize),
}

struct Live {
    id: u64,
    labels: Vec<String>,
}

fn volume_key(volume: usize) -> &'static Path {
    Path::new(VOLUMES.get(volume).map_or(ROOTLESS, |v| v.0))
}

fn volume_root(volume: usize) -> Option<PathBuf> {
    VOLUMES.get(volume).map(|v| PathBuf::from(v.1))
}

#[tear_pbt::test]
fn failed_work_blocks_only_later_removals_it_could_have_touched() {
    let earlier = gens::vec(Scope::arbitrary().map(Event::Submit), 1..=3);
    let waiting = gens::vec(gens::usize_range(0..=4).map(Event::Reserve), 1..=3);
    let later = gens::vec(Event::arbitrary(), 1..=10);
    property(
        (earlier, waiting, later),
        |cx, (earlier, waiting, later)| {
            let mut pending = Removals::default();
            let mut live: [Option<Live>; 5] = Default::default();
            let mut running: Vec<(u64, Scope)> = Vec::new();
            let mut next = 1;
            for event in earlier.into_iter().chain(waiting).chain(later) {
                match event {
                    Event::Reserve(volume) => {
                        let id = next;
                        next += 1;
                        if pending.reserve(volume_key(volume), volume_root(volume), id, 1) {
                            live[volume] = Some(Live {
                                id,
                                labels: Vec::new(),
                            });
                        }
                    }
                    Event::Submit(scope) => {
                        running.push((next, scope));
                        next += 1;
                    }
                    Event::Fail(pick) => {
                        if running.is_empty() {
                            continue;
                        }
                        let (id, scope) = running.remove(pick % running.len());
                        let label = if id % 3 == 0 {
                            String::new()
                        } else {
                            format!("Job {id}")
                        };
                        let operation = scope.operation();
                        pending.block(id, operation.as_ref(), &label);
                        for (volume, ticket) in live.iter_mut().enumerate() {
                            let Some(ticket) = ticket else { continue };
                            let rooted = (volume < VOLUMES.len()).then_some(volume);
                            if ticket.id < id {
                                continue;
                            }
                            cx.collect(if scope.relevant(rooted) {
                                "older-failure-relevant"
                            } else {
                                "older-failure-unrelated"
                            });
                            if scope.relevant(rooted) {
                                ticket.labels.push(if label.is_empty() {
                                    "A file operation".into()
                                } else {
                                    label.clone()
                                });
                            }
                        }
                    }
                    Event::Probe(scope) => {
                        let Some(operation) = scope.operation() else {
                            continue;
                        };
                        let expected = (0..VOLUMES.len())
                            .any(|v| live[v].is_some() && scope.relevant(Some(v)));
                        cx.collect(if expected { "conflict" } else { "clear" });
                        prop_assert_eq!(pending.conflicts(&operation), expected, "conflicts");
                    }
                    Event::Start(volume) => {
                        let Some(ticket) = live[volume].take() else {
                            continue;
                        };
                        let started = pending.start(volume_key(volume), ticket.id);
                        let Some(blocked) = started else {
                            prop_assert!(false, "live ticket refused to start");
                            continue;
                        };
                        prop_assert_eq!(blocked.is_some(), !ticket.labels.is_empty(), "blocked");
                        if let Some(reason) = &blocked {
                            cx.collect("blocked");
                            prop_assert!(
                                ticket
                                    .labels
                                    .iter()
                                    .any(|label| reason.starts_with(&format!("{label} "))),
                                "blocked-names-failed-job"
                            );
                        } else {
                            cx.collect("authorized");
                        }
                        let mut contacted = false;
                        let result = perform(blocked.clone(), || {
                            contacted = true;
                            Ok(())
                        });
                        prop_assert_eq!(contacted, blocked.is_none(), "guard-contacts-backend");
                        prop_assert_eq!(result.err(), blocked, "guard-result");
                        pending.0.remove(volume_key(volume));
                    }
                }
            }
        },
    )
    .check();
}
