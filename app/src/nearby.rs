use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use rune::{
    Anim, Color, Cx, DropFeedback, El, Key, KeyEvent, ScrollSpec, TextEdit, Tx, col, el, icon, row,
    text,
};
use rune_kit::{
    Button, ButtonVariant, Callout, ControlSize, Divider, IconButton, IconButtonVariant, Kit,
    Progress, ScrollBar, Spinner, Switch, TextInput, headless,
};
use tally_core::entry::format_size;
use tally_core::location::{Location, display_local};
use tally_core::nearby::connect::{ConnectSpec, ServerProtocol};
use tally_core::nearby::localsend::{IncomingOffer, LocalSendPeer, OfferDecision};
use tally_core::nearby::rclone::CloudRemote;
use tally_core::nearby::tailscale::{TailscaleError, TailscalePeer, TailscaleState, WaitingFile};
use tally_core::nearby::{TransferProgress, default_receive_dir};
use tally_core::plugins::Bundled;

use crate::actions;
use crate::lucide;
use crate::services::{NearbyEvent, RECEIVE_ENDED, TailscaleAsk};
use crate::state::{Dialog, Ui, stray};

const PICKER_WIDTH: f32 = 520.0;
const PICKER_NAME_ROOM: f32 = 190.0;
const PICKER_NAME_ADVANCE: f32 = 8.5;
const PICKER_MAX_HEIGHT: f32 = 560.0;
const PICKER_HEAD_HEIGHT: f32 = 52.0;
const PICKER_FOOTER_HEIGHT: f32 = 36.0;
const PICKER_ROW_HEIGHT: f32 = 36.0;
const PICKER_ICON_SIZE: f32 = 16.0;
const PICKER_LIST_KEY: &str = "send-picker-list";
const PICKER_INPUT_KEY: &str = "send-picker-input";
const PAGE_MAX_WIDTH: f32 = 820.0;
const PAGE_PAD_X: f32 = 28.0;
const PAGE_PAD_Y: f32 = 20.0;
const PAGE_SECTION_GAP: f32 = 20.0;
const PAGE_ROW_MIN_H: f32 = 48.0;
const PAGE_ROW_PX: f32 = 12.0;
const PAGE_ROW_PY: f32 = 8.0;
const PAGE_ROW_NAME_W: f32 = 176.0;
const PAGE_TITLE_W: f32 = 176.0;
const SIGN_IN_REFRESH: Duration = Duration::from_secs(3);
const SIGN_IN_WAIT: Duration = Duration::from_secs(5 * 60);
const TAILNET_REFRESH: Duration = Duration::from_secs(60);
const LAST_MINUTE: Duration = Duration::from_secs(60);
const RECEIVE_ART: f32 = 128.0;
const RECEIVE_CORE: f32 = 56.0;
const RECEIVE_RINGS: [f32; 2] = [92.0, 128.0];
const RECEIVE_ENTER: f32 = 0.92;
const RECEIVE_STAGGER: f32 = 0.05;
const PIN_HEIGHT: f32 = 32.0;
const RECEIVE_BAR: f32 = 320.0;
const QUEUED_OFFER_TTL: Duration = Duration::from_secs(58);

#[derive(Clone, Debug)]
pub struct ActiveReceive {
    pub alias: String,
    pub pin: Option<String>,
    pub expires_at: Option<Instant>,
    pub dest_dir: PathBuf,
    pub progress: Option<TransferProgress>,
    pub received: Option<(String, Vec<PathBuf>)>,
}

pub struct NearbyState {
    pub tailscale: TailscaleState,
    pub tailscale_loaded: bool,
    pub tailscale_loading: bool,
    pub waiting_files: Vec<WaitingFile>,
    pub waiting_error: Option<String>,
    pub localsend_peers: Vec<LocalSendPeer>,
    pub localsend_error: Option<String>,
    pub localsend_scanning: bool,
    pub receiver: Option<ActiveReceive>,
    pub tailscale_refused: Option<(TailscaleAsk, String)>,
    pub device_hovered: Option<String>,
    pub tailscale_asking: Option<TailscaleAsk>,
    pub tailscale_seen: Option<Instant>,
    pub signing_in: Option<Bundled>,
    pub signing_in_until: Option<Instant>,
    pub mount_busy: HashSet<String>,
    pub pending_pins: VecDeque<(LocalSendPeer, Vec<PathBuf>, bool)>,
    pub pending_offers: VecDeque<(IncomingOffer, Instant)>,
}

impl Default for NearbyState {
    fn default() -> Self {
        Self {
            tailscale: TailscaleState::NotInstalled,
            tailscale_loaded: false,
            tailscale_loading: false,
            waiting_files: Vec::new(),
            waiting_error: None,
            localsend_peers: Vec::new(),
            localsend_error: None,
            localsend_scanning: false,
            receiver: None,
            tailscale_refused: None,
            device_hovered: None,
            tailscale_asking: None,
            tailscale_seen: None,
            signing_in: None,
            signing_in_until: None,
            mount_busy: HashSet::new(),
            pending_pins: VecDeque::new(),
            pending_offers: VecDeque::new(),
        }
    }
}

impl NearbyState {
    pub fn tailnet_device(&self, id: &str) -> Option<&TailscalePeer> {
        match &self.tailscale {
            TailscaleState::Ready { peers, .. } => peers.iter().find(|peer| peer.id == id),
            _ => None,
        }
    }
}

pub fn is_on(s: &Ui, which: Bundled) -> bool {
    s.services.bundled().is_on(which)
}

pub fn receive_folder(s: &Ui) -> PathBuf {
    s.services
        .bundled()
        .receive_folder
        .clone()
        .unwrap_or_else(default_receive_dir)
}

pub fn device_place(s: &Ui, peer: &TailscalePeer) -> Option<Location> {
    let wanted = s.services.bundled();
    peer.browse_uri(wanted.tailnet_protocol, &wanted.tailnet_user)
        .map(|uri| Location::Remote {
            uri,
            label: peer.label.clone(),
        })
}

pub fn open_device(s: &mut Ui, peer: &TailscalePeer) {
    if !peer.online {
        actions::toast(s, &format!("{} is offline", peer.label), None);
    } else if let Some(place) = device_place(s, peer) {
        s.navigate(place);
    } else {
        open_send_files_dialog(s, DeviceSendTarget::Tailscale(peer.clone()));
    }
}

pub fn device_terminal(s: &mut Ui, peer: TailscalePeer, _: &mut Tx) {
    let user = s.services.bundled().tailnet_user.clone();
    let target = if user.is_empty() {
        peer.host.clone()
    } else {
        format!("{user}@{}", peer.host)
    };
    let configured = s.services.config().general.terminal_command.clone();
    s.services.offload(
        s.id,
        move || {
            let ssh = tally_core::xdg::which("ssh").ok_or("OpenSSH is not installed")?;
            tally_core::xdg::run_in_terminal(&ssh, &["--".into(), target], &configured)
                .map_err(|error| error.to_string())
        },
        |s, _, opened| {
            if let Err(error) = opened {
                actions::error_with_location(
                    s,
                    "Could not open a terminal",
                    error,
                    Some("Open Terminal"),
                );
            }
        },
    );
}

fn tailnet_shown(s: &Ui) -> bool {
    let wanted = s.services.bundled();
    wanted.is_on(Bundled::Tailscale)
        && wanted.tailnet_in_sidebar
        && s.sidebar_open
        && !s.away
        && s.offers(&Location::Network)
}

pub fn ask_after_tailscale(s: &mut Ui) {
    s.nearby.tailscale_seen = Some(Instant::now());
    s.services.refresh_tailscale(s.id);
}

pub fn tailnet_poll(s: &mut Ui, tx: &mut Tx) {
    if !tailnet_shown(s) {
        return;
    }
    let focused = s.window_focused.get();
    let every = match s.nearby.signing_in_until {
        Some(until) if Instant::now() < until && !s.nearby.tailscale.is_ready() => SIGN_IN_REFRESH,
        _ => TAILNET_REFRESH,
    };
    let absent = s.nearby.tailscale_loaded && s.nearby.tailscale == TailscaleState::NotInstalled;
    match s.nearby.tailscale_seen.map(|at| at.elapsed()) {
        Some(_) if absent => {}
        Some(age) if age < every => {
            if focused {
                tx.wake_after(every - age);
            }
        }
        Some(_) if !focused => {}
        _ => {
            s.nearby.tailscale_seen = Some(Instant::now());
            ask_after_tailscale(s);
            if focused {
                tx.wake_after(every);
            }
        }
    }
}

pub struct SendPickerState {
    pub generation: u64,
    pub sources: Vec<PathBuf>,
    pub edit: TextEdit,
    pub selected_key: Option<String>,
    pub seen_categories: Vec<&'static str>,
    pub seen_keys: Vec<String>,
    pub plugin_loading: bool,
    pub plugin_targets: Vec<crate::plugins::SendChoice>,
    pub plugin_errors: Vec<String>,
    pub plugin_cancel: Option<tally_core::plugins::CancelHandle>,
}

impl Drop for SendPickerState {
    fn drop(&mut self) {
        if let Some(cancel) = &self.plugin_cancel {
            cancel.cancel();
        }
    }
}

impl SendPickerState {
    pub fn new(sources: Vec<PathBuf>) -> Self {
        let mut edit = TextEdit::new("");
        edit.focused = true;
        Self {
            generation: crate::services::next_id(),
            sources,
            edit,
            selected_key: None,
            seen_categories: Vec::new(),
            seen_keys: Vec::new(),
            plugin_loading: false,
            plugin_targets: Vec::new(),
            plugin_errors: Vec::new(),
            plugin_cancel: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ConnectForm {
    pub protocol: ServerProtocol,
    pub host: TextEdit,
    pub port: TextEdit,
    pub path: TextEdit,
    pub username: TextEdit,
    pub name: TextEdit,
    pub use_tls: bool,
    pub use_sshfs: bool,
    pub sshfs_available: bool,
    pub save_bookmark: bool,
    pub error: Option<String>,
}

impl Default for ConnectForm {
    fn default() -> Self {
        let mut host = TextEdit::new("");
        host.focused = true;
        Self {
            protocol: ServerProtocol::Sftp,
            host,
            port: TextEdit::new(""),
            path: TextEdit::new(""),
            username: TextEdit::new(""),
            name: TextEdit::new(""),
            use_tls: true,
            use_sshfs: false,
            sshfs_available: false,
            save_bookmark: false,
            error: None,
        }
    }
}

impl ConnectForm {
    pub fn apply_address_input(&mut self) {
        let raw = self.host.text.trim().to_string();
        if !raw.contains("://") && !raw.contains('@') && !raw.contains('/') && !raw.contains(':') {
            return;
        }
        let Some(parsed) =
            ConnectSpec::parse_address_with_default(&raw, self.protocol, self.use_tls)
        else {
            return;
        };
        self.protocol = parsed.protocol;
        self.host.replace_text(&parsed.host);
        if let Some(port) = parsed.port {
            self.port.replace_text(port.to_string());
        } else if raw.contains("://") {
            self.port.replace_text("");
        }
        if !parsed.path.is_empty() {
            self.path.replace_text(&parsed.path);
        }
        if !parsed.username.is_empty() {
            self.username.replace_text(&parsed.username);
        }
        self.use_tls = parsed.use_tls;
        if self.protocol != ServerProtocol::Sftp {
            self.use_sshfs = false;
        }
        self.error = None;
    }

    pub fn to_spec(&self) -> Result<ConnectSpec, String> {
        let port = {
            let raw = self.port.text.trim();
            if raw.is_empty() {
                None
            } else {
                let parsed = raw
                    .parse::<u16>()
                    .map_err(|_| "Port must be a number between 1 and 65535.".to_string())?;
                if parsed == 0 {
                    return Err("Port must be between 1 and 65535.".into());
                }
                Some(parsed)
            }
        };
        let spec = ConnectSpec {
            protocol: self.protocol,
            host: self.host.text.trim().to_string(),
            port,
            path: self.path.text.trim().to_string(),
            username: self.username.text.trim().to_string(),
            use_tls: self.use_tls,
            use_sshfs: self.protocol == ServerProtocol::Sftp && self.use_sshfs,
            display_name: self.name.text.trim().to_string(),
            save_bookmark: self.save_bookmark,
        };
        let _ = spec.to_uri()?;
        Ok(spec)
    }
}

#[derive(Clone, Debug)]
pub enum DeviceSendTarget {
    Tailscale(TailscalePeer),
    LocalSend(LocalSendPeer),
}

impl DeviceSendTarget {
    pub fn label(&self) -> &str {
        match self {
            Self::Tailscale(peer) => &peer.label,
            Self::LocalSend(peer) => &peer.alias,
        }
    }

    pub fn allows_folders(&self) -> bool {
        matches!(self, Self::LocalSend(_))
    }
}

#[derive(Clone, Debug)]
pub struct SendFileChoice {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub size: u64,
}

#[derive(Clone, Debug)]
pub struct SendFilesDialog {
    pub generation: u64,
    pub target: DeviceSendTarget,
    pub folder: PathBuf,
    pub entries: Vec<SendFileChoice>,
    pub selected: HashSet<PathBuf>,
    pub loading: bool,
    pub error: Option<String>,
}

fn read_send_folder_choices(folder: &std::path::Path) -> Result<Vec<SendFileChoice>, String> {
    let read = std::fs::read_dir(folder).map_err(|e| format!("Could not read folder: {e}"))?;
    let mut entries = Vec::new();
    for item in read.flatten() {
        let name = item.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let Ok(meta) = item.metadata() else {
            continue;
        };
        if !meta.is_file() && !meta.is_dir() {
            continue;
        }
        entries.push(SendFileChoice {
            name,
            path: item.path(),
            is_dir: meta.is_dir(),
            size: if meta.is_file() { meta.len() } else { 0 },
        });
    }
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(entries)
}

fn default_send_browse_folder(s: &Ui) -> PathBuf {
    for loc in s.pane().history.iter().rev() {
        if let Some(path) = loc.native_path() {
            return path.to_path_buf();
        }
    }
    for tab in &s.tabs {
        for pane in &tab.panes {
            if let Some(path) = pane.location.native_path() {
                return path.to_path_buf();
            }
        }
    }
    tally_core::xdg::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

pub fn open_send_files_dialog(s: &mut Ui, target: DeviceSendTarget) {
    let folder = default_send_browse_folder(s);
    let pane = s.pane();
    let selected = if pane.location.native_path() == Some(folder.as_path()) {
        pane.selected_entries()
            .into_iter()
            .filter(|entry| !entry.is_dir_like())
            .map(|entry| entry.path())
            .collect()
    } else {
        HashSet::new()
    };
    let generation = crate::services::next_id();
    s.context_menu = None;
    s.send_picker = None;
    s.palette = None;
    s.dialog = Some(Dialog::SendFilesTo(Box::new(SendFilesDialog {
        generation,
        target,
        folder: folder.clone(),
        entries: Vec::new(),
        selected,
        loading: true,
        error: None,
    })));
    load_send_files_folder(s, generation, folder);
}

pub fn browse_send_files_folder(s: &mut Ui, folder: PathBuf) {
    let generation = crate::services::next_id();
    if let Some(Dialog::SendFilesTo(dialog)) = &mut s.dialog {
        dialog.generation = generation;
        dialog.folder = folder.clone();
        dialog.entries.clear();
        dialog.loading = true;
        dialog.error = None;
    } else {
        return;
    }
    load_send_files_folder(s, generation, folder);
}

fn load_send_files_folder(s: &mut Ui, generation: u64, folder: PathBuf) {
    s.services.offload(
        s.id,
        move || read_send_folder_choices(&folder),
        move |s, _, result| {
            if let Some(Dialog::SendFilesTo(dialog)) = &mut s.dialog
                && dialog.generation == generation
            {
                dialog.loading = false;
                match result {
                    Ok(entries) => {
                        dialog.entries = entries;
                        dialog.error = None;
                    }
                    Err(err) => {
                        dialog.entries.clear();
                        dialog.error = Some(err);
                    }
                }
            }
        },
    );
}

pub fn toggle_send_file_selection(s: &mut Ui, path: PathBuf) {
    if let Some(Dialog::SendFilesTo(dialog)) = &mut s.dialog
        && !dialog.selected.remove(&path)
    {
        dialog.selected.insert(path);
    }
}

pub fn submit_send_files_dialog(s: &mut Ui) {
    let Some(Dialog::SendFilesTo(dialog)) = s.dialog.take() else {
        return;
    };
    let mut paths: Vec<PathBuf> = dialog.selected.into_iter().collect();
    paths.sort();
    if paths.is_empty() {
        return;
    }
    send_to_device(s, dialog.target, paths);
}

fn send_to_device(s: &mut Ui, target: DeviceSendTarget, paths: Vec<PathBuf>) {
    match target {
        DeviceSendTarget::Tailscale(peer) => s.services.send_taildrop(s.id, peer, paths),
        DeviceSendTarget::LocalSend(peer) => s.services.send_localsend(s.id, peer, paths, None),
    }
}

pub fn device_drop(s: &Ui, k: &Kit, row: El, id: &str, target: DeviceSendTarget) -> El {
    let over_id = id.to_owned();
    let row = row
        .drop_feedback(|_: &Ui, _| DropFeedback::copy().accepts(actions::DROPS))
        .on_drop_hover(move |s: &mut Ui, over, _| {
            s.nearby.device_hovered = over.then(|| over_id.clone());
        })
        .on_drop_files(move |s: &mut Ui, paths, _| {
            s.nearby.device_hovered = None;
            let here: Vec<PathBuf> = paths
                .iter()
                .filter(|path| path.is_absolute())
                .cloned()
                .collect();
            if here.is_empty() {
                actions::toast(s, "Only files on this computer can be sent", None);
            } else {
                send_to_device(s, target.clone(), here);
            }
        });
    if s.nearby.device_hovered.as_deref() == Some(id) {
        row.fill(crate::shade::drop_target(k)).radius(k.radius.md)
    } else {
        row
    }
}

#[derive(Clone)]
enum SendTarget {
    Tailscale(TailscalePeer),
    LocalSend(LocalSendPeer),
    CloudRemote(CloudRemote),
    DropboxFolder(PathBuf),
    ServerMount(PathBuf),
    Plugin {
        plugin_id: String,
        target_id: String,
        label: String,
        ready: bool,
    },
}

struct PickerItem {
    key: String,
    category: &'static str,
    label: String,
    detail: String,
    icon: &'static rune::Icon,
    muted: bool,
    target: SendTarget,
}

pub fn refresh(s: &mut Ui, force_localsend: bool) {
    s.nearby.tailscale_loading = is_on(s, Bundled::Tailscale);
    s.nearby.localsend_scanning = is_on(s, Bundled::LocalSend);
    crate::bundled::look(s);
    s.services.refresh_nearby(s.id, force_localsend);
}

pub fn open_send_picker(s: &mut Ui, sources: Vec<PathBuf>) {
    if s.chooser.is_some() || sources.is_empty() {
        return;
    }
    s.context_menu = None;
    s.palette = None;
    let picker = SendPickerState::new(sources);
    let generation = picker.generation;
    s.send_picker = Some(picker);
    let plugin_cancel = crate::plugins::fetch_send_targets(s, generation);
    if let Some(p) = s.send_picker.as_mut() {
        p.plugin_loading = plugin_cancel.is_some();
        p.plugin_cancel = plugin_cancel;
    }
    sync_send_picker(s);
    refresh(s, false);
}

pub fn append_plugin_send_targets(
    s: &mut Ui,
    generation: u64,
    targets: Vec<crate::plugins::SendChoice>,
    errors: Vec<String>,
    done: bool,
) {
    if let Some(picker) = s.send_picker.as_mut()
        && picker.generation == generation
    {
        picker.plugin_targets.extend(targets);
        picker.plugin_errors.extend(errors);
        if done {
            picker.plugin_loading = false;
            picker.plugin_cancel = None;
        }
        sync_send_picker(s);
    }
}

fn sync_send_picker(s: &mut Ui) {
    let query = match s.send_picker.as_ref() {
        Some(p) => p.edit.text.clone(),
        None => return,
    };
    let items = picker_items(s, &query);
    let Some(picker) = s.send_picker.as_mut() else {
        return;
    };
    for item in &items {
        if !picker.seen_categories.contains(&item.category) {
            picker.seen_categories.push(item.category);
        }
        if !picker.seen_keys.contains(&item.key) {
            picker.seen_keys.push(item.key.clone());
        }
    }
    let keep = picker
        .selected_key
        .as_ref()
        .is_some_and(|key| items.iter().any(|item| &item.key == key));
    if !keep {
        picker.selected_key = items.first().map(|item| item.key.clone());
    }
}

pub fn open_send_picker_for_selection(s: &mut Ui) {
    if s.chooser.is_some() || s.pane().location.native_path().is_none() {
        return;
    }
    let sources = actions::selected_paths(s);
    if sources.is_empty() {
        return;
    }
    open_send_picker(s, sources);
}

pub fn close_send_picker(s: &mut Ui, tx: &mut Tx) {
    s.send_picker = None;
    crate::keys::back_to_pane(s, tx);
}

pub fn open_connect_dialog(s: &mut Ui) {
    if !is_on(s, Bundled::Servers) {
        crate::settings::open_plugin(s, Bundled::Servers);
        return;
    }
    s.context_menu = None;
    s.send_picker = None;
    s.palette = None;
    s.dialog = Some(Dialog::ConnectServer(Box::default()));
    s.services.offload(
        s.id,
        tally_core::nearby::connect::sshfs_available,
        |s, _, available| {
            if let Some(Dialog::ConnectServer(form)) = &mut s.dialog {
                form.sshfs_available = available;
            }
        },
    );
}

pub fn toggle_receive(s: &mut Ui) {
    if s.nearby.receiver.is_some() {
        s.services.stop_localsend_receive(s.id);
    } else {
        start_receive(s);
    }
}

fn start_receive(s: &mut Ui) {
    let dest = receive_folder(s);
    let pin = s.services.bundled().receive_pin;
    if !is_on(s, Bundled::LocalSend) {
        s.services
            .set_plugin_enabled(s.id, Bundled::LocalSend.id(), true);
    }
    s.services.start_localsend_receive(s.id, dest, pin);
}

pub fn accept_incoming_transfer(s: &mut Ui) {
    let Some(Dialog::IncomingTransfer { offer, dest }) = s.dialog.take() else {
        return;
    };
    let dest_dir = PathBuf::from(dest.text.trim());
    let dest_dir = if dest_dir.as_os_str().is_empty() {
        receive_folder(s)
    } else {
        dest_dir
    };
    s.services.accept_localsend_offer(s.id, *offer, dest_dir);
}

pub fn decline_incoming_transfer(s: &mut Ui) {
    if let Some(Dialog::IncomingTransfer { offer, .. }) = s.dialog.take() {
        let _ = offer.decision.send(OfferDecision::Decline);
    }
}

pub fn submit_localsend_pin(s: &mut Ui) {
    let Some(Dialog::LocalSendPin {
        peer, paths, edit, ..
    }) = s.dialog.take()
    else {
        return;
    };
    let pin = edit.text.trim().to_string();
    if pin.is_empty() {
        s.dialog = Some(Dialog::LocalSendPin {
            peer,
            paths,
            edit,
            wrong: true,
        });
        return;
    }
    s.services.send_localsend(s.id, peer, paths, Some(pin));
}

pub fn submit_connect_server(s: &mut Ui) {
    let Some(Dialog::ConnectServer(form)) = &mut s.dialog else {
        return;
    };
    form.apply_address_input();
    let spec = match form.to_spec() {
        Ok(spec) => spec,
        Err(err) => {
            form.error = Some(err);
            return;
        }
    };
    let save = spec.save_bookmark;
    let label = spec.effective_label();
    if spec.use_sshfs {
        s.dialog = None;
        s.nearby.mount_busy.insert(format!("sshfs:{label}"));
        s.services.mount_sshfs_server(s.id, spec);
        return;
    }
    let Ok(uri) = spec.to_uri() else {
        return;
    };
    if save {
        let save_uri = uri.clone();
        let save_label = label.clone();
        let svc = s.services.clone();
        s.services.background(move || {
            let _ = tally_core::xdg::edit_bookmarks(|bookmarks| {
                if !bookmarks.iter().any(|b| b.uri == save_uri) {
                    bookmarks.push(tally_core::xdg::Bookmark {
                        uri: save_uri,
                        label: save_label,
                    });
                }
            });
            svc.refresh_places();
        });
    }
    s.dialog = None;
    s.navigate(Location::Remote { uri, label });
}

pub fn open_cloud_remote(s: &mut Ui, remote: CloudRemote) {
    if let Some(existing) = s.managed_mount_path(&remote.name) {
        s.navigate(Location::local(existing));
        return;
    }
    let key = format!("cloud:{}", remote.name);
    if s.nearby.mount_busy.contains(&key) {
        return;
    }
    s.nearby.mount_busy.insert(key);
    s.services.mount_cloud_remote(s.id, remote, true);
}

pub fn disconnect_network_mount(s: &mut Ui, path: PathBuf, label: String) {
    let key = path.display().to_string();
    if s.nearby.mount_busy.contains(&key) {
        return;
    }
    s.nearby.mount_busy.insert(key);
    s.services.unmount_network_mount(s.id, path, label);
}

pub fn handle_event(s: &mut Ui, event: NearbyEvent, _tx: &mut Tx) {
    match event {
        NearbyEvent::TailscaleAnswered { ask, page, result } => {
            s.nearby.tailscale_asking = None;
            match result {
                Ok(()) => {
                    s.nearby.tailscale_refused = None;
                    if let Some(page) = page {
                        s.nearby.signing_in_until = Some(Instant::now() + SIGN_IN_WAIT);
                        actions::toast(s, "Finish signing in in your browser", None);
                        s.services.background(move || {
                            if let Err(error) = tally_core::xdg::open_uri(&page) {
                                tracing::warn!("sign-in page: {error}");
                            }
                        });
                    }
                }
                Err(TailscaleError::NeedsPermission { command }) => {
                    s.nearby.tailscale_refused = Some((ask, command));
                    crate::settings::open_plugin(s, Bundled::Tailscale);
                }
                Err(error) => actions::error_with_location(
                    s,
                    "Tailscale did not answer",
                    error.to_string(),
                    Some(crate::bundled::ask_label(ask)),
                ),
            }
        }
        NearbyEvent::DriveSignedIn { which, result } => {
            s.nearby.signing_in = None;
            match result {
                Ok(name) => {
                    actions::toast(s, &format!("Signed in to {name}"), None);
                }
                Err(error) if error.is_empty() => {}
                Err(error) => actions::error_with_location(
                    s,
                    &format!("Could not sign in to {}", which.name()),
                    error,
                    Some("Sign In"),
                ),
            }
        }
        NearbyEvent::TailscaleLoaded {
            state,
            waiting,
            waiting_error,
        } => {
            if s.nearby.tailscale_loaded && state != s.nearby.tailscale {
                s.nearby.tailscale_refused = None;
            }
            s.nearby.tailscale = state;
            s.nearby.tailscale_seen = Some(Instant::now());
            s.nearby.tailscale_loaded = true;
            s.nearby.tailscale_loading = false;
            s.nearby.waiting_files = waiting;
            s.nearby.waiting_error = waiting_error;
            sync_send_picker(s);
        }
        NearbyEvent::LocalSendPeers(result) => {
            match result {
                Ok(peers) => {
                    s.nearby.localsend_peers = peers;
                    s.nearby.localsend_error = None;
                }
                Err(err) => {
                    s.nearby.localsend_peers.clear();
                    s.nearby.localsend_error = Some(err);
                }
            }
            s.nearby.localsend_scanning = false;
            sync_send_picker(s);
        }
        NearbyEvent::ActionError {
            title,
            detail,
            location,
        } => {
            actions::error_with_location(s, &title, detail, Some(location));
        }
        NearbyEvent::ReceiveStarted {
            alias,
            pin,
            expires_at,
            dest_dir,
        } => {
            s.nearby.receiver = Some(ActiveReceive {
                alias,
                pin,
                expires_at,
                dest_dir,
                progress: None,
                received: None,
            });
        }
        NearbyEvent::ReceiveStopped { reason } => {
            let started = s.nearby.receiver.take().is_some();
            while let Some((offer, _)) = s.nearby.pending_offers.pop_front() {
                let _ = offer.decision.send(OfferDecision::Decline);
            }
            if reason.as_deref() == Some(RECEIVE_ENDED) {
                actions::toast(s, "Stopped receiving files", reason);
            } else if let Some(msg) = reason {
                let title = if started {
                    "Stopped receiving files"
                } else {
                    "Could not receive files"
                };
                actions::error_with_location(s, title, msg, Some("Receive"));
            }
        }
        NearbyEvent::ReceiveOffer(offer) if s.services.bundled().receive_without_asking => {
            let dest = receive_folder(s);
            s.services.accept_localsend_offer(s.id, offer, dest);
        }
        NearbyEvent::ReceiveOffer(offer) => {
            if s.dialog.is_some() {
                let sender = offer.sender_alias.clone();
                s.nearby.pending_offers.push_back((offer, Instant::now()));
                actions::toast(
                    s,
                    "Incoming transfer waiting",
                    Some(format!("From {sender} — finish the open dialog to respond")),
                );
                return;
            }
            let dest = TextEdit::new(receive_folder(s).display().to_string());
            s.dialog = Some(Dialog::IncomingTransfer {
                offer: Box::new(offer),
                dest,
            });
        }
        NearbyEvent::ReceiveProgress(progress) => {
            if let Some(rx) = s.nearby.receiver.as_mut() {
                rx.progress = Some(progress);
                rx.received = None;
            }
        }
        NearbyEvent::ReceiveCompleted {
            sender_alias,
            saved_files,
        } => {
            if let Some(rx) = s.nearby.receiver.as_mut() {
                rx.progress = None;
                rx.received = Some((sender_alias.clone(), saved_files.clone()));
                if s.pane().location.is_network() {
                    return;
                }
            }
            let count = saved_files.len();
            let detail = match saved_files.as_slice() {
                [only] => only
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "1 file".into()),
                _ => format!("{count} files from {sender_alias}"),
            };
            actions::toast(s, &format!("Received from {sender_alias}"), Some(detail));
        }
        NearbyEvent::ReceiveFailed { reason } => {
            if let Some(rx) = s.nearby.receiver.as_mut() {
                rx.progress = None;
            }
            actions::error_with_location(s, "Transfer failed", reason, Some("Receive"));
        }
        NearbyEvent::LocalSendPinRequired { peer, paths, wrong } => {
            if s.dialog.is_some() {
                s.nearby.pending_pins.push_back((peer, paths, wrong));
                return;
            }
            let mut edit = TextEdit::new("");
            edit.focused = true;
            s.dialog = Some(Dialog::LocalSendPin {
                peer,
                paths,
                edit,
                wrong,
            });
        }
        NearbyEvent::MountDone {
            key,
            label,
            result,
            open,
            managed_mounts,
        } => {
            s.nearby.mount_busy.remove(&key);
            s.managed_mounts = managed_mounts;
            match result {
                Ok(path) => {
                    if open {
                        s.navigate(Location::local(path));
                    }
                }
                Err(err) if err == "Mount cancelled." => {
                    actions::toast(s, "Mount cancelled", Some(label));
                }
                Err(err) => {
                    actions::error_with_location(
                        s,
                        "Could not open drive",
                        format!("{label}: {err}"),
                        Some("Mount"),
                    );
                }
            }
        }
        NearbyEvent::UnmountDone {
            path,
            label,
            result,
            managed_mounts,
        } => {
            s.nearby.mount_busy.remove(&path.display().to_string());
            s.managed_mounts = managed_mounts;
            match result {
                Ok(()) => {
                    actions::toast(s, "Disconnected", Some(label));
                }
                Err(err) => {
                    actions::error_with_location(
                        s,
                        "Could not disconnect",
                        format!("{label}: {err}"),
                        Some("Disconnect"),
                    );
                }
            }
        }
    }
}

pub fn surface_queued_dialogs(s: &mut Ui) -> (bool, Option<Duration>) {
    let mut changed = false;
    let mut kept = VecDeque::with_capacity(s.nearby.pending_offers.len());
    while let Some((offer, arrived)) = s.nearby.pending_offers.pop_front() {
        if arrived.elapsed() >= QUEUED_OFFER_TTL {
            let _ = offer.decision.send(OfferDecision::Decline);
            changed = true;
        } else {
            kept.push_back((offer, arrived));
        }
    }
    s.nearby.pending_offers = kept;

    if s.dialog.is_none() {
        if let Some((peer, paths, wrong)) = s.nearby.pending_pins.pop_front() {
            let mut edit = TextEdit::new("");
            edit.focused = true;
            s.dialog = Some(Dialog::LocalSendPin {
                peer,
                paths,
                edit,
                wrong,
            });
            changed = true;
        } else if let Some((offer, _)) = s.nearby.pending_offers.pop_front() {
            let dest = TextEdit::new(receive_folder(s).display().to_string());
            s.dialog = Some(Dialog::IncomingTransfer {
                offer: Box::new(offer),
                dest,
            });
            changed = true;
        }
    }

    let next_wake = s
        .nearby
        .pending_offers
        .iter()
        .map(|(_, arrived)| QUEUED_OFFER_TTL.saturating_sub(arrived.elapsed()))
        .min();
    (changed, next_wake)
}

pub fn tailnet_peers(s: &Ui) -> Option<&[TailscalePeer]> {
    match &s.nearby.tailscale {
        TailscaleState::Ready { peers, .. } if is_on(s, Bundled::Tailscale) => Some(peers),
        _ => None,
    }
}

fn localsend_peers(s: &Ui) -> &[LocalSendPeer] {
    if is_on(s, Bundled::LocalSend) {
        &s.nearby.localsend_peers
    } else {
        &[]
    }
}

fn picker_items(s: &Ui, query: &str) -> Vec<PickerItem> {
    let needle = query.trim().to_ascii_lowercase();
    let matches_query = |label: &str, detail: &str| {
        needle.is_empty()
            || label.to_ascii_lowercase().contains(&needle)
            || detail.to_ascii_lowercase().contains(&needle)
    };
    let mut out = Vec::new();

    if let Some(peers) = tailnet_peers(s) {
        let mut sorted: Vec<&TailscalePeer> = peers.iter().collect();
        sorted.sort_by(|a, b| {
            b.online
                .cmp(&a.online)
                .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
        });
        for peer in sorted {
            let detail = if peer.online {
                if peer.os.is_empty() {
                    "Tailscale".to_string()
                } else {
                    format!("Tailscale · {}", os_label(&peer.os))
                }
            } else if peer.os.is_empty() {
                "Tailscale · Offline".to_string()
            } else {
                format!("Tailscale · {} · Offline", os_label(&peer.os))
            };
            if matches_query(&peer.label, &detail) {
                out.push(PickerItem {
                    key: format!("ts:{}", peer.id),
                    category: "Devices",
                    label: peer.label.clone(),
                    detail,
                    icon: device_icon(&peer.os),
                    muted: !peer.online,
                    target: SendTarget::Tailscale(peer.clone()),
                });
            }
        }
    }

    for peer in localsend_peers(s) {
        let detail = if peer.device_model.is_empty() {
            "LocalSend".to_string()
        } else {
            format!("LocalSend · {}", peer.device_model)
        };
        if matches_query(&peer.alias, &detail) {
            out.push(PickerItem {
                key: format!("ls:{}:{}", peer.fingerprint, peer.address),
                category: "Devices",
                label: peer.alias.clone(),
                detail,
                icon: if peer.device_type.eq_ignore_ascii_case("mobile") {
                    &lucide::SMARTPHONE
                } else {
                    &lucide::WIFI
                },
                muted: false,
                target: SendTarget::LocalSend(peer.clone()),
            });
        }
    }

    for remote in &s.cloud_remotes {
        if matches_query(&remote.name, &remote.provider_label) {
            let detail =
                cloud_remote_detail(remote, false, s.managed_mount_path(&remote.name).is_some());
            out.push(PickerItem {
                key: format!("cloud:{}", remote.name),
                category: "Online Drives",
                label: remote.name.clone(),
                detail,
                icon: &lucide::CLOUD,
                muted: false,
                target: SendTarget::CloudRemote(remote.clone()),
            });
        }
    }

    for folder in &s.dropbox_folders {
        let detail = tally_core::location::display_local(&folder.path);
        if matches_query(&folder.label, &detail) {
            out.push(PickerItem {
                key: format!("dropbox:{}", folder.path.display()),
                category: "Online Drives",
                label: folder.label.clone(),
                detail,
                icon: &lucide::CLOUD,
                muted: false,
                target: SendTarget::DropboxFolder(folder.path.clone()),
            });
        }
    }

    for (name, uri) in &s.remote_mounts {
        if matches_query(name, uri) {
            out.push(PickerItem {
                key: format!("remote:{uri}"),
                category: "Servers",
                label: name.clone(),
                detail: uri.clone(),
                icon: &lucide::SERVER,
                muted: false,
                target: SendTarget::ServerMount(PathBuf::from(uri)),
            });
        }
    }

    for mount in &s.network_mounts {
        if s.is_managed_mount(&mount.mountpoint) {
            continue;
        }
        let detail = mount.source.clone();
        if matches_query(&mount.label, &detail) {
            out.push(PickerItem {
                key: format!("mount:{}", mount.mountpoint.display()),
                category: "Servers",
                label: mount.label.clone(),
                detail,
                icon: &lucide::SERVER,
                muted: false,
                target: SendTarget::ServerMount(mount.mountpoint.clone()),
            });
        }
    }

    if let Some(picker) = s.send_picker.as_ref() {
        for choice in &picker.plugin_targets {
            let detail = if choice.target.detail.is_empty() {
                if choice.target.ready {
                    choice.provider_label.clone()
                } else {
                    format!("{} · Unavailable", choice.provider_label)
                }
            } else if choice.target.ready {
                format!("{} · {}", choice.provider_label, choice.target.detail)
            } else {
                format!(
                    "{} · {} · Unavailable",
                    choice.provider_label, choice.target.detail
                )
            };
            if matches_query(&choice.target.label, &detail) {
                out.push(PickerItem {
                    key: format!("plugin:{}:{}", choice.plugin_id, choice.target.id),
                    category: "Plugins",
                    label: choice.target.label.clone(),
                    detail,
                    icon: choice.icon,
                    muted: !choice.target.ready,
                    target: SendTarget::Plugin {
                        plugin_id: choice.plugin_id.clone(),
                        target_id: choice.target.id.clone(),
                        label: choice.target.label.clone(),
                        ready: choice.target.ready,
                    },
                });
            }
        }
    }

    if let Some(picker) = s.send_picker.as_ref()
        && !picker.seen_keys.is_empty()
    {
        out.sort_by_key(|item| {
            let cat_pos = picker
                .seen_categories
                .iter()
                .position(|&c| c == item.category)
                .unwrap_or(usize::MAX);
            let key_pos = picker
                .seen_keys
                .iter()
                .position(|k| k == &item.key)
                .unwrap_or(usize::MAX);
            (cat_pos, key_pos)
        });
    }

    out
}

fn dispatch_send(s: &mut Ui, tx: &mut Tx, sources: Vec<PathBuf>, target: SendTarget) {
    close_send_picker(s, tx);
    match target {
        SendTarget::Tailscale(peer) => {
            if !peer.online {
                actions::error_with_location(
                    s,
                    "Device is offline",
                    format!("{} is not connected to Tailscale right now.", peer.label),
                    Some("Taildrop"),
                );
                return;
            }
            s.services.send_taildrop(s.id, peer, sources);
        }
        SendTarget::LocalSend(peer) => {
            s.services.send_localsend(s.id, peer, sources, None);
        }
        SendTarget::CloudRemote(remote) => {
            if let Some(mountpoint) = s.managed_mount_path(&remote.name) {
                actions::copy_into(s, sources, mountpoint);
            } else {
                s.services.send_rclone(s.id, remote, sources);
            }
        }
        SendTarget::DropboxFolder(path) => {
            actions::copy_into(s, sources, path);
        }
        SendTarget::ServerMount(dest) => {
            actions::copy_into(s, sources, dest);
        }
        SendTarget::Plugin {
            plugin_id,
            target_id,
            label,
            ready,
        } => {
            if !ready {
                actions::error_with_location(
                    s,
                    "Destination unavailable",
                    format!("{label} is not ready to receive files."),
                    Some("Send"),
                );
                return;
            }
            crate::plugins::send_to_target(s, plugin_id, target_id, label, sources);
        }
    }
}

fn selected_index(items: &[PickerItem], selected_key: Option<&str>) -> Option<usize> {
    if items.is_empty() {
        return None;
    }
    selected_key
        .and_then(|key| items.iter().position(|item| item.key == key))
        .or(Some(0))
}

fn run_selected(s: &mut Ui, tx: &mut Tx) {
    let Some(picker) = s.send_picker.as_ref() else {
        return;
    };
    let items = picker_items(s, &picker.edit.text);
    let Some(key) = picker.selected_key.as_deref() else {
        return;
    };
    let Some(item) = items.iter().find(|item| item.key == key) else {
        return;
    };
    let sources = picker.sources.clone();
    let target = item.target.clone();
    dispatch_send(s, tx, sources, target);
}

fn picker_key(s: &mut Ui, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let Some(picker) = s.send_picker.as_ref() else {
        return false;
    };
    let items = picker_items(s, &picker.edit.text);
    let count = items.len();
    match &ev.key {
        Key::Escape => {
            close_send_picker(s, tx);
            true
        }
        Key::Down => {
            if count > 0 {
                let current = selected_index(&items, picker.selected_key.as_deref()).unwrap_or(0);
                let next = (current + 1) % count;
                let next_key = items[next].key.clone();
                if let Some(p) = s.send_picker.as_mut() {
                    p.selected_key = Some(next_key.clone());
                }
                tx.scroll_into_view(format!("send-row-{next_key}"));
            }
            true
        }
        Key::Up => {
            if count > 0 {
                let current = selected_index(&items, picker.selected_key.as_deref()).unwrap_or(0);
                let next = if current == 0 { count - 1 } else { current - 1 };
                let next_key = items[next].key.clone();
                if let Some(p) = s.send_picker.as_mut() {
                    p.selected_key = Some(next_key.clone());
                }
                tx.scroll_into_view(format!("send-row-{next_key}"));
            }
            true
        }
        Key::Enter => {
            run_selected(s, tx);
            true
        }
        _ => false,
    }
}

pub fn send_picker_view(s: &Ui, cx: &mut Cx<Ui>, layer: &mut Vec<El>, picker: &SendPickerState) {
    let k = crate::view::kit_for(s, cx);
    let items = picker_items(s, &picker.edit.text);
    let selected = selected_index(&items, picker.selected_key.as_deref());
    let width = PICKER_WIDTH.min(s.window_size[0] - 32.0);
    let max_h = PICKER_MAX_HEIGHT.min(s.window_size[1] - 48.0);
    let summary = fit_name(
        &summarize_sources(&picker.sources),
        ((width - PICKER_NAME_ROOM) / PICKER_NAME_ADVANCE).max(0.0) as usize,
    );

    let mut field = TextInput::new(&picker.edit)
        .plain()
        .width(None)
        .height(38.0)
        .label("Send To")
        .autofocus()
        .leading_icon(&lucide::SEND)
        .placeholder(format!("Send {summary} to…"));
    if !picker.edit.text.is_empty() {
        field = field.clear_button().on_action(|s: &mut Ui, tx: &mut Tx| {
            if let Some(p) = s.send_picker.as_mut() {
                p.edit.text.clear();
                p.edit.anchor = 0;
                p.edit.focus = 0;
            }
            sync_send_picker(s);
            tx.focus(PICKER_INPUT_KEY, false);
        });
    }
    let input = field
        .on_edit(|s: &mut Ui| match s.send_picker.as_mut() {
            Some(p) => &mut p.edit,
            None => stray(&mut s.stray),
        })
        .on_change(|s: &mut Ui, _| {
            sync_send_picker(s);
        })
        .on_submit(|s: &mut Ui, tx: &mut Tx| run_selected(s, tx))
        .on_key(|s: &mut Ui, ev, tx: &mut Tx| picker_key(s, ev, tx))
        .build(k)
        .key(PICKER_INPUT_KEY);

    let scanning =
        s.nearby.tailscale_loading || s.nearby.localsend_scanning || picker.plugin_loading;
    let refresh_btn = if scanning {
        el().size(28.0, 28.0)
            .center()
            .child(Spinner::new().size(14.0).build(k))
    } else {
        IconButton::new(&lucide::REFRESH_CW)
            .variant(IconButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .help("Scan for nearby devices")
            .on_press(|s: &mut Ui| refresh(s, true))
            .build(k)
            .press_scale(crate::view::PRESS_SCALE)
    };

    let head = row()
        .w_full()
        .px(8.0)
        .py(6.0)
        .gap(8.0)
        .items_center()
        .child(input.grow(1.0))
        .child(refresh_btn);

    let mut list = col()
        .w_full()
        .px(8.0)
        .pb(12.0)
        .gap(2.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .max_h((max_h - PICKER_HEAD_HEIGHT - PICKER_FOOTER_HEIGHT).max(120.0));

    let mut last_category = "";
    for (index, item) in items.iter().enumerate() {
        if item.category != last_category {
            last_category = item.category;
            list = list.child(section_label(k, item.category));
        }
        let active = selected == Some(index);
        let sources = picker.sources.clone();
        let target = item.target.clone();
        let label_color = if item.muted {
            k.c.text_muted
        } else {
            k.c.text_base
        };
        let row_el = row()
            .key(format!("send-row-{}", item.key))
            .w_full()
            .h(PICKER_ROW_HEIGHT)
            .px(8.0)
            .gap(8.0)
            .items_center()
            .radius(k.radius.md)
            .fill(if active {
                crate::shade::active_row(k)
            } else {
                Color::TRANSPARENT
            })
            .on_press(move |s: &mut Ui, tx: &mut Tx| {
                dispatch_send(s, tx, sources.clone(), target.clone());
            })
            .child(icon(item.icon, PICKER_ICON_SIZE).color(if active {
                k.c.text_base
            } else if item.muted {
                k.c.icon_faint
            } else {
                k.c.icon_muted
            }))
            .child(
                text(item.label.clone())
                    .font(k.ty.ui_compact)
                    .color(if active { k.c.text_base } else { label_color })
                    .max_w(260.0)
                    .truncate(),
            )
            .child(
                text(item.detail.clone())
                    .font(k.ty.text_xsmall)
                    .color(if active {
                        k.c.text_base.alpha(0.78)
                    } else {
                        k.c.text_faint
                    })
                    .grow(1.0)
                    .truncate(),
            );
        list = list.child(row_el);
    }

    for err in &picker.plugin_errors {
        list = list
            .child(el().h(4.0))
            .child(Callout::warning().description(err.clone()).build(k));
    }

    if let Some(err) = &s.nearby.localsend_error {
        list = list.child(el().h(4.0)).child(
            Callout::warning()
                .title("LocalSend scan failed")
                .description(err.clone())
                .build(k),
        );
    }

    if let Some(hint) = tailscale_callout(s, k) {
        list = list.child(el().h(4.0)).child(hint);
    }

    if items.is_empty() && !scanning {
        list = list.child(
            col()
                .w_full()
                .py(16.0)
                .px(8.0)
                .gap(4.0)
                .child(
                    text("No devices or drives found")
                        .font(k.ty.text_small)
                        .color(k.c.text_muted),
                )
                .child(
                    text("Open LocalSend on another device, sign in to Tailscale, or connect a server.")
                        .font(k.ty.text_xsmall)
                        .color(k.c.text_faint),
                ),
        );
    }

    let footer = row()
        .key("send-picker-footer")
        .w_full()
        .h(PICKER_FOOTER_HEIGHT)
        .px(12.0)
        .gap(12.0)
        .items_center()
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_muted)
        .fill(k.c.bg_deep.mix(k.c.bg_base, 0.5))
        .child(picker_hint(k, &["↑", "↓"], "Navigate"))
        .child(picker_hint(k, &["Return"], "Send"))
        .child(el().grow(1.0))
        .child(
            Button::new("Network…")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(|s: &mut Ui, tx: &mut Tx| {
                    close_send_picker(s, tx);
                    s.navigate(Location::Network);
                })
                .build(k),
        )
        .child(picker_hint(k, &["Esc"], "Close"));

    let body = col()
        .w(width)
        .max_h(max_h)
        .child(headless::Dialog::focus_shield())
        .child(head)
        .child(el().w_full().h(1.0).fill(k.c.border_muted))
        .child(
            list.key(PICKER_LIST_KEY)
                .scroll_bar_styled(rune_kit::ScrollBarStyle::from_kit(k).always_visible()),
        )
        .child(footer);

    let panel = crate::depth::raised(k, body.radius(12.0).clip_rounded(12.0).fill(k.c.bg_base));
    let x = ((s.window_size[0] - width) / 2.0).max(8.0);
    let y = ((s.window_size[1] - max_h) / 2.0).max(24.0);
    headless::Dialog::new("send-picker")
        .open(true)
        .modal(true)
        .label("Send To")
        .scrim(el().fill(k.c.scrim).transition(rune::Transition::none()))
        .layer_box(
            col()
                .transition(rune::Transition::none())
                .instant_entrances(),
        )
        .content(
            k.elevate(panel, &k.elevation.overlay)
                .absolute(x, y)
                .transition(rune::Transition::none()),
        )
        .on_close_tx(close_send_picker)
        .build(layer);
}

fn picker_hint(k: &Kit, keys: &[&str], label: &str) -> El {
    row()
        .gap(4.0)
        .items_center()
        .children(
            keys.iter()
                .map(|key| crate::keycaps::cap(k, key, crate::keycaps::KeySize::Small, false)),
        )
        .child(
            text(label.to_owned())
                .font(k.ty.text_xsmall)
                .color(k.c.text_muted),
        )
}

fn section_label(k: &Kit, label: &str) -> El {
    text(label.to_owned())
        .key(format!("send-section-{label}"))
        .font(k.ty.text_xsmall)
        .color(k.c.text_faint)
        .px(8.0)
        .pt(8.0)
        .pb(2.0)
}

pub fn summarize_sources(paths: &[PathBuf]) -> String {
    match paths {
        [] => "selection".to_string(),
        [only] => only
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| only.display().to_string()),
        many => format!("{} items", many.len()),
    }
}

fn fit_name(name: &str, room: usize) -> String {
    let wide = |c: char| if c < '\u{2e80}' { 1 } else { 2 };
    if name.chars().map(wide).sum::<usize>() <= room {
        return name.to_owned();
    }
    let mut left = room.saturating_sub(1);
    let mut take = |c: &char| {
        let fits = wide(*c) <= left;
        left = left.saturating_sub(wide(*c));
        fits
    };
    let mut chars = name.chars();
    let (mut head, mut tail) = (String::new(), Vec::new());
    loop {
        match chars.next() {
            Some(c) if take(&c) => head.push(c),
            _ => break,
        }
        match chars.next_back() {
            Some(c) if take(&c) => tail.push(c),
            _ => break,
        }
    }
    head.push('…');
    head.extend(tail.into_iter().rev());
    head
}

pub fn device_icon(os: &str) -> &'static rune::Icon {
    match os.to_ascii_lowercase().as_str() {
        "ios" | "android" => &lucide::SMARTPHONE,
        _ => &lucide::MONITOR,
    }
}

pub fn os_label(os: &str) -> &str {
    match os.to_ascii_lowercase().as_str() {
        "ios" => "iPhone / iPad",
        "android" => "Android",
        "macos" => "macOS",
        "linux" => "Linux",
        "windows" => "Windows",
        other => {
            if other.is_empty() {
                "Device"
            } else {
                os
            }
        }
    }
}

pub fn format_remaining(expires_at: Instant) -> String {
    let left = expires_at.saturating_duration_since(Instant::now());
    let seconds = left.as_secs_f32().ceil() as u64;
    if left > LAST_MINUTE {
        format!("{} min", seconds.div_ceil(60))
    } else {
        format!("{seconds} s")
    }
}

pub fn offer_summary(offer: &IncomingOffer) -> String {
    let count = offer.files.len();
    let total = tally_core::entry::format_size(offer.total_bytes);
    if count == 1 {
        format!(
            "{} ({total})",
            offer
                .files
                .first()
                .map_or("1 file", |f| f.display_name.as_str())
        )
    } else {
        format!("{count} files ({total})")
    }
}

pub fn network_page(s: &Ui, cx: &mut Cx<Ui>, pane_id: u64) -> El {
    let k = crate::view::kit_for(s, cx);
    let receiving = s.nearby.receiver.is_some();
    let tailscale = is_on(s, Bundled::Tailscale);
    let localsend = is_on(s, Bundled::LocalSend);
    let servers = is_on(s, Bundled::Servers);
    let scanning =
        (tailscale && s.nearby.tailscale_loading) || (localsend && s.nearby.localsend_scanning);

    let refresh_control = if scanning {
        el().size(28.0, 28.0)
            .center()
            .child(Spinner::new().size(14.0).build(k))
    } else {
        IconButton::new(&lucide::REFRESH_CW)
            .variant(IconButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .help("Refresh devices and servers")
            .on_press(|s: &mut Ui| refresh(s, true))
            .build(k)
            .press_scale(crate::view::PRESS_SCALE)
    };

    let receive_toggle = row()
        .gap(8.0)
        .items_center()
        .help("Listen for LocalSend transfers on this network")
        .child(
            text("Receive Files")
                .font(k.ty.ui_compact)
                .color(k.c.text_base),
        )
        .child(
            Switch::new(receiving)
                .label("Receive Files")
                .hide_label()
                .on_toggle(toggle_receive)
                .build(k),
        );

    let connect_btn = Button::new("Connect to Server…")
        .variant(ButtonVariant::Submit)
        .icon(&lucide::PLUG)
        .help("Connect to SFTP, SMB, WebDAV, FTP, or NFS (Ctrl+K)")
        .on_press(open_connect_dialog)
        .build(k)
        .press_scale(crate::view::PRESS_SCALE);

    let header = row()
        .key("network-header")
        .w_full()
        .flex_wrap()
        .items_center()
        .gap(12.0)
        .child(
            col()
                .gap(2.0)
                .w(PAGE_TITLE_W)
                .grow(1.0)
                .child(
                    text("Network")
                        .font(rune::TextStyle {
                            size: 18.0,
                            line_height: 24.0,
                            ..k.ty.ui_medium
                        })
                        .color(k.c.text_base),
                )
                .children(scanning.then(|| {
                    text("Looking for nearby devices…")
                        .font(k.ty.text_xsmall)
                        .color(k.c.text_muted)
                })),
        )
        .child(
            row()
                .shrink()
                .min_w(0.0)
                .flex_wrap()
                .items_center()
                .gap(12.0)
                .children(localsend.then_some(receive_toggle))
                .child(refresh_control)
                .child(
                    IconButton::new(&lucide::SETTINGS)
                        .variant(IconButtonVariant::GhostMuted)
                        .control_size(ControlSize::Small)
                        .help("Plugins")
                        .on_press(|s: &mut Ui| {
                            actions::show_settings(s, Some(crate::settings::PLUGINS_TAB))
                        })
                        .build(k)
                        .press_scale(crate::view::PRESS_SCALE),
                )
                .children(servers.then_some(connect_btn)),
        );

    let mut content = col()
        .w_full()
        .max_w(PAGE_MAX_WIDTH)
        .gap(PAGE_SECTION_GAP)
        .child(header);

    if let Some(rx) = &s.nearby.receiver {
        content = content.child(receive_panel(k, rx));
    }

    if !s.nearby.waiting_files.is_empty() {
        content = content.child(waiting_files_section(s, k));
    } else if let Some(err) = &s.nearby.waiting_error {
        content = content.child(
            Callout::warning()
                .title("Could not check Taildrop inbox")
                .description(err.clone())
                .build(k),
        );
    }

    if tailscale || localsend {
        content = content.child(devices_section(s, k));
    } else if !servers && s.cloud_remotes.is_empty() && s.dropbox_folders.is_empty() {
        content = content.child(
            text("Everything here is turned off in Plugins.")
                .wrap()
                .font(k.ty.text_small)
                .color(k.c.text_muted)
                .px(4.0),
        );
    }

    if !s.cloud_remotes.is_empty() || !s.dropbox_folders.is_empty() {
        content = content.child(online_drives_section(s, k));
    }

    if servers {
        content = content.child(servers_section(s, k));
    }

    col()
        .key(format!("network-page-host-{pane_id}"))
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(
            col()
                .key(format!("network-page-{pane_id}"))
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .scroll_anchor_off_top()
                .child(
                    row()
                        .w_full()
                        .justify_center()
                        .items_start()
                        .px(PAGE_PAD_X)
                        .pt(PAGE_PAD_Y)
                        .pb(32.0)
                        .child(content),
                )
                .scroll_bar_styled(rune_kit::ScrollBarStyle::from_kit(k)),
        )
}

fn receive_art(k: &Kit, glyph: &'static rune::Icon, name: &'static str) -> El {
    let mut art = el().size(RECEIVE_ART, RECEIVE_ART).center();
    for (index, size) in RECEIVE_RINGS.into_iter().enumerate() {
        let edge = (RECEIVE_ART - size) / 2.0;
        art = art.child(
            el().key(format!("receive-ring-{index}"))
                .absolute(edge, edge)
                .size(size, size)
                .radius(size / 2.0)
                .border(
                    1.0,
                    if index == 0 {
                        k.c.border_base
                    } else {
                        k.c.border_muted
                    },
                )
                .transition(
                    rune::Transition::scale(RECEIVE_ENTER).combined(rune::Transition::opacity()),
                )
                .enter_delay(RECEIVE_STAGGER * (index + 1) as f32),
        );
    }
    let edge = (RECEIVE_ART - RECEIVE_CORE) / 2.0;
    art.child(
        el().key(format!("receive-{name}"))
            .absolute(edge, edge)
            .size(RECEIVE_CORE, RECEIVE_CORE)
            .radius(RECEIVE_CORE / 2.0)
            .fill(k.c.layer_02)
            .center()
            .transition(
                rune::Transition::scale(RECEIVE_ENTER).combined(rune::Transition::opacity()),
            )
            .child(icon(glyph, 24.0).color(k.c.icon_base)),
    )
}

fn receive_panel(k: &Kit, rx: &ActiveReceive) -> El {
    let dest = rx.dest_dir.clone();
    let (art, headline, detail) = if let Some(progress) = &rx.progress {
        (
            receive_art(k, &lucide::DOWNLOAD, "arriving"),
            format!("Receiving {}", progress.current),
            format!(
                "{} of {}",
                format_size(progress.done_bytes),
                format_size(progress.total_bytes)
            ),
        )
    } else if let Some((sender, files)) = &rx.received {
        (
            receive_art(k, &lucide::CHECK, "done"),
            match files.as_slice() {
                [only] => only.file_name().map_or_else(
                    || "1 file".into(),
                    |name| name.to_string_lossy().into_owned(),
                ),
                many => format!("{} files", many.len()),
            },
            format!("Received from {sender}"),
        )
    } else {
        (
            receive_art(k, &lucide::WIFI, "waiting"),
            rx.alias.clone(),
            "Pick this name in LocalSend on your other device.".into(),
        )
    };
    let mut panel = col()
        .key("network-receive")
        .w_full()
        .px(16.0)
        .pt(20.0)
        .pb(16.0)
        .gap(16.0)
        .items_center()
        .radius(k.radius.lg)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .child(art)
        .child(
            col()
                .w_full()
                .gap(4.0)
                .items_center()
                .child(
                    text(headline)
                        .font(k.ty.body_medium)
                        .color(k.c.text_base)
                        .truncate(),
                )
                .child(
                    text(detail)
                        .font(k.ty.text_small.features("'tnum' 1"))
                        .color(k.c.text_muted)
                        .wrap()
                        .center(),
                ),
        );
    if let Some(progress) = &rx.progress {
        let share = if progress.total_bytes > 0 {
            (progress.done_bytes as f32 / progress.total_bytes as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        panel = panel.child(
            el().w_full()
                .max_w(RECEIVE_BAR)
                .child(Progress::new(Some(share)).height(4.0).build(k)),
        );
    } else if let Some(pin) = rx.pin.as_ref().filter(|_| rx.received.is_none()) {
        panel = panel.child(
            row()
                .h(PIN_HEIGHT)
                .px(12.0)
                .gap(8.0)
                .items_center()
                .radius(k.radius.md)
                .fill(k.c.bg_deep)
                .child(text("PIN").font(k.ty.text_small).color(k.c.text_muted))
                .child(
                    text(pin.clone())
                        .font(k.ty.body_medium.features("'tnum' 1"))
                        .color(k.c.text_base)
                        .selectable(true),
                ),
        );
    }
    let note = match rx.expires_at {
        Some(at) => format!("Stops in {}", format_remaining(at)),
        None => display_local(&rx.dest_dir),
    };
    panel.child(
        row()
            .w_full()
            .gap(8.0)
            .items_center()
            .child(
                text(note)
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_faint)
                    .help(format!("Saves to {}", display_local(&rx.dest_dir)))
                    .grow(1.0)
                    .min_w(0.0)
                    .truncate(),
            )
            .child(
                Button::new("Open Folder")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut Ui| s.navigate(Location::local(dest.clone())))
                    .build(k)
                    .press_scale(crate::view::PRESS_SCALE),
            ),
    )
}

pub fn receive_poll(s: &Ui, tx: &mut Tx) -> bool {
    let Some(at) = s.nearby.receiver.as_ref().and_then(|rx| rx.expires_at) else {
        return false;
    };
    let shown = s.tab().panes.iter().any(|pane| pane.location.is_network());
    if shown && !s.away {
        let left = at.saturating_duration_since(Instant::now());
        tx.wake_after(if left > LAST_MINUTE {
            LAST_MINUTE
        } else {
            Duration::from_secs(1)
        });
    }
    shown
}

fn waiting_files_section(s: &Ui, k: &Kit) -> El {
    let mut rows = Vec::new();
    for file in &s.nearby.waiting_files {
        let save_file = file.clone();
        let discard_name = file.name.clone();
        let dest_dir = receive_folder(s);
        rows.push(network_row(
            k,
            format!("waiting-{}", file.name),
            &lucide::INBOX,
            &file.name,
            format!("Taildrop · {}", format_size(file.size)),
            false,
            row()
                .gap(8.0)
                .items_center()
                .child(
                    Button::new("Save to Downloads")
                        .variant(ButtonVariant::Neutral)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut Ui| {
                            s.services.save_taildrop_file(
                                s.id,
                                save_file.clone(),
                                dest_dir.clone(),
                            );
                        })
                        .build(k),
                )
                .child(
                    Button::new("Discard")
                        .variant(ButtonVariant::Ghost)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut Ui| {
                            s.services.discard_taildrop_file(s.id, discard_name.clone());
                        })
                        .build(k),
                ),
        ));
    }
    page_section(k, "Waiting Files", rows)
}

fn devices_section(s: &Ui, k: &Kit) -> El {
    let mut section = col().w_full().gap(8.0).child(
        text("Devices")
            .font(k.ty.body_medium)
            .color(k.c.text_base)
            .px(4.0),
    );

    if let Some(status_banner) = tailscale_callout(s, k) {
        section = section.child(status_banner);
    }
    if let Some(err) = &s.nearby.localsend_error {
        section = section.child(
            Callout::warning()
                .title("Could not scan for LocalSend devices")
                .description(err.clone())
                .build(k),
        );
    }

    let mut rows = Vec::new();
    if let Some(peers) = tailnet_peers(s) {
        let mut sorted: Vec<&TailscalePeer> = peers.iter().collect();
        sorted.sort_by(|a, b| {
            b.online
                .cmp(&a.online)
                .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
        });
        for peer in sorted {
            let subtitle = if peer.online {
                format!("Tailscale · {}", os_label(&peer.os))
            } else {
                format!("Tailscale · {} · Offline", os_label(&peer.os))
            };
            let trailing = if !peer.online {
                el()
            } else {
                let mut actions_row = row().gap(8.0).items_center();
                if let Some(place) = device_place(s, peer) {
                    actions_row = actions_row.child(
                        Button::new("Browse Files")
                            .variant(ButtonVariant::Ghost)
                            .control_size(ControlSize::Small)
                            .on_press(move |s: &mut Ui| {
                                s.navigate(place.clone());
                            })
                            .build(k),
                    );
                }
                let send_peer = peer.clone();
                actions_row = actions_row.child(
                    Button::new("Send Files…")
                        .variant(ButtonVariant::Neutral)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut Ui| {
                            open_send_files_dialog(
                                s,
                                DeviceSendTarget::Tailscale(send_peer.clone()),
                            );
                        })
                        .build(k),
                );
                actions_row
            };
            let mut item = network_row(
                k,
                format!("ts-peer-{}", peer.id),
                device_icon(&peer.os),
                &peer.label,
                subtitle,
                !peer.online,
                trailing,
            );
            if peer.online {
                item = device_drop(
                    s,
                    k,
                    item.help(format!("Drop files here to send to {}", peer.label)),
                    &peer.id,
                    DeviceSendTarget::Tailscale(peer.clone()),
                );
            }
            rows.push(item);
        }
    }

    for peer in localsend_peers(s) {
        let subtitle = if peer.device_model.is_empty() {
            format!("LocalSend · {}", peer.address)
        } else {
            format!("LocalSend · {} · {}", peer.device_model, peer.address)
        };
        let icon_glyph = if peer.device_type.eq_ignore_ascii_case("mobile") {
            &lucide::SMARTPHONE
        } else {
            &lucide::WIFI
        };
        let send_peer = peer.clone();
        let item = network_row(
            k,
            format!("ls-peer-{}", peer.fingerprint),
            icon_glyph,
            &peer.alias,
            subtitle,
            false,
            Button::new("Send Files…")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut Ui| {
                    open_send_files_dialog(s, DeviceSendTarget::LocalSend(send_peer.clone()));
                })
                .build(k),
        )
        .help(format!(
            "Drop files or folders here to send to {}",
            peer.alias
        ));
        let item = device_drop(
            s,
            k,
            item,
            &peer.fingerprint,
            DeviceSendTarget::LocalSend(peer.clone()),
        );
        rows.push(item);
    }

    if rows.is_empty() {
        let empty_text = if is_on(s, Bundled::LocalSend) {
            "No devices right now. Open LocalSend on another device on this network."
        } else {
            "No devices right now."
        };
        section = section.child(
            text(empty_text)
                .wrap()
                .font(k.ty.text_small)
                .color(k.c.text_muted)
                .px(4.0),
        );
    } else {
        section = section.child(flat_list_surface(k, rows));
    }

    section
}

fn cloud_remote_detail(remote: &CloudRemote, busy: bool, mounted: bool) -> String {
    let same = remote.name.eq_ignore_ascii_case(&remote.provider_label);
    if busy {
        if same {
            "Connecting…".to_string()
        } else {
            format!("{} · Connecting…", remote.provider_label)
        }
    } else if mounted {
        if same {
            "Connected".to_string()
        } else {
            format!("{} · Connected", remote.provider_label)
        }
    } else if same {
        "Online drive".to_string()
    } else {
        remote.provider_label.clone()
    }
}

fn online_drives_section(s: &Ui, k: &Kit) -> El {
    let mut rows = Vec::new();
    for remote in &s.cloud_remotes {
        let mounted = s.managed_mount_path(&remote.name);
        let key = format!("cloud:{}", remote.name);
        let busy = s.nearby.mount_busy.contains(&key);
        let subtitle = cloud_remote_detail(remote, busy, mounted.is_some());
        let open_remote = remote.clone();
        let trailing = if busy {
            let cancel_key = key.clone();
            row()
                .gap(8.0)
                .items_center()
                .child(
                    el().size(20.0, 20.0)
                        .center()
                        .child(Spinner::new().size(14.0).build(k)),
                )
                .child(
                    Button::new("Cancel")
                        .variant(ButtonVariant::Ghost)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut Ui| s.services.cancel_mount(&cancel_key))
                        .build(k),
                )
        } else if let Some(mp) = mounted.clone() {
            let open_mp = mp.clone();
            let disc_label = remote.name.clone();
            row()
                .gap(8.0)
                .items_center()
                .child(
                    Button::new("Open")
                        .variant(ButtonVariant::Neutral)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut Ui| s.navigate(Location::local(open_mp.clone())))
                        .build(k),
                )
                .child(
                    Button::new("Disconnect")
                        .variant(ButtonVariant::Ghost)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut Ui| {
                            disconnect_network_mount(s, mp.clone(), disc_label.clone())
                        })
                        .build(k),
                )
        } else {
            let btn_remote = remote.clone();
            Button::new("Open")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut Ui| open_cloud_remote(s, btn_remote.clone()))
                .build(k)
        };
        rows.push(
            network_row(
                k,
                format!("cloud-{}", remote.name),
                &lucide::CLOUD,
                &remote.name,
                subtitle,
                false,
                trailing,
            )
            .on_press(move |s: &mut Ui| open_cloud_remote(s, open_remote.clone())),
        );
    }

    for folder in &s.dropbox_folders {
        let path = folder.path.clone();
        let open_path = folder.path.clone();
        rows.push(
            network_row(
                k,
                format!("dropbox-{}", folder.label),
                &lucide::CLOUD,
                &folder.label,
                display_local(&folder.path),
                false,
                Button::new("Open")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut Ui| s.navigate(Location::local(open_path.clone())))
                    .build(k),
            )
            .on_press(move |s: &mut Ui| s.navigate(Location::local(path.clone()))),
        );
    }

    page_section(k, "Online Drives", rows)
}

fn servers_section(s: &Ui, k: &Kit) -> El {
    let mut rows = Vec::new();

    for (name, uri) in &s.remote_mounts {
        let loc = Location::Remote {
            uri: uri.clone(),
            label: name.clone(),
        };
        let open_loc = loc.clone();
        let disc_uri = uri.clone();
        rows.push(
            network_row(
                k,
                format!("gvfs-{}", uri),
                &lucide::SERVER,
                name,
                tally_core::remote::prompt_location(uri),
                false,
                row()
                    .gap(8.0)
                    .items_center()
                    .child(
                        Button::new("Open")
                            .variant(ButtonVariant::Neutral)
                            .control_size(ControlSize::Small)
                            .on_press(move |s: &mut Ui| s.navigate(open_loc.clone()))
                            .build(k),
                    )
                    .child(
                        Button::new("Disconnect")
                            .variant(ButtonVariant::Ghost)
                            .control_size(ControlSize::Small)
                            .on_press(move |s: &mut Ui| {
                                crate::sidebar::disconnect(s, disc_uri.clone())
                            })
                            .build(k),
                    ),
            )
            .on_press(move |s: &mut Ui| s.navigate(loc.clone())),
        );
    }

    for mount in &s.network_mounts {
        if s.is_managed_mount(&mount.mountpoint) {
            continue;
        }
        let open_mp = mount.mountpoint.clone();
        let click_mp = mount.mountpoint.clone();
        let disc_mp = mount.mountpoint.clone();
        let disc_label = mount.label.clone();
        let subtitle = format!("{} · {}", mount.fstype, mount.source);
        let mut trailing = row().gap(8.0).items_center().child(
            Button::new("Open")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut Ui| s.navigate(Location::local(open_mp.clone())))
                .build(k),
        );
        if mount.is_fuse {
            trailing = trailing.child(
                Button::new("Disconnect")
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut Ui| {
                        disconnect_network_mount(s, disc_mp.clone(), disc_label.clone())
                    })
                    .build(k),
            );
        }
        rows.push(
            network_row(
                k,
                format!("netmount-{}", mount.mountpoint.display()),
                &lucide::SERVER,
                &mount.label,
                subtitle,
                false,
                trailing,
            )
            .on_press(move |s: &mut Ui| s.navigate(Location::local(click_mp.clone()))),
        );
    }

    for bookmark in &s.bookmarks {
        let loc = tally_core::xdg::location_for_bookmark(bookmark);
        let Location::Remote { uri, label } = loc else {
            continue;
        };
        if s.remote_mounts.iter().any(|(_, mounted)| mounted == &uri) {
            continue;
        }
        let open_loc = Location::Remote {
            uri: uri.clone(),
            label: label.clone(),
        };
        let click_loc = open_loc.clone();
        let menu_loc = open_loc.clone();
        rows.push(
            network_row(
                k,
                format!("saved-server-{uri}"),
                &lucide::SERVER,
                &bookmark.label,
                tally_core::remote::prompt_location(&uri),
                false,
                Button::new("Connect")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut Ui| s.navigate(open_loc.clone()))
                    .build(k),
            )
            .on_press(move |s: &mut Ui| s.navigate(click_loc.clone()))
            .on_secondary_press(move |s: &mut Ui, point, _| {
                actions::place_context(s, menu_loc.clone(), point);
            }),
        );
    }

    if rows.is_empty() {
        return col()
            .w_full()
            .gap(8.0)
            .child(
                text("Servers")
                    .font(k.ty.body_medium)
                    .color(k.c.text_base)
                    .px(4.0),
            )
            .child(
                text("No servers connected. Use Connect to Server to open SFTP, SMB, WebDAV, FTP, or NFS.")
                    .wrap()
                    .font(k.ty.text_small)
                    .color(k.c.text_muted)
                    .px(4.0),
            );
    }

    page_section(k, "Servers", rows)
}

fn page_section(k: &Kit, title: &str, rows: Vec<El>) -> El {
    col()
        .w_full()
        .gap(8.0)
        .child(
            text(title.to_owned())
                .font(k.ty.body_medium)
                .color(k.c.text_base)
                .px(4.0),
        )
        .child(flat_list_surface(k, rows))
}

fn flat_list_surface(k: &Kit, rows: Vec<El>) -> El {
    let mut list = col()
        .w_full()
        .radius(k.radius.lg)
        .clip_rounded(k.radius.lg)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted);
    for (idx, item) in rows.into_iter().enumerate() {
        if idx > 0 {
            list = list.child(Divider::horizontal().build(k));
        }
        list = list.child(item);
    }
    list
}

fn network_row(
    k: &Kit,
    key: String,
    glyph: &'static rune::Icon,
    title: &str,
    subtitle: String,
    muted: bool,
    trailing: El,
) -> El {
    let icon_color = if muted {
        k.c.icon_faint
    } else {
        k.c.icon_muted
    };
    let title_color = if muted { k.c.text_muted } else { k.c.text_base };
    k.interactive(
        row()
            .key(key)
            .w_full()
            .min_h(PAGE_ROW_MIN_H)
            .px(PAGE_ROW_PX)
            .py(PAGE_ROW_PY)
            .gap(12.0)
            .items_center()
            .hover_group()
            .hover_motion(Anim::INSTANT, Anim::INSTANT)
            .child(icon(glyph, 16.0).color(icon_color))
            .child(
                row()
                    .flex_wrap()
                    .items_center()
                    .gap(8.0)
                    .grow(1.0)
                    .min_w(0.0)
                    .child(
                        col()
                            .gap(2.0)
                            .w(PAGE_ROW_NAME_W)
                            .grow(1.0)
                            .child(
                                text(title.to_owned())
                                    .font(k.ty.ui_compact)
                                    .color(title_color)
                                    .truncate(),
                            )
                            .child(
                                text(subtitle)
                                    .font(k.ty.text_xsmall)
                                    .color(k.c.text_faint)
                                    .truncate(),
                            ),
                    )
                    .child(trailing),
            ),
    )
}

fn tailscale_callout(s: &Ui, k: &Kit) -> Option<El> {
    if !is_on(s, Bundled::Tailscale) || !s.nearby.tailscale_loaded {
        return None;
    }
    match &s.nearby.tailscale {
        TailscaleState::NotInstalled => None,
        TailscaleState::Ready {
            taildrop_enabled: false,
            ..
        } => Some(
            Callout::warning()
                .title("Taildrop is off for your tailnet")
                .description("Turn it on in the Tailscale admin console to send files.")
                .build(k),
        ),
        TailscaleState::Error(error) => Some(
            Callout::danger()
                .title("Could not reach Tailscale")
                .description(error.clone())
                .build(k),
        ),
        _ => crate::bundled::callout(s, k, Bundled::Tailscale),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_long_name_keeps_both_ends_within_its_room() {
        assert_eq!(super::fit_name("plain.txt", 20), "plain.txt");
        assert_eq!(super::fit_name("quarterly figures.txt", 11), "quart…s.txt");
        assert_eq!(super::fit_name("日本語のファイル.md", 11), "日本語….md");
    }

    use super::*;
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::Duration;

    use crossbeam_channel::bounded;
    use rune::{Env, Key, KeyEvent, Mods, Runtime};
    use tally_core::config::ColorScheme;
    use tally_core::mounts::NetworkMount;
    use tally_core::nearby::localsend::{IncomingFileMeta, Protocol};

    const SHOT_SIZE: (f32, f32) = (1200.0, 760.0);
    const STEP: f64 = 1.0 / 60.0;

    fn save_shot(rt: &mut Runtime<Ui>, name: &str) -> (u64, u64) {
        let pixels = rt
            .capture_subtree_pixels("kit-root")
            .expect("capture kit-root");
        let (w, h, rgba) = pixels.to_rgba().expect("rgba bytes");
        assert_eq!((w, h), (SHOT_SIZE.0 as u32, SHOT_SIZE.1 as u32));
        if let Ok(dir) = std::env::var("TALLY_NEARBY_SHOTS_DIR")
            && !dir.is_empty()
        {
            let out_dir = PathBuf::from(dir);
            let _ = std::fs::create_dir_all(&out_dir);
            let img = image::RgbaImage::from_raw(w, h, rgba).expect("rgba image");
            img.save(out_dir.join(format!("{name}.png")))
                .expect("save png");
        }
        pixels.signature()
    }

    fn settle(rt: &mut Runtime<Ui>) {
        rt.frame(STEP);
        rt.settle_all();
        rt.frame(STEP);
    }

    fn sample_peers() -> (Vec<TailscalePeer>, Vec<LocalSendPeer>) {
        let ts_peers = vec![
            TailscalePeer {
                id: "n1".into(),
                label: "Alice’s Pixel 9".into(),
                host: "pixel-9.tail1234.ts.net".into(),
                ipv4: "100.64.0.12".into(),
                ipv6: String::new(),
                os: "android".into(),
                online: true,
                is_mobile: true,
                is_own_device: true,
                can_taildrop: true,
                no_file_sharing_reason: String::new(),
            },
            TailscalePeer {
                id: "n2".into(),
                label: "Workstation".into(),
                host: "workstation.tail1234.ts.net".into(),
                ipv4: "100.64.0.20".into(),
                ipv6: String::new(),
                os: "linux".into(),
                online: true,
                is_mobile: false,
                is_own_device: true,
                can_taildrop: true,
                no_file_sharing_reason: String::new(),
            },
            TailscalePeer {
                id: "n3".into(),
                label: "MacBook Air".into(),
                host: "macbook.tail1234.ts.net".into(),
                ipv4: "100.64.0.30".into(),
                ipv6: String::new(),
                os: "macos".into(),
                online: false,
                is_mobile: false,
                is_own_device: true,
                can_taildrop: true,
                no_file_sharing_reason: String::new(),
            },
        ];
        let ls_peers = vec![LocalSendPeer {
            alias: "Living Room iPad".into(),
            device_model: "iPad Air".into(),
            device_type: "mobile".into(),
            fingerprint: "AABBCCDD".into(),
            address: IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42)),
            port: 53317,
            protocol: Protocol::Https,
        }];
        (ts_peers, ls_peers)
    }

    fn populate_ui(ui: &mut Ui, dark: bool) {
        ui.services.update_config(move |c| {
            c.appearance.color_scheme = if dark {
                ColorScheme::Dark
            } else {
                ColorScheme::Light
            };
            c.appearance.show_sidebar = true;
            c.appearance.show_network = true;
        });
        ui.window_size = [SHOT_SIZE.0, SHOT_SIZE.1];
        ui.last_frame_size = [SHOT_SIZE.0, SHOT_SIZE.1];
        ui.sidebar_open = true;

        let (ts_peers, ls_peers) = sample_peers();
        ui.nearby.tailscale = TailscaleState::Ready {
            taildrop_enabled: true,
            peers: ts_peers,
        };
        ui.nearby.tailscale_loaded = true;
        ui.nearby.tailscale_loading = false;
        ui.nearby.localsend_peers = ls_peers;
        ui.nearby.localsend_scanning = false;
        ui.nearby.waiting_files = vec![WaitingFile {
            name: "boarding-pass.pdf".into(),
            size: 184_320,
        }];
        ui.nearby.receiver = Some(ActiveReceive {
            alias: "thinkpad".into(),
            pin: Some("4829".into()),
            expires_at: Some(Instant::now() + Duration::from_secs(540)),
            dest_dir: PathBuf::from("/tmp/Downloads"),
            progress: Some(TransferProgress {
                done_bytes: 3_500_000,
                total_bytes: 8_000_000,
                done_items: 0,
                total_items: 2,
                current: "vacation-clip.mp4".into(),
                phase: "Receiving".into(),
            }),
            received: None,
        });

        ui.cloud_remotes = vec![
            CloudRemote {
                name: "Google Drive".into(),
                backend: "drive".into(),
                provider_label: "Google Drive".into(),
            },
            CloudRemote {
                name: "Work OneDrive".into(),
                backend: "onedrive".into(),
                provider_label: "OneDrive".into(),
            },
        ];
        ui.network_mounts = vec![NetworkMount {
            label: "homelab".into(),
            mountpoint: PathBuf::from("/mnt/homelab"),
            fstype: "fuse.sshfs".into(),
            source: "alice@homelab.ts.net:/srv".into(),
            is_fuse: true,
        }];
        ui.remote_mounts = vec![("NAS Media".into(), "smb://nas.local/media".into())];
    }

    #[test]
    fn nearby_views_and_dialogs_render_and_respond_to_input() {
        crate::isolated_test::run(
            "nearby::tests::nearby_views_and_dialogs_render_and_respond_to_input",
            || {
                let dir = tempfile::tempdir().unwrap();
                let sample = dir.path().join("proposal.pdf");
                std::fs::write(&sample, b"hello").unwrap();

                let mut dark_sig = (0, 0);
                let mut light_sig = (0, 0);

                for dark in [true, false] {
                    let theme = if dark { "dark" } else { "light" };
                    let mut ui = Ui::new(Some(Location::local(dir.path().to_path_buf())), None);
                    ui.services.reload_plugins_sync();
                    populate_ui(&mut ui, dark);
                    ui.preview_open = true;
                    ui.pane_mut().location = Location::Network;
                    ui.pane_mut().loading = false;
                    let _ = ui.services.drain(ui.id);

                    let mut rt =
                        Runtime::new(ui, crate::view::view, SHOT_SIZE, Env::new(dark, 1.0));
                    rt.on_key = Some(crate::keys::on_key);
                    settle(&mut rt);

                    let net_texts: Vec<String> = rt
                        .elements()
                        .into_iter()
                        .filter_map(|e| e.text.or(e.label))
                        .collect();
                    assert!(net_texts.iter().any(|t| t == "Browse Files"));
                    assert!(net_texts.iter().any(|t| t == "Send Files…"));
                    assert!(!net_texts.iter().any(|t| t == "Open SFTP"));
                    assert!(!net_texts.iter().any(|t| t == "Select a file to preview"));
                    assert!(net_texts.iter().any(|t| t == "Online drive"));

                    let sig = save_shot(&mut rt, &format!("network-{theme}"));
                    if dark {
                        dark_sig = sig;
                    } else {
                        light_sig = sig;
                    }

                    if dark {
                        let mut perm_ui =
                            Ui::new(Some(Location::local(dir.path().to_path_buf())), None);
                        populate_ui(&mut perm_ui, true);
                        perm_ui.pane_mut().location = Location::Network;
                        perm_ui.pane_mut().loading = false;
                        perm_ui.nearby.receiver = None;
                        perm_ui.nearby.waiting_files.clear();
                        perm_ui.nearby.tailscale = TailscaleState::NeedsPermission {
                            command: "sudo tailscale set --operator=alice".into(),
                        };
                        let _ = perm_ui.services.drain(perm_ui.id);
                        let mut perm_rt = Runtime::new(
                            perm_ui,
                            crate::view::view,
                            SHOT_SIZE,
                            Env::new(true, 1.0),
                        );
                        settle(&mut perm_rt);
                        let perm_sig = save_shot(&mut perm_rt, "network-permission-dark");
                        assert_ne!(perm_sig, dark_sig);
                    }

                    rt.update(|s, _| {
                        s.pane_mut().location = Location::local(dir.path().to_path_buf());
                        let mut picker = SendPickerState::new(vec![sample.clone()]);
                        picker.plugin_targets = vec![crate::plugins::SendChoice {
                            plugin_id: "flux".into(),
                            provider_label: "Flux".into(),
                            target: tally_core::plugins::SendTarget {
                                id: "studio".into(),
                                label: "Studio Box".into(),
                                detail: "LAN".into(),
                                icon: None,
                                ready: true,
                            },
                            icon: &lucide::PLUG,
                        }];
                        s.send_picker = Some(picker);
                        sync_send_picker(s);
                    });
                    settle(&mut rt);
                    let picker_sig = save_shot(&mut rt, &format!("send-picker-{theme}"));
                    assert_ne!(picker_sig, sig);

                    rt.update(|s, _| {
                        let peer = s.nearby.localsend_peers[0].clone();
                        s.dialog = Some(Dialog::SendFilesTo(Box::new(SendFilesDialog {
                            generation: 1,
                            target: DeviceSendTarget::LocalSend(peer),
                            folder: dir.path().to_path_buf(),
                            entries: vec![
                                SendFileChoice {
                                    name: "Album".into(),
                                    path: dir.path().join("Album"),
                                    is_dir: true,
                                    size: 0,
                                },
                                SendFileChoice {
                                    name: "proposal.pdf".into(),
                                    path: sample.clone(),
                                    is_dir: false,
                                    size: 2_450_000,
                                },
                            ],
                            selected: HashSet::from([sample.clone()]),
                            loading: false,
                            error: None,
                        })));
                        s.send_picker = None;
                    });
                    settle(&mut rt);
                    let pick_files_sig = save_shot(&mut rt, &format!("send-files-{theme}"));
                    assert_ne!(pick_files_sig, sig);

                    rt.update(|s, _| {
                        s.dialog = None;
                        s.send_picker = Some(SendPickerState::new(vec![sample.clone()]));
                        sync_send_picker(s);
                    });
                    settle(&mut rt);

                    rt.key(KeyEvent {
                        key: Key::Down,
                        mods: Mods::default(),
                    });
                    settle(&mut rt);
                    assert_eq!(
                        rt.state
                            .send_picker
                            .as_ref()
                            .and_then(|p| p.selected_key.as_deref()),
                        Some("ts:n2")
                    );

                    rt.update(|s, _| {
                        if let Some(p) = s.send_picker.as_mut() {
                            p.edit.replace_text("ipad");
                        }
                        sync_send_picker(s);
                    });
                    settle(&mut rt);
                    assert_eq!(picker_items(&rt.state, "ipad").len(), 1);

                    rt.key(KeyEvent {
                        key: Key::Escape,
                        mods: Mods::default(),
                    });
                    settle(&mut rt);
                    assert!(rt.state.send_picker.is_none());

                    rt.update(|s, _| {
                        let mut form = ConnectForm::default();
                        form.host
                            .replace_text("sftp://alice@nas.local:2222/srv/media");
                        form.apply_address_input();
                        assert_eq!(form.protocol, ServerProtocol::Sftp);
                        assert_eq!(form.host.text, "nas.local");
                        assert_eq!(form.port.text, "2222");
                        assert_eq!(form.path.text, "/srv/media");
                        assert_eq!(form.username.text, "alice");
                        s.dialog = Some(Dialog::ConnectServer(Box::new(form)));
                    });
                    settle(&mut rt);
                    let connect_sig = save_shot(&mut rt, &format!("connect-server-{theme}"));
                    assert_ne!(connect_sig, picker_sig);

                    let (dec_tx, dec_rx) = bounded(1);
                    rt.update(|s, _| {
                        s.dialog = Some(Dialog::IncomingTransfer {
                            offer: Box::new(IncomingOffer {
                                session_id: "s1".into(),
                                sender_alias: "Alice’s Pixel 9".into(),
                                sender_model: "Pixel 9".into(),
                                sender_ip: IpAddr::V4(Ipv4Addr::new(192, 168, 1, 55)),
                                files: vec![
                                    IncomingFileMeta {
                                        id: "1".into(),
                                        relative_path: PathBuf::from("IMG_2041.jpg"),
                                        display_name: "IMG_2041.jpg".into(),
                                        size: 4_200_000,
                                    },
                                    IncomingFileMeta {
                                        id: "2".into(),
                                        relative_path: PathBuf::from("notes.txt"),
                                        display_name: "notes.txt".into(),
                                        size: 2_048,
                                    },
                                ],
                                total_bytes: 4_202_048,
                                default_dest: PathBuf::from("/home/alice/Downloads"),
                                decision: dec_tx,
                            }),
                            dest: TextEdit::new("/home/alice/Downloads"),
                        });
                    });
                    settle(&mut rt);
                    let incoming_sig = save_shot(&mut rt, &format!("incoming-transfer-{theme}"));
                    assert_ne!(incoming_sig, connect_sig);

                    rt.key(KeyEvent {
                        key: Key::Escape,
                        mods: Mods::default(),
                    });
                    settle(&mut rt);
                    assert!(rt.state.dialog.is_none());
                    assert!(matches!(dec_rx.recv().unwrap(), OfferDecision::Decline));
                }

                assert_ne!(dark_sig, light_sig);
            },
        );
    }

    #[test]
    fn send_picker_keeps_selected_target_and_row_position_when_late_devices_arrive() {
        crate::isolated_test::run(
            "nearby::tests::send_picker_keeps_selected_target_and_row_position_when_late_devices_arrive",
            || {
                let dir = tempfile::tempdir().unwrap();
                let sample = dir.path().join("doc.pdf");
                std::fs::write(&sample, b"x").unwrap();

                let mut ui = Ui::new(Some(Location::local(dir.path().to_path_buf())), None);
                ui.services.reload_plugins_sync();
                ui.cloud_remotes = vec![CloudRemote {
                    name: "Google Drive".into(),
                    backend: "drive".into(),
                    provider_label: "Google Drive".into(),
                }];
                ui.send_picker = Some(SendPickerState::new(vec![sample]));
                sync_send_picker(&mut ui);
                assert_eq!(
                    ui.send_picker
                        .as_ref()
                        .and_then(|p| p.selected_key.as_deref()),
                    Some("cloud:Google Drive")
                );

                let (ts_peers, ls_peers) = sample_peers();
                ui.nearby.tailscale = TailscaleState::Ready {
                    taildrop_enabled: true,
                    peers: ts_peers,
                };
                ui.nearby.tailscale_loaded = true;
                ui.nearby.localsend_peers = ls_peers;
                sync_send_picker(&mut ui);

                let items = picker_items(&ui, "");
                assert_eq!(items[0].key, "cloud:Google Drive");
                assert_eq!(
                    ui.send_picker
                        .as_ref()
                        .and_then(|p| p.selected_key.as_deref()),
                    Some("cloud:Google Drive")
                );

                let generation = ui.send_picker.as_ref().unwrap().generation;
                append_plugin_send_targets(
                    &mut ui,
                    generation,
                    vec![crate::plugins::SendChoice {
                        plugin_id: "flux".into(),
                        provider_label: "Flux".into(),
                        target: tally_core::plugins::SendTarget {
                            id: "studio".into(),
                            label: "Studio Box".into(),
                            detail: "LAN".into(),
                            icon: None,
                            ready: true,
                        },
                        icon: &lucide::PLUG,
                    }],
                    vec!["Wormhole: offline".into()],
                    true,
                );
                let with_plugins = picker_items(&ui, "studio");
                assert_eq!(with_plugins.len(), 1);
                assert_eq!(with_plugins[0].category, "Plugins");
                assert_eq!(with_plugins[0].key, "plugin:flux:studio");
                assert_eq!(
                    ui.send_picker.as_ref().unwrap().plugin_errors,
                    vec!["Wormhole: offline"]
                );
            },
        );
    }

    #[test]
    fn queued_pin_and_incoming_offer_do_not_clobber_active_dialog() {
        crate::isolated_test::run(
            "nearby::tests::queued_pin_and_incoming_offer_do_not_clobber_active_dialog",
            || {
                let dir = tempfile::tempdir().unwrap();
                let ui = Ui::new(Some(Location::local(dir.path().to_path_buf())), None);
                let mut rt = Runtime::new(ui, crate::view::view, SHOT_SIZE, Env::new(true, 1.0));
                let (_, ls_peers) = sample_peers();
                let peer = ls_peers[0].clone();
                let (offer_tx, offer_rx) = crossbeam_channel::bounded(1);
                let offer = IncomingOffer {
                    session_id: "sess-q1".into(),
                    sender_alias: "Work Phone".into(),
                    sender_model: "Pixel 9".into(),
                    sender_ip: IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)),
                    files: vec![tally_core::nearby::localsend::IncomingFileMeta {
                        id: "1".into(),
                        relative_path: PathBuf::from("photo.jpg"),
                        display_name: "photo.jpg".into(),
                        size: 512,
                    }],
                    total_bytes: 512,
                    default_dest: dir.path().to_path_buf(),
                    decision: offer_tx,
                };

                rt.update(|s, tx| {
                    s.dialog = Some(Dialog::ClearRecent);
                    handle_event(
                        s,
                        NearbyEvent::LocalSendPinRequired {
                            peer: peer.clone(),
                            paths: vec![dir.path().join("a.txt")],
                            wrong: false,
                        },
                        tx,
                    );
                    handle_event(s, NearbyEvent::ReceiveOffer(offer), tx);
                });

                assert!(matches!(rt.state.dialog, Some(Dialog::ClearRecent)));
                assert_eq!(rt.state.nearby.pending_pins.len(), 1);
                assert_eq!(rt.state.nearby.pending_offers.len(), 1);
                assert!(offer_rx.try_recv().is_err());

                rt.update(|s, _| {
                    s.dialog = None;
                    let (changed, _) = surface_queued_dialogs(s);
                    assert!(changed);
                });
                assert!(matches!(rt.state.dialog, Some(Dialog::LocalSendPin { .. })));

                rt.update(|s, _| {
                    s.dialog = None;
                    let (changed, _) = surface_queued_dialogs(s);
                    assert!(changed);
                });
                assert!(matches!(
                    rt.state.dialog,
                    Some(Dialog::IncomingTransfer { .. })
                ));

                let (stale_tx, stale_rx) = crossbeam_channel::bounded(1);
                let stale_offer = IncomingOffer {
                    session_id: "sess-stale".into(),
                    sender_alias: "Old Sender".into(),
                    sender_model: String::new(),
                    sender_ip: IpAddr::V4(Ipv4Addr::new(192, 168, 1, 21)),
                    files: Vec::new(),
                    total_bytes: 0,
                    default_dest: dir.path().to_path_buf(),
                    decision: stale_tx,
                };
                rt.update(|s, _| {
                    s.dialog = Some(Dialog::ClearRecent);
                    s.nearby
                        .pending_offers
                        .push_back((stale_offer, Instant::now() - Duration::from_secs(60)));
                    let (changed, _) = surface_queued_dialogs(s);
                    assert!(changed);
                });
                assert!(matches!(stale_rx.try_recv(), Ok(OfferDecision::Decline)));
                assert!(rt.state.nearby.pending_offers.is_empty());
            },
        );
    }

    #[test]
    fn surfaced_discovery_inbox_and_discard_errors_show_in_ui() {
        crate::isolated_test::run(
            "nearby::tests::surfaced_discovery_inbox_and_discard_errors_show_in_ui",
            || {
                let dir = tempfile::tempdir().unwrap();
                let mut ui = Ui::new(Some(Location::local(dir.path().to_path_buf())), None);
                ui.services.reload_plugins_sync();
                ui.pane_mut().location = Location::Network;
                ui.pane_mut().loading = false;
                let mut rt = Runtime::new(ui, crate::view::view, SHOT_SIZE, Env::new(true, 1.0));

                rt.update(|s, tx| {
                    handle_event(
                        s,
                        NearbyEvent::TailscaleLoaded {
                            state: TailscaleState::Ready {
                                taildrop_enabled: true,
                                peers: Vec::new(),
                            },
                            waiting: Vec::new(),
                            waiting_error: Some("Operator permission required".into()),
                        },
                        tx,
                    );
                    handle_event(
                        s,
                        NearbyEvent::LocalSendPeers(Err("No network interface available".into())),
                        tx,
                    );
                    handle_event(
                        s,
                        NearbyEvent::ActionError {
                            title: "Could not discard file.txt".into(),
                            detail: "Taildrop rejected delete".into(),
                            location: "Taildrop",
                        },
                        tx,
                    );
                });
                settle(&mut rt);

                let texts: Vec<String> = rt
                    .elements()
                    .into_iter()
                    .filter_map(|e| e.text.or(e.label))
                    .collect();
                assert!(
                    texts
                        .iter()
                        .any(|t| t.contains("Operator permission required"))
                );
                assert!(
                    texts
                        .iter()
                        .any(|t| t.contains("No network interface available"))
                );
                assert!(texts.iter().any(|t| t.contains("Taildrop rejected delete")));
            },
        );
    }

    #[test]
    fn unpausable_job_hides_pause_button_and_keeps_cancel() {
        crate::isolated_test::run(
            "nearby::tests::unpausable_job_hides_pause_button_and_keeps_cancel",
            || {
                let dir = tempfile::tempdir().unwrap();
                let mut ui = Ui::new(Some(Location::local(dir.path().to_path_buf())), None);
                ui.services.reload_plugins_sync();
                ui.window_size = [SHOT_SIZE.0, SHOT_SIZE.1];
                ui.last_frame_size = [SHOT_SIZE.0, SHOT_SIZE.1];
                ui.jobs.push(crate::services::JobView {
                    id: 99,
                    label: "Send to Pixel 9".into(),
                    running: true,
                    kind: crate::services::JobKind::Transfer,
                    started: Some(Instant::now() - Duration::from_secs(2)),
                    heard: Some(Instant::now()),
                    ..Default::default()
                });
                ui.operations_open = true;
                let mut rt = Runtime::new(ui, crate::view::view, SHOT_SIZE, Env::new(true, 1.0));
                settle(&mut rt);

                let labels: Vec<String> = rt
                    .elements()
                    .into_iter()
                    .filter_map(|e| e.label.or(e.text))
                    .collect();
                assert!(labels.iter().any(|l| l == "Send to Pixel 9"));
                assert!(labels.iter().any(|l| l == "Cancel"));
                assert!(!labels.iter().any(|l| l == "Pause" || l == "Resume"));
            },
        );
    }

    #[test]
    fn connect_dialog_parses_url_on_submit_without_mangling_typing_or_leaking_password() {
        let mut form = ConnectForm::default();
        form.host.replace_text("ftp://bob:hunter2@nowhere.local");
        form.apply_address_input();
        assert_eq!(form.protocol, ServerProtocol::Ftp);
        assert_eq!(form.username.text, "bob");
        assert_eq!(form.host.text, "nowhere.local");
        assert_eq!(form.path.text, "");
        let spec = form.to_spec().unwrap();
        assert_eq!(spec.to_uri().unwrap(), "ftp://bob@nowhere.local/");
        assert_eq!(spec.effective_label(), "nowhere.local");
        assert!(!spec.to_uri().unwrap().contains("hunter2"));
    }

    #[test]
    fn a_refused_connection_can_be_asked_for_again() {
        use crate::bundled::{Fix, standing};
        crate::isolated_test::run(
            "nearby::tests::a_refused_connection_can_be_asked_for_again",
            || {
                let mut rt = Runtime::new(
                    Ui::new(None, None),
                    crate::view::view,
                    SHOT_SIZE,
                    Env::new(true, 1.0),
                );
                let loaded = |state| NearbyEvent::TailscaleLoaded {
                    state,
                    waiting: Vec::new(),
                    waiting_error: None,
                };
                rt.update(move |s, tx| {
                    handle_event(s, loaded(TailscaleState::Disconnected), tx);
                    let refused = NearbyEvent::TailscaleAnswered {
                        ask: TailscaleAsk::Connect,
                        page: None,
                        result: Err(TailscaleError::NeedsPermission {
                            command: "allow".into(),
                        }),
                    };
                    handle_event(s, refused, tx);
                    handle_event(s, loaded(TailscaleState::Disconnected), tx);
                    assert!(matches!(
                        standing(s, Bundled::Tailscale).fix,
                        Some(Fix::Run(command, Some(TailscaleAsk::Connect))) if command == "allow"
                    ));
                    handle_event(s, loaded(TailscaleState::SignedOut), tx);
                    assert!(matches!(
                        standing(s, Bundled::Tailscale).fix,
                        Some(Fix::Ask(TailscaleAsk::SignIn))
                    ));
                });
            },
        );
    }
}
