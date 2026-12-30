use super::*;
use tally_core::journal::{self, Journal, Running};

pub type Question = (u64, Conflict, Sender<ConflictChoice>, bool);

#[derive(Clone)]
pub struct OpControl {
    pub(super) roots: Arc<[PathBuf]>,
    pub(super) scope: Option<Arc<Operation>>,
    pub(super) window: u64,
    pub cancel: Arc<AtomicBool>,
    pub paused: Arc<AtomicBool>,
    pub(super) suspended: Arc<AtomicBool>,
    pub(super) apart: Arc<AtomicBool>,
    pub(super) begun: Arc<AtomicBool>,
    stop: (Sender<()>, crossbeam_channel::Receiver<()>),
    standing: Arc<Mutex<Standing>>,
    pub(super) replace_all: Arc<AtomicBool>,
}

#[derive(Default)]
struct Standing {
    files: Option<ConflictChoice>,
    folders: Option<ConflictChoice>,
}

pub(crate) enum Record {
    New(Vec<(PathBuf, PathBuf)>),
    Open(Box<Journal>),
    Running(Running),
}

pub(super) fn keep_ledger(submitted: &crossbeam_channel::Receiver<Work>, recorded: &Sender<Work>) {
    for work in submitted {
        let work = keep_record(work);
        let mut written = None;
        if let Work::Files(request) = &work
            && let Record::Open(journal) = &request.record
        {
            if !request.operation.destroys() {
                let _ = journal.queued();
            }
            written = journal.share().ok();
        }
        if recorded.send(work).is_err() {
            return;
        }
        if let Some(file) = written {
            let _ = file.sync_data();
        }
    }
}

pub(super) fn keep_record(mut work: Work) -> Work {
    if let Work::Files(request) = &mut work
        && let Record::New(begun) = &mut request.record
    {
        request.record = open_record(&request.operation, std::mem::take(begun));
    }
    work
}

fn open_record(operation: &Operation, begun: Vec<(PathBuf, PathBuf)>) -> Record {
    match Journal::begin(operation) {
        Ok(journal) => {
            if let Err(error) = journal.begun(begun) {
                tracing::warn!("keeping a record of this operation: {error:#}");
            }
            Record::Open(Box::new(journal))
        }
        Err(error) => {
            tracing::warn!("keeping a record of this operation: {error:#}");
            Record::New(Vec::new())
        }
    }
}

impl OpControl {
    pub(super) fn new(window: u64, scope: Option<Arc<Operation>>, roots: Arc<[PathBuf]>) -> Self {
        Self {
            roots,
            scope,
            window,
            cancel: Arc::default(),
            paused: Arc::default(),
            suspended: Arc::default(),
            apart: Arc::default(),
            begun: Arc::default(),
            stop: crossbeam_channel::bounded(1),
            standing: Arc::default(),
            replace_all: Arc::default(),
        }
    }

    pub(super) fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
        let _ = self.stop.0.try_send(());
        operations::control_changed();
    }

    fn put_down(&self) {
        self.suspended.store(true, Ordering::Release);
        let _ = self.stop.0.try_send(());
        operations::control_changed();
    }

    fn stopping(&self) -> bool {
        self.cancel.load(Ordering::Acquire) || self.suspended.load(Ordering::Acquire)
    }

    pub(super) fn remember(&self, choice: ConflictChoice) {
        let mut standing = self.standing.lock();
        if choice != ConflictChoice::Merge {
            standing.files = Some(choice);
            self.replace_all
                .store(choice == ConflictChoice::Replace, Ordering::Release);
        }
        if choice != ConflictChoice::Replace {
            standing.folders = Some(choice);
        }
    }

    pub(super) fn standing(&self, is_dir: bool) -> Option<ConflictChoice> {
        let standing = self.standing.lock();
        let choice = if is_dir {
            standing.folders
        } else {
            standing.files
        }?;
        Some(if self.stopping() {
            self.give_up()
        } else {
            choice
        })
    }

    fn give_up(&self) -> ConflictChoice {
        if !self.suspended.load(Ordering::Acquire) {
            self.cancel.store(true, Ordering::Release);
        }
        ConflictChoice::Skip
    }

    pub(super) fn answer(
        &self,
        answers: &crossbeam_channel::Receiver<ConflictChoice>,
    ) -> ConflictChoice {
        if !self.stopping() {
            crossbeam_channel::select! {
                recv(answers) -> choice => if let Ok(choice) = choice {
                    return choice;
                },
                recv(self.stop.1) -> _ => (),
            }
        }
        self.give_up()
    }
}

impl Services {
    pub fn working(&self) -> bool {
        !self.op_controls.lock().is_empty()
    }

    pub fn window_working(&self, window: u64) -> bool {
        self.op_controls
            .lock()
            .values()
            .any(|control| control.window == window)
    }

    pub fn remember_choice(&self, id: u64, choice: ConflictChoice) {
        if let Some(control) = self.op_controls.lock().get(&id) {
            control.remember(choice);
        }
    }

    pub fn put_down_all(&self) {
        for control in self.op_controls.lock().values() {
            control.put_down();
        }
        for (cancel, cancel_on_quit) in self.plugin_cancels.lock().values() {
            if *cancel_on_quit {
                cancel.cancel();
            }
        }
    }

    pub fn all_apart(&self) -> bool {
        self.op_controls
            .lock()
            .values()
            .all(|control| control.apart.load(Ordering::Acquire))
    }

    pub(super) fn tell(&self, window: u64, id: u64, event: OpEvent) {
        let controls = self.op_controls.lock();
        let window = controls.get(&id).map_or(window, |control| control.window);
        self.push(window, Event::Op { id, event });
    }

    pub fn hand_over(&self, from: u64, to: u64, jobs: Vec<JobView>, questions: Vec<Question>) {
        let mut controls = self.op_controls.lock();
        for control in controls.values_mut().filter(|c| c.window == from) {
            control.window = to;
        }
        {
            let mut inboxes = self.inboxes.lock();
            let unread = inboxes.remove(&from).unwrap_or_default();
            let inbox = inboxes.entry(to).or_default();
            inbox.extend(jobs.into_iter().map(|job| Event::Op {
                id: job.id,
                event: OpEvent::Adopted { job: Box::new(job) },
            }));
            inbox.extend(
                unread
                    .into_iter()
                    .filter(|event| matches!(event, Event::Op { .. })),
            );
            inbox.extend(
                questions
                    .into_iter()
                    .map(|(id, conflict, reply, _)| Event::Op {
                        id,
                        event: OpEvent::Conflict { conflict, reply },
                    }),
            );
        }
        drop(controls);
        self.wake_window(to);
    }

    pub fn close_others(&self, window: u64) {
        for id in self.registry.ids() {
            if id != window && !self.choosers.shown_in(id) {
                self.push_command(AppCommand::Close { window: id });
            }
        }
    }

    pub fn show_window(&self, window: u64) {
        let handle = self.windows.lock().get(&window).cloned();
        if let Some(handle) = handle {
            handle.open();
        }
    }

    pub fn find_unfinished(&self) {
        let services = self.shared();
        self.background(move || {
            let _one = services.finding.lock();
            for running in journal::running() {
                let Some(window) = services.main_window() else {
                    return;
                };
                if services.joined.lock().insert(running.line.clone()) {
                    services.push(window, Event::Running(running));
                }
            }
            journal::take_over();
            for mut record in journal::unfinished() {
                if !record.reachable() {
                    continue;
                }
                if let Err(error) = record.tidy() {
                    tracing::warn!("{error:#}");
                    continue;
                }
                if record.finished() {
                    if let Err(error) = record.dismiss() {
                        tracing::warn!("{error:#}");
                    }
                    continue;
                }
                let Some(window) = services.main_window() else {
                    return;
                };
                services.push(window, Event::Unfinished(Box::new(record)));
            }
        });
    }

    fn main_window(&self) -> Option<u64> {
        self.registry
            .focused()
            .filter(|id| self.registry.contains(*id))
            .or_else(|| self.registry.first())
    }

    pub fn other_window(&self, window: u64) -> Option<u64> {
        let mut windows = self.registry.ids();
        windows.retain(|id| *id != window && !self.choosers.shown_in(*id));
        self.registry
            .focused()
            .filter(|id| windows.contains(id))
            .or_else(|| windows.first().copied())
    }
}
