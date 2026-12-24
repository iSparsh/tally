use super::*;
use tally_core::journal::{self, Journal, Kind, Plan};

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
    stop: (Sender<()>, crossbeam_channel::Receiver<()>),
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
            stop: crossbeam_channel::bounded(1),
        }
    }

    pub(super) fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
        let _ = self.stop.0.try_send(());
        operations::control_changed();
    }

    fn pausable(&self) -> bool {
        self.scope
            .as_ref()
            .and_then(|operation| operation.plan())
            .is_some_and(|plan| plan.pausable())
    }

    fn put_down(&self) {
        if !self.pausable() {
            self.paused.store(false, Ordering::Release);
            return self.cancel();
        }
        self.suspended.store(true, Ordering::Release);
        let _ = self.stop.0.try_send(());
        operations::control_changed();
    }

    fn stopping(&self) -> bool {
        self.cancel.load(Ordering::Acquire) || self.suspended.load(Ordering::Acquire)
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
        if !self.suspended.load(Ordering::Acquire) {
            self.cancel.store(true, Ordering::Release);
        }
        ConflictChoice::Skip
    }
}

impl Operation {
    pub(super) fn plan(&self) -> Option<Plan> {
        let (kind, items, destination) = match self {
            Self::Copy { paths, dest } => (Kind::Copy, paths.clone(), Some(dest.clone())),
            Self::Move { paths, dest } => (Kind::Move, paths.clone(), Some(dest.clone())),
            Self::Trash { paths } => (Kind::Trash, paths.clone(), None),
            Self::Extract { archive, dest, .. } => {
                (Kind::Extract, vec![archive.clone()], Some(dest.clone()))
            }
            Self::Compress { sources, dest, .. } => (
                Kind::Compress,
                sources.clone(),
                dest.parent().map(Path::to_owned),
            ),
            Self::Delete { targets, .. } => (
                Kind::Delete,
                targets.iter().map(|target| target.path.clone()).collect(),
                None,
            ),
            Self::BatchRename { pairs } => (
                Kind::Rename,
                pairs.iter().map(|(from, _)| from.clone()).collect(),
                None,
            ),
            Self::History { .. } => (Kind::History, Vec::new(), None),
            Self::Restore { .. }
            | Self::CreateDir { .. }
            | Self::CreateFile { .. }
            | Self::CreateLink { .. }
            | Self::Rename { .. } => return None,
        };
        Some(Plan {
            kind,
            items,
            destination,
        })
    }

    pub fn from_plan(plan: Plan) -> Option<Self> {
        let Plan {
            kind,
            items: paths,
            destination,
        } = plan;
        if paths.is_empty() {
            return None;
        }
        match (kind, destination) {
            (Kind::Copy, Some(dest)) => Some(Self::Copy { paths, dest }),
            (Kind::Move, Some(dest)) => Some(Self::Move { paths, dest }),
            (Kind::Trash, _) => Some(Self::Trash { paths }),
            _ => None,
        }
    }
}

pub(super) fn open_journal(plan: Option<&Plan>) -> Option<Journal> {
    match Journal::begin(plan?) {
        Ok(journal) => Some(journal),
        Err(error) => {
            tracing::warn!("keeping a record of this operation: {error:#}");
            None
        }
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

    pub fn put_down_all(&self) {
        for control in self.op_controls.lock().values() {
            control.put_down();
        }
    }

    pub fn all_pausable(&self) -> bool {
        self.op_controls.lock().values().all(OpControl::pausable)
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

    pub fn hand_over(
        &self,
        from: u64,
        to: u64,
        jobs: Vec<JobView>,
        questions: Vec<Question>,
        answer: Option<ConflictChoice>,
    ) {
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
                event: OpEvent::Adopted {
                    job: Box::new(job),
                    answer,
                },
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
            journal::take_over();
            for mut record in journal::unfinished() {
                if !record.reachable() {
                    continue;
                }
                let tidied = if record.plan.pausable() {
                    record.tidy()
                } else {
                    record.clean()
                };
                if let Err(error) = tidied {
                    tracing::warn!("{error:#}");
                    continue;
                }
                if record.closed
                    || record.plan.kind == Kind::History
                    || (record.plan.kind.repeatable() && record.plan.items.is_empty())
                {
                    if let Err(error) = record.dismiss() {
                        tracing::warn!("{error:#}");
                    }
                    continue;
                }
                let Some(window) = services.main_window() else {
                    return;
                };
                services.push(window, Event::Unfinished(record));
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
