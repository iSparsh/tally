use rune::{Cx, El, Key, KeyEvent, ScrollSpec, col, el, row, text};
use rune_kit::{Kit, TextInput};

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
    detail: String,
    category: String,
    shortcut: String,
    entry: Entry,
    score: u32,
}

fn location_label(location: &Location) -> String {
    match location {
        Location::Archive(a) => {
            let mut path = a.source.to_string_lossy().into_owned();
            for segment in &a.inner {
                path.push('/');
                path.push_str(segment);
            }
            path
        }
        other => other.display_path(),
    }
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
                detail: String::new(),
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
            ("Toolbar", 2),
            ("Views", 3),
            ("List Columns", 4),
            ("Thumbnails", 5),
            ("File Picker", 6),
            ("Keybinds", 7),
            ("Advanced", 8),
        ] {
            if label.to_lowercase().contains(&query) {
                out.push(Match {
                    label: format!("Settings: {label}"),
                    detail: String::new(),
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
            detail: String::new(),
            category: "Path".into(),
            shortcut: String::new(),
            entry: Entry::Navigate(path),
            score: 1200,
        });
    }
    for location in s.services.state.lock().recent_decoded(8) {
        let name = location_label(&location);
        let score = if query.is_empty() {
            500
        } else {
            tally_core::search::fuzzy_score(&name, &query).unwrap_or(0)
        };
        if score > 0 {
            let detail = match &location {
                Location::Local(path) => path
                    .parent()
                    .map(tally_core::location::display_local)
                    .unwrap_or_default(),
                Location::Archive(a) => match a.inner.split_last() {
                    Some((_, rest)) => {
                        let mut parent = tally_core::location::display_local(&a.source);
                        if !rest.is_empty() {
                            parent.push('/');
                            parent.push_str(&rest.join("/"));
                        }
                        parent
                    }
                    None => a
                        .source
                        .parent()
                        .map(tally_core::location::display_local)
                        .unwrap_or_default(),
                },
                Location::Remote { uri, .. } => uri.clone(),
                _ => String::new(),
            };
            out.push(Match {
                label: location.title(),
                detail,
                category: "Recent".into(),
                shortcut: String::new(),
                entry: Entry::Navigate(location),
                score,
            });
        }
    }
    out.sort_by_key(|m| std::cmp::Reverse(m.score));
    let mut order: Vec<String> = Vec::new();
    for item in &out {
        if !order.contains(&item.category) {
            order.push(item.category.clone());
        }
    }
    out.sort_by_key(|m| {
        order
            .iter()
            .position(|c| *c == m.category)
            .unwrap_or(usize::MAX)
    });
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
        .w(680.0)
        .max_h(600.0)
        .padding(6.0)
        .gap(4.0)
        .child(field);
    let mut list = col()
        .w_full()
        .gap(1.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .max_h(500.0);
    if matches.is_empty() {
        list = list.child(
            text("No matching commands")
                .font(k.ty.text_small)
                .color(k.c.text_muted)
                .padding(8.0),
        );
    }
    let mut last_category = "";
    for (index, item) in matches.iter().enumerate() {
        if item.category != last_category {
            last_category = &item.category;
            list = list.child(
                text(item.category.clone())
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_faint)
                    .px(8.0)
                    .pt(8.0)
                    .pb(2.0),
            );
        }
        let active = index == selected;
        let row = row()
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
            .on_press({
                let query = palette.edit.text.clone();
                move |s: &mut Ui| run_match(s, &query, index)
            })
            .child(
                text(item.label.clone())
                    .font(k.ty.ui_compact)
                    .color(k.c.text_base)
                    .max_w(340.0)
                    .truncate(),
            )
            .child(
                text(item.detail.clone())
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_faint)
                    .grow(1.0)
                    .truncate(),
            )
            .child(shortcut_chips(k, &item.shortcut));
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
    let panel = body.radius(10.0).clip_rounded(10.0).fill(k.c.bg_base);
    layer.push(k.elevate(panel, &k.elevation.overlay).absolute(
        ((s.window_size[0] - 680.0) / 2.0).max(8.0),
        (s.window_size[1] * 0.15).max(24.0),
    ));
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

fn shortcut_chips(k: &Kit, shortcut: &str) -> El {
    let mut row = row().gap(3.0).items_center();
    for part in shortcut.split('+').filter(|part| !part.is_empty()) {
        row = row.child(
            text(part.to_owned())
                .font(rune::TextStyle::new(11.0, 530.0))
                .color(k.c.text_muted)
                .h(18.0)
                .px(5.0)
                .center()
                .radius(4.0)
                .fill(k.c.layer_03),
        );
    }
    row
}
