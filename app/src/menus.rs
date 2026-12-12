use std::path::PathBuf;

use crate::lucide;
use rune::{El, Icon, PointerPress, Tx};
use rune_kit::{
    Button, ButtonVariant, IconButton, IconButtonVariant, Kit, Menu, MenuEntry, MenuItem,
};

use tally_core::entry::{GroupKey, SortKey};
use tally_core::location::Location;
use tally_core::mounts::Drive;

use crate::actions;
use crate::state::{FocusArea, Ui};

const DISCLOSURE_SIZE: f32 = 12.0;

#[derive(Default)]
pub struct Menus {
    pub main_open: bool,
    pub display_open: bool,
    pub sort_sub_open: bool,
    pub group_sub_open: bool,
}

pub fn view_icon(view: tally_core::config::ViewMode) -> &'static Icon {
    match view {
        tally_core::config::ViewMode::Grid => &lucide::LAYOUT_GRID,
        tally_core::config::ViewMode::List => &lucide::LIST,
        tally_core::config::ViewMode::Miller => &lucide::COLUMNS_3,
    }
}

static NO_ICON: Icon = Icon::svg(
    "tally-no-icon",
    r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"/>"#,
);

const CONTEXT_MENU_MIN_WIDTH: f32 = 232.0;

fn close_display(s: &mut Ui) {
    s.menus.display_open = false;
    s.menus.sort_sub_open = false;
    s.menus.group_sub_open = false;
}

fn command_shortcut(s: &Ui, id: &str) -> Option<String> {
    let config = s.services.config();
    let chord = match config.keybinds.get(id) {
        Some(chords) => chords.first()?,
        None => return actions::default_shortcut(id).and_then(shortcut_label),
    };
    shortcut_label(chord)
}

fn shortcut_label(chord: &str) -> Option<String> {
    chord
        .parse::<rune::Shortcut>()
        .ok()
        .map(|shortcut| shortcut.keycaps().join("+"))
}

trait CommandShortcut {
    fn command_shortcut(self, s: &Ui, id: &str) -> Self;
}

impl CommandShortcut for MenuItem {
    fn command_shortcut(self, s: &Ui, id: &str) -> Self {
        let item = self.disabled(!actions::command_allowed(s, id));
        match command_shortcut(s, id) {
            Some(shortcut) => item.shortcut(shortcut),
            None => item,
        }
    }
}

fn menu_icon(label: &str) -> Option<&'static Icon> {
    Some(match label {
        "Open" => &NO_ICON,
        "Mount" => &lucide::CORNER_DOWN_LEFT,
        "Browse Archive" => &lucide::ARCHIVE,
        "Unlock" => &lucide::LOCK,
        "Quick Look" => &lucide::EYE,
        "Open With…" => &lucide::APP_WINDOW,
        "Show in Containing Folder" => &lucide::FOLDER,
        "Cut" => &lucide::SCISSORS,
        "Copy" => &lucide::COPY,
        "Copy Path" => &lucide::CLIPBOARD,
        "Copy Name" => &lucide::TYPE,
        "Copy URI" => &lucide::GLOBE,
        "Paste" => &lucide::ARROW_DOWN_TO_LINE,
        "Rename" => &lucide::PENCIL_LINE,
        "Create Link" => &lucide::LINK,
        "Run as Program" => &lucide::CODE,
        "Run in Terminal" | "Open Terminal Here" => &lucide::SQUARE_TERMINAL,
        "Extract Here" | "Extract All Here" => &lucide::DOWNLOAD,
        "Extract To…" | "Extract All To…" => &lucide::ARROW_UP_RIGHT,
        "Compress…" => &lucide::ARCHIVE,
        "Move to Trash" | "Empty Trash" => &lucide::TRASH_2,
        "Delete Permanently" => &lucide::TRASH_2,
        "Restore" => &lucide::UNDO_2,
        "Properties" => &lucide::INFO,
        "Open in New Tab" => &lucide::PLUS,
        "Open in Split View" | "Split View" => &lucide::COLUMNS_2,
        "Unsplit" => &lucide::SQUARE,
        "Swap Panes" => &lucide::ARROW_LEFT_RIGHT,
        "Move Right Pane to New Tab" => &lucide::PLUS,
        "Move to New Window" => &lucide::SQUARE_ARROW_OUT_UP_RIGHT,
        "Close Tab" => &lucide::X,
        "Open in New Window" => &lucide::SQUARE_ARROW_OUT_UP_RIGHT,
        "Pin to Sidebar" | "Unpin from Sidebar" => &lucide::PANEL_LEFT,
        "Remove from Recent" => &lucide::X,
        "Clear Recent…" => &lucide::ROTATE_CCW,
        "Unmount" => &lucide::X,
        "Disconnect" => &lucide::X,
        "Eject" => &lucide::EJECT,
        "New Folder" => &lucide::FOLDER_PLUS,
        "New File" => &lucide::FILE_TEXT,
        "Select All" => &lucide::LIST_CHECKS,
        "Refresh" => &lucide::REFRESH_CW,
        "Grid" => &lucide::LAYOUT_GRID,
        "List" => &lucide::LIST,
        "Columns" => &lucide::COLUMNS_3,
        "Sort by" => &lucide::ARROW_UP_DOWN,
        "Group by" => &lucide::GROUP,
        "Folders first" => &lucide::FOLDER,
        "Hidden last" => &lucide::EYE_OFF,
        "Scripts…" => &lucide::FILE_CODE,
        "Settings" => &lucide::SETTINGS,
        "Keyboard shortcuts" => &lucide::KEYBOARD,
        "Command palette" => &lucide::SQUARE_CHEVRON_RIGHT,
        "Undo" => &lucide::UNDO_2,
        "Redo" => &lucide::REDO_2,
        "Quit Tally" => &lucide::X,
        _ => return None,
    })
}

fn menu_item(icons_on: bool, label: impl Into<String>) -> MenuItem {
    let label = label.into();
    let icon = icons_on.then(|| menu_icon(&label)).flatten();
    let item = MenuItem::new(label);
    match icon {
        Some(icon) => item.icon(icon),
        None => item,
    }
}

pub struct ContextMenuState {
    pub point: PointerPress,
    pub target: Option<PathBuf>,
    pub drive: Option<Drive>,
    pub place: Option<Location>,
    pub tab: Option<usize>,
}

pub fn display_trigger(s: &Ui, k: &Kit, layer: &mut Vec<El>, beside_switch: bool) -> El {
    let icons_on = s.services.config().appearance.context_menu_icons;
    let open = s.menus.display_open;
    let pane = s.pane();
    let icon = if beside_switch {
        &lucide::ARROW_UP_DOWN
    } else {
        view_icon(pane.view)
    };
    let toggle = |s: &mut Ui| {
        if s.menus.display_open {
            close_display(s);
        } else {
            s.menus.display_open = true;
        }
    };
    let button = if beside_switch {
        IconButton::new(icon)
            .variant(if open {
                IconButtonVariant::Neutral
            } else {
                IconButtonVariant::GhostMuted
            })
            .help("Sort and group")
            .pressed(open)
            .on_press(toggle)
            .build(k)
    } else {
        Button::new("View, sort and group")
            .variant(if open {
                ButtonVariant::Neutral
            } else {
                ButtonVariant::GhostMuted
            })
            .icon(icon)
            .label_with(|_, ink| {
                rune::icon(&crate::lucide::CHEVRON_DOWN, DISCLOSURE_SIZE).color(ink)
            })
            .help("View, sort and group")
            .pressed(open)
            .on_press(toggle)
            .build(k)
    };
    let padding = if s.services.config().appearance.compact_menus {
        2.0
    } else {
        6.0
    };
    let mut menu = Menu::new("display-menu")
        .label("View, sort and group")
        .trigger(button)
        .open(open)
        .padding(padding)
        .inner_border(0.0)
        .min_width(220.0)
        .on_close_tx(|s: &mut Ui, tx: &mut Tx| {
            close_display(s);
            tx.blur();
        })
        .group_label("View");
    for (view, label, id) in [
        (tally_core::config::ViewMode::Grid, "Grid", "grid"),
        (tally_core::config::ViewMode::List, "List", "list"),
        (tally_core::config::ViewMode::Miller, "Columns", "miller"),
    ] {
        menu = menu.item(
            menu_item(icons_on, label)
                .command_shortcut(s, id)
                .checked(pane.view == view)
                .on_select(move |s: &mut Ui| {
                    actions::set_view(s, view);
                    close_display(s);
                }),
        );
    }
    let mut sort_entries = Vec::new();
    for key in [
        SortKey::Name,
        SortKey::Type,
        SortKey::Size,
        SortKey::Modified,
        SortKey::Accessed,
        SortKey::Created,
        SortKey::Owner,
        SortKey::Group,
        SortKey::Permissions,
        SortKey::Location,
        SortKey::Items,
    ] {
        let checked = pane.sort.key == key;
        let badge = if checked {
            Some(if pane.sort.descending {
                "Descending".to_string()
            } else {
                "Ascending".to_string()
            })
        } else {
            None
        };
        let mut item =
            menu_item(icons_on, key.label())
                .checked(checked)
                .on_select(move |s: &mut Ui| {
                    actions::sort_by(s, key);
                    close_display(s);
                });
        if let Some(badge) = badge {
            item = item.badge(badge);
        }
        sort_entries.push(MenuEntry::item(item));
    }
    let sort_open = s.menus.sort_sub_open;
    menu = menu
        .separator()
        .item(
            menu_item(icons_on, "Sort by")
                .submenu(sort_entries, sort_open)
                .on_submenu(|s: &mut Ui, open| s.menus.sort_sub_open = open),
        )
        .item(
            menu_item(icons_on, "Folders first")
                .checked(pane.sort.directories_first)
                .on_select(|s: &mut Ui| {
                    let value = !s.pane().sort.directories_first;
                    s.pane_mut().sort.directories_first = value;
                    s.pane_mut().rebuild_rows();
                    actions::persist_view(s);
                }),
        )
        .item(
            menu_item(icons_on, "Hidden last")
                .checked(pane.sort.hidden_last)
                .on_select(|s: &mut Ui| {
                    let value = !s.pane().sort.hidden_last;
                    s.pane_mut().sort.hidden_last = value;
                    s.pane_mut().rebuild_rows();
                    actions::persist_view(s);
                }),
        );
    let mut group_entries = Vec::new();
    for key in [GroupKey::None, GroupKey::Type, GroupKey::Modified] {
        group_entries.push(MenuEntry::item(
            menu_item(icons_on, key.label())
                .checked(pane.group == key)
                .on_select(move |s: &mut Ui| {
                    actions::set_group(s, key);
                    close_display(s);
                }),
        ));
    }
    let group_open = s.menus.group_sub_open;
    menu = menu.item(
        menu_item(icons_on, "Group by")
            .submenu(group_entries, group_open)
            .on_submenu(|s: &mut Ui, open| s.menus.group_sub_open = open),
    );
    menu = menu
        .separator()
        .item(
            menu_item(icons_on, "Show hidden files")
                .command_shortcut(s, "hidden")
                .checked(pane.show_hidden)
                .on_select(|s: &mut Ui| {
                    actions::toggle_hidden(s);
                    close_display(s);
                }),
        )
        .item(
            menu_item(icons_on, "Show preview")
                .checked(s.preview_open)
                .command_shortcut(s, "preview")
                .on_select(|s: &mut Ui| {
                    actions::toggle_preview(s);
                    close_display(s);
                }),
        );
    menu.build(k, layer)
}

pub fn main_trigger(s: &Ui, k: &Kit, layer: &mut Vec<El>) -> El {
    let icons_on = s.services.config().appearance.context_menu_icons;
    let open = s.menus.main_open;
    let button = IconButton::new(&lucide::ELLIPSIS)
        .variant(if open {
            IconButtonVariant::Neutral
        } else {
            IconButtonVariant::GhostMuted
        })
        .help("Main menu")
        .pressed(open)
        .on_press(|s: &mut Ui| s.menus.main_open = !s.menus.main_open)
        .build(k);
    let padding = if s.services.config().appearance.compact_menus {
        2.0
    } else {
        6.0
    };
    let mut menu = Menu::new("main-menu")
        .label("Main menu")
        .trigger(button)
        .open(open)
        .padding(padding)
        .inner_border(0.0)
        .min_width(220.0)
        .on_close_tx(|s: &mut Ui, tx: &mut Tx| {
            s.menus.main_open = false;
            tx.blur();
        });
    if s.chooser.is_none() {
        menu = menu
            .item(
                menu_item(icons_on, "New tab")
                    .command_shortcut(s, "new-tab")
                    .on_select(|s: &mut Ui| {
                        let location = s.pane().location.clone();
                        s.add_tab(location);
                        s.menus.main_open = false;
                    }),
            )
            .item(
                menu_item(icons_on, "New window")
                    .command_shortcut(s, "new-window")
                    .on_select(|s: &mut Ui| {
                        s.menus.main_open = false;
                        actions::new_window(s, s.pane().location.clone());
                    }),
            )
            .item(
                menu_item(icons_on, "Split view")
                    .command_shortcut(s, "split")
                    .on_select(|s: &mut Ui| {
                        s.toggle_split();
                        s.menus.main_open = false;
                    }),
            )
            .separator();
    }
    menu = menu
        .item(
            menu_item(icons_on, "Search files…")
                .command_shortcut(s, "search")
                .on_select(|s: &mut Ui| {
                    s.search_open = true;
                    s.search_edit.focused = true;
                    s.menus.main_open = false;
                }),
        )
        .item(
            menu_item(icons_on, "Go to location…")
                .command_shortcut(s, "goto")
                .on_select(|s: &mut Ui| {
                    crate::palette::open_folders(s);
                    s.menus.main_open = false;
                }),
        )
        .item(
            menu_item(icons_on, "Command palette")
                .command_shortcut(s, "palette")
                .on_select(|s: &mut Ui| {
                    crate::palette::open(s);
                    s.menus.main_open = false;
                }),
        )
        .separator()
        .item(
            menu_item(icons_on, "Undo")
                .command_shortcut(s, "undo")
                .on_select(|s: &mut Ui| {
                    actions::run_command(s, "undo");
                    s.menus.main_open = false;
                }),
        )
        .item(
            menu_item(icons_on, "Redo")
                .command_shortcut(s, "redo")
                .on_select(|s: &mut Ui| {
                    actions::run_command(s, "redo");
                    s.menus.main_open = false;
                }),
        )
        .separator()
        .item(
            menu_item(icons_on, "Settings")
                .command_shortcut(s, "settings")
                .on_select(|s: &mut Ui| {
                    actions::show_settings(s, None);
                    s.menus.main_open = false;
                }),
        )
        .item(
            menu_item(icons_on, "Keyboard shortcuts")
                .command_shortcut(s, "shortcuts")
                .on_select(|s: &mut Ui| {
                    actions::show_settings(s, Some(7));
                    s.menus.main_open = false;
                }),
        )
        .separator()
        .item(
            menu_item(icons_on, "Quit Tally")
                .command_shortcut(s, "quit")
                .on_select(|s: &mut Ui| {
                    s.services.push_command(crate::services::AppCommand::Quit);
                }),
        );
    menu.build(k, layer)
}

type OpenAt = fn(&mut Ui, Location);

fn cancel_removal_item(icons_on: bool, key: std::path::PathBuf) -> MenuItem {
    menu_item(icons_on, "Cancel Removal").on_select(move |s: &mut Ui| {
        s.context_menu = None;
        if !s.services.cancel_removal(&key) {
            actions::toast(s, "Removal already started", None);
        }
    })
}

fn place_menu(s: &Ui, k: &Kit, layer: &mut Vec<El>, point: PointerPress, place: Location) {
    let icons_on = s.services.config().appearance.context_menu_icons;
    let compact = s.services.config().appearance.compact_menus;
    let mut menu = Menu::new("place-menu")
        .label("Folder actions")
        .open(true)
        .at(point.x + 2.0, point.y + 2.0)
        .padding(if compact { 2.0 } else { 6.0 })
        .min_width(CONTEXT_MENU_MIN_WIDTH)
        .inner_border(0.0)
        .on_close_tx(|s: &mut Ui, tx: &mut Tx| {
            s.context_menu = None;
            s.focus = FocusArea::View;
            tx.blur();
        });
    if let Location::Remote { uri, .. } = &place
        && s.services.removal_waiting(std::path::Path::new(uri))
    {
        menu.item(cancel_removal_item(icons_on, uri.into()))
            .build(k, layer);
        return;
    }
    let opens: [(&str, OpenAt); 3] = [
        ("Open in New Tab", |s, at| {
            actions::open_in_new_tab(s, at, false)
        }),
        ("Open in Split View", actions::open_in_other_pane),
        ("Open in New Window", actions::new_window),
    ];
    for (label, open) in opens {
        let at = place.clone();
        menu = menu.item(menu_item(icons_on, label).on_select(move |s: &mut Ui| {
            s.context_menu = None;
            open(s, at.clone());
        }));
    }
    let pinned = place.native_path().map(|p| p.to_path_buf()).filter(|path| {
        s.bookmarks.iter().any(|b| {
            tally_core::xdg::location_for_bookmark(b)
                .native_path()
                .is_some_and(|p| p == path)
        })
    });
    if let Some(path) = pinned {
        menu = menu
            .separator()
            .item(
                menu_item(icons_on, "Unpin from Sidebar").on_select(move |s: &mut Ui| {
                    s.context_menu = None;
                    actions::toggle_pin(s, path.clone());
                }),
            );
    }
    if place.is_trash() {
        menu = menu
            .separator()
            .item(
                menu_item(icons_on, "Empty Trash")
                    .danger(true)
                    .on_select(|s: &mut Ui| {
                        s.context_menu = None;
                        actions::empty_trash(s);
                    }),
            );
    }
    menu.build(k, layer);
}

fn tab_menu(s: &Ui, k: &Kit, layer: &mut Vec<El>, point: PointerPress, tab: usize) {
    let Some(model) = s.tabs.get(tab) else {
        return;
    };
    let icons_on = s.services.config().appearance.context_menu_icons;
    let compact = s.services.config().appearance.compact_menus;
    let single_window = s.services.config().general.single_window;
    let split = model.panes.len() > 1;
    let several = s.tabs.len() > 1;
    let mut menu = Menu::new("tab-menu")
        .label("Tab actions")
        .open(true)
        .at(point.x + 2.0, point.y + 2.0)
        .padding(if compact { 2.0 } else { 6.0 })
        .min_width(CONTEXT_MENU_MIN_WIDTH)
        .inner_border(0.0)
        .on_close_tx(|s: &mut Ui, tx: &mut Tx| {
            s.context_menu = None;
            s.focus = FocusArea::View;
            tx.blur();
        });
    menu = menu.item(
        menu_item(icons_on, if split { "Unsplit" } else { "Split View" })
            .command_shortcut(s, "split")
            .on_select(move |s: &mut Ui| {
                s.context_menu = None;
                s.active_tab = tab;
                s.toggle_split();
            }),
    );
    if split {
        menu = menu
            .item(
                menu_item(icons_on, "Swap Panes").on_select(move |s: &mut Ui| {
                    s.context_menu = None;
                    s.swap_panes(tab);
                }),
            )
            .item(menu_item(icons_on, "Move Right Pane to New Tab").on_select(
                move |s: &mut Ui| {
                    s.context_menu = None;
                    s.move_pane_to_new_tab(tab, 1, tab + 1);
                },
            ));
    }
    if several && !single_window {
        menu = menu
            .separator()
            .item(
                menu_item(icons_on, "Move to New Window").on_select(move |s: &mut Ui| {
                    s.context_menu = None;
                    crate::tabs::move_tab_to_window(s, tab);
                }),
            );
    }
    if several {
        menu = menu.separator().item(
            menu_item(icons_on, "Close Tab")
                .command_shortcut(s, "close-tab")
                .on_select(move |s: &mut Ui| {
                    s.context_menu = None;
                    s.close_tab(tab);
                }),
        );
    }
    menu.build(k, layer);
}

fn drive_menu(s: &Ui, k: &Kit, layer: &mut Vec<El>, point: PointerPress, drive: Drive) {
    let icons_on = s.services.config().appearance.context_menu_icons;
    let compact = s.services.config().appearance.compact_menus;
    let locked = drive.locked();
    let mut menu = Menu::new("drive-menu")
        .label("Drive actions")
        .open(true)
        .at(point.x + 2.0, point.y + 2.0)
        .padding(if compact { 2.0 } else { 6.0 })
        .min_width(CONTEXT_MENU_MIN_WIDTH)
        .inner_border(0.0)
        .on_close_tx(|s: &mut Ui, tx: &mut Tx| {
            s.context_menu = None;
            s.focus = FocusArea::View;
            tx.blur();
        });
    let key = drive
        .root_uri()
        .map(std::path::Path::new)
        .unwrap_or(&drive.device);
    if s.services.removal_waiting(key) {
        menu.item(cancel_removal_item(icons_on, key.to_owned()))
            .build(k, layer);
        return;
    }
    let open_label = if locked {
        "Unlock"
    } else if drive.mounted() {
        "Open"
    } else {
        "Mount"
    };
    menu = menu.item(menu_item(icons_on, open_label).on_select({
        let drive = drive.clone();
        move |s: &mut Ui| {
            s.context_menu = None;
            crate::sidebar::open_drive(s, drive.clone());
        }
    }));
    let location = drive.mountpoint.clone().map(Location::local).or_else(|| {
        drive.root_uri().map(|uri| Location::Remote {
            uri: uri.to_owned(),
            label: drive.name.clone(),
        })
    });
    if let Some(location) = location {
        menu = menu.item(
            menu_item(icons_on, "Open in New Tab").on_select(move |s: &mut Ui| {
                actions::open_in_new_tab(s, location.clone(), false);
                s.context_menu = None;
            }),
        );
    }
    if let Some(uri) = drive.root_uri().filter(|_| drive.can_disconnect()) {
        let uri = uri.to_owned();
        menu = menu
            .separator()
            .item(
                menu_item(icons_on, "Disconnect").on_select(move |s: &mut Ui| {
                    s.context_menu = None;
                    crate::sidebar::disconnect(s, uri.clone());
                }),
            );
    }
    if drive.can_unmount() || drive.can_eject() {
        menu = menu.separator();
    }
    if drive.can_unmount() {
        menu = menu.item(menu_item(icons_on, "Unmount").on_select({
            let drive = drive.clone();
            move |s: &mut Ui| {
                s.context_menu = None;
                actions::unmount_drive(s, drive.clone());
            }
        }));
    }
    if drive.can_eject() {
        menu = menu.item(menu_item(icons_on, "Eject").on_select(move |s: &mut Ui| {
            s.context_menu = None;
            actions::request_eject(s, drive.clone());
        }));
    }
    menu.build(k, layer);
}

fn copy_as_items(icons_on: bool) -> Vec<MenuItem> {
    let copy = |s: &mut Ui, tx: &mut rune::Tx, f: fn(&std::path::Path) -> Option<String>| {
        let text = actions::selected_paths(s)
            .iter()
            .filter_map(|p| f(p))
            .collect::<Vec<_>>()
            .join("\n");
        tx.copy(text);
        s.context_menu = None;
    };
    vec![
        menu_item(icons_on, "Copy Path")
            .shortcut("Ctrl+Alt+C")
            .on_select_tx(move |s: &mut Ui, tx| copy(s, tx, |p| Some(p.display().to_string()))),
        menu_item(icons_on, "Copy Name").on_select_tx(move |s: &mut Ui, tx| {
            copy(s, tx, |p| {
                p.file_name().map(|n| n.to_string_lossy().into_owned())
            })
        }),
        menu_item(icons_on, "Copy URI")
            .shortcut("Ctrl+Alt+U")
            .on_select_tx(move |s: &mut Ui, tx| {
                copy(s, tx, |p| Some(tally_core::location::file_uri(p)))
            }),
    ]
}

pub fn context_menu(s: &Ui, k: &Kit, layer: &mut Vec<El>) {
    let icons_on = s.services.config().appearance.context_menu_icons;
    let Some(context) = &s.context_menu else {
        return;
    };
    let point = context.point;
    if let Some(tab) = context.tab {
        tab_menu(s, k, layer, point, tab);
        return;
    }
    if let Some(drive) = context.drive.clone() {
        drive_menu(s, k, layer, point, drive);
        return;
    }
    if let Some(place) = context.place.clone() {
        place_menu(s, k, layer, point, place);
        return;
    }
    let target = context.target.clone();
    let compact = s.services.config().appearance.compact_menus;
    let mut menu = Menu::new("context-menu")
        .label(if target.is_some() {
            "File actions"
        } else {
            "Folder actions"
        })
        .open(true)
        .at(point.x + 2.0, point.y + 2.0)
        .padding(if compact { 2.0 } else { 6.0 })
        .min_width(CONTEXT_MENU_MIN_WIDTH)
        .inner_border(0.0)
        .on_close_tx(|s: &mut Ui, tx: &mut Tx| {
            s.context_menu = None;
            s.focus = FocusArea::View;
            tx.blur();
        });
    if let Some(path) = target.clone() {
        let entry = s.pane().entry(&path).cloned();
        let is_dir = entry.as_ref().is_some_and(|e| e.is_dir_like());
        let is_archive = entry
            .as_ref()
            .is_some_and(|e| tally_core::archive::format_for(&e.path).is_some());
        let in_trash = s.pane().location.is_trash();
        if s.pane().location.is_recent() {
            menu = menu
                .item(menu_item(icons_on, "Open").on_select({
                    let path = path.clone();
                    move |s: &mut Ui| {
                        actions::open_entry(s, path.clone(), Default::default());
                        s.context_menu = None;
                    }
                }))
                .item(menu_item(icons_on, "Show in Containing Folder").on_select({
                    let path = path.clone();
                    move |s: &mut Ui| {
                        actions::go_to_entry(s, &path);
                        s.context_menu = None;
                    }
                }))
                .separator()
                .item(menu_item(icons_on, "Open With…").on_select(|s: &mut Ui| {
                    actions::open_with_dialog(s);
                    s.context_menu = None;
                }))
                .item(menu_item(icons_on, "Properties").on_select({
                    let path = path.clone();
                    move |s: &mut Ui| {
                        actions::open_properties(s, path.clone());
                        s.context_menu = None;
                    }
                }))
                .separator()
                .item(
                    menu_item(icons_on, "Remove from Recent").on_select(|s: &mut Ui| {
                        actions::remove_recent(s);
                        s.context_menu = None;
                    }),
                );
        } else if in_trash {
            menu = menu
                .item(menu_item(icons_on, "Restore").on_select(|s: &mut Ui| {
                    actions::restore_selection(s);
                    s.context_menu = None;
                }))
                .item(
                    menu_item(icons_on, "Delete Permanently")
                        .danger(true)
                        .command_shortcut(s, "delete")
                        .on_select(|s: &mut Ui| {
                            actions::delete_selection(s);
                            s.context_menu = None;
                        }),
                );
        } else {
            let open_label = if is_dir {
                "Open"
            } else if is_archive && s.services.config().general.browse_archives {
                "Browse Archive"
            } else {
                "Open"
            };
            menu = menu
                .item(
                    menu_item(icons_on, open_label)
                        .command_shortcut(s, "open")
                        .on_select({
                            let path = path.clone();
                            move |s: &mut Ui| {
                                actions::open_entry(s, path.clone(), Default::default());
                                s.context_menu = None;
                            }
                        }),
                )
                .item(
                    menu_item(icons_on, "Quick Look")
                        .command_shortcut(s, "glance")
                        .on_select(|s: &mut Ui| {
                            actions::open_glance(s);
                            s.context_menu = None;
                        }),
                )
                .item(menu_item(icons_on, "Open With…").on_select(|s: &mut Ui| {
                    actions::open_with_dialog(s);
                    s.context_menu = None;
                }));
            if s.chooser.is_none()
                && let Some(folder) = entry
                    .as_ref()
                    .and_then(|e| actions::folder_location(&s.pane().location, e))
            {
                menu = menu
                    .item(
                        menu_item(icons_on, "Open in New Tab")
                            .shortcut("Ctrl+Return")
                            .on_select({
                                let folder = folder.clone();
                                move |s: &mut Ui| {
                                    actions::open_in_new_tab(s, folder.clone(), false);
                                    s.context_menu = None;
                                }
                            }),
                    )
                    .item(
                        menu_item(icons_on, "Open in Split View")
                            .shortcut("Ctrl+Alt+Return")
                            .on_select({
                                let folder = folder.clone();
                                move |s: &mut Ui| {
                                    actions::open_in_other_pane(s, folder.clone());
                                    s.context_menu = None;
                                }
                            }),
                    )
                    .item(
                        menu_item(icons_on, "Open in New Window")
                            .shortcut("Shift+Return")
                            .on_select({
                                let folder = folder.clone();
                                move |s: &mut Ui| {
                                    actions::new_window(s, folder.clone());
                                    s.context_menu = None;
                                }
                            }),
                    );
            }
            if path.parent() != s.pane().location.native_path() {
                menu = menu.item(menu_item(icons_on, "Show in Containing Folder").on_select({
                    let path = path.clone();
                    move |s: &mut Ui| {
                        actions::go_to_entry(s, &path);
                        s.context_menu = None;
                    }
                }));
            }
            menu = menu
                .separator()
                .item(
                    menu_item(icons_on, "Cut")
                        .command_shortcut(s, "cut")
                        .on_select_tx(|s: &mut Ui, tx| {
                            actions::copy_selection_tx(s, true, tx);
                            s.context_menu = None;
                        }),
                )
                .item(
                    menu_item(icons_on, "Copy")
                        .command_shortcut(s, "copy")
                        .on_select_tx(|s: &mut Ui, tx| {
                            actions::copy_selection_tx(s, false, tx);
                            s.context_menu = None;
                        }),
                );
            for item in copy_as_items(icons_on) {
                menu = menu.item(item);
            }
            menu = menu
                .separator()
                .item(
                    menu_item(icons_on, "Rename")
                        .command_shortcut(s, "rename")
                        .on_select(|s: &mut Ui| {
                            s.context_menu = None;
                            actions::start_rename(s);
                        }),
                )
                .item(menu_item(icons_on, "Create Link").on_select(|s: &mut Ui| {
                    actions::create_link(s, false);
                    s.context_menu = None;
                }));
            if let Some(entry) = entry.as_ref() {
                let executable = !is_dir && entry.mode & 0o111 != 0;
                if executable {
                    menu = menu
                        .separator()
                        .item(menu_item(icons_on, "Run as Program").on_select({
                            let path = path.clone();
                            move |s: &mut Ui| {
                                actions::run_program(s, path.clone(), false);
                                s.context_menu = None;
                            }
                        }))
                        .item(menu_item(icons_on, "Run in Terminal").on_select({
                            let path = path.clone();
                            move |s: &mut Ui| {
                                actions::run_program(s, path.clone(), true);
                                s.context_menu = None;
                            }
                        }));
                }
            }
            if is_archive || s.pane().location.is_archive() {
                menu = menu
                    .item(menu_item(icons_on, "Extract Here").on_select(|s: &mut Ui| {
                        actions::extract_here(s);
                        s.context_menu = None;
                    }))
                    .item(menu_item(icons_on, "Extract To…").on_select(|s: &mut Ui| {
                        actions::extract_to_dialog(s);
                        s.context_menu = None;
                    }));
            } else {
                menu = menu.item(menu_item(icons_on, "Compress…").on_select(|s: &mut Ui| {
                    actions::compress_dialog(s);
                    s.context_menu = None;
                }));
            }
            if is_dir {
                let pinned = s
                    .bookmarks
                    .iter()
                    .any(|b| b.uri == tally_core::location::file_uri(&path));
                let label = if pinned {
                    "Unpin from Sidebar"
                } else {
                    "Pin to Sidebar"
                };
                menu = menu.item(menu_item(icons_on, label).on_select({
                    let path = path.clone();
                    move |s: &mut Ui| {
                        actions::toggle_pin(s, path.clone());
                        s.context_menu = None;
                    }
                }));
            }
            if is_dir {
                menu = menu.separator().item(
                    menu_item(icons_on, "Open Terminal Here")
                        .command_shortcut(s, "open-terminal")
                        .on_select({
                            let path = path.clone();
                            move |s: &mut Ui| {
                                actions::open_terminal(s, path.clone());
                                s.context_menu = None;
                            }
                        }),
                );
            }
            menu = menu.separator().item(
                menu_item(icons_on, "Properties")
                    .command_shortcut(s, "properties")
                    .on_select({
                        let path = path.clone();
                        move |s: &mut Ui| {
                            actions::open_properties(s, path.clone());
                            s.context_menu = None;
                        }
                    }),
            );
            menu = menu
                .separator()
                .item(
                    menu_item(icons_on, "Move to Trash")
                        .command_shortcut(s, "trash")
                        .on_select(|s: &mut Ui| {
                            actions::trash_selection(s);
                            s.context_menu = None;
                        }),
                )
                .item(
                    menu_item(icons_on, "Delete Permanently")
                        .danger(true)
                        .command_shortcut(s, "delete")
                        .on_select(|s: &mut Ui| {
                            actions::delete_selection(s);
                            s.context_menu = None;
                        }),
                );
        }
    } else {
        menu = menu
            .item(
                menu_item(icons_on, "New Folder")
                    .command_shortcut(s, "new-folder")
                    .on_select(|s: &mut Ui| {
                        s.context_menu = None;
                        actions::new_folder(s);
                    }),
            )
            .item(
                menu_item(icons_on, "New File")
                    .command_shortcut(s, "new-file")
                    .on_select(|s: &mut Ui| {
                        s.context_menu = None;
                        actions::new_file(s);
                    }),
            )
            .item(
                menu_item(icons_on, "Paste")
                    .command_shortcut(s, "paste")
                    .on_select_tx(|s: &mut Ui, tx| {
                        crate::clipboard::paste(s, tx);
                        s.context_menu = None;
                    }),
            )
            .separator()
            .item(
                menu_item(icons_on, "Select All")
                    .command_shortcut(s, "select-all")
                    .on_select(|s: &mut Ui| {
                        s.pane_mut().select_all();
                        s.context_menu = None;
                    }),
            )
            .item(
                menu_item(icons_on, "Refresh")
                    .command_shortcut(s, "refresh")
                    .on_select(|s: &mut Ui| {
                        actions::refresh(s);
                        s.context_menu = None;
                    }),
            )
            .separator()
            .group_label("View")
            .item(
                menu_item(icons_on, "Grid")
                    .command_shortcut(s, "grid")
                    .checked(matches!(s.pane().view, tally_core::config::ViewMode::Grid))
                    .on_select(|s: &mut Ui| {
                        actions::set_view(s, tally_core::config::ViewMode::Grid);
                        s.context_menu = None;
                    }),
            )
            .item(
                menu_item(icons_on, "List")
                    .command_shortcut(s, "list")
                    .checked(matches!(s.pane().view, tally_core::config::ViewMode::List))
                    .on_select(|s: &mut Ui| {
                        actions::set_view(s, tally_core::config::ViewMode::List);
                        s.context_menu = None;
                    }),
            )
            .item(
                menu_item(icons_on, "Columns")
                    .command_shortcut(s, "miller")
                    .checked(matches!(
                        s.pane().view,
                        tally_core::config::ViewMode::Miller
                    ))
                    .on_select(|s: &mut Ui| {
                        actions::set_view(s, tally_core::config::ViewMode::Miller);
                        s.context_menu = None;
                    }),
            )
            .group_label("Sort")
            .item(
                menu_item(icons_on, "Name")
                    .checked(s.pane().sort.key == tally_core::entry::SortKey::Name)
                    .on_select(|s: &mut Ui| {
                        actions::sort_by(s, tally_core::entry::SortKey::Name);
                        s.context_menu = None;
                    }),
            )
            .item(
                menu_item(icons_on, "Type")
                    .checked(s.pane().sort.key == tally_core::entry::SortKey::Type)
                    .on_select(|s: &mut Ui| {
                        actions::sort_by(s, tally_core::entry::SortKey::Type);
                        s.context_menu = None;
                    }),
            )
            .item(
                menu_item(icons_on, "Size")
                    .checked(s.pane().sort.key == tally_core::entry::SortKey::Size)
                    .on_select(|s: &mut Ui| {
                        actions::sort_by(s, tally_core::entry::SortKey::Size);
                        s.context_menu = None;
                    }),
            )
            .item(
                menu_item(icons_on, "Date Modified")
                    .checked(s.pane().sort.key == tally_core::entry::SortKey::Modified)
                    .on_select(|s: &mut Ui| {
                        actions::sort_by(s, tally_core::entry::SortKey::Modified);
                        s.context_menu = None;
                    }),
            )
            .separator()
            .item(
                menu_item(icons_on, "Open Terminal Here")
                    .command_shortcut(s, "open-terminal")
                    .on_select(|s: &mut Ui| {
                        let location = s.pane().location.clone();
                        if let Some(path) = location.native_path() {
                            actions::open_terminal(s, path.to_path_buf());
                        }
                        s.context_menu = None;
                    }),
            )
            .item(menu_item(icons_on, "Scripts…").on_select(|s: &mut Ui| {
                actions::open_scripts_dialog(s);
                s.context_menu = None;
            }))
            .separator()
            .item(
                menu_item(icons_on, "Settings")
                    .command_shortcut(s, "settings")
                    .on_select(|s: &mut Ui| {
                        actions::show_settings(s, None);
                        s.context_menu = None;
                    }),
            );
        if s.pane().location.is_trash() && !s.pane().entries.is_empty() {
            menu = menu.item(menu_item(icons_on, "Empty Trash").on_select(|s: &mut Ui| {
                actions::empty_trash(s);
                s.context_menu = None;
            }));
        }
        if s.pane().location.is_recent() {
            menu = menu.item(
                menu_item(icons_on, "Clear Recent…").on_select(|s: &mut Ui| {
                    actions::clear_recent(s);
                    s.context_menu = None;
                }),
            );
        }
        if s.pane().location.is_archive() {
            menu = menu
                .item(
                    menu_item(icons_on, "Extract All Here").on_select(|s: &mut Ui| {
                        actions::extract_here(s);
                        s.context_menu = None;
                    }),
                )
                .item(
                    menu_item(icons_on, "Extract All To…").on_select(|s: &mut Ui| {
                        actions::extract_to_dialog(s);
                        s.context_menu = None;
                    }),
                );
        }
    }
    menu.build(k, layer);
}
