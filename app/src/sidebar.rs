use rune::{Cx, El, Icon, ScrollSpec, col, el, row, text};
use rune_kit::shell::{Sidebar, SidebarRow, SidebarSection};
use rune_kit::{FileNode, Tree, TreeItem};
use rune_kit::{IconButton, IconButtonVariant, Kit};

use tally_core::location::Location;
use tally_core::mounts::Drive;

use crate::actions;
use crate::state::{Dialog, Ui};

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
                &k,
                s,
                location.title(),
                &rune_theme_opencode::icons::OUTLINE_ROTATE_CLOCKWISE,
                &location,
                28.0,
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
        sidebar = sidebar.section(section);
    }

    let mut places = SidebarSection::new("Places").key("places");
    let current = &s.pane().location;
    let home = Location::home();
    places = places.row(nav_row_selected(
        &k,
        s,
        "Home",
        &rune_theme_opencode::icons::FOLDER,
        &home,
        &current,
        30.0,
    ));
    for (label, path) in s.user_dirs.places().into_iter().skip(1) {
        places = places.row(nav_row_selected(
            &k,
            s,
            &label,
            &rune_theme_opencode::icons::FOLDER,
            &Location::local(path),
            current,
            30.0,
        ));
    }
    places = places.row(nav_row_selected(
        &k,
        s,
        "File System",
        &rune_theme_opencode::icons::CUBE,
        &Location::local("/"),
        current,
        30.0,
    ));
    places = places.row(nav_row_selected(
        &k,
        s,
        "Recent",
        &rune_theme_opencode::icons::OUTLINE_ROTATE_CLOCKWISE,
        &Location::Recent,
        current,
        30.0,
    ));
    places = places.row(nav_row_selected(
        &k,
        s,
        "Trash",
        &rune_theme_opencode::icons::OUTLINE_TRASH,
        &Location::Trash,
        current,
        30.0,
    ));
    sidebar = sidebar.section(places);

    if config.appearance.sidebar_tree {
        if let Some(_tree) = &s.folder_tree {
            let tree_el = Tree::new(
                |s: &Ui| s.folder_tree.as_ref().expect("tree"),
                |s: &mut Ui| s.folder_tree.as_mut().expect("tree"),
                |n: &FileNode<()>| n.label(),
            )
            .row(|n, r| TreeItem::file(n, r))
            .on_select(|s: &mut Ui, id, _| {
                s.navigate(Location::local(std::path::PathBuf::from(id)), true);
            })
            .build(s, &k)
            .h(280.0)
            .w_full();
            let section = SidebarSection::new("Folders").key("folders").row(tree_el);
            sidebar = sidebar.section(section);
        }
    }

    if !s.bookmarks.is_empty() {
        let mut pins = SidebarSection::new("Pinned").key("pins");
        for bookmark in &s.bookmarks {
            let location = tally_core::xdg::location_for_bookmark(bookmark);
            pins = pins.row(nav_row_selected(
                &k,
                s,
                &bookmark.label,
                &rune_theme_opencode::icons::FOLDER,
                &location,
                current,
                30.0,
            ));
        }
        sidebar = sidebar.section(pins);
    }

    if config.appearance.show_drives && !s.drives.is_empty() {
        let mut drives = SidebarSection::new("Drives").key("drives");
        for drive in &s.drives {
            drives = drives.row(drive_row(&k, s, drive, current));
        }
        sidebar = sidebar.section(drives);
    }

    if config.appearance.show_network {
        let mut remote = SidebarSection::new("Remote").key("remote");
        remote = remote.row(nav_row_selected(
            &k,
            s,
            "Network",
            &rune_theme_opencode::icons::GLOBE,
            &Location::Remote {
                uri: "network:///".into(),
                label: "Network".into(),
            },
            current,
            30.0,
        ));
        for (name, uri) in &s.remote_mounts {
            let location = Location::Remote {
                uri: uri.clone(),
                label: name.clone(),
            };
            remote = remote.row(nav_row_selected(
                &k,
                s,
                name,
                &rune_theme_opencode::icons::SERVER,
                &location,
                current,
                30.0,
            ));
        }
        sidebar = sidebar.section(remote);
    }

    let settings = SidebarRow::new("Settings")
        .icon(&rune_theme_opencode::icons::SETTINGS_GEAR)
        .height(30.0)
        .on_select(|s: &mut Ui, _| actions::show_settings(s, None))
        .build(&k)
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
        .child(sidebar.build(&k))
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
    _s: &Ui,
    label: impl Into<String>,
    icon: &'static rune::Icon,
    location: &Location,
    current: &Location,
    height: f32,
) -> El {
    let selected = current.same_folder(location);
    let location = location.clone();
    SidebarRow::new(label)
        .icon(icon)
        .height(height)
        .selected(selected)
        .on_select(move |s: &mut Ui, _| s.navigate(location.clone(), true))
        .build(k)
}

fn drive_row(k: &Kit, _s: &Ui, drive: &Drive, current: &Location) -> El {
    let selected = drive
        .mountpoint
        .as_ref()
        .is_some_and(|p| current.native_path().is_some_and(|c| c == p));
    let label = drive.name.clone();
    let detail = match (drive.used, drive.free) {
        (Some(used), Some(free)) if drive.mountpoint.is_some() => {
            let used_gb = used as f64 / 1e9;
            let free_gb = free as f64 / 1e9;
            format!("{used_gb:.0} / {:.0} GB", used_gb + free_gb)
        }
        _ if drive.mountpoint.is_none() => "Not mounted".to_string(),
        _ => drive.fstype.clone(),
    };
    let capacity = drive.capacity_ratio();
    let tip = format!(
        "{}{}{}",
        drive.device.display(),
        drive
            .mountpoint
            .as_ref()
            .map(|p| format!("\nMounted at {}", p.display()))
            .unwrap_or_default(),
        drive
            .fstype
            .is_empty()
            .then_some(String::new())
            .unwrap_or_else(|| format!("\n{}", drive.fstype))
    );
    let removable = drive.removable;
    let mounted = drive.mountpoint.is_some();
    let eject_target = drive.clone();
    let drive = drive.clone();
    let icon = if drive.luks && drive.mountpoint.is_none() {
        &LOCK
    } else {
        &rune_theme_opencode::icons::CUBE
    };
    let mut bar_row = SidebarRow::new(label)
        .icon(icon)
        .height(30.0)
        .selected(selected)
        .on_select(move |s: &mut Ui, _| open_drive(s, drive.clone()));
    if capacity.is_none() {
        bar_row = bar_row.detail(detail);
    }
    let mut trail_row = row().gap(4.0).items_center();
    let mut has_trailing = false;
    if let Some(ratio) = capacity {
        let color = if ratio >= 0.9 {
            k.c.danger.fg
        } else {
            k.c.text_accent
        };
        trail_row = trail_row.child(
            el().w(44.0).h(3.0).radius(2.0).fill(k.c.layer_03).child(
                el().w(44.0 * ratio.clamp(0.0, 1.0))
                    .h(3.0)
                    .radius(2.0)
                    .fill(color),
            ),
        );
        has_trailing = true;
    }
    if removable && mounted {
        let target = eject_target;
        trail_row = trail_row.child(
            IconButton::new(&EJECT)
                .variant(IconButtonVariant::GhostMuted)
                .help("Eject drive")
                .on_press(move |s: &mut Ui| actions::request_eject(s, target.clone()))
                .build(k),
        );
        has_trailing = true;
    }
    if has_trailing {
        bar_row = bar_row.trailing(trail_row);
    }
    bar_row.build(k).help(tip)
}

fn open_drive(s: &mut Ui, drive: Drive) {
    if drive.luks && drive.mountpoint.is_none() {
        s.dialog = Some(Dialog::Unlock {
            drive,
            edit: rune::TextEdit::new(""),
            error: None,
        });
        return;
    }
    if let Some(mountpoint) = drive.mountpoint.clone() {
        s.navigate(Location::local(mountpoint), true);
        return;
    }
    actions::mount_drive_async(s, drive);
}
