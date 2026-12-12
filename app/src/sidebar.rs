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
const TRASH_KEY: &str = "trash";
const ICON_SIZE: f32 = 16.0;

#[derive(Clone, Copy)]
struct Glyph(&'static [&'static str], &'static Icon);

const RECENT: Glyph = Glyph(
    &["document-open-recent-symbolic"],
    &rune_theme_opencode::icons::OUTLINE_ROTATE_CLOCKWISE,
);
const HOME: Glyph = Glyph(&["user-home-symbolic"], &rune_theme_opencode::icons::FOLDER);
const ROOT: Glyph = Glyph(
    &["drive-harddisk-system-symbolic", "drive-harddisk-symbolic"],
    &rune_theme_opencode::icons::CUBE,
);
const DRIVE: Glyph = Glyph(
    &["drive-harddisk-symbolic"],
    &rune_theme_opencode::icons::CUBE,
);
const REMOVABLE: Glyph = Glyph(
    &["drive-removable-media-symbolic", "drive-harddisk-symbolic"],
    &rune_theme_opencode::icons::CUBE,
);
const LOCKED: Glyph = Glyph(&["channel-secure-symbolic"], &LOCK);
const TRASH: Glyph = Glyph(
    &["user-trash-symbolic"],
    &rune_theme_opencode::icons::OUTLINE_TRASH,
);
const PINNED: Glyph = Glyph(&["folder-symbolic"], &rune_theme_opencode::icons::FOLDER);
const NETWORK: Glyph = Glyph(
    &["network-workgroup-symbolic"],
    &rune_theme_opencode::icons::GLOBE,
);
const REMOTE: Glyph = Glyph(
    &["folder-remote-symbolic", "network-server-symbolic"],
    &rune_theme_opencode::icons::SERVER,
);
const EJECT_NAMES: &[&str] = &["media-eject-symbolic"];

fn with_glyph(row: SidebarRow, s: &Ui, k: &Kit, glyph: Glyph) -> SidebarRow {
    match crate::browser::theme_image(s, glyph.0, ICON_SIZE) {
        Some(image) => row.avatar(
            rune::el()
                .size(ICON_SIZE, ICON_SIZE)
                .pixels_fit(image.pixels(), rune::SurfaceFit::Fit)
                .pixels_tint(k.c.icon_muted),
        ),
        None => row.icon(glyph.1),
    }
}

static LOCK: Icon = Icon {
    name: "lock",
    view: 16.0,
    body: r#"<rect x="3.5" y="7" width="9" height="6.5" rx="1" stroke="currentColor"/><path d="M5.5 7V5.5C5.5 4.11929 6.61929 3 8 3C9.38071 3 10.5 4.11929 10.5 5.5V7" stroke-linecap="round" stroke="currentColor"/>"#,
};

static EJECT: Icon = Icon {
    name: "eject",
    view: 16.0,
    body: r#"<path d="M8 3L12.5 9H3.5L8 3Z" stroke-linejoin="round" stroke="currentColor"/><path d="M4 12.5H12" stroke-linecap="round" stroke="currentColor"/>"#,
};

pub fn view(s: &Ui, cx: &mut Cx<Ui>) -> El {
    let k = crate::view::kit_for(s, cx);
    let config = s.services.config();
    let mut sidebar = Sidebar::new()
        .label("Places")
        .inset(6.0)
        .header_gap(8.0)
        .header_padding(4.0, 6.0)
        .row_gap(1.0);

    let mut places = SidebarSection::new("Places").key("places");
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
    sidebar = sidebar.section(places);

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
        let section = SidebarSection::new("Folders").key("folders").row(tree_el);
        sidebar = sidebar.section(section);
    }

    if !s.bookmarks.is_empty() {
        let mut pins = SidebarSection::new("Pinned").key("pins");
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
        sidebar = sidebar.section(pins);
    }

    let listed: Vec<&Drive> = s
        .drives
        .iter()
        .filter(|d| d.mountpoint.as_deref() != Some(std::path::Path::new("/")))
        .collect();
    if config.appearance.show_drives && !listed.is_empty() {
        let mut drives = SidebarSection::new("Drives").key("drives");
        for drive in listed {
            drives = drives.row(drive_row(k, s, drive, current));
        }
        sidebar = sidebar.section(drives);
    }

    if config.appearance.show_network {
        let mut remote = SidebarSection::new("Remote").key("remote");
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
            remote = remote.row(nav_row_selected(
                k, s, name, REMOTE, &location, current, ROW_HEIGHT,
            ));
        }
        sidebar = sidebar.section(remote);
    }

    col()
        .key("sidebar-host")
        .w_full()
        .h_full()
        .fill(k.c.bg_deep)
        .child(sidebar.build(k))
}

fn place_icon(label: &str) -> Glyph {
    use rune_theme_opencode::icons;
    match label {
        "Desktop" => Glyph(&["user-desktop-symbolic"], &icons::MONITOR),
        "Documents" => Glyph(&["folder-documents-symbolic"], &icons::FILE_DOCUMENT),
        "Downloads" => Glyph(&["folder-download-symbolic"], &icons::DOWNLOAD),
        "Music" => Glyph(&["folder-music-symbolic"], &icons::OUTLINE_AUDIO),
        "Pictures" => Glyph(&["folder-pictures-symbolic"], &icons::OUTLINE_PHOTO),
        "Videos" => Glyph(&["folder-videos-symbolic"], &icons::OUTLINE_VIDEO),
        "Public" => Glyph(&["folder-publicshare-symbolic"], &icons::SHARE),
        "Templates" => Glyph(&["folder-templates-symbolic"], &icons::FOLDER),
        _ => PINNED,
    }
}

fn drive_subtitle(drive: &Drive) -> String {
    match (drive.mountpoint.is_some(), drive.free) {
        (true, Some(free)) => format!("{} free", tally_core::entry::format_size(free)),
        (true, None) => drive.fstype.clone(),
        (false, _) if drive.luks => "Locked".into(),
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
    let row = with_glyph(SidebarRow::new(label), s, k, icon)
        .height(height)
        .selected(selected)
        .on_select(move |s: &mut Ui, tx| {
            s.navigate(location.clone());
            tx.blur();
        })
        .build(k);
    drop_target(k, s, row, target).key(key)
}

enum DropTarget {
    None,
    Trash,
    Folder(std::path::PathBuf),
}

fn drop_target(k: &Kit, s: &Ui, row: El, target: DropTarget) -> El {
    let spring = match &target {
        DropTarget::None => return row,
        DropTarget::Trash => SpringTarget::Section(TRASH_KEY.into()),
        DropTarget::Folder(path) => SpringTarget::Folder(path.clone(), DropSite::Sidebar),
    };
    let hot = s.spring.as_ref().is_some_and(|(t, _)| *t == spring);
    let hover = spring.clone();
    let feedback = match &target {
        DropTarget::Folder(path) => Some(path.clone()),
        _ => None,
    };
    let row = match &target {
        DropTarget::Folder(path) => {
            let path = path.clone();
            let refuse = path.clone();
            row.accepts_drag(move |_: &Ui, paths| {
                !paths
                    .iter()
                    .any(|p| *p == refuse || p.parent() == Some(refuse.as_path()))
            })
            .on_drop_files(move |s: &mut Ui, files, tx| {
                actions::drop_into(s, path.clone(), files, tx.drag_mods())
            })
        }
        _ => row.on_drop_files(|s: &mut Ui, files, _| actions::drop_to_trash(s, files)),
    };
    let row = row
        .on_drop_hover(move |s: &mut Ui, over, tx| {
            actions::spring_hover(s, hover.clone(), over, tx)
        })
        .drop_feedback(move |s: &Ui, info| match &feedback {
            Some(dest) => actions::drop_feedback(s, dest, info),
            None => DropFeedback::new(Some(rune::DragOperation::Move)),
        });
    if hot {
        row.fill(crate::shade::drop_target(k)).radius(k.radius.md)
    } else {
        row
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
        None => IconButton::new(&EJECT),
    }
}

fn drive_row(k: &Kit, s: &Ui, drive: &Drive, current: &Location) -> El {
    let selected = drive
        .mountpoint
        .as_ref()
        .is_some_and(|p| current.native_path().is_some_and(|c| c == p));
    let mounted = drive.mountpoint.is_some();
    let tip = {
        let mut lines = vec![drive.subtitle()];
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
    let icon = if drive.luks && !mounted {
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
    sidebar_row = with_glyph(sidebar_row, s, k, icon);
    if drive.can_eject() && mounted {
        let target = drive.clone();
        sidebar_row = sidebar_row.trailing(
            row().child(
                eject_button(s)
                    .variant(IconButtonVariant::GhostMuted)
                    .help("Eject drive")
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
    let target = drive
        .mountpoint
        .as_ref()
        .filter(|p| !drive.read_only && tally_core::mounts::writable(p))
        .map_or(DropTarget::None, |p| DropTarget::Folder(p.clone()));
    drop_target(k, s, built, target)
}

pub fn open_drive(s: &mut Ui, drive: Drive) {
    if drive.luks && drive.mountpoint.is_none() {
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
