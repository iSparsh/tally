use rune::{Cx, El, Key, KeyEvent, ScrollSpec, col, el, row, text};
use rune_kit::TextInput;

use tally_core::location::Location;

use crate::state::Ui;

pub struct GotoState {
    pub edit: rune::TextEdit,
    pub selected: usize,
}

impl GotoState {
    pub fn new() -> GotoState {
        let mut edit = rune::TextEdit::new("");
        edit.focused = true;
        GotoState { edit, selected: 0 }
    }
}

pub fn view(s: &Ui, cx: &mut Cx<Ui>, layer: &mut Vec<El>, goto: &GotoState) {
    let k = crate::view::kit_for(s, cx);
    let query = goto.edit.text.trim().to_string();
    let entries = goto_entries(s, &query);

    let selected = goto.selected.min(entries.len().saturating_sub(1));
    let field = TextInput::new(&goto.edit)
        .placeholder("Go to a folder or paste a path")
        .large()
        .leading_icon(&rune_theme_opencode::icons::FOLDER)
        .on_edit(|s: &mut Ui| &mut s.goto.as_mut().unwrap().edit)
        .on_change(|s: &mut Ui, _| s.goto.as_mut().unwrap().selected = 0)
        .on_submit(|s: &mut Ui, _| run_selected(s))
        .on_key(|s: &mut Ui, ev, _| goto_key(s, ev))
        .build(&k);
    let mut list = col()
        .w_full()
        .gap(1.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .max_h(360.0);
    for (index, (label, location, kind)) in entries.iter().enumerate() {
        let active = index == selected;
        let location = location.clone();
        let row = row()
            .w_full()
            .h(34.0)
            .px(8.0)
            .gap(8.0)
            .items_center()
            .radius(k.radius.md)
            .fill(if active {
                k.c.pressed
            } else {
                rune::Color::TRANSPARENT
            })
            .on_press(move |s: &mut Ui| {
                s.goto = None;
                s.navigate(location.clone(), true);
            })
            .child(
                text(label.clone())
                    .font(k.ty.ui_compact)
                    .color(k.c.text_base)
                    .grow(1.0),
            )
            .child(
                text(kind.clone())
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_faint),
            );
        list = list.child(row);
    }
    let body = col()
        .w(660.0)
        .max_h(480.0)
        .padding(10.0)
        .gap(8.0)
        .child(field)
        .child(list);
    layer.push(
        el().key("goto-scrim")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .fill(k.c.scrim)
            .on_press(|s: &mut Ui| s.goto = None),
    );
    layer.push(
        body.absolute(
            ((s.window_size[0] - 660.0) / 2.0).max(8.0),
            (s.window_size[1] * 0.14).max(32.0),
        )
        .radius(k.radius.lg)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .shadow(16.0, 48.0, k.c.scrim.alpha(0.4)),
    );
}

fn goto_entries(s: &Ui, query: &str) -> Vec<(String, Location, String)> {
    let mut entries: Vec<(String, Location, String)> = Vec::new();
    let recent = s.services.state.lock().recent_decoded(10);
    for location in recent {
        if !query.is_empty()
            && !location
                .display_path()
                .to_lowercase()
                .contains(&query.to_lowercase())
        {
            continue;
        }
        entries.push((location.title(), location.clone(), "Recent".into()));
    }
    for (label, path) in s.user_dirs.places() {
        entries.push((label, Location::local(path), "Place".into()));
    }
    for (label, path) in [
        ("Config", tally_core::config::config_dir()),
        ("State", tally_core::config::state_dir()),
        ("Cache", tally_core::config::cache_dir()),
        ("Root", std::path::PathBuf::from("/")),
    ] {
        entries.push((label.into(), Location::local(path), "System".into()));
    }
    for drive in &s.drives {
        if let Some(mount) = &drive.mountpoint {
            entries.push((
                drive.name.clone(),
                Location::local(mount.clone()),
                "Drive".into(),
            ));
        }
    }
    if !query.is_empty() {
        let location = Location::from_input(&query, s.pane().location.native_path());
        entries.insert(0, (query.to_owned(), location, "Open".into()));
        let (suggestions, _) = crate::runtime::path_suggestions(&query);
        for path in suggestions.into_iter().take(8) {
            entries.push((
                path.clone(),
                Location::from_input(&path, None),
                "Path".into(),
            ));
        }
    }
    entries.truncate(14);
    entries
}

fn goto_key(s: &mut Ui, ev: &KeyEvent) -> bool {
    let Some(goto) = &mut s.goto else {
        return false;
    };
    match &ev.key {
        Key::Down => {
            goto.selected = (goto.selected + 1).min(13);
            true
        }
        Key::Up => {
            goto.selected = goto.selected.saturating_sub(1);
            true
        }
        Key::Escape => {
            s.goto = None;
            true
        }
        _ => false,
    }
}

fn run_selected(s: &mut Ui) {
    let Some(goto) = &s.goto else { return };
    let query = goto.edit.text.trim().to_string();
    let entries = goto_entries(s, &query);
    let location = entries
        .get(goto.selected.min(entries.len().saturating_sub(1)))
        .map(|(_, location, _)| location.clone())
        .unwrap_or_else(|| Location::from_input(&query, s.pane().location.native_path()));
    s.goto = None;
    if let Location::Local(path) = &location {
        if path.is_file() {
            crate::actions::go_to_entry(s, path);
            return;
        }
    }
    s.navigate(location, true);
}
