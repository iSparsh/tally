use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rune::{Color, Cx, El, Key, KeyEvent, ScrollSpec, Tx, col, el, icon, row, text};
use rune_kit::{Kit, ScrollBar, SegmentedControl, TextInput, headless};

use tally_core::config::PaletteSearch;
use tally_core::entry::Entry as FileEntry;
use tally_core::location::Location;
use tally_core::search::SearchOptions;

use crate::actions::{self, COMMANDS};
use crate::settings::SettingItem;
use crate::state::{Ui, stray};

pub const FILE_LIMIT: usize = 6;
pub const STREAM_LIMIT: usize = FILE_LIMIT * 8;
const LIST_KEY: &str = "palette-list";
const MATCH_LIMIT: usize = 40;
const LOOSE_MATCH: u8 = 4;
const SETTING_LIMIT: usize = 8;
const SETTING_TITLE_FLOOR: u32 = 800;
const SETTING_DESCRIPTION_SCORE: u32 = 300;
const SHORTCUT_WORDS: [&str; 3] = ["shortcut", "keybind", "binding"];
const KEYBINDS_TAB: usize = 7;
const FOLDER_LIMIT: usize = 14;
const RECENT_FOLDERS: usize = 10;
const PATH_SUGGESTIONS: usize = 8;
const PANEL_WIDTH: f32 = 680.0;
const SCOPE_HEIGHT: f32 = 30.0;
const LIST_PAD_LEADING: f32 = 6.0;
const LIST_PAD_TRAILING: f32 = 16.0;
const LIST_PAD_BOTTOM: f32 = 12.0;
const PANEL_MAX_HEIGHT: f32 = 600.0;
const ROW_HEIGHT: f32 = 32.0;
const ROW_ICON: f32 = 16.0;
const HEAD_HEIGHT: f32 = 56.0;
const FOOTER_HEIGHT: f32 = 36.0;
const FOOTER_FULL_WIDTH: f32 = 440.0;
const MODE_TABS_WIDTH: f32 = 168.0;
const MODE_TABS_WIDE: f32 = 236.0;
const SHORT_SEARCH_PLACEHOLDER: &str = "Search…";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PaletteMode {
    Search,
    Folders,
    Plugins,
}

const MODES: [(PaletteMode, &str, &str, &str); 3] = [
    (
        PaletteMode::Search,
        "All",
        "palette",
        "Search commands, folders, and files",
    ),
    (
        PaletteMode::Folders,
        "Folders",
        "goto",
        "Go to a folder or paste a path",
    ),
    (
        PaletteMode::Plugins,
        "Plugins",
        "",
        "Search plugin and script actions",
    ),
];

impl PaletteMode {
    fn index(self) -> usize {
        MODES.iter().position(|m| m.0 == self).unwrap_or(0)
    }

    fn next(self, show_plugins: bool) -> PaletteMode {
        let len = if show_plugins { MODES.len() } else { 2 };
        MODES[(self.index() + 1) % len].0
    }

    fn placeholder(self, width: f32) -> &'static str {
        if self == PaletteMode::Search && width < PANEL_WIDTH {
            SHORT_SEARCH_PLACEHOLDER
        } else {
            MODES[self.index()].3
        }
    }
}

pub struct PaletteState {
    pub edit: rune::TextEdit,
    pub selected: usize,
    pub scope: PaletteSearch,
    pub mode: PaletteMode,
    pub files: Vec<FileEntry>,
    pub files_done: bool,
    pub files_loading: bool,
    pub generation: u64,
    pub searched: String,
    pub paths: KnownPaths,
}

#[derive(Default)]
pub struct KnownPaths {
    query: String,
    suggestions: Vec<String>,
    exists: bool,
}

impl PaletteState {
    pub fn new(scope: PaletteSearch, mode: PaletteMode) -> PaletteState {
        let mut edit = rune::TextEdit::new("");
        edit.focused = true;
        PaletteState {
            edit,
            selected: 0,
            scope,
            mode,
            files: Vec::new(),
            files_done: true,
            files_loading: false,
            generation: 0,
            searched: String::new(),
            paths: Default::default(),
        }
    }
}

enum Entry {
    Command(usize),
    PluginAction {
        full_id: String,
        icon: &'static rune::Icon,
    },
    Navigate(Location),
    Settings(usize),
    Setting(SettingItem),
}

fn match_icon(item: &Match) -> Option<&'static rune::Icon> {
    match &item.entry {
        Entry::Command(_) => crate::icons::action(&item.label),
        Entry::PluginAction { icon, .. } => Some(*icon),
        Entry::Navigate(_) => Some(&crate::lucide::FOLDER),
        Entry::Settings(tab) => Some(crate::settings::TAB_ICONS[*tab]),
        Entry::Setting(found) => Some(crate::settings::TAB_ICONS[found.tab]),
    }
}

struct Match {
    label: String,
    detail: String,
    category: String,
    shortcut: Vec<String>,
    entry: Entry,
    score: u32,
}

fn located_at(location: &Location) -> String {
    match location {
        Location::Local(path) => path
            .parent()
            .map(tally_core::location::display_local)
            .unwrap_or_default(),
        Location::Archive(a) => {
            let mut inside = a.source.clone();
            inside.extend(&a.inner);
            tally_core::archive::shown_path(&inside)
                .parent()
                .map(tally_core::location::display_local)
                .unwrap_or_default()
        }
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
                .filter(|id| s.chooser.is_none() || actions::command_allowed(s, id))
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
            label: actions::command_label(s, command).to_owned(),
            detail: String::new(),
            category: "Recent".into(),
            shortcut: crate::settings::command_keycaps(&s.services.config(), command),
            entry: Entry::Command(index),
            score: 3000 - rank as u32,
        });
    }
    let offered = locations.into_iter().filter(|location| s.offers(location));
    for (rank, location) in offered.enumerate() {
        out.push(Match {
            label: location.title(),
            detail: located_at(&location),
            category: "Recent".into(),
            shortcut: Vec::new(),
            entry: Entry::Navigate(location),
            score: 2900 - rank as u32,
        });
    }
}

fn known_paths<'a>(s: &'a Ui, query: &str) -> Option<&'a KnownPaths> {
    let known = &s.palette.as_ref()?.paths;
    (known.query == query.trim()).then_some(known)
}

fn look_up_paths(s: &mut Ui) {
    let Some(palette) = &s.palette else { return };
    let query = palette.edit.text.trim().to_owned();
    if query.is_empty() || palette.paths.query == query {
        return;
    }
    let cwd = s.pane().location.native_path().map(Path::to_path_buf);
    s.services.offload(
        s.id,
        move || {
            let typed = Location::from_input(&query, cwd.as_deref());
            let (suggestions, _) = crate::runtime::path_suggestions(&query);
            KnownPaths {
                exists: typed.native_path().is_some_and(Path::exists),
                suggestions,
                query,
            }
        },
        |s, _, known| {
            if let Some(palette) = s.palette.as_mut()
                && palette.edit.text.trim() == known.query
            {
                palette.paths = known;
            }
        },
    );
}

fn push_paths(s: &Ui, query: &str, out: &mut Vec<Match>) {
    if !(query.starts_with('/') || query.starts_with('~')) {
        return;
    }
    let Some(known) = known_paths(s, query) else {
        return;
    };
    for (rank, path) in known.suggestions.iter().take(PATH_SUGGESTIONS).enumerate() {
        out.push(Match {
            label: path.clone(),
            detail: String::new(),
            category: "Path".into(),
            shortcut: Vec::new(),
            entry: Entry::Navigate(Location::from_input(path, s.pane().location.native_path())),
            score: 1100 - rank as u32,
        });
    }
}

fn folder_matches(s: &Ui, query: &str) -> Vec<Match> {
    let query = query.trim();
    let needle = query.to_lowercase();
    let mut candidates: Vec<(String, String, &str, Location)> = Vec::new();
    let recent = s.services.state.lock().recent_decoded(RECENT_FOLDERS);
    for location in recent {
        if s.offers(&location) {
            candidates.push((location.title(), located_at(&location), "Recent", location));
        }
    }
    for (label, path) in s.places.iter() {
        candidates.push((
            label.clone(),
            String::new(),
            "Places",
            Location::local(path.clone()),
        ));
    }
    for (label, path) in [
        ("Config", tally_core::config::config_dir()),
        ("State", tally_core::config::state_dir()),
        ("Cache", tally_core::config::cache_dir()),
        ("Root", PathBuf::from("/")),
    ] {
        candidates.push((label.into(), String::new(), "System", Location::local(path)));
    }
    for drive in &s.drives {
        if let Some(mount) = &drive.mountpoint {
            candidates.push((
                drive.name.clone(),
                String::new(),
                "Drives",
                Location::local(mount.clone()),
            ));
        }
    }
    let mut out: Vec<Match> = Vec::new();
    if s.chooser.is_none() {
        let config = s.services.config();
        let plugin_actions = s.services.plugins().all_enabled_actions();
        for action in plugin_actions {
            let score = if query.is_empty() {
                950
            } else {
                tally_core::search::fuzzy_score(&action.label, query)
                    .or_else(|| {
                        tally_core::search::fuzzy_score(&action.plugin_name, query).map(|v| v / 2)
                    })
                    .unwrap_or(0)
            };
            if score > 0 {
                let detail = if action.plugin_name == action.label {
                    String::new()
                } else {
                    action.plugin_name
                };
                out.push(Match {
                    label: action.label,
                    detail,
                    category: "Plugins".into(),
                    shortcut: crate::settings::id_keycaps(&config, &action.full_id),
                    entry: Entry::PluginAction {
                        full_id: action.full_id,
                        icon: action.icon,
                    },
                    score,
                });
            }
        }
    }
    if !query.is_empty() {
        out.push(Match {
            label: query.to_owned(),
            detail: String::new(),
            category: "Open".into(),
            shortcut: Vec::new(),
            entry: Entry::Navigate(Location::from_input(query, s.pane().location.native_path())),
            score: 0,
        });
    }
    out.extend(
        candidates
            .into_iter()
            .filter(|(label, detail, _, _)| {
                needle.is_empty()
                    || label.to_lowercase().contains(&needle)
                    || detail.to_lowercase().contains(&needle)
            })
            .take(FOLDER_LIMIT)
            .map(|(label, detail, category, location)| Match {
                label,
                detail,
                category: category.into(),
                shortcut: Vec::new(),
                entry: Entry::Navigate(location),
                score: 0,
            }),
    );
    push_paths(s, query, &mut out);
    out
}

fn setting_score(item: &SettingItem, words: &[&str], shortcuts: bool) -> Option<u32> {
    if words.is_empty() {
        return None;
    }
    let title = item.title.to_lowercase();
    let description = item.description.to_lowercase();
    if item.tab == KEYBINDS_TAB && !shortcuts {
        return None;
    }
    let in_title = words.iter().all(|w| title.contains(w));
    if in_title {
        let joined = words.join(" ");
        return Some(
            tally_core::search::fuzzy_score(&item.title, &joined)
                .unwrap_or(SETTING_TITLE_FLOOR)
                .max(SETTING_TITLE_FLOOR),
        );
    }
    words
        .iter()
        .all(|w| title.contains(w) || description.contains(w))
        .then_some(SETTING_DESCRIPTION_SCORE)
}

fn push_settings(s: &Ui, query: &str, out: &mut Vec<Match>) {
    let all: Vec<&str> = query.split_whitespace().collect();
    let shortcuts = all.iter().any(|w| {
        SHORTCUT_WORDS
            .iter()
            .any(|sw| sw.starts_with(w) && w.len() >= 3)
    });
    let words: Vec<&str> = if shortcuts {
        all.iter()
            .copied()
            .filter(|w| {
                !SHORTCUT_WORDS
                    .iter()
                    .any(|sw| sw.starts_with(w) && w.len() >= 3)
            })
            .collect()
    } else {
        all
    };
    let words = if words.is_empty() && shortcuts {
        vec![""]
    } else {
        words
    };
    let index = crate::settings::setting_index(s);
    let mut found: Vec<(u32, &SettingItem)> = index
        .iter()
        .filter_map(|item| setting_score(item, &words, shortcuts).map(|score| (score, item)))
        .collect();
    found.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    for (score, item) in found.into_iter().take(SETTING_LIMIT) {
        out.push(Match {
            label: item.title.clone(),
            detail: item.tab_label().to_owned(),
            category: "Settings".into(),
            shortcut: Vec::new(),
            entry: Entry::Setting(item.clone()),
            score,
        });
    }
}

fn plugin_matches(s: &Ui, query: &str) -> Vec<Match> {
    let query = query.trim().to_lowercase();
    let config = s.services.config();
    let mut actions =
        crate::plugins::matching_menu_actions(s, tally_core::plugins::MenuSurface::File);
    let background =
        crate::plugins::matching_menu_actions(s, tally_core::plugins::MenuSurface::Background);
    for item in background {
        if !actions
            .iter()
            .any(|existing| existing.full_id == item.full_id)
        {
            actions.push(item);
        }
    }
    let mut out = Vec::new();
    for action in actions {
        let score = if query.is_empty() {
            1000
        } else {
            tally_core::search::fuzzy_score(&action.label, &query)
                .or_else(|| {
                    tally_core::search::fuzzy_score(&action.plugin_name, &query).map(|v| v / 2)
                })
                .or_else(|| {
                    tally_core::search::fuzzy_score(&action.description, &query).map(|v| v / 3)
                })
                .unwrap_or(0)
        };
        if score > 0 {
            let detail = if action.plugin_name == action.label {
                String::new()
            } else {
                action.plugin_name
            };
            out.push(Match {
                label: action.label,
                detail,
                category: "Plugins".into(),
                shortcut: crate::settings::id_keycaps(&config, &action.full_id),
                entry: Entry::PluginAction {
                    full_id: action.full_id,
                    icon: action.icon,
                },
                score,
            });
        }
    }
    out.sort_by_key(|m| std::cmp::Reverse(m.score));
    if query.is_empty() || "manage plugins".contains(&query) || "plugins".contains(&query) {
        out.push(Match {
            label: "Manage Plugins".into(),
            detail: "Settings".into(),
            category: "Settings".into(),
            shortcut: Vec::new(),
            entry: Entry::Settings(crate::settings::PLUGINS_TAB),
            score: 100,
        });
    }
    out.truncate(MATCH_LIMIT);
    out
}

fn matches(s: &Ui, query: &str, mode: PaletteMode) -> Vec<Match> {
    if mode == PaletteMode::Folders {
        return folder_matches(s, query);
    }
    if mode == PaletteMode::Plugins {
        return plugin_matches(s, query);
    }
    let raw = query.trim().to_owned();
    let query = raw.to_lowercase();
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
        if !command_ready(s, command.id) || (empty && recent.iter().any(|id| id == command.id)) {
            continue;
        }
        let score = if empty {
            1000
        } else {
            tally_core::search::fuzzy_score(actions::command_label(s, command), &query)
                .or_else(|| {
                    tally_core::search::fuzzy_score(command.category, &query).map(|s| s / 2)
                })
                .unwrap_or(0)
        };
        if score > 0 {
            out.push(Match {
                label: actions::command_label(s, command).to_owned(),
                detail: String::new(),
                category: command.category.to_owned(),
                shortcut: crate::settings::command_keycaps(&s.services.config(), command),
                entry: Entry::Command(index),
                score,
            });
        }
    }
    if s.chooser.is_none() {
        let config = s.services.config();
        let plugin_actions = s.services.plugins().all_enabled_actions();
        for action in plugin_actions {
            let score = if query.is_empty() {
                950
            } else {
                tally_core::search::fuzzy_score(&action.label, &query)
                    .or_else(|| {
                        tally_core::search::fuzzy_score(&action.plugin_name, &query).map(|v| v / 2)
                    })
                    .unwrap_or(0)
            };
            if score > 0 {
                let detail = if action.plugin_name == action.label {
                    String::new()
                } else {
                    action.plugin_name
                };
                out.push(Match {
                    label: action.label,
                    detail,
                    category: "Plugins".into(),
                    shortcut: crate::settings::id_keycaps(&config, &action.full_id),
                    entry: Entry::PluginAction {
                        full_id: action.full_id,
                        icon: action.icon,
                    },
                    score,
                });
            }
        }
    }
    if !query.is_empty() {
        push_settings(s, &query, &mut out);
        for (index, (label, _)) in crate::settings::TABS.iter().enumerate() {
            if label.to_lowercase().contains(&query) {
                out.push(Match {
                    label: format!("Settings: {label}"),
                    detail: String::new(),
                    category: "Settings".into(),
                    shortcut: Vec::new(),
                    entry: Entry::Settings(index),
                    score: 900,
                });
            }
        }
    }
    let path = Location::from_input(raw.as_str(), s.pane().location.native_path());
    if !query.is_empty()
        && (query.contains('/')
            || query.starts_with('~')
            || known_paths(s, &raw).is_some_and(|known| known.exists))
    {
        out.push(Match {
            label: format!("Go to {raw}"),
            detail: String::new(),
            category: "Path".into(),
            shortcut: Vec::new(),
            entry: Entry::Navigate(path),
            score: 1200,
        });
    }
    push_paths(s, &raw, &mut out);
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

fn name_match(name: &str, query: &str) -> u8 {
    let name = name.to_lowercase();
    let stem = name.split_once('.').map_or(name.as_str(), |(stem, _)| stem);
    if name == query {
        0
    } else if stem == query {
        1
    } else if name.starts_with(query) {
        2
    } else if name.contains(query) {
        3
    } else {
        LOOSE_MATCH
    }
}

struct SortKeys {
    score: u32,
    grade: u8,
    proximity: u8,
    depth: usize,
    path: PathBuf,
}

pub fn sort_files(files: &mut [FileEntry], query: &str, near: Option<&Path>) {
    let query = query.trim().trim_end_matches('/').to_lowercase();
    let structured = query.contains('/')
        || query.contains(' ')
        || query.contains(':')
        || query.contains('*')
        || query.contains('!');
    let wanted = query.rsplit('/').next().unwrap_or_default();
    let home = Location::home();
    let home = home.native_path();
    let keys: Vec<SortKeys> = files
        .iter()
        .map(|entry| {
            let path = entry.path();
            SortKeys {
                score: entry.score(),
                grade: if structured {
                    0
                } else {
                    name_match(&entry.name, wanted)
                },
                proximity: if structured {
                    0
                } else {
                    proximity(&path, near, home)
                },
                depth: if structured {
                    0
                } else {
                    path.components().count()
                },
                path,
            }
        })
        .collect();
    let mut order: Vec<usize> = (0..files.len()).collect();
    order.sort_by(|&a, &b| {
        let (ka, kb) = (&keys[a], &keys[b]);
        if structured {
            return kb
                .score
                .cmp(&ka.score)
                .then_with(|| tally_core::entry::natural_cmp(&files[a].name, &files[b].name))
                .then_with(|| ka.path.cmp(&kb.path));
        }
        ka.grade
            .cmp(&kb.grade)
            .then_with(|| kb.score.cmp(&ka.score))
            .then_with(|| ka.proximity.cmp(&kb.proximity))
            .then_with(|| ka.depth.cmp(&kb.depth))
            .then_with(|| tally_core::entry::natural_cmp(&files[a].name, &files[b].name))
            .then_with(|| ka.path.cmp(&kb.path))
    });
    let mut position = vec![0usize; files.len()];
    for (new_index, &old_index) in order.iter().enumerate() {
        position[old_index] = new_index;
    }
    for index in 0..files.len() {
        while position[index] != index {
            let target = position[index];
            files.swap(index, target);
            position.swap(index, target);
        }
    }
}

pub fn merge_files(s: &mut Ui, entries: Vec<FileEntry>, near: Option<&Path>) {
    let commands_len = s
        .palette
        .as_ref()
        .map_or(0, |p| matches(s, &p.edit.text, p.mode).len());
    let Some(palette) = s.palette.as_mut() else {
        return;
    };
    let pinned_path = (palette.selected > 0 && palette.selected >= commands_len)
        .then(|| {
            palette
                .files
                .get(palette.selected - commands_len)
                .map(FileEntry::path)
        })
        .flatten();
    let mut positions = HashMap::with_capacity(palette.files.len());
    for (index, entry) in palette.files.iter().enumerate() {
        positions.entry(entry.path()).or_insert(index);
    }
    for entry in entries {
        let path = entry.path();
        if let Some(&index) = positions.get(&path) {
            palette.files[index].set_score(entry.score());
        } else {
            positions.insert(path, palette.files.len());
            palette.files.push(entry);
        }
    }
    sort_files(&mut palette.files, &palette.searched, near);
    palette.files.truncate(STREAM_LIMIT);
    if let Some(path) = pinned_path
        && let Some(pos) = palette.files.iter().position(|item| item.is_at(&path))
    {
        palette.selected = commands_len + pos;
    }
}

fn scope_label(scope: PaletteSearch) -> &'static str {
    match scope {
        PaletteSearch::Folder => "This folder",
        PaletteSearch::Home => "Home",
        PaletteSearch::Computer => "Computer",
    }
}

fn found_label(scope: PaletteSearch) -> &'static str {
    match scope {
        PaletteSearch::Folder => "Found in this folder",
        PaletteSearch::Home => "Found in Home",
        PaletteSearch::Computer => "Found on this computer",
    }
}

fn scope_icon(scope: PaletteSearch) -> &'static rune::Icon {
    match scope {
        PaletteSearch::Home | PaletteSearch::Folder => &crate::lucide::FOLDER,
        PaletteSearch::Computer => &crate::lucide::HARD_DRIVE,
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
    look_up_paths(s);
    let window = s.id;
    let near = s.pane().location.native_path().map(Path::to_path_buf);
    let Some(palette) = s.palette.as_mut() else {
        return;
    };
    let query = palette.edit.text.trim().to_lowercase();
    let scope = palette.scope;
    let searching = palette.mode == PaletteMode::Search;
    palette.generation =
        crate::services::NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let generation = palette.generation;
    palette.files.clear();
    palette.files_done = true;
    palette.files_loading = false;
    palette.searched.clear();
    if !searching || query.chars().count() < 2 {
        s.services.cancel_palette_search(window);
        return;
    }
    let Some(root) = search_root(s, scope) else {
        s.services.cancel_palette_search(window);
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
        rules: tally_core::search::SearchRules::from_config(&s.services.config().search),
    };
    s.services
        .start_palette_search(window, generation, root, query, opts);
}

pub fn open(s: &mut Ui) {
    open_in(s, PaletteMode::Search);
}

pub fn open_folders(s: &mut Ui) {
    open_in(s, PaletteMode::Folders);
}

pub fn open_plugins(s: &mut Ui) {
    open_in(s, PaletteMode::Plugins);
}

pub fn open_in(s: &mut Ui, mode: PaletteMode) {
    if s.palette.is_some() {
        set_mode(s, mode);
        return;
    }
    if let Some(chooser) = s.chooser.as_mut() {
        chooser.open_select = None;
    }
    let scope = s.services.config().general.palette_search;
    s.palette = Some(PaletteState::new(scope, mode));
    if let Some(root) = search_root(s, scope) {
        s.services.prewarm_palette_index(root);
    }
}

pub fn set_mode(s: &mut Ui, mode: PaletteMode) {
    let Some(palette) = s.palette.as_mut() else {
        return;
    };
    if palette.mode == mode {
        return;
    }
    palette.mode = mode;
    palette.selected = 0;
    restart_files(s);
}

pub fn close(s: &mut Ui, _tx: &mut Tx) {
    s.services.cancel_palette_search(s.id);
    s.services.rest_palette_indexes();
    s.palette = None;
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

fn run_file(s: &mut Ui, tx: &mut Tx, path: PathBuf) {
    let query = s
        .palette
        .as_ref()
        .map(|p| p.searched.clone())
        .unwrap_or_default();
    if !query.is_empty() {
        s.services.track_choice(&query, &path);
    }
    close(s, tx);
    actions::go_to_entry(s, &path);
}

fn drag_source(backing: Color, path: PathBuf) -> impl Fn(&Ui) -> Option<rune::DragItem> {
    move |_: &Ui| {
        Some(
            rune::DragItem::new()
                .file(&path)
                .within_app()
                .allow_move()
                .opaque(backing),
        )
    }
}

fn close_on_drag(s: &mut Ui, _: &mut Tx) {
    s.services.cancel_palette_search(s.id);
    s.services.rest_palette_indexes();
    s.palette = None;
}

pub fn view(s: &Ui, cx: &mut Cx<Ui>, layer: &mut Vec<El>, palette: &PaletteState) {
    let k = crate::view::kit_for(s, cx);
    let matches = matches(s, &palette.edit.text, palette.mode);
    let files = files(palette);
    let count = matches.len() + files.len();
    let selected = palette.selected.min(count.saturating_sub(1));
    let width = PANEL_WIDTH.min(s.window_size[0] - 32.0);
    let max_h = PANEL_MAX_HEIGHT.min(s.window_size[1] - 48.0);
    let searching = palette.mode == PaletteMode::Search;
    let show_plugins = palette.mode == PaletteMode::Plugins
        || (s.chooser.is_none() && s.services.plugins().has_any_enabled_actions());
    let visible_modes = if show_plugins {
        &MODES[..]
    } else {
        &MODES[..2]
    };
    let labels: Vec<&str> = visible_modes.iter().map(|m| m.1).collect();
    let mut tabs = SegmentedControl::new(&labels, Some(palette.mode.index()))
        .as_tabs()
        .width(Some(if show_plugins {
            MODE_TABS_WIDE
        } else {
            MODE_TABS_WIDTH
        }));
    for (i, mode) in visible_modes.iter().enumerate() {
        if let Some(shortcut) = crate::menus::command_shortcut(s, mode.2) {
            tabs = tabs.shortcut(i, shortcut);
        }
    }
    let tabs = tabs
        .on_pick(|s: &mut Ui, index, tx: &mut Tx| {
            set_mode(s, MODES[index].0);
            tx.focus("palette-input", false);
        })
        .build(k);
    let scope = row()
        .h(SCOPE_HEIGHT)
        .px(8.0)
        .gap(6.0)
        .items_center()
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .on_press(|s: &mut Ui, tx: &mut Tx| {
            cycle_scope(s);
            tx.focus("palette-input", false);
        })
        .help(format!(
            "Search files from {} · click or Shift+Tab to change",
            scope_label(palette.scope)
        ))
        .child(icon(scope_icon(palette.scope), 14.0).color(k.c.text_muted))
        .child(
            text(scope_label(palette.scope))
                .font(k.ty.text_xsmall)
                .color(k.c.text_muted),
        )
        .child(icon(&crate::lucide::CHEVRONS_UP_DOWN, 12.0).color(k.c.icon_faint));
    let mut field = TextInput::new(&palette.edit)
        .plain()
        .width(None)
        .height(38.0)
        .label(match palette.mode {
            PaletteMode::Search => "Search commands, folders, and files",
            PaletteMode::Folders => "Search folders",
            PaletteMode::Plugins => "Search plugin and script actions",
        })
        .autofocus()
        .leading_icon(&crate::lucide::SEARCH)
        .placeholder(palette.mode.placeholder(width));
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
        .on_edit(|s: &mut Ui| match s.palette.as_mut() {
            Some(owner) => &mut owner.edit,
            None => stray(&mut s.stray),
        })
        .on_change(|s: &mut Ui, _| query_changed(s))
        .on_submit(|s: &mut Ui, tx: &mut Tx| run_selected(s, tx))
        .on_key(|s: &mut Ui, ev, tx: &mut Tx| palette_key(s, ev, tx))
        .build(k)
        .key("palette-input");
    let head = row()
        .w_full()
        .px(6.0)
        .pt(6.0)
        .gap(8.0)
        .items_center()
        .child(input.grow(1.0))
        .child(tabs);
    let head = if searching { head.child(scope) } else { head };
    let mut list = col()
        .w_full()
        .pl(LIST_PAD_LEADING)
        .pr(LIST_PAD_TRAILING)
        .pb(LIST_PAD_BOTTOM)
        .gap(1.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .max_h((max_h - HEAD_HEIGHT - FOOTER_HEIGHT).max(120.0));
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
        let dragged = match &item.entry {
            Entry::Navigate(Location::Local(path)) => Some(path.clone()),
            _ => None,
        };
        let mode = palette.mode;
        let row = row()
            .key(format!("palette-row-{index}"))
            .w_full()
            .h(ROW_HEIGHT)
            .px(8.0)
            .gap(8.0)
            .items_center()
            .radius(k.radius.md)
            .fill(if active {
                crate::shade::active_row(k)
            } else {
                Color::TRANSPARENT
            })
            .on_press({
                let query = palette.edit.text.clone();
                move |s: &mut Ui, tx: &mut Tx| run_match(s, tx, &query, mode, index)
            })
            .child(match match_icon(item) {
                Some(shown) => icon(shown, ROW_ICON).color(k.c.icon_muted),
                None => el().size(ROW_ICON, ROW_ICON),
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
                    .color(if matches!(item.entry, Entry::Setting(_)) {
                        k.c.text_muted
                    } else {
                        k.c.text_faint
                    })
                    .grow(1.0)
                    .truncate(),
            )
            .child(shortcut_chips(k, &item.shortcut));
        let row = match dragged {
            Some(path) => row
                .drag_out(drag_source(k.c.bg_base, path))
                .on_drag_start(close_on_drag),
            None => row,
        };
        list = list.child(row);
    }
    if !files.is_empty() || palette.files_loading {
        list = list.child(section(
            k,
            "palette-section-files".into(),
            found_label(palette.scope).into(),
        ));
    }
    for (offset, entry) in files.iter().enumerate() {
        let index = matches.len() + offset;
        let active = index == selected;
        let parent = entry
            .path()
            .parent()
            .map(tally_core::location::display_local)
            .unwrap_or_default();
        let path = entry.path();
        let file_row = row()
            .key(file_key(entry))
            .w_full()
            .h(ROW_HEIGHT)
            .px(8.0)
            .gap(8.0)
            .items_center()
            .radius(k.radius.md)
            .fill(if active {
                crate::shade::active_row(k)
            } else {
                Color::TRANSPARENT
            })
            .drag_out(drag_source(k.c.bg_base, path.clone()))
            .on_drag_start(close_on_drag)
            .on_press(move |s: &mut Ui, tx: &mut Tx| run_file(s, tx, path.clone()))
            .child(crate::browser::entry_icon(s, entry, ROW_ICON, false))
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
            );
        list = list.child(file_row);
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
        .child(headless::Dialog::focus_shield())
        .child(head)
        .child(el().w_full().h(1.0).fill(k.c.border_muted))
        .child(
            list.key(LIST_KEY)
                .scroll_bar_styled(rune_kit::ScrollBarStyle::from_kit(k).always_visible()),
        )
        .child(footer(
            k,
            width >= k.text_size(FOOTER_FULL_WIDTH),
            palette.mode,
            match matches.get(selected) {
                Some(Match {
                    entry: Entry::Command(_) | Entry::PluginAction { .. },
                    ..
                }) => "Run",
                _ => "Open",
            },
        ));
    let panel = crate::depth::raised(k, body.radius(12.0).clip_rounded(12.0).fill(k.c.bg_base));
    let x = ((s.window_size[0] - width) / 2.0).max(8.0);
    let y = ((s.window_size[1] - max_h) / 2.0).max(24.0);
    headless::Dialog::new("palette")
        .open(true)
        .modal(true)
        .label("Command Palette")
        .scrim(el().fill(k.c.scrim).transition(rune::Transition::none()))
        .layer_box(
            col()
                .transition(rune::Transition::none())
                .instant_entrances(),
        )
        .content(
            k.elevate(panel, &k.elevation.overlay)
                .absolute(x, y)
                .transition(rune::Transition::none()),
        )
        .on_close_tx(close)
        .build(layer);
}

fn footer(k: &Kit, roomy: bool, mode: PaletteMode, enter: &str) -> El {
    let hint = |keys: &[&str], label: &str| {
        row()
            .gap(4.0)
            .items_center()
            .children(
                keys.iter()
                    .map(|key| crate::keycaps::cap(k, key, crate::keycaps::KeySize::Small, false)),
            )
            .child(
                text(label.to_owned())
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_muted),
            )
    };
    let switch = match mode {
        PaletteMode::Search => "Folders",
        PaletteMode::Folders => "All",
        PaletteMode::Plugins => "All",
    };
    row()
        .key("palette-footer")
        .w_full()
        .h(FOOTER_HEIGHT)
        .px(12.0)
        .gap(16.0)
        .items_center()
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_muted)
        .fill(k.c.bg_deep.mix(k.c.bg_base, 0.5))
        .children(roomy.then(|| hint(&["↑", "↓"], "Navigate")))
        .child(hint(&["Return"], enter))
        .child(hint(&["Tab"], switch))
        .child(el().grow(1.0))
        .child(hint(&["Esc"], "Close"))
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
    matches(s, &palette.edit.text, palette.mode).len() + files(palette).len()
}

fn file_key(entry: &tally_core::Entry) -> String {
    format!("palette-file-{}", entry.path().display())
}

fn show_selected(s: &Ui, tx: &mut Tx) {
    let Some(palette) = &s.palette else { return };
    let at = palette.selected;
    if at == 0 {
        return tx.scroll_to_y(LIST_KEY, 0.0);
    }
    let commands = matches(s, &palette.edit.text, palette.mode).len();
    let key = match at.checked_sub(commands) {
        None => format!("palette-row-{at}"),
        Some(place) => match files(palette).get(place) {
            Some(entry) => file_key(entry),
            None => return,
        },
    };
    tx.scroll_into_view_in(LIST_KEY, key);
}

fn palette_key(s: &mut Ui, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let count = if ev.key == Key::Down { total(s) } else { 0 };
    let Some(palette) = s.palette.as_mut() else {
        return false;
    };
    match &ev.key {
        Key::Down => {
            palette.selected = (palette.selected + 1).min(count.saturating_sub(1));
            show_selected(s, tx);
            true
        }
        Key::Up => {
            palette.selected = palette.selected.saturating_sub(1);
            show_selected(s, tx);
            true
        }
        Key::Escape => {
            close(s, tx);
            true
        }
        Key::Tab => {
            if ev.mods.shift {
                cycle_scope(s);
            } else {
                let show_plugins = palette.mode == PaletteMode::Plugins
                    || (s.chooser.is_none() && s.services.plugins().has_any_enabled_actions());
                let next = palette.mode.next(show_plugins);
                set_mode(s, next);
            }
            true
        }
        _ => false,
    }
}

fn run_selected(s: &mut Ui, tx: &mut Tx) {
    let Some(palette) = &s.palette else { return };
    let query = palette.edit.text.clone();
    let selected = palette.selected;
    let mode = palette.mode;
    run_match(s, tx, &query, mode, selected);
}

fn run_match(s: &mut Ui, tx: &mut Tx, query: &str, mode: PaletteMode, index: usize) {
    let matches = matches(s, query, mode);
    if index >= matches.len() {
        let files = s.palette.as_ref().map(files).unwrap_or_default();
        if let Some(entry) = files.get(index - matches.len()) {
            let path = entry.path();
            run_file(s, tx, path);
        }
        return;
    }
    let item = &matches[index];
    let entry = &item.entry;
    let action = match entry {
        Entry::Command(i) => Some(COMMANDS[*i].id.to_owned()),
        Entry::PluginAction { full_id, .. } => Some(full_id.clone()),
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
    let setting = match entry {
        Entry::Setting(item) => Some(item.clone()),
        _ => None,
    };
    close(s, tx);
    if let Some(id) = action {
        actions::run_command(s, &id);
    } else if let Some(location) = location {
        s.navigate(location);
    } else if let Some(tab) = settings {
        actions::show_settings(s, Some(tab));
    } else if let Some(item) = setting {
        crate::settings::reveal(s, &item, tx);
    }
}

pub fn command_ready(s: &Ui, id: &str) -> bool {
    let pane = s.pane();
    match id {
        "back" => pane.history_index > 0,
        "forward" => pane.history_index + 1 < pane.history.len(),
        "pin" => actions::folder_to_pin(s).is_some(),
        "open" => !pane.location.is_trash(),
        "move-to" => !pane.selection.is_empty() && actions::command_allowed(s, id),
        "extract-here" | "extract-to" => {
            actions::command_allowed(s, id)
                && (pane.location.is_archive()
                    || (!pane.selection.is_empty()
                        && pane.cursor_entry().is_some_and(|entry| {
                            tally_core::archive::format_for(&entry.path()).is_some()
                        })))
        }
        _ => actions::command_allowed(s, id),
    }
}

fn shortcut_chips(k: &Kit, shortcut: &[String]) -> El {
    row().gap(3.0).items_center().children(
        shortcut
            .iter()
            .map(|part| crate::keycaps::cap(k, part, crate::keycaps::KeySize::Small, false)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::tests::Fixture;
    use rune::Mods;

    fn entry(path: PathBuf, score: u32) -> FileEntry {
        let entry = FileEntry::from_path(path, false);
        entry.set_score(score);
        entry
    }

    fn reference_sort_files(files: &mut [FileEntry], query: &str, near: Option<&Path>) {
        let query = query.trim().trim_end_matches('/').to_lowercase();
        let structured = query.contains('/')
            || query.contains(' ')
            || query.contains(':')
            || query.contains('*')
            || query.contains('!');
        let wanted = query.rsplit('/').next().unwrap_or_default();
        let home = Location::home();
        let home = home.native_path();
        files.sort_by(|a, b| {
            if structured {
                return b
                    .score()
                    .cmp(&a.score())
                    .then_with(|| tally_core::entry::natural_cmp(&a.name, &b.name))
                    .then_with(|| a.path().cmp(&b.path()));
            }
            let grade = name_match(&a.name, wanted);
            grade
                .cmp(&name_match(&b.name, wanted))
                .then_with(|| b.score().cmp(&a.score()))
                .then_with(|| {
                    proximity(&a.path(), near, home).cmp(&proximity(&b.path(), near, home))
                })
                .then_with(|| {
                    a.path()
                        .components()
                        .count()
                        .cmp(&b.path().components().count())
                })
                .then_with(|| tally_core::entry::natural_cmp(&a.name, &b.name))
                .then_with(|| a.path().cmp(&b.path()))
        });
    }

    fn reference_merge_files(
        files: &mut Vec<FileEntry>,
        entries: Vec<FileEntry>,
        query: &str,
        near: Option<&Path>,
    ) {
        for entry in entries {
            let path = entry.path();
            if let Some(existing) = files.iter_mut().find(|item| item.path() == path) {
                existing.set_score(entry.score());
            } else {
                files.push(entry);
            }
        }
        reference_sort_files(files, query, near);
        files.truncate(STREAM_LIMIT);
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut value = self.0;
            value ^= value << 13;
            value ^= value >> 7;
            value ^= value << 17;
            self.0 = value;
            value
        }

        fn below(&mut self, limit: usize) -> usize {
            (self.next() % limit as u64) as usize
        }
    }

    #[test]
    fn randomized_merges_and_sorts_match_reference() {
        crate::isolated_test::run(
            "palette::tests::randomized_merges_and_sorts_match_reference",
            || {
                let mut names: Vec<String> = [
                    "Alpha.txt",
                    "alpha.txt",
                    "ALPHA.TXT",
                    "Report 10.txt",
                    "Report 2.txt",
                    "report-10.txt",
                    "report-2.txt",
                    "report-a.txt",
                    "report:final.txt",
                    "report!2.txt",
                    "Café.txt",
                    "café.txt",
                    "CAFÉ.txt",
                    "Résumé.md",
                    "résumé.md",
                    "日本語.txt",
                    "日本語 2.txt",
                    "Ωmega.txt",
                    "omega.txt",
                    "zeta.txt",
                    "Zeta.TXT",
                    "beta.txt",
                    "Beta.txt",
                    "a.b.c",
                    "A.B.C",
                    "folder-report.txt",
                    "report.txt",
                    "report.md",
                    "annual-report.pdf",
                    "Report.Old.txt",
                ]
                .iter()
                .map(|name| name.to_string())
                .collect();
                for index in 0..40 {
                    names.push(format!("item-{index:02}.txt"));
                }
                let refs: Vec<&str> = names.iter().map(String::as_str).collect();
                let mut f = Fixture::new(&refs);
                let entries: Vec<FileEntry> = names
                    .iter()
                    .enumerate()
                    .map(|(index, name)| {
                        let file = FileEntry::from_path(f.path(name), false);
                        file.set_score(((index * 53) % 1_000) as u32);
                        file
                    })
                    .collect();
                let queries = [
                    "report",
                    "REPORT",
                    "rep",
                    "report *.txt",
                    "folder/report",
                    "report:final",
                    "report!2",
                    "café",
                    "CAFÉ",
                    "日本",
                    "item-1",
                    "item-10",
                    "zeta",
                    "a",
                    "nomatch",
                    "é",
                ];
                let root = f.dir.path().to_path_buf();
                let mut rng = Rng(0x1234_5678_9abc_def0);
                for trial in 0..120 {
                    let count = 1 + rng.below(60);
                    let mut actual: Vec<FileEntry> = (0..count)
                        .map(|_| {
                            let file = entries[rng.below(entries.len())].clone();
                            file.set_score(rng.below(500) as u32);
                            file
                        })
                        .collect();
                    let query = queries[rng.below(queries.len())];
                    let near = (trial % 2 == 0).then_some(root.as_path());
                    let mut expected = actual.clone();
                    reference_sort_files(&mut expected, query, near);
                    sort_files(&mut actual, query, near);
                    assert_eq!(actual.len(), expected.len());
                    for (got, want) in actual.iter().zip(&expected) {
                        assert_eq!(got.path(), want.path(), "trial {trial} query {query:?}");
                        assert_eq!(got.score(), want.score());
                        assert_eq!(got.name, want.name);
                    }
                }
                for (trial, query) in queries.iter().enumerate() {
                    let near = (trial % 2 == 0).then_some(root.as_path());
                    f.rt.update(|s, _| {
                        let mut palette =
                            PaletteState::new(PaletteSearch::Folder, PaletteMode::Search);
                        palette.edit.replace_text(*query);
                        palette.searched = (*query).into();
                        s.palette = Some(palette);
                    });
                    let mut model = Vec::new();
                    for batch_index in 0..6 {
                        let len = rng.below(80);
                        let batch: Vec<FileEntry> = (0..len)
                            .map(|_| {
                                let file = entries[rng.below(entries.len())].clone();
                                file.set_score(rng.below(300) as u32);
                                file
                            })
                            .collect();
                        let model_batch = batch.clone();
                        f.rt.update(|s, _| merge_files(s, batch, near));
                        reference_merge_files(&mut model, model_batch, query, near);
                        let actual = &f.rt.state.palette.as_ref().unwrap().files;
                        assert_eq!(actual.len(), model.len());
                        assert!(actual.len() <= STREAM_LIMIT);
                        for (got, want) in actual.iter().zip(&model) {
                            assert_eq!(
                                got.path(),
                                want.path(),
                                "query {query:?} batch {batch_index}"
                            );
                            assert_eq!(got.score(), want.score());
                            assert_eq!(got.name, want.name);
                        }
                    }
                }
            },
        );
    }

    #[test]
    fn streaming_merges_dedupe_duplicates_and_refresh_scores() {
        crate::isolated_test::run(
            "palette::tests::streaming_merges_dedupe_duplicates_and_refresh_scores",
            || {
                let mut f = Fixture::new(&["alpha.txt", "beta.txt", "gamma.txt", "delta.txt"]);
                let alpha = f.path("alpha.txt");
                let beta = f.path("beta.txt");
                let gamma = f.path("gamma.txt");
                let delta = f.path("delta.txt");
                let first = vec![
                    entry(alpha.clone(), 10),
                    entry(alpha.clone(), 15),
                    entry(beta.clone(), 5),
                ];
                let second = vec![
                    entry(beta.clone(), 20),
                    entry(gamma.clone(), 7),
                    entry(delta.clone(), 3),
                    entry(alpha.clone(), 12),
                ];
                f.rt.update(|s, _| {
                    let mut palette = PaletteState::new(PaletteSearch::Folder, PaletteMode::Search);
                    palette.edit.replace_text("a");
                    palette.searched = "a".into();
                    s.palette = Some(palette);
                    merge_files(s, first, None);
                    merge_files(s, second, None);
                });
                let files = &f.rt.state.palette.as_ref().unwrap().files;
                assert_eq!(files.len(), 4);
                let score = |path: &Path| {
                    files
                        .iter()
                        .find(|item| item.is_at(path))
                        .map(FileEntry::score)
                };
                assert_eq!(score(&alpha), Some(12));
                assert_eq!(score(&beta), Some(20));
                assert_eq!(score(&gamma), Some(7));
                assert_eq!(score(&delta), Some(3));
                let unique: std::collections::HashSet<PathBuf> =
                    files.iter().map(FileEntry::path).collect();
                assert_eq!(unique.len(), 4);
            },
        );
    }

    #[test]
    fn structured_queries_rank_by_score_before_natural_names() {
        let dir = tempfile::tempdir().unwrap();
        let paths = [
            ("report-a.txt", 10),
            ("report-2.txt", 10),
            ("report-10.txt", 25),
        ];
        let mut files: Vec<FileEntry> = paths
            .iter()
            .map(|(name, score)| {
                let path = dir.path().join(name);
                std::fs::write(&path, "x").unwrap();
                entry(path, *score)
            })
            .collect();
        sort_files(&mut files, "report *.txt", Some(dir.path()));
        let names: Vec<&str> = files.iter().map(|item| item.name.as_ref()).collect();
        assert_eq!(names, ["report-10.txt", "report-2.txt", "report-a.txt"]);
    }
    #[test]
    fn switching_palette_modes_respects_cleared_and_reassigned_keys() {
        crate::isolated_test::run(
            "palette::tests::switching_palette_modes_respects_cleared_and_reassigned_keys",
            || {
                let mut f = Fixture::new(&["file"]);
                f.rt.state.services.update_config(|config| {
                    config.keybinds.insert("palette".into(), vec![]);
                    config.keybinds.insert("goto".into(), vec!["Ctrl+J".into()]);
                });
                f.set(open);
                f.type_text("file");
                let ctrl = Mods {
                    ctrl: true,
                    ..Default::default()
                };
                f.press_with(
                    Key::Command('p'),
                    Mods {
                        shift: true,
                        ..ctrl
                    },
                );
                assert!(f.rt.state.palette.as_ref().unwrap().mode == PaletteMode::Search);
                f.press_with(Key::Command('j'), ctrl);
                assert!(f.rt.state.palette.as_ref().unwrap().mode == PaletteMode::Folders);
                f.press_with(Key::Command('p'), ctrl);
                let palette = f.rt.state.palette.as_ref().unwrap();
                assert!(palette.mode == PaletteMode::Folders);
                assert_eq!(palette.edit.text, "file");
            },
        );
    }
}
