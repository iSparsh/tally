use std::path::{Path, PathBuf};

use rune::{Color, Cx, El, Key, KeyEvent, ScrollSpec, Tx, col, el, icon, row, text};
use rune_kit::{Kit, TextInput};

use tally_core::config::PaletteSearch;
use tally_core::entry::Entry as FileEntry;
use tally_core::location::Location;
use tally_core::search::SearchOptions;

use crate::actions::{self, COMMANDS};
use crate::state::Ui;

/// File matches listed under the command sections.
pub const FILE_LIMIT: usize = 6;
pub const STREAM_LIMIT: usize = FILE_LIMIT * 8;
const MATCH_LIMIT: usize = 40;

pub struct PaletteState {
    pub edit: rune::TextEdit,
    pub selected: usize,
    pub scope: PaletteSearch,
    pub files: Vec<FileEntry>,
    pub files_done: bool,
    pub files_loading: bool,
    pub generation: u64,
    pub searched: String,
}

impl PaletteState {
    pub fn new(scope: PaletteSearch) -> PaletteState {
        let mut edit = rune::TextEdit::new("");
        edit.focused = true;
        PaletteState {
            edit,
            selected: 0,
            scope,
            files: Vec::new(),
            files_done: true,
            files_loading: false,
            generation: 0,
            searched: String::new(),
        }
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

fn located_at(location: &Location) -> String {
    match location {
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
    }
}

fn push_recent(s: &Ui, out: &mut Vec<Match>) {
    let (commands, locations) = {
        let state = s.services.state.lock();
        (
            state
                .recent_commands
                .iter()
                .take(5)
                .cloned()
                .collect::<Vec<_>>(),
            state.recent_decoded(4),
        )
    };
    for (rank, id) in commands.iter().enumerate() {
        let Some((index, command)) = COMMANDS
            .iter()
            .enumerate()
            .find(|(_, command)| command.id == id)
        else {
            continue;
        };
        out.push(Match {
            label: command.label.to_owned(),
            detail: String::new(),
            category: "Recent".into(),
            shortcut: command.shortcut.to_owned(),
            entry: Entry::Command(index),
            score: 3000 - rank as u32,
        });
    }
    for (rank, location) in locations.into_iter().enumerate() {
        out.push(Match {
            label: location.title(),
            detail: located_at(&location),
            category: "Recent".into(),
            shortcut: String::new(),
            entry: Entry::Navigate(location),
            score: 2900 - rank as u32,
        });
    }
}

fn matches(s: &Ui, query: &str) -> Vec<Match> {
    let query = query.trim().to_lowercase();
    let mut out = Vec::new();
    let empty = query.is_empty();
    if empty {
        push_recent(s, &mut out);
    }
    let recent: Vec<String> = if empty {
        s.services.state.lock().recent_commands.clone()
    } else {
        Vec::new()
    };
    for (index, command) in COMMANDS.iter().enumerate() {
        if empty && recent.iter().any(|id| id == command.id) {
            continue;
        }
        let score = if empty {
            1000
        } else {
            tally_core::search::fuzzy_score(command.label, &query)
                .or_else(|| {
                    tally_core::search::fuzzy_score(command.category, &query).map(|s| s / 2)
                })
                .unwrap_or(0)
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
    out.truncate(MATCH_LIMIT);
    out
}

fn proximity(path: &Path, near: Option<&Path>, home: Option<&Path>) -> u8 {
    if near.is_some_and(|near| path.starts_with(near)) {
        0
    } else if home.is_some_and(|home| path.starts_with(home)) {
        1
    } else {
        2
    }
}

pub fn sort_files(files: &mut [FileEntry], near: Option<&Path>) {
    let home = Location::home();
    let home = home.native_path();
    files.sort_by(|a, b| {
        b.folder_items
            .unwrap_or(0)
            .cmp(&a.folder_items.unwrap_or(0))
            .then_with(|| proximity(&a.path, near, home).cmp(&proximity(&b.path, near, home)))
            .then_with(|| {
                a.path
                    .components()
                    .count()
                    .cmp(&b.path.components().count())
            })
            .then_with(|| tally_core::entry::natural_cmp(&a.name, &b.name))
            .then_with(|| a.path.cmp(&b.path))
    });
}

fn scope_label(scope: PaletteSearch) -> &'static str {
    match scope {
        PaletteSearch::Folder => "This folder",
        PaletteSearch::Home => "Home",
        PaletteSearch::Computer => "Computer",
    }
}

fn scope_icon(scope: PaletteSearch) -> &'static rune::Icon {
    match scope {
        PaletteSearch::Home | PaletteSearch::Folder => &rune_theme_opencode::icons::FOLDER,
        PaletteSearch::Computer => &rune_theme_opencode::icons::CUBE,
    }
}

fn search_root(s: &Ui, scope: PaletteSearch) -> Option<PathBuf> {
    match scope {
        PaletteSearch::Folder => s.pane().location.native_path().map(Path::to_path_buf),
        PaletteSearch::Home => None,
        PaletteSearch::Computer => Some(PathBuf::from("/")),
    }
    .or_else(|| Location::home().native_path().map(Path::to_path_buf))
}

fn restart_files(s: &mut Ui) {
    let near = s.pane().location.native_path().map(Path::to_path_buf);
    let Some(palette) = s.palette.as_mut() else {
        return;
    };
    let query = palette.edit.text.trim().to_lowercase();
    let scope = palette.scope;
    palette.generation = palette.generation.wrapping_add(1).max(1);
    let generation = palette.generation;
    palette.files.clear();
    palette.files_done = true;
    palette.files_loading = false;
    palette.searched.clear();
    if query.chars().count() < 2 {
        s.services.cancel_palette_search();
        return;
    }
    let Some(root) = search_root(s, scope) else {
        return;
    };
    let Some(palette) = s.palette.as_mut() else {
        return;
    };
    palette.files_done = false;
    palette.files_loading = true;
    palette.searched = query.clone();
    let opts = SearchOptions {
        list: tally_core::listing::ListOptions {
            show_hidden: false,
            show_backups: false,
            follow_links: true,
            archive_password: None,
        },
        max_results: match scope {
            PaletteSearch::Computer => 1200,
            _ => 400,
        },
        max_depth: 0,
        skip: match scope {
            PaletteSearch::Computer => ["/proc", "/sys", "/dev", "/run", "/snap"]
                .iter()
                .map(PathBuf::from)
                .collect(),
            _ => Vec::new(),
        },
        priority: near.into_iter().collect(),
        respect_ignore: true,
    };
    let window = s.id;
    s.services
        .start_palette_search(window, generation, root, query, opts);
}

pub fn open(s: &mut Ui) {
    let scope = s.services.config().general.palette_search;
    s.palette = Some(PaletteState::new(scope));
    if let Some(root) = search_root(s, scope) {
        s.services.prewarm_palette_index(root);
    }
}

pub fn query_changed(s: &mut Ui) {
    if let Some(palette) = s.palette.as_mut() {
        palette.selected = 0;
    }
    restart_files(s);
}

pub fn cycle_scope(s: &mut Ui) {
    let scope = if let Some(palette) = s.palette.as_mut() {
        palette.scope = match palette.scope {
            PaletteSearch::Folder => PaletteSearch::Home,
            PaletteSearch::Home => PaletteSearch::Computer,
            PaletteSearch::Computer => PaletteSearch::Folder,
        };
        palette.selected = 0;
        palette.scope
    } else {
        return;
    };
    if let Some(root) = search_root(s, scope) {
        s.services.prewarm_palette_index(root);
    }
    restart_files(s);
}

fn files(palette: &PaletteState) -> Vec<FileEntry> {
    if palette.searched.is_empty() {
        return Vec::new();
    }
    palette.files.iter().take(FILE_LIMIT).cloned().collect()
}

fn run_file(s: &mut Ui, path: PathBuf) {
    s.palette = None;
    actions::go_to_entry(s, &path);
}

pub fn view(s: &Ui, cx: &mut Cx<Ui>, layer: &mut Vec<El>, palette: &PaletteState) {
    let k = crate::view::kit_for(s, cx);
    let matches = matches(s, &palette.edit.text);
    let files = files(palette);
    let count = matches.len() + files.len();
    let selected = palette.selected.min(count.saturating_sub(1));
    let width = 680.0f32.min(s.window_size[0] - 32.0);
    let max_h = 600.0f32.min(s.window_size[1] - 48.0);
    let scope = row()
        .h(26.0)
        .px(8.0)
        .gap(6.0)
        .items_center()
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .on_press_tx(|s: &mut Ui, tx: &mut Tx| {
            cycle_scope(s);
            tx.focus("palette-input", false);
        })
        .help(format!(
            "Search files from {} · click to change",
            scope_label(palette.scope)
        ))
        .child(icon(scope_icon(palette.scope), 14.0).color(k.c.text_muted))
        .child(
            text(scope_label(palette.scope))
                .font(k.ty.text_xsmall)
                .color(k.c.text_muted),
        );
    let mut field = TextInput::new(&palette.edit)
        .plain()
        .width(None)
        .height(38.0)
        .leading_icon(&rune_theme_opencode::icons::MAGNIFYING_GLASS)
        .placeholder("Search commands, folders, and files");
    if !palette.edit.text.is_empty() {
        field = field.clear_button().on_action(|s: &mut Ui, tx: &mut Tx| {
            if let Some(palette) = s.palette.as_mut() {
                palette.edit.text.clear();
                palette.edit.anchor = 0;
                palette.edit.focus = 0;
            }
            query_changed(s);
            tx.focus("palette-input", false);
        });
    }
    let input = field
        .on_edit(|s: &mut Ui| &mut s.palette.as_mut().unwrap().edit)
        .on_change(|s: &mut Ui, _| query_changed(s))
        .on_submit(|s: &mut Ui, _| run_selected(s))
        .on_key(|s: &mut Ui, ev, _| palette_key(s, ev))
        .build(&k)
        .key("palette-input");
    let head = row()
        .w_full()
        .px(6.0)
        .pt(6.0)
        .gap(8.0)
        .items_center()
        .child(input.grow(1.0))
        .child(scope);
    let mut list = col()
        .w_full()
        .px(6.0)
        .pb(6.0)
        .gap(1.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .scroll_fade(rune::ScrollFade::strength(24.0).linear())
        .max_h((max_h - 56.0).max(120.0));
    let mut last_category = "";
    for (index, item) in matches.iter().enumerate() {
        if item.category != last_category {
            last_category = &item.category;
            list = list.child(section(
                k,
                format!("palette-section-{}", item.category),
                item.category.clone(),
            ));
        }
        let active = index == selected;
        let row = row()
            .key(format!("palette-row-{index}"))
            .w_full()
            .h(32.0)
            .px(8.0)
            .gap(8.0)
            .items_center()
            .radius(k.radius.md)
            .fill(if active {
                k.c.pressed
            } else {
                Color::TRANSPARENT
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
    if !files.is_empty() || palette.files_loading {
        list = list.child(section(k, "palette-section-files".into(), "Files".into()));
    }
    for (offset, entry) in files.iter().enumerate() {
        let index = matches.len() + offset;
        let active = index == selected;
        let parent = entry
            .path
            .parent()
            .map(tally_core::location::display_local)
            .unwrap_or_default();
        let path = entry.path.clone();
        list = list.child(
            row()
                .key(format!("palette-file-{}", entry.path.display()))
                .w_full()
                .h(32.0)
                .px(8.0)
                .gap(8.0)
                .items_center()
                .radius(k.radius.md)
                .fill(if active {
                    k.c.pressed
                } else {
                    Color::TRANSPARENT
                })
                .on_press(move |s: &mut Ui| run_file(s, path.clone()))
                .child(
                    text(entry.name.clone())
                        .font(k.ty.ui_compact)
                        .color(k.c.text_base)
                        .max_w(340.0)
                        .truncate(),
                )
                .child(
                    text(parent)
                        .font(k.ty.text_xsmall)
                        .color(k.c.text_faint)
                        .grow(1.0)
                        .truncate(),
                ),
        );
    }
    if palette.files_loading && files.is_empty() {
        list = list.child(
            text("Searching…")
                .key("palette-searching")
                .font(k.ty.text_xsmall)
                .color(k.c.text_faint)
                .px(8.0)
                .py(6.0),
        );
    }
    if count == 0 && palette.files_done && !palette.files_loading {
        list = list.child(
            text("No matches")
                .key("palette-no-matches")
                .font(k.ty.text_small)
                .color(k.c.text_muted)
                .px(8.0)
                .py(10.0),
        );
    }
    let body = col()
        .w(width)
        .max_h(max_h)
        .child(head)
        .child(el().w_full().h(1.0).fill(k.c.border_muted))
        .child(list);
    layer.push(
        el().key("palette-scrim")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .fill(k.c.scrim)
            .on_press(|s: &mut Ui| {
                s.services.cancel_palette_search();
                s.palette = None;
            }),
    );
    let panel = body.radius(12.0).clip_rounded(12.0).fill(k.c.bg_base);
    layer.push(k.elevate(panel, &k.elevation.overlay).absolute(
        ((s.window_size[0] - width) / 2.0).max(8.0),
        ((s.window_size[1] - max_h) / 2.0).max(24.0),
    ));
}

fn section(k: &Kit, key: String, label: String) -> El {
    text(label)
        .key(key)
        .font(k.ty.text_xsmall)
        .color(k.c.text_faint)
        .px(8.0)
        .pt(8.0)
        .pb(2.0)
}

fn total(s: &Ui) -> usize {
    let Some(palette) = &s.palette else { return 0 };
    matches(s, &palette.edit.text).len() + files(palette).len()
}

fn palette_key(s: &mut Ui, ev: &KeyEvent) -> bool {
    let count = total(s);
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
            s.services.cancel_palette_search();
            s.palette = None;
            true
        }
        Key::Tab => {
            cycle_scope(s);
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
    if index >= matches.len() {
        let files = s.palette.as_ref().map(files).unwrap_or_default();
        if let Some(entry) = files.get(index - matches.len()) {
            let path = entry.path.clone();
            run_file(s, path);
        }
        return;
    }
    let item = &matches[index];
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
    s.services.cancel_palette_search();
    if let Some(id) = action {
        actions::run_command(s, id);
    } else if let Some(location) = location {
        s.navigate(location, true);
    } else if let Some(tab) = settings {
        actions::show_settings(s, Some(tab));
    }
}

fn shortcut_chips(k: &Kit, shortcut: &str) -> El {
    let mut chips = row().gap(3.0).items_center();
    for part in shortcut.split('+').filter(|part| !part.is_empty()) {
        chips = chips.child(
            el().h(18.0)
                .min_w(18.0)
                .px(5.0)
                .center()
                .radius(4.0)
                .fill(k.c.layer_02)
                .child(
                    text(part.to_owned())
                        .font(k.ty.text_xsmall)
                        .color(k.c.text_muted),
                ),
        );
    }
    chips
}
