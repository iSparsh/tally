use rune::{Cx, El, ScrollSpec, col, el, row, text};
use rune_kit::shell::{SplitPane, TabItem, TabOverflow, TabStrip};
use rune_kit::{Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit};
use rune_theme_opencode::{icons, kit};

use tally_core::config::ColorScheme;

use crate::actions;
use crate::state::Ui;

pub const ANIMATION_SPEED: f32 = 4.0;
const SPLIT_GUTTER: f32 = 12.0;

pub fn tab_bar_shown(s: &Ui) -> bool {
    s.chooser.is_none() && (s.services.config().appearance.always_show_tab_bar || s.tabs.len() > 1)
}

pub fn window_close(k: &Kit) -> El {
    IconButton::new(&icons::CLOSE)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .help("Close window")
        .on_press_tx(|_: &mut Ui, tx| tx.close_window())
        .build(k)
}

pub fn kit_for(s: &Ui, cx: &mut Cx<Ui>) -> &'static Kit {
    let config = s.services.config();
    let dark = match config.appearance.color_scheme {
        ColorScheme::Dark => true,
        ColorScheme::Light => false,
        ColorScheme::Auto => cx.system_dark(),
    };
    cx.reduced_motion(config.appearance.reduce_animations);
    cx.time_scale(ANIMATION_SPEED);
    cx.keyboard_focus_only();
    let k = match config.appearance.accent.as_deref() {
        Some(accent) if !accent.is_empty() => accent_kit(accent, dark),
        _ => kit(dark),
    };
    cx.foreground(k.c.text_base);
    cx.focus_ring(2.0, 2.0, k.c.border_focus);
    k
}

fn accent_kit(accent: &str, dark: bool) -> &'static Kit {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<(bool, String), &'static Kit>>> = OnceLock::new();
    let mut cache = CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap();
    if let Some(kit) = cache.get(&(dark, accent.to_string())) {
        return kit;
    }
    let mut custom = kit(dark).clone();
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

fn panel(k: &Kit, child: El) -> El {
    k.elevate(
        col()
            .w_full()
            .min_h(0.0)
            .radius(10.0)
            .clip_rounded(10.0)
            .fill(k.c.bg_base)
            .child(child),
        &k.elevation.raised,
    )
    .mr(8.0)
    .mb(8.0)
    .grow(1.0)
    .min_h(0.0)
}

pub fn view(s: &Ui, cx: &mut Cx<Ui>) -> El {
    let k = kit_for(s, cx);
    let _config = s.services.config();
    let mut layer: Vec<El> = Vec::new();
    let tab_bar = tab_bar(s, k);
    let toolbar = if s.settings.is_some() {
        el().h(0.0)
    } else {
        crate::toolbar::view(s, cx, &mut layer)
    };
    let content_el = if let Some(settings) = &s.settings {
        panel(k, crate::settings::view(s, cx, &mut layer, settings))
    } else if s.chooser.is_some() {
        chooser(s, cx)
    } else {
        let narrow = s.window_size[0] < 760.0;
        let sidebar = if s.sidebar_open && !narrow {
            Some(crate::sidebar::view(s, cx))
        } else {
            None
        };
        let panes = tab_panes(s, cx);
        let preview = if s.preview_open && s.window_size[0] >= 860.0 {
            Some(crate::preview::view(s, cx))
        } else {
            None
        };
        let content_width = (s.window_size[0]
            - if sidebar.is_some() {
                s.sidebar_width
            } else {
                0.0
            })
        .max(400.0);
        let mut inner = panes;
        if let Some(preview) = preview {
            let ratio = (1.0 - (s.preview_width / content_width)).clamp(0.35, 0.92);
            inner = SplitPane::horizontal(ratio, inner, pane(k, preview))
                .key("preview-split")
                .min_second(220.0)
                .min_first(320.0)
                .divider_width(SPLIT_GUTTER)
                .divider_color(k.c.bg_deep)
                .on_change(|s: &mut Ui, ratio| {
                    let width = (s.window_size[0]
                        - if s.sidebar_open { s.sidebar_width } else { 0.0 })
                    .max(400.0);
                    s.preview_width = ((1.0 - ratio) * width).clamp(208.0_f32, 800.0);
                })
                .build(k);
        }
        let mut row_body = row().w_full().grow(1.0).min_h(0.0).fill(k.c.bg_deep);
        if let Some(sidebar) = sidebar {
            let ratio = (s.sidebar_width / s.window_size[0].max(600.0)).clamp(0.12, 0.45);
            row_body = row_body.child(
                SplitPane::horizontal(ratio, sidebar, inner)
                    .key("sidebar-split")
                    .min_first(160.0)
                    .min_second(360.0)
                    .divider_width(1.0)
                    .divider_color(k.c.bg_deep)
                    .on_change(|s: &mut Ui, ratio| {
                        s.sidebar_width = (ratio * s.window_size[0].max(600.0)).clamp(160.0, 400.0)
                    })
                    .build(k),
            );
        } else {
            row_body = row_body.child(inner);
        }
        row_body
    };

    let status = if s.settings.is_some() {
        el()
    } else {
        crate::toolbar::status_bar(s, cx)
    };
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
                let was_narrow = s.window_size[0] < 760.0;
                s.window_size = size;
                if !was_narrow && s.window_size[0] < 760.0 {
                    s.sidebar_open = false;
                }
                s.services.wake();
            }
        });

    if s.window_size[0] < 760.0 && s.sidebar_open && s.settings.is_none() && s.chooser.is_none() {
        layer.push(
            el().key("drawer-scrim")
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .fill(k.c.scrim)
                .on_press(|s: &mut Ui| s.sidebar_open = false),
        );
        let sidebar = crate::sidebar::view(s, cx);
        layer.push(
            col()
                .key("drawer")
                .absolute(0.0, 78.0)
                .w(264.0)
                .h((s.window_size[1] - 102.0).max(200.0))
                .fill(k.c.bg_deep)
                .shadow(16.0, 40.0, k.c.scrim.alpha(0.4))
                .child(sidebar),
        );
    }
    crate::menus::context_menu(s, k, &mut layer);
    crate::dialogs::view(s, cx, &mut layer);
    if let Some(palette) = &s.palette {
        crate::palette::view(s, cx, &mut layer, palette);
    }
    if s.operations_open {
        layer.push(operations_popover(s, k));
    }
    if s.glance.is_some() {
        layer.push(
            el().key("glance-scrim")
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .fill(k.c.scrim)
                .transition(crate::glance::scrim_transition(k))
                .on_press(|s: &mut Ui| s.glance = None),
        );
        if let Some(glance) = crate::glance::view(s, cx) {
            layer.push(glance);
        }
    }
    toasts(s, k, &mut layer);
    rune_kit::root(body, layer)
}

fn tab_bar(s: &Ui, k: &Kit) -> El {
    if s.chooser.is_some() {
        return el()
            .key("chooser-title")
            .w_full()
            .h(38.0)
            .px(12.0)
            .center_y()
            .fill(k.c.page)
            .child(
                text(s.pane().location.title())
                    .font(k.ty.ui_medium)
                    .color(k.c.text_base),
            );
    }
    let config = s.services.config();
    if !tab_bar_shown(s) {
        return el().h(0.0);
    }
    let active_id = s.active_tab.to_string();
    let items: Vec<TabItem<Ui>> = s
        .tabs
        .iter()
        .enumerate()
        .map(|(i, tab)| {
            TabItem::new(i.to_string(), tab.title())
                .icon(&icons::FOLDER)
                .closable(config.appearance.show_close_buttons && s.tabs.len() > 1)
        })
        .collect();
    let add = IconButton::new(&icons::PLUS)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .help("New tab")
        .shortcut("Ctrl+T")
        .on_press(|s: &mut Ui| {
            let location = s.pane().location.clone();
            s.add_tab(location);
        })
        .build(k);
    let strip = TabStrip::new("tabs", rune_kit::shell::TabOrientation::Horizontal)
        .tabs(items)
        .active(Some(active_id.as_str()))
        .row_height(28.0)
        .gap(6.0)
        .overflow(TabOverflow::HORIZONTAL_DEFAULT)
        .trailing_action(add)
        .trailing_width(28.0)
        .on_select(|s: &mut Ui, id, _| {
            if let Ok(index) = id.parse::<usize>() {
                s.active_tab = index.min(s.tabs.len().saturating_sub(1));
                s.update_window_info();
            }
        })
        .on_close(|s: &mut Ui, id, _| {
            if let Ok(index) = id.parse::<usize>() {
                s.close_tab(index);
            }
        })
        .on_double_click(|s: &mut Ui, _, _| {
            let location = s.pane().location.clone();
            s.add_tab(location);
        })
        .build(k);
    row()
        .key("tab-bar")
        .w_full()
        .h(36.0)
        .px(8.0)
        .items_center()
        .gap(4.0)
        .fill(k.c.bg_deep)
        .child(el().grow(1.0).min_w(0.0).child(strip))
        .children(config.appearance.show_window_close.then(|| window_close(k)))
}

fn pane(k: &Kit, child: El) -> El {
    col()
        .w_full()
        .h_full()
        .min_h(0.0)
        .radius(10.0)
        .clip_rounded(10.0)
        .fill(k.c.bg_base)
        .child(child)
}

fn tab_panes(s: &Ui, cx: &mut Cx<Ui>) -> El {
    let k = kit_for(s, cx);
    let tab = s.tab();
    let first = pane(
        k,
        crate::browser::browser(s, cx, tab.panes[0].id, tab.active == 0),
    );
    if tab.panes.len() == 1 {
        return first;
    }
    let second = pane(
        k,
        crate::browser::browser(s, cx, tab.panes[1].id, tab.active == 1),
    );
    SplitPane::horizontal(tab.split_ratio, first, second)
        .key("pane-split")
        .min_first(260.0)
        .min_second(260.0)
        .divider_width(SPLIT_GUTTER)
        .divider_color(k.c.bg_deep)
        .active_color(k.c.border_focus)
        .on_change(|s: &mut Ui, ratio| s.tab_mut().split_ratio = ratio.clamp(0.2, 0.8))
        .build(k)
}

fn chooser(s: &Ui, cx: &mut Cx<Ui>) -> El {
    let k = kit_for(s, cx);
    let Some(chooser) = &s.chooser else {
        return el();
    };
    let browser = tab_panes(s, cx);
    let name_el = if chooser.request.save {
        rune_kit::TextInput::new(&chooser.name)
            .label("File name")
            .on_edit(|s: &mut Ui| &mut s.chooser.as_mut().unwrap().name)
            .on_submit(|s: &mut Ui, _| actions::accept_chooser(s))
            .build(k)
    } else {
        el()
    };
    let filters = if chooser.request.filters.is_empty() {
        String::new()
    } else {
        chooser
            .request
            .filters
            .iter()
            .map(|(n, _)| n.clone())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let footer = row()
        .w_full()
        .h(52.0)
        .px(12.0)
        .gap(8.0)
        .items_center()
        .justify_end()
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_muted)
        .child(
            text(filters)
                .font(k.ty.text_xsmall)
                .color(k.c.text_muted)
                .grow(1.0),
        )
        .child(
            Button::new("Cancel")
                .variant(ButtonVariant::Ghost)
                .on_press(|s: &mut Ui| actions::cancel_chooser(s))
                .build(k),
        )
        .child(
            Button::new(if chooser.request.save { "Save" } else { "Open" })
                .variant(ButtonVariant::Submit)
                .on_press(|s: &mut Ui| actions::accept_chooser(s))
                .build(k),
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
        .child(footer)
}

fn operations_popover(s: &Ui, k: &Kit) -> El {
    let width = 360.0;
    let mut card = col()
        .key("operations-popover")
        .absolute(
            (s.window_size[0] - width - 16.0).max(8.0),
            (s.window_size[1] - 320.0).max(48.0),
        )
        .w(width)
        .max_h(360.0)
        .padding(10.0)
        .gap(8.0)
        .radius(k.radius.lg)
        .fill(k.c.layer_01);
    card = card.child(
        row()
            .w_full()
            .items_center()
            .justify_between()
            .child(
                text("File Operations")
                    .font(k.ty.small_medium)
                    .color(k.c.text_base),
            )
            .child(
                IconButton::new(&icons::CLOSE)
                    .variant(IconButtonVariant::GhostMuted)
                    .help("Close")
                    .on_press(|s: &mut Ui| s.operations_open = false)
                    .build(k),
            ),
    );
    if s.jobs.is_empty() {
        card = card.child(
            text("No file operations yet")
                .font(k.ty.text_small)
                .color(k.c.text_muted),
        );
    }
    let mut job_list = col().w_full().gap(10.0).max_h(260.0).scroll(ScrollSpec {
        stick_bottom: false,
    });
    for job in s.jobs.iter().rev() {
        let running = job.running;
        let paused = job.paused;
        let progress = if job.progress.total_bytes > 0 {
            (job.progress.done_bytes as f32 / job.progress.total_bytes as f32).clamp(0.0, 1.0)
        } else if job.progress.total_items > 0 {
            (job.progress.done_items as f32 / job.progress.total_items as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let summary = match &job.report {
            Some(report) if !report.failed.is_empty() => format!("{} failed", report.failed.len()),
            Some(report) if report.cancelled => "Cancelled".into(),
            Some(report) => format!(
                "{} · {}",
                report.summary(),
                tally_core::entry::format_size(report.bytes)
            ),
            None if running => format!(
                "{}% · {}",
                (progress * 100.0).round() as i32,
                tally_core::entry::format_size(job.progress.done_bytes)
            ),
            None => tally_core::entry::format_size(job.progress.done_bytes),
        };
        let id = job.id;
        let mut item = col()
            .w_full()
            .gap(4.0)
            .child(
                row()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .child(
                        text(job.label.clone())
                            .font(k.ty.text_small)
                            .color(k.c.text_base),
                    )
                    .child(text(summary).font(k.ty.text_xsmall).color(k.c.text_muted)),
            )
            .child(
                el().w_full().h(4.0).radius(2.0).fill(k.c.layer_03).child(
                    el().w((width - 20.0) * progress)
                        .h(4.0)
                        .radius(2.0)
                        .fill(k.c.text_accent),
                ),
            );
        if running && job.report.is_none() {
            let current = job
                .progress
                .current
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            if !current.is_empty() {
                item = item.child(
                    text(current)
                        .font(k.ty.text_xsmall)
                        .color(k.c.text_faint)
                        .truncate_middle(),
                );
            }
        }
        let controls = row()
            .gap(4.0)
            .justify_end()
            .child(
                Button::new(if paused { "Resume" } else { "Pause" })
                    .variant(ButtonVariant::Ghost)
                    .on_press(move |s: &mut Ui| {
                        if let Some(job) = s.jobs.iter_mut().find(|j| j.id == id) {
                            job.paused = !job.paused;
                            s.services.pause_operation(id, job.paused);
                        }
                    })
                    .build(k),
            )
            .child(
                Button::new("Cancel")
                    .variant(ButtonVariant::Ghost)
                    .on_press(move |s: &mut Ui| s.services.cancel_operation(id))
                    .build(k),
            );
        if running {
            item = item.child(controls);
        }
        job_list = job_list.child(item);
    }
    card = card.child(job_list);
    k.elevate(card, &k.elevation.floating)
}

fn toasts(s: &Ui, k: &Kit, layer: &mut Vec<El>) {
    if s.toasts.is_empty() {
        return;
    }
    let mut card = col().w(340.0).gap(6.0).items_end();
    for toast in &s.toasts {
        let mut item = col()
            .w_full()
            .padding(10.0)
            .gap(2.0)
            .radius(k.radius.md)
            .fill(k.c.layer_01)
            .border(1.0, k.c.border_muted)
            .shadow(8.0, 24.0, k.c.scrim.alpha(0.3))
            .child(
                text(toast.title.clone())
                    .font(k.ty.text_small_medium)
                    .color(k.c.text_base),
            );
        if let Some(detail) = &toast.detail {
            item = item.child(
                text(detail.clone())
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_muted)
                    .max_lines(3),
            );
        }
        card = card.child(item);
    }
    layer.push(card.absolute(
        (s.window_size[0] - 360.0).max(8.0),
        (s.window_size[1] - 32.0 - 60.0 * s.toasts.len() as f32).max(40.0),
    ));
}
