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
    LocalSendReceiver, OfferDecision, Protocol, ReceiverConfig, ReceiverEvent, discover_on_lan,
    generate_pin, send_files,
};
use tally_core::nearby::rclone::{CloudRemote, RcloneClient};
use tally_core::nearby::tailscale::{
    TailscaleClient, TailscaleError, TailscalePeer, TailscaleState, WaitingFile,
};
use tally_core::nearby::{TransferProgress, default_device_name, find_program};
use tally_core::operations::{OpReport, Progress};
use tally_core::plugins::Bundled;

use super::{Event, JobView, OpControl, OpEvent, Services, next_id};

const LOCALSEND_CACHE_TTL: Duration = Duration::from_secs(15);
const TAILSCALE_SETTLE: Duration = Duration::from_secs(8);
const TAILSCALE_POLL: Duration = Duration::from_millis(300);
pub const RECEIVE_ENDED: &str = "The time limit ran out.";
const UNTIL_STOPPED: Duration = Duration::from_secs(365 * 24 * 60 * 60);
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
    receive_jobs: Mutex<HashMap<String, (u64, String, usize)>>,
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

    fn begin_nearby_job(
        &self,
        window: u64,
        label: String,
        destination: Option<PathBuf>,
        items: Vec<PathBuf>,
    ) -> (u64, Arc<AtomicBool>) {
        let id = next_id();
        let control = OpControl::new(window, None, Arc::from([]));
        let cancel = control.cancel.clone();
        self.op_controls.lock().insert(id, control);
        let now = Instant::now();
        let job = JobView {
            id,
            label,
            running: true,
            kind: super::JobKind::Transfer,
            started: Some(now),
            heard: Some(now),
            destination: destination.clone(),
            ..JobView::default()
        };
        self.push(
            window,
            Event::Op {
                id,
                event: OpEvent::Adopted {
                    job: Box::new(job),
                    answer: None,
                },
            },
        );
        self.push(
            window,
            Event::Op {
                id,
                event: OpEvent::Started { destination, items },
            },
        );
        (id, cancel)
    }

    fn finish_nearby_job(
        &self,
        window: u64,
        id: u64,
        operation: String,
        succeeded: usize,
        failed: Vec<(PathBuf, String)>,
        cancelled: bool,
    ) {
        self.op_controls.lock().remove(&id);
        let report = OpReport {
            operation,
            succeeded,
            items: succeeded as u64,
            failed,
            cancelled,
            ..OpReport::default()
        };
        self.push(
            window,
            Event::Op {
                id,
                event: OpEvent::Done {
                    report: Box::new(report),
                },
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
        let (id, cancel) = self.begin_nearby_job(window, label.clone(), None, paths.clone());
        let svc = self.clone();
        self.background(move || {
            let client = TailscaleClient::default();
            let mut last_tick = Instant::now() - PROGRESS_THROTTLE;
            let mut sent_items = 0usize;
            let result = client.send_files(&peer.id, &paths, &cancel, |p| {
                sent_items = p.done_items as usize;
                if last_tick.elapsed() >= PROGRESS_THROTTLE || p.done_bytes == p.total_bytes {
                    last_tick = Instant::now();
                    svc.push(
                        window,
                        Event::Op {
                            id,
                            event: OpEvent::Progress(to_op_progress(&label, p)),
                        },
                    );
                }
            });
            match result {
                Ok(_) => svc.finish_nearby_job(window, id, label, paths.len(), Vec::new(), false),
                Err(TailscaleError::Cancelled) => {
                    svc.finish_nearby_job(window, id, label, sent_items, Vec::new(), true)
                }
                Err(TailscaleError::NeedsPermission { command }) => {
                    let failed_item = paths
                        .get(sent_items)
                        .or_else(|| paths.first())
                        .cloned()
                        .unwrap_or_else(|| PathBuf::from(&peer.label));
                    let msg = format!(
                        "Tailscale needs permission for your account. Run in terminal: {command}"
                    );
                    svc.finish_nearby_job(
                        window,
                        id,
                        label,
                        sent_items,
                        vec![(failed_item, msg)],
                        false,
                    );
                }
                Err(err) => {
                    let failed_item = paths
                        .get(sent_items)
                        .or_else(|| paths.first())
                        .cloned()
                        .unwrap_or_else(|| PathBuf::from(&peer.label));
                    svc.finish_nearby_job(
                        window,
                        id,
                        label,
                        sent_items,
                        vec![(failed_item, err.to_string())],
                        false,
                    );
                }
            }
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
        let (id, cancel) = self.begin_nearby_job(window, label.clone(), None, paths.clone());
        let svc = self.clone();
        self.background(move || {
            let alias = default_device_name();
            let mut last_tick = Instant::now() - PROGRESS_THROTTLE;
            let mut sent_items = 0usize;
            let mut total_items = paths.len();
            let result = send_files(&peer, &alias, &paths, pin.as_deref(), &cancel, |p| {
                sent_items = p.done_items as usize;
                if p.total_items > 0 {
                    total_items = p.total_items as usize;
                }
                if last_tick.elapsed() >= PROGRESS_THROTTLE || p.done_bytes == p.total_bytes {
                    last_tick = Instant::now();
                    svc.push(
                        window,
                        Event::Op {
                            id,
                            event: OpEvent::Progress(to_op_progress(&label, p)),
                        },
                    );
                }
            });
            match result {
                Ok(_) => svc.finish_nearby_job(window, id, label, total_items, Vec::new(), false),
                Err(LocalSendError::Cancelled) => {
                    svc.finish_nearby_job(window, id, label, sent_items, Vec::new(), true)
                }
                Err(LocalSendError::PinRequired) => {
                    svc.op_controls.lock().remove(&id);
                    svc.push(
                        window,
                        Event::Op {
                            id,
                            event: OpEvent::Gone,
                        },
                    );
                    svc.push(
                        window,
                        Event::Nearby(NearbyEvent::LocalSendPinRequired {
                            peer,
                            paths,
                            wrong: had_pin,
                        }),
                    );
                }
                Err(err) => {
                    let failed_item = paths
                        .get(sent_items)
                        .or_else(|| paths.first())
                        .cloned()
                        .unwrap_or_else(|| PathBuf::from(&peer.alias));
                    svc.finish_nearby_job(
                        window,
                        id,
                        label,
                        sent_items,
                        vec![(failed_item, err.to_string())],
                        false,
                    );
                }
            }
        });
    }

    pub fn send_rclone(self: &Arc<Self>, window: u64, remote: CloudRemote, paths: Vec<PathBuf>) {
        let label = format!("Upload to {}", remote.name);
        let (id, cancel) = self.begin_nearby_job(window, label.clone(), None, paths.clone());
        let svc = self.clone();
        self.background(move || {
            let client = RcloneClient::default();
            let mut last_tick = Instant::now() - PROGRESS_THROTTLE;
            let mut sent_items = 0usize;
            let result = client.send_files(&remote.name, &paths, &cancel, |p| {
                sent_items = p.done_items as usize;
                if last_tick.elapsed() >= PROGRESS_THROTTLE || p.done_items == p.total_items {
                    last_tick = Instant::now();
                    svc.push(
                        window,
                        Event::Op {
                            id,
                            event: OpEvent::Progress(to_op_progress(&label, p)),
                        },
                    );
                }
            });
            match result {
                Ok(done) => {
                    svc.finish_nearby_job(window, id, label, done as usize, Vec::new(), false)
                }
                Err(err) if cancel.load(Ordering::Acquire) => {
                    let _ = err;
                    svc.finish_nearby_job(window, id, label, sent_items, Vec::new(), true)
                }
                Err(err) => {
                    let failed_item = paths
                        .get(sent_items)
                        .or_else(|| paths.first())
                        .cloned()
                        .unwrap_or_else(|| PathBuf::from(&remote.name));
                    svc.finish_nearby_job(
                        window,
                        id,
                        label,
                        sent_items,
                        vec![(failed_item, err)],
                        false,
                    );
                }
            }
        });
    }

    pub fn save_taildrop_file(self: &Arc<Self>, window: u64, file: WaitingFile, dest_dir: PathBuf) {
        let label = format!("Save {}", file.name);
        let (id, cancel) = self.begin_nearby_job(
            window,
            label.clone(),
            Some(dest_dir.clone()),
            vec![PathBuf::from(&file.name)],
        );
        let svc = self.clone();
        self.background(move || {
            let client = TailscaleClient::default();
            let mut last_tick = Instant::now() - PROGRESS_THROTTLE;
            let result =
                client.save_waiting_file(&file.name, Some(file.size), &dest_dir, &cancel, |p| {
                    if last_tick.elapsed() >= PROGRESS_THROTTLE || p.done_bytes == p.total_bytes {
                        last_tick = Instant::now();
                        svc.push(
                            window,
                            Event::Op {
                                id,
                                event: OpEvent::Progress(to_op_progress(&label, p)),
                            },
                        );
                    }
                });
            match result {
                Ok(_) => {
                    svc.finish_nearby_job(window, id, label, 1, Vec::new(), false);
                    let state = client.status();
                    let (waiting, waiting_error) = match client.waiting_files() {
                        Ok(files) => (files, None),
                        Err(err) => (Vec::new(), Some(err.to_string())),
                    };
                    svc.push(
                        window,
                        Event::Nearby(NearbyEvent::TailscaleLoaded {
                            state,
                            waiting,
                            waiting_error,
                        }),
                    );
                }
                Err(TailscaleError::Cancelled) => {
                    svc.finish_nearby_job(window, id, label, 0, Vec::new(), true)
                }
                Err(err) => {
                    svc.finish_nearby_job(
                        window,
                        id,
                        label,
                        0,
                        vec![(PathBuf::from(&file.name), err.to_string())],
                        false,
                    );
                }
            }
        });
    }

    pub fn discard_taildrop_file(self: &Arc<Self>, window: u64, name: String) {
        let svc = self.clone();
        self.background(move || {
            let client = TailscaleClient::default();
            if let Err(err) = client.discard_waiting_file(&name) {
                svc.push(
                    window,
                    Event::Nearby(NearbyEvent::ActionError {
                        title: format!("Could not discard {name}"),
                        detail: err.to_string(),
                        location: "Taildrop",
                    }),
                );
            }
            let state = client.status();
            let (waiting, waiting_error) = match client.waiting_files() {
                Ok(files) => (files, None),
                Err(err) => (Vec::new(), Some(err.to_string())),
            };
            svc.push(
                window,
                Event::Nearby(NearbyEvent::TailscaleLoaded {
                    state,
                    waiting,
                    waiting_error,
                }),
            );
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
        let (id, cancel) =
            self.begin_nearby_job(window, label.clone(), Some(dest_dir.clone()), items);
        self.nearby
            .receive_jobs
            .lock()
            .insert(offer.session_id.clone(), (id, label, 0));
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
                    let forward_svc = svc.clone();
                    let _ = std::thread::Builder::new()
                        .name("tally-localsend-events".into())
                        .spawn(move || {
                            let mut last_tick = Instant::now() - PROGRESS_THROTTLE;
                            for event in events {
                                match event {
                                    ReceiverEvent::Offer(offer) => {
                                        forward_svc.push(
                                            window,
                                            Event::Nearby(NearbyEvent::ReceiveOffer(offer)),
                                        );
                                    }
                                    ReceiverEvent::Progress {
                                        session_id,
                                        progress,
                                    } => {
                                        if let Some((job_id, label, done)) = forward_svc
                                            .nearby
                                            .receive_jobs
                                            .lock()
                                            .get_mut(&session_id)
                                        {
                                            *done = progress.done_items as usize;
                                            if last_tick.elapsed() >= PROGRESS_THROTTLE
                                                || progress.done_bytes == progress.total_bytes
                                            {
                                                last_tick = Instant::now();
                                                forward_svc.push(
                                                    window,
                                                    Event::Op {
                                                        id: *job_id,
                                                        event: OpEvent::Progress(to_op_progress(
                                                            label, &progress,
                                                        )),
                                                    },
                                                );
                                            }
                                        }
                                        forward_svc.push(
                                            window,
                                            Event::Nearby(NearbyEvent::ReceiveProgress(progress)),
                                        );
                                    }
                                    ReceiverEvent::Completed {
                                        session_id,
                                        sender_alias,
                                        saved_files,
                                    } => {
                                        if let Some((job_id, label, _)) = forward_svc
                                            .nearby
                                            .receive_jobs
                                            .lock()
                                            .remove(&session_id)
                                        {
                                            forward_svc.finish_nearby_job(
                                                window,
                                                job_id,
                                                label,
                                                saved_files.len(),
                                                Vec::new(),
                                                false,
                                            );
                                        }
                                        forward_svc.push(
                                            window,
                                            Event::Nearby(NearbyEvent::ReceiveCompleted {
                                                sender_alias,
                                                saved_files,
                                            }),
                                        );
                                    }
                                    ReceiverEvent::Failed {
                                        session_id,
                                        reason,
                                        cancelled,
                                    } => {
                                        if let Some((job_id, label, done)) = forward_svc
                                            .nearby
                                            .receive_jobs
                                            .lock()
                                            .remove(&session_id)
                                        {
                                            let failed = if cancelled {
                                                Vec::new()
                                            } else {
                                                vec![(PathBuf::from(&label), reason.clone())]
                                            };
                                            forward_svc.finish_nearby_job(
                                                window, job_id, label, done, failed, cancelled,
                                            );
                                        }
                                        if !cancelled {
                                            forward_svc.push(
                                                window,
                                                Event::Nearby(NearbyEvent::ReceiveFailed {
                                                    reason,
                                                }),
                                            );
                                        }
                                    }
                                    ReceiverEvent::Stopped { reason } => {
                                        for (_, (job_id, label, done)) in
                                            forward_svc.nearby.receive_jobs.lock().drain()
                                        {
                                            forward_svc.finish_nearby_job(
                                                window,
                                                job_id,
                                                label,
                                                done,
                                                Vec::new(),
                                                true,
                                            );
                                        }
                                        let msg = match reason {
                                            tally_core::nearby::localsend::StopReason::Manual => {
                                                None
                                            }
                                            tally_core::nearby::localsend::StopReason::Expired => {
                                                Some(RECEIVE_ENDED.into())
                                            }
                                            tally_core::nearby::localsend::StopReason::Error(e) => {
                                                Some(e)
                                            }
                                        };
                                        forward_svc.push(
                                            window,
                                            Event::Nearby(NearbyEvent::ReceiveStopped {
                                                reason: msg,
                                            }),
                                        );
                                        break;
                                    }
                                }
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
            let result = match find_program("sshfs") {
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
