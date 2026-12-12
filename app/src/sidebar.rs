use rune::{Cx, DropFeedback, El, Icon, ScrollSpec, col, row, text};
use rune_kit::shell::{Sidebar, SidebarRow, SidebarSection};
use rune_kit::{FileNode, Tree, TreeItem};
use rune_kit::{IconButton, IconButtonVariant, Kit, ProgressCircle};

use tally_core::location::Location;
use tally_core::mounts::Drive;

use crate::actions;
use crate::state::{Dialog, DropSite, SpringTarget, Ui};

const ROW_HEIGHT: f32 = 32.0;
const DRIVE_ROW_HEIGHT: f32 = 44.0;
const DRIVE_RING: f32 = 20.0;
const TRASH_KEY: &str = "trash";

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

    if config.appearance.show_recent {
        let open = *s.sidebar_section_open.get("recent").unwrap_or(&false);
        let mut section = SidebarSection::new("Recent")
            .key("recent")
            .collapsed(!open)
            .on_toggle(|s: &mut Ui, _| {
                let entry = s
                    .sidebar_section_open
                    .entry("recent".into())
                    .or_insert(false);
                *entry = !*entry;
            });
        let recents = s.services.state.lock().recent_decoded(10);
        for location in recents {
            section = section.row(nav_row(
                k,
                s,
                location.title(),
                &rune_theme_opencode::icons::OUTLINE_ROTATE_CLOCKWISE,
                &location,
                ROW_HEIGHT,
            ));
        }
        if section_is_empty(&section) {
            section = section.row(
                text("No recent folders")
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_faint)
                    .px(10.0)
                    .py(4.0),
            );
        }
        if open {
            sidebar = sidebar.section(section);
        } else {
            sidebar = sidebar.child(
                section
                    .build(k)
                    .on_drop_files(|_: &mut Ui, _, _| {})
                    .on_drop_hover(|s: &mut Ui, over, tx| {
                        actions::spring_hover(s, SpringTarget::Section("recent".into()), over, tx)
                    }),
            );
        }
    }

    let mut places = SidebarSection::new("Places").key("places");
    let current = &s.pane().location;
    let home = Location::home();
    places = places.row(nav_row_selected(
        k,
        s,
        "Home",
        &rune_theme_opencode::icons::FOLDER,
        &home,
        current,
        ROW_HEIGHT,
    ));
    for (label, path) in s.user_dirs.places().into_iter().skip(1) {
        places = places.row(nav_row_selected(
            k,
            s,
            &label,
            &rune_theme_opencode::icons::FOLDER,
            &Location::local(path),
            current,
            ROW_HEIGHT,
        ));
    }
    places = places.row(nav_row_selected(
        k,
        s,
        "File System",
        &rune_theme_opencode::icons::CUBE,
        &Location::local("/"),
        current,
        ROW_HEIGHT,
    ));
    places = places.row(nav_row_selected(
        k,
        s,
        "Recent",
        &rune_theme_opencode::icons::OUTLINE_ROTATE_CLOCKWISE,
        &Location::Recent,
        current,
        ROW_HEIGHT,
    ));
    places = places.row(nav_row_selected(
        k,
        s,
        "Trash",
        &rune_theme_opencode::icons::OUTLINE_TRASH,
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
                &rune_theme_opencode::icons::FOLDER,
                &location,
                current,
                ROW_HEIGHT,
            ));
        }
        sidebar = sidebar.section(pins);
    }

    if config.appearance.show_drives && !s.drives.is_empty() {
        let mut drives = SidebarSection::new("Drives").key("drives");
        for drive in &s.drives {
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
            &rune_theme_opencode::icons::GLOBE,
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
                k,
                s,
                name,
                &rune_theme_opencode::icons::SERVER,
                &location,
                current,
                ROW_HEIGHT,
            ));
        }
        sidebar = sidebar.section(remote);
    }

    let settings = SidebarRow::new("Settings")
        .icon(&rune_theme_opencode::icons::SETTINGS_GEAR)
        .height(ROW_HEIGHT)
        .on_select(|s: &mut Ui, _| actions::show_settings(s, None))
        .build(k)
        .key("sidebar-settings");
    sidebar = sidebar.footer(settings);

    col()
        .key("sidebar-host")
        .w_full()
        .h_full()
        .fill(k.c.bg_deep)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(sidebar.build(k))
}

fn section_is_empty(_section: &SidebarSection) -> bool {
    false
}

fn nav_row(
    k: &Kit,
    s: &Ui,
    label: impl Into<String>,
    icon: &'static rune::Icon,
    location: &Location,
    height: f32,
) -> El {
    nav_row_selected(k, s, label, icon, location, &s.pane().location, height)
}

fn nav_row_selected(
    k: &Kit,
    s: &Ui,
    label: impl Into<String>,
    icon: &'static rune::Icon,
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
    let row = SidebarRow::new(label)
        .icon(icon)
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
        row.fill(k.c.pressed).radius(k.radius.md)
    } else {
        row
    }
}

fn drive_row(k: &Kit, s: &Ui, drive: &Drive, current: &Location) -> El {
    let selected = drive
        .mountpoint
        .as_ref()
        .is_some_and(|p| current.native_path().is_some_and(|c| c == p));
    let capacity = drive.capacity_ratio();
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
        &LOCK
    } else {
        &rune_theme_opencode::icons::CUBE
    };
    let open = drive.clone();
    let menu = drive.clone();
    let mut sidebar_row = SidebarRow::new(drive.name.clone())
        .subtitle(drive.subtitle())
        .height(DRIVE_ROW_HEIGHT)
        .selected(selected)
        .on_select(move |s: &mut Ui, tx| {
            open_drive(s, open.clone());
            tx.blur();
        });
    sidebar_row = match capacity {
        Some(ratio) => sidebar_row.avatar(
            ProgressCircle::new(ratio.clamp(0.0, 1.0))
                .size(DRIVE_RING)
                .label("Used space")
                .build(k),
        ),
        None => sidebar_row.icon(icon),
    };
    if !mounted {
        sidebar_row = sidebar_row.detail("Not mounted");
    }
    if drive.can_eject() && mounted {
        let target = drive.clone();
        sidebar_row = sidebar_row.trailing(
            row().child(
                IconButton::new(&EJECT)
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
