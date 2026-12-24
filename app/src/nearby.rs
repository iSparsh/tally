use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

use rune::{
    Anim, Color, Cx, DropFeedback, El, Key, KeyEvent, ScrollSpec, TextEdit, Tx, col, el, icon, row,
    text,
};
use rune_kit::{
    Badge, BadgeVariant, Button, ButtonVariant, Callout, Checkbox, ControlSize, Divider,
    IconButton, IconButtonVariant, Kit, Progress, ScrollBar, Spinner, Switch, TextInput, headless,
};
use tally_core::entry::format_size;
use tally_core::location::{Location, display_local};
use tally_core::nearby::connect::{ConnectSpec, ServerProtocol};
use tally_core::nearby::localsend::{IncomingOffer, LocalSendPeer, OfferDecision};
use tally_core::nearby::rclone::CloudRemote;
use tally_core::nearby::tailscale::{TailscalePeer, TailscaleState, WaitingFile};
use tally_core::nearby::{TransferProgress, default_receive_dir};

use crate::actions;
use crate::lucide;
use crate::services::NearbyEvent;
use crate::state::{Dialog, Ui, stray};

const PICKER_WIDTH: f32 = 520.0;
const PICKER_MAX_HEIGHT: f32 = 460.0;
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

#[derive(Clone, Debug)]
pub struct ActiveReceive {
    pub alias: String,
    pub port: u16,
    pub pin: Option<String>,
    pub expires_at: Instant,
    pub dest_dir: PathBuf,
    pub progress: Option<TransferProgress>,
}

pub struct NearbyState {
    pub tailscale: TailscaleState,
    pub tailscale_loaded: bool,
    pub tailscale_loading: bool,
    pub waiting_files: Vec<WaitingFile>,
    pub localsend_peers: Vec<LocalSendPeer>,
    pub localsend_scanning: bool,
    pub receiver: Option<ActiveReceive>,
    pub receive_require_pin: bool,
    pub receive_dir: PathBuf,
    pub mount_busy: HashSet<String>,
    pub error: Option<String>,
}

impl Default for NearbyState {
    fn default() -> Self {
        Self {
            tailscale: TailscaleState::NotInstalled,
            tailscale_loaded: false,
            tailscale_loading: false,
            waiting_files: Vec::new(),
            localsend_peers: Vec::new(),
            localsend_scanning: false,
            receiver: None,
            receive_require_pin: false,
            receive_dir: default_receive_dir(),
            mount_busy: HashSet::new(),
            error: None,
        }
    }
}

pub struct SendPickerState {
    pub sources: Vec<PathBuf>,
    pub edit: TextEdit,
    pub selected: usize,
}

impl SendPickerState {
    pub fn new(sources: Vec<PathBuf>) -> Self {
        let mut edit = TextEdit::new("");
        edit.focused = true;
        Self {
            sources,
            edit,
            selected: 0,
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
            save_bookmark: false,
            error: None,
        }
    }
}

impl ConnectForm {
    pub fn apply_uri_if_pasted(&mut self) {
        let raw = self.host.text.trim().to_string();
        if !raw.contains("://") && !(raw.contains('@') && raw.contains(':')) {
            return;
        }
        let Some(parsed) = ConnectSpec::parse_uri(&raw) else {
            return;
        };
        self.protocol = parsed.protocol;
        self.host.replace_text(&parsed.host);
        self.port
            .replace_text(parsed.port.map(|p| p.to_string()).unwrap_or_default());
        self.path.replace_text(&parsed.path);
        self.username.replace_text(&parsed.username);
        self.use_tls = parsed.use_tls;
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

#[derive(Clone)]
enum SendTarget {
    Tailscale(TailscalePeer),
    LocalSend(LocalSendPeer),
    CloudRemote(CloudRemote),
    DropboxFolder(PathBuf),
    ServerMount(PathBuf),
}

struct PickerItem {
    category: &'static str,
    label: String,
    detail: String,
    icon: &'static rune::Icon,
    muted: bool,
    target: SendTarget,
}

pub fn refresh(s: &mut Ui, force_localsend: bool) {
    s.nearby.tailscale_loading = true;
    s.nearby.localsend_scanning = true;
    s.nearby.error = None;
    s.services.refresh_nearby(s.id, force_localsend);
}

pub fn open_send_picker(s: &mut Ui, sources: Vec<PathBuf>) {
    if s.chooser.is_some() || sources.is_empty() {
        return;
    }
    s.context_menu = None;
    s.palette = None;
    s.send_picker = Some(SendPickerState::new(sources));
    refresh(s, false);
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
    s.context_menu = None;
    s.send_picker = None;
    s.palette = None;
    s.dialog = Some(Dialog::ConnectServer(Box::default()));
}

pub fn toggle_receive(s: &mut Ui) {
    if s.nearby.receiver.is_some() {
        s.services.stop_localsend_receive(s.id);
    } else {
        let dest = s.nearby.receive_dir.clone();
        let pin = s.nearby.receive_require_pin;
        s.nearby.error = None;
        s.services.start_localsend_receive(s.id, dest, pin);
    }
}

pub fn accept_incoming_transfer(s: &mut Ui) {
    let Some(Dialog::IncomingTransfer { offer, dest }) = s.dialog.take() else {
        return;
    };
    let dest_dir = PathBuf::from(dest.text.trim());
    let dest_dir = if dest_dir.as_os_str().is_empty() {
        s.nearby.receive_dir.clone()
    } else {
        dest_dir
    };
    s.nearby.receive_dir = dest_dir.clone();
    let _ = offer.decision.send(OfferDecision::Accept { dest_dir });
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
    form.apply_uri_if_pasted();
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
        let _ = tally_core::xdg::edit_bookmarks(|bookmarks| {
            if !bookmarks.iter().any(|b| b.uri == save_uri) {
                bookmarks.push(tally_core::xdg::Bookmark {
                    uri: save_uri,
                    label: save_label,
                });
            }
        });
        s.services.refresh_places();
    }
    s.dialog = None;
    s.navigate(Location::Remote { uri, label });
}

pub fn open_cloud_remote(s: &mut Ui, remote: CloudRemote) {
    if let Some(existing) = s.services.managed_mount_path(&remote.name) {
        s.navigate(Location::local(existing));
        return;
    }
    let key = format!("cloud:{}", remote.name);
    if s.nearby.mount_busy.contains(&key) {
        return;
    }
    s.nearby.error = None;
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
        NearbyEvent::TailscaleLoaded { state, waiting } => {
            s.nearby.tailscale = state;
            s.nearby.tailscale_loaded = true;
            s.nearby.tailscale_loading = false;
            s.nearby.waiting_files = waiting;
        }
        NearbyEvent::LocalSendPeers(peers) => {
            s.nearby.localsend_peers = peers;
            s.nearby.localsend_scanning = false;
        }
        NearbyEvent::ReceiveStarted {
            alias,
            port,
            pin,
            expires_at,
            dest_dir,
        } => {
            s.nearby.error = None;
            s.nearby.receiver = Some(ActiveReceive {
                alias,
                port,
                pin,
                expires_at,
                dest_dir,
                progress: None,
            });
        }
        NearbyEvent::ReceiveStopped { reason } => {
            s.nearby.receiver = None;
            if let Some(msg) = reason {
                s.nearby.error = Some(msg.clone());
                actions::error_with_location(s, "Stopped receiving files", msg, Some("Receive"));
            }
        }
        NearbyEvent::ReceiveOffer(offer) => {
            if s.dialog.is_some() {
                let _ = offer.decision.send(OfferDecision::Decline);
                actions::toast(
                    s,
                    "Declined incoming transfer while another dialog was open",
                    None,
                );
                return;
            }
            let dest = TextEdit::new(s.nearby.receive_dir.display().to_string());
            s.dialog = Some(Dialog::IncomingTransfer {
                offer: Box::new(offer),
                dest,
            });
        }
        NearbyEvent::ReceiveProgress(progress) => {
            if let Some(rx) = s.nearby.receiver.as_mut() {
                rx.progress = Some(progress);
            }
        }
        NearbyEvent::ReceiveCompleted {
            sender_alias,
            saved_files,
        } => {
            if let Some(rx) = s.nearby.receiver.as_mut() {
                rx.progress = None;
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
            s.nearby.error = Some(reason.clone());
            actions::error_with_location(s, "Transfer failed", reason, Some("Receive"));
        }
        NearbyEvent::LocalSendPinRequired { peer, paths, wrong } => {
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
        } => {
            s.nearby.mount_busy.remove(&key);
            match result {
                Ok(path) => {
                    s.nearby.error = None;
                    if open {
                        s.navigate(Location::local(path));
                    }
                }
                Err(err) => {
                    s.nearby.error = Some(err.clone());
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
        } => {
            s.nearby.mount_busy.remove(&path.display().to_string());
            match result {
                Ok(()) => {
                    s.nearby.error = None;
                    actions::toast(s, "Disconnected", Some(label));
                }
                Err(err) => {
                    s.nearby.error = Some(err.clone());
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

fn picker_items(s: &Ui, query: &str) -> Vec<PickerItem> {
    let needle = query.trim().to_ascii_lowercase();
    let matches_query = |label: &str, detail: &str| {
        needle.is_empty()
            || label.to_ascii_lowercase().contains(&needle)
            || detail.to_ascii_lowercase().contains(&needle)
    };
    let mut out = Vec::new();

    if let TailscaleState::Ready { peers, .. } = &s.nearby.tailscale {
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
                "Tailscale · Asleep".to_string()
            } else {
                format!("Tailscale · {} · Asleep", os_label(&peer.os))
            };
            if matches_query(&peer.label, &detail) {
                out.push(PickerItem {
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

    for peer in &s.nearby.localsend_peers {
        let detail = if peer.device_model.is_empty() {
            "LocalSend".to_string()
        } else {
            format!("LocalSend · {}", peer.device_model)
        };
        if matches_query(&peer.alias, &detail) {
            out.push(PickerItem {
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
            out.push(PickerItem {
                category: "Online Drives",
                label: remote.name.clone(),
                detail: remote.provider_label.clone(),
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
        if s.services.is_managed_mount(&mount.mountpoint) {
            continue;
        }
        let detail = mount.source.clone();
        if matches_query(&mount.label, &detail) {
            out.push(PickerItem {
                category: "Servers",
                label: mount.label.clone(),
                detail,
                icon: &lucide::SERVER,
                muted: false,
                target: SendTarget::ServerMount(mount.mountpoint.clone()),
            });
        }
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
                    "Device is asleep",
                    format!(
                        "{} is offline on Tailscale. Wake it up and try again.",
                        peer.label
                    ),
                    Some("Taildrop"),
                );
                return;
            }
            if sources.iter().any(|p| p.is_dir()) {
                actions::error_with_location(
                    s,
                    "Taildrop sends files only",
                    "Compress the folder first, or send it with LocalSend.",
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
            if let Some(mountpoint) = s.services.managed_mount_path(&remote.name) {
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
    }
}

fn run_selected(s: &mut Ui, tx: &mut Tx) {
    let Some(picker) = s.send_picker.as_ref() else {
        return;
    };
    let items = picker_items(s, &picker.edit.text);
    if items.is_empty() {
        return;
    }
    let idx = picker.selected.min(items.len() - 1);
    let sources = picker.sources.clone();
    let target = items[idx].target.clone();
    dispatch_send(s, tx, sources, target);
}

fn picker_key(s: &mut Ui, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let Some(picker) = s.send_picker.as_ref() else {
        return false;
    };
    let count = picker_items(s, &picker.edit.text).len();
    match &ev.key {
        Key::Escape => {
            close_send_picker(s, tx);
            true
        }
        Key::Down => {
            if count > 0
                && let Some(p) = s.send_picker.as_mut()
            {
                p.selected = (p.selected + 1) % count;
                tx.scroll_into_view(format!("send-row-{}", p.selected));
            }
            true
        }
        Key::Up => {
            if count > 0
                && let Some(p) = s.send_picker.as_mut()
            {
                p.selected = if p.selected == 0 {
                    count - 1
                } else {
                    p.selected - 1
                };
                tx.scroll_into_view(format!("send-row-{}", p.selected));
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
    let selected = picker.selected.min(items.len().saturating_sub(1));
    let width = PICKER_WIDTH.min(s.window_size[0] - 32.0);
    let max_h = PICKER_MAX_HEIGHT.min(s.window_size[1] - 48.0);
    let summary = summarize_sources(&picker.sources);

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
                p.selected = 0;
            }
            tx.focus(PICKER_INPUT_KEY, false);
        });
    }
    let input = field
        .on_edit(|s: &mut Ui| match s.send_picker.as_mut() {
            Some(p) => &mut p.edit,
            None => stray(&mut s.stray),
        })
        .on_change(|s: &mut Ui, _| {
            if let Some(p) = s.send_picker.as_mut() {
                p.selected = 0;
            }
        })
        .on_submit(|s: &mut Ui, tx: &mut Tx| run_selected(s, tx))
        .on_key(|s: &mut Ui, ev, tx: &mut Tx| picker_key(s, ev, tx))
        .build(k)
        .key(PICKER_INPUT_KEY);

    let scanning = s.nearby.tailscale_loading || s.nearby.localsend_scanning;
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
        let active = index == selected;
        let sources = picker.sources.clone();
        let target = item.target.clone();
        let label_color = if item.muted {
            k.c.text_muted
        } else {
            k.c.text_base
        };
        let row_el = row()
            .key(format!("send-row-{index}"))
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
            .child(icon(item.icon, PICKER_ICON_SIZE).color(if item.muted {
                k.c.icon_faint
            } else {
                k.c.icon_muted
            }))
            .child(
                text(item.label.clone())
                    .font(k.ty.ui_compact)
                    .color(label_color)
                    .max_w(260.0)
                    .truncate(),
            )
            .child(
                text(item.detail.clone())
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_faint)
                    .grow(1.0)
                    .truncate(),
            );
        list = list.child(row_el);
    }

    if let Some(hint) = tailscale_picker_hint(k, &s.nearby.tailscale, s.nearby.tailscale_loaded) {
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

fn tailscale_picker_hint(k: &Kit, state: &TailscaleState, loaded: bool) -> Option<El> {
    if !loaded {
        return None;
    }
    match state {
        TailscaleState::NeedsPermission { command } => {
            let cmd = command.clone();
            Some(
                Callout::warning()
                    .title("Tailscale needs permission")
                    .child(
                        row()
                            .w_full()
                            .gap(8.0)
                            .items_center()
                            .child(
                                text(command.clone())
                                    .font(k.ty.text_xsmall)
                                    .color(k.c.text_muted)
                                    .grow(1.0)
                                    .truncate(),
                            )
                            .child(
                                Button::new("Copy Command")
                                    .variant(ButtonVariant::Neutral)
                                    .control_size(ControlSize::Small)
                                    .on_press(move |s: &mut Ui, tx: &mut Tx| {
                                        let to_copy = cmd.clone();
                                        tx.copy_then(to_copy, |s: &mut Ui, res, _| {
                                            if res.is_ok() {
                                                actions::toast(s, "Command copied", None);
                                            }
                                        });
                                        let _ = s;
                                    })
                                    .build(k),
                            ),
                    )
                    .build(k),
            )
        }
        TailscaleState::SignedOut => Some(
            Callout::warning()
                .title("Tailscale is signed out")
                .description("Run `tailscale up` in a terminal to see your devices.")
                .build(k),
        ),
        TailscaleState::Disconnected => Some(
            Callout::warning()
                .title("Tailscale is disconnected")
                .description("Run `tailscale up` to reconnect.")
                .build(k),
        ),
        TailscaleState::DaemonStopped => Some(
            Callout::warning()
                .title("Tailscale service is stopped")
                .description("Start tailscaled to send files over Taildrop.")
                .build(k),
        ),
        _ => None,
    }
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
    let secs = expires_at
        .saturating_duration_since(Instant::now())
        .as_secs();
    let mins = secs / 60;
    let rem = secs % 60;
    format!("{mins}:{rem:02}")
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

pub fn open_folder_for_path(s: &mut Ui, path: &Path) {
    if path.is_dir() {
        s.navigate(Location::local(path.to_path_buf()));
    } else if let Some(parent) = path.parent() {
        s.navigate(Location::local(parent.to_path_buf()));
    }
}

pub fn network_page(s: &Ui, cx: &mut Cx<Ui>, pane_id: u64) -> El {
    let k = crate::view::kit_for(s, cx);
    let scanning = s.nearby.tailscale_loading || s.nearby.localsend_scanning;
    let receiving = s.nearby.receiver.is_some();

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
        .w_full()
        .items_center()
        .gap(12.0)
        .child(
            col()
                .gap(2.0)
                .grow(1.0)
                .min_w(0.0)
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
        .child(receive_toggle)
        .child(refresh_control)
        .child(connect_btn);

    let mut content = col()
        .w_full()
        .max_w(PAGE_MAX_WIDTH)
        .gap(PAGE_SECTION_GAP)
        .child(header);

    if let Some(err) = &s.nearby.error {
        content = content.child(
            Callout::danger()
                .title("Network")
                .child(
                    row()
                        .w_full()
                        .gap(8.0)
                        .items_center()
                        .child(
                            text(err.clone())
                                .font(k.ty.text_small)
                                .color(k.c.text_base)
                                .wrap_anywhere()
                                .grow(1.0),
                        )
                        .child(
                            IconButton::new(&lucide::X)
                                .variant(IconButtonVariant::GhostMuted)
                                .control_size(ControlSize::Small)
                                .help("Dismiss")
                                .on_press(|s: &mut Ui| s.nearby.error = None)
                                .build(k),
                        ),
                )
                .build(k),
        );
    }

    if let Some(rx) = &s.nearby.receiver {
        content = content.child(active_receive_strip(s, k, rx));
    }

    if !s.nearby.waiting_files.is_empty() {
        content = content.child(waiting_files_section(s, k));
    }

    content = content.child(devices_section(s, k));

    if !s.cloud_remotes.is_empty() || !s.dropbox_folders.is_empty() {
        content = content.child(online_drives_section(s, k));
    }

    content = content.child(servers_section(s, k));

    col()
        .key(format!("network-page-{pane_id}"))
        .w_full()
        .h_full()
        .min_h(0.0)
        .px(PAGE_PAD_X)
        .py(PAGE_PAD_Y)
        .items_center()
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .scroll_bar_styled(rune_kit::ScrollBarStyle::from_kit(k))
        .child(content)
}

fn active_receive_strip(s: &Ui, k: &Kit, rx: &ActiveReceive) -> El {
    let dest = rx.dest_dir.clone();
    let remaining = format_remaining(rx.expires_at);
    let subtitle = format!(
        "Port {} · Saves to {} · Stops in {}",
        rx.port,
        display_local(&rx.dest_dir),
        remaining
    );
    let mut top = row()
        .w_full()
        .gap(12.0)
        .items_center()
        .child(icon(&lucide::WIFI, 18.0).color(k.c.icon_base))
        .child(
            col()
                .gap(2.0)
                .grow(1.0)
                .min_w(0.0)
                .child(
                    row()
                        .gap(8.0)
                        .items_center()
                        .child(
                            text(format!("Receiving as {}", rx.alias))
                                .font(k.ty.body_medium)
                                .color(k.c.text_base)
                                .truncate(),
                        )
                        .children(
                            rx.pin
                                .as_ref()
                                .map(|pin| Badge::new(format!("PIN {pin}")).build(k)),
                        ),
                )
                .child(
                    text(subtitle)
                        .font(k.ty.text_xsmall)
                        .color(k.c.text_muted)
                        .truncate(),
                ),
        )
        .child(
            Checkbox::new(s.nearby.receive_require_pin)
                .label("Require PIN")
                .on_toggle(|s: &mut Ui| {
                    s.nearby.receive_require_pin = !s.nearby.receive_require_pin;
                    let dest = s.nearby.receive_dir.clone();
                    let pin = s.nearby.receive_require_pin;
                    s.services.start_localsend_receive(s.id, dest, pin);
                })
                .build(k),
        )
        .child(
            Button::new("Open Folder")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut Ui| open_folder_for_path(s, &dest))
                .build(k),
        )
        .child(
            Button::new("Stop")
                .variant(ButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .on_press(|s: &mut Ui| s.services.stop_localsend_receive(s.id))
                .build(k),
        );

    let mut strip = col()
        .key("network-receive-strip")
        .w_full()
        .px(16.0)
        .py(12.0)
        .gap(8.0)
        .radius(k.radius.lg)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted);
    top = top.min_w(0.0);
    strip = strip.child(top);

    if let Some(progress) = &rx.progress {
        let ratio = if progress.total_bytes > 0 {
            (progress.done_bytes as f32 / progress.total_bytes as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let detail = format!(
            "{} · {} of {}",
            progress.current,
            format_size(progress.done_bytes),
            format_size(progress.total_bytes),
        );
        strip = strip
            .child(
                text(detail)
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_muted)
                    .truncate(),
            )
            .child(Progress::new(Some(ratio)).build(k));
    }

    strip
}

fn waiting_files_section(s: &Ui, k: &Kit) -> El {
    let mut rows = Vec::new();
    for file in &s.nearby.waiting_files {
        let save_file = file.clone();
        let discard_name = file.name.clone();
        let dest_dir = s.nearby.receive_dir.clone();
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

    if let Some(status_banner) =
        tailscale_page_banner(k, &s.nearby.tailscale, s.nearby.tailscale_loaded)
    {
        section = section.child(status_banner);
    }

    let mut rows = Vec::new();
    if let TailscaleState::Ready { peers, .. } = &s.nearby.tailscale {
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
                format!("Tailscale · {} · Asleep", os_label(&peer.os))
            };
            let trailing = if !peer.online {
                Badge::new("Asleep").variant(BadgeVariant::Subtle).build(k)
            } else if matches!(
                peer.os.to_ascii_lowercase().as_str(),
                "linux" | "macos" | "windows"
            ) && !peer.host.is_empty()
            {
                let uri = format!("sftp://{}/", peer.host);
                let label = peer.label.clone();
                Button::new("Open SFTP")
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut Ui| {
                        s.navigate(Location::Remote {
                            uri: uri.clone(),
                            label: label.clone(),
                        });
                    })
                    .build(k)
            } else {
                el()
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
                let drop_peer = peer.clone();
                item = item
                    .help(format!(
                        "Drop files here to send to {} via Taildrop",
                        peer.label
                    ))
                    .drop_feedback(|_: &Ui, info| {
                        if info.paths().is_empty() {
                            DropFeedback::none()
                        } else {
                            DropFeedback::from(rune::DragOperation::Copy)
                                .accepts(rune::DragOperations::COPY)
                        }
                    })
                    .on_drop_files(move |s: &mut Ui, paths, _| {
                        let files: Vec<PathBuf> = paths.to_vec();
                        if files.iter().any(|p| p.is_dir()) {
                            actions::error_with_location(
                                s,
                                "Taildrop sends files only",
                                "Compress the folder first, or send it with LocalSend.",
                                Some("Taildrop"),
                            );
                        } else if !files.is_empty() {
                            s.services.send_taildrop(s.id, drop_peer.clone(), files);
                        }
                    });
            }
            rows.push(item);
        }
    }

    for peer in &s.nearby.localsend_peers {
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
        let drop_peer = peer.clone();
        let item = network_row(
            k,
            format!("ls-peer-{}", peer.fingerprint),
            icon_glyph,
            &peer.alias,
            subtitle,
            false,
            Badge::new("LocalSend")
                .variant(BadgeVariant::Subtle)
                .build(k),
        )
        .help(format!(
            "Drop files or folders here to send to {}",
            peer.alias
        ))
        .drop_feedback(|_: &Ui, info| {
            if info.paths().is_empty() {
                DropFeedback::none()
            } else {
                DropFeedback::from(rune::DragOperation::Copy).accepts(rune::DragOperations::COPY)
            }
        })
        .on_drop_files(move |s: &mut Ui, paths, _| {
            let files: Vec<PathBuf> = paths.to_vec();
            if !files.is_empty() {
                s.services
                    .send_localsend(s.id, drop_peer.clone(), files, None);
            }
        });
        rows.push(item);
    }

    if rows.is_empty() {
        let empty_text = match &s.nearby.tailscale {
            TailscaleState::NotInstalled => {
                "Install Tailscale for Taildrop, or open LocalSend on another device on this network."
            }
            _ => {
                "No devices nearby right now. Open LocalSend on another device or wake a Tailscale device."
            }
        };
        section = section.child(
            text(empty_text)
                .font(k.ty.text_small)
                .color(k.c.text_muted)
                .px(4.0),
        );
    } else {
        section = section.child(flat_list_surface(k, rows));
    }

    section
}

fn online_drives_section(s: &Ui, k: &Kit) -> El {
    let mut rows = Vec::new();
    for remote in &s.cloud_remotes {
        let mounted = s.services.managed_mount_path(&remote.name);
        let key = format!("cloud:{}", remote.name);
        let busy = s.nearby.mount_busy.contains(&key);
        let subtitle = if busy {
            format!("{} · Connecting…", remote.provider_label)
        } else if mounted.is_some() {
            format!("{} · Connected", remote.provider_label)
        } else {
            remote.provider_label.clone()
        };
        let open_remote = remote.clone();
        let trailing = if busy {
            el().size(24.0, 24.0)
                .center()
                .child(Spinner::new().size(14.0).build(k))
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
                crate::diagnostics::sanitize_text(uri),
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
        if s.services.is_managed_mount(&mount.mountpoint) {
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
        rows.push(
            network_row(
                k,
                format!("saved-server-{uri}"),
                &lucide::SERVER,
                &bookmark.label,
                crate::diagnostics::sanitize_text(&uri),
                false,
                Button::new("Connect")
                    .variant(ButtonVariant::Neutral)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut Ui| s.navigate(open_loc.clone()))
                    .build(k),
            )
            .on_press(move |s: &mut Ui| s.navigate(click_loc.clone())),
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
                col()
                    .gap(2.0)
                    .grow(1.0)
                    .min_w(0.0)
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
    )
}

fn tailscale_page_banner(k: &Kit, state: &TailscaleState, loaded: bool) -> Option<El> {
    if !loaded {
        return None;
    }
    match state {
        TailscaleState::Ready {
            taildrop_enabled: false,
            ..
        } => Some(
            Callout::warning()
                .title("Taildrop is disabled for your tailnet")
                .description(
                    "Turn on Taildrop in your Tailscale admin console to send and receive files.",
                )
                .build(k),
        ),
        TailscaleState::Error(msg) => Some(
            Callout::danger()
                .title("Could not reach Tailscale")
                .description(msg.clone())
                .build(k),
        ),
        other => tailscale_picker_hint(k, other, true),
    }
}
