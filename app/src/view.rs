use std::sync::Arc;

use crate::lucide;
use crate::tabs::TAB_BAR_HEIGHT;
use rune::{Cx, El, Spring, col, el, row, text};
use rune_kit::shell::SplitPane;
use rune_kit::{Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit, headless};
use rune_theme_opencode::kit;

use tally_core::config::ColorScheme;

use crate::actions;
use crate::state::{Pane, Ui, stray};

pub const ANIMATION_SPEED: f32 = 4.0;
const SPLIT_GUTTER: f32 = 8.0;
const GUTTER_MIN: f32 = 4.0;
const SPLIT_HANDLE: f32 = 16.0;
pub const MAGNIFIED_SCALE: f32 = 1.15;
const EDGE_GUTTER: f32 = 8.0;
pub const NARROW_WIDTH: f32 = 760.0;
pub const PRESS_SCALE: f32 = 0.97;
const DRAWER_EXIT_RATIO: f32 = 0.7;
pub const COMPACT_WIDTH: f32 = 520.0;
const CONTENT_MIN_WIDTH: f32 = 560.0;
const PREVIEW_DRAWER_CLOSE_INSET: f32 = 8.0;
const PREVIEW_DRAWER_CLOSE_SIZE: f32 = 28.0;
const PREVIEW_DRAWER_WIDTH: f32 = 320.0;
pub(crate) const PREVIEW_MIN_WIDTH: f32 = 208.0;
pub(crate) const PREVIEW_MAX_WIDTH: f32 = 800.0;
pub(crate) const SPLIT_MIN: f32 = 0.2;
pub(crate) const SPLIT_MAX: f32 = 0.8;
pub(crate) const SIDEBAR_MIN: f32 = 160.0;
pub(crate) const SIDEBAR_MAX: f32 = 400.0;
const SETTINGS_PANEL: [f32; 2] = [1040.0, 800.0];
const SETTINGS_MARGIN: f32 = 32.0;
const SETTINGS_MARGIN_COMPACT: f32 = 8.0;
pub const CHOOSER_NAME_KEY: &str = "chooser-name";
const PANE_RING_WIDTH: f32 = 2.0;
const PANE_RING_OFFSET: f32 = -2.0;

static UI_SCALE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x3f80_0000);

pub fn ui_scale() -> f32 {
    f32::from_bits(UI_SCALE.load(std::sync::atomic::Ordering::Relaxed))
}

fn split_gutter() -> f32 {
    (SPLIT_GUTTER / ui_scale()).max(GUTTER_MIN)
}

fn edge_gutter() -> f32 {
    (EDGE_GUTTER / ui_scale()).max(GUTTER_MIN)
}

pub fn sidebar_span(s: &Ui) -> f32 {
    (s.sidebar_width.clamp(SIDEBAR_MIN, SIDEBAR_MAX) / ui_scale().sqrt()).max(SIDEBAR_MIN)
}

fn preview_room(s: &Ui) -> f32 {
    let sidebar = if s.sidebar_open && s.window_size[0] >= NARROW_WIDTH {
        sidebar_span(s)
    } else {
        0.0
    };
    s.window_size[0] - sidebar - split_gutter() - edge_gutter() * 2.0 - CONTENT_MIN_WIDTH
}

pub fn preview_fits(s: &Ui) -> bool {
    preview_room(s) >= PREVIEW_MIN_WIDTH
}

pub fn preview_span(s: &Ui) -> f32 {
    s.preview_width.min(preview_room(s)).max(PREVIEW_MIN_WIDTH)
}

pub fn tab_bar_shown(s: &Ui) -> bool {
    s.chooser.is_none() && (s.services.config().appearance.always_show_tab_bar || s.tabs.len() > 1)
}

pub fn window_close(k: &Kit) -> El {
    IconButton::new(&lucide::X)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .help("Close window")
        .on_press(|_: &mut Ui, tx: &mut rune::Tx| tx.close_window())
        .build(k)
        .press_scale(PRESS_SCALE)
}

pub fn landing(el: El, pane: &Pane) -> El {
    if pane.opening() {
        el.instant_changes().motion(Spring::NONE)
    } else {
        el
    }
}

pub fn kit_for(s: &Ui, cx: &mut Cx<Ui>) -> &'static Kit {
    let config = s.services.config();
    let dark = match config.appearance.color_scheme {
        ColorScheme::Dark => true,
        ColorScheme::Light => false,
        ColorScheme::Auto => cx.system_dark(),
    };
    let scale = config.appearance.effective_scale(cx.system_text_scale());
    UI_SCALE.store(scale.to_bits(), std::sync::atomic::Ordering::Relaxed);
    cx.zoom(scale);
    cx.reduced_motion(config.appearance.reduce_animations);
    cx.time_scale(ANIMATION_SPEED);
    cx.keyboard_focus_only();
    let k = themed_kit(config.appearance.accent.as_deref(), dark);
    cx.foreground(k.c.text_base);
    cx.focus_ring(2.0, 2.0, k.c.border_focus);
    if !s.overlay_open() {
        cx.no_focus_rescue();
    }
    k
}

const LIGHT_BG_DEEP: &str = "#e8e8ec";
const LIGHT_BG_BASE: &str = "#ffffff";
const LIGHT_LAYER_01: &str = "#f4f4f6";
const LIGHT_HOVER: &str = "#16161e0d";
const LIGHT_PRESSED: &str = "#16161e17";
const LIGHT_TEXT_FAINT: &str = "#767679";

fn themed_kit(accent: Option<&str>, dark: bool) -> &'static Kit {
    match accent {
        Some(accent) if !accent.is_empty() => accent_kit(accent, dark),
        _ => base_kit(dark),
    }
}

pub fn base_kit(dark: bool) -> &'static Kit {
    use std::sync::OnceLock;
    static DARK: OnceLock<Kit> = OnceLock::new();
    static LIGHT: OnceLock<Kit> = OnceLock::new();
    let cell = if dark { &DARK } else { &LIGHT };
    cell.get_or_init(|| {
        let mut k = kit(dark).clone();
        k.glyph = lucide_glyphs();
        k.popover_escape = true;
        if !dark {
            #[expect(clippy::unwrap_used)]
            let c = |hex: &str| rune::color::hex(hex).unwrap();
            k.c.bg_deep = c(LIGHT_BG_DEEP);
            k.c.bg_base = c(LIGHT_BG_BASE);
            k.c.layer_01 = c(LIGHT_LAYER_01);
            k.c.hover = c(LIGHT_HOVER);
            k.c.pressed = c(LIGHT_PRESSED);
            k.c.text_faint = c(LIGHT_TEXT_FAINT);
        }
        k.metrics.checkbox = Some(rune_kit::CheckboxColors {
            fill: k.c.text_base,
            border: k.c.text_base,
            mark: k.c.bg_base,
            unchecked_border: Some(k.c.border_strong),
            ..rune_kit::CheckboxColors::kit(&k)
        });
        k
    })
}

fn lucide_glyphs() -> rune_kit::Glyphs {
    rune_kit::Glyphs {
        check: &lucide::CHECK,
        check_small: &lucide::CHECK,
        chevron_down: &lucide::CHEVRON_DOWN,
        chevron_up: &lucide::CHEVRON_UP,
        caret_right: &lucide::CHEVRON_RIGHT,
        triangle_down: &lucide::CHEVRON_DOWN,
        triangle_right: &lucide::CHEVRON_RIGHT,
        close: &lucide::X,
        clear: &lucide::CIRCLE_X,
        copy: &lucide::COPY,
        search: &lucide::SEARCH,
        lock: &lucide::LOCK,
        eye: &lucide::EYE,
        eye_off: &lucide::EYE_OFF,
        circle_x: &lucide::CIRCLE_X,
        dash: &lucide::MINUS,
    }
}

fn accent_kit(accent: &str, dark: bool) -> &'static Kit {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock, PoisonError};
    static CACHE: OnceLock<Mutex<HashMap<(bool, String), &'static Kit>>> = OnceLock::new();
    let mut cache = CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(kit) = cache.get(&(dark, accent.to_string())) {
        return kit;
    }
    let mut custom = base_kit(dark).clone();
    let bg = rune_theme_opencode::scale(accent, dark, 9);
    let ink = rune_theme_opencode::scale(accent, dark, if dark { 11 } else { 9 });
    let focus = rune_theme_opencode::scale(accent, dark, if dark { 11 } else { 9 });
    custom.c.bg_accent = bg;
    custom.c.text_accent = ink;
    custom.c.icon_accent = ink;
    custom.c.border_focus = focus;
    custom.c.border_active = bg;
    let leaked: &'static Kit = Box::leak(Box::new(custom));
    cache.insert((dark, accent.to_string()), leaked);
    leaked
}

pub fn view(s: &Ui, cx: &mut Cx<Ui>) -> El {
    let k = kit_for(s, cx);
    let _config = s.services.config();
    let mut layer: Vec<El> = Vec::new();
    let tab_bar = tab_bar(s, k, &mut layer);
    let toolbar = crate::toolbar::view(s, cx, &mut layer);
    let content_el = if s.chooser.is_some() {
        chooser(s, cx, &mut layer)
    } else {
        let narrow = s.window_size[0] < NARROW_WIDTH;
        let sidebar = if s.sidebar_open && !narrow {
            Some(crate::sidebar::view(s, cx))
        } else {
            None
        };
        let panes = tab_panes(s, cx);
        let preview = if s.preview_open && preview_fits(s) {
            Some(crate::preview::view(s, cx))
        } else {
            None
        };
        let content_width = (s.window_size[0]
            - if sidebar.is_some() {
                sidebar_span(s)
            } else {
                0.0
            })
        .max(400.0);
        let mut inner = panes;
        if let Some(preview) = preview {
            let ratio = (1.0 - (preview_span(s) / content_width)).clamp(0.35, 0.92);
            inner = SplitPane::horizontal(ratio, inner, pane(k, preview))
                .key("preview-split")
                .min_second(PREVIEW_MIN_WIDTH)
                .min_first(CONTENT_MIN_WIDTH)
                .divider_width(split_gutter())
                .divider_color(k.c.bg_deep)
                .on_change(|s: &mut Ui, ratio| {
                    let width = (s.window_size[0]
                        - if s.sidebar_open { sidebar_span(s) } else { 0.0 })
                    .max(400.0);
                    s.preview_width =
                        ((1.0 - ratio) * width).clamp(PREVIEW_MIN_WIDTH, PREVIEW_MAX_WIDTH);
                })
                .build(k);
        }
        let mut row_body = row()
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .pr(edge_gutter())
            .pl(if sidebar.is_some() {
                0.0
            } else {
                edge_gutter()
            })
            .fill(k.c.bg_deep);
        if let Some(sidebar) = sidebar {
            let span = s.window_size[0].max(600.0);
            let ratio = (sidebar_span(s) / span).clamp(0.05, 0.45);
            row_body = row_body.child(
                SplitPane::horizontal(ratio, sidebar, inner)
                    .key("sidebar-split")
                    .min_first(SIDEBAR_MIN)
                    .min_second(360.0)
                    .divider_width(1.0)
                    .divider_color(k.c.bg_deep)
                    .on_change(|s: &mut Ui, ratio| {
                        s.sidebar_width = (ratio * s.window_size[0].max(600.0) * ui_scale().sqrt())
                            .clamp(SIDEBAR_MIN, SIDEBAR_MAX)
                    })
                    .build(k),
            );
        } else {
            row_body = row_body.child(inner);
        }
        row_body
    };

    let status = el().h(edge_gutter());
    let content = content_el;
    let body = col()
        .key("tally-root")
        .w_full()
        .h_full()
        .min_h(0.0)
        .fill(k.c.bg_deep)
        .child(tab_bar)
        .child(toolbar)
        .child(content)
        .child(status)
        .on_layout(|s: &mut Ui, rect| {
            let size = [rect[2], rect[3]];
            if (s.window_size[0] - size[0]).abs() > 0.5 || (s.window_size[1] - size[1]).abs() > 0.5
            {
                let was_narrow = s.window_size[0] < NARROW_WIDTH;
                let preview_fitted = preview_fits(s);
                s.window_size = size;
                if !was_narrow && s.window_size[0] < NARROW_WIDTH {
                    s.sidebar_tucked = std::mem::take(&mut s.sidebar_open);
                } else if was_narrow && s.window_size[0] >= NARROW_WIDTH {
                    s.sidebar_open |= std::mem::take(&mut s.sidebar_tucked);
                }
                let fits = preview_fits(s);
                if preview_fitted && !fits {
                    s.preview_tucked = std::mem::take(&mut s.preview_open);
                } else if !preview_fitted && fits {
                    s.preview_open |= std::mem::take(&mut s.preview_tucked);
                }
                s.services.wake_window(s.id);
            }
        });

    if s.window_size[0] < NARROW_WIDTH && s.sidebar_open && s.chooser.is_none() {
        layer.push(
            el().key("drawer-scrim")
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .fill(k.c.scrim)
                .on_press(|s: &mut Ui| s.sidebar_open = false),
        );
        let sidebar = crate::sidebar::view(s, cx);
        let drawer_top = crate::toolbar::TOOLBAR_HEIGHT
            + if tab_bar_shown(s) {
                TAB_BAR_HEIGHT
            } else {
                0.0
            };
        layer.push(
            col()
                .key("drawer")
                .absolute(0.0, drawer_top)
                .w(264.0)
                .h((s.window_size[1] - drawer_top - edge_gutter()).max(200.0))
                .fill(k.c.bg_deep)
                .shadow(16.0, 40.0, k.c.scrim.alpha(0.4))
                .child(sidebar),
        );
    }
    if s.preview_open && !preview_fits(s) && s.chooser.is_none() {
        let top = crate::toolbar::TOOLBAR_HEIGHT
            + if tab_bar_shown(s) {
                TAB_BAR_HEIGHT
            } else {
                0.0
            };
        layer.push(
            el().key("preview-drawer-scrim")
                .absolute(0.0, top)
                .w_full()
                .h((s.window_size[1] - top).max(0.0))
                .fill(k.c.scrim)
                .on_press(|s: &mut Ui| s.preview_open = false),
        );
        let width = PREVIEW_DRAWER_WIDTH.min(s.window_size[0] - edge_gutter() * 2.0);
        layer.push(
            crate::depth::raised(
                k,
                col()
                    .key("preview-drawer")
                    .w(width)
                    .h((s.window_size[1] - top - edge_gutter()).max(200.0))
                    .radius(k.radius.lg)
                    .clip_rounded(k.radius.lg)
                    .fill(k.c.bg_base)
                    .child(crate::preview::view(s, cx))
                    .child(
                        rune_kit::IconButton::new(&lucide::X)
                            .variant(rune_kit::IconButtonVariant::GhostMuted)
                            .help("Close preview")
                            .shortcut("Esc")
                            .on_press(|s: &mut Ui| s.preview_open = false)
                            .build(k)
                            .press_scale(PRESS_SCALE)
                            .key("preview-drawer-close")
                            .absolute(
                                width - PREVIEW_DRAWER_CLOSE_INSET - PREVIEW_DRAWER_CLOSE_SIZE,
                                PREVIEW_DRAWER_CLOSE_INSET,
                            ),
                    ),
            )
            .absolute(s.window_size[0] - width - edge_gutter(), top)
            .transition(rune::Transition::push(rune::Edge::Trailing).springs(
                rune::SpringPair::with_exit_ratio(k.motion.overlay, DRAWER_EXIT_RATIO),
            )),
        );
    }
    if let Some(settings) = &s.settings {
        settings_overlay(s, cx, k, &mut layer, settings);
    }
    crate::tabs::split_drop(s, k, &mut layer);
    crate::tabs::pane_ghost(s, k, &mut layer);
    crate::operations_ui::overlay(s, k, &mut layer);
    crate::dialogs::view(s, cx, &mut layer);
    if let Some(palette) = &s.palette {
        crate::palette::view(s, cx, &mut layer, palette);
    }
    if s.glance.is_some() {
        layer.push(
            el().key("glance-scrim")
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .fill(crate::glance::scrim(k))
                .transition(rune::Transition::none())
                .on_press(|s: &mut Ui| s.glance = None),
        );
        if let Some(glance) = crate::glance::view(s, cx) {
            layer.push(glance);
        }
    }
    toasts(s, k, &mut layer);
    crate::menus::context_menu(s, k, &mut layer);
    crate::menus::field_menu(s, k, &mut layer);
    landing(rune_kit::root(body, layer), s.pane()).on_button(
        |s: &mut Ui, button, _: &mut rune::Tx| {
            if s.overlay_open() {
                return false;
            }
            match button {
                rune::PointerButton::Back => s.go_back(),
                rune::PointerButton::Forward => s.go_forward(),
                _ => return false,
            }
            true
        },
    )
}

fn settings_overlay(
    s: &Ui,
    cx: &mut Cx<Ui>,
    k: &Kit,
    layer: &mut Vec<El>,
    settings: &crate::settings::SettingsState,
) {
    let mut popups = Vec::new();
    let panel = crate::settings::view(s, cx, &mut popups, settings);
    let margin = if s.window_size[0] < COMPACT_WIDTH {
        SETTINGS_MARGIN_COMPACT
    } else {
        SETTINGS_MARGIN
    };
    let width = (s.window_size[0] - margin * 2.0).min(SETTINGS_PANEL[0]);
    let height = (s.window_size[1] - margin * 2.0).min(SETTINGS_PANEL[1]);
    let panel = el()
        .key("settings-panel")
        .size(width, height)
        .radius(k.radius.xl)
        .clip_rounded(k.radius.xl)
        .border(
            1.0,
            if k.dark {
                k.c.border_base
            } else {
                k.c.border_muted
            },
        )
        .child(headless::Dialog::focus_shield())
        .child(panel);
    headless::Dialog::new("settings")
        .open(true)
        .modal(true)
        .label("Settings")
        .scrim(el().fill(k.c.scrim).token_motion(k.motion.overlay))
        .layer_box(col().padding(SETTINGS_MARGIN).center())
        .content(k.elevate(panel, &k.elevation.overlay))
        .on_close(|s: &mut Ui| s.settings = None)
        .build(layer);
    layer.extend(popups);
}

fn tab_bar(s: &Ui, k: &Kit, layer: &mut Vec<El>) -> El {
    if s.chooser.is_some() {
        return el()
            .key("chooser-title")
            .w_full()
            .h(TAB_BAR_HEIGHT)
            .px(12.0)
            .center_y()
            .fill(k.c.page)
            .child(
                text(s.pane().location.title())
                    .font(k.ty.ui_medium)
                    .color(k.c.text_base),
            );
    }
    if !tab_bar_shown(s) {
        return el().h(0.0);
    }
    crate::tabs::tab_bar(s, k, layer)
}

fn pane(k: &Kit, child: El) -> El {
    crate::depth::raised(
        k,
        col()
            .w_full()
            .h_full()
            .min_h(0.0)
            .radius(k.radius.xl)
            .clip_rounded(k.radius.xl)
            .fill(k.c.bg_base)
            .child(child),
    )
}

fn browser_pane(s: &Ui, cx: &mut Cx<Ui>, k: &Kit, index: usize) -> El {
    let tab = s.tab();
    let active = tab.active == index;
    let model = &tab.panes[index];
    let pane_id = model.id;
    let focus_key = crate::state::pane_focus_key(pane_id);
    let entered = focus_key.clone();
    let mut body = col()
        .w_full()
        .h_full()
        .min_h(0.0)
        .on_button(move |s: &mut Ui, button, tx: &mut rune::Tx| {
            if !s.overlay_open()
                && matches!(
                    button,
                    rune::PointerButton::Back | rune::PointerButton::Forward
                )
            {
                s.focus_pane_id(pane_id);
                tx.focus(entered.clone(), false);
            }
            false
        })
        .child(
            el().key(focus_key.clone())
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .role("group")
                .label(model.location.title())
                .focusable(true)
                .no_focus_ring()
                .on_key(crate::keys::on_key)
                .on_focus_change(move |s: &mut Ui, focused, _| {
                    if focused {
                        s.focus_pane_id(pane_id);
                        s.focus = crate::state::FocusArea::View;
                    }
                })
                .child(crate::browser::browser(s, cx, pane_id, active)),
        );
    if crate::toolbar::status_wanted(s, model, active) {
        body = body.child(crate::toolbar::status_bar(s, k, model, active));
    }
    if tab.panes.len() > 1 {
        body = body.child(crate::tabs::pane_close(k, index));
    }
    body = body.child(
        el().pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .a11y_hidden()
            .focus_ring_for(
                focus_key,
                PANE_RING_WIDTH,
                PANE_RING_OFFSET,
                k.c.border_focus,
            )
            .focus_ring_radius(k.radius.xl),
    );
    pane(k, body).hover_group()
}

fn tab_panes(s: &Ui, cx: &mut Cx<Ui>) -> El {
    let k = kit_for(s, cx);
    let tab = s.tab();
    let first = browser_pane(s, cx, k, 0);
    if tab.panes.len() == 1 {
        return crate::tabs::panes_area(first);
    }
    let second = browser_pane(s, cx, k, 1);
    let split = SplitPane::horizontal(tab.split_ratio, first, second)
        .key("pane-split")
        .min_first(260.0)
        .min_second(260.0)
        .divider_width(split_gutter())
        .handle_size(SPLIT_HANDLE)
        .divider_color(k.c.bg_deep)
        .active_color(k.c.border_focus)
        .on_change(|s: &mut Ui, ratio| s.tab_mut().split_ratio = ratio.clamp(SPLIT_MIN, SPLIT_MAX))
        .build(k);
    crate::tabs::panes_area(split)
}

fn chooser(s: &Ui, cx: &mut Cx<Ui>, layer: &mut Vec<El>) -> El {
    let k = kit_for(s, cx);
    let Some(chooser) = &s.chooser else {
        return el();
    };
    let browser = tab_panes(s, cx);
    let saving_files = !chooser.request.files.is_empty();
    let name_el = if saving_files {
        col()
            .w_full()
            .gap(4.0)
            .child(
                text(if chooser.request.files.len() == 1 {
                    "1 file".to_string()
                } else {
                    format!("{} files", chooser.request.files.len())
                })
                .font(k.ty.text_small)
                .color(k.c.text_muted),
            )
            .child(
                text(chooser.request.files.join(", "))
                    .font(k.ty.ui)
                    .color(k.c.text_base)
                    .max_lines(2),
            )
    } else if chooser.request.save {
        let error = chooser.name_error.map(|e| e.message());
        let input = rune_kit::TextInput::new(&chooser.name)
            .width(None)
            .label("File name")
            .invalid(error.is_some())
            .on_edit(|s: &mut Ui| match s.chooser.as_mut() {
                Some(owner) => &mut owner.name,
                None => stray(&mut s.stray),
            })
            .on_change(|s: &mut Ui, _| {
                if let Some(c) = s.chooser.as_mut() {
                    c.name_changed();
                }
            })
            .on_submit(actions::accept_chooser_tx)
            .build(k)
            .key(CHOOSER_NAME_KEY);
        rune_kit::Field::new()
            .label("File name")
            .error_opt(error)
            .control(input)
            .build(k)
    } else {
        el()
    };
    let mut select = |index: usize, options: Vec<rune_kit::SelectOption>, current: Option<&str>| {
        rune_kit::Select::options(format!("chooser-option-{index}"), options)
            .label(if index == 0 {
                "File type".to_string()
            } else {
                crate::state::mnemonic_label(&chooser.request.choices[index - 1].1)
            })
            .current(current)
            .open(chooser.open_select == Some(index))
            .on_toggle(move |s: &mut Ui| {
                if let Some(c) = s.chooser.as_mut() {
                    c.open_select = if c.open_select == Some(index) {
                        None
                    } else {
                        Some(index)
                    }
                }
            })
            .on_close(|s: &mut Ui| {
                if let Some(c) = s.chooser.as_mut() {
                    c.open_select = None
                }
            })
            .on_choose(move |s: &mut Ui, value, _| {
                let Some(c) = s.chooser.as_mut() else { return };
                c.open_select = None;
                if index == 0 {
                    let Some(f) = value
                        .parse::<usize>()
                        .ok()
                        .and_then(|i| c.request.filters.get(i))
                    else {
                        return;
                    };
                    c.request.current_filter = Some(f.clone());
                    c.filter = Arc::new(crate::state::ChooserFilter::new(
                        Some(f),
                        c.request.directory,
                    ));
                    s.pane_mut().clear_selection();
                    s.pane_mut().cursor = None;
                    s.start_listing();
                } else if let Some(choice) = c.request.choices.get_mut(index - 1) {
                    choice.3 = value.to_owned();
                }
            })
            .build(k, layer)
    };
    let request = &chooser.request;
    let mut controls = col().w_full().gap(4.0);
    for (i, (_, label, options, selected)) in request.choices.iter().enumerate() {
        let options = if options.is_empty() {
            vec![
                rune_kit::SelectOption::new("true", "Yes"),
                rune_kit::SelectOption::new("false", "No"),
            ]
        } else {
            options
                .iter()
                .map(|(id, name)| rune_kit::SelectOption::new(id, name))
                .collect()
        };
        controls = controls.child(
            row()
                .w_full()
                .px(12.0)
                .items_center()
                .child(
                    text(crate::state::mnemonic_label(label))
                        .font(k.ty.text_xsmall)
                        .grow(1.0),
                )
                .child(select(i + 1, options, Some(selected))),
        );
    }
    let filters = if request.filters.is_empty() {
        el()
    } else {
        let options = request
            .filters
            .iter()
            .enumerate()
            .map(|(i, (name, _))| rune_kit::SelectOption::new(i.to_string(), name))
            .collect();
        let current = request
            .filters
            .iter()
            .position(|f| Some(f) == request.current_filter.as_ref())
            .map(|i| i.to_string());
        select(0, options, current.as_deref())
    };
    let footer = row()
        .w_full()
        .h(52.0)
        .px(12.0)
        .gap(8.0)
        .items_center()
        .justify_end()
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_muted)
        .child(filters)
        .child(el().grow(1.0))
        .child(
            Button::new("Cancel")
                .variant(ButtonVariant::Neutral)
                .on_press(|s: &mut Ui| actions::cancel_chooser(s))
                .build(k)
                .press_scale(PRESS_SCALE),
        )
        .child(
            Button::new(
                request
                    .accept_label
                    .as_ref()
                    .map(|s| crate::state::mnemonic_label(s))
                    .unwrap_or_else(|| {
                        if request.save {
                            "Save".into()
                        } else {
                            "Open".into()
                        }
                    }),
            )
            .variant(ButtonVariant::Submit)
            .on_press(actions::accept_chooser_tx)
            .build(k)
            .press_scale(PRESS_SCALE),
        );
    col()
        .key("chooser")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(el().w_full().grow(1.0).min_h(0.0).child(browser))
        .child(if chooser.request.save {
            col().w_full().padding(12.0).child(name_el)
        } else {
            el()
        })
        .child(controls)
        .child(footer)
}

fn sync_toast_pause(s: &mut Ui) {
    let now = s.toast_clock.elapsed().as_secs_f64();
    let event = if s.toast_hovered || s.toast_focused {
        rune_kit::ToastEvent::PointerOver { now }
    } else {
        rune_kit::ToastEvent::PointerLeft { now }
    };
    let _ = s.toasts.step(event);
}

fn toasts(s: &Ui, k: &Kit, layer: &mut Vec<El>) {
    let covered = s.dialog.is_some()
        || s.settings.is_some()
        || s.palette.is_some()
        || s.glance.is_some()
        || s.menus.main_open
        || s.menus.display_open;
    let tracker = (!s.sidebar_open && !covered)
        .then(|| crate::operations_ui::tracker(s, k))
        .flatten();
    let settings = crate::operations_ui::broken_settings(s, k);
    if s.toasts.entries().is_empty()
        && s.unfinished.is_empty()
        && tracker.is_none()
        && settings.is_none()
    {
        return;
    }
    let mut region = rune_kit::ToastRegion::new();
    if let Some(settings) = settings {
        region = region.toast(settings);
    }
    for card in crate::operations_ui::unfinished(s, k) {
        region = region.toast(card);
    }
    if let Some(tracker) = tracker {
        region = region.toast(tracker);
    }
    for entry in s.toasts.entries() {
        let id = entry.id;
        let mut toast = rune_kit::Toast::new(format!("toast-{id}"), entry.options.title.clone())
            .wrap_title(true)
            .on_hover_change(|s: &mut Ui, hovered, _| {
                s.toast_hovered = hovered;
                sync_toast_pause(s);
            })
            .on_focus_within_change(|s: &mut Ui, focused, _| {
                s.toast_focused = focused;
                sync_toast_pause(s);
            })
            .on_close(move |s: &mut Ui| {
                let _ = s.toasts.step(rune_kit::ToastEvent::Dismissed {
                    id: Some(id),
                    now: s.toast_clock.elapsed().as_secs_f64(),
                });
            });
        if let Some(detail) = &entry.options.detail {
            toast = toast.description(detail.clone());
        }
        if entry.options.error.is_some() {
            toast = toast
                .role("alert")
                .lead(rune::icon(&lucide::CIRCLE_X, 16.0).color(k.c.danger.icon));
            if let Some((job, retry)) = entry.options.again.clone() {
                toast = toast.action(k, "Try Again", true, move |s: &mut Ui, _| {
                    actions::try_again(s, job, retry.clone())
                });
            }
            toast = toast.action(k, "More Info", true, move |s: &mut Ui, _| {
                actions::open_error_details(s, id)
            });
        }
        region = region.toast(toast.build(k));
    }
    layer.push(region.build(k));
}

#[cfg(test)]
mod ui_feedback_tests {
    use std::path::PathBuf;

    use rune::{Env, Runtime};
    use tally_core::config::OperationsButton;
    use tally_core::location::Location;
    use tally_core::operations::Progress as OpProgress;

    use crate::actions;
    use crate::services::JobView;
    use crate::state::{Dialog, OperationsAnchor, Ui};

    fn test_poll(s: &mut Ui, now: f64, _tx: &mut rune::Tx) -> bool {
        if let Some(Dialog::ErrorDetails { copy_state, .. }) = &mut s.dialog {
            return copy_state.poll(now);
        }
        false
    }

    fn test_runtime(tmp: &tempfile::TempDir) -> Runtime<Ui> {
        let mut ui = Ui::new(Some(Location::local(tmp.path().to_path_buf())), None);
        ui.sidebar_open = true;
        ui.window_size = [1280.0, 800.0];
        ui.last_frame_size = [1280.0, 800.0];
        let mut rt = Runtime::new(ui, super::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.poll = Some(test_poll);
        rt
    }

    fn has_text(rt: &Runtime<Ui>, needle: &str) -> bool {
        rt.elements()
            .into_iter()
            .filter_map(|e| e.text)
            .any(|t| t.contains(needle))
    }

    #[test]
    fn the_sidebar_returns_when_the_window_is_wide_again() {
        let tmp = tempfile::tempdir().unwrap();
        for docked in [true, false] {
            let mut rt = test_runtime(&tmp);
            rt.state.sidebar_open = docked;
            rt.frame(0.0);
            for (step, width) in [super::NARROW_WIDTH - 100.0, 1280.0]
                .into_iter()
                .enumerate()
            {
                rt.set_viewport((width, 800.0), 1.0);
                rt.frame(step as f64 + 1.0);
                rt.frame(step as f64 + 1.5);
                let wide = width >= super::NARROW_WIDTH;
                assert_eq!(rt.state.sidebar_open, docked && wide, "{width}");
            }
        }
    }

    #[test]
    fn error_toast_more_info_opens_sanitized_prompt_and_copies_only_on_ack() {
        let tmp = tempfile::tempdir().unwrap();
        let board = rune::clipboard::memory();
        let mut rt = test_runtime(&tmp);
        rt.use_clipboard(&board);

        actions::error_for_remote(
            &mut rt.state,
            "Could not disconnect",
            "smb://alice:hunter2@nas.local/docs?token=tok_secret_999",
            "Failed auth for smb://alice:hunter2@nas.local/docs?token=tok_secret_999",
            "Disconnect",
        );
        rt.frame(0.0);

        assert!(has_text(&rt, "More Info"));
        let more_info = rt
            .elements()
            .into_iter()
            .find(|e| e.role == "button" && e.label.as_deref() == Some("More Info"))
            .expect("More Info button on error toast");
        rt.click(&more_info.path);
        rt.frame(0.1);

        let expected_prompt = match &rt.state.dialog {
            Some(Dialog::ErrorDetails { report, .. }) => report.prompt(),
            _ => panic!("expected ErrorDetails dialog"),
        };
        assert!(!expected_prompt.contains("hunter2"));
        assert!(!expected_prompt.contains("tok_secret_999"));
        assert!(expected_prompt.contains("smb://[redacted]@nas.local/docs?token=[redacted]"));
        assert!(has_text(&rt, "Copy Prompt"));

        board.fail_writes(Some("clipboard locked"));
        rt.click("copy-prompt-button");
        rt.frame(0.2);
        rt.frame(0.3);
        assert!(has_text(&rt, "Copy Prompt"));
        assert!(!has_text(&rt, "Copied"));
        assert!(has_text(&rt, "clipboard locked"));

        board.fail_writes(None);
        rt.click("copy-prompt-button");
        rt.frame(0.4);
        rt.frame(0.5);
        assert!(has_text(&rt, "Copied"));
        assert_eq!(
            board.text().as_deref().map(String::as_str),
            Some(expected_prompt.as_str())
        );

        rt.frame(3.5);
        assert!(has_text(&rt, "Copy Prompt"));
    }

    #[test]
    fn sidebar_operations_indicator_works_with_hidden_toolbar_button() {
        let tmp = tempfile::tempdir().unwrap();
        let mut rt = test_runtime(&tmp);
        let prev = rt.state.services.config().appearance.operations_button;
        rt.state
            .services
            .update_config_silent(|c| c.appearance.operations_button = OperationsButton::Never);

        rt.state.jobs.push(JobView {
            id: 9001,
            label: "Copy".into(),
            progress: OpProgress {
                operation: "Copy".into(),
                current: PathBuf::from("/tmp/fixture/large.bin"),
                done_items: 0,
                total_items: 1,
                done_bytes: 50_000_000,
                total_bytes: 100_000_000,
                paused: false,
            },
            running: true,
            paused: false,
            ..Default::default()
        });
        rt.frame(0.0);

        assert!(
            rt.elements()
                .iter()
                .any(|e| e.key.as_deref() == Some("sidebar-operations-card"))
        );
        assert!(has_text(&rt, "Copying"));
        assert!(has_text(&rt, "50%"));

        rt.click("sidebar-operations-card");
        rt.frame(0.1);
        assert!(rt.state.operations_open);
        assert_eq!(rt.state.operations_anchor, OperationsAnchor::Sidebar);
        assert!(has_text(&rt, "File Operations"));
        assert!(has_text(&rt, "Cancel"));

        rt.update(|s, _| {
            s.jobs[0].progress.done_bytes = 100_000_000;
        });
        rt.frame(0.2);
        assert!(has_text(&rt, "Finishing…"));
        assert!(!has_text(&rt, "100%"));

        let cancel_btn = rt
            .elements()
            .into_iter()
            .find(|e| e.role == "button" && e.label.as_deref() == Some("Cancel"))
            .expect("Cancel button in operations inspector");
        rt.click(&cancel_btn.path);
        rt.frame(0.3);
        assert!(rt.state.cancelling_jobs.contains(&9001));
        assert!(has_text(&rt, "Cancelling…"));

        rt.state
            .services
            .update_config_silent(move |c| c.appearance.operations_button = prev);
    }

    #[test]
    fn multi_file_op_failure_and_remote_busy_conditions_surface_in_ui() {
        let tmp = tempfile::tempdir().unwrap();
        let mut rt = test_runtime(&tmp);
        let uri = "sftp://alice:secret@files.example.internal/share".to_string();
        rt.state.remote_mounts = vec![("Work Share".into(), uri.clone())];
        rt.state.jobs.push(JobView {
            id: 42,
            label: "Copy".into(),
            progress: OpProgress {
                operation: "Copy".into(),
                current: PathBuf::from(format!("{uri}/report.pdf")),
                done_items: 0,
                total_items: 2,
                done_bytes: 100,
                total_bytes: 200,
                paused: false,
            },
            running: true,
            paused: false,
            ..Default::default()
        });
        rt.frame(0.0);

        let mount_row = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(&format!("mount-{uri}")))
            .expect("remote mount row");
        assert!(has_text(&rt, "Busy"));
        assert!(
            mount_row
                .help
                .as_deref()
                .is_some_and(|tip| tip.contains("Busy") && !tip.contains("secret"))
        );

        let mut report = tally_core::operations::OpReport {
            operation: "Copy".into(),
            ..Default::default()
        };
        report.failed.push((
            PathBuf::from("/tmp/fixture/alpha.txt"),
            "Permission denied".into(),
        ));
        report.failed.push((
            PathBuf::from("/tmp/fixture/beta.txt"),
            "Read-only file system".into(),
        ));
        rt.update(move |s, _| {
            actions::error_for_op(s, 42, "Copy", &report);
        });
        rt.frame(0.1);
        let more_info = rt
            .elements()
            .into_iter()
            .find(|e| e.role == "button" && e.label.as_deref() == Some("More Info"))
            .expect("More Info button for multi-file op failure");
        rt.click(&more_info.path);
        rt.frame(0.2);

        assert!(has_text(&rt, "/tmp/fixture/alpha.txt"));
        assert!(has_text(&rt, "/tmp/fixture/beta.txt"));
        assert!(has_text(&rt, "Permission denied"));
        assert!(has_text(&rt, "Read-only file system"));
    }
}

#[cfg(test)]
mod split_tests {
    use rune::{Env, Runtime};
    use tally_core::config::ViewMode;
    use tally_core::location::Location;

    use crate::state::Ui;

    const SIZE: (f32, f32) = (1280.0, 800.0);
    const BESIDE: f32 = 2.0;
    const PULL: f32 = 80.0;

    fn rect(rt: &Runtime<Ui>, path: &str) -> [f32; 4] {
        rt.elements()
            .into_iter()
            .find(|e| e.path.ends_with(path))
            .map(|e| e.rect)
            .expect(path)
    }

    fn split(dir: &tempfile::TempDir) -> Runtime<Ui> {
        let mut ui = Ui::new(Some(Location::local(dir.path().to_path_buf())), None);
        ui.window_size = [SIZE.0, SIZE.1];
        ui.last_frame_size = [SIZE.0, SIZE.1];
        ui.toggle_split();
        for pane in &mut ui.tab_mut().panes {
            pane.view = ViewMode::List;
        }
        let mut rt = Runtime::new(ui, super::view, SIZE, Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(0.02);
        rt
    }

    fn pull_header_beside_divider(right: bool) -> Runtime<Ui> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), b"").unwrap();
        let mut rt = split(&dir);
        let divider = rect(&rt, "pane-split/split-panes/split-divider");
        let header = rect(&rt, "list-header");
        let x = if right {
            divider[0] + divider[2] + BESIDE
        } else {
            divider[0] - BESIDE
        };
        let y = header[1] + header[3] / 2.0;
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        rt.frame(0.04);
        for (i, step) in [PULL / 2.0, PULL].into_iter().enumerate() {
            rt.pointer_move(x - step, y + 2.0);
            rt.frame(0.06 + i as f64 * 0.02);
        }
        assert!(
            rt.state.tab_drops.pane.is_none(),
            "header started a tear-out"
        );
        rt.pointer_up(x - PULL, y + 2.0);
        rt.frame(0.12);
        rt
    }

    #[test]
    fn dragging_a_header_beside_the_divider_resizes_instead_of_tearing() {
        for right in [false, true] {
            let rt = pull_header_beside_divider(right);
            assert_eq!(rt.state.tab().panes.len(), 2);
            assert!(
                rt.state.tab().split_ratio < 0.5,
                "right side {right}: split stayed at {}",
                rt.state.tab().split_ratio
            );
        }
    }
}
