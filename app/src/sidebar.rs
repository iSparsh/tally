use rune::{Cx, El, ScrollSpec, col, el, text};
use rune_kit::Kit;
use rune_kit::shell::{Sidebar, SidebarRow, SidebarSection};
use rune_kit::{FileNode, Tree, TreeItem};

use tally_core::location::Location;
use tally_core::mounts::Drive;

use crate::actions;
use crate::state::{Dialog, Ui};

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

    if config.appearance.show_drives {
        let mut drives = SidebarSection::new("Drives").key("drives");
        let root = tally_core::mounts::root_drive();
        drives = drives.row(drive_row(&k, s, &root, current));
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
        .fill(k.c.page)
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
    let label = if drive.mountpoint.is_some() {
        drive.name.clone()
    } else {
        format!("{} (unmounted)", drive.name)
    };
    let detail = match (drive.used, drive.free) {
        (Some(used), Some(free)) if drive.mountpoint.is_some() => {
            let used_gb = used as f64 / 1e9;
            let free_gb = free as f64 / 1e9;
            format!("{used_gb:.0} / {:.0} GB", used_gb + free_gb)
        }
        _ => drive.fstype.clone(),
    };
    let capacity = drive.capacity_ratio();
    let drive = drive.clone();
    let mut row = SidebarRow::new(label)
        .icon(&rune_theme_opencode::icons::CUBE)
        .height(30.0)
        .selected(selected)
        .on_select(move |s: &mut Ui, _| open_drive(s, drive.clone()));
    if capacity.is_none() {
        row = row.detail(detail);
    }
    if let Some(ratio) = capacity {
        let color = if ratio >= 0.9 {
            k.c.danger.fg
        } else {
            k.c.text_accent
        };
        let bar = el().w(44.0).h(3.0).radius(2.0).fill(k.c.layer_03).child(
            el().w(44.0 * ratio.clamp(0.0, 1.0))
                .h(3.0)
                .radius(2.0)
                .fill(color),
        );
        row = row.trailing(bar);
    }
    row.build(k)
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
