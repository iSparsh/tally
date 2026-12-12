use crate::lucide;
use rune::{Cx, El, ScrollSpec, TextEdit, col, el, row, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit, Placement, Popover,
    PopupItem, PopupList, TextInput,
};

use tally_core::config::TypingMode;
use tally_core::location::Location;

use crate::actions;

pub const TOOLBAR_HEIGHT: f32 = 40.0;
const DIVIDER_HEIGHT: f32 = 16.0;
const CRUMB_CHEVRON: f32 = 12.0;
const STATUS_HEIGHT: f32 = 24.0;
const STATUS_PAD_X: f32 = 12.0;
const PROGRESS_LINE: f32 = 2.0;
const PROGRESS_GLOW: f32 = 8.0;
const PROGRESS_GLOW_ALPHA: f32 = 0.9;
const PROGRESS_FADE: f32 = 48.0;
const PROGRESS_SEGMENT: f32 = 0.28;
const PROGRESS_PERIOD: f64 = 1.6;
const SCOPE_ICON_SIZE: f32 = 14.0;
const VIEW_SWITCH_MIN_WIDTH: f32 = 520.0;
const OPERATIONS_WIDTH: f32 = 360.0;
const OPERATIONS_LIST_MAX: f32 = 260.0;
const OPERATIONS_GAP: f32 = 8.0;
const OPERATIONS_PADDING: f32 = 10.0;
const VIEW_SEGMENT: [f32; 2] = [28.0, 24.0];
const FREE_SPACE_TTL: std::time::Duration = std::time::Duration::from_secs(5);
use crate::state::{FocusArea, Ui};

fn view_switch(s: &Ui, k: &Kit) -> El {
    use tally_core::config::ViewMode;
    const VIEWS: [(ViewMode, &str, &str); 3] = [
        (ViewMode::Grid, "Grid", "Ctrl+1"),
        (ViewMode::List, "List", "Ctrl+2"),
        (ViewMode::Miller, "Columns", "Ctrl+3"),
    ];
    let items: Vec<(&str, &'static rune::Icon)> = VIEWS
        .iter()
        .map(|(view, label, _)| (*label, crate::menus::view_icon(*view)))
        .collect();
    let selected = VIEWS.iter().position(|(view, _, _)| *view == s.pane().view);
    let mut control = rune_kit::SegmentedControl::icons_only(&items, selected)
        .label("View")
        .segment_size(VIEW_SEGMENT[0], VIEW_SEGMENT[1])
        .on_pick(|s: &mut Ui, i, _| actions::set_view(s, VIEWS[i].0));
    for (i, (_, label, shortcut)) in VIEWS.iter().enumerate() {
        control = control.help(i, *label).shortcut(i, *shortcut);
    }
    control.build(k)
}

pub fn view(s: &Ui, cx: &mut Cx<Ui>, layer: &mut Vec<El>) -> El {
    let k = crate::view::kit_for(s, cx);
    let config = s.services.config();
    let pane = s.pane();
    let mut bar = row()
        .key("toolbar")
        .w_full()
        .h(TOOLBAR_HEIGHT)
        .px(8.0)
        .gap(4.0)
        .items_center()
        .fill(k.c.bg_deep);

    let mut display_shown = false;
    let mut order = config.appearance.toolbar_order.clone();
    if pane.location.is_trash() && !order.contains(&tally_core::config::ToolbarItem::EmptyTrash) {
        let at = order
            .iter()
            .position(|item| matches!(item, tally_core::config::ToolbarItem::Sort))
            .unwrap_or(order.len());
        order.insert(at, tally_core::config::ToolbarItem::EmptyTrash);
    }
    if !order.contains(&tally_core::config::ToolbarItem::Preview) {
        order.push(tally_core::config::ToolbarItem::Preview);
    }
    for item in &order {
        bar = match item {
            tally_core::config::ToolbarItem::Sidebar => {
                if config.appearance.show_sidebar_button {
                    bar.child(
                        IconButton::new(&lucide::PANEL_LEFT)
                            .variant(IconButtonVariant::GhostMuted)
                            .help("Toggle sidebar")
                            .shortcut("F9")
                            .pressed(s.sidebar_open)
                            .on_press(|s: &mut Ui| actions::toggle_sidebar(s))
                            .build(k),
                    )
                } else {
                    bar
                }
            }
            tally_core::config::ToolbarItem::Back => bar.child(
                IconButton::new(&lucide::ARROW_LEFT)
                    .variant(IconButtonVariant::GhostMuted)
                    .help("Back")
                    .shortcut("Alt+Left")
                    .disabled(pane.history_index == 0)
                    .on_press(|s: &mut Ui| s.go_back())
                    .build(k),
            ),
            tally_core::config::ToolbarItem::Forward => bar.child(
                IconButton::new(&lucide::ARROW_RIGHT)
                    .variant(IconButtonVariant::GhostMuted)
                    .help("Forward")
                    .shortcut("Alt+Right")
                    .disabled(pane.history_index + 1 >= pane.history.len())
                    .on_press(|s: &mut Ui| s.go_forward())
                    .build(k),
            ),
            tally_core::config::ToolbarItem::Parent => {
                if config.appearance.show_parent_button {
                    bar.child(
                        IconButton::new(&lucide::ARROW_UP)
                            .variant(IconButtonVariant::GhostMuted)
                            .help("Parent folder")
                            .shortcut("Alt+Up")
                            .on_press(|s: &mut Ui| s.go_up())
                            .build(k),
                    )
                } else {
                    bar
                }
            }
            tally_core::config::ToolbarItem::Location => bar.child(
                row()
                    .key("location-slot")
                    .grow(1.0)
                    .min_w(0.0)
                    .items_center()
                    .child(location_bar(s, k)),
            ),
            tally_core::config::ToolbarItem::Search => {
                if s.search_open {
                    bar.child(search_field(s, k))
                } else {
                    bar.child(
                        IconButton::new(&lucide::SEARCH)
                            .variant(IconButtonVariant::GhostMuted)
                            .help("Search files")
                            .shortcut("Ctrl+F")
                            .on_press(|s: &mut Ui| {
                                s.search_open = true;
                                s.focus = FocusArea::Search;
                                s.search_edit.focused = true;
                            })
                            .build(k),
                    )
                }
            }
            tally_core::config::ToolbarItem::NewFolder => {
                if config.appearance.show_new_folder_button {
                    bar.child(
                        IconButton::new(&lucide::FOLDER_PLUS)
                            .variant(IconButtonVariant::GhostMuted)
                            .help("New folder")
                            .shortcut("Ctrl+Shift+N")
                            .on_press(|s: &mut Ui| actions::new_folder(s))
                            .build(k),
                    )
                } else {
                    bar
                }
            }
            tally_core::config::ToolbarItem::EmptyTrash => {
                if pane.location.is_trash() {
                    bar.child(
                        IconButton::new(&lucide::TRASH_2)
                            .variant(IconButtonVariant::GhostMuted)
                            .help("Empty Trash")
                            .disabled(pane.entries.is_empty())
                            .on_press(|s: &mut Ui| actions::empty_trash(s))
                            .build(k),
                    )
                } else {
                    bar
                }
            }
            tally_core::config::ToolbarItem::Sort | tally_core::config::ToolbarItem::View => {
                if display_shown {
                    bar
                } else {
                    display_shown = true;
                    let switch = config.appearance.show_view_switch
                        && s.window_size[0] >= VIEW_SWITCH_MIN_WIDTH;
                    let bar = if switch {
                        bar.child(view_switch(s, k))
                    } else {
                        bar
                    };
                    if config.appearance.show_sort_button || config.appearance.show_view_switch {
                        bar.child(crate::menus::display_trigger(s, k, layer, switch))
                    } else {
                        bar
                    }
                }
            }
            tally_core::config::ToolbarItem::Operations => {
                let visible = match config.appearance.operations_button {
                    tally_core::config::OperationsButton::Always => true,
                    tally_core::config::OperationsButton::Busy => {
                        s.operations_open || s.jobs.iter().any(|j| j.running)
                    }
                    tally_core::config::OperationsButton::Never => false,
                };
                if visible {
                    bar.child(operations_trigger(s, k))
                } else {
                    bar
                }
            }
            tally_core::config::ToolbarItem::Menu => {
                bar.child(crate::menus::main_trigger(s, k, layer))
            }
            tally_core::config::ToolbarItem::Preview => {
                if s.chooser.is_none() || crate::view::preview_fits(s) {
                    bar.child(
                        IconButton::new(&lucide::PANEL_RIGHT)
                            .variant(IconButtonVariant::GhostMuted)
                            .help("Toggle preview")
                            .shortcut("F8")
                            .pressed(s.preview_open)
                            .on_press(|s: &mut Ui| actions::toggle_preview(s))
                            .build(k),
                    )
                } else {
                    bar
                }
            }
        };
    }
    if s.location_edit.is_some() && !s.location_suggestions.is_empty() {
        let items: Vec<PopupItem> = s
            .location_suggestions
            .iter()
            .map(|path| PopupItem::new(path.clone(), path.clone()))
            .collect();
        PopupList::<Ui>::new("location-complete", "location-edit")
            .open(true)
            .width(420.0)
            .max_height(260.0)
            .items(items)
            .on_choose(|s: &mut Ui, id, _| {
                if let Some(edit) = &mut s.location_edit {
                    edit.text = id.trim_end_matches('/').to_string();
                    edit.text.push('/');
                    edit.anchor = edit.text.len();
                    edit.focus = edit.text.len();
                }
            })
            .build(k, layer);
    }
    operations_overlay(s, k, layer);
    if config.appearance.show_window_close && !crate::view::tab_bar_shown(s) {
        bar = bar
            .child(el().w(1.0).h(DIVIDER_HEIGHT).mx(4.0).fill(k.c.border_muted))
            .child(crate::view::window_close(k).key("toolbar-close"));
    }
    bar
}

fn operations_trigger(s: &Ui, k: &Kit) -> El {
    let busy = s.jobs.iter().any(|job| job.running);
    let button = IconButton::new(&lucide::LIST_CHECKS)
        .variant(if busy {
            IconButtonVariant::Neutral
        } else {
            IconButtonVariant::GhostMuted
        })
        .help(if busy {
            "File operations running"
        } else {
            "File operations"
        })
        .pressed(s.operations_open)
        .on_press(|s: &mut Ui| s.operations_open = !s.operations_open)
        .build(k);
    Popover::new("operations")
        .trigger(button)
        .open(s.operations_open)
        .build_trigger(k)
}

fn operations_overlay(s: &Ui, k: &Kit, layer: &mut Vec<El>) {
    if !s.operations_open {
        return;
    }
    let mut body = col().w_full().gap(OPERATIONS_GAP);
    if s.jobs.is_empty() {
        body = body.child(
            text("No file operations yet")
                .font(k.ty.text_small)
                .color(k.c.text_muted),
        );
    }
    let mut job_list = col()
        .w_full()
        .gap(10.0)
        .max_h(OPERATIONS_LIST_MAX)
        .shrink()
        .min_h(0.0)
        .scroll(ScrollSpec {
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
                    el().w((OPERATIONS_WIDTH - OPERATIONS_PADDING * 2.0) * progress)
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
    body = body.child(job_list);
    Popover::new("operations")
        .open(true)
        .title("File Operations")
        .placement(Placement::BottomEnd)
        .width(OPERATIONS_WIDTH)
        .padding(OPERATIONS_PADDING)
        .on_close(|s: &mut Ui| s.operations_open = false)
        .child(body)
        .build_overlay(k, layer);
}

fn location_bar(s: &Ui, k: &Kit) -> El {
    let config = s.services.config();
    if let Some(edit) = s.location_edit.as_ref() {
        let field = TextInput::new(edit)
            .label("Location")
            .placeholder("Type a path or location")
            .leading_icon(&lucide::FOLDER)
            .on_edit(|s: &mut Ui| s.location_edit.as_mut().unwrap())
            .on_submit(|s: &mut Ui, _| commit_location(s))
            .on_key(|s: &mut Ui, ev, _| match &ev.key {
                rune::Key::Escape => {
                    s.location_edit = None;
                    s.focus = FocusArea::View;
                    true
                }
                rune::Key::Tab | rune::Key::Right => {
                    if let Some(suggestion) = s.location_suggestion.clone() {
                        if let Some(edit) = &mut s.location_edit {
                            edit.text = suggestion;
                            edit.anchor = edit.text.len();
                            edit.focus = edit.text.len();
                        }
                        true
                    } else {
                        false
                    }
                }
                _ => false,
            })
            .build(k);
        return el()
            .key("location-edit")
            .grow(1.0)
            .min_w(200.0)
            .child(field);
    }
    if config.general.always_show_full_path {
        let path = s.pane().location.display_path();
        return crate::depth::sunken(
            k,
            el().key("location-full")
                .grow(1.0)
                .min_w(160.0)
                .h(30.0)
                .px(10.0)
                .center_y()
                .radius(k.radius.md)
                .fill(k.c.layer_01)
                .hover(k.c.hover)
                .cursor(rune::Cursor::Text)
                .on_press(|s: &mut Ui| start_edit_location(s))
                .child(
                    text(path)
                        .font(k.ty.ui_compact)
                        .color(k.c.text_base)
                        .truncate_middle(),
                ),
        );
    }
    let mut crumbs = s.pane().location.breadcrumbs();
    if let Some((label, Location::Remote { uri, label: title })) = crumbs.first_mut()
        && let Some(drive) = s.drives.iter().find(|drive| {
            drive
                .root_uri()
                .is_some_and(|root| tally_core::mounts::same_root(root, uri))
        })
    {
        label.clone_from(&drive.name);
        title.clone_from(&drive.name);
    }
    if crumbs.len() > 3 && s.window_size[0] < 1120.0 {
        let root = crumbs.first().cloned();
        let tail = crumbs.split_off(crumbs.len() - 2);
        crumbs = Vec::new();
        if let Some((_, location)) = root {
            crumbs.push(("…".to_string(), location));
        }
        crumbs.extend(tail);
    }
    let last_crumb = crumbs.len().saturating_sub(1);
    let mut bar = row()
        .key("breadcrumbs")
        .grow(1.0)
        .min_w(160.0)
        .h(30.0)
        .px(4.0)
        .items_center()
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .on_double_press(|s: &mut Ui| start_edit_location(s))
        .on_press(move |s: &mut Ui| {
            if s.services.config().general.single_click_location_edit {
                start_edit_location(s);
            }
        });
    for (i, (label, location)) in crumbs.into_iter().enumerate() {
        if i > 0 {
            bar = bar.child(
                crate::browser::theme_glyph(
                    s,
                    &crate::browser::CHEVRON_NAMES,
                    &lucide::CHEVRON_RIGHT,
                    CRUMB_CHEVRON,
                    k.c.icon_muted,
                )
                .key(format!("crumb-sep-{i}")),
            );
        }
        let last = i == last_crumb;
        let mut crumb = el()
            .key(format!("crumb-{i}"))
            .h(24.0)
            .px(7.0)
            .center()
            .radius(k.radius.sm)
            .hover(k.c.hover)
            .cursor(rune::Cursor::Pointer)
            .on_press(move |s: &mut Ui| s.navigate(location.clone()))
            .child(
                text(label)
                    .font(k.ty.ui_compact)
                    .color(k.c.text_base)
                    .truncate_middle()
                    .max_w(220.0),
            );
        if last {
            crumb = crate::depth::raised(k, crumb.fill(k.c.pressed));
        }
        bar = bar.child(crumb);
    }
    crate::depth::sunken(k, bar)
}

fn search_field(s: &Ui, k: &Kit) -> El {
    let placeholder = match s.search_scope {
        TypingMode::Search => "Search files…",
        TypingMode::Filter => "Filter files…",
        TypingMode::TypeAhead => "Select names…",
    };
    let recursive = s.search_scope == TypingMode::Search;
    let accent = k.c.icon_accent;
    TextInput::new(&s.search_edit)
        .label(match s.search_scope {
            TypingMode::Search => "Search files",
            TypingMode::Filter => "Filter files",
            TypingMode::TypeAhead => "Select names",
        })
        .placeholder(placeholder)
        .leading_icon(&lucide::SEARCH)
        .clear_button()
        .trailing(
            IconButton::from_el_with(move |ink| {
                rune::icon(&lucide::FOLDER_TREE, SCOPE_ICON_SIZE).color(if recursive {
                    accent
                } else {
                    ink
                })
            })
            .variant(IconButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .pressed(recursive)
            .help(if recursive {
                "Searching subfolders"
            } else {
                "Include subfolders"
            })
            .on_press(|s: &mut Ui| {
                let next = if s.search_scope == TypingMode::Search {
                    TypingMode::Filter
                } else {
                    TypingMode::Search
                };
                actions::set_search_scope(s, next);
                s.search_edit.focused = true;
            })
            .build(k),
        )
        .on_edit(|s: &mut Ui| &mut s.search_edit)
        .on_change(|s: &mut Ui, _| actions::run_search(s))
        .on_submit(|s: &mut Ui, _| {
            s.focus = FocusArea::View;
            s.search_edit.focused = false;
        })
        .on_key(|s: &mut Ui, ev, _| {
            if matches!(&ev.key, rune::Key::Escape) {
                actions::clear_search(s);
                s.focus = FocusArea::View;
                true
            } else {
                false
            }
        })
        .build(k)
        .w(280.0)
        .min_w(200.0)
        .key("search-field")
}

fn start_edit_location(s: &mut Ui) {
    let mut edit = TextEdit::new(s.pane().location.display_path());
    let n = edit.text.len();
    edit.anchor = 0;
    edit.focus = n;
    edit.focused = true;
    s.location_edit = Some(edit);
    s.focus = FocusArea::Location;
}

fn commit_location(s: &mut Ui) {
    let Some(edit) = s.location_edit.take() else {
        return;
    };
    let input = edit.text.trim().to_string();
    if input.is_empty() {
        return;
    }
    let location = Location::from_input(&input, s.pane().location.native_path());
    if let Location::Local(path) = &location
        && path.is_file()
    {
        actions::go_to_entry(s, path);
        s.focus = FocusArea::View;
        return;
    }
    s.navigate(location);
    s.focus = FocusArea::View;
}

pub fn status_wanted(s: &Ui, pane: &crate::state::Pane, active: bool) -> bool {
    s.services.config().appearance.always_show_status_bar
        || (active && s.status_note.is_some())
        || pane.loading
        || pane.error.is_some()
}

fn search_progress(k: &Kit) -> El {
    let core = k.c.text_accent;
    let glow = k.c.bg_accent.alpha(PROGRESS_GLOW_ALPHA);
    let travel = 1.0 / PROGRESS_SEGMENT;
    el().key("search-progress")
        .absolute(0.0, -PROGRESS_GLOW - PROGRESS_LINE / 2.0)
        .w_full()
        .h(PROGRESS_LINE + PROGRESS_GLOW * 2.0)
        .clip_fade(PROGRESS_FADE, 0.0, PROGRESS_FADE, 0.0)
        .time_scale(1.0 / crate::view::ANIMATION_SPEED)
        .a11y_hidden()
        .child(
            el().absolute(0.0, PROGRESS_GLOW)
                .w_frac(PROGRESS_SEGMENT)
                .h(PROGRESS_LINE)
                .radius(PROGRESS_LINE / 2.0)
                .fill(core)
                .shadow(0.0, PROGRESS_GLOW, glow)
                .looping(rune::LoopSpec::slide(
                    PROGRESS_PERIOD,
                    [-1.0, 0.0],
                    [travel, 0.0],
                )),
        )
}

pub fn status_bar(s: &Ui, k: &Kit, pane: &crate::state::Pane, active: bool) -> El {
    let selected = pane.selected_entries().len();
    let total = pane.visible_entries().count();
    let selected_size: u64 = pane
        .selected_entries()
        .iter()
        .map(|e| {
            if e.is_dir_like() {
                e.folder_size.unwrap_or(0)
            } else {
                e.size
            }
        })
        .sum();
    let matching = pane.search.is_some() || pane.filter.as_ref().is_some_and(|f| !f.is_empty());
    let noun = match (matching, total == 1) {
        (true, true) => "match",
        (true, false) => "matches",
        (false, true) => "item",
        (false, false) => "items",
    };
    let mut status = format!("{total} {noun}");
    if selected > 0 {
        status.push_str(&format!(" · {selected} selected"));
        if selected_size > 0 {
            status.push_str(&format!(
                " · {}",
                tally_core::entry::format_size(selected_size)
            ));
        }
    }
    if let Some((count, cut)) = crate::clipboard::summary() {
        status.push_str(&format!(
            " · {count} {}",
            if cut { "cut" } else { "copied" }
        ));
    }
    if pane.loading {
        status.push_str(" · Reading…");
    }
    if let Some(search) = &pane.search {
        if search.loading {
            status.push_str(&format!(" · Searching… {}", search.scanned));
        } else if !search.done {
            status.push_str(" · Search");
        }
    }
    if let Some(error) = &pane.error {
        status.push_str(&format!(" · {error}"));
    }
    let free = pane.location.native_path().and_then(free_space);
    let trailing = free
        .map(|f| format!("{} free", tally_core::entry::format_size(f)))
        .unwrap_or_default();
    row()
        .key("status")
        .w_full()
        .h(STATUS_HEIGHT)
        .px(STATUS_PAD_X)
        .items_center()
        .justify_between()
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_muted)
        .children(
            pane.search
                .as_ref()
                .filter(|search| search.loading)
                .map(|_| search_progress(k)),
        )
        .child(match s.status_note.as_ref().filter(|_| active) {
            Some(note) => status_note(k, note),
            None => text(status).font(k.ty.text_xsmall).color(k.c.text_muted),
        })
        .child(text(trailing).font(k.ty.text_xsmall).color(k.c.text_muted))
}

fn free_space(path: &std::path::Path) -> Option<u64> {
    use std::cell::RefCell;
    use std::time::Instant;
    thread_local! {
        static CACHE: RefCell<Option<(std::path::PathBuf, Instant, Option<u64>)>> =
            const { RefCell::new(None) };
    }
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some((cached, at, free)) = cache.as_ref()
            && cached == path
            && at.elapsed() < FREE_SPACE_TTL
        {
            return *free;
        }
        let free = tally_core::mounts::capacity(path).1;
        *cache = Some((path.to_path_buf(), Instant::now(), free));
        free
    })
}

fn status_note(k: &Kit, note: &crate::state::StatusNote) -> El {
    let reveal = note.reveal.clone();
    row()
        .key("status-note")
        .h(20.0)
        .px(4.0)
        .gap(4.0)
        .items_center()
        .radius(k.radius.sm)
        .hover(k.c.hover)
        .cursor(rune::Cursor::Pointer)
        .help("Show in Trash")
        .on_press(move |s: &mut Ui| {
            s.status_note = None;
            s.navigate(tally_core::location::Location::Trash);
            s.pending_select = reveal.clone();
        })
        .child(rune::icon(&lucide::TRASH_2, 12.0).color(k.c.text_base))
        .child(
            text(note.text.clone())
                .font(k.ty.text_xsmall)
                .color(k.c.text_base),
        )
}
