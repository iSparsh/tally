use super::*;
use tally_core::bus;
use tally_core::mounts::{self, Drive};

const DEVICE_BUSY: &str = "org.freedesktop.UDisks2.Error.DeviceBusy";

pub enum Removal {
    Check(Drive),
    Drive(Drive, DriveAction),
    Disconnect(String),
}

impl Removal {
    pub fn key(&self) -> &Path {
        match self {
            Self::Check(drive) | Self::Drive(drive, _) => &drive.device,
            Self::Disconnect(uri) => Path::new(uri),
        }
    }

    fn root(&self) -> Option<PathBuf> {
        match self {
            Self::Check(drive) | Self::Drive(drive, _) => drive.mountpoint.clone(),
            Self::Disconnect(uri) => Some(uri.into()),
        }
    }

    fn run(self, error: Option<String>) -> Event {
        match self {
            Self::Check(drive) => {
                if let Some(reason) = error {
                    return Event::DriveDone {
                        device: drive.device,
                        name: drive.name,
                        action: DriveAction::Eject,
                        result: Err(reason),
                    };
                }
                if let Err(reason) = guarded(|| drive.plan(mounts::Removal::Eject))
                    .and_then(|plan| plan.map_err(|e| e.to_string()))
                {
                    return Self::Check(drive).run(Some(reason));
                }
                let result = guarded(|| match drive.mountpoint.as_deref() {
                    Some(path) => trash::volume_summary(path).map_err(|e| format!("{e:#}")),
                    None => Ok((0, 0)),
                })
                .and_then(std::convert::identity);
                Event::EjectCheck { drive, result }
            }
            Self::Disconnect(uri) => {
                let result = perform(error, || tally_core::remote::unmount(&uri));
                Event::DisconnectDone { uri, result }
            }
            Self::Drive(drive, action) => {
                let result = perform(error, || {
                    match action {
                        DriveAction::Unmount => mounts::unmount(&drive),
                        DriveAction::Eject => mounts::eject(&drive),
                    }
                    .map_err(|e| {
                        let root = drive
                            .mountpoint
                            .as_deref()
                            .filter(|path| !drive.protected && path.parent().is_some());
                        anyhow::Error::msg(removal_error(root, &e))
                    })
                });
                Event::DriveDone {
                    device: drive.device,
                    name: drive.name,
                    action,
                    result,
                }
            }
        }
    }
}

fn removal_error(root: Option<&Path>, error: &anyhow::Error) -> String {
    let remote = error
        .chain()
        .filter_map(|cause| bus::error_name(cause.downcast_ref()?))
        .next();
    let mut message = format!("{error:#}");
    if let Some(name) = &remote {
        message = message.replace(&format!("GDBus.Error:{name}: "), "");
    }
    let Some(root) = root else { return message };
    let busy = remote.as_deref() == Some(DEVICE_BUSY)
        || error.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::ResourceBusy)
        });
    if busy {
        let report = mounts::holders(&[root.to_owned()]);
        message.push_str("\nClose files and folders on this volume, then try again.");
        for holder in report.holders.iter().take(8) {
            message.push_str(&format!("\n{} (PID {})", holder.process, holder.pid));
        }
        if !report.complete || report.holders.len() > 8 {
            message.push_str("\nSome processes could not be shown.");
        }
    }
    message
}

fn idle<'a>(mut controls: impl Iterator<Item = &'a OpControl>, root: &Path) -> bool {
    !controls.any(|control| control.scope.as_deref().is_none_or(|op| op.touches(root)))
}

fn perform(error: Option<String>, work: impl FnOnce() -> anyhow::Result<()>) -> Result<(), String> {
    if let Some(error) = error {
        return Err(error);
    }
    guarded(work)?.map_err(|e| format!("{e:#}"))
}

static REMOVING: Mutex<()> = Mutex::new(());

pub(super) enum Work {
    Files(Box<OperationRequest>),
    Remove {
        window: u64,
        id: u64,
        request: Box<Removal>,
    },
}

struct Ticket {
    id: u64,
    window: u64,
    root: Option<PathBuf>,
    started: bool,
    blocked: Option<String>,
}

#[derive(Default)]
pub(super) struct Removals(HashMap<PathBuf, Ticket>);

impl Removals {
    fn reserve(&mut self, key: &Path, root: Option<PathBuf>, id: u64, window: u64) -> bool {
        if self.0.contains_key(key) {
            return false;
        }
        self.0.insert(
            key.to_owned(),
            Ticket {
                id,
                window,
                root,
                started: false,
                blocked: None,
            },
        );
        true
    }

    fn start(&mut self, key: &Path, id: u64) -> Option<Option<String>> {
        let ticket = self.0.get_mut(key)?;
        if ticket.id != id || ticket.started {
            return None;
        }
        ticket.started = true;
        Some(ticket.blocked.take())
    }

    fn cancel(&mut self, key: &Path) -> Option<u64> {
        if self.0.get(key)?.started {
            return None;
        }
        self.0.remove(key).map(|t| t.window)
    }

    pub(super) fn detach(&mut self, window: u64) {
        self.0.retain(|_, t| t.window != window || t.started);
    }

    pub(super) fn block(&mut self, id: u64, scope: Option<&Operation>, label: &str) {
        let affected = |root: Option<&Path>| match (scope, root) {
            (Some(scope), Some(root)) => scope.touches(root),
            _ => true,
        };
        for ticket in self
            .0
            .values_mut()
            .filter(|t| t.id > id && !t.started && t.blocked.is_none())
            .filter(|t| affected(t.root.as_deref()))
        {
            let label = if label.is_empty() {
                "A file operation"
            } else {
                label
            };
            ticket.blocked = Some(format!(
                "{label} on this volume did not finish. Check its results, then try removal again."
            ));
        }
    }

    pub(super) fn conflicts(&self, operation: &Operation) -> bool {
        self.0.values().any(|t| {
            t.root
                .as_deref()
                .is_some_and(|root| operation.touches(root))
        })
    }
}

pub(super) trait Reach {
    fn affected_roots(&self, roots: &[PathBuf]) -> Arc<[PathBuf]>;
    fn touches(&self, root: &Path) -> bool;
    fn small(&self) -> Option<Vec<PathBuf>>;
    fn clear_of(&self, path: &Path) -> bool;
}

impl Reach for Operation {
    fn affected_roots(&self, roots: &[PathBuf]) -> Arc<[PathBuf]> {
        if matches!(self, Self::History { .. }) {
            return Arc::default();
        }
        roots
            .iter()
            .filter(|root| self.touches(root))
            .cloned()
            .collect()
    }

    fn touches(&self, root: &Path) -> bool {
        let covered = |path: &Path| {
            if root.is_absolute() {
                path.starts_with(root) || root.starts_with(path)
            } else {
                mounts::root_covers(&root.to_string_lossy(), &path.to_string_lossy())
            }
        };
        match self {
            Self::Copy { paths, dest }
            | Self::Move { paths, dest }
            | Self::Compress {
                sources: paths,
                dest,
                ..
            } => covered(dest) || paths.iter().any(|path| covered(path)),
            Self::Delete { targets, .. } => targets.iter().any(|target| covered(&target.path)),
            Self::Trash { paths } => paths.iter().any(|path| covered(path)),
            Self::CreateDir { parent, .. } | Self::CreateFile { parent, .. } => covered(parent),
            Self::CreateLink { target, link, .. } => covered(target) || covered(link),
            Self::Rename { path, .. } => covered(path),
            Self::Chmod { target, .. } | Self::Chown { target, .. } => covered(&target.path),
            Self::BatchRename { pairs } => pairs.iter().any(|(a, b)| covered(a) || covered(b)),
            Self::Extract { archive, dest, .. } => covered(archive) || covered(dest),
            Self::Restore { items } => items.iter().any(|item| {
                covered(&item.target.path) || item.held_at.as_deref().is_some_and(covered)
            }),
            Self::History { .. } => true,
        }
    }

    fn small(&self) -> Option<Vec<PathBuf>> {
        match self {
            Self::Rename { path, name } => Some(vec![path.clone(), path.with_file_name(name)]),
            Self::Chmod { target, .. } | Self::Chown { target, .. } => {
                Some(vec![target.path.clone()])
            }
            Self::CreateDir { parent, name } | Self::CreateFile { parent, name, .. } => {
                Some(vec![parent.join(name)])
            }
            _ => None,
        }
        .filter(|paths| paths.iter().all(|path| path.is_absolute()))
    }

    fn clear_of(&self, path: &Path) -> bool {
        let (Self::Copy { paths, dest } | Self::Move { paths, dest }) = self else {
            return !self.touches(path);
        };
        let meets = |other: &Path| path.starts_with(other) || other.starts_with(path);
        let arriving = path
            .strip_prefix(dest)
            .ok()
            .and_then(|inside| inside.iter().next())
            .is_some_and(|name| {
                paths.iter().any(|source| {
                    source.file_stem().is_some_and(|stem| {
                        name.as_encoded_bytes().starts_with(stem.as_encoded_bytes())
                    })
                })
            });
        !arriving && !dest.starts_with(path) && !paths.iter().any(|source| meets(source))
    }
}

impl Services {
    pub fn volume_in_use(&self, root: &Path) -> bool {
        self.op_controls
            .lock()
            .values()
            .any(|control| control.roots.iter().any(|path| path == root))
    }

    pub fn removal_waiting(&self, key: &Path) -> bool {
        self.removals.lock().0.get(key).is_some_and(|t| !t.started)
    }

    pub fn cancel_removal(&self, key: &Path) -> bool {
        let Some(window) = self.removals.lock().cancel(key) else {
            return false;
        };
        self.push(window, Event::RemovalCancelled(key.to_owned()));
        true
    }

    pub fn submit_removal(&self, window: u64, request: Removal) -> Result<(), String> {
        let mut pending = self.removals.lock();
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let root = request.root();
        if !pending.reserve(request.key(), root.clone(), id, window) {
            return Err("Removal is already in progress".into());
        }
        let work = Work::Remove {
            window,
            id,
            request: Box::new(request),
        };
        let idle = root.is_some_and(|root| idle(self.op_controls.lock().values(), &root));
        let work = match SERVICES.get().cloned().filter(|_| idle) {
            Some(services) => {
                let (tx, rx) = crossbeam_channel::bounded(1);
                let spawned = std::thread::Builder::new()
                    .name("tally-removal".into())
                    .spawn(move || {
                        if let Ok(work) = rx.recv() {
                            services.run_work(work);
                        }
                    });
                match spawned {
                    Ok(_) => match tx.send(work) {
                        Ok(()) => return Ok(()),
                        Err(crossbeam_channel::SendError(work)) => work,
                    },
                    Err(_) => work,
                }
            }
            None => work,
        };
        if self.operations.send(work).is_err() {
            pending.0.retain(|_, t| t.id != id);
            return Err("The file operation worker is unavailable".into());
        }
        Ok(())
    }

    pub(super) fn run_work(&self, work: Work) {
        match work {
            Work::Files(request) => {
                let OperationRequest {
                    window,
                    id,
                    operation,
                    record,
                } = *request;

                if guarded(|| {
                    self.execute_operation(window, id, Arc::unwrap_or_clone(operation), record)
                })
                .is_err()
                {
                    self.finish_operation(
                        window,
                        id,
                        OpReport {
                            failed: vec![(
                                PathBuf::new(),
                                "Operation interrupted. Check the affected files before retrying."
                                    .into(),
                            )],
                            ..Default::default()
                        },
                    );
                }
            }
            Work::Remove {
                window,
                id,
                request,
            } => {
                let key = request.key().to_owned();
                let _serial = REMOVING.lock();
                let Some(error) = self.removals.lock().start(&key, id) else {
                    return;
                };
                self.wake();
                let exclusive = if error.is_some() || matches!(*request, Removal::Check(_)) {
                    Ok(None)
                } else {
                    request
                        .root()
                        .map(|root| {
                            let guard = self.readers.release(&root)?;
                            if let Some(engine) = self.search_engine.get() {
                                engine.evict_under(&root);
                            }
                            Ok::<_, String>(guard)
                        })
                        .transpose()
                };
                let event = match exclusive {
                    Ok(_exclusive) => request.run(error),
                    Err(reason) => request.run(Some(reason)),
                };
                self.removals.lock().0.remove(&key);
                self.refresh_places();
                self.push(window, event);
            }
        }
    }
}

#[cfg(test)]
mod tear;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_busy_errors_expose_open_file_holders() {
        let dir = tempfile::tempdir().unwrap();
        let _file = std::fs::File::create(dir.path().join("private-name")).unwrap();
        let busy = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::ResourceBusy))
            .context("Unmount failed");
        let message = removal_error(Some(dir.path()), &busy);
        assert!(message.contains(&format!("PID {}", std::process::id())));
        assert!(!message.contains("private-name"));
        assert_eq!(
            removal_error(Some(dir.path()), &anyhow::anyhow!("Access denied")),
            "Access denied"
        );
    }

    fn copy(source: &str, dest: &str) -> Operation {
        Operation::Copy {
            paths: vec![source.into()],
            dest: dest.into(),
        }
    }

    #[test]
    fn a_rename_runs_beside_a_copy_only_when_they_share_nothing() {
        let running = copy("/slow/tree", "/home/pb");
        for (path, clear) in [
            ("/home/pb/f1.txt", true),
            ("/home/other", true),
            ("/slow/tree2", true),
            ("/home/pb/tree", false),
            ("/home/pb/tree (2)/a", false),
            ("/home/pb", false),
            ("/home", false),
            ("/slow/tree/d1", false),
            ("/slow", false),
        ] {
            assert_eq!(running.clear_of(Path::new(path)), clear, "{path}");
        }
    }

    #[test]
    fn queued_copy_tracks_both_endpoints_before_progress_arrives() {
        let roots = [
            "/media/photos",
            "/media/photos-old",
            "sftp://box/data/",
            "sftp://box/databank/",
        ]
        .map(PathBuf::from);
        let job = copy("/media/photos/trip", "sftp://box/data/uploads");
        assert_eq!(
            &*job.affected_roots(&roots),
            &[roots[0].clone(), roots[2].clone()]
        );
    }

    #[test]
    fn cancellation_and_replug_cannot_authorize_a_stale_request() {
        let mut pending = Removals::default();
        let key = Path::new("/dev/test1");
        let root = PathBuf::from("/media/photos");
        assert!(pending.reserve(key, Some(root.clone()), 3, 7));
        assert!(!pending.reserve(key, Some(root.clone()), 4, 9));
        assert_eq!(pending.cancel(key), Some(7));
        assert!(pending.reserve(key, Some(root), 5, 9));
        assert_eq!(pending.start(key, 3), None);
        assert_eq!(pending.start(key, 5), Some(None));
        assert_eq!(pending.cancel(key), None);
        pending.detach(9);
        assert!(pending.conflicts(&copy("/media/photos/trip", "/home/test")));
    }

    #[test]
    fn removing_a_share_guards_both_ends_but_not_siblings() {
        let mut pending = Removals::default();
        let root = Path::new("smb://test/photos/");
        pending.reserve(root, Some(root.into()), 4, 1);
        assert!(pending.conflicts(&copy("smb://test/photos/jan", "/tmp")));
        assert!(pending.conflicts(&copy("/tmp/note", "smb://test/photos")));
        assert!(!pending.conflicts(&copy("/tmp/note", "smb://test/photos-old")));
        pending.detach(1);
        assert_eq!(pending.start(root, 4), None);
    }

    #[test]
    fn failed_work_prevents_a_queued_disconnect_without_contacting_the_backend() {
        let mut pending = Removals::default();
        let request = Removal::Disconnect("sftp://example.invalid/".into());
        pending.reserve(request.key(), request.root(), 9, 1);
        pending.block(8, None, "Copy");
        let blocked = pending.start(request.key(), 9).unwrap();
        assert!(blocked.as_deref().is_some_and(|e| e.starts_with("Copy ")));
        let event = request.run(blocked);
        assert!(
            matches!(event, Event::DisconnectDone { result: Err(e), .. } if e.starts_with("Copy "))
        );
    }

    #[test]
    fn a_failure_only_blocks_removal_of_volumes_it_touched() {
        let mut pending = Removals::default();
        let photos = Path::new("/dev/photos");
        let backup = Path::new("/dev/backup");
        pending.reserve(photos, Some("/media/photos".into()), 5, 1);
        pending.reserve(backup, Some("/media/backup".into()), 6, 1);
        let failed = copy("/media/photos/trip", "/home/test");
        pending.block(4, Some(&failed), "Copy");
        pending.block(7, Some(&copy("/media/backup/a", "/home/test")), "Move");
        assert!(pending.start(photos, 5).unwrap().is_some());
        assert_eq!(pending.start(backup, 6), Some(None));
    }

    #[test]
    fn removal_waits_only_behind_work_on_its_volume_or_of_unknown_scope() {
        let control =
            |scope: Option<Operation>| OpControl::new(1, scope.map(Arc::new), Arc::default());
        let root = Path::new("/media/backup");
        let unrelated = [control(Some(copy("/media/photos/a", "/home/test")))];
        assert!(idle(unrelated.iter(), root));
        let into = [control(Some(copy("/home/test/a", "/media/backup/b")))];
        assert!(!idle(into.iter(), root));
        let history = [control(Some(Operation::History {
            action: tally_core::operations::HistoryAction::Rename { pairs: Vec::new() },
            direction: HistoryDirection::Undo,
        }))];
        assert!(!idle(history.iter(), root));
        assert!(!idle([control(None)].iter(), root));
        let share = Path::new("sftp://box/data/");
        assert!(idle(unrelated.iter(), share));
        assert!(!idle(
            [control(Some(copy("/tmp/a", "sftp://box/data/in")))].iter(),
            share
        ));
    }
}
