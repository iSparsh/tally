use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tally_core::nearby::connect::{
    ConnectSpec, ManagedKind, ManagedMount, ManagedMounts, finish_unmount_running,
    fusermount_available, sshfs_available, start_rclone_mount, start_sshfs_mount,
};
use tally_core::nearby::localsend::{
    DEFAULT_PORT, DEFAULT_SESSION_IDLE_TIMEOUT, IncomingOffer, LocalSendError, LocalSendPeer,
    LocalSendReceiver, OfferDecision, Protocol, ReceiverConfig, ReceiverEvent, StopReason,
    discover_on_lan, generate_pin, send_files,
};
use tally_core::nearby::rclone::{CloudRemote, RcloneClient};
use tally_core::nearby::tailscale::{
    TailscaleClient, TailscaleError, TailscalePeer, TailscaleState, WaitingFile,
};
use tally_core::nearby::{TransferProgress, default_device_name};
use tally_core::operations::{OpReport, Progress};
use tally_core::plugins::Bundled;

use super::{Event, JobView, OpControl, OpEvent, Services, next_id};

const LOCALSEND_CACHE_TTL: Duration = Duration::from_secs(15);
const TAILSCALE_SETTLE: Duration = Duration::from_secs(8);
const TAILSCALE_POLL: Duration = Duration::from_millis(300);
pub const RECEIVE_ENDED: &str = "The time limit ran out.";
const UNTIL_STOPPED: Duration = Duration::from_secs(365 * 24 * 60 * 60);
const RECEIVE_THREAD: &str = "tally-localsend-events";
const PROGRESS_THROTTLE: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TailscaleAsk {
    Start,
    Connect,
    Disconnect,
    SignIn,
}

impl TailscaleAsk {
    fn settles(self) -> Option<bool> {
        match self {
            Self::Connect => Some(true),
            Self::Disconnect => Some(false),
            Self::Start | Self::SignIn => None,
        }
    }
}

pub fn sign_in_key(which: Bundled) -> String {
    format!("sign-in:{which:?}")
}

#[derive(Debug)]
pub enum NearbyEvent {
    TailscaleAnswered {
        ask: TailscaleAsk,
        page: Option<String>,
        result: Result<(), TailscaleError>,
    },
    DriveSignedIn {
        which: Bundled,
        result: Result<String, String>,
    },
    TailscaleLoaded {
        state: TailscaleState,
        waiting: Vec<WaitingFile>,
        waiting_error: Option<String>,
    },
    LocalSendPeers(Result<Vec<LocalSendPeer>, String>),
    ActionError {
        title: String,
        detail: String,
        location: &'static str,
    },
    ReceiveStarted {
        alias: String,
        pin: Option<String>,
        expires_at: Option<Instant>,
        dest_dir: PathBuf,
    },
    ReceiveStopped {
        reason: Option<String>,
    },
    ReceiveOffer(IncomingOffer),
    ReceiveProgress(TransferProgress),
    ReceiveCompleted {
        sender_alias: String,
        saved_files: Vec<PathBuf>,
    },
    ReceiveFailed {
        reason: String,
    },
    LocalSendPinRequired {
        peer: LocalSendPeer,
        paths: Vec<PathBuf>,
        wrong: bool,
    },
    MountDone {
        key: String,
        label: String,
        result: Result<PathBuf, String>,
        open: bool,
        managed_mounts: Vec<ManagedMount>,
    },
    UnmountDone {
        path: PathBuf,
        label: String,
        result: Result<(), String>,
        managed_mounts: Vec<ManagedMount>,
    },
}

#[derive(Default)]
pub struct NearbyServices {
    managed_mounts: Mutex<ManagedMounts>,
    mount_cancels: Mutex<HashMap<String, Arc<AtomicBool>>>,
    receiver: Mutex<Option<LocalSendReceiver>>,
    receive_jobs: Mutex<HashMap<String, Transfer>>,
    localsend_cache: Mutex<Option<(Instant, Vec<LocalSendPeer>)>>,
    localsend_scan_cancel: Mutex<Option<Arc<AtomicBool>>>,
}

impl NearbyServices {
    pub fn cleanup(&self) {
        if let Some(cancel) = self.localsend_scan_cancel.lock().take() {
            cancel.store(true, Ordering::Release);
        }
        for cancel in self.mount_cancels.lock().drain().map(|(_, c)| c) {
            cancel.store(true, Ordering::Release);
        }
        if let Some(mut rx) = self.receiver.lock().take() {
            rx.stop();
        }
        self.managed_mounts.lock().unmount_all();
    }
}

fn to_op_progress(operation: &str, p: &TransferProgress) -> Progress {
    Progress {
        operation: if p.phase.is_empty() {
            operation.to_string()
        } else {
            p.phase.clone()
        },
        current: PathBuf::from(&p.current),
        done_items: p.done_items,
        total_items: p.total_items,
        done_bytes: p.done_bytes,
        total_bytes: p.total_bytes,
        paused: false,
        ..Progress::default()
    }
}

struct Transfer {
    window: u64,
    id: u64,
    label: String,
    items: Vec<PathBuf>,
    done: usize,
    total: usize,
    reported: Option<Instant>,
}

enum TransferEnd {
    Done,
    Cancelled,
    Failed(String),
}

impl TransferEnd {
    fn of<T>(result: Result<T, impl ToString>, cancel: &AtomicBool) -> Self {
        match result {
            Ok(_) => Self::Done,
            Err(_) if cancel.load(Ordering::Acquire) => Self::Cancelled,
            Err(error) => Self::Failed(error.to_string()),
        }
    }
}

impl Services {
    pub fn cleanup_nearby(&self) {
        self.nearby.cleanup();
    }

    pub fn managed_mounts_snapshot(&self) -> Vec<ManagedMount> {
        self.nearby.managed_mounts.lock().list()
    }

    pub fn wanted_drives(&self) -> Vec<CloudRemote> {
        let wanted: Vec<Bundled> = self.bundled().drives().collect();
        if wanted.is_empty() {
            return Vec::new();
        }
        tally_core::nearby::rclone::discover_remotes()
            .into_iter()
            .filter(|remote| wanted.contains(&Bundled::for_backend(&remote.backend)))
            .collect()
    }

    pub fn bundled_switched(self: &Arc<Self>, window: u64, which: Bundled, on: bool) {
        if which == Bundled::LocalSend && !on {
            self.stop_localsend_receive(window);
        }
        if !which.is_drive() {
            return;
        }
        if on {
            self.refresh_places();
            return;
        }
        let svc = self.clone();
        self.background(move || {
            let gone: Vec<String> = tally_core::nearby::rclone::discover_remotes()
                .into_iter()
                .filter(|remote| Bundled::for_backend(&remote.backend) == which)
                .map(|remote| remote.name)
                .collect();
            for mount in svc.managed_mounts_snapshot() {
                if let ManagedKind::Rclone { remote } = &mount.kind
                    && gone.contains(remote)
                {
                    svc.unmount_network_mount(window, mount.mountpoint, mount.label);
                }
            }
            svc.refresh_places();
        });
    }

    pub fn sign_in_drive(self: &Arc<Self>, window: u64, which: Bundled) {
        let backend = match which {
            Bundled::GoogleDrive => "drive",
            Bundled::OneDrive => "onedrive",
            _ => return,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let key = sign_in_key(which);
        if let Some(earlier) = self
            .nearby
            .mount_cancels
            .lock()
            .insert(key.clone(), cancel.clone())
        {
            earlier.store(true, Ordering::Release);
        }
        let svc = self.clone();
        self.background(move || {
            let result = RcloneClient::default().sign_in(backend, &cancel);
            svc.nearby.mount_cancels.lock().remove(&key);
            svc.refresh_places();
            svc.push(
                window,
                Event::Nearby(NearbyEvent::DriveSignedIn {
                    which,
                    result: result.map_err(|error| {
                        if cancel.load(Ordering::Acquire) {
                            String::new()
                        } else {
                            error
                        }
                    }),
                }),
            );
        });
    }

    pub fn ask_tailscale(self: &Arc<Self>, window: u64, ask: TailscaleAsk) {
        let svc = self.clone();
        self.background(move || {
            let client = TailscaleClient::default();
            let mut page = None;
            let result = match ask {
                TailscaleAsk::Start => client.start_service(),
                TailscaleAsk::Connect => client.set_connected(true),
                TailscaleAsk::Disconnect => client.set_connected(false),
                TailscaleAsk::SignIn => client.sign_in().map(|found| page = found),
            };
            svc.push(
                window,
                Event::Nearby(NearbyEvent::TailscaleAnswered { ask, page, result }),
            );
            if let Some(wanted) = ask.settles() {
                let deadline = Instant::now() + TAILSCALE_SETTLE;
                while client.status().is_ready() != wanted && Instant::now() < deadline {
                    std::thread::sleep(TAILSCALE_POLL);
                }
            }
            svc.load_tailscale(window);
        });
    }

    pub fn refresh_tailscale(self: &Arc<Self>, window: u64) {
        let svc = self.clone();
        self.background(move || svc.load_tailscale(window));
    }

    fn load_tailscale(&self, window: u64) {
        if cfg!(test) {
            return;
        }
        let client = TailscaleClient::default();
        let state = client.status();
        let (waiting, waiting_error) = if matches!(
            state,
            TailscaleState::Ready {
                taildrop_enabled: true,
                ..
            }
        ) {
            match client.waiting_files() {
                Ok(files) => (files, None),
                Err(err) => (Vec::new(), Some(err.to_string())),
            }
        } else {
            (Vec::new(), None)
        };
        self.push(
            window,
            Event::Nearby(NearbyEvent::TailscaleLoaded {
                state,
                waiting,
                waiting_error,
            }),
        );
    }

    pub fn cancel_mount(&self, key: &str) {
        if let Some(cancel) = self.nearby.mount_cancels.lock().get(key) {
            cancel.store(true, Ordering::Release);
        }
    }

    fn begin_transfer(
        &self,
        window: u64,
        label: String,
        destination: Option<PathBuf>,
        items: Vec<PathBuf>,
    ) -> (Transfer, Arc<AtomicBool>) {
        let id = next_id();
        let control = OpControl::new(window, None, Arc::from([]));
        let cancel = control.cancel.clone();
        self.op_controls.lock().insert(id, control);
        let now = Instant::now();
        let job = JobView {
            id,
            label: label.clone(),
            running: true,
            kind: super::JobKind::Transfer,
            started: Some(now),
            heard: Some(now),
            destination: destination.clone(),
            ..JobView::default()
        };
        let transfer = Transfer {
            window,
            id,
            label,
            items: items.clone(),
            done: 0,
            total: items.len(),
            reported: None,
        };
        self.push_op(
            &transfer,
            OpEvent::Adopted {
                job: Box::new(job),
                answer: None,
            },
        );
        self.push_op(&transfer, OpEvent::Started { destination, items });
        (transfer, cancel)
    }

    fn push_op(&self, transfer: &Transfer, event: OpEvent) {
        self.push(
            transfer.window,
            Event::Op {
                id: transfer.id,
                event,
            },
        );
    }

    fn progress_transfer(&self, transfer: &mut Transfer, p: &TransferProgress) {
        transfer.done = p.done_items as usize;
        if p.total_items > 0 {
            transfer.total = p.total_items as usize;
        }
        let finished =
            p.done_items == p.total_items || (p.total_bytes > 0 && p.done_bytes == p.total_bytes);
        if finished
            || transfer
                .reported
                .is_none_or(|at| at.elapsed() >= PROGRESS_THROTTLE)
        {
            transfer.reported = Some(Instant::now());
            self.push_op(
                transfer,
                OpEvent::Progress(to_op_progress(&transfer.label, p)),
            );
        }
    }

    fn finish_transfer(&self, transfer: Transfer, end: TransferEnd) {
        self.op_controls.lock().remove(&transfer.id);
        let mut report = OpReport {
            succeeded: transfer.done,
            ..OpReport::default()
        };
        match end {
            TransferEnd::Done => report.succeeded = transfer.total,
            TransferEnd::Cancelled => report.cancelled = true,
            TransferEnd::Failed(reason) => {
                let item = transfer
                    .items
                    .get(transfer.done)
                    .or_else(|| transfer.items.first())
                    .cloned()
                    .unwrap_or_else(|| PathBuf::from(&transfer.label));
                report.failed.push((item, reason));
            }
        }
        report.items = report.succeeded as u64;
        report.operation = transfer.label.clone();
        self.push_op(
            &transfer,
            OpEvent::Done {
                report: Box::new(report),
            },
        );
    }

    pub fn refresh_nearby(self: &Arc<Self>, window: u64, force_localsend: bool) {
        let (tailscale, localsend) = {
            let wanted = self.bundled();
            (
                wanted.is_on(Bundled::Tailscale),
                wanted.is_on(Bundled::LocalSend),
            )
        };
        if tailscale {
            self.refresh_tailscale(window);
        }
        if !localsend || cfg!(test) {
            return;
        }

        if !force_localsend
            && let Some((at, peers)) = self.nearby.localsend_cache.lock().clone()
            && at.elapsed() < LOCALSEND_CACHE_TTL
        {
            self.push(
                window,
                Event::Nearby(NearbyEvent::LocalSendPeers(Ok(peers))),
            );
            return;
        }

        let cancel = Arc::new(AtomicBool::new(false));
        if let Some(prev) = self
            .nearby
            .localsend_scan_cancel
            .lock()
            .replace(cancel.clone())
        {
            prev.store(true, Ordering::Release);
        }

        let svc = self.clone();
        self.background(move || {
            let alias = default_device_name();
            let result = discover_on_lan(&alias, &cancel);
            if !cancel.load(Ordering::Acquire) {
                match result {
                    Ok(peers) => {
                        *svc.nearby.localsend_cache.lock() = Some((Instant::now(), peers.clone()));
                        svc.push(
                            window,
                            Event::Nearby(NearbyEvent::LocalSendPeers(Ok(peers))),
                        );
                    }
                    Err(err) => {
                        svc.push(
                            window,
                            Event::Nearby(NearbyEvent::LocalSendPeers(Err(err.to_string()))),
                        );
                    }
                }
            }
        });
    }

    pub fn send_taildrop(self: &Arc<Self>, window: u64, peer: TailscalePeer, paths: Vec<PathBuf>) {
        let label = format!("Send to {}", peer.label);
        let (mut transfer, cancel) = self.begin_transfer(window, label, None, paths.clone());
        let svc = self.clone();
        self.background(move || {
            let result = TailscaleClient::default().send_files(&peer.id, &paths, &cancel, |p| {
                svc.progress_transfer(&mut transfer, p);
            });
            svc.finish_transfer(transfer, TransferEnd::of(result, &cancel));
        });
    }

    pub fn send_localsend(
        self: &Arc<Self>,
        window: u64,
        peer: LocalSendPeer,
        paths: Vec<PathBuf>,
        pin: Option<String>,
    ) {
        let had_pin = pin.as_deref().is_some_and(|p| !p.is_empty());
        let label = format!("Send to {}", peer.alias);
        let (mut transfer, cancel) = self.begin_transfer(window, label, None, paths.clone());
        let svc = self.clone();
        self.background(move || {
            let alias = default_device_name();
            let result = send_files(&peer, &alias, &paths, pin.as_deref(), &cancel, |p| {
                svc.progress_transfer(&mut transfer, p);
            });
            if !matches!(result, Err(LocalSendError::PinRequired)) {
                svc.finish_transfer(transfer, TransferEnd::of(result, &cancel));
                return;
            }
            svc.op_controls.lock().remove(&transfer.id);
            svc.push_op(&transfer, OpEvent::Gone);
            svc.push(
                window,
                Event::Nearby(NearbyEvent::LocalSendPinRequired {
                    peer,
                    paths,
                    wrong: had_pin,
                }),
            );
        });
    }

    pub fn send_rclone(self: &Arc<Self>, window: u64, remote: CloudRemote, paths: Vec<PathBuf>) {
        let label = format!("Upload to {}", remote.name);
        let (mut transfer, cancel) = self.begin_transfer(window, label, None, paths.clone());
        let svc = self.clone();
        self.background(move || {
            let result = RcloneClient::default().send_files(&remote.name, &paths, &cancel, |p| {
                svc.progress_transfer(&mut transfer, p);
            });
            svc.finish_transfer(transfer, TransferEnd::of(result, &cancel));
        });
    }

    pub fn save_taildrop_file(self: &Arc<Self>, window: u64, file: WaitingFile, dest_dir: PathBuf) {
        let (mut transfer, cancel) = self.begin_transfer(
            window,
            format!("Save {}", file.name),
            Some(dest_dir.clone()),
            vec![PathBuf::from(&file.name)],
        );
        let svc = self.clone();
        self.background(move || {
            let result = TailscaleClient::default().save_waiting_file(
                &file.name,
                Some(file.size),
                &dest_dir,
                &cancel,
                |p| svc.progress_transfer(&mut transfer, p),
            );
            let saved = result.is_ok();
            svc.finish_transfer(transfer, TransferEnd::of(result, &cancel));
            if saved {
                svc.load_tailscale(window);
            }
        });
    }

    pub fn discard_taildrop_file(self: &Arc<Self>, window: u64, name: String) {
        let svc = self.clone();
        self.background(move || {
            if let Err(err) = TailscaleClient::default().discard_waiting_file(&name) {
                svc.push(
                    window,
                    Event::Nearby(NearbyEvent::ActionError {
                        title: format!("Could not discard {name}"),
                        detail: err.to_string(),
                        location: "Taildrop",
                    }),
                );
            }
            svc.load_tailscale(window);
        });
    }

    pub fn accept_localsend_offer(
        self: &Arc<Self>,
        window: u64,
        offer: IncomingOffer,
        dest_dir: PathBuf,
    ) {
        let label = format!("Receive from {}", offer.sender_alias);
        let items: Vec<PathBuf> = offer
            .files
            .iter()
            .map(|f| PathBuf::from(&f.display_name))
            .collect();
        let (transfer, cancel) = self.begin_transfer(window, label, Some(dest_dir.clone()), items);
        self.nearby
            .receive_jobs
            .lock()
            .insert(offer.session_id.clone(), transfer);
        let _ = offer
            .decision
            .send(OfferDecision::Accept { dest_dir, cancel });
    }

    pub fn start_localsend_receive(
        self: &Arc<Self>,
        window: u64,
        dest_dir: PathBuf,
        require_pin: bool,
    ) {
        let limit = self.bundled().receive_for;
        let svc = self.clone();
        self.background(move || {
            if let Some(mut existing) = svc.nearby.receiver.lock().take() {
                existing.stop();
            }
            let alias = default_device_name();
            let pin = if require_pin {
                match generate_pin() {
                    Ok(p) => Some(p),
                    Err(err) => {
                        svc.push(
                            window,
                            Event::Nearby(NearbyEvent::ReceiveStopped {
                                reason: Some(err.to_string()),
                            }),
                        );
                        return;
                    }
                }
            } else {
                None
            };
            let config = ReceiverConfig {
                alias: alias.clone(),
                dest_dir: dest_dir.clone(),
                pin: pin.clone(),
                bind_addr: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                port: DEFAULT_PORT,
                protocol: Protocol::Https,
                multicast: true,
                duration: limit.unwrap_or(UNTIL_STOPPED),
                session_idle_timeout: DEFAULT_SESSION_IDLE_TIMEOUT,
            };
            let started = LocalSendReceiver::start(config.clone())
                .or_else(|_| LocalSendReceiver::start(ReceiverConfig { port: 0, ..config }));
            match started {
                Ok(rx) => {
                    let expires_at = limit.map(|_| rx.expires_at);
                    let events = rx.events().clone();
                    *svc.nearby.receiver.lock() = Some(rx);
                    svc.push(
                        window,
                        Event::Nearby(NearbyEvent::ReceiveStarted {
                            alias,
                            pin,
                            expires_at,
                            dest_dir,
                        }),
                    );
                    let forward = svc.clone();
                    let _ = std::thread::Builder::new()
                        .name(RECEIVE_THREAD.into())
                        .spawn(move || {
                            for event in events {
                                forward.forward_receive(window, event);
                            }
                        });
                }
                Err(err) => {
                    svc.push(
                        window,
                        Event::Nearby(NearbyEvent::ReceiveStopped {
                            reason: Some(err.to_string()),
                        }),
                    );
                }
            }
        });
    }

    fn forward_receive(&self, window: u64, event: ReceiverEvent) {
        let jobs = &self.nearby.receive_jobs;
        let event = match event {
            ReceiverEvent::Offer(offer) => NearbyEvent::ReceiveOffer(offer),
            ReceiverEvent::Progress {
                session_id,
                progress,
            } => {
                if let Some(transfer) = jobs.lock().get_mut(&session_id) {
                    self.progress_transfer(transfer, &progress);
                }
                NearbyEvent::ReceiveProgress(progress)
            }
            ReceiverEvent::Completed {
                session_id,
                sender_alias,
                saved_files,
            } => {
                let transfer = jobs.lock().remove(&session_id);
                if let Some(mut transfer) = transfer {
                    transfer.total = saved_files.len();
                    self.finish_transfer(transfer, TransferEnd::Done);
                }
                NearbyEvent::ReceiveCompleted {
                    sender_alias,
                    saved_files,
                }
            }
            ReceiverEvent::Failed {
                session_id,
                reason,
                cancelled,
            } => {
                let transfer = jobs.lock().remove(&session_id);
                if let Some(transfer) = transfer {
                    let end = if cancelled {
                        TransferEnd::Cancelled
                    } else {
                        TransferEnd::Failed(reason.clone())
                    };
                    self.finish_transfer(transfer, end);
                }
                if cancelled {
                    return;
                }
                NearbyEvent::ReceiveFailed { reason }
            }
            ReceiverEvent::Stopped { reason } => {
                let unfinished: Vec<Transfer> = jobs.lock().drain().map(|(_, t)| t).collect();
                for transfer in unfinished {
                    self.finish_transfer(transfer, TransferEnd::Cancelled);
                }
                NearbyEvent::ReceiveStopped {
                    reason: match reason {
                        StopReason::Manual => None,
                        StopReason::Expired => Some(RECEIVE_ENDED.into()),
                        StopReason::Error(error) => Some(error),
                    },
                }
            }
        };
        self.push(window, Event::Nearby(event));
    }

    pub fn stop_localsend_receive(self: &Arc<Self>, window: u64) {
        let svc = self.clone();
        self.background(move || {
            if let Some(mut rx) = svc.nearby.receiver.lock().take() {
                rx.stop();
            }
            svc.push(
                window,
                Event::Nearby(NearbyEvent::ReceiveStopped { reason: None }),
            );
        });
    }

    pub fn mount_cloud_remote(self: &Arc<Self>, window: u64, remote: CloudRemote, open: bool) {
        let key = format!("cloud:{}", remote.name);
        let label = remote.name.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        self.nearby
            .mount_cancels
            .lock()
            .insert(key.clone(), cancel.clone());
        let svc = self.clone();
        self.background(move || {
            let client = RcloneClient::default();
            let result = match client.binary {
                None => Err("rclone is not installed.".into()),
                Some(_) if !fusermount_available() => Err("FUSE is not installed.".into()),
                Some(bin) => {
                    let (existing, base_dir, mount_check) = {
                        let guard = svc.nearby.managed_mounts.lock();
                        (
                            guard.mountpoint_for_rclone(&remote.name),
                            guard.base_dir().to_path_buf(),
                            guard.mount_check(),
                        )
                    };
                    if let Some(mp) = existing
                        && mount_check(&mp)
                    {
                        Ok(mp)
                    } else {
                        start_rclone_mount(
                            &base_dir,
                            &remote.name,
                            &remote.name,
                            &bin,
                            client.config_path.as_deref(),
                            mount_check,
                            &cancel,
                        )
                        .map(|running| svc.nearby.managed_mounts.lock().insert(running))
                    }
                }
            };
            svc.nearby.mount_cancels.lock().remove(&key);
            let managed_mounts = svc.managed_mounts_snapshot();
            if result.is_ok() {
                svc.refresh_places();
            }
            svc.push(
                window,
                Event::Nearby(NearbyEvent::MountDone {
                    key,
                    label,
                    result,
                    open,
                    managed_mounts,
                }),
            );
        });
    }

    pub fn mount_sshfs_server(self: &Arc<Self>, window: u64, spec: ConnectSpec) {
        let label = spec.effective_label();
        let key = format!("sshfs:{label}");
        let cancel = Arc::new(AtomicBool::new(false));
        self.nearby
            .mount_cancels
            .lock()
            .insert(key.clone(), cancel.clone());
        let svc = self.clone();
        self.background(move || {
            let result = match tally_core::xdg::which("sshfs") {
                None if !sshfs_available() => {
                    Err("sshfs is not installed. Use SFTP directly or install sshfs.".into())
                }
                None => Err("sshfs is not installed.".into()),
                Some(_) if !fusermount_available() => {
                    Err("fusermount3 is not installed. Install fuse3 to mount with sshfs.".into())
                }
                Some(bin) => match spec.sshfs_target() {
                    Err(e) => Err(e),
                    Ok(target) => {
                        let (existing, base_dir, mount_check) = {
                            let guard = svc.nearby.managed_mounts.lock();
                            (
                                guard.mountpoint_for_sshfs(&target),
                                guard.base_dir().to_path_buf(),
                                guard.mount_check(),
                            )
                        };
                        if let Some(mp) = existing
                            && mount_check(&mp)
                        {
                            Ok(mp)
                        } else {
                            start_sshfs_mount(&base_dir, &spec, &bin, mount_check, &cancel)
                                .map(|running| svc.nearby.managed_mounts.lock().insert(running))
                        }
                    }
                },
            };
            svc.nearby.mount_cancels.lock().remove(&key);
            let managed_mounts = svc.managed_mounts_snapshot();
            if result.is_ok() {
                svc.refresh_places();
            }
            svc.push(
                window,
                Event::Nearby(NearbyEvent::MountDone {
                    key,
                    label,
                    result,
                    open: true,
                    managed_mounts,
                }),
            );
        });
    }

    pub fn unmount_network_mount(self: &Arc<Self>, window: u64, path: PathBuf, label: String) {
        let svc = self.clone();
        self.background(move || {
            let (taken, unmount_fn) = {
                let mut guard = svc.nearby.managed_mounts.lock();
                (guard.take_running(&path), guard.unmount_fn())
            };
            let result = match taken {
                Some(running) => match finish_unmount_running(&path, running, unmount_fn) {
                    Ok(()) => Ok(()),
                    Err(failed) => {
                        let (err, restored) = *failed;
                        svc.nearby.managed_mounts.lock().restore(restored);
                        Err(err)
                    }
                },
                None => tally_core::mounts::unmount_fuse(&path).map_err(|e| e.to_string()),
            };
            let managed_mounts = svc.managed_mounts_snapshot();
            if result.is_ok() {
                svc.refresh_places();
            }
            svc.push(
                window,
                Event::Nearby(NearbyEvent::UnmountDone {
                    path,
                    label,
                    result,
                    managed_mounts,
                }),
            );
        });
    }
}
