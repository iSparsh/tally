use std::sync::atomic::Ordering;

use rune::{Key, KeyEvent, Tx};
use tally_core::config::TypingMode;
use tally_core::entry::SortKey;
use tally_core::location::Location;

use crate::actions;
use crate::state::{CursorMove, FocusArea, Pane, Ui};

const MAX_COUNT: usize = 9999;
const SPACE: &str = "Space";

#[derive(Clone, Copy)]
pub enum Action {
    Down,
    Up,
    First,
    Last,
    Count,
    HalfDown,
    HalfUp,
    Parent,
    Enter,
    Back,
    Forward,
    Open,
    Range,
    Invert,
    Copy,
    Cut,
    Paste,
    Trash,
    Delete,
    Rename,
    Undo,
    Filter,
    Search,
    NextMatch,
    PreviousMatch,
    NewTab,
    CloseTab,
    PreviousTab,
    NextTab,
    TabLeft,
    TabRight,
    Hidden,
    Sort(SortKey),
    Reverse,
    Home,
    TrashFolder,
    GoTo,
    Location,
    Help,
}

pub struct Binding {
    pub keys: &'static [&'static str],
    pub does: &'static str,
    hint: &'static str,
    action: Action,
    picker: bool,
}

impl Binding {
    const fn new(keys: &'static [&'static str], does: &'static str, action: Action) -> Binding {
        Binding {
            keys,
            does,
            hint: does,
            action,
            picker: true,
        }
    }

    const fn hint(mut self, hint: &'static str) -> Binding {
        self.hint = hint;
        self
    }

    const fn not_in_picker(mut self) -> Binding {
        self.picker = false;
        self
    }
}

use Action as A;
use Binding as B;

pub static BINDINGS: &[Binding] = &[
    B::new(&["j"], "Move down", A::Down),
    B::new(&["k"], "Move up", A::Up),
    B::new(&["g g"], "Go to the first item", A::First).hint("First"),
    B::new(&["G"], "Go to the last item", A::Last),
    B::new(&["1-9"], "Repeat a move, as in 5 j", A::Count),
    B::new(&["Ctrl+D"], "Move half a page down", A::HalfDown),
    B::new(&["Ctrl+U"], "Move half a page up", A::HalfUp),
    B::new(&["h"], "Go to the parent folder", A::Parent),
    B::new(&["l"], "Enter the folder", A::Enter),
    B::new(&["H"], "Go back", A::Back),
    B::new(&["L"], "Go forward", A::Forward),
    B::new(&["o"], "Open", A::Open),
    B::new(&["v"], "Start or stop selecting a range", A::Range),
    B::new(&["V"], "Invert the selection", A::Invert),
    B::new(&["y"], "Copy", A::Copy),
    B::new(&["x"], "Cut", A::Cut).not_in_picker(),
    B::new(&["p"], "Paste", A::Paste).not_in_picker(),
    B::new(&["d"], "Move to Trash", A::Trash).not_in_picker(),
    B::new(&["D"], "Delete permanently", A::Delete).not_in_picker(),
    B::new(&["r"], "Rename", A::Rename).not_in_picker(),
    B::new(&["u"], "Undo", A::Undo).not_in_picker(),
    B::new(&["/"], "Filter this folder", A::Filter),
    B::new(&["f", "s"], "Search this folder and below", A::Search),
    B::new(&["n"], "Next match", A::NextMatch),
    B::new(&["N"], "Previous match", A::PreviousMatch),
    B::new(&["t t"], "Open a new tab", A::NewTab)
        .hint("New tab")
        .not_in_picker(),
    B::new(&["w"], "Close the tab", A::CloseTab).not_in_picker(),
    B::new(&["["], "Previous tab", A::PreviousTab).not_in_picker(),
    B::new(&["]"], "Next tab", A::NextTab).not_in_picker(),
    B::new(&["{"], "Move the tab left", A::TabLeft).not_in_picker(),
    B::new(&["}"], "Move the tab right", A::TabRight).not_in_picker(),
    B::new(&["."], "Show or hide hidden files", A::Hidden),
    B::new(&[", a"], "Sort by name", A::Sort(SortKey::Name)).hint("Name"),
    B::new(
        &[", m"],
        "Sort by date modified",
        A::Sort(SortKey::Modified),
    )
    .hint("Modified"),
    B::new(&[", s"], "Sort by size", A::Sort(SortKey::Size)).hint("Size"),
    B::new(&[", t"], "Sort by type", A::Sort(SortKey::Type)).hint("Type"),
    B::new(&[", c"], "Sort by date created", A::Sort(SortKey::Created)).hint("Created"),
    B::new(&[", r"], "Reverse the sort order", A::Reverse).hint("Reverse"),
    B::new(&["g h"], "Go to Home", A::Home).hint("Home"),
    B::new(&["g t"], "Go to Trash", A::TrashFolder)
        .hint("Trash")
        .not_in_picker(),
    B::new(&["g Space"], "Go to a folder", A::GoTo).hint("Folder"),
    B::new(&[":"], "Type a location", A::Location),
    B::new(&["?"], "Show keyboard shortcuts", A::Help).not_in_picker(),
];

#[derive(Clone, Copy, Default)]
pub struct Waiting {
    count: Option<usize>,
    prefix: Option<&'static str>,
}

impl Waiting {
    fn is_empty(&self) -> bool {
        self.count.is_none() && self.prefix.is_none()
    }
}

#[derive(Default)]
pub struct State {
    pub waiting: Waiting,
    range: Option<(u64, Location)>,
}

impl State {
    pub fn leave_folder(&mut self) {
        self.range = None;
    }
}

fn enabled(s: &Ui) -> bool {
    s.services.config().general.vim_keys
}

fn selecting_in(s: &Ui, pane: &Pane) -> bool {
    enabled(s)
        && s.vim
            .range
            .as_ref()
            .is_some_and(|(id, location)| *id == pane.id && *location == pane.location)
}

fn has_keyboard(s: &Ui, tx: &Tx) -> bool {
    s.focus == FocusArea::View
        && super::returns_to_pane(s)
        && !s.overlay_open()
        && s.field_menu.is_none()
        && s.chooser.as_ref().is_none_or(|c| c.open_select.is_none())
        && tx
            .focused()
            .is_none_or(|key| key != crate::view::CHOOSER_NAME_KEY)
        && !super::on_any_control(s, tx)
}

pub fn how(s: &mut Ui, wanted: CursorMove) -> CursorMove {
    if wanted == CursorMove::Focus || !selecting_in(s, s.pane()) {
        return wanted;
    }
    s.pane_mut().drop_selection();
    CursorMove::Extend
}

pub fn escape(s: &mut Ui, tx: &Tx, waiting: Waiting) -> bool {
    if !enabled(s) || !has_keyboard(s, tx) {
        return false;
    }
    if !waiting.is_empty() {
        return true;
    }
    if !selecting_in(s, s.pane()) {
        return false;
    }
    stop_range(s);
    true
}

fn stop_range(s: &mut Ui) {
    s.vim.range = None;
    if let Some(cursor) = s.pane().cursor.clone() {
        s.pane_mut().select_only(cursor);
    }
}

fn token(ev: &KeyEvent) -> Option<String> {
    let mods = ev.mods;
    if mods.alt || mods.logo {
        return None;
    }
    match &ev.key {
        Key::Text(t) if !mods.ctrl && !mods.cmd => Some(if t == " " {
            SPACE.to_owned()
        } else {
            t.clone()
        }),
        Key::Command(c) if mods.ctrl && !mods.shift => {
            Some(format!("Ctrl+{}", c.to_ascii_uppercase()))
        }
        _ => None,
    }
}

fn binding(typed: &str) -> Option<&'static Binding> {
    BINDINGS.iter().find(|b| b.keys.contains(&typed))
}

fn followers(prefix: &str) -> impl Iterator<Item = (&'static str, &'static Binding)> {
    BINDINGS.iter().flat_map(move |b| {
        b.keys.iter().filter_map(move |keys| {
            let (first, second) = keys.split_once(' ')?;
            (first == prefix).then_some((second, b))
        })
    })
}

fn prefix(typed: &str) -> Option<&'static str> {
    BINDINGS.iter().flat_map(|b| b.keys).find_map(|keys| {
        let (first, _) = keys.split_once(' ')?;
        (first == typed).then_some(first)
    })
}

pub fn key(s: &mut Ui, ev: &KeyEvent, tx: &mut Tx, waiting: Waiting) -> Option<bool> {
    if !enabled(s) {
        return None;
    }
    let typed = token(ev)?;
    let text = matches!(ev.key, Key::Text(_));
    if !has_keyboard(s, tx) {
        return (super::on_any_control(s, tx) && text && typed != SPACE).then_some(false);
    }
    if let Some(first) = waiting.prefix {
        if let Some(found) = binding(&format!("{first} {typed}")) {
            run(s, found, waiting.count, tx);
        }
        return Some(true);
    }
    let digit = typed
        .parse::<usize>()
        .ok()
        .filter(|n| typed.len() == 1 && (*n > 0 || waiting.count.is_some()));
    if let Some(digit) = digit {
        let count = waiting.count.unwrap_or(0) * 10 + digit;
        s.vim.waiting.count = Some(count.min(MAX_COUNT));
        return Some(true);
    }
    if let Some(first) = prefix(&typed) {
        s.vim.waiting = Waiting {
            count: waiting.count,
            prefix: Some(first),
        };
        return Some(true);
    }
    match binding(&typed) {
        Some(found) => {
            run(s, found, waiting.count, tx);
            Some(true)
        }
        None => (text && typed != SPACE).then_some(true),
    }
}

fn run(s: &mut Ui, binding: &Binding, count: Option<usize>, tx: &mut Tx) {
    if s.chooser.is_some() && !binding.picker {
        return;
    }
    let times = count.unwrap_or(1) as isize;
    match binding.action {
        A::Down => lines(s, times),
        A::Up => lines(s, -times),
        A::First => place(s, count.map_or(0, |n| n - 1)),
        A::Last => place(s, count.map_or(usize::MAX, |n| n - 1)),
        A::HalfDown => lines(s, times * half_page(s)),
        A::HalfUp => lines(s, -times * half_page(s)),
        A::Count => {}
        A::Parent => {
            s.vim.range = None;
            if s.pane().layout() == tally_core::config::ViewMode::Miller {
                actions::miller_left(s);
            } else {
                s.go_up();
            }
        }
        A::Enter => {
            s.vim.range = None;
            enter_folder(s);
        }
        A::Back => s.go_back(),
        A::Forward => s.go_forward(),
        A::Open => super::open_cursor(s, Default::default()),
        A::Range => {
            if selecting_in(s, s.pane()) {
                stop_range(s);
            } else if let Some(cursor) = s.pane().cursor.clone() {
                s.pane_mut().select_only(cursor);
                s.vim.range = Some((s.pane().id, s.pane().location.clone()));
            }
        }
        A::Invert => {
            s.vim.range = None;
            s.pane_mut().invert_selection();
        }
        A::Copy | A::Cut => {
            s.vim.range = None;
            actions::copy_selection_tx(s, matches!(binding.action, A::Cut), tx);
        }
        A::Paste => {
            s.vim.range = None;
            crate::clipboard::paste(s, tx);
        }
        A::Trash => {
            s.vim.range = None;
            actions::trash_selection(s);
        }
        A::Delete => {
            s.vim.range = None;
            actions::delete_selection(s);
        }
        A::Rename => {
            s.vim.range = None;
            actions::start_rename(s);
        }
        A::Undo => actions::run_command(s, "undo"),
        A::Filter => {
            actions::clear_search(s);
            open_search(s, TypingMode::Filter);
        }
        A::Search => open_search(s, TypingMode::Search),
        A::NextMatch => step_match(s, times),
        A::PreviousMatch => step_match(s, -times),
        A::NewTab => actions::run_command(s, "new-tab"),
        A::CloseTab => actions::run_command(s, "close-tab"),
        A::PreviousTab => actions::run_command(s, "previous-tab"),
        A::NextTab => actions::run_command(s, "next-tab"),
        A::TabLeft => {
            if let Some(to) = s.active_tab.checked_sub(1) {
                s.move_tab(s.active_tab, to);
            }
        }
        A::TabRight => s.move_tab(s.active_tab, s.active_tab + 1),
        A::Hidden => actions::toggle_hidden(s),
        A::Sort(key) => actions::sort_by(s, key),
        A::Reverse => {
            if let Some(sort) = s.pane().sorting() {
                actions::sort_by(s, sort.key);
            }
        }
        A::Home => actions::go_home(s),
        A::TrashFolder => s.navigate(Location::Trash),
        A::GoTo => crate::palette::open_folders(s),
        A::Location => super::edit_location(s),
        A::Help => actions::show_settings(s, Some(crate::settings::SHORTCUTS_TAB)),
    }
}

fn lines(s: &mut Ui, count: isize) {
    let step = super::line_step(s, count);
    let how = how(s, CursorMove::Select);
    s.pane_mut().move_cursor(step, how);
}

fn place(s: &mut Ui, place: usize) {
    let how = how(s, CursorMove::Select);
    s.pane_mut().move_cursor_to(place, how);
}

fn half_page(s: &Ui) -> isize {
    (s.pane().page_lines.load(Ordering::Relaxed) / 2).max(1) as isize
}

fn enter_folder(s: &mut Ui) {
    if s.pane().layout() == tally_core::config::ViewMode::Miller {
        actions::miller_right(s);
        return;
    }
    let pane = s.pane();
    let folder = pane
        .cursor_entry()
        .and_then(|entry| actions::folder_location(&pane.location, entry));
    if let Some(folder) = folder {
        s.navigate(folder);
    }
}

fn open_search(s: &mut Ui, scope: TypingMode) {
    s.search_open = true;
    s.search_edit.focused = true;
    s.focus = FocusArea::Search;
    actions::set_search_scope(s, scope);
}

fn step_match(s: &mut Ui, delta: isize) {
    let pane = s.pane();
    let count = pane.shown.order.len() as isize;
    if count == 0 || (pane.filter.is_none() && pane.search.is_none()) {
        return;
    }
    let current = pane
        .cursor
        .as_ref()
        .and_then(|path| pane.visible_place(path));
    let next = match current {
        Some(current) => current as isize + delta,
        None if delta > 0 => delta - 1,
        None => delta,
    };
    place(s, next.rem_euclid(count) as usize);
}

pub struct Hint {
    pub key: String,
    pub does: &'static str,
}

fn typed(key: impl Into<String>) -> Hint {
    Hint {
        key: key.into(),
        does: "",
    }
}

pub fn status(s: &Ui, pane: &Pane, active: bool) -> Option<Vec<Hint>> {
    if !active || !enabled(s) {
        return None;
    }
    let Waiting { count, prefix } = s.vim.waiting;
    let mut parts = Vec::new();
    if selecting_in(s, pane) {
        parts.push(typed("Visual"));
    }
    parts.extend(count.map(|n| typed(n.to_string())));
    if let Some(prefix) = prefix {
        parts.push(typed(prefix));
        let picking = s.chooser.is_some();
        parts.extend(
            followers(prefix)
                .filter(|(_, b)| b.picker || !picking)
                .map(|(key, b)| Hint {
                    key: key.to_owned(),
                    does: b.hint,
                }),
        );
    }
    (!parts.is_empty()).then_some(parts)
}

#[cfg(test)]
mod tests {
    use rune::{Key, Mods};
    use tally_core::config::TypingMode;
    use tally_core::location::Location;

    use crate::keys::tests::Fixture;
    use crate::state::Ui;

    const NAMES: [&str; 12] = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l"];
    const TRIES: usize = 500;
    const WAIT: std::time::Duration = std::time::Duration::from_millis(5);

    fn isolated(name: &str, test: impl FnOnce()) {
        crate::isolated_test::run(&format!("keys::vim::tests::{name}"), test);
    }

    fn vim(files: &[&str]) -> Fixture {
        let mut f = Fixture::new(files);
        f.set(|s| s.services.update_config(|c| c.general.vim_keys = true));
        f
    }

    fn until(f: &mut Fixture, done: impl Fn(&Ui) -> bool) {
        for _ in 0..TRIES {
            f.rt.update(|s, tx| {
                crate::runtime::poll(s, 0.0, tx);
            });
            f.frame();
            if done(&f.rt.state) {
                return;
            }
            std::thread::sleep(WAIT);
        }
        panic!("the app never settled");
    }

    fn at(f: &Fixture) -> String {
        let cursor = f.rt.state.pane().cursor.clone().expect("a cursor");
        cursor.file_name().unwrap().to_string_lossy().into_owned()
    }

    fn status(f: &Fixture) -> Option<String> {
        f.rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some("vim-status"))
            .and_then(|e| e.label)
    }

    fn selected(f: &Fixture) -> usize {
        f.rt.state.pane().selection.len()
    }

    #[test]
    fn letters_move_and_take_counts() {
        isolated("letters_move_and_take_counts", || {
            let mut f = vim(&NAMES);
            for (keys, name) in [
                ("j", "b"),
                ("3j", "e"),
                ("2k", "c"),
                ("G", "l"),
                ("gg", "a"),
                ("10j", "k"),
                ("3G", "c"),
                ("5gg", "e"),
                ("999j", "l"),
            ] {
                f.type_text(keys);
                assert_eq!(at(&f), name, "after {keys}");
            }
            assert!(!f.rt.state.search_open);
        });
    }

    #[test]
    fn a_visual_range_grows_shrinks_and_copies() {
        isolated("a_visual_range_grows_shrinks_and_copies", || {
            let board = rune::clipboard::memory();
            let mut f = vim(&NAMES);
            f.rt.use_clipboard(&board);
            f.type_text("jv3j");
            assert_eq!(selected(&f), 4);
            assert_eq!(status(&f).as_deref(), Some("Visual"));
            f.type_text("k");
            assert_eq!(selected(&f), 3);
            f.press(Key::Down);
            assert_eq!(selected(&f), 4);
            f.type_text("y");
            assert_eq!(crate::clipboard::summary(), Some((4, false)));
            assert_eq!(status(&f), None);
            f.type_text("j");
            assert_eq!(selected(&f), 1);
        });
    }

    #[test]
    fn a_range_ends_when_the_folder_is_left() {
        isolated("a_range_ends_when_the_folder_is_left", || {
            let mut f = vim(&NAMES);
            f.type_text("v");
            f.set(|s| s.navigate(Location::home()));
            f.set(|s| s.go_back());
            f.frame();
            assert_eq!(status(&f), None);
        });
    }

    #[test]
    fn escape_drops_what_is_waiting_before_anything_else() {
        isolated("escape_drops_what_is_waiting_before_anything_else", || {
            let mut f = vim(&NAMES);
            let here = f.rt.state.pane().location.clone();
            f.type_text("g");
            assert!(status(&f).is_some_and(|s| s.contains("h Home")));
            f.press(Key::Escape);
            assert_eq!(status(&f), None);
            assert_eq!(selected(&f), 1);
            f.type_text("5");
            assert_eq!(status(&f).as_deref(), Some("5"));
            f.press(Key::Escape);
            f.type_text("j");
            assert_eq!(at(&f), "b");
            f.type_text("vj");
            f.press(Key::Escape);
            assert_eq!((selected(&f), at(&f).as_str()), (1, "c"));
            assert_eq!(f.rt.state.pane().location, here);
            f.type_text("gh");
            assert_eq!(f.rt.state.pane().location, Location::home());
        });
    }

    #[test]
    fn d_trashes_and_u_brings_it_back() {
        isolated("d_trashes_and_u_brings_it_back", || {
            let mut f = vim(&["a", "b"]);
            let file = f.path("a");
            f.type_text("d");
            until(&mut f, |s| {
                !file.exists() && s.jobs.iter().all(|j| !j.running)
            });
            f.type_text("u");
            until(&mut f, |s| {
                file.exists() && s.jobs.iter().all(|j| !j.running)
            });
            for kept in ["files", "info"] {
                std::fs::remove_dir(tally_core::trash::home_trash().join(kept)).unwrap();
            }
        });
    }

    #[test]
    fn slash_filters_and_n_steps_through_the_matches() {
        isolated("slash_filters_and_n_steps_through_the_matches", || {
            let mut f = vim(&["one.txt", "other.log", "two.txt"]);
            f.type_text("/");
            f.type_text("txt");
            assert_eq!(f.rt.state.search_edit.text, "txt");
            assert_eq!(f.rt.state.pane().shown.order.len(), 2);
            f.press(Key::Enter);
            f.type_text("gg");
            assert_eq!(at(&f), "one.txt");
            f.type_text("n");
            assert_eq!(at(&f), "two.txt");
            f.type_text("n");
            assert_eq!(at(&f), "one.txt");
            f.type_text("N");
            assert_eq!(at(&f), "two.txt");
            f.type_text("/");
            f.type_text("jk");
            assert_eq!(f.rt.state.search_edit.text, "jk");
        });
    }

    #[test]
    fn typing_searches_as_before_while_the_mode_is_off() {
        isolated("typing_searches_as_before_while_the_mode_is_off", || {
            let mut f = Fixture::new(&["a", "b"]);
            f.set(|s| {
                s.services
                    .update_config(|c| c.general.typing = TypingMode::Filter)
            });
            f.type_text("j");
            assert!(f.rt.state.search_open);
            assert_eq!(f.rt.state.search_edit.text, "j");
        });
    }

    #[test]
    fn a_recorded_shortcut_wins() {
        isolated("a_recorded_shortcut_wins", || {
            let mut f = vim(&["a", "b"]);
            f.set(|s| {
                s.services.update_config(|c| {
                    c.keybinds.insert("hidden".into(), vec!["j".into()]);
                })
            });
            let hidden = f.rt.state.pane().show_hidden;
            f.type_text("j");
            assert_ne!(f.rt.state.pane().show_hidden, hidden);
            assert_eq!(at(&f), "a");
        });
    }

    #[test]
    fn h_and_l_walk_folders_and_shift_walks_history() {
        isolated("h_and_l_walk_folders_and_shift_walks_history", || {
            let mut f = vim(&["a"]);
            let top = f.rt.state.pane().location.clone();
            let sub = Location::local(f.path("sub"));
            std::fs::create_dir(f.path("sub")).unwrap();
            f.set(crate::actions::refresh);
            until(&mut f, |s| s.pane().shown.order.len() == 2);
            f.type_text("ggl");
            assert_eq!(f.rt.state.pane().location, sub);
            f.type_text("h");
            assert_eq!(f.rt.state.pane().location, top);
            f.type_text("H");
            assert_eq!(f.rt.state.pane().location, sub);
            f.type_text("L");
            assert_eq!(f.rt.state.pane().location, top);
        });
    }

    #[test]
    fn a_file_picker_keeps_tabs_and_files_untouched() {
        isolated("a_file_picker_keeps_tabs_and_files_untouched", || {
            let mut f = vim(&["a", "b"]);
            let request = serde_json::from_value(serde_json::json!({
                "id": 1,
                "save": false,
                "multiple": false,
                "directory": false,
                "title": "Open",
                "filters": []
            }))
            .unwrap();
            let (reply, _answers) = crossbeam_channel::bounded(1);
            f.set(|s| s.chooser = Ui::new_chooser(request, reply).chooser);
            f.type_text("ttdDxpru");
            f.frame();
            assert_eq!(f.rt.state.tabs.len(), 1);
            assert!(f.rt.state.dialog.is_none());
            assert!(f.rt.state.inline_edit.is_none());
            assert!(f.path("a").exists());
            f.type_text("j");
            assert_eq!(at(&f), "b");
            f.type_text(".");
            assert!(f.rt.state.pane().show_hidden);
        });
    }

    #[test]
    fn keys_stay_with_a_focused_button() {
        isolated("keys_stay_with_a_focused_button", || {
            let mut f = vim(&["a", "b"]);
            f.press(Key::Tab);
            assert_ne!(
                f.focused_key(),
                Some(crate::state::pane_focus_key(f.rt.state.pane().id))
            );
            f.type_text("j");
            assert_eq!(at(&f), "a");
            assert!(!f.rt.state.search_open);
        });
    }

    #[test]
    fn question_mark_lists_the_keys() {
        isolated("question_mark_lists_the_keys", || {
            let mut f = vim(&["a"]);
            f.press_with(
                Key::Text("?".into()),
                Mods {
                    shift: true,
                    ..Mods::default()
                },
            );
            assert!(f.rt.state.settings.is_some());
            assert!(
                f.rt.elements()
                    .iter()
                    .any(|e| e.text.as_deref() == Some("Move down"))
            );
        });
    }
}
