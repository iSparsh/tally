use std::collections::HashMap;

use crate::lucide;
use rune::{
    Cx, El, Key, KeyEvent, ScrollSpec, Shortcut, ShortcutError, TextEdit, TextStyle, Tx, col, el,
    row, text,
};
use rune_kit::{
    Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit, ScrollBar,
    SegmentedControl, ShortcutRecorderState, Slider, State, Switch, TextInput, headless,
    shortcut_rejection_message,
};

use tally_core::config::{
    ActivationMode, ColorScheme, Config, DateFormat, Density, DropAction, FilenameTruncation,
    IconTheme, OperationsButton, PaletteSearch, ThumbnailPolicy, TimeFormat, ToolbarItem,
    TypingMode, ViewMode,
};
use tally_core::entry::{GroupKey, SortKey};

use crate::actions;
use crate::services::Services;
use crate::state::{Ui, stray};

const ROW_PX: f32 = 12.0;
const ROW_PY: f32 = 8.0;
const ROW_MIN_H: f32 = 48.0;
const ROW_GAP: f32 = 16.0;
const ROW_LABEL_MIN: f32 = 200.0;
const NAV_W: f32 = 240.0;
const NARROW_NAV_W: f32 = 160.0;
const PAGE_PX: f32 = 32.0;
const NARROW_PAGE_PX: f32 = 16.0;
const ACCENT_SWATCH: f32 = 20.0;
const SETTINGS_HEADER_H: f32 = 48.0;
const SECTION_GAP: f32 = 24.0;
const SECTION_GAP_FIRST: f32 = 8.0;
const RESTORE_CONFIRM: std::time::Duration = std::time::Duration::from_secs(4);
const HIGHLIGHT_HOLD: std::time::Duration = std::time::Duration::from_millis(1500);
const HIGHLIGHT_FADE: rune::Spring = rune::tok::motion::CALM;

fn title_style(k: &Kit) -> TextStyle {
    TextStyle {
        weight: 500.0,
        ..k.ty.ui_compact
    }
}

fn description_style(k: &Kit) -> TextStyle {
    k.ty.ui.lh(18.0)
}

pub struct SettingsState {
    pub tab: usize,
    pub cache_size: Option<u64>,
    pub search: TextEdit,
    pub terminal: TextEdit,
    pub log_level: TextEdit,
    pub recorders: HashMap<String, ShortcutRecorderState>,
    pub conflict_owner: HashMap<String, String>,
    pub saved_at: HashMap<String, std::time::Instant>,
    pub highlight: Option<(String, std::time::Instant)>,
    pub restore_armed: Option<std::time::Instant>,
}

impl SettingsState {
    pub fn new() -> SettingsState {
        let config = Services::global().config();
        let mut recorders = HashMap::new();
        for command in actions::COMMANDS {
            recorders.insert(
                command.id.to_owned(),
                ShortcutRecorderState::new(effective_shortcut(&config, command)),
            );
        }
        SettingsState {
            tab: 0,
            cache_size: None,
            search: TextEdit::new(""),
            terminal: TextEdit::new(config.general.terminal_command.clone()),
            log_level: TextEdit::new(config.advanced.log_level.clone()),
            recorders,
            conflict_owner: HashMap::new(),
            saved_at: HashMap::new(),
            highlight: None,
            restore_armed: None,
        }
    }
}

const TABS: &[(&str, &str)] = &[
    ("General", "Opening, typing, drops"),
    ("Appearance", "Theme, panes, chrome"),
    ("Toolbar", "Buttons and order"),
    ("Views", "Mode, zoom, sorting"),
    ("List Columns", "Details and widths"),
    ("Thumbnails", "Policy and cache"),
    ("File Picker", "Portal chooser"),
    ("Keybinds", "Keyboard shortcuts"),
    ("Advanced", "IPC and logging"),
];

const TAB_ICONS: &[&rune::Icon] = &[
    &lucide::SETTINGS,
    &lucide::SUN_MOON,
    &lucide::PANEL_LEFT,
    &lucide::LAYOUT_GRID,
    &lucide::LIST,
    &lucide::IMAGE,
    &lucide::FOLDER,
    &lucide::KEYBOARD,
    &lucide::SLIDERS_HORIZONTAL,
];

#[derive(Clone)]
pub struct SettingItem {
    pub tab: usize,
    pub title: String,
    pub description: String,
    pub key: String,
}

impl SettingItem {
    pub fn tab_label(&self) -> &'static str {
        TABS[self.tab.min(TABS.len() - 1)].0
    }
}

type CachedIndex = (std::sync::Arc<Config>, std::rc::Rc<Vec<SettingItem>>);

thread_local! {
    static CAPTURE: std::cell::RefCell<Option<Vec<SettingItem>>> = const { std::cell::RefCell::new(None) };
    static CAPTURE_TAB: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static FLASH: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    static INDEX: std::cell::RefCell<Option<CachedIndex>> = const { std::cell::RefCell::new(None) };
}

fn setting_key(tab: usize, title: &str) -> String {
    let slug: String = title
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    format!("setting-{tab}-{slug}")
}

pub fn setting_index(s: &Ui) -> std::rc::Rc<Vec<SettingItem>> {
    let config = s.services.config();
    if let Some(cached) = INDEX.with(|i| {
        i.borrow()
            .as_ref()
            .filter(|(c, _)| std::sync::Arc::ptr_eq(c, &config))
            .map(|(_, items)| items.clone())
    }) {
        return cached;
    }
    let state = SettingsState::new();
    let k = rune_theme_opencode::kit(true);
    CAPTURE.with(|c| *c.borrow_mut() = Some(Vec::new()));
    for tab in 0..TABS.len() {
        let _ = tab_body(tab, s, k, "", &state);
    }
    let items = std::rc::Rc::new(CAPTURE.with(|c| c.borrow_mut().take()).unwrap_or_default());
    INDEX.with(|i| *i.borrow_mut() = Some((config, items.clone())));
    items
}

pub fn reveal(s: &mut Ui, item: &SettingItem, tx: &mut Tx) {
    actions::show_settings(s, Some(item.tab));
    if let Some(state) = s.settings.as_mut() {
        if !state.search.text.is_empty() {
            state.search.replace_text("");
            state.search.focused = false;
        }
        state.highlight = Some((item.key.clone(), std::time::Instant::now()));
    }
    tx.scroll_center(item.key.clone());
}

pub fn poll(s: &mut Ui, tx: &mut Tx) -> bool {
    let Some(state) = s.settings.as_mut() else {
        return false;
    };
    if state.tab == 5 && state.cache_size.is_none() {
        state.cache_size = Some(u64::MAX);
        cache_task(s, false);
        return true;
    }
    let Some((_, at)) = &state.highlight else {
        return false;
    };
    let age = at.elapsed();
    if age >= HIGHLIGHT_HOLD {
        state.highlight = None;
        tx.color_motion(HIGHLIGHT_FADE);
        true
    } else {
        tx.wake_after(HIGHLIGHT_HOLD - age);
        false
    }
}

pub fn view(s: &Ui, cx: &mut Cx<Ui>, _layer: &mut Vec<El>, settings: &SettingsState) -> El {
    let k = crate::view::kit_for(s, cx);
    FLASH.with(|f| *f.borrow_mut() = settings.highlight.as_ref().map(|(key, _)| key.clone()));
    let query = settings.search.text.trim().to_lowercase();
    let narrow = s.window_size[0] < crate::view::NARROW_WIDTH;

    let mut nav = col()
        .key("settings-nav")
        .w(if narrow { NARROW_NAV_W } else { NAV_W })
        .h_full()
        .min_h(0.0)
        .px(8.0)
        .pb(8.0)
        .gap(2.0)
        .fill(k.c.layer_01)
        .border_sides([0.0, 1.0, 0.0, 0.0], k.c.border_muted);
    nav = nav.child(
        el().key("settings-search")
            .w_full()
            .h(SETTINGS_HEADER_H)
            .center_y()
            .child({
                let mut input = TextInput::new(&settings.search)
                    .width(None)
                    .label("Search settings")
                    .placeholder("Search settings")
                    .leading_icon(&lucide::SEARCH)
                    .on_edit(|s: &mut Ui| match s.settings.as_mut() {
                        Some(owner) => &mut owner.search,
                        None => stray(&mut s.stray),
                    });
                if !settings.search.text.is_empty() {
                    input = input.clear_button().on_action(|s: &mut Ui, tx| {
                        if let Some(state) = &mut s.settings {
                            state.search.replace_text("");
                            state.search.focused = true;
                        }
                        tx.focus("settings-search", true);
                    });
                }
                input.build(k)
            }),
    );

    let mut nav_list = col().w_full().gap(2.0);
    for (index, (label, _description)) in TABS.iter().enumerate() {
        let active = query.is_empty() && settings.tab == index;
        nav_list = nav_list.child(
            row()
                .key(format!("settings-tab-{index}"))
                .w_full()
                .h(32.0)
                .px(8.0)
                .gap(8.0)
                .items_center()
                .radius(k.radius.md)
                .fill(if active {
                    k.c.pressed
                } else {
                    rune::Color::TRANSPARENT
                })
                .hover(if active { k.c.pressed } else { k.c.hover })
                .on_press(move |s: &mut Ui| {
                    if let Some(state) = &mut s.settings {
                        state.tab = index;
                        if !state.search.text.is_empty() {
                            state.search.replace_text("");
                            state.search.focused = false;
                        }
                    }
                })
                .child(rune::icon(TAB_ICONS[index], 16.0).color(if active {
                    k.c.icon_base
                } else {
                    k.c.icon_muted
                }))
                .child(text(*label).font(k.ty.ui_compact).color(if active {
                    k.c.text_base
                } else {
                    k.c.text_muted
                })),
        );
    }
    nav = nav.child(
        col()
            .key("settings-nav-list")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .child(nav_list),
    );

    let content = if query.is_empty() {
        let (label, _) = TABS[settings.tab.min(TABS.len() - 1)];
        let _ = label;
        let mut block = col().w_full().gap(8.0);
        if let Some(body) = tab_body(settings.tab, s, k, "", settings) {
            block = block.child(body);
        }
        block
    } else {
        let mut results = col().w_full().gap(14.0);
        let mut found = 0;
        for (index, (label, _)) in TABS.iter().enumerate() {
            if let Some(body) = tab_body(index, s, k, &query, settings) {
                found += 1;
                results = results.child(
                    col()
                        .w_full()
                        .gap(8.0)
                        .child(text(*label).font(k.ty.ui_compact).color(k.c.text_muted))
                        .child(body),
                );
            }
        }
        if found == 0 {
            results = results.child(
                text(format!(
                    "No settings match \u{201c}{}\u{201d}",
                    settings.search.text.trim()
                ))
                .font(k.ty.ui_compact)
                .color(k.c.text_muted),
            );
        }
        results
    };

    let body = col()
        .key("settings-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(
            row()
                .w_full()
                .justify_center()
                .px(if narrow { NARROW_PAGE_PX } else { PAGE_PX })
                .pt(8.0)
                .pb(24.0)
                .child(col().w_full().max_w(720.0).gap(8.0).child(content)),
        )
        .scroll_bar_styled(rune_kit::ScrollBarStyle::from_kit(k).always_visible());
    let page = if query.is_empty() {
        TABS[settings.tab.min(TABS.len() - 1)].0
    } else {
        "Search"
    };
    let armed = settings
        .restore_armed
        .is_some_and(|at| at.elapsed() < RESTORE_CONFIRM);
    let restore = Button::new(if armed {
        "Restore all settings"
    } else {
        "Restore defaults"
    })
    .variant(if armed {
        ButtonVariant::Danger
    } else {
        ButtonVariant::GhostMuted
    })
    .control_size(ControlSize::Small)
    .icon(&lucide::ROTATE_CCW)
    .on_press(move |s: &mut Ui| {
        let Some(state) = s.settings.as_mut() else {
            return;
        };
        if armed {
            state.restore_armed = None;
            s.services
                .update_config(|c| *c = tally_core::config::Config::default());
            let config = s.services.config();
            if let Some(state) = s.settings.as_mut() {
                state.conflict_owner.clear();
                state.saved_at.clear();
                for command in actions::COMMANDS {
                    if let Some(recorder) = state.recorders.get_mut(command.id) {
                        recorder.finish_change(effective_shortcut(&config, command), Ok(()));
                    }
                }
            }
            s.sidebar_open =
                config.appearance.show_sidebar && s.window_size[0] >= crate::view::NARROW_WIDTH;
            s.preview_open = config.appearance.show_preview && crate::view::preview_fits(s);
            s.sidebar_width = config.appearance.sidebar_width;
            s.preview_width = config.appearance.preview_width;
            s.folder_tree_ready = false;
            actions::ensure_folder_tree(s);
            let mut hidden_changed = false;
            for tab in &mut s.tabs {
                for pane in &mut tab.panes {
                    if pane.show_hidden != config.views.show_hidden {
                        pane.show_hidden = config.views.show_hidden;
                        hidden_changed = true;
                    }
                }
            }
            if hidden_changed {
                s.start_listing();
            }
        } else {
            state.restore_armed = Some(std::time::Instant::now());
        }
    })
    .build(k);
    let restore = if armed {
        restore.no_press_on_return()
    } else {
        restore
    };
    let header = row()
        .key("settings-header")
        .w_full()
        .h(SETTINGS_HEADER_H)
        .pl(20.0)
        .pr(10.0)
        .gap(8.0)
        .items_center()
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_muted)
        .children(
            (!narrow)
                .then(|| {
                    [
                        text("Settings").font(k.ty.ui).color(k.c.text_muted),
                        text("/").font(k.ty.ui).color(k.c.text_faint),
                    ]
                })
                .into_iter()
                .flatten(),
        )
        .child(text(page).font(k.ty.ui_medium).color(k.c.text_base))
        .child(el().grow(1.0))
        .child(restore)
        .child(
            IconButton::new(&lucide::X)
                .variant(IconButtonVariant::GhostMuted)
                .help("Close settings")
                .shortcut("Esc")
                .on_press(|s: &mut Ui| s.settings = None)
                .build(k),
        );
    row()
        .key("settings")
        .w_full()
        .h_full()
        .min_h(0.0)
        .fill(k.c.layer_01)
        .child(nav)
        .child(
            col()
                .grow(1.0)
                .h_full()
                .min_h(0.0)
                .min_w(0.0)
                .fill(k.c.bg_base)
                .child(header)
                .child(body),
        )
        .key_layer(settings_key)
}

fn settings_key(s: &mut Ui, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.mods.cmd
        && !ev.mods.alt
        && !ev.mods.logo
        && !ev.mods.shift
        && matches!(&ev.key, Key::Text(t) if t == "f")
    {
        tx.focus("settings-search", true);
        return true;
    }
    if ev.mods.ctrl || ev.mods.alt || ev.mods.logo || ev.mods.cmd {
        return false;
    }
    let Key::Text(t) = &ev.key else { return false };
    if t.is_empty() {
        return false;
    }
    let Some(state) = s.settings.as_mut() else {
        return false;
    };
    let at = state.search.text.len();
    state.search.text.push_str(t);
    state.search.anchor = at + t.len();
    state.search.focus = at + t.len();
    state.search.focused = true;
    tx.focus("settings-search", true);
    true
}

fn tab_body(index: usize, s: &Ui, k: &Kit, query: &str, settings: &SettingsState) -> Option<El> {
    CAPTURE_TAB.with(|t| t.set(index));
    match index {
        0 => general(s, k, query, settings),
        1 => appearance(s, k, query),
        2 => toolbar(s, k, query),
        3 => views(s, k, query),
        4 => columns(s, k, query),
        5 => thumbnails(s, k, query),
        6 => chooser(s, k, query),
        7 => keybinds(s, k, query, settings),
        _ => advanced(s, k, query, settings),
    }
}

fn general(s: &Ui, k: &Kit, query: &str, settings: &SettingsState) -> Option<El> {
    let c = &s.services.config().general;
    let mut p = Panel::new(k, query);

    p.section("Opening");
    p.choice(
        "Open items with",
        "Single click opens at once.",
        SegmentedControl::new(
            &["Single click", "Double click"],
            Some(if c.activation == ActivationMode::SingleClick {
                0
            } else {
                1
            }),
        )
        .fit()
        .on_pick(|s: &mut Ui, i, _| {
            s.services.update_config(move |c| {
                c.general.activation = if i == 0 {
                    ActivationMode::SingleClick
                } else {
                    ActivationMode::DoubleClick
                }
            })
        })
        .build(segment_kit(k)),
    );
    p.choice(
        "When typing",
        "What plain text in the file view does.",
        SegmentedControl::new(
            &["Search", "Filter", "Select"],
            Some(match c.typing {
                TypingMode::Search => 0,
                TypingMode::Filter => 1,
                TypingMode::TypeAhead => 2,
            }),
        )
        .fit()
        .on_pick(|s: &mut Ui, i, _| {
            s.services.update_config(move |c| {
                c.general.typing = match i {
                    0 => TypingMode::Search,
                    1 => TypingMode::Filter,
                    _ => TypingMode::TypeAhead,
                }
            })
        })
        .build(segment_kit(k)),
    );
    p.choice(
        "When dropping files",
        "Auto moves within a disk and copies across disks.",
        SegmentedControl::new(
            &["Auto", "Ask", "Copy", "Move"],
            Some(match c.drop_action {
                DropAction::Auto => 0,
                DropAction::Menu => 1,
                DropAction::Copy => 2,
                DropAction::Move => 3,
            }),
        )
        .fit()
        .on_pick(|s: &mut Ui, i, _| {
            s.services.update_config(move |c| {
                c.general.drop_action = match i {
                    0 => DropAction::Auto,
                    1 => DropAction::Menu,
                    2 => DropAction::Copy,
                    _ => DropAction::Move,
                }
            })
        })
        .build(segment_kit(k)),
    );
    p.toggle(
        "Browse archives in Tally",
        "Open ZIP, TAR and 7z as folders.",
        c.browse_archives,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.general.browse_archives = !c.general.browse_archives)
        },
    );
    p.toggle(
        "Open archives in place",
        "Browse an archive where it sits instead of a copy.",
        c.open_archives_in_place,
        |s: &mut Ui| {
            s.services.update_config(|c| {
                c.general.open_archives_in_place = !c.general.open_archives_in_place
            })
        },
    );

    p.section("Command palette");
    p.choice(
        "Search files from",
        "Where the palette looks when you type a file name.",
        SegmentedControl::new(
            &["This folder", "Home", "Computer"],
            Some(match c.palette_search {
                PaletteSearch::Folder => 0,
                PaletteSearch::Home => 1,
                PaletteSearch::Computer => 2,
            }),
        )
        .fit()
        .on_pick(|s: &mut Ui, i, _| {
            s.services.update_config(move |c| {
                c.general.palette_search = match i {
                    0 => PaletteSearch::Folder,
                    2 => PaletteSearch::Computer,
                    _ => PaletteSearch::Home,
                }
            })
        })
        .build(segment_kit(k)),
    );

    p.section("Tabs and windows");
    p.toggle(
        "Switch to new folder tabs",
        "Off keeps the current tab in front.",
        c.switch_to_new_tab,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.general.switch_to_new_tab = !c.general.switch_to_new_tab)
        },
    );
    p.toggle(
        "Keep everything in one window",
        "Launching with a path adds a tab instead.",
        c.single_window,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.general.single_window = !c.general.single_window)
        },
    );
    p.toggle(
        "Restore tabs on launch",
        "Bring back the tabs and folders from last time.",
        c.restore_last_window,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.general.restore_last_window = !c.general.restore_last_window)
        },
    );

    p.section("Files and deletion");
    p.toggle(
        "Confirm permanent deletion",
        "Always ask before removing for good.",
        c.confirm_permanent_deletion,
        |s: &mut Ui| {
            s.services.update_config(|c| {
                c.general.confirm_permanent_deletion = !c.general.confirm_permanent_deletion
            })
        },
    );
    p.toggle(
        "Confirm drive removal",
        "Ask before unmounting or ejecting.",
        c.confirm_drive_removal,
        |s: &mut Ui| {
            s.services.update_config(|c| {
                c.general.confirm_drive_removal = !c.general.confirm_drive_removal
            })
        },
    );
    p.toggle(
        "Show permanent delete",
        "Also offer Delete Permanently beside Trash.",
        c.show_permanent_deletion,
        |s: &mut Ui| {
            s.services.update_config(|c| {
                c.general.show_permanent_deletion = !c.general.show_permanent_deletion
            })
        },
    );
    p.toggle(
        "Remember opened files",
        "Add them to the shared recent files list.",
        c.remember_recent,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.general.remember_recent = !c.general.remember_recent)
        },
    );

    p.section("Paths and window");
    p.toggle(
        "Always show full path",
        "Use an editable path instead of breadcrumbs.",
        c.always_show_full_path,
        |s: &mut Ui| {
            s.services.update_config(|c| {
                c.general.always_show_full_path = !c.general.always_show_full_path
            })
        },
    );
    p.toggle(
        "Click path to edit",
        "A single click turns the path into an editor.",
        c.single_click_location_edit,
        |s: &mut Ui| {
            s.services.update_config(|c| {
                c.general.single_click_location_edit = !c.general.single_click_location_edit
            })
        },
    );
    p.toggle(
        "Show folder in title",
        "Put the current folder in the window title.",
        c.show_folder_in_title,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.general.show_folder_in_title = !c.general.show_folder_in_title)
        },
    );
    p.toggle(
        "Use native window frame",
        "Let the desktop draw the title bar and borders.",
        c.use_native_frame,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.general.use_native_frame = !c.general.use_native_frame)
        },
    );

    p.section("Commands");
    p.field(
        "Terminal",
        "Command used for Open Terminal and Run in Terminal.",
        el().key("settings-terminal").w_full().child(
            TextInput::new(&settings.terminal)
                .width(None)
                .placeholder("$TERMINAL")
                .label("Terminal command")
                .reveal_caret_on_focus(true)
                .on_edit(|s: &mut Ui| match s.settings.as_mut() {
                    Some(owner) => &mut owner.terminal,
                    None => stray(&mut s.stray),
                })
                .on_submit(|s: &mut Ui, _| commit_terminal(s))
                .on_blur(|s: &mut Ui, _| commit_terminal(s))
                .build(k),
        ),
    );
    p.finish()
}

fn appearance(s: &Ui, k: &Kit, query: &str) -> Option<El> {
    let c = &s.services.config().appearance;
    let mut p = Panel::new(k, query);

    p.section("Theme");
    p.choice(
        "Color scheme",
        "Auto follows the desktop.",
        SegmentedControl::new(
            &["Auto", "Dark", "Light"],
            Some(match c.color_scheme {
                ColorScheme::Auto => 0,
                ColorScheme::Dark => 1,
                ColorScheme::Light => 2,
            }),
        )
        .fit()
        .on_pick(|s: &mut Ui, i, _| {
            s.services.update_config(move |c| {
                c.appearance.color_scheme = match i {
                    0 => ColorScheme::Auto,
                    1 => ColorScheme::Dark,
                    _ => ColorScheme::Light,
                }
            })
        })
        .build(segment_kit(k)),
    );
    p.field(
        "Accent",
        "Tints selection, focus and links.",
        accent_swatches(&s.services.config(), k, k.dark),
    );
    p.choice(
        "Icon theme",
        "Tally's own file badges or the desktop theme.",
        SegmentedControl::new(
            &["Tally", "System"],
            Some(if c.icon_theme == IconTheme::Tally {
                0
            } else {
                1
            }),
        )
        .fit()
        .on_pick(|s: &mut Ui, i, _| {
            s.services.update_config(move |c| {
                c.appearance.icon_theme = if i == 0 {
                    IconTheme::Tally
                } else {
                    IconTheme::System
                }
            })
        })
        .build(segment_kit(k)),
    );
    p.section("Size");
    p.choice(
        "Interface size",
        "Scales text, icons and spacing together.",
        interface_stepper(k, c.interface_scale),
    );
    p.toggle(
        "Follow system text size",
        "Grows with the desktop's text scaling.",
        c.follow_system_text_size,
        |s: &mut Ui| {
            s.services.update_config(|c| {
                c.appearance.follow_system_text_size = !c.appearance.follow_system_text_size
            })
        },
    );

    p.section("Motion");
    p.toggle(
        "Reduce animations",
        "Fades and motion land at once.",
        c.reduce_animations,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.appearance.reduce_animations = !c.appearance.reduce_animations)
        },
    );

    p.section("Chrome");
    p.toggle(
        "Always show tab bar",
        "Keep it visible with a single tab.",
        c.always_show_tab_bar,
        |s: &mut Ui| {
            s.services.update_config(|c| {
                c.appearance.always_show_tab_bar = !c.appearance.always_show_tab_bar
            })
        },
    );
    p.toggle(
        "Status bar",
        "Item counts and free space.",
        c.always_show_status_bar,
        |s: &mut Ui| {
            s.services.update_config(|c| {
                c.appearance.always_show_status_bar = !c.appearance.always_show_status_bar
            })
        },
    );
    p.toggle(
        "Compact menus",
        "Trim padding inside menus.",
        c.compact_menus,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.appearance.compact_menus = !c.appearance.compact_menus)
        },
    );
    p.toggle(
        "Icons in context menus",
        "Show a glyph beside each menu action.",
        c.context_menu_icons,
        |s: &mut Ui| {
            s.services.update_config(|c| {
                c.appearance.context_menu_icons = !c.appearance.context_menu_icons
            })
        },
    );
    p.toggle(
        "Show close buttons",
        "Keep tab close buttons visible.",
        c.show_close_buttons,
        |s: &mut Ui| {
            s.services.update_config(|c| {
                c.appearance.show_close_buttons = !c.appearance.show_close_buttons
            })
        },
    );
    p.toggle(
        "Window close button",
        "Show a close button at the top right.",
        c.show_window_close,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.appearance.show_window_close = !c.appearance.show_window_close)
        },
    );
    p.choice(
        "Operations button",
        "When the background activity button appears.",
        SegmentedControl::new(
            &["Always", "Busy", "Never"],
            Some(match c.operations_button {
                OperationsButton::Always => 0,
                OperationsButton::Busy => 1,
                OperationsButton::Never => 2,
            }),
        )
        .fit()
        .on_pick(|s: &mut Ui, i, _| {
            s.services.update_config(move |c| {
                c.appearance.operations_button = match i {
                    0 => OperationsButton::Always,
                    1 => OperationsButton::Busy,
                    _ => OperationsButton::Never,
                }
            })
        })
        .build(segment_kit(k)),
    );

    p.section("Toolbar");
    p.toggle(
        "Sidebar button",
        "Show the sidebar toggle.",
        c.show_sidebar_button,
        |s: &mut Ui| {
            s.services.update_config(|c| {
                c.appearance.show_sidebar_button = !c.appearance.show_sidebar_button
            })
        },
    );
    p.toggle(
        "Parent folder button",
        "Show the up button.",
        c.show_parent_button,
        |s: &mut Ui| {
            s.services.update_config(|c| {
                c.appearance.show_parent_button = !c.appearance.show_parent_button
            })
        },
    );
    p.toggle(
        "New folder button",
        "Show Create Folder in the toolbar.",
        c.show_new_folder_button,
        |s: &mut Ui| {
            s.services.update_config(|c| {
                c.appearance.show_new_folder_button = !c.appearance.show_new_folder_button
            })
        },
    );
    p.toggle(
        "Sort button",
        "Show the sort control.",
        c.show_sort_button,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.appearance.show_sort_button = !c.appearance.show_sort_button)
        },
    );
    p.toggle(
        "View switch",
        "Show Grid, List and Columns buttons.",
        c.show_view_switch,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.appearance.show_view_switch = !c.appearance.show_view_switch)
        },
    );

    p.section("Sidebar and preview");
    p.toggle(
        "Show sidebar",
        "Dock the Places sidebar.",
        c.show_sidebar,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.appearance.show_sidebar = !c.appearance.show_sidebar);
            s.sidebar_open = !s.sidebar_open;
        },
    );
    p.toggle(
        "Show folder tree",
        "Nest folders under their parent in the sidebar.",
        c.sidebar_tree,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.appearance.sidebar_tree = !c.appearance.sidebar_tree);
            s.folder_tree_ready = false;
            actions::ensure_folder_tree(s);
        },
    );
    p.toggle(
        "Show drives",
        "List disks and removable media.",
        c.show_drives,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.appearance.show_drives = !c.appearance.show_drives)
        },
    );
    p.toggle(
        "Show network",
        "List Network and mounted remote folders.",
        c.show_network,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.appearance.show_network = !c.appearance.show_network)
        },
    );
    p.toggle(
        "Show Recent",
        "Recent files and folders at the top of Places.",
        c.show_recent,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.appearance.show_recent = !c.appearance.show_recent)
        },
    );
    p.slider(
        "sidebar-width",
        "Sidebar width",
        160.0,
        400.0,
        c.sidebar_width,
        " pt",
        |s: &mut Ui, value| {
            s.sidebar_width = value;
            s.services
                .update_config(move |c| c.appearance.sidebar_width = value);
        },
    );
    p.toggle(
        "Show preview",
        "Dock the side preview pane.",
        c.show_preview,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.appearance.show_preview = !c.appearance.show_preview);
            s.preview_open = !s.preview_open;
        },
    );
    p.slider(
        "preview-width",
        "Preview width",
        208.0,
        800.0,
        c.preview_width,
        " pt",
        |s: &mut Ui, value| {
            s.preview_width = value;
            s.services
                .update_config(move |c| c.appearance.preview_width = value);
        },
    );
    p.finish()
}

fn toolbar(s: &Ui, k: &Kit, query: &str) -> Option<El> {
    let order = s.services.config().appearance.toolbar_order.clone();
    let mut p = Panel::new(k, query);
    p.section("Order");
    for (index, item) in order.iter().enumerate() {
        let label = match item {
            ToolbarItem::Sidebar => "Sidebar",
            ToolbarItem::Back => "Back",
            ToolbarItem::Forward => "Forward",
            ToolbarItem::Parent => "Parent folder",
            ToolbarItem::Location => "Location",
            ToolbarItem::Search => "Search",
            ToolbarItem::NewFolder => "New folder",
            ToolbarItem::EmptyTrash => "Empty Trash",
            ToolbarItem::Sort => "Sort",
            ToolbarItem::View => "View",
            ToolbarItem::Operations => "Operations",
            ToolbarItem::Menu => "Menu",
            ToolbarItem::Preview => "Preview",
        };
        let item = *item;
        let up = IconButton::new(&lucide::ARROW_UP)
            .variant(IconButtonVariant::GhostMuted)
            .help("Move up")
            .disabled(index == 0)
            .on_press(move |s: &mut Ui| {
                s.services.update_config(move |c| {
                    if index > 0 {
                        c.appearance.toolbar_order.swap(index, index - 1);
                    }
                })
            })
            .build(k);
        let down = IconButton::new(&lucide::ARROW_DOWN)
            .variant(IconButtonVariant::GhostMuted)
            .help("Move down")
            .disabled(index + 1 >= order.len())
            .on_press(move |s: &mut Ui| {
                s.services.update_config(move |c| {
                    if index + 1 < c.appearance.toolbar_order.len() {
                        c.appearance.toolbar_order.swap(index, index + 1);
                    }
                })
            })
            .build(k);
        let item_row = row()
            .w_full()
            .min_h(ROW_MIN_H)
            .px(ROW_PX)
            .py(ROW_PY)
            .gap(ROW_GAP)
            .items_center()
            .child(
                text(label.to_owned())
                    .font(title_style(k))
                    .color(k.c.text_base)
                    .grow(1.0),
            )
            .child(up)
            .child(down);
        let _ = item;
        p.custom(label, "Move this toolbar button", item_row);
    }
    p.finish()
}

fn views(s: &Ui, k: &Kit, query: &str) -> Option<El> {
    let c = &s.services.config().views;
    let mut p = Panel::new(k, query);

    p.section("Mode");
    p.choice(
        "Default view",
        "New tabs start in this mode.",
        SegmentedControl::new(
            &["Grid", "List", "Columns"],
            Some(match c.view_mode {
                ViewMode::Grid => 0,
                ViewMode::List => 1,
                ViewMode::Miller => 2,
            }),
        )
        .fit()
        .on_pick(|s: &mut Ui, i, _| {
            s.services.update_config(move |c| {
                c.views.view_mode = match i {
                    0 => ViewMode::Grid,
                    1 => ViewMode::List,
                    _ => ViewMode::Miller,
                }
            })
        })
        .build(segment_kit(k)),
    );
    p.choice(
        "Density",
        "Row and tile spacing.",
        SegmentedControl::new(
            &["Compact", "Comfortable"],
            Some(if c.density == Density::Compact { 0 } else { 1 }),
        )
        .fit()
        .on_pick(|s: &mut Ui, i, _| {
            s.services.update_config(move |c| {
                c.views.density = if i == 0 {
                    Density::Compact
                } else {
                    Density::Comfortable
                }
            })
        })
        .build(segment_kit(k)),
    );
    p.toggle(
        "Remember view per folder",
        "Each folder keeps its view and sorting.",
        c.remember_folder_views,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.views.remember_folder_views = !c.views.remember_folder_views)
        },
    );

    p.section("Entries");
    p.toggle(
        "Show hidden files",
        "Dotfiles and hidden folders.",
        c.show_hidden,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.views.show_hidden = !c.views.show_hidden);
            let hidden = !s.pane().show_hidden;
            s.pane_mut().show_hidden = hidden;
            s.start_listing();
        },
    );
    p.toggle(
        "Show backup files",
        "Names ending in a tilde.",
        c.show_backups,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.views.show_backups = !c.views.show_backups)
        },
    );
    p.toggle(
        "Folders first",
        "Sort folders ahead of files.",
        c.directories_first,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.views.directories_first = !c.views.directories_first)
        },
    );
    p.toggle(
        "Hidden files last",
        "Sort shown hidden items after visible ones.",
        c.hidden_last,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.views.hidden_last = !c.views.hidden_last)
        },
    );
    p.toggle(
        "Expandable folders",
        "Let folders open inside the list.",
        c.expandable_folders,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.views.expandable_folders = !c.views.expandable_folders)
        },
    );
    p.toggle(
        "Show emblems",
        "Mark links, mounts and special files.",
        c.show_emblems,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.views.show_emblems = !c.views.show_emblems)
        },
    );

    p.section("Labels");
    p.choice(
        "Group by",
        "Type groups or date groups in List and Grid.",
        SegmentedControl::new(
            &["None", "Type", "Date"],
            Some(match c.group_by {
                GroupKey::None => 0,
                GroupKey::Type => 1,
                GroupKey::Modified => 2,
            }),
        )
        .fit()
        .on_pick(|s: &mut Ui, i, _| {
            s.services.update_config(move |c| {
                c.views.group_by = match i {
                    0 => GroupKey::None,
                    1 => GroupKey::Type,
                    _ => GroupKey::Modified,
                }
            })
        })
        .build(segment_kit(k)),
    );
    p.choice(
        "Long names",
        "Shorten in the middle or at the end.",
        SegmentedControl::new(
            &["Middle", "End"],
            Some(if c.filename_truncation == FilenameTruncation::Middle {
                0
            } else {
                1
            }),
        )
        .fit()
        .on_pick(|s: &mut Ui, i, _| {
            s.services.update_config(move |c| {
                c.views.filename_truncation = if i == 0 {
                    FilenameTruncation::Middle
                } else {
                    FilenameTruncation::End
                }
            })
        })
        .build(segment_kit(k)),
    );
    p.choice(
        "Dates",
        "File timestamps in lists and previews.",
        SegmentedControl::new(
            &["ISO", "Friendly", "Relative"],
            Some(match c.date_format {
                DateFormat::Iso => 0,
                DateFormat::Friendly => 1,
                DateFormat::Relative => 2,
            }),
        )
        .fit()
        .on_pick(|s: &mut Ui, i, _| {
            s.services.update_config(move |c| {
                c.views.date_format = match i {
                    0 => DateFormat::Iso,
                    1 => DateFormat::Friendly,
                    _ => DateFormat::Relative,
                }
            })
        })
        .build(segment_kit(k)),
    );
    p.choice(
        "Clock",
        "24-hour or 12-hour time.",
        SegmentedControl::new(
            &["24-hour", "12-hour"],
            Some(if c.time_format == TimeFormat::H24 {
                0
            } else {
                1
            }),
        )
        .fit()
        .on_pick(|s: &mut Ui, i, _| {
            s.services.update_config(move |c| {
                c.views.time_format = if i == 0 {
                    TimeFormat::H24
                } else {
                    TimeFormat::H12
                }
            })
        })
        .build(segment_kit(k)),
    );
    p.toggle(
        "Size caption",
        "Show the size under each name in the grid.",
        c.show_size_caption,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.views.show_size_caption = !c.views.show_size_caption)
        },
    );
    p.toggle(
        "Type caption",
        "Show the type under each name in the grid.",
        c.show_type_caption,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.views.show_type_caption = !c.views.show_type_caption)
        },
    );
    p.toggle(
        "Modified caption",
        "Show the modified date under each name in the grid.",
        c.show_modified_caption,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.views.show_modified_caption = !c.views.show_modified_caption)
        },
    );

    p.section("Sizing");
    p.slider(
        "grid-icon-size",
        "Grid icon size",
        32.0,
        256.0,
        c.grid_icon_size,
        " pt",
        |s: &mut Ui, value| {
            s.icon_size = Some(value);
            s.services
                .update_config(move |c| c.views.grid_icon_size = value);
        },
    );
    p.slider(
        "list-icon-size",
        "List icon size",
        0.0,
        128.0,
        c.list_icon_size,
        " pt",
        |s: &mut Ui, value| {
            s.services
                .update_config(move |c| c.views.list_icon_size = value);
        },
    );
    p.slider(
        "miller-icon-size",
        "Columns icon size",
        0.0,
        128.0,
        c.miller_icon_size,
        " pt",
        |s: &mut Ui, value| {
            s.services
                .update_config(move |c| c.views.miller_icon_size = value);
        },
    );
    p.slider(
        "miller-column-width",
        "Columns column width",
        160.0,
        640.0,
        c.miller_column_width,
        " pt",
        |s: &mut Ui, value| {
            s.services
                .update_config(move |c| c.views.miller_column_width = value);
        },
    );
    p.toggle(
        "Show parent columns",
        "Keep parent folders visible in Columns.",
        c.miller_show_parents,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.views.miller_show_parents = !c.views.miller_show_parents)
        },
    );
    p.toggle(
        "Calculate folder sizes",
        "Count and measure folders in the background.",
        c.calculate_folder_sizes,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.views.calculate_folder_sizes = !c.views.calculate_folder_sizes)
        },
    );
    p.slider(
        "folder-size-limit",
        "Folder size scan limit",
        10_000.0,
        2_000_000.0,
        c.folder_size_limit as f32,
        " items",
        |s: &mut Ui, value| {
            s.services
                .update_config(move |c| c.views.folder_size_limit = value as u64);
        },
    );
    p.finish()
}

fn columns(s: &Ui, k: &Kit, query: &str) -> Option<El> {
    let config = s.services.config();
    let c = &config.columns;
    let order = column_order(&config);
    let mut p = Panel::new(k, query);

    p.section("Visible columns");
    for key in [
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
        let visible = c.visible(key);
        p.toggle(
            key.label(),
            "Show this detail column in List view.",
            visible,
            move |s: &mut Ui| {
                s.services.update_config(move |c| {
                    let next = !c.columns.visible(key);
                    c.columns.set_visible(key, next);
                });
            },
        );
    }

    p.section("Order");
    for (position, key) in order.iter().copied().enumerate() {
        let width = c.width(key);
        let row_key = key;
        let description = if key == SortKey::Name {
            "Fixed first column."
        } else {
            "Move left or right, and set its width."
        };
        let mut item = col()
            .w_full()
            .min_h(ROW_MIN_H)
            .px(ROW_PX)
            .py(ROW_PY)
            .gap(6.0);
        let mut buttons = row().items_center().gap(2.0);
        let mut left = IconButton::new(&lucide::ARROW_LEFT)
            .variant(IconButtonVariant::GhostMuted)
            .help("Move left");
        left = if position > 0 {
            left.on_press(move |s: &mut Ui| move_column(s, row_key, -1))
        } else {
            left.state(State::Disabled)
        };
        let mut right = IconButton::new(&lucide::ARROW_RIGHT)
            .variant(IconButtonVariant::GhostMuted)
            .help("Move right");
        right = if position + 1 < order.len() {
            right.on_press(move |s: &mut Ui| move_column(s, row_key, 1))
        } else {
            right.state(State::Disabled)
        };
        buttons = buttons.child(left.build(k)).child(right.build(k)).child(
            text(key.label())
                .font(title_style(k))
                .color(k.c.text_base)
                .grow(1.0),
        );
        item = item.child(buttons);
        if key != SortKey::Name {
            item = item.child(
                row()
                    .items_center()
                    .gap(8.0)
                    .pl(28.0)
                    .child(
                        text("Width")
                            .font(description_style(k))
                            .color(k.c.text_muted),
                    )
                    .child(
                        Slider::new(format!("col-width-{}", key.id()), width)
                            .label(format!("{} width", key.label()))
                            .hide_label()
                            .range(0.0..=400.0)
                            .step(4.0)
                            .width(160.0)
                            .value_text(if width <= 0.0 {
                                "Auto".to_owned()
                            } else {
                                format!("{width:.0}")
                            })
                            .on_change(move |s: &mut Ui, value, _| {
                                s.services
                                    .update_config(move |c| c.columns.set_width(row_key, value))
                            })
                            .build(k),
                    ),
            );
        }
        p.custom(key.label(), description, item);
    }
    p.finish()
}

fn cache_task(s: &Ui, clear: bool) {
    let services = s.services.clone();
    let window = s.id;
    std::thread::spawn(move || {
        let result =
            clear.then(|| tally_core::thumbnails::clear_cache().map_err(|e| e.to_string()));
        services.push(
            window,
            crate::services::Event::CacheSize(tally_core::thumbnails::cache_size(), result),
        );
    });
}

fn thumbnails(s: &Ui, k: &Kit, query: &str) -> Option<El> {
    let c = &s.services.config().thumbnails;
    let mut p = Panel::new(k, query);

    p.section("Policy");
    p.choice(
        "Show thumbnails",
        "Shared freedesktop cache, then built-in decoders.",
        SegmentedControl::new(
            &["Never", "Local", "All"],
            Some(match c.policy {
                ThumbnailPolicy::Never => 0,
                ThumbnailPolicy::Local => 1,
                ThumbnailPolicy::All => 2,
            }),
        )
        .fit()
        .on_pick(|s: &mut Ui, i, _| {
            s.services.update_config(move |c| {
                c.thumbnails.policy = match i {
                    0 => ThumbnailPolicy::Never,
                    1 => ThumbnailPolicy::Local,
                    _ => ThumbnailPolicy::All,
                }
            })
        })
        .build(segment_kit(k)),
    );
    p.toggle(
        "Video frames",
        "Generate a still for video files.",
        c.show_video,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.thumbnails.show_video = !c.thumbnails.show_video)
        },
    );
    p.toggle(
        "PDF first page",
        "Render the first page when poppler is installed.",
        c.show_pdf,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.thumbnails.show_pdf = !c.thumbnails.show_pdf)
        },
    );

    p.section("Size and cache");
    p.slider(
        "thumbnail-source-limit",
        "Source size limit",
        1.0,
        512.0,
        c.max_file_mib as f32,
        " MiB",
        |s: &mut Ui, value| {
            s.services
                .update_config(move |c| c.thumbnails.max_file_mib = value as u64);
        },
    );
    p.slider(
        "thumbnail-cache-size",
        "Cache budget",
        64.0,
        8192.0,
        c.cache_mib as f32,
        " MiB",
        |s: &mut Ui, value| {
            s.services
                .update_config(move |c| c.thumbnails.cache_mib = value as u64);
        },
    );
    p.custom(
        "Thumbnail cache",
        "Clear generated previews on disk.",
        row()
            .w_full()
            .min_h(ROW_MIN_H)
            .px(ROW_PX)
            .py(ROW_PY)
            .gap(ROW_GAP)
            .items_center()
            .child(
                Button::new("Clear thumbnail cache")
                    .variant(ButtonVariant::Ghost)
                    .on_press(|s: &mut Ui| cache_task(s, true))
                    .build(k),
            )
            .child(
                text(
                    s.settings
                        .as_ref()
                        .and_then(|state| state.cache_size)
                        .filter(|n| *n != u64::MAX)
                        .map(|n| format!("{} on disk", tally_core::entry::format_size(n)))
                        .unwrap_or_default(),
                )
                .font(description_style(k))
                .color(k.c.text_muted),
            ),
    );
    p.finish()
}

fn chooser(s: &Ui, k: &Kit, query: &str) -> Option<El> {
    let c = &s.services.config().chooser;
    let mut p = Panel::new(k, query);

    p.section("Start");
    p.choice(
        "Start folder",
        "Where Open and Save start without a suggestion.",
        SegmentedControl::new(
            &["Home", "Last"],
            Some(match c.start_folder {
                tally_core::config::ChooserStart::Home => 0,
                _ => 1,
            }),
        )
        .fit()
        .on_pick(|s: &mut Ui, i, _| {
            s.services.update_config(move |c| {
                c.chooser.start_folder = if i == 0 {
                    tally_core::config::ChooserStart::Home
                } else {
                    tally_core::config::ChooserStart::Last
                }
            })
        })
        .build(segment_kit(k)),
    );
    p.choice(
        "Picker view",
        "Kept apart from the browser's view.",
        SegmentedControl::new(
            &["Grid", "List", "Columns"],
            Some(match c.view_mode {
                ViewMode::Grid => 0,
                ViewMode::List => 1,
                _ => 2,
            }),
        )
        .fit()
        .on_pick(|s: &mut Ui, i, _| {
            s.services.update_config(move |c| {
                c.chooser.view_mode = match i {
                    0 => ViewMode::Grid,
                    1 => ViewMode::List,
                    _ => ViewMode::Miller,
                }
            })
        })
        .build(segment_kit(k)),
    );
    p.toggle(
        "Preview in pickers",
        "Show the side preview in Open and Save windows.",
        c.show_preview,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.chooser.show_preview = !c.chooser.show_preview)
        },
    );
    p.toggle(
        "Show hidden files",
        "Keep hidden entries visible in pickers.",
        c.show_hidden,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.chooser.show_hidden = !c.chooser.show_hidden)
        },
    );

    p.section("Sorting");
    p.toggle(
        "Folders first",
        "Sort folders ahead of files in pickers.",
        c.directories_first,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.chooser.directories_first = !c.chooser.directories_first)
        },
    );
    p.toggle(
        "Hidden files last",
        "Sort hidden entries after the rest.",
        c.hidden_last,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.chooser.hidden_last = !c.chooser.hidden_last)
        },
    );
    p.toggle(
        "Descending",
        "Sort from Z to A and largest first.",
        c.sort_descending,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.chooser.sort_descending = !c.chooser.sort_descending)
        },
    );

    p.section("Sizing");
    p.slider(
        "chooser-grid-icon-size",
        "Grid icon size",
        32.0,
        256.0,
        c.grid_icon_size,
        " pt",
        |s: &mut Ui, value| {
            s.services
                .update_config(move |c| c.chooser.grid_icon_size = value);
        },
    );
    p.slider(
        "chooser-list-icon-size",
        "List icon size",
        0.0,
        128.0,
        c.list_icon_size,
        " pt",
        |s: &mut Ui, value| {
            s.services
                .update_config(move |c| c.chooser.list_icon_size = value);
        },
    );
    p.finish()
}

fn keybinds(s: &Ui, k: &Kit, query: &str, settings: &SettingsState) -> Option<El> {
    let config = s.services.config();
    let mut p = Panel::new(k, query);
    let mut category = "";

    for command in actions::COMMANDS {
        if command.category != category {
            category = command.category;
            p.section(category);
        }
        let Some(recorder) = settings.recorders.get(command.id) else {
            continue;
        };
        let owner = settings.conflict_owner.get(command.id).cloned();
        let current = effective_shortcut(&config, command);
        let change_id = command.id;
        let access_id = command.id.to_owned();
        let _ = current;

        let customized = config.keybinds.contains_key(command.id);
        let default = default_shortcut(command);
        let show_reset = customized && default.is_some();
        let reset_id = command.id;
        let reset_default = default.clone();
        let reset = IconButton::new(&lucide::ROTATE_CCW)
            .variant(IconButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .help("Reset to default shortcut")
            .on_press(move |s: &mut Ui| {
                s.services.update_config(move |config| {
                    config.keybinds.remove(reset_id);
                });
                if let Some(state) = s.settings.as_mut() {
                    state.conflict_owner.remove(reset_id);
                    if let Some(recorder) = state.recorders.get_mut(reset_id) {
                        recorder.finish_change(reset_default.clone(), Ok(()));
                    }
                }
            });

        let labels = recorder.keycaps();
        let face = if recorder.is_recording() && recorder.refused().is_none() {
            crate::keycaps::listening(k, format!("keys-{}", command.id), "Press shortcut", &labels)
        } else if labels.is_empty() {
            crate::keycaps::placeholder(k, "Off")
        } else {
            crate::keycaps::tray(
                k,
                format!("keys-{}", command.id),
                crate::keycaps::KeySize::Small,
                &labels,
            )
        };
        let visual = row()
            .key(format!("shortcut-{}", command.id))
            .role("button")
            .label(command.label)
            .focus_on_press()
            .radius(crate::keycaps::tray_radius(k))
            .cursor(rune::Cursor::Pointer)
            .focus_ring(1.5, 2.0, k.c.border_focus)
            .child(face);
        let recorder_el = headless::ShortcutRecorder::new(
            format!("shortcut-{}", command.id),
            recorder,
            visual,
            move |s: &mut Ui| {
                s.settings
                    .as_mut()
                    .and_then(|settings| settings.recorders.get_mut(&access_id))
                    .unwrap_or(&mut s.stray_recorder)
            },
        )
        .label(command.label)
        .allow_unmodified(true)
        .on_change(move |s: &mut Ui, next, _tx| assign_shortcut(s, change_id, next))
        .build();
        let saved = settings
            .saved_at
            .get(command.id)
            .is_some_and(|at| at.elapsed() < std::time::Duration::from_millis(1400));
        let mut control = row().items_center().gap(4.0);
        if show_reset {
            control = control.child(
                el().key(format!("reset-{}", command.id))
                    .child(reset.build(k)),
            );
        }
        if recorder.is_recording() && recorder.rejection().is_none() {
            control = control
                .child(recorder_hint(
                    k,
                    format!("clear-hint-{}", command.id),
                    "⌫",
                    "Clear",
                ))
                .child(recorder_hint(
                    k,
                    format!("cancel-hint-{}", command.id),
                    "Esc",
                    "Cancel",
                ));
        }
        control = control.child(recorder_el);
        if saved {
            control = control.child(rune::icon(&lucide::CHECK, 16.0).color(k.c.success.fg));
        }
        if let Some(rejection) = recorder.rejection() {
            let copy = match (&owner, recorder.refused()) {
                (Some(owner), Some(chord)) => {
                    format!("{} is used by {}.", chord.keycaps().join(" "), owner)
                }
                _ => shortcut_rejection_message(rejection, recorder.refused()),
            };
            control = control.child(crate::keycaps::rejection_alert(k, copy));
        }

        p.custom(
            command.label,
            &format!("{} shortcut. Record a chord or clear it.", command.category),
            row()
                .w_full()
                .min_h(ROW_MIN_H)
                .px(ROW_PX)
                .py(ROW_PY)
                .gap(ROW_GAP)
                .items_center()
                .child(
                    text(command.label.to_owned())
                        .font(title_style(k))
                        .color(k.c.text_base)
                        .grow(1.0)
                        .min_w(0.0)
                        .wrap(),
                )
                .child(control),
        );
    }
    p.finish()
}

fn advanced(s: &Ui, k: &Kit, query: &str, settings: &SettingsState) -> Option<El> {
    let c = &s.services.config().advanced;
    let mut p = Panel::new(k, query);

    p.section("System");
    p.toggle(
        "Agent IPC",
        "Let scripts drive Tally over a local socket.",
        c.ipc,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.advanced.ipc = !c.advanced.ipc)
        },
    );
    p.toggle(
        "Follow symlinks in listings",
        "Classify links by their target.",
        c.follow_symlinks,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.advanced.follow_symlinks = !c.advanced.follow_symlinks)
        },
    );
    p.slider(
        "recent-locations",
        "Recent locations",
        1.0,
        30.0,
        c.recent_locations as f32,
        "",
        |s: &mut Ui, value| {
            s.services
                .update_config(move |c| c.advanced.recent_locations = value as usize);
        },
    );

    p.section("Workers");
    p.slider(
        "listing-workers",
        "Listing workers",
        0.0,
        32.0,
        c.listing_workers as f32,
        "",
        |s: &mut Ui, value| {
            s.services
                .update_config(move |c| c.advanced.listing_workers = value as usize);
        },
    );
    p.slider(
        "thumbnail-workers",
        "Thumbnail workers",
        0.0,
        32.0,
        c.thumbnail_workers as f32,
        "",
        |s: &mut Ui, value| {
            s.services
                .update_config(move |c| c.advanced.thumbnail_workers = value as usize);
        },
    );
    p.slider(
        "search-workers",
        "Search workers",
        0.0,
        32.0,
        c.search_workers as f32,
        "",
        |s: &mut Ui, value| {
            s.services
                .update_config(move |c| c.advanced.search_workers = value as usize);
        },
    );

    p.section("Logging");
    p.field(
        "Log level",
        "Journal priority under systemd. Empty means info.",
        el().key("settings-log-level").w_full().child(
            TextInput::new(&settings.log_level)
                .width(None)
                .placeholder("info")
                .label("Log level")
                .reveal_caret_on_focus(true)
                .on_edit(|s: &mut Ui| match s.settings.as_mut() {
                    Some(owner) => &mut owner.log_level,
                    None => stray(&mut s.stray),
                })
                .on_submit(|s: &mut Ui, _| commit_log_level(s))
                .on_blur(|s: &mut Ui, _| commit_log_level(s))
                .build(k),
        ),
    );
    p.custom(
        "Configuration file",
        "Open the folder holding config.toml.",
        row()
            .w_full()
            .min_h(ROW_MIN_H)
            .px(ROW_PX)
            .py(ROW_PY)
            .gap(ROW_GAP)
            .items_center()
            .child(
                Button::new("Open config.toml")
                    .variant(ButtonVariant::Ghost)
                    .on_press(crate::actions::open_config_folder)
                    .build(k),
            )
            .child(
                text(crate::diagnostics::shown_path(&s.services.config_path()))
                    .font(description_style(k))
                    .color(k.c.text_muted)
                    .wrap_anywhere()
                    .grow(1.0)
                    .min_w(0.0),
            ),
    );
    p.finish()
}

fn section_heading(k: &Kit, title: &str, first: bool) -> El {
    row()
        .w_full()
        .pt(if first {
            SECTION_GAP_FIRST
        } else {
            SECTION_GAP
        })
        .pb(8.0)
        .px(ROW_PX)
        .child(
            text(title.to_owned())
                .font(k.ty.body_medium)
                .color(k.c.text_base),
        )
}

fn row_text(k: &Kit, title: &str, description: &str) -> El {
    col()
        .gap(2.0)
        .grow(1.0)
        .min_w(0.0)
        .child(
            text(title.to_owned())
                .font(title_style(k))
                .color(k.c.text_base)
                .wrap(),
        )
        .child(
            text(description.to_owned())
                .font(description_style(k))
                .color(k.c.text_muted)
                .wrap(),
        )
}

fn interface_stepper(k: &Kit, scale: f32) -> El {
    use tally_core::config::INTERFACE_SCALES;
    let first = INTERFACE_SCALES[0];
    let last = INTERFACE_SCALES[INTERFACE_SCALES.len() - 1];
    let label = format!("{:.0}%", scale * 100.0);
    row()
        .key("interface-size")
        .role("group")
        .gap(4.0)
        .items_center()
        .child(
            IconButton::new(&lucide::MINUS)
                .variant(IconButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .help("Smaller")
                .shortcut("Ctrl+Alt+Minus")
                .disabled(scale <= first + 0.001)
                .on_press(|s: &mut Ui| actions::step_interface_scale(s, -1))
                .build(k),
        )
        .child(
            el().w(56.0)
                .center()
                .child(text(label).font(k.ty.ui_medium).color(k.c.text_base)),
        )
        .child(
            IconButton::new(&lucide::PLUS)
                .variant(IconButtonVariant::Neutral)
                .control_size(ControlSize::Small)
                .help("Larger")
                .shortcut("Ctrl+Alt+Plus")
                .disabled(scale >= last - 0.001)
                .on_press(|s: &mut Ui| actions::step_interface_scale(s, 1))
                .build(k),
        )
        .child(
            Button::new("Reset")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Small)
                .disabled((scale - 1.0).abs() < 0.001)
                .on_press(|s: &mut Ui| actions::step_interface_scale(s, 0))
                .build(k),
        )
}

fn toggle_row(
    k: &Kit,
    title: &str,
    description: &str,
    value: bool,
    toggle: impl Fn(&mut Ui) + Clone + 'static,
) -> El {
    row()
        .w_full()
        .min_h(ROW_MIN_H)
        .px(ROW_PX)
        .py(ROW_PY)
        .gap(ROW_GAP)
        .items_center()
        .child(row_text(k, title, description).on_press(toggle.clone()))
        .child(
            Switch::new(value)
                .label(title)
                .hide_label()
                .on_toggle(toggle)
                .build(k),
        )
}

fn choice_row(k: &Kit, title: &str, description: &str, control: El) -> El {
    row()
        .w_full()
        .min_h(ROW_MIN_H)
        .px(ROW_PX)
        .py(ROW_PY)
        .gap(ROW_GAP)
        .flex_wrap()
        .items_center()
        .child(
            row_text(k, title, description)
                .w(ROW_LABEL_MIN)
                .min_w(ROW_LABEL_MIN),
        )
        .child(control.label(title.to_owned()))
}

fn field_row(k: &Kit, title: &str, description: &str, field: El) -> El {
    col()
        .w_full()
        .min_h(ROW_MIN_H)
        .px(ROW_PX)
        .py(ROW_PY)
        .gap(ROW_GAP)
        .child(row_text(k, title, description))
        .child(field)
}

#[allow(clippy::too_many_arguments)]
fn slider_row(
    k: &Kit,
    key: &str,
    title: &str,
    min: f32,
    max: f32,
    value: f32,
    unit: &str,
    on_change: impl Fn(&mut Ui, f32) + 'static,
) -> El {
    let shown = if value <= 0.0 && min <= 0.0 {
        "Auto".to_owned()
    } else {
        format!("{value:.0}{unit}")
    };
    row()
        .w_full()
        .min_h(ROW_MIN_H)
        .px(ROW_PX)
        .py(ROW_PY)
        .gap(ROW_GAP)
        .flex_wrap()
        .items_center()
        .child(
            text(title.to_owned())
                .font(title_style(k))
                .color(k.c.text_base)
                .w(ROW_LABEL_MIN)
                .min_w(ROW_LABEL_MIN)
                .grow(1.0)
                .wrap(),
        )
        .child(
            row()
                .gap(ROW_GAP)
                .grow(1.0)
                .justify_end()
                .items_center()
                .child(
                    row().w(96.0).justify_end().child(
                        text(shown.clone())
                            .font(description_style(k))
                            .color(k.c.text_muted),
                    ),
                )
                .child(
                    Slider::new(key.to_owned(), value)
                        .label(title.to_owned())
                        .hide_label()
                        .range(min..=max)
                        .width(180.0)
                        .value_text(shown)
                        .on_change(move |s: &mut Ui, value, _| on_change(s, value))
                        .build(k),
                ),
        )
}

fn commit_terminal(s: &mut Ui) {
    let value = s
        .settings
        .as_ref()
        .map(|state| state.terminal.text.trim().to_owned())
        .unwrap_or_default();
    if s.services.config().general.terminal_command != value {
        s.services
            .update_config(move |config| config.general.terminal_command = value);
    }
}

fn commit_log_level(s: &mut Ui) {
    let value = s
        .settings
        .as_ref()
        .map(|state| state.log_level.text.trim().to_owned())
        .unwrap_or_default();
    if s.services.config().advanced.log_level != value {
        s.services
            .update_config(move |config| config.advanced.log_level = value);
    }
}

pub fn command_keycaps(config: &Config, command: &actions::Command) -> Vec<String> {
    effective_shortcut(config, command)
        .map(|shortcut| shortcut.keycaps())
        .unwrap_or_default()
}

fn effective_shortcut(config: &Config, command: &actions::Command) -> Option<Shortcut> {
    match config.keybinds.get(command.id) {
        Some(bindings) => bindings.first().and_then(|value| value.parse().ok()),
        None => default_shortcut(command),
    }
}

fn command_chords(config: &Config, command: &actions::Command) -> Vec<Shortcut> {
    match config.keybinds.get(command.id) {
        Some(bindings) => bindings
            .iter()
            .filter_map(|value| value.parse().ok())
            .collect(),
        None => default_shortcut(command).into_iter().collect(),
    }
}

fn default_shortcut(command: &actions::Command) -> Option<Shortcut> {
    if command.shortcut.is_empty() {
        None
    } else {
        command.shortcut.parse().ok()
    }
}

fn assign_shortcut(
    ui: &mut Ui,
    id: &'static str,
    next: Option<&Shortcut>,
) -> Result<(), ShortcutError> {
    let next = next.cloned();
    let config = ui.services.config();
    if let Some(shortcut) = &next {
        for command in actions::COMMANDS {
            if command.id == id {
                continue;
            }
            if command_chords(&config, command).contains(shortcut) {
                if let Some(state) = ui.settings.as_mut() {
                    state
                        .conflict_owner
                        .insert(id.to_owned(), command.label.to_owned());
                }
                return Err(ShortcutError::Conflict);
            }
        }
    }
    let Some(command) = actions::COMMANDS.iter().find(|command| command.id == id) else {
        return Err(ShortcutError::InvalidAccelerator(id.to_owned()));
    };
    let default = default_shortcut(command);
    ui.services.update_config(move |config| match &next {
        None => {
            config.keybinds.insert(id.to_owned(), Vec::new());
        }
        Some(shortcut) if Some(shortcut) == default.as_ref() => {
            config.keybinds.remove(id);
        }
        Some(shortcut) => {
            config
                .keybinds
                .insert(id.to_owned(), vec![shortcut.to_string()]);
        }
    });
    if let Some(state) = ui.settings.as_mut() {
        state.conflict_owner.remove(id);
        state
            .saved_at
            .insert(id.to_owned(), std::time::Instant::now());
    }
    Ok(())
}

fn column_order(config: &Config) -> Vec<SortKey> {
    const ALL: [SortKey; 11] = [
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
    ];
    let mut order = Vec::with_capacity(ALL.len());
    for key in config.columns.order.iter().copied().chain(ALL) {
        if ALL.contains(&key) && !order.contains(&key) {
            order.push(key);
        }
    }
    order
}

fn move_column(ui: &mut Ui, key: SortKey, delta: isize) {
    ui.services.update_config(move |config| {
        let mut order = column_order(config);
        let Some(position) = order.iter().position(|entry| *entry == key) else {
            return;
        };
        let target = position as isize + delta;
        if target < 0 || target >= order.len() as isize {
            return;
        }
        order.swap(position, target as usize);
        config.columns.order = order;
    });
}

struct Panel<'a> {
    k: &'a Kit,
    query: &'a str,
    rows: Vec<El>,
    section: Option<&'static str>,
    section_rows: Vec<El>,
}

impl<'a> Panel<'a> {
    fn new(k: &'a Kit, query: &'a str) -> Panel<'a> {
        Panel {
            k,
            query,
            rows: Vec::new(),
            section: None,
            section_rows: Vec::new(),
        }
    }

    fn section(&mut self, title: &'static str) {
        self.flush();
        self.section = Some(title);
    }

    fn toggle(
        &mut self,
        title: &str,
        description: &str,
        value: bool,
        toggle: impl Fn(&mut Ui) + Clone + 'static,
    ) {
        if let Some(key) = self.admit(title, description) {
            let row = toggle_row(self.k, title, description, value, toggle);
            self.push_row(key, row);
        }
    }

    fn choice(&mut self, title: &str, description: &str, control: El) {
        if let Some(key) = self.admit(title, description) {
            let row = choice_row(self.k, title, description, control);
            self.push_row(key, row);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn slider(
        &mut self,
        key: &str,
        title: &str,
        min: f32,
        max: f32,
        value: f32,
        unit: &str,
        on_change: impl Fn(&mut Ui, f32) + 'static,
    ) {
        if let Some(row_key) = self.admit(title, "") {
            let row = slider_row(self.k, key, title, min, max, value, unit, on_change);
            self.push_row(row_key, row);
        }
    }

    fn field(&mut self, title: &str, description: &str, field: El) {
        if let Some(key) = self.admit(title, description) {
            let row = field_row(self.k, title, description, field);
            self.push_row(key, row);
        }
    }

    fn custom(&mut self, title: &str, description: &str, row: El) {
        if let Some(key) = self.admit(title, description) {
            self.push_row(key, row);
        }
    }

    fn admit(&mut self, title: &str, description: &str) -> Option<String> {
        let tab = CAPTURE_TAB.with(|t| t.get());
        let key = setting_key(tab, title);
        let capturing = CAPTURE.with(|c| {
            let mut c = c.borrow_mut();
            match c.as_mut() {
                Some(items) => {
                    items.push(SettingItem {
                        tab,
                        title: title.to_owned(),
                        description: description.to_owned(),
                        key: key.clone(),
                    });
                    true
                }
                None => false,
            }
        });
        if capturing || !self.hit(title, description) {
            return None;
        }
        Some(key)
    }

    fn push_row(&mut self, key: String, row: El) {
        let flashing = FLASH.with(|f| f.borrow().as_deref() == Some(key.as_str()));
        self.section_rows.push(
            col()
                .key(key)
                .w_full()
                .radius(self.k.radius.md)
                .fill(if flashing {
                    self.k.selection()
                } else {
                    rune::Color::TRANSPARENT
                })
                .child(row),
        );
    }

    fn hit(&self, title: &str, description: &str) -> bool {
        if self.query.is_empty() {
            return true;
        }
        title.to_lowercase().contains(self.query) || description.to_lowercase().contains(self.query)
    }

    fn flush(&mut self) {
        let Some(title) = self.section.take() else {
            self.section_rows.clear();
            return;
        };
        if self.section_rows.is_empty() {
            return;
        }
        let mut card = col().w_full().radius(10.0).fill(self.k.c.layer_01);
        for (index, entry) in self.section_rows.drain(..).enumerate() {
            if index > 0 {
                card = card.child(el().w_full().h(1.0).fill(self.k.c.border_muted));
            }
            card = card.child(entry);
        }
        let first = self.rows.is_empty();
        self.rows.push(section_heading(self.k, title, first));
        self.rows.push(crate::depth::raised(self.k, card));
    }

    fn finish(mut self) -> Option<El> {
        self.flush();
        if self.rows.is_empty() {
            None
        } else {
            Some(col().w_full().gap(8.0).children(self.rows))
        }
    }
}

fn accent_swatches(config: &Config, k: &Kit, dark: bool) -> El {
    let current = config.appearance.accent.clone().filter(|a| !a.is_empty());
    let names = [
        "ember", "blue", "mint", "coral", "lilac", "yuzu", "solaris", "apple",
    ];
    let swatch = |key: String, color: rune::Color, selected: bool, tip: String| {
        el().key(key)
            .role("radio")
            .label(tip.clone())
            .checked(selected)
            .focus_selected(selected)
            .focusable(true)
            .size(ACCENT_SWATCH, ACCENT_SWATCH)
            .radius(ACCENT_SWATCH / 2.0)
            .fill(color)
            .border(
                if selected { 2.0 } else { 1.0 },
                if selected {
                    k.c.text_base
                } else {
                    k.c.border_muted
                },
            )
            .cursor(rune::Cursor::Pointer)
            .help(tip)
    };
    let default_color = rune_theme_opencode::kit(dark).c.bg_accent;
    let mut row = row()
        .role("radiogroup")
        .label("Accent")
        .focus_group()
        .w_full()
        .flex_wrap()
        .gap(8.0)
        .items_center()
        .py(2.0)
        .child(
            swatch(
                "accent-default".into(),
                default_color,
                current.is_none(),
                "Default".into(),
            )
            .on_press(|s: &mut Ui| s.services.update_config(|c| c.appearance.accent = None)),
        )
        .child(
            text("Default")
                .font(k.ty.text_xsmall)
                .color(k.c.text_muted)
                .a11y_hidden()
                .mr(8.0),
        );
    for name in names {
        let color = rune_theme_opencode::scale(name, dark, 9);
        let mut tip = name.to_string();
        tip[..1].make_ascii_uppercase();
        row = row.child(
            swatch(
                format!("accent-{name}"),
                color,
                current.as_deref() == Some(name),
                tip,
            )
            .on_press(move |s: &mut Ui| {
                let name = name.to_string();
                s.services
                    .update_config(move |c| c.appearance.accent = Some(name));
            }),
        );
    }
    row
}

fn recorder_hint(k: &Kit, key: String, cap: &str, label: &str) -> El {
    row()
        .key(key)
        .gap(4.0)
        .mr(4.0)
        .items_center()
        .child(crate::keycaps::cap(
            k,
            cap,
            crate::keycaps::KeySize::Small,
            false,
        ))
        .child(
            text(label.to_owned())
                .font(k.ty.text_xsmall)
                .color(k.c.text_muted),
        )
}

pub fn segment_kit(k: &Kit) -> &Kit {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock, PoisonError};
    if !k.dark {
        return k;
    }
    static CACHE: OnceLock<Mutex<HashMap<usize, &'static Kit>>> = OnceLock::new();
    let mut cache = CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    cache.entry(k as *const Kit as usize).or_insert_with(|| {
        let mut lifted = k.clone();
        lifted.c.bg_base = k.c.layer_03;
        Box::leak(Box::new(lifted))
    })
}

#[cfg(test)]
mod tests {
    use rune::{Env, Runtime};

    use crate::keys::tests::Fixture;
    use crate::state::Ui;

    const NAMED_ROLES: [&str; 4] = ["slider", "radiogroup", "switch", "radio"];

    #[test]
    fn every_setting_control_has_a_name() {
        let mut f = Fixture::new(&["a.txt"]);
        for tab in 0..super::TABS.len() {
            f.set(|s| crate::actions::show_settings(s, Some(tab)));
            for e in f.rt.elements() {
                if NAMED_ROLES.contains(&e.role) {
                    let named = e.label.as_deref().is_some_and(|l| !l.trim().is_empty());
                    assert!(named, "unnamed {} {:?} on tab {tab}", e.role, e.key);
                }
            }
        }
    }

    fn switch_view(s: &Ui, cx: &mut rune::Cx<Ui>) -> rune::El {
        let k = crate::view::kit_for(s, cx);
        super::toggle_row(
            k,
            "Show previews",
            "Shows the preview column.",
            s.preview_open,
            |s: &mut Ui| s.preview_open = !s.preview_open,
        )
        .key("row")
    }

    #[test]
    fn clicking_a_switch_label_toggles_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut ui = Ui::new(
            Some(tally_core::location::Location::local(
                dir.path().to_path_buf(),
            )),
            None,
        );
        ui.preview_open = false;
        let mut rt = Runtime::new(ui, switch_view, (600.0, 120.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let title = rt
            .elements()
            .into_iter()
            .find(|e| e.text.as_deref() == Some("Show previews"))
            .expect("title text");
        let [x, y, w, h] = title.rect;
        rt.pointer_down(x + w / 2.0, y + h / 2.0);
        rt.pointer_up(x + w / 2.0, y + h / 2.0);
        rt.frame(0.1);
        assert!(
            rt.state.preview_open,
            "clicking the title should turn the switch on"
        );
        let description = rt
            .elements()
            .into_iter()
            .find(|e| e.text.as_deref() == Some("Shows the preview column."))
            .expect("description text");
        let [x, y, w, h] = description.rect;
        rt.pointer_down(x + w / 2.0, y + h / 2.0);
        rt.pointer_up(x + w / 2.0, y + h / 2.0);
        rt.frame(0.2);
        assert!(!rt.state.preview_open);
    }
}
