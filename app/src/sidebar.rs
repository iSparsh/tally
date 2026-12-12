use rune::{Cx, DropFeedback, El, Icon, col, row};
use rune_kit::shell::{Sidebar, SidebarRow, SidebarSection};
use rune_kit::{FileNode, Tree, TreeItem};
use rune_kit::{IconButton, IconButtonVariant, Kit};

use tally_core::location::Location;
use tally_core::mounts::Drive;

use crate::actions;
use crate::state::{Dialog, DropSite, SpringTarget, Ui};

const ROW_HEIGHT: f32 = 32.0;
const DRIVE_ROW_HEIGHT: f32 = 44.0;
const ICON_SIZE: f32 = 16.0;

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
const PINNED: Glyph = Glyph(&["folder-symbolic"], &crate::lucide::FOLDER);
const NETWORK: Glyph = Glyph(&["network-workgroup-symbolic"], &crate::lucide::GLOBE);
const REMOTE: Glyph = Glyph(
    &["folder-remote-symbolic", "network-server-symbolic"],
    &crate::lucide::SERVER,
);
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

fn section(s: &Ui, title: &str, key: &'static str) -> SidebarSection {
    SidebarSection::new(title)
        .key(key)
        .collapsed(s.collapsed_sections.contains(key))
        .on_toggle(move |s: &mut Ui, _| {
            if !s.collapsed_sections.remove(key) {
                s.collapsed_sections.insert(key);
            }
        })
}

fn spring_section(s: &Ui, key: &'static str, section: SidebarSection, k: &Kit) -> El {
    let el = section.build(k);
    if !s.collapsed_sections.contains(key) {
        return el;
    }
    el.on_drop_hover_within(move |s: &mut Ui, over, tx| {
        actions::spring_hover(s, SpringTarget::Section(key), over, tx)
    })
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

    let mut places = section(s, "Places", "places");
    let current = &s.pane().location;
    let home = Location::home();
    if config.appearance.show_recent {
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
    for (label, path) in s.user_dirs.places().into_iter().skip(1) {
        places = places.row(nav_row_selected(
            k,
            s,
            &label,
            place_icon(&label),
            &Location::local(path),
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
    places = places.row(nav_row_selected(
        k,
        s,
        "Trash",
        TRASH,
        &Location::Trash,
        current,
        ROW_HEIGHT,
    ));
    sidebar = sidebar.child(spring_section(s, "places", places, k));

    if config.appearance.sidebar_tree
        && let Some(_tree) = &s.folder_tree
    {
        let tree_el = Tree::new(
            |s: &Ui| s.folder_tree.as_ref().expect("tree"),
            |s: &mut Ui| s.folder_tree.as_mut().expect("tree"),
            |n: &FileNode<()>| n.label(),
        )
        .row(TreeItem::file)
        .on_select(|s: &mut Ui, id, tx| {
            s.navigate(Location::local(std::path::PathBuf::from(id)));
            tx.blur();
        })
        .build(s, k)
        .h(280.0)
        .w_full();
        let section = section(s, "Folders", "folders").row(tree_el);
        sidebar = sidebar.child(spring_section(s, "folders", section, k));
    }

    if !s.bookmarks.is_empty() {
        let mut pins = section(s, "Pinned", "pins");
        for bookmark in &s.bookmarks {
            let location = tally_core::xdg::location_for_bookmark(bookmark);
            pins = pins.row(nav_row_selected(
                k,
                s,
                &bookmark.label,
                PINNED,
                &location,
                current,
                ROW_HEIGHT,
            ));
        }
        sidebar = sidebar.child(spring_section(s, "pins", pins, k));
    }

    let listed: Vec<&Drive> = s
        .drives
        .iter()
        .filter(|d| d.mountpoint.as_deref() != Some(std::path::Path::new("/")))
        .collect();
    if config.appearance.show_drives && !listed.is_empty() {
        let mut drives = section(s, "Drives", "drives");
        for drive in listed {
            drives = drives.row(drive_row(k, s, drive, current));
        }
        sidebar = sidebar.child(spring_section(s, "drives", drives, k));
    }

    if config.appearance.show_network {
        let mut remote = section(s, "Remote", "remote");
        remote = remote.row(nav_row_selected(
            k,
            s,
            "Network",
            NETWORK,
            &Location::Remote {
                uri: "network:///".into(),
                label: "Network".into(),
            },
            current,
            ROW_HEIGHT,
        ));
        for (name, uri) in &s.remote_mounts {
            let location = Location::Remote {
                uri: uri.clone(),
                label: name.clone(),
            };
            let button = disconnect_button(k, s, uri);
            let menu = location.clone();
            remote = remote.row(
                with_glyph(SidebarRow::new(name), s, k, REMOTE)
                    .height(ROW_HEIGHT)
                    .selected(current.same_folder(&location))
                    .trailing(row().child(button))
                    .on_select(move |s: &mut Ui, tx| {
                        s.navigate(location.clone());
                        tx.blur();
                    })
                    .build(k)
                    .on_secondary_press(move |s: &mut Ui, point, _| {
                        actions::place_context(s, menu.clone(), point)
                    })
                    .key(format!("mount-{uri}")),
            );
        }
        sidebar = sidebar.child(spring_section(s, "remote", remote, k));
    }

    if let Some(indicator) = crate::operations_ui::sidebar_indicator(s, k) {
        sidebar = sidebar.footer(indicator);
    }

    col()
        .key("sidebar-host")
        .w_full()
        .h_full()
        .fill(k.c.bg_deep)
        .child(sidebar.build(k))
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
        "Public" => Glyph(&["folder-publicshare-symbolic"], &lucide::USERS),
        "Templates" => Glyph(&["folder-templates-symbolic"], &lucide::FOLDER),
        _ => PINNED,
    }
}

fn drive_subtitle(drive: &Drive) -> String {
    match (drive.mounted(), drive.free) {
        (true, Some(free)) => format!("{} free", tally_core::entry::format_size(free)),
        (true, None) if drive.root_uri().is_some() => drive.subtitle(),
        (true, None) => drive.fstype.clone(),
        (false, _) if drive.locked() => "Locked".into(),
        (false, _) => "Not mounted".into(),
    }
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
            .filter(|p| tally_core::mounts::writable(p) && p.is_dir())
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
}

fn drop_target(k: &Kit, s: &Ui, row: El, target: DropTarget) -> El {
    match &target {
        DropTarget::None => row,
        DropTarget::Trash => {
            let row = row
                .on_drop_hover(|s: &mut Ui, over, _| s.trash_hovered = over)
                .on_drop_files(|s: &mut Ui, files, _| {
                    s.trash_hovered = false;
                    actions::drop_to_trash(s, files);
                })
                .drop_feedback(|_: &Ui, _| DropFeedback::new(Some(rune::DragOperation::Move)));
            if s.trash_hovered {
                row.fill(crate::shade::drop_target(k)).radius(k.radius.md)
            } else {
                row
            }
        }
        DropTarget::Folder(path) => {
            let spring = SpringTarget::Folder(path.clone(), DropSite::Sidebar);
            let hot = s.spring.as_ref().is_some_and(|(t, _)| *t == spring);
            let hover = spring;
            let path = path.clone();
            let refuse = path.clone();
            let feedback = path.clone();
            let row = row
                .accepts_drag(move |_: &Ui, paths| {
                    !paths
                        .iter()
                        .any(|p| *p == refuse || p.parent() == Some(refuse.as_path()))
                })
                .on_drop_files(move |s: &mut Ui, files, tx| {
                    actions::drop_into(s, path.clone(), files, tx.drag_mods())
                })
                .on_drop_hover(move |s: &mut Ui, over, tx| {
                    actions::spring_hover(s, hover.clone(), over, tx)
                })
                .drop_feedback(move |s: &Ui, info| actions::drop_feedback(s, &feedback, info));
            if hot {
                row.fill(crate::shade::drop_target(k)).radius(k.radius.md)
            } else {
                row
            }
        }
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
    let tip = {
        let mut lines = vec![drive.subtitle()];
        if drive.root_uri().is_some() {
            lines.insert(0, drive.name.clone());
        }
        if let Some(mountpoint) = &drive.mountpoint {
            lines.push(format!("Mounted at {}", mountpoint.display()));
        }
        if let (Some(used), Some(free)) = (drive.used, drive.free) {
            lines.push(format!(
                "{} used, {} free",
                tally_core::entry::format_size(used),
                tally_core::entry::format_size(free)
            ));
        }
        lines.join("\n")
    };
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
        .subtitle(drive_subtitle(drive))
        .height(DRIVE_ROW_HEIGHT)
        .selected(selected)
        .on_select(move |s: &mut Ui, tx| {
            open_drive(s, open.clone());
            tx.blur();
        });
    sidebar_row = with_centered_glyph(sidebar_row, s, k, icon, selected);
    if let Some(root) = drive.root_uri() {
        if drive.can_disconnect() {
            sidebar_row = sidebar_row.trailing(row().child(disconnect_button(k, s, root)));
        }
    } else if drive.can_eject() && mounted {
        let target = drive.clone();
        let working = s.drive_busy.contains(&drive.device);
        sidebar_row = sidebar_row.trailing(
            row().child(
                eject_button(s)
                    .variant(IconButtonVariant::GhostMuted)
                    .help(if working {
                        "Ejecting…"
                    } else {
                        "Eject drive"
                    })
                    .on_press(move |s: &mut Ui| actions::request_eject(s, target.clone()))
                    .build(k)
                    .disabled(working),
            ),
        );
    }
    let built = sidebar_row
        .build(k)
        .help(tip)
        .on_secondary_press(move |s: &mut Ui, point, _| {
            actions::drive_context(s, menu.clone(), point)
        });
    let target = drive
        .mountpoint
        .as_ref()
        .filter(|_| !drive.read_only && drive.writable)
        .map_or(DropTarget::None, |p| DropTarget::Folder(p.clone()));
    drop_target(k, s, built, target)
}

fn disconnect_button(k: &Kit, s: &Ui, uri: &str) -> El {
    let working = s.remote_busy.contains(uri);
    let target = uri.to_owned();
    eject_button(s)
        .variant(IconButtonVariant::GhostMuted)
        .help(if working {
            "Disconnecting…"
        } else {
            "Disconnect"
        })
        .on_press(move |s: &mut Ui| disconnect(s, target.clone()))
        .build(k)
        .disabled(working)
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
        actions::toast(s, "Could not disconnect", Some(error));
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
