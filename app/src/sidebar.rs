use std::path::{Path, PathBuf};

use rune::{Cx, DropFeedback, El, Icon, col, el, row};
use rune_kit::shell::{Sidebar, SidebarHeader, SidebarRow};
use rune_kit::{FileNode, Tree, TreeItem};
use rune_kit::{IconButton, IconButtonVariant, Kit, Loader};

use tally_core::location::Location;
use tally_core::mounts::Drive;
use tally_core::nearby::tailscale::{TailscalePeer, TailscaleState};
use tally_core::plugins::Bundled;

use crate::actions;
use crate::menus::TailnetTarget;
use crate::services::{IS_FOLDER, WRITABLE};
use crate::state::{Dialog, DropSite, SpringTarget, Ui};

const RING_WIDTH: f32 = 2.0;
const TREE_SHARE: f32 = 0.5;
const SECTION_GAP: f32 = 2.0;
const ROW_HEIGHT: f32 = 32.0;
const DRIVE_ROW_HEIGHT: f32 = 44.0;
const ICON_SIZE: f32 = 16.0;
const STATUS_LOADER_SIZE: f32 = 14.0;
const STATUS_SLOT_SIZE: f32 = 24.0;

#[derive(Clone, Copy)]
struct Glyph(&'static [&'static str], &'static Icon);

const RECENT: Glyph = Glyph(&["document-open-recent-symbolic"], &crate::lucide::HISTORY);
const HOME: Glyph = Glyph(&["user-home-symbolic"], &crate::lucide::HOUSE);
const ROOT: Glyph = Glyph(
    &["drive-harddisk-system-symbolic", "drive-harddisk-symbolic"],
    &crate::lucide::HARD_DRIVE,
);
const DRIVE: Glyph = Glyph(&["drive-harddisk-symbolic"], &crate::lucide::HARD_DRIVE);
const REMOVABLE: Glyph = Glyph(
    &["drive-removable-media-symbolic", "drive-harddisk-symbolic"],
    &crate::lucide::USB,
);
const LOCKED: Glyph = Glyph(&["channel-secure-symbolic"], &crate::lucide::LOCK);
const TRASH: Glyph = Glyph(&["user-trash-symbolic"], &crate::lucide::TRASH_2);
const SERVER: Glyph = Glyph(&["network-server-symbolic"], &crate::lucide::SERVER);
const PINNED: Glyph = Glyph(&["folder-symbolic"], &crate::lucide::FOLDER);
const NETWORK: Glyph = Glyph(&["network-workgroup-symbolic"], &crate::lucide::GLOBE);
const REMOTE: Glyph = Glyph(
    &["folder-remote-symbolic", "network-server-symbolic"],
    &crate::lucide::SERVER,
);
const CLOUD: Glyph = Glyph(&[], &crate::lucide::CLOUD);
const COMPUTER: Glyph = Glyph(&["computer-symbolic"], &crate::lucide::MONITOR);
const PHONE: Glyph = Glyph(&["phone-symbolic"], &crate::lucide::SMARTPHONE);
const CONNECT: Glyph = Glyph(&[], &crate::lucide::PLUG);
const QUIET_ROW: f32 = 0.55;
const EJECT_NAMES: &[&str] = &["media-eject-symbolic"];

fn with_glyph(row: SidebarRow, s: &Ui, k: &Kit, glyph: Glyph) -> SidebarRow {
    match crate::browser::theme_image(s, glyph.0, ICON_SIZE) {
        Some(image) => row.avatar(themed_icon(k, &image)),
        None => row.icon(glyph.1),
    }
}

fn themed_icon(k: &Kit, image: &rune::Image) -> El {
    rune::el()
        .size(ICON_SIZE, ICON_SIZE)
        .pixels_fit(image.pixels(), rune::SurfaceFit::Fit)
        .pixels_tint(k.c.icon_muted)
}

fn with_centered_glyph(
    row: SidebarRow,
    s: &Ui,
    k: &Kit,
    glyph: Glyph,
    selected: bool,
) -> SidebarRow {
    let icon = match crate::browser::theme_image(s, glyph.0, ICON_SIZE) {
        Some(image) => themed_icon(k, &image),
        None => rune::icon(glyph.1, ICON_SIZE).color(if selected {
            k.c.icon_base
        } else {
            k.c.icon_muted
        }),
    };
    row.avatar(icon.offset(0.0, k.caption().line_height / 2.0))
}

fn tree_height(s: &Ui, k: &Kit) -> f32 {
    let row = rune_kit::TreeStyle::from_kit(k).row_height;
    let room = (s.window_size[1] * TREE_SHARE / row).floor().max(1.0);
    room.min(s.folder_tree.visible_len() as f32) * row
}

struct Section {
    title: &'static str,
    key: &'static str,
    menu: Option<fn(&mut Ui, rune::PointerPress)>,
    rows: Vec<El>,
}

impl Section {
    fn new(title: &'static str, key: &'static str) -> Self {
        Self {
            title,
            key,
            menu: None,
            rows: Vec::new(),
        }
    }

    fn menu(mut self, open: fn(&mut Ui, rune::PointerPress)) -> Self {
        self.menu = Some(open);
        self
    }

    fn row(mut self, row: El) -> Self {
        self.rows.push(row);
        self
    }

    fn build(self, s: &Ui, k: &Kit) -> El {
        let key = self.key;
        let collapsed = s
            .services
            .config()
            .appearance
            .collapsed_sections
            .contains(key);
        let header = SidebarHeader::new(self.title)
            .collapsed(collapsed)
            .on_toggle(move |s: &mut Ui, _| {
                s.services.update_config(move |c| {
                    let folded = &mut c.appearance.collapsed_sections;
                    if !folded.remove(key) {
                        folded.insert(key.into());
                    }
                });
            })
            .build(k);
        let header = match self.menu {
            Some(open) => header.on_secondary_press(move |s: &mut Ui, point, _| open(s, point)),
            None => header,
        };
        let section = col()
            .key(key)
            .role("group")
            .label(self.title)
            .w_full()
            .gap(SECTION_GAP)
            .motion(k.motion.disclosure)
            .child(
                col()
                    .key("section-top")
                    .w_full()
                    .fill(k.c.bg_deep)
                    .sticky_top(0.0)
                    .child(header),
            );
        if !collapsed {
            return section.children(self.rows);
        }
        section.on_drop_hover_within(move |s: &mut Ui, over, tx| {
            actions::spring_hover(s, SpringTarget::Section(key), over, tx)
        })
    }
}

pub fn view(s: &Ui, cx: &mut Cx<Ui>) -> El {
    let k = crate::view::kit_for(s, cx);
    let config = s.services.config();
    let mut sidebar = Sidebar::new()
        .label("Places")
        .inset(6.0)
        .header_gap(8.0)
        .header_padding(4.0, 6.0)
        .row_gap(1.0);

    let mut places = Section::new("Places", "places");
    let current = &s.pane().location;
    let home = Location::home();
    if config.appearance.show_recent && s.offers(&Location::Recent) {
        places = places.row(nav_row_selected(
            k,
            s,
            "Recent",
            RECENT,
            &Location::Recent,
            current,
            ROW_HEIGHT,
        ));
    }
    places = places.row(nav_row_selected(
        k, s, "Home", HOME, &home, current, ROW_HEIGHT,
    ));
    for (label, path) in s.places.iter().skip(1) {
        places = places.row(nav_row_selected(
            k,
            s,
            label.as_str(),
            place_icon(label),
            &Location::local(path.clone()),
            current,
            ROW_HEIGHT,
        ));
    }
    places = places.row(nav_row_selected(
        k,
        s,
        "File System",
        ROOT,
        &Location::local("/"),
        current,
        ROW_HEIGHT,
    ));
    if s.offers(&Location::Trash) {
        places = places.row(nav_row_selected(
            k,
            s,
            "Trash",
            TRASH,
            &Location::Trash,
            current,
            ROW_HEIGHT,
        ));
    }
    sidebar = sidebar.child(places.build(s, k));

    if config.appearance.sidebar_tree && s.folder_tree_ready {
        let kit = k.clone();
        let tree_el = Tree::new(
            |s: &Ui| &s.folder_tree,
            |s: &mut Ui| &mut s.folder_tree,
            |n: &FileNode<()>| n.label(),
        )
        .row(TreeItem::file)
        .row_el(move |s: &Ui, _, row, el| {
            let path = crate::actions::tree_path(row.id);
            folder_drop(&kit, s, el, path, DropSite::Tree)
        })
        .on_select(|s: &mut Ui, id, tx| {
            s.navigate(Location::local(crate::actions::tree_path(id)));
            tx.blur();
        })
        .on_toggle(|s: &mut Ui, id, open, _| {
            if open && !s.folder_tree.has_children(id) {
                actions::refresh_folder_tree(s, vec![actions::tree_path(id)]);
            }
        })
        .on_menu(|s: &mut Ui, id, point, _| {
            actions::place_context(s, Location::local(crate::actions::tree_path(id)), point)
        })
        .build(s, k)
        .h(tree_height(s, k))
        .w_full();
        let section = Section::new("Folders", "folders").row(tree_el);
        sidebar = sidebar.child(section.build(s, k));
    }

    if !s.bookmarks.is_empty() {
        let mut pins = Section::new("Pinned", "pins");
        for bookmark in &s.bookmarks {
            let location = tally_core::xdg::location_for_bookmark(bookmark);
            if !s.offers(&location) {
                continue;
            }
            pins = pins.row(nav_row_selected(
                k,
                s,
                &bookmark.label,
                if location.is_remote() { SERVER } else { PINNED },
                &location,
                current,
                ROW_HEIGHT,
            ));
        }
        sidebar = sidebar.child(pins.build(s, k));
    }

    let listed: Vec<&Drive> = s
        .drives
        .iter()
        .filter(|d| d.mountpoint.as_deref() != Some(std::path::Path::new("/")))
        .collect();
    if config.appearance.show_drives && !listed.is_empty() {
        let mut drives = Section::new("Drives", "drives");
        for drive in listed {
            drives = drives.row(drive_row(k, s, drive, current));
        }
        sidebar = sidebar.child(drives.build(s, k));
    }

    if let Some(tailnet) = tailnet_section(s, k, current) {
        sidebar = sidebar.child(tailnet.build(s, k));
    }

    if config.appearance.show_network && s.offers(&Location::Network) {
        let mut remote = Section::new("Remote", "remote");
        remote = remote.row(nav_row_selected(
            k,
            s,
            "Network",
            NETWORK,
            &Location::Network,
            current,
            ROW_HEIGHT,
        ));
        for (name, uri) in &s.remote_mounts {
            let location = Location::Remote {
                uri: uri.clone(),
                label: name.clone(),
            };
            let waiting = s.services.removal_waiting(Path::new(uri));
            let working = s.remote_busy.contains(uri);
            let active_transfer = remote_has_active_job(s, uri);
            let trailing = remote_trailing(k, s, uri, waiting, working, active_transfer);
            let menu = location.clone();
            let selected = current.same_folder(&location);
            let mut remote_row = SidebarRow::new(name)
                .selected(selected)
                .trailing(row().child(trailing))
                .on_select(move |s: &mut Ui, tx| {
                    s.navigate(location.clone());
                    tx.blur();
                });
            if waiting || working || active_transfer {
                let (subtitle, color) = if waiting {
                    ("Waiting to disconnect…", k.c.warning.fg)
                } else if working {
                    ("Disconnecting…", k.c.text_muted)
                } else {
                    ("Busy", k.c.warning.fg)
                };
                remote_row = with_centered_glyph(remote_row, s, k, REMOTE, selected)
                    .height(DRIVE_ROW_HEIGHT)
                    .subtitle(subtitle)
                    .subtitle_color(color);
            } else {
                remote_row = with_glyph(remote_row, s, k, REMOTE).height(ROW_HEIGHT);
            }
            let tip = remote_tooltip(uri, waiting, working, active_transfer);
            remote = remote.row(
                arrow_stop(k, remote_row.build(k))
                    .help(tip)
                    .on_secondary_press(move |s: &mut Ui, point, _| {
                        actions::place_context(s, menu.clone(), point)
                    })
                    .key(format!("mount-{uri}")),
            );
        }
        for mount in &s.network_mounts {
            if s.is_managed_mount(&mount.mountpoint) {
                continue;
            }
            let loc = Location::local(mount.mountpoint.clone());
            let selected = current.same_folder(&loc);
            let menu = loc.clone();
            let busy = s
                .nearby
                .mount_busy
                .contains(&mount.mountpoint.display().to_string());
            let mut mount_row = SidebarRow::new(&mount.label).selected(selected).on_select(
                move |s: &mut Ui, tx| {
                    s.navigate(loc.clone());
                    tx.blur();
                },
            );
            if busy {
                mount_row = with_centered_glyph(mount_row, s, k, REMOTE, selected)
                    .height(DRIVE_ROW_HEIGHT)
                    .subtitle("Disconnecting…")
                    .subtitle_color(k.c.text_muted)
                    .trailing(removal_loader(
                        k,
                        "Disconnecting",
                        "Disconnecting mount…",
                        false,
                    ));
            } else {
                mount_row = with_glyph(mount_row, s, k, REMOTE).height(ROW_HEIGHT);
                if mount.is_fuse {
                    let disc_path = mount.mountpoint.clone();
                    let disc_label = mount.label.clone();
                    let btn = IconButton::new(&crate::lucide::UNPLUG)
                        .variant(IconButtonVariant::GhostMuted)
                        .control_size(rune_kit::ControlSize::Small)
                        .help("Disconnect")
                        .on_press(move |s: &mut Ui| {
                            crate::nearby::disconnect_network_mount(
                                s,
                                disc_path.clone(),
                                disc_label.clone(),
                            );
                        })
                        .build(k)
                        .press_scale(crate::view::PRESS_SCALE);
                    mount_row = mount_row.trailing(row().child(btn));
                }
            }
            remote = remote.row(
                arrow_stop(k, mount_row.build(k))
                    .help(format!("{} ({})", mount.source, mount.fstype))
                    .on_secondary_press(move |s: &mut Ui, point, _| {
                        actions::place_context(s, menu.clone(), point)
                    })
                    .key(format!("netmount-{}", mount.mountpoint.display())),
            );
        }
        for cloud in &s.cloud_remotes {
            let mounted = s.managed_mount_path(&cloud.name);
            let selected = mounted
                .as_ref()
                .is_some_and(|p| current.same_folder(&Location::local(p.clone())));
            let key = format!("cloud:{}", cloud.name);
            let busy = s.nearby.mount_busy.contains(&key);
            let open_cloud = cloud.clone();
            let mut cloud_row =
                SidebarRow::new(&cloud.name)
                    .selected(selected)
                    .on_select(move |s: &mut Ui, tx| {
                        crate::nearby::open_cloud_remote(s, open_cloud.clone());
                        tx.blur();
                    });
            if busy {
                cloud_row = with_centered_glyph(cloud_row, s, k, CLOUD, selected)
                    .height(DRIVE_ROW_HEIGHT)
                    .subtitle("Connecting…")
                    .subtitle_color(k.c.text_muted)
                    .trailing(removal_loader(
                        k,
                        "Connecting",
                        "Mounting online drive…",
                        false,
                    ));
            } else {
                cloud_row = with_glyph(cloud_row, s, k, CLOUD).height(ROW_HEIGHT);
                if let Some(mp) = mounted {
                    let disc_label = cloud.name.clone();
                    let btn = IconButton::new(&crate::lucide::UNPLUG)
                        .variant(IconButtonVariant::GhostMuted)
                        .control_size(rune_kit::ControlSize::Small)
                        .help("Disconnect")
                        .on_press(move |s: &mut Ui| {
                            crate::nearby::disconnect_network_mount(
                                s,
                                mp.clone(),
                                disc_label.clone(),
                            );
                        })
                        .build(k)
                        .press_scale(crate::view::PRESS_SCALE);
                    cloud_row = cloud_row.trailing(row().child(btn));
                }
            }
            remote = remote.row(
                arrow_stop(k, cloud_row.build(k))
                    .help(cloud.provider_label.clone())
                    .key(format!("cloud-{}", cloud.name)),
            );
        }
        for dropbox in &s.dropbox_folders {
            remote = remote.row(nav_row_selected(
                k,
                s,
                &dropbox.label,
                CLOUD,
                &Location::local(dropbox.path.clone()),
                current,
                ROW_HEIGHT,
            ));
        }
        sidebar = sidebar.child(remote.build(s, k));
    }

    col()
        .key("sidebar-host")
        .w_full()
        .h_full()
        .fill(k.c.bg_deep)
        .child(sidebar.build(k))
}

fn tailnet_section(s: &Ui, k: &Kit, current: &Location) -> Option<Section> {
    let wanted = s.services.bundled();
    if !wanted.is_on(Bundled::Tailscale)
        || !wanted.tailnet_in_sidebar
        || !s.nearby.tailscale_loaded
        || !s.offers(&Location::Network)
        || s.nearby.tailscale == TailscaleState::NotInstalled
    {
        return None;
    }
    let mut section = Section::new("Tailnet", "tailnet")
        .menu(|s, point| actions::tailnet_context(s, TailnetTarget::Section, point));
    let Some(peers) = crate::nearby::tailnet_peers(s) else {
        return Some(section.row(tailnet_off_row(s, k)));
    };
    let shown: Vec<&TailscalePeer> = peers
        .iter()
        .filter(|peer| peer.online || wanted.tailnet_offline)
        .collect();
    if shown.is_empty() {
        section = section.row(
            SidebarRow::new("No devices online")
                .height(ROW_HEIGHT)
                .build(k)
                .opacity(QUIET_ROW),
        );
    }
    for peer in shown {
        section = section.row(tailnet_row(s, k, peer, current));
    }
    Some(section)
}

fn tailnet_off_row(s: &Ui, k: &Kit) -> El {
    let standing = crate::bundled::standing(s, Bundled::Tailscale);
    let asking = s.nearby.tailscale_asking.is_some();
    let ask = match standing.fix {
        Some(crate::bundled::Fix::Ask(ask) | crate::bundled::Fix::Run(_, Some(ask))) => Some(ask),
        _ => None,
    };
    let label = ask.map_or("Tailscale Settings", crate::bundled::ask_label);
    let mut row = with_centered_glyph(SidebarRow::new(label), s, k, CONNECT, false)
        .height(DRIVE_ROW_HEIGHT)
        .subtitle(standing.note)
        .subtitle_color(k.c.text_muted)
        .on_select(move |s: &mut Ui, tx| {
            match ask {
                Some(ask) => crate::bundled::ask(s, ask),
                None => crate::settings::open_plugin(s, Bundled::Tailscale),
            }
            tx.blur();
        });
    if asking {
        row = row.trailing(removal_loader(
            k,
            "Asking Tailscale",
            "Asking Tailscale…",
            false,
        ));
    }
    arrow_stop(k, row.build(k))
        .key("tailnet-off")
        .on_secondary_press(|s: &mut Ui, point, _| {
            actions::tailnet_context(s, TailnetTarget::Section, point)
        })
}

fn tailnet_row(s: &Ui, k: &Kit, peer: &TailscalePeer, current: &Location) -> El {
    let place = crate::nearby::device_place(s, peer);
    let selected = place.as_ref().is_some_and(|at| match (at, current) {
        (Location::Remote { uri: root, .. }, Location::Remote { uri, .. }) => {
            tally_core::mounts::root_covers(root, uri)
        }
        _ => false,
    });
    let glyph = if peer.is_mobile { PHONE } else { COMPUTER };
    let open = peer.clone();
    let id = peer.id.clone();
    let mut row = with_glyph(SidebarRow::new(&peer.label), s, k, glyph)
        .height(ROW_HEIGHT)
        .selected(selected)
        .on_select(move |s: &mut Ui, tx| {
            crate::nearby::open_device(s, &open);
            tx.blur();
        })
        .build(k)
        .help(if peer.online {
            format!("{}\n{}", peer.host, peer.address())
        } else {
            format!("{}\nOffline", peer.host)
        })
        .on_secondary_press(move |s: &mut Ui, point, _| {
            actions::tailnet_context(s, TailnetTarget::Device(id.clone()), point)
        });
    if !peer.online {
        row = row.opacity(QUIET_ROW);
    }
    if peer.can_taildrop {
        row = crate::nearby::device_drop(
            s,
            k,
            row,
            &peer.id,
            crate::nearby::DeviceSendTarget::Tailscale(peer.clone()),
        );
    }
    arrow_stop(k, crate::browser::no_autoscroll(row)).key(format!("tailnet-{}", peer.id))
}

fn place_icon(label: &str) -> Glyph {
    use crate::lucide;
    match label {
        "Desktop" => Glyph(&["user-desktop-symbolic"], &lucide::MONITOR),
        "Documents" => Glyph(&["folder-documents-symbolic"], &lucide::FILE_TEXT),
        "Downloads" => Glyph(&["folder-download-symbolic"], &lucide::DOWNLOAD),
        "Music" => Glyph(&["folder-music-symbolic"], &lucide::MUSIC),
        "Pictures" => Glyph(&["folder-pictures-symbolic"], &lucide::IMAGE),
        "Videos" => Glyph(&["folder-videos-symbolic"], &lucide::VIDEO),
        "Projects" => Glyph(&["folder-projects-symbolic"], &lucide::FOLDER_TREE),
        "Public" => Glyph(&["folder-publicshare-symbolic"], &lucide::USERS),
        "Templates" => Glyph(&["folder-templates-symbolic"], &lucide::FOLDER),
        _ => PINNED,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DriveCondition {
    WaitingToEject,
    WaitingToUnmount,
    WaitingToDisconnect,
    Ejecting,
    Unmounting,
    Disconnecting,
    Unlocking,
    Mounting,
    BusyTransfer,
    Normal,
}

pub(crate) fn drive_has_active_job(s: &Ui, drive: &Drive) -> bool {
    if let Some(root) = drive.root_uri() {
        return remote_has_active_job(s, root);
    }
    let Some(mount) = &drive.mountpoint else {
        return false;
    };
    s.services.volume_in_use(mount)
        || s.jobs
            .iter()
            .any(|job| job.running && job.progress.current.starts_with(mount))
}

pub(crate) fn remote_has_active_job(s: &Ui, uri: &str) -> bool {
    s.services.volume_in_use(Path::new(uri))
        || s.jobs.iter().any(|job| {
            job.running
                && job
                    .progress
                    .current
                    .to_str()
                    .is_some_and(|current| tally_core::mounts::root_covers(uri, current))
        })
}

fn drive_condition(
    drive: &Drive,
    waiting: bool,
    working: bool,
    active_transfer: bool,
) -> DriveCondition {
    if waiting {
        if drive.root_uri().is_some() {
            DriveCondition::WaitingToDisconnect
        } else if drive.can_eject() {
            DriveCondition::WaitingToEject
        } else {
            DriveCondition::WaitingToUnmount
        }
    } else if working {
        if drive.root_uri().is_some() {
            DriveCondition::Disconnecting
        } else if drive.mounted() {
            if drive.can_eject() {
                DriveCondition::Ejecting
            } else {
                DriveCondition::Unmounting
            }
        } else if drive.locked() {
            DriveCondition::Unlocking
        } else {
            DriveCondition::Mounting
        }
    } else if active_transfer {
        DriveCondition::BusyTransfer
    } else {
        DriveCondition::Normal
    }
}

fn drive_subtitle_base(drive: &Drive) -> String {
    match (drive.mounted(), drive.free) {
        (true, Some(free)) => format!("{} free", tally_core::entry::format_size(free)),
        (true, None) if drive.root_uri().is_some() => drive.subtitle(),
        (true, None) => drive.fstype.clone(),
        (false, _) if drive.locked() => "Locked".into(),
        (false, _) => "Not mounted".into(),
    }
}

fn drive_subtitle_display(drive: &Drive, condition: DriveCondition) -> (String, Option<bool>) {
    match condition {
        DriveCondition::WaitingToEject => ("Waiting to eject…".into(), Some(true)),
        DriveCondition::WaitingToUnmount => ("Waiting to unmount…".into(), Some(true)),
        DriveCondition::WaitingToDisconnect => ("Waiting to disconnect…".into(), Some(true)),
        DriveCondition::Ejecting => ("Ejecting…".into(), Some(false)),
        DriveCondition::Unmounting => ("Unmounting…".into(), Some(false)),
        DriveCondition::Disconnecting => ("Disconnecting…".into(), Some(false)),
        DriveCondition::Unlocking => ("Unlocking…".into(), Some(false)),
        DriveCondition::Mounting => ("Mounting…".into(), Some(false)),
        DriveCondition::BusyTransfer => {
            let base = drive_subtitle_base(drive);
            let label = if base.is_empty() {
                "Busy".into()
            } else {
                format!("{base} · Busy")
            };
            (label, Some(true))
        }
        DriveCondition::Normal => (drive_subtitle_base(drive), None),
    }
}

fn drive_tooltip(drive: &Drive, condition: DriveCondition) -> String {
    let mut lines = vec![drive.subtitle()];
    if drive.root_uri().is_some() {
        lines.insert(0, drive.name.clone());
    }
    if let Some(mountpoint) = &drive.mountpoint {
        lines.push(format!(
            "Mounted at {}",
            crate::diagnostics::shown_path(mountpoint)
        ));
    }
    if let (Some(used), Some(free)) = (drive.used, drive.free) {
        lines.push(format!(
            "{} used, {} free",
            tally_core::entry::format_size(used),
            tally_core::entry::format_size(free)
        ));
    }
    if drive.read_only && drive.mounted() {
        lines.push("Read-only volume.".into());
    }
    let status_line = match condition {
        DriveCondition::WaitingToEject => {
            Some("Waiting to eject — queued until active file operations finish.")
        }
        DriveCondition::WaitingToUnmount => {
            Some("Waiting to unmount — queued until active file operations finish.")
        }
        DriveCondition::WaitingToDisconnect => {
            Some("Waiting to disconnect — queued until active operations finish.")
        }
        DriveCondition::Ejecting => Some("Ejecting drive — do not unplug until finished."),
        DriveCondition::Unmounting => Some("Unmounting volume…"),
        DriveCondition::Disconnecting => Some("Disconnecting device…"),
        DriveCondition::Unlocking => Some("Unlocking encrypted volume…"),
        DriveCondition::Mounting => Some("Mounting volume…"),
        DriveCondition::BusyTransfer => Some(
            "Busy — active file operation on this drive. Ejecting will wait until it finishes.",
        ),
        DriveCondition::Normal => {
            if drive.protected {
                Some("System volume — cannot be ejected.")
            } else if drive.mounted() && drive.can_eject() {
                Some("Ready to eject.")
            } else if drive.mounted() && drive.can_disconnect() {
                Some("Ready to disconnect.")
            } else if drive.mounted() && drive.can_unmount() {
                Some("Mounted — right-click to unmount.")
            } else if drive.locked() {
                Some("Encrypted — click to unlock.")
            } else if !drive.mounted() {
                Some("Not mounted — click to mount.")
            } else {
                None
            }
        }
    };
    if let Some(line) = status_line {
        lines.push(line.into());
    }
    lines.join("\n")
}

fn remote_tooltip(uri: &str, waiting: bool, working: bool, active_transfer: bool) -> String {
    let mut lines = vec![crate::diagnostics::sanitize_text(uri)];
    if waiting {
        lines.push("Waiting to disconnect — queued until active operations finish.".into());
    } else if working {
        lines.push("Disconnecting…".into());
    } else if active_transfer {
        lines.push(
            "Busy — active file operation. Disconnecting will wait until it finishes.".into(),
        );
    }
    lines.join("\n")
}

fn removal_loader(k: &Kit, label: &str, help: &str, warning: bool) -> El {
    let color = if warning {
        k.c.warning.icon
    } else {
        k.c.icon_muted
    };
    el().size(STATUS_SLOT_SIZE, STATUS_SLOT_SIZE)
        .center()
        .role("status")
        .label(label)
        .help(help)
        .child(Loader::new().size(STATUS_LOADER_SIZE).color(color).build(k))
}

fn remote_trailing(
    k: &Kit,
    s: &Ui,
    uri: &str,
    waiting: bool,
    working: bool,
    active_transfer: bool,
) -> El {
    if waiting {
        return removal_loader(
            k,
            "Waiting to disconnect",
            "Waiting to disconnect — queued until active operations finish",
            true,
        );
    }
    if working {
        return removal_loader(k, "Disconnecting", "Disconnecting…", false);
    }
    disconnect_button(k, s, uri, active_transfer)
}

fn nav_row_selected(
    k: &Kit,
    s: &Ui,
    label: impl Into<String>,
    icon: Glyph,
    location: &Location,
    current: &Location,
    height: f32,
) -> El {
    let selected = current.same_folder(location);
    let target = if matches!(location, Location::Trash) {
        DropTarget::Trash
    } else {
        location
            .native_path()
            .filter(|p| IS_FOLDER.get(p) == Some(true) && WRITABLE.get(p) == Some(true))
            .map_or(DropTarget::None, |p| DropTarget::Folder(p.to_path_buf()))
    };
    let label: String = label.into();
    let key = format!("place-{label}");
    let location = location.clone();
    let menu = location.clone();
    let row = with_glyph(SidebarRow::new(label), s, k, icon)
        .height(height)
        .selected(selected)
        .on_select(move |s: &mut Ui, tx| {
            s.navigate(location.clone());
            tx.blur();
        })
        .build(k)
        .on_secondary_press(move |s: &mut Ui, point, _| {
            actions::place_context(s, menu.clone(), point)
        });
    drop_target(k, s, row, target).key(key)
}

enum DropTarget {
    None,
    Trash,
    Folder(std::path::PathBuf),
    ReadOnly,
}

fn arrow_stop(k: &Kit, row: El) -> El {
    k.focus_ring(row.no_focus_follows(), RING_WIDTH, -RING_WIDTH)
}

fn drop_target(k: &Kit, s: &Ui, row: El, target: DropTarget) -> El {
    let row = arrow_stop(k, crate::browser::no_autoscroll(row));
    match &target {
        DropTarget::None => row,
        DropTarget::Trash => {
            let row = row
                .on_drop_hover(|s: &mut Ui, over, _| s.trash_hovered = over)
                .on_drop_files(|s: &mut Ui, files, _| {
                    s.trash_hovered = false;
                    actions::drop_to_trash(s, files);
                })
                .drop_feedback(|_: &Ui, _| DropFeedback::move_files().accepts(actions::DROPS));
            if s.trash_hovered {
                row.fill(crate::shade::drop_target(k)).radius(k.radius.md)
            } else {
                row
            }
        }
        DropTarget::Folder(path) => folder_drop(k, s, row, path.clone(), DropSite::Sidebar),
        DropTarget::ReadOnly => row
            .on_drop_rejected(|s: &mut Ui, _, _| actions::toast(s, "The drive is read-only", None))
            .drop_feedback(|_: &Ui, _| DropFeedback::none()),
    }
}

pub(crate) fn folder_drop(k: &Kit, s: &Ui, target: El, path: PathBuf, site: DropSite) -> El {
    let spring = SpringTarget::Folder(path.clone(), site);
    let hot = s.spring.as_ref().is_some_and(|(t, _)| *t == spring);
    let accept = path.clone();
    let feedback = path.clone();
    let rejected = path.clone();
    let target = target
        .accepts_drag(move |s: &Ui, paths| actions::drop_allowed(s, &accept, paths))
        .on_drop_files(move |s: &mut Ui, files, tx| actions::drop_into(s, path.clone(), files, tx))
        .on_drop_hover(move |s: &mut Ui, over, tx| {
            actions::spring_hover(s, spring.clone(), over, tx)
        })
        .on_drop_rejected(move |s: &mut Ui, paths, _| {
            actions::refuse_drop(s, Some(&rejected), paths)
        })
        .drop_feedback(move |s: &Ui, info| actions::drop_feedback(s, &feedback, info));
    if hot {
        target
            .fill(crate::shade::drop_target(k))
            .radius(k.radius.md)
    } else {
        target
    }
}

fn eject_button(s: &Ui) -> IconButton {
    match crate::browser::theme_image(s, EJECT_NAMES, ICON_SIZE) {
        Some(image) => IconButton::from_el_with(move |ink| {
            rune::el()
                .size(ICON_SIZE, ICON_SIZE)
                .pixels_fit(image.pixels(), rune::SurfaceFit::Fit)
                .pixels_tint(ink)
        }),
        None => IconButton::new(&crate::lucide::EJECT),
    }
}

fn drive_row(k: &Kit, s: &Ui, drive: &Drive, current: &Location) -> El {
    let selected = match drive.root_uri() {
        Some(root) => match current {
            Location::Remote { uri, .. } => tally_core::mounts::root_covers(root, uri),
            _ => false,
        },
        None => drive
            .mountpoint
            .as_ref()
            .is_some_and(|p| current.native_path().is_some_and(|c| c == p)),
    };
    let mounted = drive.mounted();
    let waiting = match drive.root_uri() {
        Some(root) => s.services.removal_waiting(Path::new(root)),
        None => s.services.removal_waiting(&drive.device),
    };
    let working = match drive.root_uri() {
        Some(root) => s.remote_busy.contains(root),
        None => s.drive_busy.contains(&drive.device),
    };
    let active_transfer = drive_has_active_job(s, drive);
    let condition = drive_condition(drive, waiting, working, active_transfer);
    let tip = drive_tooltip(drive, condition);
    let (subtitle, subtitle_tone) = drive_subtitle_display(drive, condition);
    let icon = if drive.locked() {
        LOCKED
    } else if drive.can_eject() {
        REMOVABLE
    } else {
        DRIVE
    };
    let open = drive.clone();
    let menu = drive.clone();
    let mut sidebar_row = SidebarRow::new(drive.name.clone())
        .subtitle(subtitle)
        .height(DRIVE_ROW_HEIGHT)
        .selected(selected)
        .on_select(move |s: &mut Ui, tx| {
            open_drive(s, open.clone());
            tx.blur();
        });
    if let Some(warning) = subtitle_tone {
        sidebar_row = sidebar_row.subtitle_color(if warning {
            k.c.warning.fg
        } else {
            k.c.text_muted
        });
    }
    sidebar_row = with_centered_glyph(sidebar_row, s, k, icon, selected);
    if let Some(root) = drive.root_uri() {
        if waiting || working || drive.can_disconnect() {
            sidebar_row = sidebar_row.trailing(row().child(remote_trailing(
                k,
                s,
                root,
                waiting,
                working,
                active_transfer,
            )));
        }
    } else if waiting {
        let (label, help) = if drive.can_eject() {
            (
                "Waiting to eject",
                "Waiting to eject — queued until active file operations finish",
            )
        } else {
            (
                "Waiting to unmount",
                "Waiting to unmount — queued until active file operations finish",
            )
        };
        sidebar_row = sidebar_row.trailing(row().child(removal_loader(k, label, help, true)));
    } else if working && mounted {
        let (label, help) = if drive.can_eject() {
            ("Ejecting drive", "Ejecting drive…")
        } else {
            ("Unmounting volume", "Unmounting volume…")
        };
        sidebar_row = sidebar_row.trailing(row().child(removal_loader(k, label, help, false)));
    } else if drive.can_eject() && mounted {
        let target = drive.clone();
        sidebar_row = sidebar_row.trailing(
            row().child(
                eject_button(s)
                    .variant(IconButtonVariant::GhostMuted)
                    .label(if active_transfer {
                        "Queue eject"
                    } else {
                        "Eject drive"
                    })
                    .help(if active_transfer {
                        "Eject when active operations finish"
                    } else {
                        "Eject drive"
                    })
                    .on_press(move |s: &mut Ui| actions::request_eject(s, target.clone()))
                    .build(k),
            ),
        );
    }
    let built = sidebar_row
        .build(k)
        .help(tip)
        .on_secondary_press(move |s: &mut Ui, point, _| {
            actions::drive_context(s, menu.clone(), point)
        });
    let target = match drive.mountpoint.as_ref() {
        Some(path) if !drive.read_only && drive.writable => DropTarget::Folder(path.clone()),
        Some(_) if drive.read_only => DropTarget::ReadOnly,
        _ => DropTarget::None,
    };
    drop_target(k, s, built, target)
}

fn disconnect_button(k: &Kit, s: &Ui, uri: &str, active_transfer: bool) -> El {
    let target = uri.to_owned();
    eject_button(s)
        .variant(IconButtonVariant::GhostMuted)
        .label(if active_transfer {
            "Queue disconnect"
        } else {
            "Disconnect"
        })
        .help(if active_transfer {
            "Disconnect when active operations finish"
        } else {
            "Disconnect"
        })
        .on_press(move |s: &mut Ui| disconnect(s, target.clone()))
        .build(k)
}

pub fn disconnect(s: &mut Ui, uri: String) {
    if !s.remote_busy.insert(uri.clone()) {
        return;
    }
    if let Err(error) = s
        .services
        .submit_removal(s.id, crate::services::Removal::Disconnect(uri.clone()))
    {
        s.remote_busy.remove(&uri);
        actions::error_for_remote(s, "Could not disconnect", &uri, error, "Disconnect");
    }
}

pub fn open_drive(s: &mut Ui, drive: Drive) {
    if let Some(root) = drive.root_uri().map(str::to_owned) {
        s.navigate(Location::Remote {
            uri: root,
            label: drive.name.clone(),
        });
        return;
    }
    if drive.locked() {
        s.dialog = Some(Dialog::Unlock {
            drive,
            edit: rune::TextEdit::new(""),
            error: None,
        });
        return;
    }
    if let Some(mountpoint) = drive.mountpoint.clone() {
        s.navigate(Location::local(mountpoint));
        return;
    }
    actions::mount_drive_async(s, drive);
}
