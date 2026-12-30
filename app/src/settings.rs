mod bundled;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::lucide;
use rune::{
    Cx, El, FocusGroupAxis, Key, KeyEvent, ScrollSpec, Shortcut, ShortcutError, TextEdit,
    TextStyle, Tx, col, el, row, text,
};
use rune_kit::{
    Button, ButtonVariant, Callout, ColorPicker, ControlSize, Hsv, IconButton, IconButtonVariant,
    Keybind, Kit, Placement, Popover, ScrollBar, SegmentedControl, ShortcutRecorderState, Slider,
    Switch, TextInput, headless, shortcut_rejection_message,
};

use tally_core::config::{
    ActivationMode, ColorScheme, Config, DateFormat, Density, DropAction, FilenameTruncation,
    IconTheme, PaletteSearch, ThumbnailPolicy, TimeFormat, ToolbarItem, TypingMode, ViewMode,
};
use tally_core::defaults::Defaults;
use tally_core::entry::{GroupKey, SortKey};
use tally_core::plugins::{Bundled, PluginRecord};

use crate::actions;
use crate::plugins::PluginCatalog;
use crate::services::Services;
use crate::state::{Ui, stray};

const LOG_LEVELS: [(&str, &str); 6] = [
    ("Off", "off"),
    ("Errors", "error"),
    ("Warnings", "warn"),
    ("Info", "info"),
    ("Debug", "debug"),
    ("Trace", "trace"),
];
const ROW_PX: f32 = 12.0;
const ROW_PY: f32 = 8.0;
const ROW_MIN_H: f32 = 48.0;
const ROW_GAP: f32 = 16.0;
const ROW_LABEL_MIN: f32 = 200.0;
const VIM_CHOICE_GAP: f32 = 8.0;
const NAV_W: f32 = 240.0;
const NARROW_NAV_W: f32 = 180.0;
const COMPACT_NAV_W: f32 = 48.0;
const PAGE_PX: f32 = 32.0;
const NARROW_PAGE_PX: f32 = 16.0;
const ACCENT_SWATCH: f32 = 20.0;
const ACCENT_GAP: f32 = 12.0;
const ACCENT_PAD: f32 = 12.0;
const ACCENT_PICKER: [f32; 2] = [224.0, 144.0];
const ACCENT_POPOVER: &str = "accent-picker";
const ACCENT_CONTENT: &str = "accent-picker-panel";
const ACCENT_PLANE: &str = "square";
const ACCENT_SWATCHES: [&str; 8] = [
    "#e5484d", "#f76b15", "#e2a336", "#30a46c", "#12a594", "#0090ff", "#8e4ec6", "#e93d82",
];
pub const ACCENTS: [&str; 8] = [
    "ember", "blue", "mint", "coral", "lilac", "yuzu", "solaris", "apple",
];
const CRUMB_H: f32 = 24.0;
const CRUMB_PX: f32 = 4.0;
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

const GENERAL_TAB: usize = 0;
const THUMBNAILS_TAB: usize = 5;
const SAVED_SHOWN: std::time::Duration = std::time::Duration::from_millis(1400);
const LOOK_AGAIN: std::time::Duration = std::time::Duration::from_secs(3);
pub const SHORTCUTS_TAB: usize = 7;
pub const PLUGINS_TAB: usize = 8;
#[cfg(test)]
pub const ADVANCED_TAB: usize = 9;
const PERMISSIONS_NOTE: &str = "Plugins run with your permissions.";
const SANDBOX_NOTE: &str = "Previewers run in a restricted sandbox.";
const EXCLUDED_FOLDERS_PAGE: &str = "Excluded folders";

pub struct AccentPick {
    hsv: Hsv,
    hex: TextEdit,
}

pub struct SettingsState {
    pub accent: Option<AccentPick>,
    pub tab: usize,
    pub cache_size: Option<u64>,
    pub search: TextEdit,
    pub terminal: TextEdit,
    pub search_exclude_input: TextEdit,
    pub show_default_excludes: bool,
    pub recorders: HashMap<String, ShortcutRecorderState>,
    pub conflict_owner: HashMap<String, String>,
    pub saved_at: HashMap<String, std::time::Instant>,
    pub highlight: Option<(String, std::time::Instant)>,
    pub restore_armed: Option<std::time::Instant>,
    pub page: Option<PathBuf>,
    pub is_default: Option<bool>,
    pub choosing_default: bool,
    pub looked_at: Option<std::time::Instant>,
    pub plugin_fields: HashMap<(String, String), TextEdit>,
    pub plugin_settings_undo: Option<(
        String,
        std::collections::BTreeMap<String, tally_core::plugins::SettingValue>,
    )>,
}

impl SettingsState {
    pub fn new() -> SettingsState {
        let services = Services::global();
        let config = services.config();
        let mut recorders = HashMap::new();
        for command in actions::COMMANDS {
            recorders.insert(
                command.id.to_owned(),
                ShortcutRecorderState::new(effective_shortcut(&config, command)),
            );
        }
        let mut plugin_fields = HashMap::new();
        {
            let catalog = services.plugins();
            for action in catalog.all_enabled_actions() {
                let bound = config
                    .keybinds
                    .get(&action.full_id)
                    .and_then(|list| list.first())
                    .and_then(|s| s.parse().ok());
                recorders.insert(action.full_id, ShortcutRecorderState::new(bound));
            }
            for record in &catalog.records {
                let Some(manifest) = &record.manifest else {
                    continue;
                };
                let values = record.settings_for(&catalog.store);
                for def in &manifest.settings {
                    if matches!(def.kind, tally_core::plugins::SettingKind::String { .. }) {
                        let initial = values
                            .get(&def.key)
                            .and_then(|v| v.as_str())
                            .unwrap_or_default();
                        plugin_fields
                            .insert((record.id.clone(), def.key.clone()), TextEdit::new(initial));
                    }
                }
            }
        }
        SettingsState {
            accent: None,
            tab: 0,
            cache_size: None,
            search: TextEdit::new(""),
            terminal: TextEdit::new(config.general.terminal_command.clone()),
            search_exclude_input: TextEdit::new(""),
            show_default_excludes: false,
            recorders,
            conflict_owner: HashMap::new(),
            saved_at: HashMap::new(),
            highlight: None,
            restore_armed: None,
            page: None,
            is_default: None,
            choosing_default: false,
            looked_at: None,
            plugin_fields,
            plugin_settings_undo: None,
        }
    }
}

const ROW_ICON: f32 = 16.0;

pub const TABS: &[(&str, &str)] = &[
    ("General", "Opening, typing, drops"),
    ("Appearance", "Theme, size, panes"),
    ("Toolbar", "Buttons and order"),
    ("Views", "Mode, zoom, sorting"),
    ("List Columns", "Details and order"),
    ("Thumbnails", "Previews and cache"),
    ("File Picker", "Open and save windows"),
    ("Keyboard Shortcuts", "Keys for every command"),
    ("Plugins", "Devices, drives, scripts"),
    ("Advanced", "Scripting and logs"),
];

pub const TAB_ICONS: &[&rune::Icon] = &[
    &lucide::SETTINGS,
    &lucide::PALETTE,
    &lucide::PANEL_TOP,
    &lucide::LAYOUT_GRID,
    &lucide::TABLE_2,
    &lucide::IMAGE,
    &lucide::FOLDER_OPEN,
    &lucide::KEYBOARD,
    &lucide::PLUG,
    &lucide::SLIDERS_HORIZONTAL,
];

#[derive(Clone)]
pub struct SettingItem {
    pub tab: usize,
    pub title: String,
    pub description: String,
    pub key: String,
    pub page: Option<PathBuf>,
}

impl SettingItem {
    pub fn tab_label(&self) -> &'static str {
        TABS[self.tab.min(TABS.len() - 1)].0
    }
}

type CachedIndex = (std::sync::Arc<Config>, u64, std::rc::Rc<Vec<SettingItem>>);

thread_local! {
    static CAPTURE: std::cell::RefCell<Option<Vec<SettingItem>>> = const { std::cell::RefCell::new(None) };
    static CAPTURE_TAB: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static FLASH: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    static INDEX: std::cell::RefCell<Option<CachedIndex>> = const { std::cell::RefCell::new(None) };
}

fn setting_key(tab: usize, page: Option<&Path>, title: &str) -> String {
    let page = page
        .and_then(Path::file_name)
        .unwrap_or_default()
        .to_string_lossy();
    let slug: String = format!("{page} {title}")
        .trim_start()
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
    let stamp = s.services.plugins_stamp();
    if let Some(cached) = INDEX.with(|i| {
        i.borrow()
            .as_ref()
            .filter(|(c, at, _)| std::sync::Arc::ptr_eq(c, &config) && *at == stamp)
            .map(|(_, _, items)| items.clone())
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
    INDEX.with(|i| *i.borrow_mut() = Some((config, stamp, items.clone())));
    items
}

pub fn go(s: &mut Ui, tab: usize, page: Option<PathBuf>) {
    let Some(state) = s.settings.as_mut() else {
        return;
    };
    state.tab = tab;
    state.page = page;
    state.plugin_settings_undo = None;
    state.looked_at = None;
    if !state.search.text.is_empty() {
        state.search.replace_text("");
        state.search.focused = false;
    }
    if tab == PLUGINS_TAB && state.page.is_none() {
        s.services.refresh_plugins();
    }
}

pub fn open_plugin(s: &mut Ui, which: Bundled) {
    actions::show_settings(s, None);
    go(s, PLUGINS_TAB, Some(PathBuf::from(which.id())));
}

fn go_up(s: &mut Ui) -> bool {
    let Some(tab) = s
        .settings
        .as_ref()
        .filter(|state| state.page.is_some())
        .map(|state| state.tab)
    else {
        return false;
    };
    go(s, tab, None);
    true
}

pub fn reveal(s: &mut Ui, item: &SettingItem, tx: &mut Tx) {
    actions::show_settings(s, None);
    go(s, item.tab, item.page.clone());
    if let Some(state) = s.settings.as_mut() {
        state.highlight = Some((item.key.clone(), std::time::Instant::now()));
    }
    tx.scroll_center(item.key.clone());
}

fn look_at_defaults(s: &mut Ui) {
    s.services.offload(
        s.id,
        || Defaults::here().is_tally(),
        |s, _, is_default| {
            if let Some(state) = s.settings.as_mut()
                && !state.choosing_default
            {
                state.is_default = Some(is_default);
            }
        },
    );
}

fn choose_default(s: &mut Ui, tally: bool) {
    let Some(state) = s.settings.as_mut().filter(|state| !state.choosing_default) else {
        return;
    };
    state.choosing_default = true;
    s.services.offload(
        s.id,
        move || {
            let defaults = Defaults::here();
            let done = defaults.set(tally);
            crate::portal::answer_for_files(defaults.answers_for_files());
            (done, defaults.is_tally())
        },
        move |s, _, (done, is_default)| {
            if let Some(state) = s.settings.as_mut() {
                state.choosing_default = false;
                state.is_default = Some(is_default);
            }
            if let Err(error) = done {
                actions::error_with_location(
                    s,
                    "Could not finish changing the default file manager",
                    format!("{error:#}"),
                    Some("Default File Manager"),
                );
            }
        },
    );
}

pub fn poll(s: &mut Ui, tx: &mut Tx) -> bool {
    let Some(state) = s.settings.as_mut() else {
        return false;
    };
    if !s.away && matches!(state.tab, GENERAL_TAB | PLUGINS_TAB | THUMBNAILS_TAB) {
        match state.looked_at.map(|at| at.elapsed()) {
            Some(age) if age < LOOK_AGAIN => tx.wake_after(LOOK_AGAIN - age),
            _ => {
                state.looked_at = Some(std::time::Instant::now());
                let (general, plugins) = (state.tab == GENERAL_TAB, state.tab == PLUGINS_TAB);
                if general {
                    look_at_defaults(s);
                } else {
                    crate::bundled::look(s);
                }
                if plugins && crate::nearby::is_on(s, Bundled::Tailscale) {
                    crate::nearby::ask_after_tailscale(s);
                }
                tx.wake_after(LOOK_AGAIN);
            }
        }
    }
    let Some(state) = s.settings.as_mut() else {
        return false;
    };
    if state.tab == THUMBNAILS_TAB && state.cache_size.is_none() {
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

pub fn view(s: &Ui, cx: &mut Cx<Ui>, layer: &mut Vec<El>, settings: &SettingsState) -> El {
    let k = crate::view::kit_for(s, cx);
    FLASH.with(|f| *f.borrow_mut() = settings.highlight.as_ref().map(|(key, _)| key.clone()));
    let query = settings.search.text.trim().to_lowercase();
    let narrow = s.window_size[0] < crate::view::NARROW_WIDTH;
    let compact = s.window_size[0] < crate::view::COMPACT_WIDTH;

    let mut nav = col()
        .key("settings-nav")
        .w(match (compact, narrow) {
            (true, _) => COMPACT_NAV_W,
            (_, true) => NARROW_NAV_W,
            _ => NAV_W,
        })
        .h_full()
        .min_h(0.0)
        .px(8.0)
        .pb(8.0)
        .gap(2.0)
        .fill(k.c.layer_01)
        .border_sides([0.0, 1.0, 0.0, 0.0], k.c.border_muted);
    let search = el()
        .key("settings-search")
        .h(SETTINGS_HEADER_H)
        .center_y()
        .child({
            let mut input = TextInput::new(&settings.search)
                .width(None)
                .label("Search settings")
                .placeholder("Search settings")
                .leading_icon(&lucide::SEARCH)
                .on_key(|s: &mut Ui, ev, _| wants_up(ev) && go_up(s))
                .on_edit(|s: &mut Ui| match s.settings.as_mut() {
                    Some(owner) => &mut owner.search,
                    None => stray(&mut s.stray),
                });
            if !settings.search.text.is_empty() {
                input = input.clear_button().on_action(clear_search);
            }
            input.build(k)
        });
    let (nav_search, page_search) = if compact {
        (None, Some(search.grow(1.0).min_w(0.0)))
    } else {
        (Some(search.w_full()), None)
    };
    nav = match nav_search {
        Some(search) => nav.child(search),
        None => nav.pt(8.0),
    };

    let custom = s.services.config().appearance.accent.is_some();
    accent_popover(k, custom, settings, layer);

    let mut nav_list = col()
        .w_full()
        .gap(2.0)
        .role("tablist")
        .label("Settings sections")
        .focus_group()
        .focus_group_axis(FocusGroupAxis::Vertical)
        .focus_group_active(format!("settings-tab-{}", settings.tab));
    for (index, (label, _description)) in TABS.iter().enumerate() {
        let active = query.is_empty() && settings.tab == index;
        let tab = row()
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
            .role("tab")
            .label(*label)
            .a11y_selected(active)
            .focusable(true)
            .on_press(move |s: &mut Ui| go(s, index, None))
            .child(rune::icon(TAB_ICONS[index], 16.0).color(if active {
                k.c.icon_base
            } else {
                k.c.icon_muted
            }));
        nav_list = nav_list.child(if compact {
            tab.help(*label)
        } else {
            tab.child(text(*label).font(k.ty.ui_compact).color(if active {
                k.c.text_base
            } else {
                k.c.text_muted
            }))
        });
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
                        .child(row().px(ROW_PX - CRUMB_PX).child(crumb(k, label, move |s| {
                            go(s, index, None);
                        })))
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
    let tab_name = TABS[settings.tab.min(TABS.len() - 1)].0;
    let page = settings.page.as_ref().filter(|_| query.is_empty());
    let on_plugins_tab = query.is_empty() && settings.tab == PLUGINS_TAB;
    let tight = compact || narrow;
    let armed = !on_plugins_tab
        && settings
            .restore_armed
            .is_some_and(|at| at.elapsed() < RESTORE_CONFIRM);
    let restore: Option<El> = if on_plugins_tab {
        page.and_then(|detail_path| {
            let catalog = s.services.plugins();
            let record = catalog.record_by_path(detail_path)?;
            let has_settings = !catalog.store.broken
                && record.problem.is_none()
                && record
                    .manifest
                    .as_ref()
                    .is_some_and(|m| !m.settings.is_empty());
            let pid_owned = record.id.clone();
            drop(catalog);
            if !has_settings {
                return None;
            }
            let can_undo = settings
                .plugin_settings_undo
                .as_ref()
                .is_some_and(|(id, _)| id == &pid_owned);
            let label = if can_undo { "Undo" } else { "Restore defaults" };
            let btn = if tight {
                IconButton::new(&lucide::ROTATE_CCW)
                    .variant(IconButtonVariant::GhostMuted)
                    .help(label)
                    .on_press(move |s: &mut Ui| {
                        if can_undo {
                            undo_plugin_defaults(s, &pid_owned);
                        } else {
                            restore_plugin_defaults(s, &pid_owned);
                        }
                    })
                    .build(k)
                    .press_scale(crate::view::PRESS_SCALE)
            } else {
                Button::new(label)
                    .variant(ButtonVariant::GhostMuted)
                    .control_size(ControlSize::Small)
                    .icon(&lucide::ROTATE_CCW)
                    .on_press(move |s: &mut Ui| {
                        if can_undo {
                            undo_plugin_defaults(s, &pid_owned);
                        } else {
                            restore_plugin_defaults(s, &pid_owned);
                        }
                    })
                    .build(k)
                    .press_scale(crate::view::PRESS_SCALE)
            };
            Some(btn)
        })
    } else if page.is_some() {
        None
    } else {
        let btn = Button::new(if armed {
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
        .on_press(move |s: &mut Ui| restore_defaults(s, armed))
        .build(k)
        .press_scale(crate::view::PRESS_SCALE);
        let btn = if armed {
            btn.no_press_on_return()
        } else if tight {
            IconButton::new(&lucide::ROTATE_CCW)
                .variant(IconButtonVariant::GhostMuted)
                .help("Restore defaults")
                .on_press(move |s: &mut Ui| restore_defaults(s, armed))
                .build(k)
                .press_scale(crate::view::PRESS_SCALE)
        } else {
            btn
        };
        Some(btn)
    };
    let header = row()
        .key("settings-header")
        .w_full()
        .h(SETTINGS_HEADER_H)
        .pl(if compact { 8.0 } else { 20.0 - CRUMB_PX })
        .pr(if compact { 8.0 } else { 10.0 })
        .gap(8.0)
        .items_center()
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_muted)
        .children((compact && page.is_some()).then(|| {
            IconButton::new(&lucide::CHEVRON_LEFT)
                .variant(IconButtonVariant::GhostMuted)
                .help(tab_name)
                .shortcut("Alt+Left")
                .on_press(|s: &mut Ui| {
                    go_up(s);
                })
                .build(k)
                .press_scale(crate::view::PRESS_SCALE)
        }))
        .children(
            (!compact && !(tight && armed))
                .then(|| breadcrumb(s, k, tab_name, page, !query.is_empty())),
        )
        .child(
            page_search
                .filter(|_| !armed)
                .unwrap_or_else(|| el().grow(1.0)),
        )
        .children(restore)
        .child(
            IconButton::new(&lucide::X)
                .variant(IconButtonVariant::GhostMuted)
                .help("Close settings")
                .shortcut("Esc")
                .on_press(|s: &mut Ui| s.settings = None)
                .build(k)
                .press_scale(crate::view::PRESS_SCALE),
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

fn crumb(k: &Kit, label: &str, press: impl Fn(&mut Ui) + 'static) -> El {
    row()
        .key(format!("crumb-{label}"))
        .h(CRUMB_H)
        .px(CRUMB_PX)
        .items_center()
        .radius(k.radius.sm)
        .hover(k.c.hover)
        .cursor(rune::Cursor::Pointer)
        .role("link")
        .label(label.to_owned())
        .focusable(true)
        .on_press(press)
        .child(text(label.to_owned()).font(k.ty.ui).color(k.c.text_muted))
}

fn breadcrumb(s: &Ui, k: &Kit, tab_name: &str, page: Option<&PathBuf>, searching: bool) -> El {
    let slash = || text("/").font(k.ty.ui).color(k.c.text_faint);
    let here = |label: String| {
        el().min_w(0.0).shrink().px(CRUMB_PX).child(
            text(label)
                .font(k.ty.ui_medium)
                .color(k.c.text_base)
                .truncate(),
        )
    };
    let mut path = row()
        .key("settings-breadcrumb")
        .role("navigation")
        .min_w(0.0)
        .shrink()
        .gap(2.0)
        .items_center()
        .child(crumb(k, "Settings", |s| go(s, 0, None)))
        .child(slash());
    if searching {
        return path.child(here("Search".into()));
    }
    let Some(page) = page else {
        return path.child(here(tab_name.to_owned()));
    };
    path = path
        .child(
            crumb(k, tab_name, |s| {
                go_up(s);
            })
            .shortcut_hint("Alt+Left"),
        )
        .child(slash());
    path.child(here(s.services.plugins().record_by_path(page).map_or_else(
        || {
            page.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        },
        |record| record.name.clone(),
    )))
}

fn restore_defaults(s: &mut Ui, armed: bool) {
    let Some(state) = s.settings.as_mut() else {
        return;
    };
    if armed {
        state.restore_armed = None;
        s.services
            .update_config(|c| *c = tally_core::config::Config::default());
        let config = s.services.config();
        if let Some(state) = s.settings.as_mut() {
            state.terminal = TextEdit::new(config.general.terminal_command.clone());
            state.search_exclude_input = TextEdit::new("");
            state.show_default_excludes = false;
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
    } else {
        state.restore_armed = Some(std::time::Instant::now());
    }
}

fn restore_plugin_defaults(s: &mut Ui, plugin_id: &str) {
    let previous = s.services.reset_plugin_settings(plugin_id);
    if let Some(state) = s.settings.as_mut() {
        state.plugin_fields.retain(|(id, _), _| id != plugin_id);
        state.plugin_settings_undo = previous.map(|prev| (plugin_id.to_owned(), prev));
    }
}

fn undo_plugin_defaults(s: &mut Ui, plugin_id: &str) {
    let saved = s.settings.as_mut().and_then(|state| {
        if state
            .plugin_settings_undo
            .as_ref()
            .is_some_and(|(id, _)| id == plugin_id)
        {
            state.plugin_settings_undo.take().map(|(_, values)| values)
        } else {
            None
        }
    });
    if let Some(values) = saved {
        s.services.restore_plugin_settings(plugin_id, values);
        if let Some(state) = s.settings.as_mut() {
            state.plugin_fields.retain(|(id, _), _| id != plugin_id);
        }
    }
}

fn clear_plugin_undo(s: &mut Ui, plugin_id: &str) {
    if let Some(state) = s.settings.as_mut()
        && state
            .plugin_settings_undo
            .as_ref()
            .is_some_and(|(id, _)| id == plugin_id)
    {
        state.plugin_settings_undo = None;
    }
}

fn wants_up(ev: &KeyEvent) -> bool {
    ev.mods.alt && !ev.mods.ctrl && !ev.mods.shift && ev.key == Key::Left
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
    if wants_up(ev) {
        return go_up(s);
    }
    if ev.key == Key::Escape {
        escape(s, tx);
        return true;
    }
    if ev.mods.ctrl || ev.mods.alt || ev.mods.logo || ev.mods.cmd || tx.text_focused() {
        return false;
    }
    let Key::Text(t) = &ev.key else { return false };
    if t.is_empty() {
        return false;
    }
    let Some(state) = s.settings.as_mut().filter(|state| state.accent.is_none()) else {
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
        GENERAL_TAB => general(s, k, query, settings),
        1 => appearance(s, k, query, settings),
        2 => toolbar(s, k, query),
        3 => views(s, k, query),
        4 => columns(s, k, query),
        THUMBNAILS_TAB => thumbnails(s, k, query),
        6 => chooser(s, k, query),
        SHORTCUTS_TAB => keybinds(s, k, query, settings),
        PLUGINS_TAB => plugins_tab(s, k, query, settings),
        _ => advanced(s, k, query),
    }
}

fn general(s: &Ui, k: &Kit, query: &str, settings: &SettingsState) -> Option<El> {
    if query.is_empty()
        && settings.page.as_deref() == Some(Path::new(EXCLUDED_FOLDERS_PAGE))
        && CAPTURE.with(|c| c.borrow().is_none())
    {
        return excluded_folders_page(s, k, settings);
    }
    let config = s.services.config();
    let c = &config.general;
    let sc = &config.search;
    let mut p = Panel::new(k, query);

    let is_default = settings.is_default.unwrap_or(false);
    p.section("");
    p.action(
        "Default file manager",
        if is_default {
            "Folders and file dialogs from other apps open in Tally."
        } else {
            "Open folders and file dialogs from other apps in Tally."
        },
        Button::new(if is_default {
            "Switch Back"
        } else {
            "Make Default"
        })
        .disabled(settings.is_default.is_none() || settings.choosing_default)
        .on_press(move |s: &mut Ui| choose_default(s, !is_default)),
    );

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
    p.toggle(
        "Vim keys",
        "Move and act with letter keys instead of typing to search.",
        c.vim_keys,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.general.vim_keys = !c.general.vim_keys)
        },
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

    p.section("Search");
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
    p.toggle(
        "Respect .gitignore",
        "Skip files and folders ignored by git.",
        sc.respect_gitignore,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.search.respect_gitignore = !c.search.respect_gitignore)
        },
    );
    let exclude_summary = excluded_folders_summary(sc);
    p.custom(
        "Excluded folders",
        &exclude_summary,
        row()
            .key("settings-search-excluded")
            .w_full()
            .min_h(ROW_MIN_H)
            .px(ROW_PX)
            .py(ROW_PY)
            .gap(ROW_GAP)
            .items_center()
            .radius(k.radius.md)
            .hover(k.c.hover)
            .cursor(rune::Cursor::Pointer)
            .role("button")
            .label("Open Excluded folders")
            .focusable(true)
            .on_press(|s: &mut Ui| go(s, 0, Some(PathBuf::from(EXCLUDED_FOLDERS_PAGE))))
            .child(row_text(k, "Excluded folders", &exclude_summary))
            .child(rune::icon(&lucide::CHEVRON_RIGHT, ROW_ICON).color(k.c.icon_muted)),
    );
    p.action(
        "Search index",
        "Rebuild cached file indexes from disk.",
        Button::new("Rebuild")
            .on_press(|s: &mut Ui| actions::run_command(s, "rebuild-search-index")),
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
                .build(k)
                .key("settings-terminal-field"),
        ),
    );
    if !query.is_empty() || CAPTURE.with(|c| c.borrow().is_some()) {
        p.page(Some(Path::new(EXCLUDED_FOLDERS_PAGE)));
        p.section(EXCLUDED_FOLDERS_PAGE);
        p.toggle(
            "Skip common build and cache folders",
            "Skip dependency and build output folders automatically.",
            sc.use_default_excludes,
            |s: &mut Ui| {
                s.services.update_config(|c| {
                    c.search.use_default_excludes = !c.search.use_default_excludes
                })
            },
        );
        p.page(None);
    }
    p.finish()
}

fn excluded_folders_summary(sc: &tally_core::config::SearchConfig) -> String {
    let total_defaults = tally_core::config::DEFAULT_EXCLUDED_FOLDERS.len();
    let active_defaults = if sc.use_default_excludes {
        tally_core::config::DEFAULT_EXCLUDED_FOLDERS
            .iter()
            .filter(|&&name| !sc.allow_defaults.iter().any(|a| a.trim() == name))
            .count()
    } else {
        0
    };
    let custom = sc.exclude.len();
    match (sc.use_default_excludes, active_defaults, custom) {
        (true, active, 0) if active == total_defaults => "Built-in defaults".into(),
        (true, active, 0) => format!("{active} of {total_defaults} built-in defaults"),
        (true, active, n) if active == total_defaults => format!("Built-in defaults · {n} custom"),
        (true, active, n) => format!("{active} built-in · {n} custom"),
        (false, _, 0) => "None".into(),
        (false, _, n) => format!("{n} custom"),
    }
}

fn excluded_folders_page(s: &Ui, k: &Kit, settings: &SettingsState) -> Option<El> {
    let config = s.services.config();
    let sc = &config.search;
    let mut p = Panel::new(k, "");
    p.page(Some(Path::new(EXCLUDED_FOLDERS_PAGE)));

    p.section("Your exclusions");
    let current_folder = s
        .pane()
        .location
        .native_path()
        .filter(|path| {
            let home = tally_core::Location::home();
            let home = home.native_path();
            home != Some(*path) && *path != Path::new("/")
        })
        .map(tally_core::location::display_local)
        .filter(|shown| !sc.exclude.iter().any(|e| e == shown));
    let can_add = !settings.search_exclude_input.text.trim().is_empty();
    let add_bar = row()
        .key("settings-search-exclude-add")
        .w_full()
        .px(ROW_PX)
        .py(ROW_PY)
        .gap(8.0)
        .items_center()
        .child(
            el().grow(1.0).min_w(0.0).child(
                TextInput::new(&settings.search_exclude_input)
                    .width(None)
                    .placeholder("Folder name or path…")
                    .label("Folder name or path")
                    .reveal_caret_on_focus(true)
                    .on_edit(|s: &mut Ui| match s.settings.as_mut() {
                        Some(owner) => &mut owner.search_exclude_input,
                        None => stray(&mut s.stray),
                    })
                    .on_submit(|s: &mut Ui, _| add_search_exclude(s))
                    .build(k)
                    .key("settings-search-exclude-input"),
            ),
        )
        .children(current_folder.map(|path| {
            let add_path = path.clone();
            IconButton::new(&lucide::FOLDER_PLUS)
                .variant(IconButtonVariant::GhostMuted)
                .help(format!("Exclude {path}"))
                .on_press(move |s: &mut Ui| push_search_exclude(s, &add_path))
                .build(k)
                .press_scale(crate::view::PRESS_SCALE)
        }))
        .child(
            Button::new("Add")
                .variant(ButtonVariant::Neutral)
                .disabled(!can_add)
                .on_press(add_search_exclude)
                .build(k)
                .press_scale(crate::view::PRESS_SCALE),
        );
    p.custom("Add excluded folder", "", add_bar);

    if sc.exclude.is_empty() {
        p.custom(
            "Empty exclusions",
            "",
            row().w_full().px(ROW_PX).py(ROW_PY).items_center().child(
                text("No custom folders excluded.")
                    .font(description_style(k))
                    .color(k.c.text_muted),
            ),
        );
    } else {
        let count = sc.exclude.len();
        for (idx, item) in sc.exclude.iter().enumerate() {
            let target = item.clone();
            let next_focus = if count == 1 {
                "settings-search-exclude-input".to_owned()
            } else if idx + 1 < count {
                format!("settings-exclude-remove-{idx}")
            } else {
                format!("settings-exclude-remove-{}", idx - 1)
            };
            let remove = IconButton::new(&lucide::X)
                .variant(IconButtonVariant::GhostMuted)
                .help("Remove")
                .on_press(move |s: &mut Ui, tx: &mut Tx| {
                    let removed = target.clone();
                    s.services.update_config(move |c| {
                        c.search.exclude.retain(|entry| entry != &removed);
                    });
                    tx.focus(next_focus.clone(), false);
                })
                .build(k)
                .key(format!("settings-exclude-remove-{idx}"))
                .press_scale(crate::view::PRESS_SCALE);
            let item_row = row()
                .key(format!("settings-exclude-item-{idx}"))
                .w_full()
                .min_h(ROW_MIN_H)
                .px(ROW_PX)
                .py(ROW_PY)
                .gap(ROW_GAP)
                .items_center()
                .child(rune::icon(&lucide::FOLDER, ROW_ICON).color(k.c.icon_muted))
                .child(
                    text(item.clone())
                        .font(title_style(k))
                        .color(k.c.text_base)
                        .truncate()
                        .grow(1.0),
                )
                .child(remove);
            p.custom(item, "", item_row);
        }
    }

    p.section("Built-in defaults");
    p.toggle(
        "Skip common build and cache folders",
        "Skip dependency and build output folders automatically.",
        sc.use_default_excludes,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.search.use_default_excludes = !c.search.use_default_excludes)
        },
    );

    let total_defaults = tally_core::config::DEFAULT_EXCLUDED_FOLDERS.len();
    let active_defaults = tally_core::config::DEFAULT_EXCLUDED_FOLDERS
        .iter()
        .filter(|&&name| !sc.allow_defaults.iter().any(|a| a.trim() == name))
        .count();
    let disclosure_label = if sc.allow_defaults.is_empty() {
        format!("Built-in folders ({total_defaults})")
    } else {
        format!("Built-in folders ({active_defaults}/{total_defaults})")
    };
    let chevron = if settings.show_default_excludes {
        &lucide::CHEVRON_DOWN
    } else {
        &lucide::CHEVRON_RIGHT
    };
    let disclosure_row = row()
        .key("settings-default-excludes-toggle")
        .w_full()
        .min_h(ROW_MIN_H)
        .px(ROW_PX)
        .py(ROW_PY)
        .gap(ROW_GAP)
        .items_center()
        .radius(k.radius.md)
        .hover(k.c.hover)
        .cursor(rune::Cursor::Pointer)
        .role("button")
        .label(disclosure_label.clone())
        .focusable(true)
        .expanded(settings.show_default_excludes)
        .on_press(|s: &mut Ui| {
            if let Some(state) = s.settings.as_mut() {
                state.show_default_excludes = !state.show_default_excludes;
            }
        })
        .child(rune::icon(chevron, ROW_ICON).color(k.c.icon_muted))
        .child(
            text(disclosure_label)
                .font(title_style(k))
                .color(if sc.use_default_excludes {
                    k.c.text_base
                } else {
                    k.c.text_muted
                })
                .grow(1.0),
        )
        .children((!sc.allow_defaults.is_empty()).then(|| {
            Button::new("Reset")
                .variant(ButtonVariant::GhostMuted)
                .on_press(|s: &mut Ui| {
                    s.services
                        .update_config(|c| c.search.allow_defaults.clear());
                })
                .build(k)
                .press_scale(crate::view::PRESS_SCALE)
        }));
    p.custom("Built-in folders", "", disclosure_row);

    if settings.show_default_excludes {
        for &folder in tally_core::config::DEFAULT_EXCLUDED_FOLDERS {
            let excluded = !sc.allow_defaults.iter().any(|a| a.trim() == folder);
            let master_on = sc.use_default_excludes;
            let name = folder.to_owned();
            let row_el = row()
                .key(format!("settings-default-exclude-{folder}"))
                .w_full()
                .min_h(ROW_MIN_H)
                .pl(ROW_PX + ROW_ICON + ROW_GAP)
                .pr(ROW_PX)
                .py(ROW_PY)
                .gap(ROW_GAP)
                .items_center()
                .child(
                    text(name.clone())
                        .font(title_style(k))
                        .color(if master_on && excluded {
                            k.c.text_base
                        } else {
                            k.c.text_muted
                        })
                        .grow(1.0),
                )
                .child(
                    Switch::new(excluded)
                        .label(name.clone())
                        .hide_label()
                        .disabled(!master_on)
                        .on_toggle(move |s: &mut Ui| {
                            let target = name.clone();
                            s.services.update_config(move |c| {
                                if let Some(pos) =
                                    c.search.allow_defaults.iter().position(|a| a == &target)
                                {
                                    c.search.allow_defaults.remove(pos);
                                } else {
                                    c.search.allow_defaults.push(target);
                                }
                            });
                        })
                        .build(k),
                );
            p.custom(folder, "", row_el);
        }
    }
    p.finish()
}

fn appearance(s: &Ui, k: &Kit, query: &str, settings: &SettingsState) -> Option<El> {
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
    p.choice(
        "Accent",
        "Tints selection, focus and links.",
        accent_control(s, k, settings),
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

    p.section("Window");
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
        "Show an icon beside each menu action.",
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
        "Show New Folder in the toolbar.",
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
            ToolbarItem::Parent => "Parent Folder",
            ToolbarItem::Location => "Location",
            ToolbarItem::Search => "Search",
            ToolbarItem::NewFolder => "New Folder",
            ToolbarItem::EmptyTrash => "Empty Trash",
            ToolbarItem::Sort => "Sort",
            ToolbarItem::View => "View",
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
            .build(k)
            .press_scale(crate::view::PRESS_SCALE);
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
            .build(k)
            .press_scale(crate::view::PRESS_SCALE);
        let item_row = row()
            .w_full()
            .min_h(ROW_MIN_H)
            .px(ROW_PX)
            .py(ROW_PY)
            .gap(ROW_GAP)
            .items_center()
            .child(rune::icon(crate::icons::toolbar(item), ROW_ICON).color(k.c.icon_muted))
            .child(
                text(label.to_owned())
                    .font(title_style(k))
                    .color(k.c.text_base)
                    .grow(1.0),
            )
            .child(up)
            .child(down);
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
        "Names that start with a dot.",
        c.show_hidden,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.views.show_hidden = !c.views.show_hidden);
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
            &["None", "Type", "Modified"],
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

    p.section("Columns");
    let last = order.len().saturating_sub(1);
    for (position, key) in order.into_iter().enumerate() {
        let visible = c.visible(key);
        let toggle = move |s: &mut Ui| {
            s.services
                .update_config(move |c| c.columns.set_visible(key, !c.columns.visible(key)));
        };
        let step = |icon, help, enabled: bool, by| {
            IconButton::new(icon)
                .variant(IconButtonVariant::GhostMuted)
                .help(help)
                .disabled(!enabled)
                .on_press(move |s: &mut Ui| move_column(s, key, by))
                .build(k)
                .press_scale(crate::view::PRESS_SCALE)
        };
        let item = row()
            .w_full()
            .min_h(ROW_MIN_H)
            .px(ROW_PX)
            .py(ROW_PY)
            .gap(ROW_GAP)
            .items_center()
            .child(rune::icon(crate::icons::field(key), ROW_ICON).color(k.c.icon_muted))
            .child(
                text(key.label())
                    .font(title_style(k))
                    .color(k.c.text_base)
                    .grow(1.0)
                    .min_w(0.0)
                    .max_lines(1)
                    .on_press(toggle),
            )
            .child(
                row()
                    .child(step(&lucide::ARROW_UP, "Move up", position > 0, -1))
                    .child(step(&lucide::ARROW_DOWN, "Move down", position < last, 1)),
            )
            .child(
                Switch::new(visible)
                    .label(key.label())
                    .hide_label()
                    .on_toggle(toggle)
                    .build(k),
            );
        p.custom(key.label(), "", item);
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

    p.section("Previews");
    p.choice(
        "Show thumbnails",
        "Small previews in place of file icons. Local skips network folders.",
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
        "Show a frame from each video.",
        c.show_video,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.thumbnails.show_video = !c.thumbnails.show_video)
        },
    );
    p.toggle(
        "PDF first page",
        "Show the first page of each PDF.",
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
    let used = s
        .settings
        .as_ref()
        .and_then(|state| state.cache_size)
        .filter(|n| *n != u64::MAX)
        .map(|n| format!("{} on disk", tally_core::entry::format_size(n)))
        .unwrap_or_default();
    p.action(
        "Thumbnail cache",
        &used,
        Button::new("Clear")
            .help("Clear thumbnail cache")
            .on_press(|s: &mut Ui| cache_task(s, true)),
    );
    let panel = p.finish()?;
    let notice = query
        .is_empty()
        .then(|| bundled::thumbnails_callout(s, k))
        .flatten();
    Some(match notice {
        Some(notice) => col()
            .w_full()
            .gap(12.0)
            .child(el().w_full().pt(8.0).child(notice))
            .child(panel),
        None => panel,
    })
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

    if config.general.vim_keys {
        p.section("Vim keys");
        for binding in crate::keys::vim::BINDINGS {
            p.custom(
                &format!("Vim keys: {}", binding.does),
                &binding.keys.join(" "),
                vim_row(k, binding),
            );
        }
    }

    for command in actions::COMMANDS {
        if command.category != category {
            category = command.category;
            p.section(category);
        }
        let default =
            default_shortcut(command).filter(|_| config.keybinds.contains_key(command.id));
        let Some(control) = shortcut_control(k, settings, command.id, command.label, default)
        else {
            continue;
        };
        p.custom(
            command.label,
            &format!("{} shortcut. Record a chord or clear it.", command.category),
            shortcut_row(
                text(command.label.to_owned())
                    .font(title_style(k))
                    .color(k.c.text_base)
                    .grow(1.0)
                    .min_w(0.0)
                    .wrap(),
                control,
            ),
        );
    }
    let plugin_actions = s.services.plugins().all_enabled_actions();
    if !plugin_actions.is_empty() {
        p.section("Plugins");
        for action in plugin_actions {
            let Some(control) = shortcut_control(k, settings, &action.full_id, &action.label, None)
            else {
                continue;
            };
            p.custom(
                &action.label,
                &action.plugin_name,
                shortcut_row(row_text(k, &action.label, &action.plugin_name), control),
            );
        }
    }
    p.finish()
}

fn shortcut_row(name: El, control: El) -> El {
    row()
        .w_full()
        .min_h(ROW_MIN_H)
        .px(ROW_PX)
        .py(ROW_PY)
        .gap(ROW_GAP)
        .items_center()
        .child(name)
        .child(control)
}

fn shortcut_control(
    k: &Kit,
    settings: &SettingsState,
    id: &str,
    label: &str,
    default: Option<Shortcut>,
) -> Option<El> {
    let recorder = settings.recorders.get(id)?;
    let key = |part: &str| format!("{part}-{id}");
    let labels = recorder.keycaps();
    let face = if recorder.is_recording() && recorder.refused().is_none() {
        crate::keycaps::listening(k, key("keys"), "Press shortcut", &labels)
    } else if labels.is_empty() {
        crate::keycaps::placeholder(k, "Off")
    } else {
        crate::keycaps::tray(k, key("keys"), crate::keycaps::KeySize::Small, &labels)
    };
    let visual = row()
        .key(key("shortcut"))
        .role("button")
        .label(label.to_owned())
        .focus_on_press()
        .radius(crate::keycaps::tray_radius(k))
        .cursor(rune::Cursor::Pointer)
        .focus_ring(1.5, 2.0, k.c.border_focus)
        .child(face);
    let (change_id, access_id) = (id.to_owned(), id.to_owned());
    let recorder_el =
        headless::ShortcutRecorder::new(key("shortcut"), recorder, visual, move |s: &mut Ui| {
            s.settings
                .as_mut()
                .and_then(|settings| settings.recorders.get_mut(&access_id))
                .unwrap_or(&mut s.stray_recorder)
        })
        .label(label.to_owned())
        .allow_unmodified(true)
        .on_change(move |s: &mut Ui, next, _tx| assign_shortcut(s, &change_id, next))
        .build();
    let mut control = row().items_center().gap(4.0);
    if let Some(default) = default {
        let reset_id = id.to_owned();
        let reset = IconButton::new(&lucide::ROTATE_CCW)
            .variant(IconButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .help("Reset to default shortcut")
            .on_press(move |s: &mut Ui| {
                s.services.update_config(|config| {
                    config.keybinds.remove(&reset_id);
                });
                if let Some(state) = s.settings.as_mut() {
                    state.conflict_owner.remove(&reset_id);
                    if let Some(recorder) = state.recorders.get_mut(&reset_id) {
                        recorder.finish_change(Some(default.clone()), Ok(()));
                    }
                }
            });
        control = control.child(
            el().key(key("reset"))
                .child(reset.build(k).press_scale(crate::view::PRESS_SCALE)),
        );
    }
    if recorder.is_recording() && recorder.rejection().is_none() {
        control = control
            .child(recorder_hint(k, key("clear-hint"), "⌫", "Clear"))
            .child(recorder_hint(k, key("cancel-hint"), "Esc", "Cancel"));
    }
    control = control.child(recorder_el);
    if settings
        .saved_at
        .get(id)
        .is_some_and(|at| at.elapsed() < SAVED_SHOWN)
    {
        control = control.child(rune::icon(&lucide::CHECK, 16.0).color(k.c.success.fg));
    }
    if let Some(rejection) = recorder.rejection() {
        let copy = match (settings.conflict_owner.get(id), recorder.refused()) {
            (Some(owner), Some(chord)) => {
                format!("{} is used by {owner}.", chord.keycaps().join(" "))
            }
            _ => shortcut_rejection_message(rejection, recorder.refused()),
        };
        control = control.child(crate::keycaps::rejection_alert(k, copy));
    }
    Some(control)
}

fn plugins_tab(s: &Ui, k: &Kit, query: &str, settings: &SettingsState) -> Option<El> {
    if query.is_empty()
        && let Some(path) = &settings.page
        && CAPTURE.with(|c| c.borrow().is_none())
    {
        return plugin_detail_page(s, k, settings, path);
    }
    let catalog = s.services.plugins();
    let (included, installed): (Vec<_>, Vec<_>) = catalog
        .records
        .iter()
        .partition(|record| record.source.bundled().is_some());
    let mut p = Panel::new(k, query);
    p.section("Included");
    for record in included {
        plugin_row(&mut p, s, &catalog, record);
    }
    p.section("Installed");
    for record in &installed {
        plugin_row(&mut p, s, &catalog, record);
    }
    let folder_note = if installed.is_empty() {
        "Drop a script or plugin folder in here."
    } else {
        PERMISSIONS_NOTE
    };
    p.custom(
        "Plugins folder",
        folder_note,
        row()
            .w_full()
            .min_h(ROW_MIN_H)
            .px(ROW_PX)
            .py(ROW_PY)
            .gap(ROW_GAP)
            .items_center()
            .child(row_text(k, "Plugins folder", folder_note))
            .child(
                row()
                    .gap(6.0)
                    .items_center()
                    .child(
                        IconButton::new(&lucide::REFRESH_CW)
                            .variant(IconButtonVariant::GhostMuted)
                            .help("Reload plugins")
                            .on_press(|s: &mut Ui| s.services.refresh_plugins())
                            .build(k)
                            .press_scale(crate::view::PRESS_SCALE),
                    )
                    .child(
                        Button::new("Open Folder")
                            .variant(ButtonVariant::Neutral)
                            .on_press(crate::plugins::open_plugins_folder)
                            .build(k)
                            .press_scale(crate::view::PRESS_SCALE),
                    ),
            ),
    );
    if !query.is_empty() || CAPTURE.with(|c| c.borrow().is_some()) {
        for record in &catalog.records {
            p.page(Some(record.source.path()));
            p.section(record.name.clone());
            plugin_settings(&mut p, s, settings, &catalog, record);
        }
        p.page(None);
    }
    let store_error = catalog.store_error.clone();
    let panel = p.finish();
    if let Some(message) = store_error {
        let mut out = col()
            .w_full()
            .gap(12.0)
            .child(Callout::danger().description(message).build(k));
        if let Some(panel) = panel {
            out = out.child(panel);
        }
        return Some(out);
    }
    panel
}

fn plugin_enabled(catalog: &PluginCatalog, record: &PluginRecord) -> bool {
    record.enabled && record.problem.is_none() && !catalog.store.broken
}

fn plugin_row(p: &mut Panel, s: &Ui, catalog: &PluginCatalog, record: &PluginRecord) {
    let error = catalog
        .row_error(record)
        .map(crate::diagnostics::plain_cause);
    let failed = error.is_some();
    let enabled = plugin_enabled(catalog, record);
    let standing = record
        .source
        .bundled()
        .filter(|_| enabled)
        .map(|which| crate::bundled::standing(s, which).note)
        .filter(|note| !note.is_empty());
    let about = record
        .manifest
        .as_ref()
        .map(|m| m.description.clone())
        .filter(|about| !about.is_empty())
        .or_else(|| record.source.is_script().then(|| "Script".to_owned()))
        .unwrap_or_default();
    let note = error.or(standing).unwrap_or_else(|| about.clone());
    let open_path = record.source.path().to_path_buf();
    let toggle_id = record.id.clone();
    let row = entry_row(
        p.k,
        EntryRow {
            key: format!("plugin-row-{}", record.source.path().display()),
            icon: crate::plugins::icon_for(
                record.manifest.as_ref().and_then(|m| m.icon.as_deref()),
                record.source.is_script(),
            ),
            title: record.name.clone(),
            note,
            failed,
            on: enabled,
            locked: record.problem.is_some() || catalog.store.broken,
        },
        move |s| s.services.set_plugin_enabled(s.id, &toggle_id, !enabled),
        move |s| go(s, PLUGINS_TAB, Some(open_path.clone())),
    );
    p.custom(&record.name, &about, row);
}

fn plugin_detail_page(s: &Ui, k: &Kit, settings: &SettingsState, detail_path: &Path) -> Option<El> {
    let catalog = s.services.plugins();
    let Some(record) = catalog.record_by_path(detail_path) else {
        return Some(
            Callout::neutral()
                .description("This plugin is no longer in the plugins folder.")
                .build(k),
        );
    };
    let error = catalog
        .row_error(record)
        .map(crate::diagnostics::plain_cause);
    let enabled = plugin_enabled(&catalog, record);
    let toggle_disabled = record.problem.is_some() || catalog.store.broken;
    let toggle_id = record.id.clone();

    let mut out = col().w_full().gap(12.0);
    let switch = Switch::new(enabled)
        .label(record.name.clone())
        .hide_label()
        .disabled(toggle_disabled)
        .on_toggle(move |s: &mut Ui| {
            s.services.set_plugin_enabled(s.id, &toggle_id, !enabled);
        })
        .build(k);

    let mut summary = col().grow(1.0).min_w(0.0).gap(4.0).child(
        text(record.name.clone())
            .font(k.ty.body_medium)
            .color(k.c.text_base)
            .wrap_anywhere(),
    );
    if let Some(manifest) = &record.manifest {
        let meta_parts: Vec<&str> = [manifest.version.as_str(), manifest.author.as_str()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect();
        if !meta_parts.is_empty() {
            summary = summary.child(
                text(meta_parts.join(" · "))
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_muted),
            );
        }
        if !manifest.description.is_empty() {
            summary = summary.child(
                text(manifest.description.clone())
                    .font(description_style(k))
                    .color(k.c.text_muted)
                    .wrap(),
            );
        }
    }
    out = out.child(
        row()
            .w_full()
            .px(ROW_PX)
            .pt(SECTION_GAP_FIRST)
            .gap(ROW_GAP)
            .items_center()
            .child(summary)
            .child(switch),
    );

    if let Some(message) = error {
        out = out.child(Callout::danger().description(message).build(k));
    }

    let which = record.source.bundled();
    if let Some(callout) = which
        .filter(|which| enabled && *which != Bundled::Servers)
        .and_then(|which| crate::bundled::callout(s, k, which))
    {
        out = out.child(callout);
    }

    let mut p = Panel::new(k, "");
    p.page(Some(detail_path));
    p.section(match which {
        Some(Bundled::Servers) => "Support",
        Some(which) if which.is_drive() => "Drives",
        _ => "Settings",
    });
    plugin_settings(&mut p, s, settings, &catalog, record);
    if which.is_some() {
        return Some(out.children(p.finish()));
    }

    p.section("Details");
    let preview_only = record
        .manifest
        .as_ref()
        .is_some_and(|m| m.preview.is_some() && m.actions.is_empty() && m.send.is_none());
    let access_lines = record
        .manifest
        .as_ref()
        .map(|m| tally_core::plugins::access_descriptions(&m.access))
        .unwrap_or_default();
    let perm_copy = if preview_only {
        SANDBOX_NOTE.to_owned()
    } else if access_lines.is_empty() {
        PERMISSIONS_NOTE.to_owned()
    } else {
        format!("{} {}", access_lines.join(" "), PERMISSIONS_NOTE)
    };
    p.custom(
        "Permissions",
        &perm_copy,
        row()
            .w_full()
            .min_h(ROW_MIN_H)
            .px(ROW_PX)
            .py(ROW_PY)
            .items_center()
            .child(row_text(k, "Permissions", &perm_copy)),
    );

    let folder_to_open = record.source.root().to_path_buf();
    let shown = crate::diagnostics::shown_path(record.source.path());
    p.action(
        "Location",
        &shown,
        Button::new("Open Folder").on_press(move |s: &mut Ui| {
            s.dialog = None;
            s.settings = None;
            s.add_tabs(
                [tally_core::location::Location::local(
                    folder_to_open.clone(),
                )],
                true,
            );
        }),
    );

    let trash_path = record.source.path().to_path_buf();
    let trash_id = record.id.clone();
    let trash_name = record.name.clone();
    p.action(
        "Remove plugin",
        "Moves this plugin to Trash. You can undo this.",
        Button::new("Move to Trash").on_press(move |s: &mut Ui| {
            s.services.trash_plugin(
                s.id,
                trash_path.clone(),
                trash_id.clone(),
                trash_name.clone(),
            );
        }),
    );

    if let Some(panel) = p.finish() {
        out = out.child(panel);
    }
    Some(out)
}

fn plugin_settings(
    p: &mut Panel,
    s: &Ui,
    settings: &SettingsState,
    catalog: &PluginCatalog,
    record: &PluginRecord,
) {
    let k = p.k;
    let enabled = plugin_enabled(catalog, record);
    if let Some(which) = record.source.bundled().filter(|_| enabled) {
        bundled::rows(p, s, which);
    }
    let Some(manifest) = &record.manifest else {
        return;
    };
    let values = record.settings_for(&catalog.store);
    for def in &manifest.settings {
        let pid = record.id.clone();
        let key = def.key.clone();
        match &def.kind {
            tally_core::plugins::SettingKind::Bool { default } => {
                let current = match values.get(&def.key) {
                    Some(tally_core::plugins::SettingValue::Bool(v)) => *v,
                    _ => *default,
                };
                p.custom(
                    &def.label,
                    &def.hint,
                    row()
                        .w_full()
                        .min_h(ROW_MIN_H)
                        .px(ROW_PX)
                        .py(ROW_PY)
                        .gap(ROW_GAP)
                        .items_center()
                        .child(row_text(k, &def.label, &def.hint))
                        .child(
                            Switch::new(current)
                                .label(def.label.clone())
                                .hide_label()
                                .disabled(!enabled)
                                .on_toggle(move |s: &mut Ui| {
                                    clear_plugin_undo(s, &pid);
                                    s.services.set_plugin_setting(
                                        &pid,
                                        &key,
                                        tally_core::plugins::SettingValue::Bool(!current),
                                    );
                                })
                                .build(k),
                        ),
                );
            }
            tally_core::plugins::SettingKind::Int {
                min,
                max,
                step,
                default,
                unit,
            } => {
                let current = match values.get(&def.key) {
                    Some(tally_core::plugins::SettingValue::Int(v)) => *v,
                    _ => *default,
                };
                let step = *step;
                let min_i = *min;
                let max_i = *max;
                let slider_key = format!("plugin-setting-{}-{}", record.id, def.key);
                let display = if unit.is_empty() {
                    format!("{current}")
                } else if unit.starts_with('%') {
                    format!("{current}{unit}")
                } else {
                    format!("{current} {unit}")
                };
                p.custom(
                    &def.label,
                    &def.hint,
                    row()
                        .w_full()
                        .min_h(ROW_MIN_H)
                        .px(ROW_PX)
                        .py(ROW_PY)
                        .gap(ROW_GAP)
                        .flex_wrap()
                        .items_center()
                        .child(
                            row_text(k, &def.label, &def.hint)
                                .w(ROW_LABEL_MIN)
                                .min_w(ROW_LABEL_MIN),
                        )
                        .child(
                            row()
                                .gap(ROW_GAP)
                                .grow(1.0)
                                .justify_end()
                                .items_center()
                                .child(
                                    row().w(64.0).justify_end().child(
                                        text(display.clone())
                                            .font(description_style(k).features("'tnum' 1"))
                                            .color(k.c.text_muted),
                                    ),
                                )
                                .child(
                                    Slider::new(slider_key, current as f32)
                                        .label(def.label.clone())
                                        .hide_label()
                                        .range(min_i as f32..=max_i as f32)
                                        .width(160.0)
                                        .value_text(display.clone())
                                        .disabled(!enabled)
                                        .on_change(move |s: &mut Ui, val, _| {
                                            let clamped = tally_core::plugins::manifest::clamp_int(
                                                val.round() as i64,
                                                min_i,
                                                max_i,
                                                step,
                                            );
                                            clear_plugin_undo(s, &pid);
                                            s.services.set_plugin_setting(
                                                &pid,
                                                &key,
                                                tally_core::plugins::SettingValue::Int(clamped),
                                            );
                                        })
                                        .build(k),
                                ),
                        ),
                );
            }
            tally_core::plugins::SettingKind::String { placeholder, .. } => {
                let edit_key = (record.id.clone(), def.key.clone());
                let saved = values
                    .get(&def.key)
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_owned();
                let fallback = TextEdit::new(&*saved);
                let edit_ref = settings.plugin_fields.get(&edit_key).unwrap_or(&fallback);
                let edit_id = edit_key.clone();
                let submit_pid = pid.clone();
                let submit_key = key.clone();
                let blur_pid = pid.clone();
                let blur_key = key.clone();
                p.field(
                    &def.label,
                    &def.hint,
                    TextInput::new(edit_ref)
                        .width(None)
                        .label(def.label.clone())
                        .placeholder(placeholder.clone())
                        .disabled(!enabled)
                        .on_edit(move |s: &mut Ui| match s.settings.as_mut() {
                            Some(st) => st
                                .plugin_fields
                                .entry(edit_id.clone())
                                .or_insert_with(|| TextEdit::new(&*saved)),
                            None => stray(&mut s.stray),
                        })
                        .on_submit(move |s: &mut Ui, _| {
                            commit_plugin_string(s, &submit_pid, &submit_key)
                        })
                        .on_blur(move |s: &mut Ui, _| commit_plugin_string(s, &blur_pid, &blur_key))
                        .build(k),
                );
            }
            tally_core::plugins::SettingKind::Choice { options, default } => {
                let current = values
                    .get(&def.key)
                    .and_then(|v| v.as_str())
                    .unwrap_or(default);
                let labels: Vec<&str> = options.iter().map(|o| o.label.as_str()).collect();
                let chosen = options.iter().position(|o| o.value == current);
                let opt_values: Vec<String> = options.iter().map(|o| o.value.clone()).collect();
                p.choice(
                    &def.label,
                    &def.hint,
                    SegmentedControl::new(&labels, chosen)
                        .fit()
                        .on_pick(move |s: &mut Ui, index, _| {
                            if !enabled {
                                return;
                            }
                            if let Some(val) = opt_values.get(index) {
                                clear_plugin_undo(s, &pid);
                                s.services.set_plugin_setting(
                                    &pid,
                                    &key,
                                    tally_core::plugins::SettingValue::String(val.clone()),
                                );
                            }
                        })
                        .build(segment_kit(k)),
                );
            }
        }
    }
}

fn commit_plugin_string(s: &mut Ui, plugin_id: &str, key: &str) {
    let id = (plugin_id.to_owned(), key.to_owned());
    let edited = s.settings.as_ref().and_then(|st| st.plugin_fields.get(&id));
    let Some(value) = edited.map(|edit| edit.text.clone()) else {
        return;
    };
    match Bundled::from_id(plugin_id) {
        Some(which) => bundled::commit(s, which, key, value),
        None => save_plugin_string(s, plugin_id, key, value),
    }
}

fn save_plugin_string(s: &mut Ui, plugin_id: &str, key: &str, value: String) {
    clear_plugin_undo(s, plugin_id);
    s.services.set_plugin_setting(
        plugin_id,
        key,
        tally_core::plugins::SettingValue::String(value),
    );
}

fn vim_row(k: &Kit, binding: &crate::keys::vim::Binding) -> El {
    let mut caps = row().items_center().gap(VIM_CHOICE_GAP);
    for (index, keys) in binding.keys.iter().enumerate() {
        if index > 0 {
            caps = caps.child(text("or").font(k.ty.text_xsmall).color(k.c.text_muted));
        }
        let parts: Vec<&str> = keys.split([' ', '+']).collect();
        caps = caps.child(Keybind::new(&parts).keep_case().build(k));
    }
    row()
        .w_full()
        .min_h(ROW_MIN_H)
        .px(ROW_PX)
        .py(ROW_PY)
        .gap(ROW_GAP)
        .items_center()
        .child(
            text(binding.does)
                .font(title_style(k))
                .color(k.c.text_base)
                .grow(1.0)
                .min_w(0.0)
                .wrap(),
        )
        .child(caps)
}
fn advanced(s: &Ui, k: &Kit, query: &str) -> Option<El> {
    let c = &s.services.config().advanced;
    let mut p = Panel::new(k, query);

    p.section("System");
    p.toggle(
        "Control from other programs",
        "Let scripts and other programs control Tally.",
        c.ipc,
        |s: &mut Ui| {
            s.services
                .update_config(|c| c.advanced.ipc = !c.advanced.ipc)
        },
    );
    p.toggle(
        "Follow links",
        "Show links as the file or folder they point to.",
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

    p.section("Speed");
    p.slider(
        "listing-workers",
        "Folders read at once",
        0.0,
        32.0,
        c.listing_workers as f32,
        "",
        |s: &mut Ui, value| {
            s.services
                .update_config(move |c| c.advanced.listing_workers = value as usize);
        },
    );

    p.section("Logging");
    p.field(
        "Log level",
        "How much Tally writes to the system log.",
        el().key("settings-log-level").w_full().child(
            SegmentedControl::new(
                &LOG_LEVELS.map(|(label, _)| label),
                LOG_LEVELS
                    .iter()
                    .position(|(_, level)| level.eq_ignore_ascii_case(c.log_level.trim())),
            )
            .label("Log level")
            .width(None)
            .on_pick(|s: &mut Ui, i, _| {
                s.services
                    .update_config(move |c| c.advanced.log_level = LOG_LEVELS[i].1.into())
            })
            .build(segment_kit(k)),
        ),
    );
    p.action(
        "Settings file",
        &crate::diagnostics::shown_path(&s.services.config_path()),
        Button::new("Open Folder").on_press(crate::actions::open_config_folder),
    );
    p.finish()
}

struct EntryRow {
    key: String,
    icon: &'static rune::Icon,
    title: String,
    note: String,
    failed: bool,
    on: bool,
    locked: bool,
}

fn entry_row(
    k: &Kit,
    entry: EntryRow,
    toggle: impl Fn(&mut Ui) + Clone + 'static,
    open: impl Fn(&mut Ui) + 'static,
) -> El {
    let note_color = if entry.failed {
        k.c.danger.fg
    } else {
        k.c.text_muted
    };
    row()
        .key(entry.key)
        .w_full()
        .min_h(ROW_MIN_H)
        .px(ROW_PX)
        .py(ROW_PY)
        .gap(12.0)
        .items_center()
        .radius(k.radius.md)
        .hover(k.c.hover)
        .role("button")
        .label(format!("Open {}", entry.title))
        .focusable(true)
        .on_press(open)
        .child(rune::icon(entry.icon, ROW_ICON).color(if entry.failed {
            k.c.danger.icon
        } else {
            k.c.icon_muted
        }))
        .child(
            col()
                .gap(2.0)
                .grow(1.0)
                .min_w(0.0)
                .child(
                    text(entry.title.clone())
                        .font(title_style(k))
                        .color(k.c.text_base)
                        .wrap(),
                )
                .children((!entry.note.is_empty()).then(|| {
                    text(entry.note)
                        .font(description_style(k))
                        .color(note_color)
                        .max_lines(2)
                })),
        )
        .child(
            Switch::new(entry.on)
                .label(entry.title)
                .hide_label()
                .disabled(entry.locked)
                .on_toggle(toggle)
                .build(k),
        )
        .child(rune::icon(&lucide::CHEVRON_RIGHT, ROW_ICON).color(k.c.icon_muted))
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
        .children((!description.is_empty()).then(|| {
            text(description.to_owned())
                .font(description_style(k))
                .color(k.c.text_muted)
                .wrap_anywhere()
        }))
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
                .build(k)
                .press_scale(crate::view::PRESS_SCALE),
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
                .build(k)
                .press_scale(crate::view::PRESS_SCALE),
        )
        .child(
            Button::new("Reset")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Small)
                .disabled((scale - 1.0).abs() < 0.001)
                .on_press(|s: &mut Ui| actions::step_interface_scale(s, 0))
                .build(k)
                .press_scale(crate::view::PRESS_SCALE),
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

fn add_search_exclude(s: &mut Ui) {
    let raw = s
        .settings
        .as_ref()
        .map(|state| state.search_exclude_input.text.clone())
        .unwrap_or_default();
    if let Some(state) = s.settings.as_mut() {
        state.search_exclude_input.replace_text("");
    }
    push_search_exclude(s, &raw);
}

fn push_search_exclude(s: &mut Ui, raw: &str) {
    let items: Vec<String> = raw
        .lines()
        .map(|part| part.trim().trim_end_matches('/').to_owned())
        .filter(|part| !part.is_empty())
        .collect();
    if items.is_empty() {
        return;
    }
    s.services.update_config(move |config| {
        for item in items {
            if config.search.use_default_excludes
                && tally_core::config::DEFAULT_EXCLUDED_FOLDERS
                    .iter()
                    .any(|&name| name == item)
            {
                config.search.allow_defaults.retain(|a| a != &item);
                continue;
            }
            if !config
                .search
                .exclude
                .iter()
                .any(|existing| existing == &item)
            {
                config.search.exclude.push(item);
            }
        }
    });
}

pub fn command_keycaps(config: &Config, command: &actions::Command) -> Vec<String> {
    effective_shortcut(config, command)
        .map(|shortcut| shortcut.keycaps())
        .unwrap_or_default()
}

pub fn id_keycaps(config: &Config, id: &str) -> Vec<String> {
    config
        .keybinds
        .get(id)
        .and_then(|bindings| bindings.first())
        .and_then(|value| value.parse::<Shortcut>().ok())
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

fn built_in_use(shortcut: &Shortcut) -> Option<&'static str> {
    use rune::PhysicalKeyCode as Code;
    let mods = shortcut.modifiers();
    let plain_ctrl = mods.ctrl && !mods.alt && !mods.logo;
    match shortcut.physical_key() {
        Code::Escape => Some("Cancel"),
        Code::F10 if mods.shift && !mods.ctrl && !mods.alt && !mods.logo => {
            Some("the context menu")
        }
        Code::Enter | Code::NumpadEnter if plain_ctrl => Some("Open in New Tab"),
        Code::Space if plain_ctrl => Some("file selection"),
        Code::ArrowLeft
        | Code::ArrowRight
        | Code::ArrowUp
        | Code::ArrowDown
        | Code::Home
        | Code::End
        | Code::PageUp
        | Code::PageDown
            if plain_ctrl =>
        {
            Some("file navigation")
        }
        Code::Digit1
        | Code::Digit2
        | Code::Digit3
        | Code::Digit4
        | Code::Digit5
        | Code::Digit6
        | Code::Digit7
        | Code::Digit8
        | Code::Digit9
            if plain_ctrl && !mods.shift =>
        {
            Some("tab switching")
        }
        _ => None,
    }
}

fn assign_shortcut(ui: &mut Ui, id: &str, next: Option<&Shortcut>) -> Result<(), ShortcutError> {
    let next = next.cloned();
    let config = ui.services.config();
    let default = actions::COMMANDS
        .iter()
        .find(|command| command.id == id)
        .and_then(default_shortcut);
    if let Some(state) = ui.settings.as_mut() {
        state.conflict_owner.remove(id);
    }
    if let Some(shortcut) = next.as_ref().filter(|next| Some(*next) != default.as_ref()) {
        shortcut.require_modifier()?;
        if let Some(owner) = built_in_use(shortcut) {
            if let Some(state) = ui.settings.as_mut() {
                state.conflict_owner.insert(id.to_owned(), owner.to_owned());
            }
            return Err(ShortcutError::Conflict);
        }
    }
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
        let plugin_actions = ui.services.plugins().all_enabled_actions();
        for action in plugin_actions {
            if action.full_id == id {
                continue;
            }
            let bound = config
                .keybinds
                .get(&action.full_id)
                .map(|list| {
                    list.iter()
                        .filter_map(|v| v.parse::<Shortcut>().ok())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if bound.contains(shortcut) {
                if let Some(state) = ui.settings.as_mut() {
                    state
                        .conflict_owner
                        .insert(id.to_owned(), action.label.clone());
                }
                return Err(ShortcutError::Conflict);
            }
        }
    }
    let is_builtin = actions::COMMANDS.iter().any(|command| command.id == id);
    let is_plugin = ui
        .services
        .plugins()
        .all_enabled_actions()
        .iter()
        .any(|action| action.full_id == id);
    if !is_builtin && !is_plugin {
        return Err(ShortcutError::InvalidAccelerator(id.to_owned()));
    }
    let owned_id = id.to_owned();
    ui.services.update_config(move |config| match &next {
        None => {
            if is_builtin {
                config.keybinds.insert(owned_id, Vec::new());
            } else {
                config.keybinds.remove(&owned_id);
            }
        }
        Some(shortcut) if is_builtin && Some(shortcut) == default.as_ref() => {
            config.keybinds.remove(&owned_id);
        }
        Some(shortcut) => {
            config.keybinds.insert(owned_id, vec![shortcut.to_string()]);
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
    const ALL: [SortKey; 10] = [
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
        let Some(target) = position
            .checked_add_signed(delta)
            .filter(|target| *target < order.len())
        else {
            return;
        };
        order.swap(position, target);
        order.insert(0, SortKey::Name);
        config.columns.order = order;
    });
}

struct Panel<'a> {
    k: &'a Kit,
    query: &'a str,
    rows: Vec<El>,
    section: Option<std::borrow::Cow<'static, str>>,
    section_rows: Vec<El>,
    page: Option<PathBuf>,
}

impl<'a> Panel<'a> {
    fn new(k: &'a Kit, query: &'a str) -> Panel<'a> {
        Panel {
            k,
            query,
            rows: Vec::new(),
            section: None,
            section_rows: Vec::new(),
            page: None,
        }
    }

    fn section(&mut self, title: impl Into<std::borrow::Cow<'static, str>>) {
        self.flush();
        self.section = Some(title.into());
    }

    fn page(&mut self, page: Option<&Path>) {
        self.page = page.map(Path::to_path_buf);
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

    fn action(&mut self, title: &str, description: &str, button: Button) {
        if let Some(key) = self.admit(title, description) {
            let button = button
                .variant(ButtonVariant::Neutral)
                .build(self.k)
                .press_scale(crate::view::PRESS_SCALE);
            let row = row()
                .w_full()
                .min_h(ROW_MIN_H)
                .px(ROW_PX)
                .py(ROW_PY)
                .gap(ROW_GAP)
                .items_center()
                .child(row_text(self.k, title, description))
                .child(button);
            self.push_row(key, row);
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
        let key = setting_key(tab, self.page.as_deref(), title);
        let capturing = CAPTURE.with(|c| {
            let mut c = c.borrow_mut();
            match c.as_mut() {
                Some(items) => {
                    if items.iter().all(|item| item.key != key) {
                        items.push(SettingItem {
                            tab,
                            title: title.to_owned(),
                            description: description.to_owned(),
                            key: key.clone(),
                            page: self.page.clone(),
                        });
                    }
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
        self.rows.push(if title.is_empty() {
            el().h(SECTION_GAP_FIRST)
        } else {
            section_heading(self.k, &title, first)
        });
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

fn accent_control(s: &Ui, k: &Kit, settings: &SettingsState) -> El {
    let shown = settings
        .accent
        .as_ref()
        .map_or_else(|| saved_accent(s, k.dark), |a| a.hsv.to_color());
    let button = Button::new("Custom")
        .variant(ButtonVariant::Neutral)
        .icon(&lucide::PALETTE)
        .on_press({
            let dark = k.dark;
            move |s: &mut Ui, tx: &mut Tx| {
                toggle_accent(s, dark);
                if s.settings
                    .as_ref()
                    .is_some_and(|state| state.accent.is_some())
                {
                    tx.focus_in(ACCENT_CONTENT, ACCENT_PLANE, tx.by_keys());
                }
            }
        })
        .build(k)
        .press_scale(crate::view::PRESS_SCALE);
    row()
        .items_center()
        .gap(ACCENT_GAP)
        .child(
            el().key("accent-shown")
                .size(ACCENT_SWATCH, ACCENT_SWATCH)
                .radius(ACCENT_SWATCH / 2.0)
                .fill(shown)
                .border(1.0, k.c.border_base)
                .a11y_hidden(),
        )
        .child(
            Popover::new(ACCENT_POPOVER)
                .trigger(button)
                .open(settings.accent.is_some())
                .build_trigger(k),
        )
}

pub fn escape(s: &mut Ui, tx: &mut Tx) {
    let searching = s
        .settings
        .as_ref()
        .is_some_and(|state| state.accent.is_none() && !state.search.text.is_empty());
    if searching {
        clear_search(s, tx);
    } else {
        close(s);
    }
}

fn clear_search(s: &mut Ui, tx: &mut Tx) {
    if let Some(state) = &mut s.settings {
        state.search.replace_text("");
        state.search.focused = true;
    }
    tx.focus("settings-search", true);
}

pub fn close(s: &mut Ui) {
    let palette = s.settings.as_mut().and_then(|state| state.accent.take());
    if palette.is_none() {
        s.settings = None;
    }
}

fn saved_accent(s: &Ui, dark: bool) -> rune::Color {
    let config = s.services.config();
    let picked = config
        .appearance
        .accent
        .as_deref()
        .and_then(rune::color::hex);
    picked.unwrap_or_else(|| crate::view::accent_fill(s, dark))
}

fn toggle_accent(s: &mut Ui, dark: bool) {
    let current = saved_accent(s, dark);
    let Some(state) = s.settings.as_mut() else {
        return;
    };
    state.accent = match state.accent {
        Some(_) => None,
        None => {
            let hsv = Hsv::from_hex(&current.hex()[..7]).unwrap_or_default();
            Some(AccentPick {
                hsv,
                hex: TextEdit::new(hsv.hex()),
            })
        }
    };
}

fn preview_accent(s: &mut Ui, hsv: Hsv) {
    if let Some(pick) = s.settings.as_mut().and_then(|state| state.accent.as_mut()) {
        pick.hsv = hsv;
    }
}

fn accent_popover(k: &Kit, custom: bool, settings: &SettingsState, layer: &mut Vec<El>) {
    let Some(pick) = &settings.accent else {
        return;
    };
    let mut picker = ColorPicker::new(pick.hsv)
        .size(ACCENT_PICKER[0], ACCENT_PICKER[1])
        .swatches(
            ACCENT_SWATCHES
                .iter()
                .filter_map(|code| Hsv::from_hex(code)),
        )
        .hex_field(&pick.hex, |s: &mut Ui| {
            match s.settings.as_mut().and_then(|state| state.accent.as_mut()) {
                Some(pick) => &mut pick.hex,
                None => stray(&mut s.stray),
            }
        })
        .on_change(|s: &mut Ui, hsv, _| preview_accent(s, hsv))
        .on_cancel(|s: &mut Ui, hsv, _| preview_accent(s, hsv))
        .on_commit(|s: &mut Ui, hsv, _| {
            preview_accent(s, hsv);
            s.services
                .update_config(move |c| c.appearance.accent = Some(hsv.hex()));
        });
    if custom {
        picker = picker.footer(
            Button::new("Use Default")
                .variant(ButtonVariant::Ghost)
                .icon(&lucide::ROTATE_CCW)
                .on_press(|s: &mut Ui| {
                    if let Some(state) = s.settings.as_mut() {
                        state.accent = None;
                    }
                    s.services.update_config(|c| c.appearance.accent = None);
                })
                .build(k)
                .press_scale(crate::view::PRESS_SCALE),
        );
    }
    Popover::new(ACCENT_POPOVER)
        .open(true)
        .label("Accent")
        .placement(Placement::BottomEnd)
        .padding(ACCENT_PAD)
        .on_close(|s: &mut Ui| {
            if let Some(state) = s.settings.as_mut() {
                state.accent = None;
            }
        })
        .child(picker.build(k))
        .content_key(ACCENT_CONTENT)
        .build_overlay(k, layer);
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
    fn a_shortcut_cannot_take_a_key_tally_needs() {
        crate::isolated_test::run(
            "settings::tests::a_shortcut_cannot_take_a_key_tally_needs",
            || {
                let mut f = Fixture::new(&["a.txt"]);
                f.set(|s| crate::actions::show_settings(s, Some(super::SHORTCUTS_TAB)));
                let mut takes = |id: &'static str, chord: &'static str| {
                    let mut taken = false;
                    f.set(|s| {
                        let shortcut = chord.parse().unwrap();
                        taken = super::assign_shortcut(s, id, Some(&shortcut)).is_ok();
                    });
                    taken
                };
                for chord in [
                    "Escape",
                    "Ctrl+Escape",
                    "Tab",
                    "Shift+Tab",
                    "Return",
                    "Space",
                    "Backspace",
                    "Delete",
                    "A",
                    "Shift+A",
                    "5",
                    "Left",
                    "Shift+Down",
                    "Home",
                    "PageUp",
                    "Shift+F10",
                    "Ctrl+Return",
                    "Ctrl+Space",
                    "Ctrl+Shift+End",
                    "Ctrl+3",
                ] {
                    assert!(!takes("back", chord), "{chord}");
                }
                for chord in ["F7", "Ctrl+B", "Alt+B", "Ctrl+Alt+Left", "Alt+Left"] {
                    assert!(takes("back", chord), "{chord}");
                }
                for (id, chord) in [
                    ("open", "Return"),
                    ("glance", "Space"),
                    ("trash", "Delete"),
                    ("clear-selection", "Escape"),
                ] {
                    assert!(takes(id, chord), "{id}");
                }
            },
        );
    }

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
