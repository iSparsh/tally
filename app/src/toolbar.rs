use rune::{Cx, El, TextEdit, el, row, text};
use rune_kit::{IconButton, IconButtonVariant, Kit, TextInput};
use rune_theme_opencode::icons;

use tally_core::config::{TypingMode, ViewMode};
use tally_core::location::Location;

use crate::actions;
use crate::state::{FocusArea, Ui};

pub fn view(s: &Ui, cx: &mut Cx<Ui>, layer: &mut Vec<El>) -> El {
    let k = crate::view::kit_for(s, cx);
    let config = s.services.config();
    let pane = s.pane();
    let mut bar = row()
        .key("toolbar")
        .w_full()
        .h(46.0)
        .px(8.0)
        .gap(4.0)
        .items_center()
        .fill(k.c.page)
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_muted);

    for item in &config.appearance.toolbar_order {
        bar = match item {
            tally_core::config::ToolbarItem::Sidebar => {
                if config.appearance.show_sidebar_button {
                    bar.child(
                        IconButton::new(&icons::SIDEBAR)
                            .variant(IconButtonVariant::GhostMuted)
                            .help("Toggle sidebar")
                            .shortcut("F9")
                            .pressed(s.sidebar_open)
                            .on_press(|s: &mut Ui| actions::toggle_sidebar(s))
                            .build(&k),
                    )
                } else {
                    bar
                }
            }
            tally_core::config::ToolbarItem::Back => bar.child(
                IconButton::new(&icons::OUTLINE_ARROW_LEFT)
                    .variant(IconButtonVariant::GhostMuted)
                    .help("Back")
                    .shortcut("Alt+Left")
                    .disabled(pane.history_index == 0)
                    .on_press(|s: &mut Ui| s.go_back())
                    .build(&k),
            ),
            tally_core::config::ToolbarItem::Forward => bar.child(
                IconButton::new(&icons::OUTLINE_ARROW_RIGHT)
                    .variant(IconButtonVariant::GhostMuted)
                    .help("Forward")
                    .shortcut("Alt+Right")
                    .disabled(pane.history_index + 1 >= pane.history.len())
                    .on_press(|s: &mut Ui| s.go_forward())
                    .build(&k),
            ),
            tally_core::config::ToolbarItem::Parent => {
                if config.appearance.show_parent_button {
                    bar.child(
                        IconButton::new(&icons::ARROW_UP)
                            .variant(IconButtonVariant::GhostMuted)
                            .help("Parent folder")
                            .shortcut("Alt+Up")
                            .on_press(|s: &mut Ui| s.go_up())
                            .build(&k),
                    )
                } else {
                    bar
                }
            }
            tally_core::config::ToolbarItem::Location => bar.child(location_bar(s, &k)),
            tally_core::config::ToolbarItem::Search => {
                if s.search_open {
                    bar.child(search_field(s, &k))
                } else {
                    bar.child(
                        IconButton::new(&icons::MAGNIFYING_GLASS)
                            .variant(IconButtonVariant::GhostMuted)
                            .help("Search files")
                            .shortcut("Ctrl+F")
                            .on_press(|s: &mut Ui| {
                                s.search_open = true;
                                s.focus = FocusArea::Search;
                                s.search_edit.focused = true;
                            })
                            .build(&k),
                    )
                }
            }
            tally_core::config::ToolbarItem::NewFolder => {
                if config.appearance.show_new_folder_button {
                    bar.child(
                        IconButton::new(&icons::FOLDER_ADD_LEFT)
                            .variant(IconButtonVariant::GhostMuted)
                            .help("New folder")
                            .shortcut("Ctrl+Shift+N")
                            .on_press(|s: &mut Ui| actions::new_folder(s))
                            .build(&k),
                    )
                } else {
                    bar
                }
            }
            tally_core::config::ToolbarItem::EmptyTrash => {
                if pane.location.is_trash() {
                    bar.child(
                        IconButton::new(&icons::TRASH)
                            .variant(IconButtonVariant::GhostMuted)
                            .help("Empty Trash")
                            .on_press(|s: &mut Ui| actions::empty_trash(s))
                            .build(&k),
                    )
                } else {
                    bar
                }
            }
            tally_core::config::ToolbarItem::Sort => {
                if config.appearance.show_sort_button {
                    bar.child(crate::menus::sort_trigger(s, &k, layer))
                } else {
                    bar
                }
            }
            tally_core::config::ToolbarItem::View => {
                if config.appearance.show_view_switch {
                    bar.child(view_switch(s, &k))
                } else {
                    bar
                }
            }
            tally_core::config::ToolbarItem::Operations => {
                let visible = s.jobs.iter().any(|j| j.running)
                    || config.appearance.operations_button
                        != tally_core::config::OperationsButton::Never;
                if visible {
                    let busy = s.jobs.iter().any(|j| j.running);
                    bar.child(
                        IconButton::new(&icons::OUTLINE_ARROW_UP_RIGHT)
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
                            .on_press(|s: &mut Ui| s.operations_open = !s.operations_open)
                            .build(&k),
                    )
                } else {
                    bar
                }
            }
            tally_core::config::ToolbarItem::Menu => {
                bar.child(crate::menus::main_trigger(s, &k, layer))
            }
        };
    }
    bar
}

fn location_bar(s: &Ui, k: &Kit) -> El {
    let config = s.services.config();
    if s.location_edit.is_some() {
        let edit = s.location_edit.as_ref().unwrap();
        let field = TextInput::new(edit)
            .placeholder("Type a path or location")
            .leading_icon(&icons::FOLDER)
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
        return el()
            .key("location-full")
            .grow(1.0)
            .min_w(160.0)
            .h(30.0)
            .px(10.0)
            .center_y()
            .radius(k.radius.sm)
            .fill(k.c.layer_01)
            .hover(k.c.hover)
            .cursor(rune::Cursor::Text)
            .on_press(|s: &mut Ui| start_edit_location(s))
            .child(
                text(path)
                    .font(k.ty.ui_compact)
                    .color(k.c.text_base)
                    .truncate_middle(),
            );
    }
    let crumbs = s.pane().location.breadcrumbs();
    let mut bar = row()
        .key("breadcrumbs")
        .grow(1.0)
        .min_w(160.0)
        .h(30.0)
        .px(4.0)
        .items_center()
        .radius(k.radius.sm)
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
                rune::icon(&icons::OUTLINE_CHEVRON_RIGHT, 12.0).key(format!("crumb-sep-{i}")),
            );
        }
        let last = i == 0;
        let mut crumb = el()
            .key(format!("crumb-{i}"))
            .h(24.0)
            .px(7.0)
            .center()
            .radius(k.radius.xs)
            .hover(k.c.hover)
            .cursor(rune::Cursor::Pointer)
            .on_press(move |s: &mut Ui| s.navigate(location.clone(), true))
            .child(
                text(label)
                    .font(k.ty.ui_compact)
                    .color(k.c.text_base)
                    .truncate_middle()
                    .max_w(220.0),
            );
        if last {
            crumb = crumb.fill(k.c.layer_01);
        }
        bar = bar.child(crumb);
    }
    bar
}

fn search_field(s: &Ui, k: &Kit) -> El {
    let placeholder = match s.search_scope {
        TypingMode::Search => "Search files…",
        TypingMode::Filter => "Filter files…",
        TypingMode::TypeAhead => "Select names…",
    };
    TextInput::new(&s.search_edit)
        .placeholder(placeholder)
        .leading_icon(&icons::MAGNIFYING_GLASS)
        .clear_button()
        .trailing(
            IconButton::new(&icons::SELECTOR)
                .variant(IconButtonVariant::GhostMuted)
                .help(match s.search_scope {
                    TypingMode::Search => "Searching this folder and below",
                    TypingMode::Filter => "Filtering this folder",
                    TypingMode::TypeAhead => "Selecting names",
                })
                .on_press(|s: &mut Ui| {
                    let next = match s.search_scope {
                        TypingMode::Search => TypingMode::Filter,
                        TypingMode::Filter => TypingMode::TypeAhead,
                        TypingMode::TypeAhead => TypingMode::Search,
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
        .grow(1.0)
        .min_w(180.0)
        .key("search-field")
}

fn view_switch(s: &Ui, k: &Kit) -> El {
    let current = s.pane().view;
    let button = |view: ViewMode, icon: &'static rune::Icon, label: &'static str| {
        IconButton::new(icon)
            .variant(if current == view {
                IconButtonVariant::Neutral
            } else {
                IconButtonVariant::GhostMuted
            })
            .help(label)
            .pressed(current == view)
            .on_press(move |s: &mut Ui| actions::set_view(s, view))
            .build(k)
    };
    row()
        .gap(1.0)
        .child(button(ViewMode::Grid, &icons::DOT_GRID, "Grid"))
        .child(button(
            ViewMode::List,
            &icons::OUTLINE_LIST_CHANGELOG,
            "List",
        ))
        .child(button(ViewMode::Miller, &icons::FILE_TREE, "Columns"))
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
    if let Location::Local(path) = &location {
        if path.is_file() {
            actions::go_to_entry(s, path);
            s.focus = FocusArea::View;
            return;
        }
    }
    s.navigate(location, true);
    s.focus = FocusArea::View;
}

pub fn status_bar(s: &Ui, cx: &mut Cx<Ui>) -> El {
    let k = crate::view::kit_for(s, cx);
    let config = s.services.config();
    let pane = s.pane();
    let selected = pane.selection.len();
    let total = pane.entries.len();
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
    let mut status = format!("{total} {}", if total == 1 { "item" } else { "items" });
    if selected > 0 {
        status.push_str(&format!(" · {selected} selected"));
        if selected_size > 0 {
            status.push_str(&format!(
                " · {}",
                tally_core::entry::format_size(selected_size)
            ));
        }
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
    let free = pane
        .location
        .native_path()
        .map(tally_core::mounts::capacity)
        .and_then(|(_, free)| free);
    let trailing = free
        .map(|f| format!("{} free", tally_core::entry::format_size(f)))
        .unwrap_or_default();
    if !config.appearance.always_show_status_bar
        && selected == 0
        && !pane.loading
        && pane.error.is_none()
        && !trailing.is_empty()
    {}
    row()
        .key("status")
        .w_full()
        .h(24.0)
        .px(10.0)
        .items_center()
        .justify_between()
        .fill(k.c.page)
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_muted)
        .child(text(status).font(k.ty.text_xsmall).color(k.c.text_muted))
        .child(text(trailing).font(k.ty.text_xsmall).color(k.c.text_muted))
}
