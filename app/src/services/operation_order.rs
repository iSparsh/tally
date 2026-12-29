use super::*;
use tear_pbt::prelude::*;

const NAME: &str =
    "services::operation_order::two_windows_see_each_job_finish_once_with_the_answers_they_gave";
const FILES: [&str; 2] = ["one", "two"];
const QUIET: Duration = crate::patience::PATIENCE;
const POLL: Duration = Duration::from_millis(2);

#[derive(Clone, Copy, Debug, Arbitrary)]
enum Answer {
    Replace,
    Skip,
    KeepBoth,
}

impl Answer {
    fn choice(self) -> ConflictChoice {
        match self {
            Answer::Replace => ConflictChoice::Replace,
            Answer::Skip => ConflictChoice::Skip,
            Answer::KeepBoth => ConflictChoice::KeepBoth,
        }
    }
}

#[derive(Clone, Debug, Arbitrary)]
enum Step {
    #[arbitrary(weight = 4)]
    Answer(Answer),
    Stale(#[arbitrary(with = gens::usize_range(0..=3))] usize),
    Cancel(#[arbitrary(with = gens::usize_range(0..=1))] usize),
    Close(#[arbitrary(with = gens::usize_range(0..=1))] usize),
}

struct Job {
    id: u64,
    window: usize,
    src: PathBuf,
    dst: PathBuf,
    answers: HashMap<PathBuf, ConflictChoice>,
    cancelled: bool,
    orphaned: bool,
    report: Option<OpReport>,
}

impl Job {
    fn done(&self) -> bool {
        self.orphaned || self.report.is_some()
    }

    fn answered(&self, wanted: ConflictChoice) -> Vec<PathBuf> {
        let mut sources: Vec<PathBuf> = self
            .answers
            .iter()
            .filter(|&(_, &choice)| choice == wanted)
            .map(|(from, _)| from.clone())
            .collect();
        sources.sort();
        sources
    }

    fn src_bytes(&self, name: &str) -> Vec<u8> {
        format!("{} new {name}", self.src.display()).into_bytes()
    }

    fn kept_bytes(&self, name: &str) -> Vec<u8> {
        format!("{} kept {name}", self.dst.display()).into_bytes()
    }
}

struct Question {
    job: usize,
    source: PathBuf,
    reply: Sender<ConflictChoice>,
}

struct Trial {
    services: Arc<Services>,
    windows: [u64; 2],
    open: [bool; 2],
    jobs: Vec<Job>,
    question: Option<Question>,
    stale: Vec<Sender<ConflictChoice>>,
    seen: Vec<&'static str>,
    backlog: VecDeque<(usize, Event)>,
    dir: tempfile::TempDir,
}

impl Trial {
    fn start(services: Arc<Services>, second_window: usize, swap: bool) -> Trial {
        let windows = [services.registry.next_id(), services.registry.next_id()];
        for id in windows {
            services.registry.upsert(WindowInfo {
                id,
                title: String::new(),
                definition: WindowDef::default(),
                active_location: String::new(),
                active_pane: String::new(),
                focused: false,
            });
        }
        services.history.lock().undo.clear();
        services.history.lock().redo.clear();
        let dir = tempfile::tempdir().unwrap();
        let mut trial = Trial {
            services,
            windows,
            open: [true, true],
            jobs: Vec::new(),
            question: None,
            stale: Vec::new(),
            seen: Vec::new(),
            backlog: VecDeque::new(),
            dir,
        };
        let order = if swap {
            [second_window, 0]
        } else {
            [0, second_window]
        };
        for (index, window) in order.into_iter().enumerate() {
            let root = trial.dir.path().join(format!("job{index}"));
            let mut job = Job {
                id: 0,
                window,
                src: root.join("src"),
                dst: root.join("dst"),
                answers: HashMap::new(),
                cancelled: false,
                orphaned: false,
                report: None,
            };
            std::fs::create_dir_all(&job.src).unwrap();
            std::fs::create_dir_all(&job.dst).unwrap();
            for name in FILES {
                std::fs::write(job.src.join(name), job.src_bytes(name)).unwrap();
                std::fs::write(job.dst.join(name), job.kept_bytes(name)).unwrap();
            }
            job.id = trial.services.submit_operation(
                windows[window],
                Operation::Copy {
                    paths: FILES.iter().map(|name| job.src.join(name)).collect(),
                    dest: job.dst.clone(),
                },
            );
            trial.jobs.push(job);
        }
        trial
    }

    fn settled(&self) -> bool {
        let asking = self
            .question
            .as_ref()
            .is_some_and(|q| !self.jobs[q.job].cancelled);
        asking || self.jobs.iter().all(Job::done)
    }

    fn settle(&mut self) {
        let deadline = Instant::now() + QUIET;
        loop {
            let first = self.jobs[0].window;
            {
                let mut inboxes = self.services.inboxes.lock();
                for window in [first, 1 - first] {
                    if let Some(queue) = inboxes.get_mut(&self.windows[window]) {
                        self.backlog
                            .extend(queue.drain(..).map(|event| (window, event)));
                    }
                }
            }
            while let Some((window, event)) = self.backlog.pop_front() {
                self.record(window, event);
            }
            if self.settled() {
                return;
            }
            prop_assert!(
                Instant::now() < deadline,
                "quiet-timeout: jobs {:?}",
                self.jobs
                    .iter()
                    .map(|job| (job.id, job.cancelled, job.report.is_some()))
                    .collect::<Vec<_>>()
            );
            std::thread::park_timeout(POLL);
        }
    }

    fn record(&mut self, window: usize, event: Event) {
        let Event::Op { id, event } = event else {
            prop_assert!(false, "unexpected-event: {event:?}");
            return;
        };
        let found = self.jobs.iter().position(|job| job.id == id);
        prop_assert!(found.is_some(), "event-from-another-trial: {id}");
        let index = found.unwrap();
        if let OpEvent::Adopted { job, .. } = event {
            prop_assert_eq!(job.id, id, "adopted-as-itself");
            prop_assert_eq!(window, self.jobs[index].window, "adopted-by-new-window");
            prop_assert!(self.open[window], "adopted-by-open-window");
            return;
        }
        prop_assert!(!self.jobs[index].orphaned, "orphan-stays-silent: {event:?}");
        let finished = self.jobs[index].report.is_some();
        let earlier = self.jobs[..index].iter().all(Job::done);
        let event = match event {
            OpEvent::Done { report } if !finished => {
                self.jobs[index].report = Some(*report);
                None
            }
            event => Some(event),
        };
        prop_assert!(!finished, "silent-after-done: {event:?}");
        prop_assert!(
            earlier || self.jobs[index].cancelled && event.is_none(),
            "queue-order: job {id} spoke before earlier jobs finished"
        );
        let own = self.jobs[index].window;
        let Some(event) = event else {
            self.finished(window, index);
            return;
        };
        prop_assert_eq!(window, own, "events-reach-own-window");
        prop_assert!(self.open[window], "closed-window-silent: {event:?}");
        match event {
            OpEvent::Started { .. } | OpEvent::Progress(_) => {}
            OpEvent::Conflict { conflict, reply } => {
                let job = &self.jobs[index];
                prop_assert!(self.question.is_none(), "one-question-at-a-time");
                prop_assert!(!job.cancelled, "no-question-after-cancel");
                prop_assert!(
                    conflict.source.parent() == Some(job.src.as_path())
                        && !job.answers.contains_key(&conflict.source),
                    "each-file-asked-once: {conflict:?}"
                );
                prop_assert_eq!(
                    conflict.destination,
                    job.dst.join(conflict.source.file_name().unwrap()),
                    "question-names-destination"
                );
                self.question = Some(Question {
                    job: index,
                    source: conflict.source,
                    reply,
                });
            }
            OpEvent::Done { .. } | OpEvent::Adopted { .. } => {}
            OpEvent::Gone | OpEvent::Password { .. } => prop_assert!(false, "unexpected-password"),
        }
    }

    fn finished(&mut self, window: usize, index: usize) {
        let own = self.jobs[index].window;
        let question = self.question.take_if(|q| q.job == index);
        let other = 1 - own;
        let expected = if self.open[own] { own } else { other };
        prop_assert_eq!(window, expected, "done-reaches-open-window");
        if window != own {
            self.seen.push("done-rerouted");
        }
        if let Some(question) = question {
            self.seen.push("cancelled-while-asking");
            prop_assert!(
                self.jobs[index].cancelled,
                "premature-done: {} unanswered",
                question.source.display()
            );
            self.stale.push(question.reply);
        }
        self.check_report(index);
    }

    fn check_report(&self, index: usize) {
        let job = &self.jobs[index];
        let report = job.report.as_ref().unwrap();
        prop_assert_eq!(report.cancelled, job.cancelled, "cancel-reported");
        prop_assert!(report.failed.is_empty(), "no-failures: {:?}", report.failed);
        if !job.cancelled {
            prop_assert_eq!(
                job.answers.len(),
                FILES.len(),
                "every-conflict-answered-before-done"
            );
        }
        prop_assert_eq!(
            report.skipped,
            job.answered(ConflictChoice::Skip).len(),
            "skips-reported"
        );
        let mut created: Vec<PathBuf> = job
            .answered(ConflictChoice::Replace)
            .iter()
            .map(|from| job.dst.join(from.file_name().unwrap()))
            .chain(report.copied.iter().map(|(_, to)| to.clone()))
            .collect();
        created.sort();
        let mut reported = report.created.clone();
        reported.sort();
        prop_assert_eq!(reported, created, "new-paths-reported");
        let mut copied: Vec<_> = report.copied.iter().map(|(from, _)| from.clone()).collect();
        copied.sort();
        prop_assert_eq!(
            copied,
            job.answered(ConflictChoice::KeepBoth),
            "copies-match-answers"
        );
        prop_assert_eq!(report.succeeded, report.created.len(), "successes-counted");
        for (from, to) in &report.copied {
            prop_assert!(
                to.parent() == Some(job.dst.as_path())
                    && to != &job.dst.join(from.file_name().unwrap()),
                "keep-both-target: {}",
                to.display()
            );
        }
    }

    fn step(&mut self, step: Step, cx: &mut PropCx<'_>) {
        match step {
            Step::Answer(answer) => {
                let Some(question) = self.question.take() else {
                    cx.collect("answer-without-question");
                    return;
                };
                cx.collect("answer");
                let choice = answer.choice();
                self.jobs[question.job]
                    .answers
                    .insert(question.source, choice);
                prop_assert!(question.reply.send(choice).is_ok(), "live-question-listens");
                self.stale.push(question.reply);
            }
            Step::Stale(pick) => {
                if self.stale.is_empty() {
                    return;
                }
                cx.collect("stale-reply");
                let _ = self.stale[pick % self.stale.len()].send(ConflictChoice::Replace);
            }
            Step::Cancel(index) => {
                let job = &mut self.jobs[index];
                if !job.done() {
                    cx.collect("cancel-live");
                    job.cancelled = true;
                    self.services.cancel_operation(job.id);
                }
            }
            Step::Close(window) => {
                if !self.open[window] {
                    return;
                }
                cx.collect("close-window");
                if self.open[1 - window] {
                    self.services.registry.focus(self.windows[1 - window]);
                }
                let other = 1 - window;
                let live = |job: &&mut Job| job.window == window && !job.done();
                if self.open[other] {
                    let question = self
                        .question
                        .take_if(|question| self.jobs[question.job].window == window);
                    let views = self
                        .jobs
                        .iter()
                        .filter(|job| job.window == window && !job.done())
                        .map(|job| JobView {
                            id: job.id,
                            running: true,
                            ..Default::default()
                        })
                        .collect();
                    let questions = question
                        .map(|question| {
                            let job = &self.jobs[question.job];
                            let conflict = Conflict {
                                destination: job.dst.join(question.source.file_name().unwrap()),
                                source: question.source,
                                is_dir: false,
                                top_level: true,
                            };
                            (job.id, conflict, question.reply, false)
                        })
                        .into_iter()
                        .collect();
                    self.services.hand_over(
                        self.windows[window],
                        self.windows[other],
                        views,
                        questions,
                        None,
                    );
                    for job in self.jobs.iter_mut().filter(live) {
                        cx.collect("handed-over");
                        job.window = other;
                    }
                } else {
                    for job in self.jobs.iter_mut().filter(live) {
                        cx.collect("orphaned");
                        job.cancelled = true;
                        job.orphaned = true;
                    }
                    if let Some(question) = self.question.take() {
                        self.stale.push(question.reply);
                    }
                }
                self.services.registry.remove(self.windows[window]);
                self.services.detach(self.windows[window]);
                self.open[window] = false;
            }
        }
        self.settle();
    }

    fn finish(&mut self) {
        for _ in 0..=FILES.len() * self.jobs.len() {
            self.settle();
            let Some(question) = self.question.take() else {
                break;
            };
            self.jobs[question.job]
                .answers
                .insert(question.source, ConflictChoice::Skip);
            prop_assert!(
                question.reply.send(ConflictChoice::Skip).is_ok(),
                "live-question-listens"
            );
            self.stale.push(question.reply);
        }
        prop_assert!(self.jobs.iter().all(Job::done), "every-job-finishes");
        for window in 0..2 {
            if self.open[window] {
                self.services.registry.remove(self.windows[window]);
                self.services.detach(self.windows[window]);
                self.open[window] = false;
            }
        }
    }

    fn controls_cleared(&self) -> bool {
        let controls = self.services.op_controls.lock();
        self.jobs.iter().all(|job| !controls.contains_key(&job.id))
    }

    fn check_world(&self) {
        let deadline = Instant::now() + QUIET;
        while !self.controls_cleared() && Instant::now() < deadline {
            std::thread::park_timeout(POLL);
        }
        prop_assert!(self.controls_cleared(), "controls-cleared");
        prop_assert!(
            self.services
                .inboxes
                .lock()
                .iter()
                .all(|(window, _)| !self.windows.contains(window)),
            "no-inbox-outlives-its-window"
        );
        let history = self.services.history.lock();
        prop_assert!(history.redo.is_empty(), "redo-untouched");
        let mut undo = history.undo.iter();
        for job in &self.jobs {
            let kept_both = job.answered(ConflictChoice::KeepBoth);
            if kept_both.is_empty() {
                continue;
            }
            let recorded = match undo.next() {
                Some(HistoryAction::Copy { copies }) => copies
                    .iter()
                    .map(|record| (record.source.clone(), record.destination.clone()))
                    .collect::<Vec<_>>(),
                other => {
                    prop_assert!(false, "undo-per-copying-job: {other:?}");
                    return;
                }
            };
            match &job.report {
                Some(report) => {
                    prop_assert_eq!(&recorded, &report.copied, "undo-matches-report")
                }
                None => {
                    let mut sources: Vec<_> =
                        recorded.iter().map(|(from, _)| from.clone()).collect();
                    sources.sort();
                    prop_assert_eq!(sources, kept_both, "undo-matches-answers");
                }
            }
            for (from, to) in &recorded {
                let name = from.file_name().unwrap().to_string_lossy();
                prop_assert_eq!(
                    std::fs::read(to).unwrap(),
                    job.src_bytes(&name),
                    "copy-bytes"
                );
            }
        }
        prop_assert!(undo.next().is_none(), "undo-per-copying-job");
        for job in &self.jobs {
            for name in FILES {
                let from = job.src.join(name);
                prop_assert_eq!(
                    std::fs::read(&from).unwrap(),
                    job.src_bytes(name),
                    "source-intact"
                );
                let named = std::fs::read(job.dst.join(name)).unwrap();
                let expected = match job.answers.get(&from) {
                    Some(ConflictChoice::Replace) => job.src_bytes(name),
                    _ => job.kept_bytes(name),
                };
                prop_assert_eq!(named, expected, "destination-bytes");
            }
            prop_assert_eq!(
                std::fs::read_dir(&job.dst).unwrap().count(),
                FILES.len() + job.answered(ConflictChoice::KeepBoth).len(),
                "no-stray-files"
            );
        }
    }
}

impl Drop for Trial {
    fn drop(&mut self) {
        for job in &self.jobs {
            self.services.cancel_operation(job.id);
        }
        self.question = None;
        self.stale.clear();
        for window in 0..2 {
            if self.open[window] {
                self.services.registry.remove(self.windows[window]);
                self.services.detach(self.windows[window]);
            }
        }
        let deadline = Instant::now() + QUIET;
        let mut events: Vec<Event> = self.backlog.drain(..).map(|(_, event)| event).collect();
        while Instant::now() < deadline && !self.jobs.iter().all(Job::done) {
            for window in self.windows {
                events.extend(self.services.drain(window));
                for event in events.drain(..) {
                    if let Event::Op {
                        id,
                        event: OpEvent::Done { report },
                    } = event
                        && let Some(job) = self.jobs.iter_mut().find(|job| job.id == id)
                    {
                        job.report = Some(*report);
                    }
                }
            }
            std::thread::park_timeout(POLL);
        }
        let mut inboxes = self.services.inboxes.lock();
        for window in self.windows {
            inboxes.remove(&window);
        }
    }
}

fn order_property() {
    let services = Services::global();
    let steps = gens::vec(Step::arbitrary(), 1..=8);
    property(
        (gens::usize_range(0..=1), gens::bool(), steps),
        |cx, (second_window, swap, steps)| {
            prop_assert!(
                services.op_controls.lock().is_empty(),
                "previous-trial-settled"
            );
            prop_assert!(
                services
                    .inboxes
                    .lock()
                    .values()
                    .all(|queue| queue.is_empty()),
                "previous-trial-silent"
            );
            prop_assert!(services.registry.list().is_empty(), "previous-windows-gone");
            cx.collect(if second_window == 0 {
                "one-window"
            } else {
                "two-windows"
            });
            let mut trial = Trial::start(services.clone(), second_window, swap);
            trial.settle();
            for step in steps {
                trial.step(step, cx);
            }
            trial.finish();
            trial.check_world();
            for label in &trial.seen {
                cx.collect(*label);
            }
        },
    )
    .id(NAME)
    .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
    .check();
}

#[test]
fn two_windows_see_each_job_finish_once_with_the_answers_they_gave() {
    crate::isolated_test::run(NAME, order_property);
}
