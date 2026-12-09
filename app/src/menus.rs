use std::path::PathBuf;

use rune::{El, PointerPress};
use rune_kit::{IconButton, IconButtonVariant, Kit, Menu, MenuEntry, MenuItem};
use rune_theme_opencode::icons;

use tally_core::entry::{GroupKey, SortKey};
use tally_core::location::Location;
use tally_core::mounts::Drive;

use crate::actions;
use crate::state::Ui;

#[derive(Default)]
pub struct Menus {
    pub main_open: bool,
    pub display_open: bool,
    pub sort_sub_open: bool,
    pub group_sub_open: bool,
}

pub struct ContextMenuState {
    pub point: PointerPress,
    pub target: Option<PathBuf>,
    pub drive: Option<Drive>,
}

pub fn display_trigger(s: &Ui, k: &Kit, layer: &mut Vec<El>) -> El {
    let open = s.menus.display_open;
    let pane = s.pane();
    let icon = match pane.view {
        tally_core::config::ViewMode::Grid => &icons::DOT_GRID,
        tally_core::config::ViewMode::List => &icons::OUTLINE_LIST_CHANGELOG,
        tally_core::config::ViewMode::Miller => &icons::FILE_TREE,
    };
    let button = IconButton::new(icon)
        .variant(if open {
            IconButtonVariant::Neutral
        } else {
            IconButtonVariant::GhostMuted
        })
        .help("View, sort and group")
        .pressed(open)
        .on_press(|s: &mut Ui| s.menus.display_open = !s.menus.display_open)
        .build(k);
    let padding = if s.services.config().appearance.compact_menus {
        2.0
    } else {
        6.0
    };
    let mut menu = Menu::new("display-menu")
        .trigger(button)
        .open(open)
        .padding(padding)
        .inner_border(0.0)
        .min_width(220.0)
        .on_close(|s: &mut Ui| {
            s.menus.display_open = false;
            s.menus.sort_sub_open = false;
            s.menus.group_sub_open = false;
        })
        .group_label("View");
    for (view, label, shortcut) in [
        (tally_core::config::ViewMode::Grid, "Grid", "Ctrl+1"),
        (tally_core::config::ViewMode::List, "List", "Ctrl+2"),
        (tally_core::config::ViewMode::Miller, "Columns", "Ctrl+3"),
    ] {
        menu = menu.item(
            MenuItem::new(label)
                .shortcut(shortcut)
                .checked(pane.view == view)
                .on_select(move |s: &mut Ui| {
                    actions::set_view(s, view);
                    s.menus.display_open = false;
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
        let mut item = MenuItem::new(key.label())
            .checked(checked)
            .on_select(move |s: &mut Ui| {
                actions::sort_by(s, key);
                s.menus.display_open = false;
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
            MenuItem::new("Sort by")
                .submenu(sort_entries, sort_open)
                .on_submenu(|s: &mut Ui, open| s.menus.sort_sub_open = open),
        )
        .item(
            MenuItem::new("Folders first")
                .checked(pane.sort.directories_first)
                .on_select(|s: &mut Ui| {
                    let value = !s.pane().sort.directories_first;
                    s.pane_mut().sort.directories_first = value;
                    s.pane_mut().rebuild_rows();
                    actions::persist_view(s);
                }),
        )
        .item(
            MenuItem::new("Hidden last")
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
            MenuItem::new(key.label())
                .checked(pane.group == key)
                .on_select(move |s: &mut Ui| {
                    actions::set_group(s, key);
                    s.menus.display_open = false;
                }),
        ));
    }
    let group_open = s.menus.group_sub_open;
    menu = menu.item(
        MenuItem::new("Group by")
            .submenu(group_entries, group_open)
            .on_submenu(|s: &mut Ui, open| s.menus.group_sub_open = open),
    );
    menu = menu
        .separator()
        .item(
            MenuItem::new("Show hidden files")
                .shortcut("Ctrl+H")
                .checked(pane.show_hidden)
                .on_select(|s: &mut Ui| {
                    actions::toggle_hidden(s);
                    s.menus.display_open = false;
                }),
        )
        .item(
            MenuItem::new("Show preview")
                .checked(s.preview_open)
                .shortcut("F8")
                .on_select(|s: &mut Ui| {
                    actions::toggle_preview(s);
                    s.menus.display_open = false;
                }),
        );
    menu.build(k, layer)
}

pub fn main_trigger(s: &Ui, k: &Kit, layer: &mut Vec<El>) -> El {
    let open = s.menus.main_open;
    let button = IconButton::new(&icons::OUTLINE_DOTS)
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
        .trigger(button)
        .open(open)
        .padding(padding)
        .inner_border(0.0)
        .min_width(220.0)
        .on_close(|s: &mut Ui| s.menus.main_open = false);
    menu = menu
        .item(
            MenuItem::new("New tab")
                .shortcut("Ctrl+T")
                .on_select(|s: &mut Ui| {
                    let location = s.pane().location.clone();
                    s.add_tab(location);
                    s.menus.main_open = false;
                }),
        )
        .item(
            MenuItem::new("New window")
                .shortcut("Ctrl+N")
                .on_select(|s: &mut Ui| {
                    s.menus.main_open = false;
                    actions::new_window(s, s.pane().location.clone());
                }),
        )
        .item(
            MenuItem::new("Split view")
                .shortcut("F3")
                .on_select(|s: &mut Ui| {
                    s.toggle_split();
                    s.menus.main_open = false;
                }),
        )
        .separator()
        .item(
            MenuItem::new("Search files…")
                .shortcut("Ctrl+F")
                .on_select(|s: &mut Ui| {
                    s.search_open = true;
                    s.search_edit.focused = true;
                    s.menus.main_open = false;
                }),
        )
        .item(
            MenuItem::new("Go to location…")
                .shortcut("Ctrl+Shift+P")
                .on_select(|s: &mut Ui| {
                    crate::palette::open_folders(s);
                    s.menus.main_open = false;
                }),
        )
        .item(
            MenuItem::new("Command palette")
                .shortcut("Ctrl+P")
                .on_select(|s: &mut Ui| {
                    crate::palette::open(s);
                    s.menus.main_open = false;
                }),
        )
        .separator()
        .item(
            MenuItem::new("Undo")
                .shortcut("Ctrl+Z")
                .on_select(|s: &mut Ui| {
                    actions::run_command(s, "undo");
                    s.menus.main_open = false;
                }),
        )
        .item(
            MenuItem::new("Redo")
                .shortcut("Ctrl+Shift+Z")
                .on_select(|s: &mut Ui| {
                    actions::run_command(s, "redo");
                    s.menus.main_open = false;
                }),
        )
        .separator()
        .item(
            MenuItem::new("Settings")
                .shortcut("Ctrl+,")
                .on_select(|s: &mut Ui| {
                    actions::show_settings(s, None);
                    s.menus.main_open = false;
                }),
        )
        .item(
            MenuItem::new("Keyboard shortcuts")
                .shortcut("F1")
                .on_select(|s: &mut Ui| {
                    actions::show_settings(s, Some(7));
                    s.menus.main_open = false;
                }),
        )
        .separator()
        .item(
            MenuItem::new("Quit Tally")
                .shortcut("Ctrl+Q")
                .on_select(|s: &mut Ui| {
                    s.services.push_command(crate::services::AppCommand::Quit);
                }),
        );
    menu.build(k, layer)
}

fn drive_menu(s: &Ui, k: &Kit, layer: &mut Vec<El>, point: PointerPress, drive: Drive) {
    let compact = s.services.config().appearance.compact_menus;
    let locked = drive.luks && drive.mountpoint.is_none();
    let mut menu = Menu::new("drive-menu")
        .open(true)
        .at(point.x + 2.0, point.y + 2.0)
        .padding(if compact { 2.0 } else { 6.0 })
        .min_width(200.0)
        .inner_border(0.0)
        .on_close(|s: &mut Ui| s.context_menu = None);
    let open_label = if locked {
        "Unlock"
    } else if drive.mountpoint.is_some() {
        "Open"
    } else {
        "Mount"
    };
    menu = menu.item(MenuItem::new(open_label).on_select({
        let drive = drive.clone();
        move |s: &mut Ui| {
            s.context_menu = None;
            crate::sidebar::open_drive(s, drive.clone());
        }
    }));
    if let Some(mountpoint) = drive.mountpoint.clone() {
        menu = menu.item(
            MenuItem::new("Open in New Tab").on_select(move |s: &mut Ui| {
                actions::open_in_new_tab(s, Location::local(mountpoint.clone()), false);
                s.context_menu = None;
            }),
        );
    }
    if drive.can_unmount() || drive.can_eject() {
        menu = menu.separator();
    }
    if drive.can_unmount() {
        menu = menu.item(MenuItem::new("Unmount").on_select({
            let drive = drive.clone();
            move |s: &mut Ui| {
                s.context_menu = None;
                actions::unmount_drive(s, drive.clone());
            }
        }));
    }
    if drive.can_eject() {
        menu = menu.item(MenuItem::new("Eject").on_select(move |s: &mut Ui| {
            s.context_menu = None;
            actions::request_eject(s, drive.clone());
        }));
    }
    menu.build(k, layer);
}

pub fn context_menu(s: &Ui, k: &Kit, layer: &mut Vec<El>) {
    let Some(context) = &s.context_menu else {
        return;
    };
    let point = context.point;
    if let Some(drive) = context.drive.clone() {
        drive_menu(s, k, layer, point, drive);
        return;
    }
    let target = context.target.clone();
    let compact = s.services.config().appearance.compact_menus;
    let icons_on = s.services.config().appearance.context_menu_icons;
    let mut menu = Menu::new("context-menu")
        .open(true)
        .at(point.x + 2.0, point.y + 2.0)
        .padding(if compact { 2.0 } else { 6.0 })
        .min_width(200.0)
        .inner_border(0.0)
        .on_close(|s: &mut Ui| s.context_menu = None);
    if let Some(path) = target.clone() {
        let entry = s.pane().entry(&path).cloned();
        let is_dir = entry.as_ref().is_some_and(|e| e.is_dir_like());
        let is_archive = entry
            .as_ref()
            .is_some_and(|e| tally_core::archive::format_for(&e.path).is_some());
        let in_trash = s.pane().location.is_trash();
        if s.pane().location.is_recent() {
            menu = menu
                .item(MenuItem::new("Open").on_select({
                    let path = path.clone();
                    move |s: &mut Ui| {
                        actions::open_entry(s, path.clone(), Default::default());
                        s.context_menu = None;
                    }
                }))
                .item(MenuItem::new("Show in Containing Folder").on_select({
                    let path = path.clone();
                    move |s: &mut Ui| {
                        actions::go_to_entry(s, &path);
                        s.context_menu = None;
                    }
                }))
                .separator()
                .item(MenuItem::new("Open With…").on_select(|s: &mut Ui| {
                    actions::open_with_dialog(s);
                    s.context_menu = None;
                }))
                .item(MenuItem::new("Properties").on_select({
                    let path = path.clone();
                    move |s: &mut Ui| {
                        actions::open_properties(s, path.clone());
                        s.context_menu = None;
                    }
                }))
                .separator()
                .item(MenuItem::new("Remove from Recent").on_select(|s: &mut Ui| {
                    actions::remove_recent(s);
                    s.context_menu = None;
                }));
        } else if in_trash {
            menu = menu
                .item(MenuItem::new("Restore").on_select(|s: &mut Ui| {
                    actions::restore_selection(s);
                    s.context_menu = None;
                }))
                .item(
                    MenuItem::new("Delete Permanently")
                        .danger(true)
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
                .item({
                    let mut item = MenuItem::new(open_label).on_select({
                        let path = path.clone();
                        move |s: &mut Ui| {
                            actions::open_entry(s, path.clone(), Default::default());
                            s.context_menu = None;
                        }
                    });
                    if icons_on {
                        item = item.icon(&icons::ENTER);
                    }
                    item
                })
                .item({
                    let mut item =
                        MenuItem::new("Quick Look")
                            .shortcut("Space")
                            .on_select(|s: &mut Ui| {
                                actions::open_glance(s);
                                s.context_menu = None;
                            });
                    if icons_on {
                        item = item.icon(&icons::OUTLINE_EYE);
                    }
                    item
                })
                .item(MenuItem::new("Open With…").on_select(|s: &mut Ui| {
                    actions::open_with_dialog(s);
                    s.context_menu = None;
                }))
                .item(MenuItem::new("Show in Containing Folder").on_select({
                    let path = path.clone();
                    move |s: &mut Ui| {
                        actions::go_to_entry(s, &path);
                        s.context_menu = None;
                    }
                }))
                .separator()
                .item(
                    MenuItem::new("Cut")
                        .shortcut("Ctrl+X")
                        .on_select_tx(|s: &mut Ui, tx| {
                            actions::copy_selection_tx(s, true, tx);
                            s.context_menu = None;
                        }),
                )
                .item(
                    MenuItem::new("Copy")
                        .shortcut("Ctrl+C")
                        .on_select_tx(|s: &mut Ui, tx| {
                            actions::copy_selection_tx(s, false, tx);
                            s.context_menu = None;
                        }),
                )
                .item(
                    MenuItem::new("Copy Path")
                        .shortcut("Ctrl+Alt+C")
                        .on_select_tx(|s: &mut Ui, tx| {
                            let text = actions::selected_paths(s)
                                .iter()
                                .map(|p| p.display().to_string())
                                .collect::<Vec<_>>()
                                .join("\n");
                            tx.copy(text);
                            s.context_menu = None;
                        }),
                )
                .item(MenuItem::new("Copy Name").on_select_tx(|s: &mut Ui, tx| {
                    let text = actions::selected_paths(s)
                        .iter()
                        .filter_map(|p| p.file_name())
                        .map(|n| n.to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join("\n");
                    tx.copy(text);
                    s.context_menu = None;
                }))
                .item(
                    MenuItem::new("Copy URI")
                        .shortcut("Ctrl+Alt+U")
                        .on_select_tx(|s: &mut Ui, tx| {
                            let text = actions::selected_paths(s)
                                .iter()
                                .map(|p| tally_core::location::file_uri(p))
                                .collect::<Vec<_>>()
                                .join("\n");
                            tx.copy(text);
                            s.context_menu = None;
                        }),
                )
                .separator()
                .item(
                    MenuItem::new("Rename")
                        .shortcut("F2")
                        .on_select(|s: &mut Ui| {
                            s.context_menu = None;
                            actions::start_rename(s);
                        }),
                )
                .item(MenuItem::new("Create Link").on_select(|s: &mut Ui| {
                    actions::create_link(s, false);
                    s.context_menu = None;
                }));
            if let Some(entry) = entry.as_ref() {
                let executable = !is_dir && entry.mode & 0o111 != 0;
                if executable {
                    menu = menu
                        .separator()
                        .item(MenuItem::new("Run as Program").on_select({
                            let path = path.clone();
                            move |s: &mut Ui| {
                                actions::run_program(s, path.clone(), false);
                                s.context_menu = None;
                            }
                        }))
                        .item(MenuItem::new("Run in Terminal").on_select({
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
                    .item(MenuItem::new("Extract Here").on_select(|s: &mut Ui| {
                        actions::extract_here(s);
                        s.context_menu = None;
                    }))
                    .item(MenuItem::new("Extract To…").on_select(|s: &mut Ui| {
                        actions::extract_to_dialog(s);
                        s.context_menu = None;
                    }));
            } else {
                menu = menu.item(MenuItem::new("Compress…").on_select(|s: &mut Ui| {
                    actions::compress_dialog(s);
                    s.context_menu = None;
                }));
            }
            menu =
                menu.separator()
                    .item(MenuItem::new("Move to Trash").shortcut("Delete").on_select(
                        |s: &mut Ui| {
                            actions::trash_selection(s);
                            s.context_menu = None;
                        },
                    ))
                    .item(
                        MenuItem::new("Delete Permanently")
                            .shortcut("Shift+Delete")
                            .danger(true)
                            .on_select(|s: &mut Ui| {
                                actions::delete_selection(s);
                                s.context_menu = None;
                            }),
                    )
                    .separator()
                    .item(
                        MenuItem::new("Properties")
                            .shortcut("Alt+Return")
                            .on_select({
                                let path = path.clone();
                                move |s: &mut Ui| {
                                    actions::open_properties(s, path.clone());
                                    s.context_menu = None;
                                }
                            }),
                    );
            if is_dir {
                menu = menu
                    .item(
                        MenuItem::new("Open in New Tab")
                            .shortcut("Ctrl+Return")
                            .on_select({
                                let path = path.clone();
                                move |s: &mut Ui| {
                                    actions::open_in_new_tab(
                                        s,
                                        tally_core::location::Location::local(path.clone()),
                                        false,
                                    );
                                    s.context_menu = None;
                                }
                            }),
                    )
                    .item(
                        MenuItem::new("Open in Split View")
                            .shortcut("Ctrl+Alt+Return")
                            .on_select({
                                let path = path.clone();
                                move |s: &mut Ui| {
                                    actions::open_in_other_pane(s, Location::local(path.clone()));
                                    s.context_menu = None;
                                }
                            }),
                    )
                    .item(
                        MenuItem::new("Open in New Window")
                            .shortcut("Shift+Return")
                            .on_select({
                                let path = path.clone();
                                move |s: &mut Ui| {
                                    actions::new_window(
                                        s,
                                        tally_core::location::Location::local(path.clone()),
                                    );
                                    s.context_menu = None;
                                }
                            }),
                    );
                let pinned = s
                    .bookmarks
                    .iter()
                    .any(|b| b.uri == tally_core::location::file_uri(&path));
                let label = if pinned {
                    "Unpin from Sidebar"
                } else {
                    "Pin to Sidebar"
                };
                menu = menu.item(MenuItem::new(label).on_select({
                    let path = path.clone();
                    move |s: &mut Ui| {
                        actions::toggle_pin(s, path.clone());
                        s.context_menu = None;
                    }
                }));
            }
            if is_dir {
                menu = menu.separator().item(
                    MenuItem::new("Open Terminal Here")
                        .shortcut("F4")
                        .on_select({
                            let path = path.clone();
                            move |s: &mut Ui| {
                                actions::open_terminal(s, path.clone());
                                s.context_menu = None;
                            }
                        }),
                );
            }
        }
    } else {
        menu = menu
            .item({
                let mut item = MenuItem::new("New Folder")
                    .shortcut("Ctrl+Shift+N")
                    .on_select(|s: &mut Ui| {
                        s.context_menu = None;
                        actions::new_folder(s);
                    });
                if icons_on {
                    item = item.icon(&icons::FOLDER_ADD_LEFT);
                }
                item
            })
            .item(
                MenuItem::new("New File")
                    .shortcut("Ctrl+Alt+N")
                    .on_select(|s: &mut Ui| {
                        s.context_menu = None;
                        actions::new_file(s);
                    }),
            )
            .item(
                MenuItem::new("Paste")
                    .shortcut("Ctrl+V")
                    .on_select(|s: &mut Ui| {
                        actions::paste(s);
                        s.context_menu = None;
                    }),
            )
            .separator()
            .item(
                MenuItem::new("Select All")
                    .shortcut("Ctrl+A")
                    .on_select(|s: &mut Ui| {
                        s.pane_mut().select_all();
                        s.context_menu = None;
                    }),
            )
            .item(
                MenuItem::new("Refresh")
                    .shortcut("F5")
                    .on_select(|s: &mut Ui| {
                        actions::refresh(s);
                        s.context_menu = None;
                    }),
            )
            .separator()
            .group_label("View")
            .item(
                MenuItem::new("Grid")
                    .shortcut("Ctrl+1")
                    .checked(matches!(s.pane().view, tally_core::config::ViewMode::Grid))
                    .on_select(|s: &mut Ui| {
                        actions::set_view(s, tally_core::config::ViewMode::Grid);
                        s.context_menu = None;
                    }),
            )
            .item(
                MenuItem::new("List")
                    .shortcut("Ctrl+2")
                    .checked(matches!(s.pane().view, tally_core::config::ViewMode::List))
                    .on_select(|s: &mut Ui| {
                        actions::set_view(s, tally_core::config::ViewMode::List);
                        s.context_menu = None;
                    }),
            )
            .item(
                MenuItem::new("Columns")
                    .shortcut("Ctrl+3")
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
                MenuItem::new("Name")
                    .checked(s.pane().sort.key == tally_core::entry::SortKey::Name)
                    .on_select(|s: &mut Ui| {
                        actions::sort_by(s, tally_core::entry::SortKey::Name);
                        s.context_menu = None;
                    }),
            )
            .item(
                MenuItem::new("Type")
                    .checked(s.pane().sort.key == tally_core::entry::SortKey::Type)
                    .on_select(|s: &mut Ui| {
                        actions::sort_by(s, tally_core::entry::SortKey::Type);
                        s.context_menu = None;
                    }),
            )
            .item(
                MenuItem::new("Size")
                    .checked(s.pane().sort.key == tally_core::entry::SortKey::Size)
                    .on_select(|s: &mut Ui| {
                        actions::sort_by(s, tally_core::entry::SortKey::Size);
                        s.context_menu = None;
                    }),
            )
            .item(
                MenuItem::new("Date Modified")
                    .checked(s.pane().sort.key == tally_core::entry::SortKey::Modified)
                    .on_select(|s: &mut Ui| {
                        actions::sort_by(s, tally_core::entry::SortKey::Modified);
                        s.context_menu = None;
                    }),
            )
            .separator()
            .item(
                MenuItem::new("Open Terminal Here")
                    .shortcut("F4")
                    .on_select(|s: &mut Ui| {
                        let location = s.pane().location.clone();
                        if let Some(path) = location.native_path() {
                            actions::open_terminal(s, path.to_path_buf());
                        }
                        s.context_menu = None;
                    }),
            )
            .item(MenuItem::new("Scripts…").on_select(|s: &mut Ui| {
                actions::open_scripts_dialog(s);
                s.context_menu = None;
            }))
            .separator()
            .item(
                MenuItem::new("Settings")
                    .shortcut("Ctrl+,")
                    .on_select(|s: &mut Ui| {
                        actions::show_settings(s, None);
                        s.context_menu = None;
                    }),
            );
        if s.pane().location.is_trash() {
            menu = menu.item(
                MenuItem::new("Empty Trash")
                    .danger(true)
                    .on_select(|s: &mut Ui| {
                        actions::empty_trash(s);
                        s.context_menu = None;
                    }),
            );
        }
        if s.pane().location.is_recent() {
            menu = menu.item(MenuItem::new("Clear Recent…").on_select(|s: &mut Ui| {
                actions::clear_recent(s);
                s.context_menu = None;
            }));
        }
        if s.pane().location.is_archive() {
            menu = menu
                .item(MenuItem::new("Extract All Here").on_select(|s: &mut Ui| {
                    actions::extract_here(s);
                    s.context_menu = None;
                }))
                .item(MenuItem::new("Extract All To…").on_select(|s: &mut Ui| {
                    actions::extract_to_dialog(s);
                    s.context_menu = None;
                }));
        }
    }
    menu.build(k, layer);
}
