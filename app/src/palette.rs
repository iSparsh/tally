use rune::{Cx, El, Key, KeyEvent, ScrollSpec, col, el, row, text};
use rune_kit::TextInput;

use tally_core::location::Location;

use crate::actions::{self, COMMANDS};
use crate::state::Ui;

pub struct PaletteState {
    pub edit: rune::TextEdit,
    pub selected: usize,
}

impl PaletteState {
    pub fn new() -> PaletteState {
        let mut edit = rune::TextEdit::new("");
        edit.focused = true;
        PaletteState { edit, selected: 0 }
    }
}

enum Entry {
    Command(usize),
    Navigate(Location),
    Settings(usize),
}

struct Match {
    label: String,
    category: String,
    shortcut: String,
    entry: Entry,
    score: u32,
}

fn matches(s: &Ui, query: &str) -> Vec<Match> {
    let query = query.trim().to_lowercase();
    let mut out = Vec::new();
    for (index, command) in COMMANDS.iter().enumerate() {
        let score = if query.is_empty() {
            1000
        } else {
            tally_core::search::fuzzy_score(command.label, &query).unwrap_or(0)
        };
        if score > 0 {
            out.push(Match {
                label: command.label.to_owned(),
                category: command.category.to_owned(),
                shortcut: command.shortcut.to_owned(),
                entry: Entry::Command(index),
                score,
            });
        }
    }
    if !query.is_empty() {
        for (label, index) in [
            ("General", 0usize),
            ("Appearance", 1),
            ("Views", 2),
            ("List Columns", 3),
            ("Thumbnails", 4),
            ("File Picker", 5),
            ("Keybinds", 6),
            ("Advanced", 7),
        ] {
            if label.to_lowercase().contains(&query) {
                out.push(Match {
                    label: format!("Settings: {label}"),
                    category: "Settings".into(),
                    shortcut: String::new(),
                    entry: Entry::Settings(index),
                    score: 900,
                });
            }
        }
    }
    let path = Location::from_input(query.as_str(), s.pane().location.native_path());
    if !query.is_empty()
        && (query.contains('/')
            || query.starts_with('~')
            || path.native_path().is_some_and(|p| p.exists()))
    {
        out.push(Match {
            label: format!("Go to {}", query),
            category: "Path".into(),
            shortcut: String::new(),
            entry: Entry::Navigate(path),
            score: 1200,
        });
    }
    for location in s.services.state.lock().recent_decoded(8) {
        let name = location.display_path();
        let score = if query.is_empty() {
            500
        } else {
            tally_core::search::fuzzy_score(&name, &query).unwrap_or(0)
        };
        if score > 0 {
            out.push(Match {
                label: name,
                category: "Recent".into(),
                shortcut: String::new(),
                entry: Entry::Navigate(location),
                score,
            });
        }
    }
    out.sort_by_key(|m| std::cmp::Reverse(m.score));
    out.truncate(16);
    out
}

pub fn view(s: &Ui, cx: &mut Cx<Ui>, layer: &mut Vec<El>, palette: &PaletteState) {
    let k = crate::view::kit_for(s, cx);
    let matches = matches(s, &palette.edit.text);
    let selected = palette.selected.min(matches.len().saturating_sub(1));
    let field = TextInput::new(&palette.edit)
        .placeholder("Type a command, path, or setting")
        .large()
        .on_edit(|s: &mut Ui| &mut s.palette.as_mut().unwrap().edit)
        .on_change(|s: &mut Ui, _| s.palette.as_mut().unwrap().selected = 0)
        .on_submit(|s: &mut Ui, _| run_selected(s))
        .on_key(|s: &mut Ui, ev, _| palette_key(s, ev))
        .build(&k);
    let mut body = col()
        .w(660.0)
        .max_h(500.0)
        .padding(10.0)
        .gap(8.0)
        .child(field);
    let mut list = col()
        .w_full()
        .gap(1.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .max_h(390.0);
    if matches.is_empty() {
        list = list.child(
            text("No matching commands")
                .font(k.ty.text_small)
                .color(k.c.text_muted)
                .padding(8.0),
        );
    }
    for (index, item) in matches.iter().enumerate() {
        let active = index == selected;
        let row = row()
            .w_full()
            .h(36.0)
            .px(8.0)
            .gap(8.0)
            .items_center()
            .radius(k.radius.sm)
            .fill(if active {
                k.c.hover
            } else {
                rune::Color::TRANSPARENT
            })
            .on_press({
                let query = palette.edit.text.clone();
                move |s: &mut Ui| run_match(s, &query, index)
            })
            .child(
                text(item.label.clone())
                    .font(k.ty.ui_compact)
                    .color(k.c.text_base)
                    .grow(1.0)
                    .truncate(),
            )
            .child(
                text(item.category.clone())
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_faint),
            )
            .child(
                text(item.shortcut.clone())
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_muted),
            );
        list = list.child(row);
    }
    body = body.child(list);
    layer.push(
        el().key("palette-scrim")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .fill(k.c.scrim)
            .on_press(|s: &mut Ui| s.palette = None),
    );
    layer.push(
        body.absolute(
            ((s.window_size[0] - 660.0) / 2.0).max(8.0),
            (s.window_size[1] * 0.12).max(28.0),
        )
        .radius(k.radius.lg)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .shadow(16.0, 48.0, k.c.scrim.alpha(0.4)),
    );
}

fn palette_key(s: &mut Ui, ev: &KeyEvent) -> bool {
    let Some(text) = s.palette.as_ref().map(|p| p.edit.text.clone()) else {
        return false;
    };
    let count = matches(s, &text).len();
    let Some(palette) = s.palette.as_mut() else {
        return false;
    };
    match &ev.key {
        Key::Down => {
            palette.selected = (palette.selected + 1).min(count.saturating_sub(1));
            true
        }
        Key::Up => {
            palette.selected = palette.selected.saturating_sub(1);
            true
        }
        Key::Escape => {
            s.palette = None;
            true
        }
        _ => false,
    }
}

fn run_selected(s: &mut Ui) {
    let Some(palette) = &s.palette else { return };
    let query = palette.edit.text.clone();
    let selected = palette.selected;
    run_match(s, &query, selected);
}

fn run_match(s: &mut Ui, query: &str, index: usize) {
    let matches = matches(s, query);
    let Some(item) = matches.get(index) else {
        return;
    };
    let entry = &item.entry;
    let action = match entry {
        Entry::Command(i) => Some(COMMANDS[*i].id),
        _ => None,
    };
    let location = match entry {
        Entry::Navigate(location) => Some(location.clone()),
        _ => None,
    };
    let settings = match entry {
        Entry::Settings(tab) => Some(*tab),
        _ => None,
    };
    s.palette = None;
    if let Some(id) = action {
        actions::run_command(s, id);
    } else if let Some(location) = location {
        s.navigate(location, true);
    } else if let Some(tab) = settings {
        actions::show_settings(s, Some(tab));
    }
}
