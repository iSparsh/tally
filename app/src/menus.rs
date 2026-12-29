use std::path::PathBuf;

use crate::lucide;
use rune::{Align, El, Icon, PointerPress, Side, Tx, el};
use rune_kit::{
    Button, ButtonVariant, IconButton, IconButtonVariant, Kit, Menu, MenuEntry, MenuItem,
};

use tally_core::entry::{GroupKey, SortKey};
use tally_core::location::Location;
use tally_core::mounts::Drive;
use tally_core::nearby::tailscale::TailscalePeer;
use tally_core::plugins::{Bundled, SettingValue, bundled};

use crate::actions;
use crate::icons;
use crate::state::{FocusArea, Ui};

const FIELD_PARTS: [&str; 2] = ["value", "input"];
const DISCLOSURE_SIZE: f32 = 12.0;
const MENU_ICON_SIZE: f32 = 14.0;
const MENU_MIN_WIDTH: f32 = 220.0;
const CONTEXT_MENU_MIN_WIDTH: f32 = 232.0;
const POINT_OFFSET: f32 = 2.0;
const CONTEXT_MENU_ROOM: f32 = 288.0;
const MENU_PADDING_COMPACT: f32 = 4.0;
const MENU_PADDING: f32 = 8.0;
const POINT_SUFFIX: &str = "-point";
const SURFACE_SUFFIX: &str = "-menu";

#[derive(Default)]
pub struct Menus {
    pub main_open: bool,
    pub display_open: bool,
    pub sort_sub_open: bool,
    pub group_sub_open: bool,
}

fn menu_padding(s: &Ui) -> f32 {
    if s.services.config().appearance.compact_menus {
        MENU_PADDING_COMPACT
    } else {
        MENU_PADDING
    }
}

fn close_display_submenus(s: &mut Ui) {
    s.menus.sort_sub_open = false;
    s.menus.group_sub_open = false;
}

fn close_display(s: &mut Ui) {
    s.menus.display_open = false;
    close_display_submenus(s);
}

fn leave_display(s: &mut Ui, tx: &mut Tx) {
    close_display(s);
    crate::keys::back_to_pane(s, tx);
}

pub fn command_shortcut(s: &Ui, id: &str) -> Option<String> {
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

fn icon_spacer(k: &Kit) -> El {
    let size = k.text_size(MENU_ICON_SIZE);
    el().size(size, size)
}

fn with_icon(item: MenuItem, icons_on: bool, icon: &'static Icon) -> MenuItem {
    if icons_on { item.icon(icon) } else { item }
}

fn menu_item(k: &Kit, icons_on: bool, label: impl Into<String>) -> MenuItem {
    let label = label.into();
    let item = MenuItem::new(label.clone());
    if !icons_on {
        return item;
    }
    match icons::action(&label) {
        Some(icon) => item.icon(icon),
        None => item.lead(icon_spacer(k)),
    }
}

fn sort_item(icons_on: bool, key: SortKey) -> MenuItem {
    with_icon(MenuItem::new(key.label()), icons_on, icons::field(key))
}

pub struct ContextMenuState {
    pub point: PointerPress,
    pub target: Option<PathBuf>,
    pub drive: Option<Drive>,
    pub place: Option<Location>,
    pub tab: Option<usize>,
    pub tailnet: Option<TailnetTarget>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TailnetTarget {
    Section,
    Device(String),
}

pub fn display_trigger(s: &Ui, k: &Kit, layer: &mut Vec<El>, beside_switch: bool) -> El {
    let icons_on = s.services.config().appearance.context_menu_icons;
    let pane = s.pane();
    let disabled = pane.location.is_network();
    let open = s.menus.display_open && !disabled;
    let icon = if beside_switch {
        &lucide::ARROW_UP_DOWN
    } else {
        icons::view(pane.view)
    };
    let toggle = |s: &mut Ui| {
        if s.pane().location.is_network() {
            close_display(s);
            return;
        }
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
            .disabled(disabled)
            .on_press(toggle)
            .build(k)
            .press_scale(crate::view::PRESS_SCALE)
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
            .disabled(disabled)
            .on_press(toggle)
            .build(k)
            .press_scale(crate::view::PRESS_SCALE)
    };
    let mut menu = Menu::new("display-menu")
        .label("View, sort and group")
        .trigger(button)
        .open(open)
        .padding(menu_padding(s))
        .inner_border(0.0)
        .min_width(MENU_MIN_WIDTH)
        .on_close_tx(leave_display)
        .group_label("View");
    for (view, label, id) in [
        (tally_core::config::ViewMode::Grid, "Grid", "grid"),
        (tally_core::config::ViewMode::List, "List", "list"),
        (tally_core::config::ViewMode::Miller, "Columns", "miller"),
    ] {
        menu = menu.item(
            menu_item(k, icons_on, label)
                .command_shortcut(s, id)
                .checked(pane.view == view)
                .on_select(move |s: &mut Ui| {
                    actions::set_view(s, view);
                    close_display_submenus(s);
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
        let checked = pane.sorted_by(key);
        let badge = if checked {
            Some(if pane.sorting().is_some_and(|sort| sort.descending) {
                "Descending".to_string()
            } else {
                "Ascending".to_string()
            })
        } else {
            None
        };
        let label = crate::browser::column_label(pane, key);
        let mut item = with_icon(MenuItem::new(label), icons_on, icons::field(key))
            .checked(checked)
            .on_select_tx(move |s: &mut Ui, tx| {
                actions::sort_by(s, key);
                leave_display(s, tx);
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
            menu_item(k, icons_on, "Sort By")
                .submenu(sort_entries, sort_open)
                .on_submenu(|s: &mut Ui, open| s.menus.sort_sub_open = open),
        )
        .item(
            menu_item(k, icons_on, "Folders First")
                .checked(pane.sort.directories_first)
                .on_select(|s: &mut Ui| {
                    let value = !s.pane().sort.directories_first;
                    s.pane_mut().sort.directories_first = value;
                    s.pane_mut().rebuild_rows();
                    actions::persist_view(s);
                    close_display_submenus(s);
                }),
        )
        .item(
            menu_item(k, icons_on, "Hidden Last")
                .checked(pane.sort.hidden_last)
                .on_select(|s: &mut Ui| {
                    let value = !s.pane().sort.hidden_last;
                    s.pane_mut().sort.hidden_last = value;
                    s.pane_mut().rebuild_rows();
                    actions::persist_view(s);
                    close_display_submenus(s);
                }),
        );
    let mut group_entries = Vec::new();
    for key in [GroupKey::None, GroupKey::Type, GroupKey::Modified] {
        group_entries.push(MenuEntry::item(
            with_icon(MenuItem::new(key.label()), icons_on, icons::group(key))
                .checked(pane.group == key)
                .on_select_tx(move |s: &mut Ui, tx| {
                    actions::set_group(s, key);
                    leave_display(s, tx);
                }),
        ));
    }
    let group_open = s.menus.group_sub_open;
    menu = menu.item(
        menu_item(k, icons_on, "Group By")
            .submenu(group_entries, group_open)
            .on_submenu(|s: &mut Ui, open| s.menus.group_sub_open = open),
    );
    menu = menu
        .separator()
        .item(
            menu_item(k, icons_on, "Show Hidden Files")
                .command_shortcut(s, "hidden")
                .checked(pane.show_hidden)
                .on_select(|s: &mut Ui| {
                    actions::toggle_hidden(s);
                    close_display_submenus(s);
                }),
        )
        .item(
            menu_item(k, icons_on, "Show Preview")
                .checked(s.preview_open)
                .command_shortcut(s, "preview")
                .on_select(|s: &mut Ui| {
                    actions::toggle_preview(s);
                    close_display_submenus(s);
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
        .on_press(|s: &mut Ui| s.menus.main_open = !s.menus.main_open)
        .build(k)
        .press_scale(crate::view::PRESS_SCALE);
    let mut menu = Menu::new("main-menu")
        .label("Main menu")
        .trigger(button)
        .open(open)
        .padding(menu_padding(s))
        .inner_border(0.0)
        .min_width(MENU_MIN_WIDTH)
        .on_close_tx(|s: &mut Ui, tx: &mut Tx| {
            s.menus.main_open = false;
            crate::keys::back_to_pane(s, tx);
        });
    if s.chooser.is_none() {
        menu = menu
            .item(
                menu_item(k, icons_on, "New Tab")
                    .command_shortcut(s, "new-tab")
                    .on_select(|s: &mut Ui| {
                        let location = s.pane().location.clone();
                        s.add_tab(location);
                        s.menus.main_open = false;
                    }),
            )
            .item(
                menu_item(k, icons_on, "New Window")
                    .command_shortcut(s, "new-window")
                    .on_select(|s: &mut Ui| {
                        s.menus.main_open = false;
                        actions::new_window(s, s.pane().location.clone());
                    }),
            )
            .item(
                menu_item(k, icons_on, "Split View")
                    .command_shortcut(s, "split")
                    .on_select(|s: &mut Ui| {
                        s.toggle_split();
                        s.menus.main_open = false;
                    }),
            )
            .separator();
    } else {
        menu = menu
            .item(picker_command(s, k, "New Folder", "new-folder"))
            .separator();
    }
    menu = menu
        .item(
            menu_item(k, icons_on, "Search Files")
                .command_shortcut(s, "search")
                .on_select(|s: &mut Ui| {
                    s.search_open = true;
                    s.search_edit.focused = true;
                    s.focus = FocusArea::Search;
                    s.menus.main_open = false;
                }),
        )
        .item(
            menu_item(k, icons_on, "Go to Folder…")
                .command_shortcut(s, "goto")
                .on_select(|s: &mut Ui| {
                    crate::palette::open_folders(s);
                    s.menus.main_open = false;
                }),
        )
        .item(
            menu_item(k, icons_on, "Command Palette")
                .command_shortcut(s, "palette")
                .on_select(|s: &mut Ui| {
                    crate::palette::open(s);
                    s.menus.main_open = false;
                }),
        );
    if s.chooser.is_some() {
        return menu.build(k, layer);
    }
    menu = menu
        .separator()
        .item(
            menu_item(k, icons_on, "Undo")
                .command_shortcut(s, "undo")
                .on_select(|s: &mut Ui| {
                    actions::run_command(s, "undo");
                    s.menus.main_open = false;
                }),
        )
        .item(
            menu_item(k, icons_on, "Redo")
                .command_shortcut(s, "redo")
                .on_select(|s: &mut Ui| {
                    actions::run_command(s, "redo");
                    s.menus.main_open = false;
                }),
        )
        .item(
            menu_item(k, icons_on, "File Operations").on_select(|s: &mut Ui| {
                s.menus.main_open = false;
                actions::run_command(s, "operations");
            }),
        )
        .separator()
        .item(
            menu_item(k, icons_on, "Settings")
                .command_shortcut(s, "settings")
                .on_select(|s: &mut Ui| {
                    actions::show_settings(s, None);
                    s.menus.main_open = false;
                }),
        )
        .item(
            menu_item(k, icons_on, "Keyboard Shortcuts")
                .command_shortcut(s, "shortcuts")
                .on_select(|s: &mut Ui| {
                    actions::show_settings(s, Some(crate::settings::SHORTCUTS_TAB));
                    s.menus.main_open = false;
                }),
        )
        .separator()
        .item(
            menu_item(k, icons_on, "Quit Tally")
                .command_shortcut(s, "quit")
                .on_select(|s: &mut Ui| {
                    s.menus.main_open = false;
                    s.services.push_command(crate::services::AppCommand::Quit);
                }),
        );
    menu.build(k, layer)
}

type OpenAt = fn(&mut Ui, Location);

fn cancel_removal_item(k: &Kit, icons_on: bool, key: std::path::PathBuf) -> MenuItem {
    menu_item(k, icons_on, "Cancel Removal").on_select(move |s: &mut Ui| {
        s.context_menu = None;
        if !s.services.cancel_removal(&key) {
            actions::toast(s, "Removal already started", None);
        }
    })
}

fn roomy_point(point: PointerPress, window: f32) -> PointerPress {
    let point = PointerPress {
        x: point.x.min(window - MENU_PADDING - POINT_OFFSET).max(0.0),
        ..point
    };
    let right = window - CONTEXT_MENU_ROOM;
    if point.x <= right || point.x >= CONTEXT_MENU_ROOM {
        return point;
    }
    PointerPress {
        x: right.max(0.0),
        ..point
    }
}

fn open_at_point(menu: Menu, k: &Kit, layer: &mut Vec<El>) {
    let start = layer.len();
    menu.build(k, layer);
    let Some(point) = layer[start..].iter().find_map(|part| {
        part.key_ref()?
            .strip_suffix(POINT_SUFFIX)
            .map(str::to_owned)
    }) else {
        return;
    };
    let surface = format!("{point}{SURFACE_SUFFIX}");
    if let Some(part) = layer[start..]
        .iter_mut()
        .find(|part| part.key_ref() == Some(&surface))
    {
        *part = std::mem::replace(part, el()).anchored_fit(
            format!("{point}{POINT_SUFFIX}"),
            Side::Right,
            Align::Start,
            0.0,
        );
    }
}

pub fn open_field_menu(s: &mut Ui, request: rune::FieldMenuRequest, _: &mut Tx) {
    s.field_menu = Some(request);
}

pub fn close_field_menu(s: &mut Ui, tx: &mut Tx) {
    s.field_menu = None;
    tx.resolve_field_menu(None);
}

pub fn field_menu(s: &Ui, k: &Kit, layer: &mut Vec<El>) {
    let Some(request) = &s.field_menu else {
        return;
    };
    let icons_on = s.services.config().appearance.context_menu_icons;
    let point = roomy_point(request.point(), s.window_size[0]);
    let mut menu = Menu::new("field-menu")
        .label("Text actions")
        .open(true)
        .at(point.x + POINT_OFFSET, point.y + POINT_OFFSET)
        .padding(menu_padding(s))
        .min_width(CONTEXT_MENU_MIN_WIDTH)
        .inner_border(0.0)
        .on_close_tx(close_field_menu);
    if let Some(key) = request
        .field_path()
        .rsplit('/')
        .find(|part| !FIELD_PARTS.contains(part) && !part.starts_with('#'))
    {
        menu = menu.focus_return(key);
    }
    for entry in request.menu().entries() {
        menu = match entry {
            rune::PopupEntry::Item(item) => {
                let id = item.id().to_owned();
                let mut row = menu_item(k, icons_on, item.title())
                    .disabled(!item.is_enabled())
                    .on_select_tx(move |s: &mut Ui, tx: &mut Tx| {
                        s.field_menu = None;
                        tx.resolve_field_menu(Some(&id));
                    });
                if let Some(chord) = field_shortcut(item.id()) {
                    row = row.shortcut(chord);
                }
                menu.item(row)
            }
            rune::PopupEntry::Separator => menu.separator(),
            _ => menu,
        };
    }
    open_at_point(menu, k, layer);
}

fn field_shortcut(id: &str) -> Option<&'static str> {
    Some(match id {
        "cut" => "Ctrl+X",
        "copy" => "Ctrl+C",
        "paste" => "Ctrl+V",
        "select-all" => "Ctrl+A",
        _ => return None,
    })
}

fn open_items(s: &Ui, mut menu: Menu, k: &Kit, icons_on: bool, place: &Location) -> Menu {
    if s.chooser.is_some() {
        return menu;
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
        menu = menu.item(menu_item(k, icons_on, label).on_select(move |s: &mut Ui| {
            s.context_menu = None;
            open(s, at.clone());
        }));
    }
    menu
}

fn place_menu(s: &Ui, k: &Kit, layer: &mut Vec<El>, point: PointerPress, place: Location) {
    let icons_on = s.services.config().appearance.context_menu_icons;
    let mut menu = Menu::new("place-menu")
        .label("Folder actions")
        .open(true)
        .at(point.x + POINT_OFFSET, point.y + POINT_OFFSET)
        .padding(menu_padding(s))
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
        let menu = menu.item(cancel_removal_item(k, icons_on, uri.into()));
        open_at_point(menu, k, layer);
        return;
    }
    let at = place.clone();
    menu = menu.item(menu_item(k, icons_on, "Open").on_select(move |s: &mut Ui| {
        s.context_menu = None;
        s.navigate(at.clone());
    }));
    menu = open_items(s, menu, k, icons_on, &place);
    if actions::is_pinned(s, &place) {
        let pinned = place.clone();
        menu = menu
            .separator()
            .item(
                menu_item(k, icons_on, "Unpin from Sidebar").on_select(move |s: &mut Ui| {
                    s.context_menu = None;
                    actions::toggle_pin(s, pinned.clone());
                }),
            );
    } else if let Some(path) = place
        .native_path()
        .filter(|path| path.parent().is_some() && !s.places.iter().any(|(_, known)| known == path))
    {
        let path = Location::local(path);
        menu = menu
            .separator()
            .item(
                menu_item(k, icons_on, "Pin to Sidebar").on_select(move |s: &mut Ui| {
                    s.context_menu = None;
                    actions::toggle_pin(s, path.clone());
                }),
            );
    }
    if place.is_trash() {
        menu = menu.separator().item(
            menu_item(k, icons_on, "Empty Trash")
                .danger(true)
                .on_select(|s: &mut Ui| {
                    s.context_menu = None;
                    actions::empty_trash(s);
                }),
        );
    }
    open_at_point(menu, k, layer);
}

fn tailnet_menu(s: &Ui, k: &Kit, layer: &mut Vec<El>, point: PointerPress, target: TailnetTarget) {
    let icons_on = s.services.config().appearance.context_menu_icons;
    let mut menu = Menu::new("tailnet-menu")
        .label("Device actions")
        .open(true)
        .at(point.x + POINT_OFFSET, point.y + POINT_OFFSET)
        .padding(menu_padding(s))
        .min_width(CONTEXT_MENU_MIN_WIDTH)
        .inner_border(0.0)
        .on_close_tx(|s: &mut Ui, tx: &mut Tx| {
            s.context_menu = None;
            s.focus = FocusArea::View;
            tx.blur();
        });
    let item = |label: &str, run: fn(&mut Ui, TailscalePeer, &mut Tx), peer: &TailscalePeer| {
        let peer = peer.clone();
        menu_item(k, icons_on, label).on_select_tx(move |s: &mut Ui, tx: &mut Tx| {
            s.context_menu = None;
            run(s, peer.clone(), tx);
        })
    };
    if let TailnetTarget::Device(id) = &target {
        let Some(peer) = s.nearby.tailnet_device(id).cloned() else {
            return;
        };
        if peer.online && !peer.is_mobile {
            menu = menu.item(item(
                "Open",
                |s, peer, _| crate::nearby::open_device(s, &peer),
                &peer,
            ));
            if let Some(place) = crate::nearby::device_place(s, &peer) {
                menu = open_items(s, menu, k, icons_on, &place);
                let pinned = actions::is_pinned(s, &place);
                menu = menu.item(item("Open Terminal", crate::nearby::device_terminal, &peer));
                menu = menu.separator().item(
                    menu_item(
                        k,
                        icons_on,
                        if pinned {
                            "Unpin from Sidebar"
                        } else {
                            "Pin to Sidebar"
                        },
                    )
                    .on_select(move |s: &mut Ui| {
                        s.context_menu = None;
                        actions::toggle_pin(s, place.clone());
                    }),
                );
            }
        }
        if peer.can_taildrop {
            menu = menu.item(item(
                "Send Files…",
                |s, peer, _| {
                    crate::nearby::open_send_files_dialog(
                        s,
                        crate::nearby::DeviceSendTarget::Tailscale(peer),
                    );
                },
                &peer,
            ));
        }
        menu = menu
            .separator()
            .item(item(
                "Copy Address",
                |_, peer, tx| tx.copy(peer.address().to_owned()),
                &peer,
            ))
            .item(item("Copy Name", |_, peer, tx| tx.copy(peer.host), &peer))
            .separator();
    }
    menu = menu.item(menu_item(k, icons_on, "Refresh").on_select(|s: &mut Ui| {
        s.context_menu = None;
        s.services.refresh_tailscale(s.id);
    }));
    if target == TailnetTarget::Section {
        menu = menu.item(
            menu_item(k, icons_on, "Hide Section").on_select(|s: &mut Ui| {
                s.context_menu = None;
                s.services.set_plugin_setting(
                    Bundled::Tailscale.id(),
                    bundled::SIDEBAR,
                    SettingValue::Bool(false),
                );
            }),
        );
    }
    menu = menu.item(
        menu_item(k, icons_on, "Tailscale Settings").on_select(|s: &mut Ui| {
            s.context_menu = None;
            crate::settings::open_plugin(s, Bundled::Tailscale);
        }),
    );
    if target == TailnetTarget::Section && s.nearby.tailscale.is_ready() {
        menu = menu
            .separator()
            .item(
                menu_item(k, icons_on, "Disconnect Tailscale").on_select(|s: &mut Ui| {
                    s.context_menu = None;
                    crate::bundled::ask(s, crate::services::TailscaleAsk::Disconnect);
                }),
            );
    }
    open_at_point(menu, k, layer);
}

fn tab_menu(s: &Ui, k: &Kit, layer: &mut Vec<El>, point: PointerPress, tab: usize) {
    let Some(model) = s.tabs.get(tab) else {
        return;
    };
    let icons_on = s.services.config().appearance.context_menu_icons;
    let single_window = s.services.config().general.single_window;
    let split = model.panes.len() > 1;
    let several = s.tabs.len() > 1;
    let mut menu = Menu::new("tab-menu")
        .label("Tab actions")
        .open(true)
        .at(point.x + POINT_OFFSET, point.y + POINT_OFFSET)
        .padding(menu_padding(s))
        .min_width(CONTEXT_MENU_MIN_WIDTH)
        .inner_border(0.0)
        .on_close_tx(|s: &mut Ui, tx: &mut Tx| {
            s.context_menu = None;
            s.focus = FocusArea::View;
            tx.blur();
        });
    menu = menu.item(
        menu_item(k, icons_on, if split { "Unsplit" } else { "Split View" })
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
                menu_item(k, icons_on, "Swap Panes").on_select(move |s: &mut Ui| {
                    s.context_menu = None;
                    s.swap_panes(tab);
                }),
            )
            .item(
                menu_item(k, icons_on, "Move Right Pane to New Tab").on_select(
                    move |s: &mut Ui| {
                        s.context_menu = None;
                        s.move_pane_to_new_tab(tab, 1, tab + 1);
                    },
                ),
            );
    }
    if several && !single_window {
        menu = menu
            .separator()
            .item(
                menu_item(k, icons_on, "Move to New Window").on_select(move |s: &mut Ui| {
                    s.context_menu = None;
                    crate::tabs::move_tab_to_window(s, tab);
                }),
            );
    }
    if several {
        menu = menu.separator().item(
            menu_item(k, icons_on, "Close Tab")
                .command_shortcut(s, "close-tab")
                .on_select(move |s: &mut Ui| {
                    s.context_menu = None;
                    s.close_tab(tab);
                }),
        );
    }
    open_at_point(menu, k, layer);
}

fn drive_menu(s: &Ui, k: &Kit, layer: &mut Vec<El>, point: PointerPress, drive: Drive) {
    let icons_on = s.services.config().appearance.context_menu_icons;
    let locked = drive.locked();
    let mut menu = Menu::new("drive-menu")
        .label("Drive actions")
        .open(true)
        .at(point.x + POINT_OFFSET, point.y + POINT_OFFSET)
        .padding(menu_padding(s))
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
        let menu = menu.item(cancel_removal_item(k, icons_on, key.to_owned()));
        open_at_point(menu, k, layer);
        return;
    }
    let open_label = if locked {
        "Unlock"
    } else if drive.mounted() {
        "Open"
    } else {
        "Mount"
    };
    menu = menu.item(menu_item(k, icons_on, open_label).on_select({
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
        menu = open_items(s, menu, k, icons_on, &location);
    }
    if let Some(uri) = drive.root_uri().filter(|_| drive.can_disconnect()) {
        let uri = uri.to_owned();
        menu = menu
            .separator()
            .item(
                menu_item(k, icons_on, "Disconnect").on_select(move |s: &mut Ui| {
                    s.context_menu = None;
                    crate::sidebar::disconnect(s, uri.clone());
                }),
            );
    }
    if drive.can_unmount() || drive.can_eject() {
        menu = menu.separator();
    }
    if drive.can_unmount() {
        menu = menu.item(menu_item(k, icons_on, "Unmount").on_select({
            let drive = drive.clone();
            move |s: &mut Ui| {
                s.context_menu = None;
                actions::unmount_drive(s, drive.clone());
            }
        }));
    }
    if drive.can_eject() {
        menu = menu.item(
            menu_item(k, icons_on, "Eject").on_select(move |s: &mut Ui| {
                s.context_menu = None;
                actions::request_eject(s, drive.clone());
            }),
        );
    }
    open_at_point(menu, k, layer);
}

fn copy_as_items(k: &Kit, icons_on: bool) -> Vec<MenuItem> {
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
        menu_item(k, icons_on, "Copy Path")
            .shortcut("Ctrl+Alt+C")
            .on_select_tx(move |s: &mut Ui, tx| copy(s, tx, |p| Some(p.display().to_string()))),
        menu_item(k, icons_on, "Copy Name").on_select_tx(move |s: &mut Ui, tx| {
            copy(s, tx, |p| {
                p.file_name().map(|n| n.to_string_lossy().into_owned())
            })
        }),
        menu_item(k, icons_on, "Copy URI")
            .shortcut("Ctrl+Alt+U")
            .on_select_tx(move |s: &mut Ui, tx| {
                copy(s, tx, |p| Some(tally_core::location::file_uri(p)))
            }),
    ]
}

fn picker_command(s: &Ui, k: &Kit, label: &str, id: &'static str) -> MenuItem {
    let icons_on = s.services.config().appearance.context_menu_icons;
    menu_item(k, icons_on, label)
        .command_shortcut(s, id)
        .disabled(!actions::command_allowed(s, id))
        .on_select(move |s: &mut Ui| {
            s.menus.main_open = false;
            s.context_menu = None;
            actions::run_command(s, id);
        })
}

fn picker_items(s: &Ui, k: &Kit, menu: Menu, target: Option<std::path::PathBuf>) -> Menu {
    let icons_on = s.services.config().appearance.context_menu_icons;
    let command = |label: &str, id: &'static str| picker_command(s, k, label, id);
    let Some(path) = target else {
        let menu = menu.item(command("New Folder", "new-folder"));
        let menu = if s.pane().single {
            menu
        } else {
            menu.item(command("Select All", "select-all"))
        };
        return menu.item(command("Refresh", "refresh"));
    };
    let mut menu = menu
        .item(
            menu_item(k, icons_on, "Open")
                .command_shortcut(s, "open")
                .on_select({
                    let path = path.clone();
                    move |s: &mut Ui| {
                        s.context_menu = None;
                        actions::open_entry(s, path.clone(), Default::default());
                    }
                }),
        )
        .item(command("Quick Look", "glance"));
    if path.parent() != s.pane().location.native_path() {
        menu = menu.item(
            menu_item(k, icons_on, "Show in Containing Folder").on_select(move |s: &mut Ui| {
                s.context_menu = None;
                actions::go_to_entry(s, &path);
            }),
        );
    }
    menu.separator()
        .item(command("Rename", "rename"))
        .item(command("Properties", "properties"))
        .separator()
        .item(command("Move to Trash", "trash"))
}

pub fn context_menu(s: &Ui, k: &Kit, layer: &mut Vec<El>) {
    let icons_on = s.services.config().appearance.context_menu_icons;
    let Some(context) = &s.context_menu else {
        return;
    };
    let point = roomy_point(context.point, s.window_size[0]);
    if let Some(tab) = context.tab {
        tab_menu(s, k, layer, point, tab);
        return;
    }
    if let Some(drive) = context.drive.clone() {
        drive_menu(s, k, layer, point, drive);
        return;
    }
    if let Some(target) = context.tailnet.clone() {
        tailnet_menu(s, k, layer, point, target);
        return;
    }
    if let Some(place) = context.place.clone() {
        place_menu(s, k, layer, point, place);
        return;
    }
    let target = context.target.clone();
    let mut menu = Menu::new("context-menu")
        .label(if target.is_some() {
            "File actions"
        } else {
            "Folder actions"
        })
        .open(true)
        .at(point.x + POINT_OFFSET, point.y + POINT_OFFSET)
        .padding(menu_padding(s))
        .min_width(CONTEXT_MENU_MIN_WIDTH)
        .inner_border(0.0)
        .on_close_tx(|s: &mut Ui, tx: &mut Tx| {
            s.context_menu = None;
            s.focus = FocusArea::View;
            tx.blur();
        });
    if s.chooser.is_some() {
        open_at_point(picker_items(s, k, menu, target), k, layer);
        return;
    }
    if let Some(path) = target.clone() {
        let entry = s.pane().entry(&path).cloned();
        let is_dir = entry.as_ref().is_some_and(|e| e.is_dir_like());
        let is_archive = entry
            .as_ref()
            .is_some_and(|e| tally_core::archive::format_for(&e.path()).is_some());
        let in_trash = s.pane().location.is_trash();
        if s.pane().location.is_recent() {
            menu = menu
                .item(
                    menu_item(k, icons_on, "Open")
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
                    menu_item(k, icons_on, "Quick Look")
                        .command_shortcut(s, "glance")
                        .on_select(|s: &mut Ui| {
                            actions::open_glance(s);
                            s.context_menu = None;
                        }),
                )
                .item(
                    menu_item(k, icons_on, "Open With…")
                        .command_shortcut(s, "open-with")
                        .on_select(|s: &mut Ui| {
                            actions::open_with_dialog(s);
                            s.context_menu = None;
                        }),
                )
                .item(
                    menu_item(k, icons_on, "Show in Containing Folder").on_select({
                        let path = path.clone();
                        move |s: &mut Ui| {
                            actions::go_to_entry(s, &path);
                            s.context_menu = None;
                        }
                    }),
                )
                .separator()
                .item(
                    menu_item(k, icons_on, "Properties")
                        .command_shortcut(s, "properties")
                        .on_select({
                            let path = path.clone();
                            move |s: &mut Ui| {
                                actions::open_properties(s, path.clone());
                                s.context_menu = None;
                            }
                        }),
                )
                .separator()
                .item(
                    menu_item(k, icons_on, "Remove from Recent").on_select(|s: &mut Ui| {
                        actions::remove_recent(s);
                        s.context_menu = None;
                    }),
                );
        } else if in_trash {
            menu = menu
                .item(menu_item(k, icons_on, "Restore").on_select(|s: &mut Ui| {
                    actions::restore_selection(s);
                    s.context_menu = None;
                }))
                .item(
                    menu_item(k, icons_on, "Delete Permanently")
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
                    menu_item(k, icons_on, open_label)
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
                    menu_item(k, icons_on, "Quick Look")
                        .command_shortcut(s, "glance")
                        .on_select(|s: &mut Ui| {
                            actions::open_glance(s);
                            s.context_menu = None;
                        }),
                );
            menu = menu.item(
                menu_item(k, icons_on, "Open With…")
                    .command_shortcut(s, "open-with")
                    .on_select(|s: &mut Ui| {
                        actions::open_with_dialog(s);
                        s.context_menu = None;
                    }),
            );
            if let Some(folder) = entry
                .as_ref()
                .and_then(|e| actions::folder_location(&s.pane().location, e))
            {
                menu = menu
                    .item(
                        menu_item(k, icons_on, "Open in New Tab")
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
                        menu_item(k, icons_on, "Open in Split View")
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
                        menu_item(k, icons_on, "Open in New Window")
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
                menu = menu.item(
                    menu_item(k, icons_on, "Show in Containing Folder").on_select({
                        let path = path.clone();
                        move |s: &mut Ui| {
                            actions::go_to_entry(s, &path);
                            s.context_menu = None;
                        }
                    }),
                );
            }
            menu = menu
                .separator()
                .item(
                    menu_item(k, icons_on, "Cut")
                        .command_shortcut(s, "cut")
                        .on_select_tx(|s: &mut Ui, tx| {
                            actions::copy_selection_tx(s, true, tx);
                            s.context_menu = None;
                        }),
                )
                .item(
                    menu_item(k, icons_on, "Copy")
                        .command_shortcut(s, "copy")
                        .on_select_tx(|s: &mut Ui, tx| {
                            actions::copy_selection_tx(s, false, tx);
                            s.context_menu = None;
                        }),
                );
            menu = menu.item(
                menu_item(k, icons_on, "Move To…")
                    .command_shortcut(s, "move-to")
                    .on_select(|s: &mut Ui| {
                        s.context_menu = None;
                        actions::start_move(s);
                    }),
            );
            let inside_archive = s.pane().location.is_archive();
            for item in copy_as_items(k, icons_on) {
                menu = menu.item(item);
            }
            menu = menu
                .separator()
                .item(
                    menu_item(k, icons_on, "Rename")
                        .command_shortcut(s, "rename")
                        .on_select(|s: &mut Ui| {
                            s.context_menu = None;
                            actions::start_rename(s);
                        }),
                )
                .item(
                    menu_item(k, icons_on, "Create Link")
                        .disabled(!actions::command_allowed(s, "rename"))
                        .on_select(|s: &mut Ui| {
                            actions::create_link(s, false);
                            s.context_menu = None;
                        }),
                );
            if let Some(entry) = entry.as_ref() {
                let executable =
                    !is_dir && entry.link_problem().is_none() && entry.mode & 0o111 != 0;
                if executable {
                    menu = menu
                        .separator()
                        .item(menu_item(k, icons_on, "Run as Program").on_select({
                            let path = path.clone();
                            move |s: &mut Ui| {
                                actions::run_program(s, path.clone(), false);
                                s.context_menu = None;
                            }
                        }))
                        .item(menu_item(k, icons_on, "Run in Terminal").on_select({
                            let path = path.clone();
                            move |s: &mut Ui| {
                                actions::run_program(s, path.clone(), true);
                                s.context_menu = None;
                            }
                        }));
                }
            }
            if is_archive || inside_archive {
                menu = menu
                    .item(
                        menu_item(k, icons_on, "Extract Here")
                            .command_shortcut(s, "extract-here")
                            .on_select(|s: &mut Ui| {
                                actions::extract_here(s);
                                s.context_menu = None;
                            }),
                    )
                    .item(
                        menu_item(k, icons_on, "Extract To…")
                            .command_shortcut(s, "extract-to")
                            .on_select(|s: &mut Ui| {
                                actions::extract_to_dialog(s);
                                s.context_menu = None;
                            }),
                    );
            } else {
                menu = menu.item(
                    menu_item(k, icons_on, "Compress…")
                        .command_shortcut(s, "compress")
                        .on_select(|s: &mut Ui| {
                            actions::compress_dialog(s);
                            s.context_menu = None;
                        }),
                );
            }
            if !inside_archive && s.pane().location.native_path().is_some() {
                menu = menu.item(
                    menu_item(k, icons_on, "Send To…")
                        .command_shortcut(s, "send-to")
                        .on_select(|s: &mut Ui| {
                            crate::nearby::open_send_picker_for_selection(s);
                            s.context_menu = None;
                        }),
                );
            }
            if is_dir && !inside_archive {
                let label = if actions::is_pinned(s, &Location::local(path.clone())) {
                    "Unpin from Sidebar"
                } else {
                    "Pin to Sidebar"
                };
                menu = menu.item(menu_item(k, icons_on, label).on_select({
                    let path = path.clone();
                    move |s: &mut Ui| {
                        actions::toggle_pin(s, Location::local(path.clone()));
                        s.context_menu = None;
                    }
                }));
            }
            if is_dir && !inside_archive {
                menu = menu.separator().item(
                    menu_item(k, icons_on, "Open Terminal Here")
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
            if s.pane().location.native_path().is_some() {
                let matched = crate::plugins::matching_menu_actions(
                    s,
                    tally_core::plugins::MenuSurface::File,
                );
                if !matched.is_empty() {
                    menu = menu.separator();
                    for action in matched.iter().take(crate::plugins::INLINE_MENU_LIMIT) {
                        let plugin_id = action.plugin_id.clone();
                        let action_id = action.action_id.clone();
                        let mut item =
                            with_icon(MenuItem::new(action.label.clone()), icons_on, action.icon);
                        if let Some(shortcut) = command_shortcut(s, &action.full_id) {
                            item = item.shortcut(shortcut);
                        }
                        menu = menu.item(item.on_select(move |s: &mut Ui| {
                            s.context_menu = None;
                            crate::plugins::invoke_action(
                                s,
                                &plugin_id,
                                &action_id,
                                tally_core::plugins::MenuSurface::File,
                                None,
                            );
                        }));
                    }
                    if matched.len() > crate::plugins::INLINE_MENU_LIMIT {
                        menu = menu.item(menu_item(k, icons_on, "Plugins…").on_select(
                            |s: &mut Ui| {
                                s.context_menu = None;
                                crate::palette::open_plugins(s);
                            },
                        ));
                    }
                }
            }
            menu = menu.separator().item(
                menu_item(k, icons_on, "Properties")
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
                    menu_item(k, icons_on, "Move to Trash")
                        .command_shortcut(s, "trash")
                        .on_select(|s: &mut Ui| {
                            actions::trash_selection(s);
                            s.context_menu = None;
                        }),
                )
                .item(
                    menu_item(k, icons_on, "Delete Permanently")
                        .danger(true)
                        .command_shortcut(s, "delete")
                        .on_select(|s: &mut Ui| {
                            actions::delete_selection(s);
                            s.context_menu = None;
                        }),
                );
        }
    } else {
        let native = s.pane().location.is_native();
        let pastes = s.pane().location.transfer_destination().is_some();
        if native {
            menu = menu
                .item(
                    menu_item(k, icons_on, "New Folder")
                        .command_shortcut(s, "new-folder")
                        .on_select(|s: &mut Ui| {
                            s.context_menu = None;
                            actions::new_folder(s);
                        }),
                )
                .item(
                    menu_item(k, icons_on, "New File")
                        .command_shortcut(s, "new-file")
                        .on_select(|s: &mut Ui| {
                            s.context_menu = None;
                            actions::new_file(s);
                        }),
                );
            if !s.templates.is_empty() {
                menu = menu.separator();
            }
            for template in &s.templates {
                let name = template.file_name().unwrap_or_default();
                let item = MenuItem::new(name.to_string_lossy().into_owned());
                let template = template.clone();
                menu = menu.item(with_icon(item, icons_on, &lucide::FILE_TEXT).on_select(
                    move |s: &mut Ui| {
                        s.context_menu = None;
                        actions::new_from_template(s, template.clone());
                    },
                ));
            }
            if !s.templates.is_empty() {
                menu = menu.separator();
            }
        }
        if pastes {
            menu = menu.item(
                menu_item(k, icons_on, "Paste")
                    .command_shortcut(s, "paste")
                    .on_select_tx(|s: &mut Ui, tx| {
                        crate::clipboard::paste(s, tx);
                        s.context_menu = None;
                    }),
            );
        }
        if native || pastes {
            menu = menu.separator();
        }
        menu = menu
            .item(
                menu_item(k, icons_on, "Select All")
                    .command_shortcut(s, "select-all")
                    .on_select(|s: &mut Ui| {
                        s.pane_mut().select_all();
                        s.context_menu = None;
                    }),
            )
            .item(
                menu_item(k, icons_on, "Refresh")
                    .command_shortcut(s, "refresh")
                    .on_select(|s: &mut Ui| {
                        actions::refresh(s);
                        s.context_menu = None;
                    }),
            )
            .separator()
            .group_label("View")
            .item(
                menu_item(k, icons_on, "Grid")
                    .command_shortcut(s, "grid")
                    .checked(matches!(s.pane().view, tally_core::config::ViewMode::Grid))
                    .on_select(|s: &mut Ui| {
                        actions::set_view(s, tally_core::config::ViewMode::Grid);
                        s.context_menu = None;
                    }),
            )
            .item(
                menu_item(k, icons_on, "List")
                    .command_shortcut(s, "list")
                    .checked(matches!(s.pane().view, tally_core::config::ViewMode::List))
                    .on_select(|s: &mut Ui| {
                        actions::set_view(s, tally_core::config::ViewMode::List);
                        s.context_menu = None;
                    }),
            )
            .item(
                menu_item(k, icons_on, "Columns")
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
                sort_item(icons_on, tally_core::entry::SortKey::Name)
                    .checked(s.pane().sorted_by(tally_core::entry::SortKey::Name))
                    .on_select(|s: &mut Ui| {
                        actions::sort_by(s, tally_core::entry::SortKey::Name);
                        s.context_menu = None;
                    }),
            )
            .item(
                sort_item(icons_on, tally_core::entry::SortKey::Type)
                    .checked(s.pane().sorted_by(tally_core::entry::SortKey::Type))
                    .on_select(|s: &mut Ui| {
                        actions::sort_by(s, tally_core::entry::SortKey::Type);
                        s.context_menu = None;
                    }),
            )
            .item(
                sort_item(icons_on, tally_core::entry::SortKey::Size)
                    .checked(s.pane().sorted_by(tally_core::entry::SortKey::Size))
                    .on_select(|s: &mut Ui| {
                        actions::sort_by(s, tally_core::entry::SortKey::Size);
                        s.context_menu = None;
                    }),
            )
            .item(
                sort_item(icons_on, tally_core::entry::SortKey::Modified)
                    .checked(s.pane().sorted_by(tally_core::entry::SortKey::Modified))
                    .on_select(|s: &mut Ui| {
                        actions::sort_by(s, tally_core::entry::SortKey::Modified);
                        s.context_menu = None;
                    }),
            )
            .separator();
        if native {
            menu = menu.item(
                menu_item(k, icons_on, "Open Terminal Here")
                    .command_shortcut(s, "open-terminal")
                    .on_select(|s: &mut Ui| {
                        let location = s.pane().location.clone();
                        if let Some(path) = location.native_path() {
                            actions::open_terminal(s, path.to_path_buf());
                        }
                        s.context_menu = None;
                    }),
            );
        }
        if native {
            let matched = crate::plugins::matching_menu_actions(
                s,
                tally_core::plugins::MenuSurface::Background,
            );
            if !matched.is_empty() {
                for action in matched.iter().take(crate::plugins::INLINE_MENU_LIMIT) {
                    let plugin_id = action.plugin_id.clone();
                    let action_id = action.action_id.clone();
                    let mut item =
                        with_icon(MenuItem::new(action.label.clone()), icons_on, action.icon);
                    if let Some(shortcut) = command_shortcut(s, &action.full_id) {
                        item = item.shortcut(shortcut);
                    }
                    menu = menu.item(item.on_select(move |s: &mut Ui| {
                        s.context_menu = None;
                        crate::plugins::invoke_action(
                            s,
                            &plugin_id,
                            &action_id,
                            tally_core::plugins::MenuSurface::Background,
                            None,
                        );
                    }));
                }
                if matched.len() > crate::plugins::INLINE_MENU_LIMIT {
                    menu = menu.item(menu_item(k, icons_on, "Plugins…").on_select(|s: &mut Ui| {
                        s.context_menu = None;
                        crate::palette::open_plugins(s);
                    }));
                }
            }
            menu = menu.separator();
        }
        menu = menu.item(
            menu_item(k, icons_on, "Settings")
                .command_shortcut(s, "settings")
                .on_select(|s: &mut Ui| {
                    actions::show_settings(s, None);
                    s.context_menu = None;
                }),
        );
        if s.pane().location.is_trash() && !s.pane().entries.is_empty() {
            menu = menu.item(
                menu_item(k, icons_on, "Empty Trash")
                    .danger(true)
                    .on_select(|s: &mut Ui| {
                        actions::empty_trash(s);
                        s.context_menu = None;
                    }),
            );
        }
        if s.pane().location.is_recent() {
            menu = menu.item(
                menu_item(k, icons_on, "Clear Recent…").on_select(|s: &mut Ui| {
                    s.dialog = Some(crate::state::Dialog::ClearRecent);
                    s.context_menu = None;
                }),
            );
        }
        if s.pane().location.is_archive() {
            menu = menu
                .item(
                    menu_item(k, icons_on, "Extract All Here").on_select(|s: &mut Ui| {
                        actions::extract_all_here(s);
                        s.context_menu = None;
                    }),
                )
                .item(
                    menu_item(k, icons_on, "Extract All To…").on_select(|s: &mut Ui| {
                        actions::extract_all_to_dialog(s);
                        s.context_menu = None;
                    }),
                );
        }
    }
    open_at_point(menu, k, layer);
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    fn test_runtime(tmp: &tempfile::TempDir) -> Runtime<Ui> {
        let mut ui = Ui::new(Some(Location::local(tmp.path().to_path_buf())), None);
        ui.sidebar_open = true;
        ui.window_size = [1280.0, 800.0];
        ui.last_frame_size = [1280.0, 800.0];
        Runtime::new(ui, crate::view::view, (1280.0, 800.0), Env::new(true, 1.0))
    }

    fn label_xs(rt: &Runtime<Ui>, menu_prefix: &str) -> Vec<(String, f32)> {
        let mut out = Vec::new();
        for item in rt
            .elements()
            .into_iter()
            .filter(|e| e.role == "menuitem" || e.role == "menuitemcheckbox")
            .filter(|e| e.path.contains(menu_prefix))
        {
            let Some(name) = item.label.clone() else {
                continue;
            };
            let prefix = format!("{}/", item.path);
            if let Some(label_node) = rt
                .elements()
                .into_iter()
                .find(|e| e.path.starts_with(&prefix) && e.text.as_deref() == Some(name.as_str()))
            {
                out.push((name, label_node.rect[0]));
            }
        }
        out
    }

    fn find_a11y<'a>(
        items: &'a [serde_json::Value],
        kind: &str,
        text: &str,
    ) -> Option<&'a serde_json::Value> {
        items.iter().find(|item| {
            item.get("k").and_then(|v| v.as_str()) == Some(kind)
                && item.get("t").and_then(|v| v.as_str()) == Some(text)
        })
    }

    #[test]
    fn menu_triggers_expose_expanded_without_redundant_pressed() {
        let tmp = tempfile::tempdir().unwrap();
        let mut rt = test_runtime(&tmp);
        rt.frame(0.0);

        let items: Vec<serde_json::Value> = serde_json::from_str(&rt.a11y_json()).unwrap();
        let main_node = find_a11y(&items, "button", "Main menu").expect("Main menu a11y node");
        assert_eq!(
            main_node.get("x").and_then(|v| v.as_bool()),
            Some(false),
            "{main_node}"
        );
        assert!(main_node.get("pr").is_none(), "{main_node}");

        let display_node = find_a11y(&items, "button", "Sort and group")
            .or_else(|| find_a11y(&items, "button", "View, sort and group"))
            .expect("Display menu a11y node");
        assert_eq!(
            display_node.get("x").and_then(|v| v.as_bool()),
            Some(false),
            "{display_node}"
        );
        assert!(display_node.get("pr").is_none(), "{display_node}");

        rt.update(|s, _| s.menus.main_open = true);
        rt.frame(0.1);
        let main_el = rt
            .elements()
            .into_iter()
            .find(|e| e.role == "button" && e.label.as_deref() == Some("Main menu"))
            .expect("Main menu trigger");
        assert_eq!(main_el.expanded, Some(true));
    }

    #[test]
    fn menu_icon_columns_align_across_main_display_and_context_menus() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("report.txt");
        std::fs::write(&file, b"hello").unwrap();
        let mut rt = test_runtime(&tmp);
        let prev_icons = rt.state.services.config().appearance.context_menu_icons;
        rt.state
            .services
            .update_config_silent(|c| c.appearance.context_menu_icons = true);

        rt.update(|s, _| s.menus.main_open = true);
        rt.frame(0.0);
        let main_xs = label_xs(&rt, "main-menu");
        assert!(main_xs.len() >= 8, "{main_xs:?}");
        let main_base = main_xs[0].1;
        for (name, x) in &main_xs {
            assert!(
                (x - main_base).abs() < 0.5,
                "main menu label {name} at x={x} misaligned from {main_base}"
            );
        }

        rt.update(|s, _| {
            s.menus.main_open = false;
            s.menus.display_open = true;
        });
        rt.frame(0.1);
        let display_xs = label_xs(&rt, "display-menu");
        assert!(display_xs.len() >= 7, "{display_xs:?}");
        let display_base = display_xs[0].1;
        for (name, x) in &display_xs {
            assert!(
                (x - display_base).abs() < 0.5,
                "display menu label {name} at x={x} misaligned from {display_base}"
            );
        }

        let target_file = file.clone();
        rt.update(move |s, _| {
            s.menus.display_open = false;
            s.context_menu = Some(ContextMenuState {
                tailnet: None,
                point: PointerPress { x: 320.0, y: 200.0 },
                target: Some(target_file.clone()),
                drive: None,
                place: None,
                tab: None,
            });
        });
        rt.frame(0.2);
        let file_xs = label_xs(&rt, "context-menu");
        assert!(file_xs.iter().any(|(n, _)| n == "Open"), "{file_xs:?}");
        let file_base = file_xs[0].1;
        for (name, x) in &file_xs {
            assert!(
                (x - file_base).abs() < 0.5,
                "file context menu label {name} at x={x} misaligned from {file_base}"
            );
        }

        rt.update(|s, _| {
            s.context_menu = Some(ContextMenuState {
                tailnet: None,
                point: PointerPress { x: 320.0, y: 200.0 },
                target: None,
                drive: None,
                place: None,
                tab: None,
            });
        });
        rt.frame(0.3);
        let bg_xs = label_xs(&rt, "context-menu");
        assert!(bg_xs.iter().any(|(n, _)| n == "Name"), "{bg_xs:?}");
        let bg_base = bg_xs[0].1;
        for (name, x) in &bg_xs {
            assert!(
                (x - bg_base).abs() < 0.5,
                "background context menu label {name} at x={x} misaligned from {bg_base}"
            );
        }

        rt.state
            .services
            .update_config_silent(move |c| c.appearance.context_menu_icons = prev_icons);
    }

    #[test]
    fn display_checkables_stay_open_and_closing_resets_submenus() {
        crate::isolated_test::run(
            "menus::tests::display_checkables_stay_open_and_closing_resets_submenus",
            || {
                let tmp = tempfile::tempdir().unwrap();
                let mut rt = test_runtime(&tmp);
                rt.state.menus.display_open = true;
                rt.state.menus.sort_sub_open = true;
                rt.frame(0.0);

                for label in ["List", "Folders First", "Show Hidden Files", "Show Preview"] {
                    let item = rt
                        .elements()
                        .into_iter()
                        .find(|e| e.role == "menuitemcheckbox" && e.label.as_deref() == Some(label))
                        .unwrap_or_else(|| panic!("missing checkable display menu item {label}"));
                    rt.click(&item.path);
                    rt.frame(0.1);
                    assert!(
                        rt.state.menus.display_open,
                        "{label} closed the display menu"
                    );
                    assert!(!rt.state.menus.sort_sub_open);
                    assert!(!rt.state.menus.group_sub_open);
                }

                rt.state.menus.sort_sub_open = true;
                rt.state.menus.group_sub_open = true;
                close_display(&mut rt.state);
                assert!(!rt.state.menus.display_open);
                assert!(!rt.state.menus.sort_sub_open);
                assert!(!rt.state.menus.group_sub_open);
                assert_eq!(shortcut_label("Return").as_deref(), Some("Return"));
            },
        );
    }

    #[test]
    fn context_menus_fit_the_window_and_scroll_to_the_last_item() {
        let tmp = tempfile::tempdir().unwrap();
        for (width, height, x, y, whole) in [
            (1280., 1000., 700., 500., true),
            (1280., 700., 700., 350., true),
            (480., 320., 1., 1., false),
            (480., 320., 479., 319., false),
            (480., 320., 479., 1., false),
            (480., 320., 1., 319., false),
        ] {
            let mut ui = Ui::new(Some(Location::local(tmp.path().to_path_buf())), None);
            ui.window_size = [width, height];
            ui.last_frame_size = ui.window_size;
            ui.context_menu = Some(ContextMenuState {
                tailnet: None,
                point: PointerPress { x, y },
                target: None,
                drive: None,
                place: None,
                tab: None,
            });
            let mut rt = Runtime::new(ui, crate::view::view, (width, height), Env::new(true, 1.0));
            rt.frame(0.0);
            rt.frame(0.1);
            let elements = rt.elements();
            let menu = elements
                .iter()
                .find(|e| e.role == "menu" && e.path.contains("context-menu"))
                .expect("menu");
            let [left, top, wide, tall] = menu.rect;
            assert!(left >= 0.0 && left + wide <= width, "{:?}", menu.rect);
            assert!(
                top >= 0.0 && top + tall <= height,
                "{height}: {:?}",
                menu.rect
            );
            let last = elements
                .iter()
                .rfind(|e| e.role == "menuitem" && e.path.contains("context-menu"))
                .expect("last row");
            let [_, y, _, h] = last.rect;
            assert_eq!(y + h <= top + tall, whole, "{height}: {:?}", last.rect);
            if !whole {
                rt.key(rune::KeyEvent {
                    key: rune::Key::End,
                    mods: Default::default(),
                });
                rt.frame(0.1);
                rt.settle_all();
                rt.frame(0.1);
                let after = rt
                    .elements()
                    .into_iter()
                    .find(|e| e.path == last.path)
                    .unwrap();
                let [_, y, _, h] = after.rect;
                assert!(
                    y >= top && y + h <= top + tall,
                    "{:?} {:?}",
                    menu.rect,
                    after.rect
                );
            }
        }
    }
}
