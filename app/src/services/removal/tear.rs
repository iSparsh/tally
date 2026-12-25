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
    .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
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
enum Pulse {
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
    let earlier = gens::vec(Scope::arbitrary().map(Pulse::Submit), 1..=3);
    let waiting = gens::vec(gens::usize_range(0..=4).map(Pulse::Reserve), 1..=3);
    let later = gens::vec(Pulse::arbitrary(), 1..=10);
    property(
        (earlier, waiting, later),
        |cx, (earlier, waiting, later)| {
            let mut pending = Removals::default();
            let mut live: [Option<Live>; 5] = Default::default();
            let mut running: Vec<(u64, Scope)> = Vec::new();
            let mut next = 1;
            for event in earlier.into_iter().chain(waiting).chain(later) {
                match event {
                    Pulse::Reserve(volume) => {
                        let id = next;
                        next += 1;
                        if pending.reserve(volume_key(volume), volume_root(volume), id, 1) {
                            live[volume] = Some(Live {
                                id,
                                labels: Vec::new(),
                            });
                        }
                    }
                    Pulse::Submit(scope) => {
                        running.push((next, scope));
                        next += 1;
                    }
                    Pulse::Fail(pick) => {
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
                    Pulse::Probe(scope) => {
                        let Some(operation) = scope.operation() else {
                            continue;
                        };
                        let expected = (0..VOLUMES.len())
                            .any(|v| live[v].is_some() && scope.relevant(Some(v)));
                        cx.collect(if expected { "conflict" } else { "clear" });
                        prop_assert_eq!(pending.conflicts(&operation), expected, "conflicts");
                    }
                    Pulse::Start(volume) => {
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
    .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
    .check();
}

const SHARES: [usize; 2] = [2, 3];
#[derive(Clone, Copy, Debug, Arbitrary)]
enum Outcome {
    Done,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, Arbitrary)]
enum Request {
    #[arbitrary(weight = 3)]
    Operation(Scope),
    #[arbitrary(weight = 2)]
    Remove(#[arbitrary(with = gens::usize_range(0..=1))] usize),
    Cancel(#[arbitrary(with = gens::usize_range(0..=1))] usize),
    #[arbitrary(weight = 3)]
    Work(Outcome),
}

struct Isolated {
    services: Arc<Services>,
    queue: crossbeam_channel::Receiver<Work>,
    _refresh: crossbeam_channel::Receiver<()>,
    _jobs: crossbeam_channel::Receiver<(Busy, Job)>,
    _sizes: crossbeam_channel::Receiver<(Busy, SizeJob)>,
}

fn isolated_services() -> Isolated {
    let (refresh, refresh_rx) = crossbeam_channel::bounded(1);
    let (jobs, jobs_rx) = crossbeam_channel::unbounded();
    let (sizes, sizes_rx) = crossbeam_channel::unbounded();
    let (operations, queue) = crossbeam_channel::unbounded();
    let services = Arc::new(Services {
        config: RwLock::new(Arc::new(Config::default())),
        state: Mutex::new(State::default()),
        saver: saver::Saver::new().0,
        listings: Default::default(),
        registry: Arc::new(Registry::new()),
        inboxes: Mutex::default(),
        windows: Mutex::default(),
        pending_activation: Mutex::new(None),
        choosers: ChooserLinks::default(),
        refresh,
        desktop: Default::default(),
        volume_roots: RwLock::new(SHARES.iter().filter_map(|&v| volume_root(v)).collect()),
        wakers: Mutex::default(),
        dirty: Mutex::default(),
        images: OnceLock::new(),
        frecency: OnceLock::new(),
        jobs,
        operations,
        joined: Mutex::default(),
        finding: Mutex::default(),
        removals: Mutex::default(),
        readers: Default::default(),
        thumb_pending: Mutex::default(),
        sizes,
        size_pending: Mutex::default(),
        visits: Mutex::default(),
        newest: Default::default(),
        palettes_opened: Default::default(),
        member_pending: Mutex::default(),
        closed: Mutex::default(),
        searches: Mutex::default(),
        palette_searches: Mutex::default(),
        palette_indexes: Mutex::default(),
        op_controls: Mutex::default(),
        claimed: Default::default(),
        away: AtomicBool::new(false),
        notice: Default::default(),
        awake: Default::default(),
        session: Default::default(),
        session_file: Default::default(),
        config_error: Default::default(),
        history: Mutex::default(),
        commands: Mutex::default(),
        plugins: RwLock::default(),
        bundled: parking_lot::RwLock::default(),
        plugins_io: Mutex::default(),
        plugins_gen: AtomicU64::new(0),
        plugin_cancels: Mutex::default(),
        nearby: nearby::NearbyServices::default(),
    });
    Isolated {
        services,
        queue,
        _refresh: refresh_rx,
        _jobs: jobs_rx,
        _sizes: sizes_rx,
    }
}

struct Waiting {
    id: u64,
    reasons: usize,
}

fn queue_property() {
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let trash = PathBuf::from(std::env::var_os("TALLY_TRASH_DIR").unwrap());
    assert!(home.starts_with(std::env::temp_dir()) && trash.starts_with(&home));
    assert!(SERVICES.get().is_none());
    let earlier = gens::vec(Scope::arbitrary().map(Request::Operation), 1..=3);
    let waiting = gens::vec(gens::usize_range(0..=1).map(Request::Remove), 1..=2);
    let later = gens::vec(Request::arbitrary(), 1..=12);
    property(
        (earlier, waiting, later),
        |cx, (earlier, waiting, later)| {
            let requests = earlier.into_iter().chain(waiting).chain(later);
            let world = isolated_services();
            let services = &world.services;
            let mut backlog: VecDeque<Work> = VecDeque::new();
            let mut waiting: [Option<Waiting>; 2] = [None, None];
            let mut scopes: HashMap<u64, Scope> = HashMap::new();
            for request in requests {
                match request {
                    Request::Operation(scope) => {
                        let Some(operation) = scope.operation() else {
                            continue;
                        };
                        let guarded = SHARES
                            .iter()
                            .zip(&waiting)
                            .any(|(&v, w)| w.is_some() && scope.relevant(Some(v)));
                        let id = services.submit_operation(1, operation);
                        backlog.extend(world.queue.try_iter());
                        let queued = backlog
                            .iter()
                            .any(|work| matches!(work, Work::Files(r) if r.id == id));
                        let refused = services.drain(1).iter().any(|event| {
                            matches!(event, Event::Op { id: done, event: OpEvent::Done { report } }
                            if *done == id && !report.ok())
                        });
                        cx.collect(if guarded {
                            "operation-refused"
                        } else {
                            "operation-queued"
                        });
                        prop_assert_eq!(queued, !guarded, "relevant-work-refused-while-waiting");
                        prop_assert_eq!(refused, guarded, "refusal-reported");
                        scopes.insert(id, scope);
                    }
                    Request::Remove(share) => {
                        let uri = VOLUMES[SHARES[share]].1;
                        let before = NEXT_ID.load(Ordering::Relaxed);
                        let accepted = services.submit_removal(1, Removal::Disconnect(uri.into()));
                        backlog.extend(world.queue.try_iter());
                        prop_assert_eq!(
                            accepted.is_ok(),
                            waiting[share].is_none(),
                            "one-removal-per-key"
                        );
                        if accepted.is_ok() {
                            let queued = backlog.iter().rev().find_map(|work| match work {
                                Work::Remove { id, request, .. }
                                    if request.key() == Path::new(uri) =>
                                {
                                    Some(*id)
                                }
                                _ => None,
                            });
                            prop_assert!(queued.is_some_and(|id| id >= before), "removal-queued");
                            waiting[share] = queued.map(|id| Waiting { id, reasons: 0 });
                        }
                    }
                    Request::Cancel(share) => {
                        let key = Path::new(VOLUMES[SHARES[share]].1);
                        let cancelled = services.cancel_removal(key);
                        prop_assert_eq!(cancelled, waiting[share].is_some(), "cancel-waiting");
                        let reported = services
                            .drain(1)
                            .iter()
                            .any(|event| matches!(event, Event::RemovalCancelled(k) if k == key));
                        prop_assert_eq!(reported, cancelled, "cancel-reported");
                        if cancelled {
                            cx.collect("cancelled");
                            waiting[share] = None;
                        }
                    }
                    Request::Work(outcome) => {
                        let Some(work) = backlog.pop_front() else {
                            continue;
                        };
                        match work {
                            Work::Files(request) => {
                                let scope = scopes[&request.id];
                                let report = OpReport {
                                    operation: "Copy".into(),
                                    failed: match outcome {
                                        Outcome::Failed => vec![(PathBuf::new(), "failed".into())],
                                        _ => Vec::new(),
                                    },
                                    cancelled: matches!(outcome, Outcome::Cancelled),
                                    ..Default::default()
                                };
                                if !report.ok() {
                                    for (&v, w) in SHARES.iter().zip(waiting.iter_mut()) {
                                        if let Some(w) = w.as_mut()
                                            && w.id > request.id
                                            && scope.relevant(Some(v))
                                        {
                                            w.reasons += 1;
                                        }
                                    }
                                }
                                services.finish_operation(request.window, request.id, report);
                                services.drain(1);
                            }
                            Work::Remove {
                                window,
                                id,
                                request,
                            } => {
                                let key = request.key().to_owned();
                                let share = SHARES
                                    .iter()
                                    .position(|&v| Path::new(VOLUMES[v].1) == key)
                                    .unwrap();
                                let open =
                                    services.op_controls.lock().iter().any(|(_, control)| {
                                        control.scope.as_deref().is_none_or(|op| op.touches(&key))
                                    });
                                let current = waiting[share].as_ref().filter(|w| w.id == id);
                                let ticket = services
                                    .removals
                                    .lock()
                                    .0
                                    .get(&key)
                                    .map(|t| (t.id, t.blocked.is_some()));
                                match current {
                                    None => {
                                        cx.collect("stale-request-skipped");
                                        services.run_work(Work::Remove {
                                            window,
                                            id,
                                            request,
                                        });
                                        let events = services.drain(1);
                                        prop_assert!(events.is_empty(), "stale-request-silent");
                                        let after = services
                                            .removals
                                            .lock()
                                            .0
                                            .get(&key)
                                            .map(|t| (t.id, t.blocked.is_some()));
                                        prop_assert_eq!(after, ticket, "stale-request-untouched");
                                    }
                                    Some(w) if w.reasons > 0 => {
                                        cx.collect("blocked-removal");
                                        prop_assert!(!open, "removal-starts-after-relevant-work");
                                        prop_assert_eq!(ticket, Some((id, true)), "blocked-ticket");
                                        services.run_work(Work::Remove {
                                            window,
                                            id,
                                            request,
                                        });
                                        let events = services.drain(1);
                                        prop_assert!(
                                            events.iter().any(|event| matches!(event,
                                            Event::DisconnectDone { uri, result: Err(reason) }
                                                if Path::new(uri) == key
                                                    && reason.starts_with("Copy "))),
                                            "blocked-removal-reported"
                                        );
                                        prop_assert!(
                                            !services.removals.lock().0.contains_key(&key),
                                            "blocked-ticket-cleared"
                                        );
                                        waiting[share] = None;
                                    }
                                    Some(_) => {
                                        cx.collect("authorized-removal");
                                        prop_assert!(!open, "removal-starts-after-relevant-work");
                                        prop_assert_eq!(
                                            ticket,
                                            Some((id, false)),
                                            "authorized-ticket"
                                        );
                                        let started = services.removals.lock().start(&key, id);
                                        prop_assert_eq!(started, Some(None), "authorized-start");
                                        services.removals.lock().0.remove(&key);
                                        waiting[share] = None;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        },
    )
    .id("services::removal::tear::queued_removal_waits_for_relevant_work_in_an_isolated_process")
    .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
    .check();
}

#[test]
fn queued_removal_waits_for_relevant_work_in_an_isolated_process() {
    crate::isolated_test::run(
        "services::removal::tear::queued_removal_waits_for_relevant_work_in_an_isolated_process",
        queue_property,
    );
}

#[tear_pbt::test]
fn removal_skips_the_queue_only_when_no_running_job_could_touch_it() {
    let jobs = gens::vec(Scope::arbitrary(), 0..=4);
    property((jobs, gens::usize_range(0..=3)), |cx, (jobs, volume)| {
        let controls: Vec<OpControl> = jobs
            .iter()
            .map(|scope| OpControl::new(1, scope.operation().map(Arc::new), Arc::default()))
            .collect();
        let held = jobs.iter().any(|scope| scope.relevant(Some(volume)));
        cx.collect(match (held, jobs.is_empty()) {
            (true, _) => "waits",
            (false, true) => "nothing-running",
            (false, false) => "unrelated-jobs-only",
        });
        let root = volume_root(volume).unwrap();
        prop_assert_eq!(idle(controls.iter(), &root), !held, "skip-queue-when-clear");
    })
    .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
    .check();
}
