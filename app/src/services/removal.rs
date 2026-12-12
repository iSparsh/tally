use super::*;
use tally_core::mounts::{self, Drive};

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
            Self::Check(drive) if error.is_none() => {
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
            Self::Check(drive) => Event::DriveDone {
                device: drive.device,
                name: drive.name,
                action: DriveAction::Eject,
                result: Err(error.unwrap()),
            },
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
    let mut message = format!("{error:#}");
    let Some(root) = root else { return message };
    let busy = error.chain().any(|cause| {
        matches!(cause.downcast_ref::<zbus::Error>(), Some(zbus::Error::MethodError(name, ..))
            if name.as_str() == "org.freedesktop.UDisks2.Error.DeviceBusy")
            || cause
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

fn perform(error: Option<String>, work: impl FnOnce() -> anyhow::Result<()>) -> Result<(), String> {
    if let Some(error) = error {
        return Err(error);
    }
    guarded(work)?.map_err(|e| format!("{e:#}"))
}

pub(super) enum Work {
    Files(OperationRequest),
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
    blocked: bool,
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
                blocked: false,
            },
        );
        true
    }

    fn start(&mut self, key: &Path, id: u64) -> Option<bool> {
        let ticket = self.0.get_mut(key)?;
        if ticket.id != id || ticket.started {
            return None;
        }
        ticket.started = true;
        Some(ticket.blocked)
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

    pub(super) fn block(&mut self, id: u64) {
        for ticket in self.0.values_mut().filter(|t| t.id > id && !t.started) {
            ticket.blocked = true;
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

impl Operation {
    pub(super) fn affected_roots(&self, roots: &[PathBuf]) -> Arc<[PathBuf]> {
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
        let covered = |path: &PathBuf| {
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
            } => covered(dest) || paths.iter().any(covered),
            Self::Delete { targets, .. } => targets.iter().any(|target| covered(&target.path)),
            Self::Trash { paths } => paths.iter().any(covered),
            Self::CreateDir { parent, .. } | Self::CreateFile { parent, .. } => covered(parent),
            Self::CreateLink { target, link, .. } => covered(target) || covered(link),
            Self::Rename { path, .. } => covered(path),
            Self::BatchRename { pairs } => pairs.iter().any(|(a, b)| covered(a) || covered(b)),
            Self::Extract { archive, dest, .. } => covered(archive) || covered(dest),
            Self::Restore { entries } => entries
                .iter()
                .any(|entry| covered(&entry.path) || entry.real_path.as_ref().is_some_and(covered)),
            Self::History { .. } => true,
        }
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
        if !pending.reserve(request.key(), request.root(), id, window) {
            return Err("Removal is already in progress".into());
        }
        if self
            .operations
            .send(Work::Remove {
                window,
                id,
                request: Box::new(request),
            })
            .is_err()
        {
            pending.0.retain(|_, t| t.id != id);
            return Err("The file operation worker is unavailable".into());
        }
        Ok(())
    }

    pub(super) fn run_work(&self, work: Work) {
        match work {
            Work::Files(OperationRequest {
                window,
                id,
                operation,
            }) => {
                if guarded(|| self.execute_operation(window, id, operation)).is_err() {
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
                let Some(blocked) = self.removals.lock().start(&key, id) else {
                    return;
                };
                self.wake();
                let error = blocked.then(|| "A file operation failed or was cancelled. Check its results, then try removal again.".to_owned());
                let exclusive = if error.is_some() || matches!(*request, Removal::Check(_)) {
                    Ok(None)
                } else {
                    request
                        .root()
                        .map(|root| {
                            let guard = self.readers.release(&root)?;
                            self.palette_indexes
                                .lock()
                                .retain(|(path, _)| !path.starts_with(&root));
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
        assert_eq!(pending.start(key, 5), Some(false));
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
        pending.block(8);
        let blocked = pending.start(request.key(), 9).unwrap();
        assert!(blocked);
        let event = request.run(blocked.then(|| "failed transfer".into()));
        assert!(
            matches!(event, Event::DisconnectDone { result: Err(e), .. } if e == "failed transfer")
        );
    }
}
