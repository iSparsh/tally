use crate::lucide;
use rune::{Cx, El, TextEdit, el, row, text};
use rune_kit::{ControlSize, IconButton, IconButtonVariant, Kit, PopupItem, PopupList, TextInput};

use tally_core::config::{ToolbarItem, TypingMode};
use tally_core::location::Location;

use crate::actions;
use crate::keys::vim::Hint;

pub const TOOLBAR_HEIGHT: f32 = 40.0;
const DIVIDER_HEIGHT: f32 = 16.0;
const BREADCRUMBS_MIN: f32 = 160.0;
const CRUMB_CHEVRON: f32 = 12.0;
const STATUS_HEIGHT: f32 = 24.0;
const STATUS_PAD_X: f32 = 12.0;
const HINT_GAP: f32 = 4.0;
const PROGRESS_LINE: f32 = 2.0;
const PROGRESS_GLOW: f32 = 8.0;
const PROGRESS_GLOW_ALPHA: f32 = 0.9;
const PROGRESS_FADE: f32 = 48.0;
const PROGRESS_SEGMENT: f32 = 0.28;
const PROGRESS_PERIOD: f64 = 1.6;
const SCOPE_ICON_SIZE: f32 = 14.0;
const VIEW_SEGMENT: [f32; 2] = [28.0, 24.0];
use crate::state::{DropSite, FocusArea, Ui, stray};

fn view_switch(s: &Ui, k: &Kit) -> El {
    use tally_core::config::ViewMode;
    const VIEWS: [(ViewMode, &str, &str); 3] = [
        (ViewMode::Grid, "Grid", "Ctrl+1"),
        (ViewMode::List, "List", "Ctrl+2"),
        (ViewMode::Miller, "Columns", "Ctrl+3"),
    ];
    let items: Vec<(&str, &'static rune::Icon)> = VIEWS
        .iter()
        .map(|(view, label, _)| (*label, crate::icons::view(*view)))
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

    let compact = s.window_size[0] < crate::view::COMPACT_WIDTH;
    let mut display_shown = compact && s.location_edit.is_some();
    let mut order = config.appearance.toolbar_order.clone();
    if !order.contains(&ToolbarItem::Preview) {
        order.push(ToolbarItem::Preview);
    }
    for item in &order {
        bar = match item {
            ToolbarItem::Sidebar => {
                if config.appearance.show_sidebar_button {
                    bar.child(
                        IconButton::new(&lucide::PANEL_LEFT)
                            .variant(IconButtonVariant::GhostMuted)
                            .help("Show Sidebar")
                            .shortcut("F9")
                            .pressed(s.sidebar_open)
                            .on_press(|s: &mut Ui| actions::toggle_sidebar(s))
                            .build(k)
                            .press_scale(crate::view::PRESS_SCALE),
                    )
                } else {
                    bar
                }
            }
            ToolbarItem::Back => bar.child(
                IconButton::new(&lucide::ARROW_LEFT)
                    .variant(IconButtonVariant::GhostMuted)
                    .help("Back")
                    .shortcut("Alt+Left")
                    .disabled(pane.history_index == 0)
                    .on_press(|s: &mut Ui| s.go_back())
                    .build(k)
                    .press_scale(crate::view::PRESS_SCALE),
            ),
            ToolbarItem::Forward => bar.child(
                IconButton::new(&lucide::ARROW_RIGHT)
                    .variant(IconButtonVariant::GhostMuted)
                    .help("Forward")
                    .shortcut("Alt+Right")
                    .disabled(pane.history_index + 1 >= pane.history.len())
                    .on_press(|s: &mut Ui| s.go_forward())
                    .build(k)
                    .press_scale(crate::view::PRESS_SCALE),
            ),
            ToolbarItem::Parent => {
                if config.appearance.show_parent_button && !compact {
                    bar.child(
                        IconButton::new(&lucide::ARROW_UP)
                            .variant(IconButtonVariant::GhostMuted)
                            .help("Parent Folder")
                            .shortcut("Alt+Up")
                            .on_press(|s: &mut Ui| s.go_up())
                            .build(k)
                            .press_scale(crate::view::PRESS_SCALE),
                    )
                } else {
                    bar
                }
            }
            ToolbarItem::Location => {
                let shown = !(compact && s.search_open);
                bar.children(shown.then(|| {
                    row()
                        .key("location-slot")
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .items_center()
                        .child(location_bar(s, k))
                }))
                .children(
                    crate::operations_ui::active(s).then(|| crate::operations_ui::trigger(s, k)),
                )
            }
            ToolbarItem::Search => {
                if pane.location.is_network() {
                    bar
                } else if s.search_open {
                    bar.child(search_field(s, k))
                } else if compact && s.location_edit.is_some() {
                    bar
                } else {
                    bar.child(
                        IconButton::new(&lucide::SEARCH)
                            .variant(IconButtonVariant::GhostMuted)
                            .help("Search Files")
                            .shortcut("Ctrl+F")
                            .disabled(pane.location.is_network())
                            .on_press(|s: &mut Ui| {
                                s.search_open = true;
                                s.focus = FocusArea::Search;
                                s.search_edit.focused = true;
                            })
                            .build(k)
                            .press_scale(crate::view::PRESS_SCALE),
                    )
                }
            }
            ToolbarItem::NewFolder => {
                if config.appearance.show_new_folder_button
                    && !compact
                    && !pane.location.is_network()
                {
                    bar.child(
                        IconButton::new(&lucide::FOLDER_PLUS)
                            .variant(IconButtonVariant::GhostMuted)
                            .help("New Folder")
                            .shortcut("Ctrl+Shift+N")
                            .disabled(!actions::command_allowed(s, "new-folder"))
                            .on_press(|s: &mut Ui| actions::new_folder(s))
                            .build(k)
                            .press_scale(crate::view::PRESS_SCALE),
                    )
                } else {
                    bar
                }
            }
            ToolbarItem::EmptyTrash => {
                if pane.location.is_trash() {
                    bar.child(
                        IconButton::new(&lucide::TRASH_2)
                            .variant(IconButtonVariant::GhostMuted)
                            .help("Empty Trash")
                            .disabled(pane.entries.is_empty())
                            .on_press(|s: &mut Ui| actions::empty_trash(s))
                            .build(k)
                            .press_scale(crate::view::PRESS_SCALE),
                    )
                } else {
                    bar
                }
            }
            ToolbarItem::Sort | ToolbarItem::View => {
                if display_shown || pane.location.is_network() {
                    bar
                } else {
                    display_shown = true;
                    let switch = config.appearance.show_view_switch && !compact;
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
            ToolbarItem::Menu => bar.child(crate::menus::main_trigger(s, k, layer)),
            ToolbarItem::Preview => {
                if !pane.location.is_network()
                    && (s.chooser.is_none() || crate::view::preview_fits(s))
                {
                    bar.child(
                        IconButton::new(&lucide::PANEL_RIGHT)
                            .variant(IconButtonVariant::GhostMuted)
                            .help("Show Preview")
                            .shortcut("F8")
                            .pressed(s.preview_open)
                            .on_press(|s: &mut Ui| actions::toggle_preview(s))
                            .build(k)
                            .press_scale(crate::view::PRESS_SCALE),
                    )
                } else {
                    bar
                }
            }
        };
    }
    if s.dialog.is_none() && s.location_edit.is_some() && !s.location_suggestions.is_empty() {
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
            .active(s.location_highlight)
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
    if config.appearance.show_window_close && !crate::view::tab_bar_shown(s) {
        bar = bar
            .child(el().w(1.0).h(DIVIDER_HEIGHT).mx(4.0).fill(k.c.border_muted))
            .child(crate::view::window_close(k).key("toolbar-close"));
    }
    bar
}

fn location_bar(s: &Ui, k: &Kit) -> El {
    let config = s.services.config();
    if let Some(edit) = s.location_edit.as_ref() {
        let field = TextInput::new(edit)
            .label("Location")
            .placeholder("Type a path or location")
            .leading_icon(&lucide::FOLDER)
            .on_edit(|s: &mut Ui| match s.location_edit.as_mut() {
                Some(edit) => edit,
                None => stray(&mut s.stray),
            })
            .on_submit(|s: &mut Ui, tx| {
                if let Some(chosen) = highlighted_location(s)
                    && let Some(edit) = &mut s.location_edit
                {
                    edit.text = chosen;
                }
                commit_location(s, tx)
            })
            .on_key(|s: &mut Ui, ev, tx| match &ev.key {
                rune::Key::Down | rune::Key::Up if !s.location_suggestions.is_empty() => {
                    let count = s.location_suggestions.len();
                    let down = matches!(ev.key, rune::Key::Down);
                    s.location_highlight = Some(match s.location_highlight {
                        Some(at) if down => (at + 1) % count,
                        Some(at) => (at + count - 1) % count,
                        None if down => 0,
                        None => count - 1,
                    });
                    true
                }
                rune::Key::Escape => {
                    s.location_edit = None;
                    s.focus = FocusArea::View;
                    crate::keys::back_to_pane(s, tx);
                    true
                }
                rune::Key::Tab | rune::Key::Right => {
                    let tab = matches!(ev.key, rune::Key::Tab);
                    let highlighted = highlighted_location(s);
                    let Some(edit) = &mut s.location_edit else {
                        return false;
                    };
                    let at_end = edit.anchor == edit.focus && edit.focus == edit.text.len();
                    if (tab || at_end)
                        && let Some(suggestion) =
                            highlighted.or_else(|| s.location_suggestion.take())
                    {
                        edit.text = suggestion;
                        edit.anchor = edit.text.len();
                        edit.focus = edit.text.len();
                        return true;
                    }
                    tab
                }
                _ => false,
            })
            .build(k)
            .key("location-field")
            .focus_return(crate::state::pane_focus_key(s.pane().id));
        return el()
            .key("location-edit")
            .grow(1.0)
            .shrink()
            .min_w(0.0)
            .child(field.w_full().min_w(0.0));
    }
    if config.general.always_show_full_path {
        let path = s.pane().location.display_path();
        return crate::depth::sunken(
            k,
            el().key("location-full")
                .grow(1.0)
                .min_w(0.0)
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
    let compact = s.window_size[0] < crate::view::COMPACT_WIDTH;
    if compact && crumbs.len() > 1 {
        crumbs.drain(..crumbs.len() - 2);
        crumbs[0].0 = "…".into();
    } else if crumbs.len() > 3 && s.window_size[0] < 1120.0 {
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
        .min_w(if compact { 0.0 } else { BREADCRUMBS_MIN })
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
        let folder = location.transfer_destination();
        let mut crumb = el()
            .key(format!("crumb-{i}"))
            .shrink()
            .min_w(0.0)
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
        if let Some(folder) = folder {
            crumb = crate::sidebar::folder_drop(k, s, crumb, folder, DropSite::PathBar);
        }
        bar = bar.child(crumb);
    }
    crate::depth::sunken(k, bar)
}

fn search_field(s: &Ui, k: &Kit) -> El {
    let reach = s.search_reach();
    let placeholder = match reach {
        TypingMode::Search => "Search files…",
        TypingMode::Filter => "Filter files…",
        TypingMode::TypeAhead => "Select names…",
    };
    let recursive = reach == TypingMode::Search;
    let accent = k.c.icon_accent;
    let field = TextInput::new(&s.search_edit)
        .label(match reach {
            TypingMode::Search => "Search files",
            TypingMode::Filter => "Filter files",
            TypingMode::TypeAhead => "Select names",
        })
        .placeholder(placeholder)
        .leading_icon(&lucide::SEARCH)
        .clear_button()
        .on_action(|s: &mut Ui, tx: &mut rune::Tx| {
            if s.search_edit.text.is_empty() {
                actions::clear_search(s);
                s.focus = FocusArea::View;
                crate::keys::back_to_pane(s, tx);
            } else {
                s.search_edit.replace_text("");
                s.search_edit.focused = true;
                actions::run_search(s);
                tx.focus("search-field", false);
            }
        })
        .on_edit(|s: &mut Ui| &mut s.search_edit)
        .on_change(|s: &mut Ui, _| actions::run_search(s))
        .on_submit(|s: &mut Ui, tx| {
            s.focus = FocusArea::View;
            s.search_edit.focused = false;
            crate::keys::back_to_pane(s, tx);
        })
        .on_key(|s: &mut Ui, ev, tx| {
            if matches!(&ev.key, rune::Key::Escape) {
                actions::clear_search(s);
                s.focus = FocusArea::View;
                crate::keys::back_to_pane(s, tx);
                true
            } else {
                false
            }
        });
    let field = if s.pane().location.native_path().is_some() {
        field.trailing(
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
    } else {
        field
    };
    let field = field.build(k).key("search-field");
    if s.window_size[0] < crate::view::COMPACT_WIDTH {
        field.grow(1.0).min_w(0.0)
    } else {
        field.w(280.0).min_w(200.0)
    }
}

fn highlighted_location(s: &Ui) -> Option<String> {
    s.location_suggestions.get(s.location_highlight?).cloned()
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

fn commit_location(s: &mut Ui, tx: &mut rune::Tx) {
    let Some(edit) = s.location_edit.take() else {
        return;
    };
    let input = edit.text.trim().to_string();
    if input.is_empty() {
        crate::keys::back_to_pane(s, tx);
        return;
    }
    let location = Location::from_input(&input, s.pane().location.native_path());
    s.navigate(location);
    s.focus = FocusArea::View;
    crate::keys::back_to_pane(s, tx);
}

pub fn status_wanted(s: &Ui, pane: &crate::state::Pane, active: bool) -> bool {
    if pane.location.is_network() {
        return (active && s.status_note.is_some()) || pane.error.is_some();
    }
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
    let totals = pane.selected_totals();
    let selected = totals.count;
    let total = pane.shown.order.len();
    let matching = pane.search.is_some() || pane.filter.as_ref().is_some_and(|f| !f.is_empty());
    let noun = match (matching, total == 1) {
        (true, true) => "match",
        (true, false) => "matches",
        (false, true) => "item",
        (false, false) => "items",
    };
    let more = if pane.search.as_ref().is_some_and(|search| search.capped) {
        "+"
    } else {
        ""
    };
    let mut status = format!("{total}{more} {noun}");
    if selected > 0 {
        status.push_str(&format!(" · {selected} selected"));
        if totals.size > 0 {
            status.push_str(&format!(" · {}", totals.size_label()));
        }
    }
    if let Some((count, cut)) = crate::clipboard::summary().filter(|_| s.chooser.is_none()) {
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
        status.push_str(&format!(
            " · {}",
            crate::diagnostics::folder_problem(&pane.location, error)
        ));
    }
    let free = pane
        .location
        .native_path()
        .filter(|_| s.chooser.as_ref().is_none_or(|c| c.request.save))
        .and_then(|path| crate::services::FREE_SPACE.get(path))
        .flatten();
    let trailing = free
        .map(|f| format!("{} free", tally_core::entry::format_size(f)))
        .unwrap_or_default();
    row()
        .key("status")
        .w_full()
        .h(STATUS_HEIGHT)
        .px(STATUS_PAD_X)
        .gap(STATUS_PAD_X)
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
            None => text(status)
                .font(k.ty.text_xsmall)
                .color(k.c.text_muted)
                .truncate()
                .shrink(),
        })
        .child(
            row()
                .gap(STATUS_PAD_X)
                .min_w(0.0)
                .shrink()
                .children(crate::keys::vim::status(s, pane, active).map(|keys| vim_status(k, keys)))
                .child(text(trailing).font(k.ty.text_xsmall).color(k.c.text_muted)),
        )
}

pub fn vim_status_chip(k: &Kit, keys: Vec<Hint>) -> El {
    row()
        .pin(None, None, Some(STATUS_PAD_X), Some(STATUS_PAD_X))
        .h(STATUS_HEIGHT)
        .px(STATUS_PAD_X)
        .items_center()
        .radius(k.radius.sm)
        .fill(k.c.bg_base)
        .border(1.0, k.c.border_muted)
        .child(vim_status(k, keys))
}

fn vim_status(k: &Kit, keys: Vec<Hint>) -> El {
    let label: Vec<String> = keys
        .iter()
        .map(|hint| format!("{} {}", hint.key, hint.does).trim_end().to_owned())
        .collect();
    let part = |words: String, color| text(words).font(k.ty.text_xsmall).color(color).truncate();
    row()
        .key("vim-status")
        .role("status")
        .label(label.join(", "))
        .gap(STATUS_PAD_X)
        .min_w(0.0)
        .shrink()
        .children(keys.into_iter().map(|hint| {
            let shown = row().gap(HINT_GAP).child(part(hint.key, k.c.text_base));
            if hint.does.is_empty() {
                shown
            } else {
                shown.child(part(hint.does.to_owned(), k.c.text_muted))
            }
        }))
}

fn status_note(k: &Kit, note: &crate::state::StatusNote) -> El {
    let reveal = note.reveal.clone();
    row()
        .key("status-note")
        .shrink()
        .min_w(0.0)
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
                .color(k.c.text_base)
                .truncate_middle()
                .shrink(),
        )
}
