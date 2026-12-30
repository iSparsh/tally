use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;

use rune::{Key, KeyEvent, PointerPress, TextEdit, Tx};
use tally_core::config::ViewMode;

use crate::actions;
use crate::state::{CursorMove, FocusArea, Ui, pane_focus_key};

pub mod vim;

pub const TABS_NUMBERED: usize = 9;
const VIEWS: [ViewMode; 3] = [ViewMode::Grid, ViewMode::List, ViewMode::Miller];
const FOCUS_SETTLE: std::time::Duration = std::time::Duration::from_millis(16);

const CONTEXT_INSET: f32 = 8.0;
const CONTEXT_ITEM_LEAD: f32 = 48.0;

const CHORD_COMMANDS: [&str; 3] = ["send-to", "connect-server", "move-to"];

pub fn on_key(s: &mut Ui, ev: &KeyEvent, tx: &mut Tx) -> bool {
    s.surface_conflict();
    let was_open = s.overlay_open();
    let was_glance = s.glance.is_some();
    if !was_open {
        s.ring_before = tx.focus_visible();
    }
    let pane = s.pane().id;
    let selected = s.pane().selection.len();
    let handled = route(s, ev, tx);
    let open = s.overlay_open();
    if (was_open || pane != s.pane().id) && !open && returns_to_pane(s) {
        tx.focus(pane_focus_key(s.pane().id), !was_glance || s.ring_before);
    } else if handled && !was_open && !open && returns_to_pane(s) {
        let pane = pane_focus_key(s.pane().id);
        if tx.focused().is_some_and(|key| key != pane) && !tx.focus_within(&pane) {
            tx.focus(pane, tx.focus_visible());
        }
    }
    let count = s.pane().selection.len();
    if handled
        && !was_open
        && !open
        && pane == s.pane().id
        && count != selected
        && (count != 1 || selected > 1)
        && returns_to_pane(s)
    {
        tx.announce(format!("{count} selected"), rune::LiveRegion::Polite);
    }
    s.overlay_was_open = open;
    handled
}

pub fn back_to_pane(s: &mut Ui, tx: &mut Tx) {
    let ring = tx.by_keys() || tx.focus_visible();
    focus_pane(s, ring, tx);
}

pub fn back_from_glance(s: &mut Ui, tx: &mut Tx) {
    focus_pane(s, s.ring_before, tx);
}

fn focus_pane(s: &mut Ui, ring: bool, tx: &mut Tx) {
    s.overlay_was_open = s.overlay_open();
    if !s.overlay_was_open && returns_to_pane(s) {
        tx.focus(pane_focus_key(s.pane().id), ring);
    }
}

fn returns_to_pane(s: &Ui) -> bool {
    s.focus == FocusArea::View && s.inline_edit.is_none() && s.location_edit.is_none()
}

fn on_a_control(s: &Ui, tx: &Tx) -> bool {
    let pane = pane_focus_key(s.pane().id);
    tx.focus_visible() && tx.focused().is_some_and(|key| key != pane) && tx.focus_within(&pane)
}

fn on_any_control(s: &Ui, tx: &Tx) -> bool {
    on_a_control(s, tx) || outside_pane(s, tx)
}

fn outside_pane(s: &Ui, tx: &Tx) -> bool {
    let pane = pane_focus_key(s.pane().id);
    tx.focus_visible() && tx.focused().is_some_and(|key| key != pane) && !tx.focus_within(&pane)
}

fn route(s: &mut Ui, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let mods = ev.mods;
    let waiting = if matches!(ev.key, Key::Modifier { .. }) {
        Default::default()
    } else {
        std::mem::take(&mut s.vim.waiting)
    };
    if s.field_menu.is_some() {
        let leaving = matches!(&ev.key, Key::Escape);
        if leaving {
            crate::menus::close_field_menu(s, tx);
        }
        return leaving;
    }
    if s.context_menu.is_some() {
        if matches!(&ev.key, Key::Escape) {
            s.context_menu = None;
            if s.inline_edit.is_none() && s.location_edit.is_none() {
                s.focus = FocusArea::View;
            }
            return true;
        }
        return false;
    }
    if s.glance.is_some() {
        if mods.shift && crate::glance::skip(s, &ev.key) {
            return true;
        }
        return match &ev.key {
            Key::Escape => {
                actions::close_glance(s, tx);
                true
            }
            Key::Text(t) if t == " " => {
                actions::close_glance(s, tx);
                true
            }
            Key::Left => {
                crate::glance::step(s, -1, tx);
                true
            }
            Key::Right => {
                crate::glance::step(s, 1, tx);
                true
            }
            _ => false,
        };
    }
    if s.send_picker.is_some() {
        if matches!(&ev.key, Key::Escape) {
            crate::nearby::close_send_picker(s, tx);
            return true;
        }
        return false;
    }
    if s.palette.is_some() {
        if matches!(&ev.key, Key::Escape) {
            crate::palette::close(s, tx);
            return true;
        }
        if command_shortcut(s, ev, tx, "goto") {
            crate::palette::open_folders(s);
            return true;
        }
        if command_shortcut(s, ev, tx, "palette") {
            crate::palette::open(s);
            return true;
        }
        return false;
    }
    if s.dialog.is_some() {
        if matches!(&ev.key, Key::Escape) {
            if matches!(s.dialog, Some(crate::state::Dialog::ReplaceSave(_))) {
                actions::cancel_replace_save(s, tx);
            } else if matches!(s.dialog, Some(crate::state::Dialog::RemoteAuth { .. })) {
                crate::auth::cancel(s);
            } else if matches!(s.dialog, Some(crate::state::Dialog::Conflict { .. })) {
                actions::cancel_conflict(s);
            } else if matches!(
                s.dialog,
                Some(crate::state::Dialog::IncomingTransfer { .. })
            ) {
                crate::nearby::decline_incoming_transfer(s);
            } else if matches!(s.dialog, Some(crate::state::Dialog::OpenWith { .. })) {
                crate::dialogs::dismiss_open_with(s);
            } else {
                s.dialog = None;
            }
            return true;
        }
        return false;
    }
    if s.inline_edit.is_some() {
        return false;
    }
    if s.location_edit.is_some() && matches!(&ev.key, Key::Escape) {
        s.location_edit = None;
        s.focus = FocusArea::View;
        back_to_pane(s, tx);
        return true;
    }
    if s.menus.display_open || s.menus.main_open {
        return false;
    }
    if s.access_edit.is_some() {
        return crate::preview::access_key(s, ev, tx);
    }
    if s.operations_open {
        if matches!(&ev.key, Key::Escape) {
            s.operations_open = false;
            s.focus = FocusArea::View;
            return true;
        }
        return false;
    }
    if let Some(settings) = &s.settings {
        let recording = settings.recorders.values().any(|r| r.is_recording());
        if matches!(&ev.key, Key::Escape) {
            crate::settings::escape(s, tx);
            return true;
        }
        if !recording && command_shortcut(s, ev, tx, "settings") {
            crate::settings::close(s);
            return true;
        }
        return false;
    }
    if matches!(&ev.key, Key::Escape) && vim::escape(s, tx, waiting) {
        return true;
    }
    if matches!(&ev.key, Key::Escape)
        && s.dragging.is_empty()
        && s.preview_open
        && !crate::view::preview_fits(s)
    {
        s.preview_open = false;
        back_to_pane(s, tx);
        return true;
    }
    if matches!(&ev.key, Key::Escape)
        && s.sidebar_open
        && s.window_size[0] < crate::view::NARROW_WIDTH
    {
        s.sidebar_open = false;
        back_to_pane(s, tx);
        return true;
    }
    let inner = s.search_open
        || !s.dragging.is_empty()
        || (s.preview_open && !crate::view::preview_fits(s));
    if let Some(c) = s.chooser.as_mut()
        && matches!(&ev.key, Key::Escape)
        && !inner
    {
        if c.open_select.take().is_some() {
            return true;
        }
        actions::cancel_chooser(s);
        return true;
    }
    if s.moving.is_some() {
        if matches!(&ev.key, Key::Escape) && !inner {
            s.moving = None;
            return true;
        }
        if command_shortcut(s, ev, tx, "move-to") {
            actions::finish_move(s);
            return true;
        }
    }
    if s.chooser.is_some() && chooser_reserved(ev) {
        return true;
    }
    if let Some(handled) = configured_shortcut(s, ev, tx) {
        return handled;
    }
    if rebound_default(s, ev, tx) {
        return true;
    }
    if context_key(s, ev, tx) {
        return true;
    }
    if let Some(handled) = vim::key(s, ev, tx, waiting) {
        return handled;
    }
    if ev.is_command('q') {
        if s.chooser.is_some() {
            actions::cancel_chooser(s);
        } else {
            actions::request_quit(s, tx);
        }
        return true;
    }
    if ev.is_command('z') {
        if mods.shift {
            actions::run_command(s, "redo");
        } else {
            actions::run_command(s, "undo");
        }
        return true;
    }
    if ev.is_command('c') && mods.alt {
        let text = actions::selected_paths(s)
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        tx.copy(text);
        return true;
    }
    if ev.is_command('u') && mods.alt {
        let text = actions::selected_paths(s)
            .iter()
            .map(|p| tally_core::location::file_uri(p))
            .collect::<Vec<_>>()
            .join("\n");
        tx.copy(text);
        return true;
    }
    if ev.is_command('c') && !mods.alt {
        copy_to_clipboard(s, false, tx);
        return true;
    }
    if ev.is_command('x') && !mods.alt {
        copy_to_clipboard(s, true, tx);
        return true;
    }
    if ev.is_command('v') && !mods.alt {
        crate::clipboard::paste(s, tx);
        return true;
    }
    if ev.is_command('a') && !mods.alt {
        s.pane_mut().select_all();
        return true;
    }
    if ev.is_command('i') && mods.shift {
        s.pane_mut().invert_selection();
        return true;
    }
    if ev.is_command('h') && !mods.shift {
        actions::toggle_hidden(s);
        return true;
    }
    if ev.is_command('f') && !mods.shift {
        s.location_edit = None;
        s.search_open = true;
        s.search_edit.focused = true;
        s.focus = FocusArea::Search;
        return true;
    }
    if ev.is_command('l') && !mods.shift {
        edit_location(s);
        return true;
    }
    if ev.is_command('t') {
        if mods.shift {
            s.reopen_tab();
        } else {
            actions::run_command(s, "new-tab");
        }
        return true;
    }
    if ev.is_command('w') {
        actions::run_command(s, if mods.alt { "close-pane" } else { "close-tab" });
        return true;
    }
    if ev.is_command('n') {
        if mods.shift {
            actions::new_folder(s);
        } else if mods.alt {
            actions::new_file(s);
        } else {
            actions::run_command(s, "new-window");
        }
        return true;
    }
    if ev.is_command('p') {
        if mods.shift {
            crate::palette::open_folders(s);
        } else {
            crate::palette::open(s);
        }
        return true;
    }
    if mods.ctrl
        && !mods.alt
        && !mods.shift
        && let Some(n) = digit(ev).filter(|n| (1..=TABS_NUMBERED).contains(n))
    {
        if n <= s.tabs.len() {
            s.active_tab = n - 1;
            s.update_window_info();
        }
        return true;
    }
    if mods.alt && (ev.is_command('=') || ev.is_command('+')) {
        actions::step_interface_scale(s, 1);
        return true;
    }
    if mods.alt && ev.is_command('-') {
        actions::step_interface_scale(s, -1);
        return true;
    }
    if mods.alt && ev.is_command('0') {
        actions::step_interface_scale(s, 0);
        return true;
    }
    if ev.is_command('=') || ev.is_command('+') {
        actions::zoom(s, 16.0);
        return true;
    }
    if ev.is_command('-') {
        actions::zoom(s, -16.0);
        return true;
    }
    if ev.is_command('0') {
        actions::zoom_reset(s);
        return true;
    }
    if ev.is_command(',') {
        actions::show_settings(s, None);
        return true;
    }
    if ev.is_command(' ') {
        s.pane_mut().toggle_cursor();
        return true;
    }
    if mods.alt {
        match &ev.key {
            Key::Left => {
                s.go_back();
                return true;
            }
            Key::Right => {
                s.go_forward();
                return true;
            }
            Key::Up => {
                s.go_up();
                return true;
            }
            Key::Home => {
                actions::go_home(s);
                return true;
            }
            _ if !mods.ctrl
                && let Some(n) = digit(ev) =>
            {
                if let Some(view) = n.checked_sub(1).and_then(|at| VIEWS.get(at)) {
                    actions::set_view(s, *view);
                }
                return true;
            }
            _ => {}
        }
    }
    if mods.ctrl && !mods.alt && matches!(&ev.key, Key::Tab) {
        if mods.shift {
            s.active_tab = (s.active_tab + s.tabs.len() - 1) % s.tabs.len();
        } else {
            s.active_tab = (s.active_tab + 1) % s.tabs.len();
        }
        s.update_window_info();
        return true;
    }
    if let Some(id) = CHORD_COMMANDS.iter().find(|id| default_matches(id, ev, tx)) {
        actions::run_command(s, id);
        return true;
    }
    match &ev.key {
        Key::Enter if on_any_control(s, tx) => false,
        Key::Text(t) if t == " " && on_any_control(s, tx) => false,
        Key::Enter => {
            open_cursor(s, mods);
            true
        }
        Key::Text(t) if t == " " => {
            if !(mods.ctrl || mods.cmd || mods.alt || mods.shift) {
                actions::open_glance(s);
                tx.focus(rune_kit::image_zoom::KEY, false);
            }
            true
        }
        Key::Escape => {
            let pane = pane_focus_key(s.pane().id);
            if tx.focused().is_some_and(|focused| focused != pane) {
                s.focus = FocusArea::View;
                tx.focus(pane, true);
                return true;
            }
            if !s.dragging.is_empty() {
                s.dragging.clear();
            } else if s.preview_open && !crate::view::preview_fits(s) {
                s.preview_open = false;
            } else if s.search_open {
                actions::clear_search(s);
            } else if !s.pane().selection.is_empty()
                && !s.services.config().keybinds.contains_key("clear-selection")
            {
                s.pane_mut().clear_selection();
            }
            s.focus = FocusArea::View;
            tx.focus(pane_focus_key(s.pane().id), true);
            true
        }
        Key::Delete | Key::Backspace if outside_pane(s, tx) => false,
        Key::Delete => {
            if mods.shift {
                actions::delete_selection(s);
            } else {
                actions::trash_selection(s);
            }
            true
        }
        Key::Backspace => {
            s.go_up();
            true
        }
        Key::Left => {
            if s.focus == FocusArea::View && matches!(s.pane().layout(), ViewMode::Miller) {
                actions::miller_left(s);
                true
            } else if s.focus == FocusArea::View && matches!(s.pane().layout(), ViewMode::Grid) {
                let how = vim::how(s, CursorMove::from_mods(mods));
                s.pane_mut().move_cursor(-1, how);
                true
            } else {
                false
            }
        }
        Key::Right => {
            if matches!(s.pane().layout(), ViewMode::Miller) {
                actions::miller_right(s)
            } else if s.focus == FocusArea::View && matches!(s.pane().layout(), ViewMode::Grid) {
                let how = vim::how(s, CursorMove::from_mods(mods));
                s.pane_mut().move_cursor(1, how);
                true
            } else {
                false
            }
        }
        Key::Up => {
            if s.focus == FocusArea::View {
                let step = line_step(s, -1);
                let how = vim::how(s, CursorMove::from_mods(mods));
                s.pane_mut().move_cursor(step, how);
                true
            } else {
                false
            }
        }
        Key::Down => {
            if s.focus == FocusArea::View {
                let step = line_step(s, 1);
                let how = vim::how(s, CursorMove::from_mods(mods));
                s.pane_mut().move_cursor(step, how);
                true
            } else {
                false
            }
        }
        Key::Home => {
            let how = vim::how(s, CursorMove::from_mods(mods));
            s.pane_mut().move_cursor(isize::MIN / 2, how);
            true
        }
        Key::End => {
            let how = vim::how(s, CursorMove::from_mods(mods));
            s.pane_mut().move_cursor(isize::MAX / 2, how);
            true
        }
        Key::PageDown => {
            let step = page_step(s, 1);
            let how = vim::how(s, CursorMove::from_mods(mods));
            s.pane_mut().move_cursor(step, how);
            true
        }
        Key::PageUp => {
            let step = page_step(s, -1);
            let how = vim::how(s, CursorMove::from_mods(mods));
            s.pane_mut().move_cursor(step, how);
            true
        }
        Key::Tab => false,
        Key::Function(1) => {
            actions::show_settings(s, Some(crate::settings::SHORTCUTS_TAB));
            true
        }
        Key::Function(2) => {
            actions::start_rename(s);
            true
        }
        Key::Function(3) => {
            s.toggle_split();
            true
        }
        Key::Function(4) => {
            if let Some(path) = s.pane().location.native_path().map(|p| p.to_path_buf()) {
                actions::open_terminal(s, path);
            }
            true
        }
        Key::Function(5) => {
            actions::refresh(s);
            true
        }
        Key::Function(6) => {
            s.switch_pane();
            true
        }
        Key::Function(8) => {
            actions::toggle_preview(s);
            true
        }
        Key::Function(9) => {
            actions::toggle_sidebar(s);
            true
        }
        Key::Text(t)
            if !mods.cmd && !mods.ctrl && !mods.alt && t.chars().all(|c| !c.is_control()) =>
        {
            let config = s.services.config();
            match config.general.typing {
                tally_core::config::TypingMode::Search | tally_core::config::TypingMode::Filter => {
                    s.search_scope = config.general.typing;
                    s.search_open = true;
                    s.search_edit.text.push_str(t);
                    s.search_edit.anchor = s.search_edit.text.len();
                    s.search_edit.focus = s.search_edit.text.len();
                    s.search_edit.focused = true;
                    s.focus = FocusArea::Search;
                    actions::run_search(s);
                    true
                }
                tally_core::config::TypingMode::TypeAhead => {
                    let now = std::time::Instant::now();
                    let fresh = s.typeahead_at.is_some_and(|at| {
                        now.duration_since(at) < std::time::Duration::from_millis(900)
                    });
                    if !fresh {
                        s.typeahead.clear();
                    }
                    s.typeahead.push_str(t);
                    s.typeahead_at = Some(now);
                    let needle = s.typeahead.clone();
                    typeahead(s, &needle);
                    true
                }
            }
        }
        _ => false,
    }
}

fn edit_location(s: &mut Ui) {
    let mut edit = TextEdit::new(s.pane().location.display_path());
    edit.anchor = 0;
    edit.focus = edit.text.len();
    edit.focused = true;
    s.location_edit = Some(edit);
    s.focus = FocusArea::Location;
}

fn digit(ev: &KeyEvent) -> Option<usize> {
    match &ev.key {
        Key::Text(t) => t.parse().ok().filter(|_| t.len() == 1),
        Key::Command(c) => c.to_digit(10).map(|n| n as usize),
        _ => None,
    }
}

fn open_cursor(s: &mut Ui, mods: rune::Mods) {
    let Some(path) = s.pane().cursor.clone() else {
        if s.chooser
            .as_ref()
            .is_some_and(|c| c.request.save && c.request.directory)
        {
            actions::accept_chooser(s);
        }
        return;
    };
    if mods.alt && !mods.ctrl {
        actions::open_properties(s, path);
    } else if mods.ctrl || mods.shift {
        if let Some(folder) = s
            .pane()
            .entry(&path)
            .and_then(|entry| actions::folder_location(&s.pane().location, entry))
        {
            if mods.alt {
                actions::open_in_other_pane(s, folder);
            } else if mods.ctrl {
                actions::open_in_new_tab(s, folder, mods.shift);
            } else {
                actions::new_window(s, folder);
            }
        }
    } else if matches!(s.pane().layout(), ViewMode::Miller)
        && s.pane().entry(&path).is_some_and(|e| e.is_dir_like())
    {
        actions::miller_right(s);
    } else {
        actions::open_entry(s, path, mods);
    }
}

pub fn settle_focus(s: &mut Ui, tx: &mut Tx) -> bool {
    crate::browser::reveal_reordered_cursor(s, tx);
    if s.field_menu.is_some() {
        return false;
    }
    let surfaced = s.dialog.is_none() && !s.conflicts.is_empty();
    s.surface_conflict();
    let open = s.overlay_open();
    let closed = s.overlay_was_open && !open;
    s.overlay_was_open = open;
    if closed && returns_to_pane(s) {
        tx.focus(pane_focus_key(s.pane().id), tx.focus_visible());
    }
    let menu = s.menus.main_open || s.menus.display_open;
    let lost = !open && !closed && !menu && returns_to_pane(s) && tx.focused().is_none();
    let still_lost = std::mem::replace(&mut s.focus_lost, lost) && lost;
    if still_lost {
        back_to_pane(s, tx);
    } else if lost {
        tx.wake_after(FOCUS_SETTLE);
    }
    let kept = crate::dialogs::keep_field_focused(s, tx);
    surfaced || closed || kept
}

fn rebound_default(s: &Ui, ev: &KeyEvent, tx: &Tx) -> bool {
    let config = s.services.config();
    config
        .keybinds
        .keys()
        .any(|id| id != "clear-selection" && default_matches(id, ev, tx))
}

fn default_matches(id: &str, ev: &KeyEvent, tx: &Tx) -> bool {
    if let Some(default) = actions::default_shortcut(id)
        && chord_matches(default, ev, tx)
    {
        return true;
    }
    match id {
        "zoom-in" => chord_matches("Ctrl+=", ev, tx),
        "interface-larger" => chord_matches("Ctrl+Alt+=", ev, tx),
        _ => false,
    }
}

fn chord_matches(chord: &str, ev: &KeyEvent, tx: &Tx) -> bool {
    rune::Chord::parse(chord).is_ok_and(|chord| chord.matches_tx(ev, tx))
}

fn context_key(s: &mut Ui, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if s.focus != FocusArea::View {
        return false;
    }
    let mods = ev.mods;
    let plain = !mods.shift && !mods.cmd && !mods.ctrl && !mods.alt && !mods.logo;
    let shift_f10 = mods.shift && !mods.cmd && !mods.ctrl && !mods.alt && !mods.logo;
    let opens = match &ev.key {
        Key::ContextMenu => plain,
        Key::Function(10) => shift_f10,
        _ => false,
    };
    if !opens {
        return false;
    }
    let area = active_pane_area(s);
    let point = PointerPress {
        x: area[0] + CONTEXT_INSET,
        y: area[1] + CONTEXT_INSET,
    };
    let pane_id = s.pane().id;
    let target = s.pane().cursor.clone();
    let item = crate::browser::cursor_layout_keys(s.pane());
    let tiles = s.pane().layout() == ViewMode::Grid;
    actions::context_for(s, pane_id, target.clone(), point);
    if let Some((viewport, item)) = item {
        anchor_context_menu(tx, area, viewport, item, target, tiles);
    }
    true
}

fn active_pane_area(s: &Ui) -> [f32; 4] {
    let [left, top, width, height] = s.tab_drops.panes;
    let tab = s.tab();
    if tab.panes.len() < 2 {
        return [left, top, width, height];
    }
    let split = width * tab.split_ratio;
    if tab.active == 0 {
        [left, top, split, height]
    } else {
        [left + split, top, width - split, height]
    }
}

fn anchor_context_menu(
    tx: &mut Tx,
    area: [f32; 4],
    viewport: String,
    item: String,
    target: Option<PathBuf>,
    tiles: bool,
) {
    let shown = Rc::new(Cell::new(None));
    let seen = shown.clone();
    tx.read_layout(viewport, move |_: &mut Ui, rect, _| seen.set(rect));
    tx.read_layout(item, move |s: &mut Ui, rect, _| {
        let (Some([x, y, w, h]), Some(viewport)) = (rect, shown.get()) else {
            return;
        };
        let center = [x + w / 2.0, y + h / 2.0];
        let holds = |[left, top, width, height]: [f32; 4]| {
            (left..=left + width).contains(&center[0]) && (top..=top + height).contains(&center[1])
        };
        if !holds(viewport) || !holds(area) {
            return;
        }
        if let Some(menu) = s.context_menu.as_mut().filter(|m| m.target == target) {
            let [at_x, at_y] = if tiles {
                [x + w, y]
            } else {
                [x + CONTEXT_ITEM_LEAD.min(w / 2.0), y + h]
            };
            menu.point = PointerPress {
                x: at_x.clamp(area[0], area[0] + area[2]),
                y: at_y.clamp(area[1], area[1] + area[3]),
            };
        }
    });
}

fn chooser_reserved(ev: &KeyEvent) -> bool {
    let mods = ev.mods;
    ev.is_command('t')
        || ev.is_command('w')
        || (ev.is_command('n') && !mods.shift && !mods.alt)
        || (mods.ctrl && !mods.alt && matches!(&ev.key, Key::Tab))
        || matches!(&ev.key, Key::Function(3) | Key::Function(6))
        || (matches!(&ev.key, Key::Enter) && (mods.shift || mods.ctrl || mods.cmd || mods.alt))
}

fn typeahead(s: &mut Ui, text: &str) {
    let needle = text.to_lowercase();
    let pane = s.pane();
    let matches = |place: usize| {
        let index = pane.nth_visible(place)?;
        let name = &pane.entries[index].name;
        let mut typed = name.chars().flat_map(char::to_lowercase);
        needle
            .chars()
            .all(|c| typed.next() == Some(c))
            .then_some(index)
    };
    let count = pane.shown.order.len();
    let current = pane.cursor.as_ref().and_then(|c| pane.visible_place(c));
    if current.is_some_and(|place| matches(place).is_some()) {
        return;
    }
    let start = current.map_or(0, |place| place + 1);
    let found = (0..count).find_map(|offset| matches((start + offset) % count));
    if let Some(path) = found.map(|index| pane.entries[index].path()) {
        s.pane_mut().select_only(path);
    }
}

fn page_step(s: &Ui, way: isize) -> isize {
    let lines = s
        .pane()
        .page_lines
        .load(std::sync::atomic::Ordering::Relaxed);
    line_step(s, way * lines.saturating_sub(1).max(1) as isize)
}

fn line_step(s: &Ui, lines: isize) -> isize {
    let columns = grid_columns(s);
    if columns == 1 {
        return lines;
    }
    crate::browser::lines_away(s.pane(), columns, lines)
        .unwrap_or(lines.saturating_mul(columns as isize))
}

fn grid_columns(s: &Ui) -> usize {
    if s.pane().layout() == ViewMode::Grid {
        let drawn = s
            .pane()
            .grid_columns
            .load(std::sync::atomic::Ordering::Relaxed);
        if drawn > 0 {
            return drawn;
        }
        let width = s.window_size[0]
            - if s.sidebar_open {
                crate::view::sidebar_span(s)
            } else {
                0.0
            }
            - if s.preview_open && s.window_size[0] >= 860.0 {
                s.preview_width
            } else {
                0.0
            };
        let icon = s
            .icon_size
            .unwrap_or(s.services.config().views.grid_icon_size);
        crate::browser::grid_layout(width, icon, 0).columns
    } else {
        1
    }
}

fn copy_to_clipboard(s: &mut Ui, cut: bool, tx: &mut Tx) {
    actions::copy_selection_tx(s, cut, tx);
}

fn configured_shortcut(s: &mut Ui, ev: &KeyEvent, tx: &mut Tx) -> Option<bool> {
    let config = s.services.config();
    if config.keybinds.is_empty() {
        return None;
    }
    for (id, chords) in &config.keybinds {
        for chord in chords {
            let Ok(chord) = rune::Chord::parse(chord) else {
                continue;
            };
            if chord.matches_tx(ev, tx) {
                match id.as_str() {
                    "copy" => actions::copy_selection_tx(s, false, tx),
                    "cut" => actions::copy_selection_tx(s, true, tx),
                    "paste" => crate::clipboard::paste(s, tx),
                    _ => actions::run_command(s, id),
                }
                return Some(true);
            }
        }
    }
    None
}

fn command_shortcut(s: &Ui, ev: &KeyEvent, tx: &Tx, id: &str) -> bool {
    let config = s.services.config();
    let chords: Vec<String> = match config.keybinds.get(id) {
        Some(chords) => chords.clone(),
        None => actions::default_shortcut(id)
            .map(str::to_owned)
            .into_iter()
            .collect(),
    };
    chords
        .iter()
        .filter_map(|chord| rune::Chord::parse(chord).ok())
        .any(|chord| chord.matches_tx(ev, tx))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::PathBuf;

    use rune::{Env, Key, KeyEvent, Mods, Runtime};
    use tally_core::location::Location;
    use tally_core::operations::{Conflict, ConflictChoice, DeleteTarget};

    use crate::state::{Dialog, PathSet, Ui, pane_focus_key};

    const SIZE: (f32, f32) = (1280.0, 800.0);
    const STEP: f64 = 0.05;
    const TAB_LIMIT: usize = 12;

    pub(crate) struct Fixture {
        pub rt: Runtime<Ui>,
        pub dir: tempfile::TempDir,
    }

    impl Fixture {
        pub fn new(files: &[&str]) -> Fixture {
            let dir = tempfile::tempdir().unwrap();
            for name in files {
                std::fs::write(dir.path().join(name), "x").unwrap();
            }
            let mut ui = Ui::new(Some(Location::local(dir.path().to_path_buf())), None);
            ui.window_size = [SIZE.0, SIZE.1];
            ui.last_frame_size = [SIZE.0, SIZE.1];
            ui.services.reload_plugins_sync();
            let config = ui.services.config();
            let listing = tally_core::listing::list(&ui.pane().location, Default::default());
            ui.pane_mut()
                .apply_listing(listing, Default::default(), &config);
            let first = ui.pane().visible_entries().next().map(|e| e.path());
            if let Some(first) = first {
                ui.pane_mut().select_only(first);
            }
            let mut rt = Runtime::new(ui, crate::view::view, SIZE, Env::new(true, 1.0));
            rt.on_key = Some(super::on_key);
            rt.poll = Some(|s: &mut Ui, _, tx: &mut rune::Tx| super::settle_focus(s, tx));
            let mut fixture = Fixture { rt, dir };
            fixture.frame();
            fixture
        }

        pub fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        pub fn frame(&mut self) {
            self.rt.frame(STEP);
            self.rt.frame(STEP);
        }

        pub fn press(&mut self, key: Key) {
            self.press_with(key, Mods::default());
        }

        pub fn press_with(&mut self, key: Key, mods: Mods) {
            self.rt.key(KeyEvent { key, mods });
            self.frame();
        }

        pub fn type_text(&mut self, text: &str) {
            for c in text.chars() {
                self.press(Key::Text(c.to_string()));
            }
        }

        pub fn focused(&self) -> Option<(String, bool)> {
            self.rt
                .elements()
                .into_iter()
                .find(|e| e.focused)
                .map(|e| (e.key.unwrap_or(e.path), e.focus_visible))
        }

        pub fn focused_key(&self) -> Option<String> {
            self.focused().map(|(key, _)| key)
        }

        pub fn set(&mut self, f: impl FnOnce(&mut Ui)) {
            self.rt.update(|s, _| f(s));
            self.frame();
        }

        pub fn blur(&mut self) {
            self.rt.update(|_, tx| tx.blur());
            self.frame();
        }

        pub fn focus_button(&mut self, label: &str) {
            for _ in 0..TAB_LIMIT {
                self.press(Key::Tab);
                let at = self.rt.elements().into_iter().find(|e| e.focused);
                if at.is_some_and(|e| {
                    [e.label, e.accessible_name, e.text]
                        .into_iter()
                        .flatten()
                        .any(|name| name == label)
                }) {
                    return;
                }
            }
            panic!("Tab never reached {label}");
        }

        pub fn assert_return_never_confirms(&mut self, button: &str, open: impl Fn(&Ui) -> bool) {
            self.frame();
            assert!(open(&self.rt.state), "the dialog for {button} is missing");
            self.focus_button(button);
            self.press(Key::Enter);
            assert!(open(&self.rt.state), "Return pressed {button}");
        }

        pub fn assert_return_never_answers(&mut self, open: impl Fn(&Ui) -> bool) {
            self.frame();
            self.press(Key::Enter);
            assert!(open(&self.rt.state), "Return answered as it appeared");
            self.blur();
            self.press(Key::Enter);
            assert!(open(&self.rt.state), "Return answered with nothing focused");
        }
    }

    fn shift() -> Mods {
        Mods {
            shift: true,
            ..Mods::default()
        }
    }

    fn pane_key(f: &Fixture) -> String {
        pane_focus_key(f.rt.state.pane().id)
    }

    fn assert_pane_ring(f: &Fixture, context: &str) {
        assert_eq!(
            f.focused(),
            Some((pane_key(f), true)),
            "{context}: the active pane should hold keyboard focus with its ring"
        );
    }

    #[test]
    fn escape_returns_keyboard_focus_from_any_chrome_control_to_the_pane() {
        let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt"]);
        let pane = pane_key(&f);
        let mut visited = Vec::new();
        for _ in 0..TAB_LIMIT {
            f.press(Key::Tab);
            let Some(at) = f.focused_key() else { continue };
            if at == pane || visited.contains(&at) {
                continue;
            }
            visited.push(at.clone());
            f.press(Key::Escape);
            assert_pane_ring(&f, &format!("Escape from {at}"));
            let before = f.rt.state.pane().cursor.clone();
            f.press(Key::Down);
            assert_ne!(
                f.rt.state.pane().cursor,
                before,
                "Down after Escape from {at}"
            );
            f.press(Key::Up);
            for _ in 0..visited.len() {
                f.press(Key::Tab);
            }
        }
        assert!(
            visited.len() >= 3,
            "Tab visited too few controls: {visited:?}"
        );
    }

    #[test]
    fn dragging_a_column_edge_sets_the_width_kept_for_columns_view() {
        crate::isolated_test::run(
            "keys::tests::dragging_a_column_edge_sets_the_width_kept_for_columns_view",
            || {
                let mut f = Fixture::new(&["good.txt"]);
                f.set(|s| crate::actions::set_view(s, tally_core::config::ViewMode::Miller));
                until(&mut f, |s| s.pane().miller.len() > 1);
                let edge = |f: &Fixture| {
                    f.rt.elements()
                        .into_iter()
                        .rfind(|e| e.key.as_deref() == Some("column-grip"))
                        .expect("a grip between columns")
                        .rect
                };
                let grip = edge(&f);
                let (x, y) = (grip[0] + grip[2] / 2.0, grip[1] + grip[3] / 2.0);
                f.rt.pointer_move(x, y);
                f.rt.pointer_down(x, y);
                f.rt.pointer_move(x + 20.0, y);
                f.rt.pointer_move(x + 40.0, y);
                f.rt.pointer_up(x + 40.0, y);
                for _ in 0..10 {
                    f.frame();
                }
                let moved = edge(&f)[0] - grip[0];
                assert!((moved - 40.0).abs() < 2.0, "{moved}");
                let kept = f.rt.state.services.config().views.miller_column_width;
                assert!(kept > 240.0);
                assert!(f.rt.state.pane().miller.iter().all(|c| c.width == kept));
                let line =
                    f.rt.elements()
                        .into_iter()
                        .rfind(|e| e.key.as_deref() == Some("column-edge"))
                        .expect("the line between columns")
                        .rect;
                let (x, y) = (line[0] + line[2] / 2.0, line[1] + line[3] * 0.8);
                f.rt.pointer_move(x, y);
                f.rt.pointer_down(x, y);
                f.rt.pointer_move(x + 10.0, y);
                f.rt.pointer_move(x + 20.0, y);
                f.rt.pointer_up(x + 20.0, y);
                f.frame();
                assert!(f.rt.state.services.config().views.miller_column_width > kept);
            },
        );
    }

    #[test]
    fn right_clicking_a_text_box_offers_text_actions_and_leaves_it_open() {
        crate::isolated_test::run(
            "keys::tests::right_clicking_a_text_box_offers_text_actions_and_leaves_it_open",
            || {
                let board = rune::clipboard::memory();
                let mut f = Fixture::new(&["good.txt"]);
                f.rt.use_clipboard(&board);
                f.rt.hooks.on_field_menu = Some(crate::menus::open_field_menu);
                let right_click = |f: &mut Fixture, label: &str| {
                    let field =
                        f.rt.elements()
                            .into_iter()
                            .find(|e| e.role == "textbox" && e.label.as_deref() == Some(label))
                            .unwrap_or_else(|| panic!("no field called {label}"))
                            .rect;
                    let (x, y) = (field[0] + 12.0, field[1] + field[3] / 2.0);
                    f.rt.secondary_down(x, y);
                    f.rt.secondary_up(x, y);
                    f.frame();
                };
                let pick = |f: &mut Fixture, label: &str| {
                    let item =
                        f.rt.elements()
                            .into_iter()
                            .find(|e| e.role == "menuitem" && e.label.as_deref() == Some(label))
                            .unwrap_or_else(|| panic!("no menu item called {label}"))
                            .rect;
                    let (x, y) = (item[0] + 8.0, item[1] + item[3] / 2.0);
                    f.rt.pointer_move(x, y);
                    f.rt.pointer_down(x, y);
                    f.rt.pointer_up(x, y);
                    f.frame();
                    f.frame();
                };

                f.set(crate::actions::start_rename);
                f.frame();
                board.set_text("fresh");
                right_click(&mut f, "Name");
                assert!(f.rt.state.field_menu.is_some());
                f.press(Key::Escape);
                f.frame();
                assert!(f.rt.state.field_menu.is_none());
                assert!(f.rt.state.inline_edit.is_some());
                right_click(&mut f, "Name");
                pick(&mut f, "Select All");
                right_click(&mut f, "Name");
                pick(&mut f, "Paste");
                let name = f.rt.state.inline_edit.as_ref().map(|e| e.edit.text.clone());
                assert_eq!(name.as_deref(), Some("fresh"));
                assert!(f.path("good.txt").exists());

                f.set(|s| {
                    crate::actions::cancel_inline_edit(s);
                    crate::palette::open(s);
                });
                f.frame();
                right_click(&mut f, "Search commands, folders, and files");
                assert!(f.rt.state.field_menu.is_some());
                f.press(Key::Escape);
                f.frame();
                f.type_text("grid");
                let typed = f.rt.state.palette.as_ref().map(|p| p.edit.text.clone());
                assert_eq!(typed.as_deref(), Some("grid"));
            },
        );
    }

    #[test]
    fn closing_a_text_box_menu_leaves_the_cursor_in_that_box() {
        crate::isolated_test::run(
            "keys::tests::closing_a_text_box_menu_leaves_the_cursor_in_that_box",
            || {
                let mut f = Fixture::new(&["a.txt", "b.txt"]);
                f.rt.hooks.on_field_menu = Some(crate::menus::open_field_menu);
                let peek = |f: &mut Fixture, key: &str| {
                    let field =
                        f.rt.elements()
                            .into_iter()
                            .find(|e| e.role == "textbox" && e.key.as_deref() == Some(key))
                            .unwrap_or_else(|| panic!("no field called {key}"))
                            .rect;
                    let (x, y) = (field[0] + 12.0, field[1] + field[3] / 2.0);
                    f.rt.secondary_down(x, y);
                    f.rt.secondary_up(x, y);
                    f.frame();
                    assert!(f.rt.state.field_menu.is_some());
                    f.press(Key::Escape);
                    f.frame();
                    assert!(f.rt.state.field_menu.is_none());
                };
                f.set(|s| {
                    s.pane_mut().select_all();
                    crate::actions::compress_dialog(s);
                });
                f.frame();
                f.set(|s| {
                    if let Some(crate::state::Dialog::Compress { format, .. }) = &mut s.dialog {
                        *format = tally_core::archive::ArchiveFormat::SevenZip;
                    }
                });
                f.frame();
                peek(&mut f, "compress-password");
                f.type_text("secret");
                let Some(crate::state::Dialog::Compress { name, password, .. }) =
                    &f.rt.state.dialog
                else {
                    panic!("Compress closed");
                };
                assert_eq!(password.text, "secret");
                assert!(!name.text.contains("secret"));
            },
        );
    }

    #[test]
    fn stepping_in_quick_look_shows_one_file_at_a_time() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        std::fs::write(f.path("a.txt"), "some words").unwrap();
        std::fs::create_dir(f.path("folder")).unwrap();
        f.set(crate::actions::refresh);
        until(&mut f, |s| s.pane().entries.len() == 3);
        let (text, folder) = (f.path("a.txt"), f.path("folder"));
        f.set(move |s| s.pane_mut().select_only(text));
        f.press(Key::Text(" ".into()));
        until(&mut f, |s| {
            matches!(
                s.glance.as_ref().map(|g| &g.content),
                Some(crate::state::GlanceContent::Text { .. })
            )
        });
        let bodies = |f: &Fixture| {
            f.rt.elements()
                .iter()
                .filter(|e| e.key.as_deref() == Some("glance-text-body"))
                .count()
        };
        f.frame();
        assert_eq!(bodies(&f), 1);
        f.rt.key(KeyEvent {
            key: Key::Left,
            mods: Mods::default(),
        });
        f.rt.frame(0.016);
        let shown = f.rt.state.glance.as_ref().map(|g| g.entry.path());
        assert_eq!(shown, Some(folder));
        assert_eq!(bodies(&f), 0);
    }

    #[test]
    fn columns_view_keeps_the_open_folder_in_sight_when_narrow() {
        let mut f = Fixture::new(&["a.txt"]);
        std::fs::create_dir(f.path("inside")).unwrap();
        f.rt.set_viewport((420.0, 600.0), 1.0);
        f.set(|s| {
            s.window_size = [420.0, 600.0];
            s.sidebar_open = false;
            s.preview_open = false;
            crate::actions::refresh(s);
            crate::actions::set_view(s, tally_core::config::ViewMode::Miller);
        });
        until(&mut f, |s| s.pane().entries.len() == 2);
        let inside = f.path("inside");
        f.set(move |s| s.pane_mut().select_only(inside));
        until(&mut f, |s| {
            s.pane().miller.len() == s.pane().miller_active + 2
        });
        f.rt.update(|s, tx| {
            crate::runtime::poll(s, 0.0, tx);
        });
        for _ in 0..20 {
            f.frame();
        }
        let pane = f.rt.state.pane();
        let key = format!("miller-{}-{}", pane.id, pane.miller_active);
        let column =
            f.rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(&key))
                .expect("the open folder")
                .rect;
        assert!(
            (0.0..100.0).contains(&column[0])
                && f.rt.state.pane().miller.len() == 2 + pane.miller_active,
            "{column:?}"
        );
    }

    #[test]
    fn narrow_windows_show_the_folder_and_the_whole_path_box() {
        crate::isolated_test::run(
            "keys::tests::narrow_windows_show_the_folder_and_the_whole_path_box",
            || {
                let mut f = Fixture::new(&["a.txt"]);
                std::fs::create_dir(f.path("inside")).unwrap();
                f.rt.set_viewport((400.0, 600.0), 1.0);
                f.set(|s| {
                    s.window_size = [400.0, 600.0];
                    s.sidebar_open = false;
                    s.preview_open = false;
                    s.services
                        .update_config(|c| c.views.miller_column_width = 640.0);
                    crate::actions::refresh(s);
                });
                until(&mut f, |s| s.pane().entries.len() == 2);
                let inside = f.path("inside");
                f.set(move |s| {
                    s.pane_mut().select_only(inside);
                    crate::actions::set_view(s, tally_core::config::ViewMode::Miller);
                });
                until(&mut f, |s| {
                    s.pane().miller.len() == s.pane().miller_active + 2
                });
                for _ in 0..20 {
                    f.rt.update(|s, tx| {
                        crate::runtime::poll(s, 0.0, tx);
                    });
                    f.frame();
                }
                let find = |f: &Fixture, key: &str| {
                    f.rt.elements()
                        .into_iter()
                        .find(|e| e.key.as_deref() == Some(key))
                        .unwrap_or_else(|| panic!("no {key}"))
                        .rect
                };
                let pane = f.rt.state.pane();
                let key = format!("miller-{}-{}", pane.id, pane.miller_active);
                let column = find(&f, &key);
                assert!(
                    (0.0..20.0).contains(&column[0]) && column[2] <= 400.0,
                    "{column:?}"
                );
                f.set(|s| {
                    s.location_edit = Some(rune::TextEdit::new("/holiday/".repeat(20)));
                    let id = crate::services::next_id();
                    crate::actions::track_job(s, id, "Copy");
                });
                f.frame();
                let field = find(&f, "location-field");
                let preview =
                    f.rt.elements()
                        .into_iter()
                        .find(|e| e.label.as_deref() == Some("Show Preview"))
                        .expect("the preview button")
                        .rect;
                assert!(
                    field[0] + field[2] <= preview[0] - 24.0,
                    "{field:?} {preview:?}"
                );
                assert!(preview[0] + preview[2] <= 400.0, "{preview:?}");
            },
        );
    }

    #[test]
    fn a_name_without_spaces_fits_its_tooltip() {
        crate::isolated_test::run(
            "keys::tests::a_name_without_spaces_fits_its_tooltip",
            || {
                let name = format!("{}.txt", "q".repeat(245));
                let mut f = Fixture::new(&[&name]);
                until(&mut f, |s| s.pane().entries.len() == 1);
                f.frame();
                let at =
                    f.rt.elements()
                        .into_iter()
                        .find(|e| e.role == "text" && e.text.as_deref() == Some(&name))
                        .expect("the row")
                        .rect;
                f.rt.pointer_move(at[0] + 20.0, at[1] + at[3] / 2.0);
                for _ in 0..40 {
                    f.frame();
                }
                let tip = f.rt.help_tooltip().expect("a tooltip");
                let (left, width) = (tip.1[0], tip.1[2]);
                assert!(left >= 0.0 && left + width <= SIZE.0, "{tip:?}");
                assert!(width > 300.0 && tip.1[3] > 80.0, "{tip:?}");
            },
        );
    }

    #[test]
    fn return_in_a_picker_for_several_files_sends_them_all() {
        crate::isolated_test::run(
            "keys::tests::return_in_a_picker_for_several_files_sends_them_all",
            || {
                let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt"]);
                let answer = picker(&mut f, serde_json::json!({ "multiple": true }));
                until(&mut f, |s| s.pane().entries.len() == 3);
                f.set(|s| s.pane_mut().select_all());
                f.press(Key::Enter);
                until(&mut f, |s| s.chooser.is_none());
                assert_eq!(answer.recv().unwrap().uris.len(), 3);
            },
        );
    }

    #[test]
    fn leaving_a_picker_from_the_keyboard_sends_nothing() {
        crate::isolated_test::run(
            "keys::tests::leaving_a_picker_from_the_keyboard_sends_nothing",
            || {
                let ctrl = Mods {
                    ctrl: true,
                    ..Mods::default()
                };
                for leave in [
                    "ctrl q",
                    "return on cancel",
                    "return on cancel while saving",
                ] {
                    let mut f = Fixture::new(&["a.txt"]);
                    let save = leave.ends_with("saving");
                    let answer = picker(&mut f, serde_json::json!({ "save": save }));
                    let file = f.path("a.txt");
                    f.set(move |s| s.pane_mut().select_only(file));
                    if leave == "ctrl q" {
                        f.press_with(Key::Command('q'), ctrl);
                    } else {
                        f.focus_button("Cancel");
                        f.press(Key::Enter);
                    }
                    for _ in 0..10 {
                        f.rt.update(|s, tx| {
                            crate::runtime::poll(s, 0.0, tx);
                        });
                        f.frame();
                    }
                    assert!(
                        answer.try_recv().is_ok_and(|sent| sent.cancelled),
                        "{leave}"
                    );
                }
            },
        );
    }

    #[test]
    fn sending_and_connecting_open_from_their_shortcuts() {
        crate::isolated_test::run(
            "keys::tests::sending_and_connecting_open_from_their_shortcuts",
            || {
                let ctrl = Mods {
                    ctrl: true,
                    cmd: true,
                    ..Mods::default()
                };
                let mut f = Fixture::new(&["a.txt"]);
                f.press_with(Key::Command('k'), ctrl);
                assert!(matches!(
                    f.rt.state.dialog,
                    Some(Dialog::ConnectServer { .. })
                ));
                f.press(Key::Escape);
                f.press_with(
                    Key::Command('s'),
                    Mods {
                        shift: true,
                        ..ctrl
                    },
                );
                assert!(f.rt.state.send_picker.is_some());
            },
        );
    }

    #[test]
    fn return_presses_the_ringed_button_in_quick_look() {
        crate::isolated_test::run(
            "keys::tests::return_presses_the_ringed_button_in_quick_look",
            || {
                let mut f = Fixture::new(&["a.txt", "b.txt"]);
                let inner = f.path("inner");
                std::fs::create_dir(&inner).unwrap();
                f.set(|s| s.reload_current());
                until(&mut f, |s| s.pane().entries.len() == 3);
                f.set(move |s| s.pane_mut().select_only(inner));
                let folder = f.rt.state.pane().location.clone();
                f.press(Key::Text(" ".into()));
                assert!(f.rt.state.glance.is_some());
                f.focus_button("Close");
                f.press(Key::Enter);
                f.rt.update(|s, tx| {
                    crate::runtime::poll(s, 0.0, tx);
                });
                assert!(f.rt.state.glance.is_none());
                assert_eq!(f.rt.state.pane().location, folder);
            },
        );
    }

    #[test]
    fn a_picker_for_one_file_never_holds_two() {
        crate::isolated_test::run("keys::tests::a_picker_for_one_file_never_holds_two", || {
            let ctrl = Mods {
                ctrl: true,
                ..Mods::default()
            };
            let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt"]);
            let _answer = picker(&mut f, serde_json::json!({}));
            until(&mut f, |s| s.pane().entries.len() == 3);
            let (a, b, c) = (f.path("a.txt"), f.path("b.txt"), f.path("c.txt"));
            f.set(move |s| {
                let pane = s.pane().id;
                let shift = Mods {
                    shift: true,
                    ..Mods::default()
                };
                crate::actions::click_entry(s, pane, a, Mods::default());
                crate::actions::click_entry(s, pane, b, ctrl);
                crate::actions::click_entry(s, pane, c, shift);
            });
            assert_eq!(f.rt.state.pane().selection.len(), 1);
            f.set(|s| crate::actions::run_command(s, "select-all"));
            assert_eq!(f.rt.state.pane().selection.len(), 1);
        });
    }

    #[test]
    fn a_save_picker_refuses_a_folder_that_cannot_be_written() {
        crate::isolated_test::run(
            "keys::tests::a_save_picker_refuses_a_folder_that_cannot_be_written",
            || {
                use std::os::unix::fs::PermissionsExt;
                let mut f = Fixture::new(&["old.txt"]);
                let answer = picker(
                    &mut f,
                    serde_json::json!({"save": true, "current_name": "new.txt"}),
                );
                let locked = |mode| {
                    let mode = std::fs::Permissions::from_mode(mode);
                    std::fs::set_permissions(f.dir.path(), mode).unwrap();
                };
                locked(0o555);
                f.rt.click(crate::view::CHOOSER_ACCEPT_KEY);
                until(&mut f, |s| {
                    s.chooser.as_ref().is_none_or(|c| c.name_error.is_some())
                });
                std::fs::set_permissions(f.dir.path(), std::fs::Permissions::from_mode(0o755))
                    .unwrap();
                assert_eq!(
                    f.rt.state.chooser.as_ref().and_then(|c| c.name_error),
                    Some(crate::state::SaveNameError::ReadOnlyFolder)
                );
                assert!(answer.try_recv().is_err());
            },
        );
    }

    #[test]
    fn a_picker_for_several_files_waits_for_its_button_after_one_click() {
        crate::isolated_test::run(
            "keys::tests::a_picker_for_several_files_waits_for_its_button_after_one_click",
            || {
                let mut f = Fixture::new(&["a.txt", "b.txt"]);
                f.set(|s| {
                    s.services.update_config(|c| {
                        c.general.activation = tally_core::config::ActivationMode::SingleClick
                    })
                });
                let answer = picker(&mut f, serde_json::json!({ "multiple": true }));
                until(&mut f, |s| s.pane().entries.len() == 2);
                let file = f.path("a.txt");
                f.set(move |s| {
                    let pane = s.pane().id;
                    crate::actions::click_entry(s, pane, file, Mods::default());
                });
                for _ in 0..10 {
                    f.rt.update(|s, tx| {
                        crate::runtime::poll(s, 0.0, tx);
                    });
                    f.frame();
                }
                assert!(f.rt.state.chooser.is_some());
                f.rt.click(crate::view::CHOOSER_ACCEPT_KEY);
                until(&mut f, |s| s.chooser.is_none());
                assert_eq!(answer.recv().unwrap().uris.len(), 1);
            },
        );
    }

    #[test]
    fn a_custom_accent_is_picked_beside_its_button_and_reset() {
        crate::isolated_test::run(
            "keys::tests::a_custom_accent_is_picked_beside_its_button_and_reset",
            || {
                let mut f = Fixture::new(&["a.txt"]);
                let accent = |f: &Fixture| f.rt.state.services.config().appearance.accent.clone();
                let press = |f: &mut Fixture, label: &str| {
                    let at =
                        f.rt.elements()
                            .into_iter()
                            .find(|e| e.role == "button" && e.label.as_deref() == Some(label))
                            .unwrap_or_else(|| panic!("no button called {label}"))
                            .rect;
                    let (x, y) = (at[0] + at[2] / 2.0, at[1] + at[3] / 2.0);
                    f.rt.pointer_move(x, y);
                    f.rt.pointer_down(x, y);
                    f.rt.pointer_up(x, y);
                    f.frame();
                    f.frame();
                };
                f.set(|s| crate::actions::show_settings(s, Some(1)));
                f.frame();
                press(&mut f, "Custom");
                let square =
                    f.rt.elements()
                        .into_iter()
                        .find(|e| e.key.as_deref() == Some("square"))
                        .expect("a palette")
                        .rect;
                let (x, y) = (square[0] + square[2] - 1.0, square[1] + 1.0);
                f.rt.pointer_move(x, y);
                f.rt.pointer_down(x, y);
                f.rt.pointer_up(x, y);
                f.frame();
                let picked = accent(&f).expect("a colour");
                assert!(rune::color::hex(&picked).is_some(), "{picked}");
                f.press(Key::Escape);
                assert!(
                    f.rt.state
                        .settings
                        .as_ref()
                        .is_some_and(|s| s.accent.is_none())
                );
                press(&mut f, "Custom");
                let hex = accent(&f).unwrap();
                let field =
                    f.rt.elements()
                        .into_iter()
                        .filter(|e| e.path.contains("accent"))
                        .find(|e| e.text.as_deref() == Some(hex.as_str()))
                        .expect("a box with the colour's code")
                        .rect;
                let (x, y) = (field[0] + field[2] / 2.0, field[1] + field[3] / 2.0);
                f.rt.pointer_move(x, y);
                f.rt.pointer_down(x, y);
                f.rt.pointer_up(x, y);
                f.frame();
                f.type_text("1");
                assert!(f.rt.state.settings.as_ref().unwrap().search.text.is_empty());
                press(&mut f, "Use Default");
                assert_eq!(accent(&f), None);
            },
        );
    }

    #[test]
    fn any_accent_stays_readable() {
        for dark in [true, false] {
            for accent in ["#000000", "#ffffff", "#ffff00", "#00001a", "nonsense"] {
                let k = crate::view::themed_kit(Some(accent), dark);
                let lum = |c: rune::Color| c.luminance() + 0.05;
                let (ink, paper) = (lum(k.c.text_accent), lum(k.c.bg_base));
                assert!(ink.max(paper) / ink.min(paper) >= 4.0, "{accent} {dark}");
            }
        }
    }

    #[test]
    fn a_list_column_dragged_far_stays_and_drags_back() {
        crate::isolated_test::run(
            "keys::tests::a_list_column_dragged_far_stays_and_drags_back",
            || {
                let mut f = Fixture::new(&["a.txt", "b.txt"]);
                f.set(|s| {
                    s.services.update_config(|c| c.columns.type_width = 2000.0);
                    crate::actions::set_view(s, tally_core::config::ViewMode::List);
                });
                f.frame();
                let column = |f: &Fixture| {
                    f.rt.elements()
                        .into_iter()
                        .find(|e| e.key.as_deref() == Some("column-Type"))
                        .expect("the Type column")
                        .rect
                };
                let drag = |f: &mut Fixture, by: f32| {
                    let at = column(f);
                    let grip =
                        f.rt.elements()
                            .into_iter()
                            .filter(|e| e.key.as_deref() == Some("column-grip"))
                            .min_by(|a, b| {
                                let off = |e: [f32; 4]| (e[0] + e[2] / 2.0 - at[0]).abs();
                                off(a.rect).total_cmp(&off(b.rect))
                            })
                            .expect("a grip")
                            .rect;
                    let (x, y) = (grip[0] + grip[2] / 2.0, grip[1] + grip[3] / 2.0);
                    f.rt.pointer_move(x, y);
                    f.rt.pointer_down(x, y);
                    f.rt.pointer_move(x + by / 2.0, y);
                    f.rt.pointer_move(x + by, y);
                    f.rt.pointer_up(x + by, y);
                    for _ in 0..10 {
                        f.frame();
                    }
                };
                let usual = column(&f)[2];
                drag(&mut f, -900.0);
                let wide = column(&f)[2];
                assert!(wide > usual, "{wide} {usual}");
                drag(&mut f, 60.0);
                assert!(column(&f)[2] < wide);
            },
        );
    }

    #[test]
    fn escape_from_chrome_keeps_the_selection_and_space_opens_quick_look() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        let selected = f.rt.state.pane().selection.clone();
        f.press(Key::Tab);
        f.press(Key::Tab);
        assert_ne!(f.focused_key(), Some(pane_key(&f)));
        f.press(Key::Escape);
        assert_pane_ring(&f, "Escape from chrome");
        assert_eq!(f.rt.state.pane().selection, selected);
        f.press(Key::Text(" ".into()));
        assert!(f.rt.state.glance.is_some(), "Space should open Quick Look");
        f.press(Key::Escape);
        assert!(f.rt.state.glance.is_none());
        assert_pane_ring(&f, "closing Quick Look");
        f.press(Key::Down);
        assert_eq!(f.rt.state.pane().cursor, Some(f.path("b.txt")));
    }

    #[test]
    fn quick_look_after_a_click_leaves_no_ring_behind() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        let pane = pane_key(&f);
        for close in [Key::Text(" ".into()), Key::Escape] {
            f.rt.click(&pane);
            f.frame();
            assert!(!f.focused().is_some_and(|(_, ring)| ring));
            f.press(Key::Down);
            f.press(Key::Text(" ".into()));
            assert!(f.rt.state.glance.is_some());
            f.press(close);
            assert!(f.rt.state.glance.is_none());
            assert!(!f.focused().is_some_and(|(_, ring)| ring));
        }
    }

    #[test]
    fn closing_a_modal_or_context_menu_from_the_keyboard_refocuses_the_pane() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.press(Key::Escape);
        let file = f.path("a.txt");
        f.set(|s| crate::actions::open_properties(s, file));
        assert!(matches!(f.rt.state.dialog, Some(Dialog::Properties { .. })));
        f.press(Key::Tab);
        f.press(Key::Escape);
        assert!(f.rt.state.dialog.is_none());
        assert_pane_ring(&f, "closing Properties");

        f.press_with(Key::Function(10), shift());
        assert!(f.rt.state.context_menu.is_some());
        f.press(Key::Escape);
        assert!(f.rt.state.context_menu.is_none());
        assert_pane_ring(&f, "closing the context menu");
        f.press(Key::Down);
        assert_eq!(f.rt.state.pane().cursor, Some(f.path("a.txt")));
    }

    #[test]
    fn escape_cancels_one_layer_at_a_time() {
        let mut f = Fixture::new(&["a.txt"]);
        f.set(|s| crate::actions::show_settings(s, None));
        let file = f.path("a.txt");
        f.set(|s| crate::actions::open_properties(s, file));
        f.press(Key::Escape);
        assert!(f.rt.state.dialog.is_none());
        assert!(
            f.rt.state.settings.is_some(),
            "Escape closed Settings with the dialog"
        );
        f.press(Key::Escape);
        assert!(f.rt.state.settings.is_none());
        assert_eq!(
            f.rt.state.pane().selection.len(),
            1,
            "Escape reached the file view"
        );
    }

    #[test]
    fn return_never_deletes_permanently() {
        let mut f = Fixture::new(&["a.txt"]);
        f.press_with(Key::Delete, shift());
        let file = f.path("a.txt");
        f.assert_return_never_confirms("Delete Permanently", |s| {
            matches!(s.dialog, Some(Dialog::ConfirmDelete { .. })) && file.exists()
        });
        f.press(Key::Escape);
        assert!(f.rt.state.dialog.is_none());
        assert!(file.exists());
    }

    #[test]
    fn a_narrow_window_comes_back_with_its_side_panels_put_away() {
        for (width, shown) in [(400.0, false), (1600.0, true)] {
            let mut f = Fixture::new(&["a.txt"]);
            f.set(|s| {
                s.window_size[0] = width;
                (s.sidebar_open, s.preview_open) = (false, false);
                s.apply_def(tally_core::agent::WindowDef {
                    show_sidebar: Some(true),
                    show_preview: Some(true),
                    ..Default::default()
                });
                assert_eq!((s.sidebar_open, s.preview_open), (shown, shown));
                assert_eq!((s.sidebar_tucked, s.preview_tucked), (!shown, !shown));
            });
        }
    }

    #[test]
    fn a_missing_folder_says_so_in_every_view() {
        use tally_core::config::ViewMode;
        for view in [ViewMode::List, ViewMode::Grid, ViewMode::Miller] {
            let mut f = Fixture::new(&["a.txt"]);
            let gone = Location::local(f.path("gone"));
            let config = f.rt.state.services.config();
            f.set(|s| {
                let listing = tally_core::listing::list(&gone, Default::default());
                let pane = s.pane_mut();
                pane.location = gone;
                pane.view = view;
                pane.apply_listing(listing, Default::default(), &config);
            });
            assert!(
                f.rt.elements()
                    .iter()
                    .any(|e| e.key.as_deref() == Some("pane-error-more-info")),
                "{view:?}"
            );
        }
    }

    #[test]
    fn return_moves_what_was_dropped_when_asked() {
        let mut f = Fixture::new(&["a.txt"]);
        let dest = f.path("Out");
        std::fs::create_dir(&dest).unwrap();
        let paths = vec![f.path("a.txt")];
        let to = dest.clone();
        f.set(|s| s.dialog = Some(Dialog::Drop { paths, dest: to }));
        f.press(Key::Enter);
        assert!(f.rt.state.dialog.is_none());
        until(&mut f, |_| dest.join("a.txt").exists());
    }

    #[test]
    fn return_presses_the_focused_dialog_button() {
        crate::isolated_test::run(
            "keys::tests::return_presses_the_focused_dialog_button",
            || {
                let mut f = Fixture::new(&["a.txt"]);
                f.set(|s| s.dialog = Some(Dialog::Quit));
                f.focus_button("Cancel");
                f.press(Key::Enter);
                assert!(f.rt.state.dialog.is_none());
                assert!(f.rt.state.leaving.is_none());

                f.set(|s| s.dialog = Some(Dialog::Quit));
                f.press(Key::Enter);
                assert!(f.rt.state.dialog.is_none());
                assert!(matches!(
                    f.rt.state.leaving,
                    Some(crate::state::Leaving::Stopping { .. })
                ));
            },
        );
    }

    #[test]
    fn return_still_quits_when_the_work_ends_under_the_open_dialog() {
        crate::isolated_test::run(
            "keys::tests::return_still_quits_when_the_work_ends_under_the_open_dialog",
            || {
                let mut f = Fixture::new(&["a.txt"]);
                let into = f.path("sub");
                std::fs::create_dir(&into).unwrap();
                std::fs::write(into.join("a.txt"), "there").unwrap();
                let file = f.path("a.txt");
                f.set(|s| s.dialog = Some(Dialog::Quit));
                f.rt.update(|s, _| {
                    crate::actions::paste_paths(s, vec![file], into, false);
                });
                until(&mut f, |s| !s.conflicts.is_empty());
                f.frame();
                assert!(f.rt.state.services.working());
                f.set(|s| s.dialog = None);
                f.set(|s| s.dialog = Some(Dialog::Quit));
                f.frame();
                let (_, _, reply, _) = f.rt.state.conflicts.remove(0);
                reply.send(ConflictChoice::Skip).unwrap();
                until(&mut f, |s| s.jobs.iter().all(|job| !job.running));
                f.frame();
                f.frame();
                f.press(Key::Enter);
                assert!(matches!(
                    f.rt.state.leaving,
                    Some(crate::state::Leaving::Stopping { .. })
                ));
            },
        );
    }

    #[test]
    fn return_keeps_both_when_that_button_is_focused() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        let (reply, answers) = crossbeam_channel::unbounded();
        let conflict = conflict(&f);
        f.set(|s| {
            s.conflicts.push((1, conflict.clone(), reply, false));
            s.dialog = Some(Dialog::Conflict {
                conflict,
                apply_to_all: false,
            });
        });
        f.focus_button("Keep Both");
        f.press(Key::Enter);
        assert!(matches!(answers.try_recv(), Ok(ConflictChoice::KeepBoth)));
    }

    #[test]
    fn return_never_empties_trash() {
        let mut f = Fixture::new(&["a.txt"]);
        let entry = f.rt.state.pane().cursor_entry().cloned().unwrap();
        f.set(|s| {
            s.dialog = Some(Dialog::EmptyTrash {
                targets: vec![DeleteTarget::selected(&entry)],
                size: 1,
            })
        });
        let file = f.path("a.txt");
        f.assert_return_never_confirms("Empty Trash", |s| {
            matches!(s.dialog, Some(Dialog::EmptyTrash { .. })) && file.exists()
        });
        f.press(Key::Escape);
        assert!(f.rt.state.dialog.is_none());
    }

    #[test]
    fn return_never_replaces_a_saved_file() {
        let mut f = Fixture::new(&["a.txt"]);
        let file = f.path("a.txt");
        f.set(|s| s.dialog = Some(Dialog::ReplaceSave(vec![file])));
        f.assert_return_never_confirms("Replace", |s| {
            matches!(s.dialog, Some(Dialog::ReplaceSave(_)))
        });
        f.press(Key::Escape);
        assert!(f.rt.state.dialog.is_none());
    }

    fn conflict(f: &Fixture) -> Conflict {
        Conflict {
            source: f.path("a.txt"),
            destination: f.path("b.txt"),
            is_dir: false,
            top_level: true,
        }
    }

    #[test]
    fn return_never_replaces_on_conflict_and_escape_cancels() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        let (reply, answers) = crossbeam_channel::unbounded();
        let conflict = conflict(&f);
        f.set(|s| {
            s.conflicts.push((1, conflict.clone(), reply, false));
            s.dialog = Some(Dialog::Conflict {
                conflict,
                apply_to_all: false,
            });
        });
        let open = |s: &Ui| matches!(s.dialog, Some(Dialog::Conflict { .. }));
        f.assert_return_never_answers(open);
        f.assert_return_never_confirms("Replace", open);
        assert!(answers.try_recv().is_err(), "Return answered the conflict");
        f.press(Key::Escape);
        assert!(answers.try_recv().is_err(), "Escape answered the conflict");
        assert!(f.rt.state.cancelling_jobs.contains(&1));
        assert!(f.rt.state.dialog.is_none());
        assert!(f.rt.state.conflicts.is_empty());
    }

    #[test]
    fn page_keys_move_by_what_is_on_screen() {
        let names: Vec<String> = (0..200).map(|i| format!("{i:03}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut f = Fixture::new(&names);
        f.set(|s| {
            let id = s.pane().id;
            s.focus = crate::state::FocusArea::View;
            s.find_pane_mut(id).unwrap().view = tally_core::config::ViewMode::List;
        });
        f.press(Key::Home);
        let shown =
            f.rt.elements()
                .into_iter()
                .filter(|e| e.role == "option" && e.visible[3] >= e.rect[3] - 0.5)
                .count();
        let place = |f: &Fixture| {
            let cursor = f.rt.state.pane().cursor.clone().unwrap();
            f.rt.state.pane().visible_place(&cursor).unwrap()
        };
        let start = place(&f);
        f.press(Key::PageDown);
        let moved = place(&f) - start;
        assert!(
            moved.abs_diff(shown) <= 2,
            "{moved} rows, {shown} on screen"
        );
        f.press(Key::PageUp);
        assert_eq!(place(&f), start);
    }

    #[test]
    fn a_queued_conflict_blocks_background_shortcuts() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        let file = f.path("a.txt");
        let (reply, answers) = crossbeam_channel::unbounded();
        let conflict = conflict(&f);
        f.set(|s| {
            crate::actions::open_properties(s, file);
            s.conflicts.push((1, conflict, reply, false));
        });
        assert!(matches!(f.rt.state.dialog, Some(Dialog::Properties { .. })));
        f.press(Key::Escape);
        assert!(
            matches!(f.rt.state.dialog, Some(Dialog::Conflict { .. })),
            "the queued conflict should become the open dialog"
        );
        f.press_with(Key::Delete, shift());
        assert!(matches!(f.rt.state.dialog, Some(Dialog::Conflict { .. })));
        f.press(Key::Down);
        assert_eq!(f.rt.state.pane().cursor, Some(f.path("a.txt")));
        assert!(answers.try_recv().is_err());
        f.press(Key::Escape);
        assert!(answers.try_recv().is_err(), "Escape answered the conflict");
        assert!(f.rt.state.cancelling_jobs.contains(&1));
        assert!(f.rt.state.dialog.is_none());
    }

    fn apps(count: usize) -> Vec<tally_core::xdg::AppEntry> {
        (0..count)
            .map(|i| tally_core::xdg::AppEntry {
                id: format!("app{i:02}.desktop"),
                name: format!("Editor {i:02}"),
                icon: None,
                comment: None,
            })
            .collect()
    }

    pub(crate) fn until(f: &mut Fixture, done: impl Fn(&Ui) -> bool) {
        let mut seen = false;
        crate::patience::wait_shown("the window", || {
            f.rt.update(|s, tx| {
                crate::runtime::poll(s, 0.0, tx);
            });
            f.frame();
            seen |= done(&f.rt.state);
            seen && f.rt.state.services.quiet(f.rt.state.id)
        });
    }

    fn listed(s: &Ui, title: &str) -> bool {
        !s.pane().loading && s.pane().location.title() == title
    }

    #[test]
    fn the_back_and_forward_mouse_buttons_walk_the_history() {
        let mut f = Fixture::new(&[]);
        let inner = f.path("Inner");
        std::fs::create_dir(&inner).unwrap();
        let outer = f.rt.state.pane().location.title();
        f.set(|s| s.navigate(Location::local(inner)));
        until(&mut f, |s| listed(s, "Inner"));
        let (x, y) = (SIZE.0 / 2.0, SIZE.1 / 2.0);
        for (button, title) in [
            (rune::PointerButton::Back, outer.as_str()),
            (rune::PointerButton::Forward, "Inner"),
        ] {
            f.rt.button_down(x, y, button);
            f.rt.button_up(x, y, button);
            until(&mut f, |s| listed(s, title));
        }
    }

    #[test]
    fn a_typed_path_keeps_its_capital_letters_and_only_real_folders_are_recent() {
        crate::isolated_test::run(
            "keys::tests::a_typed_path_keeps_its_capital_letters_and_only_real_folders_are_recent",
            || {
                let mut f = Fixture::new(&[]);
                let real = f.path("Real");
                std::fs::create_dir(&real).unwrap();
                for (typed, exists) in [(f.path("Gone"), false), (real, true)] {
                    f.set(crate::palette::open);
                    f.set(|s| {
                        let palette = s.palette.as_mut().unwrap();
                        palette.edit.replace_text(typed.display().to_string());
                    });
                    f.press(Key::Enter);
                    let title = typed.file_name().unwrap().to_string_lossy().into_owned();
                    until(&mut f, |s| listed(s, &title));
                    assert_eq!(f.rt.state.pane().error.is_none(), exists);
                    let recent = f.rt.state.services.state.lock().recent_decoded(1);
                    assert_eq!(recent.contains(&Location::local(typed)), exists);
                }
            },
        );
    }

    #[test]
    fn a_bad_pattern_stays_in_the_rename_dialog_until_it_is_mended() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.set(|s| s.pane_mut().select_all());
        f.press(Key::Function(2));
        f.set(|s| {
            let Some(Dialog::BatchRename { find, regex, .. }) = &mut s.dialog else {
                panic!("no rename dialog");
            };
            find.replace_text("([");
            *regex = true;
        });
        f.set(crate::actions::confirm_batch_rename);
        let refused = |s: &Ui| {
            matches!(
                &s.dialog,
                Some(Dialog::BatchRename {
                    problem: Some(crate::state::RenameProblem::Find(why)),
                    ..
                }) if why == "Unclosed character class"
            )
        };
        until(&mut f, refused);
        f.press(Key::Text("a".into()));
        assert!(matches!(
            &f.rt.state.dialog,
            Some(Dialog::BatchRename { problem: None, .. })
        ));
    }

    #[test]
    fn properties_adds_up_everything_selected() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        let folder = f.path("Folder");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("c.txt"), "xyz").unwrap();
        let location = f.rt.state.pane().location.clone();
        f.set(|s| s.navigate(location));
        until(&mut f, |s| s.pane().entries.len() == 3 && !s.pane().loading);
        f.set(|s| s.pane_mut().select_all());
        f.set(|s| crate::actions::open_properties(s, folder));
        until(&mut f, |s| s.pane().selected_totals().unmeasured == 0);
        assert_eq!(f.rt.state.pane().selected_totals().size, 5);
        let shown = |wanted: &str| {
            f.rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some(wanted))
        };
        assert!(shown("3 items selected"));
        assert!(shown(&tally_core::entry::format_size(5)));
    }

    #[test]
    fn arrows_in_a_grouped_grid_land_on_the_line_below() {
        let mut f = Fixture::new(&["a.bin", "b.txt", "c.txt"]);
        for name in ["Dir1", "Dir2", "Dir3"] {
            std::fs::create_dir(f.path(name)).unwrap();
        }
        let here = f.rt.state.pane().location.clone();
        f.set(|s| s.navigate(here));
        until(&mut f, |s| s.pane().entries.len() == 6 && !s.pane().loading);
        f.set(|s| {
            let pane = s.pane_mut();
            pane.view = tally_core::config::ViewMode::Grid;
            pane.group = tally_core::entry::GroupKey::Type;
            pane.rebuild_rows();
        });
        let second = f.path("Dir2");
        f.set(|s| s.pane_mut().select_only(second));
        let mut seen = Vec::new();
        for key in [Key::Down, Key::Down, Key::Down, Key::Up, Key::Up] {
            f.press(key);
            let cursor = f.rt.state.pane().cursor.clone().unwrap();
            seen.push(cursor.file_name().unwrap().to_string_lossy().into_owned());
        }
        assert_eq!(seen, ["a.bin", "b.txt", "c.txt", "a.bin", "Dir1"]);
    }

    #[test]
    fn home_in_a_grouped_grid_shows_the_first_heading() {
        let names: Vec<String> = (0..400).map(|i| format!("{i:03}.txt")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut f = Fixture::new(&names);
        f.set(|s| {
            let pane = s.pane_mut();
            pane.view = tally_core::config::ViewMode::Grid;
            pane.group = tally_core::entry::GroupKey::Type;
            pane.rebuild_rows();
        });
        for key in [Key::End, Key::Home] {
            f.press(key);
            for _ in 0..30 {
                f.frame();
            }
        }
        let elements = f.rt.elements();
        let top = |suffix: &str| {
            let found =
                |e: &&rune::ElementInfo| e.key.as_deref().is_some_and(|key| key.ends_with(suffix));
            elements.iter().find(found).unwrap().rect[1]
        };
        assert!(top("g0") >= top("-scroll-1-scroll"));
    }

    #[test]
    fn picking_a_group_closes_the_menu_and_an_open_menu_keeps_its_keys() {
        let mut f = Fixture::new(&["a.bin", "b.txt", "c.txt"]);
        f.set(|s| {
            s.menus.display_open = true;
            s.menus.group_sub_open = true;
        });
        for _ in 0..30 {
            f.frame();
        }
        let before = f.rt.state.pane().cursor.clone();
        f.press_with(
            Key::Down,
            Mods {
                shift: true,
                ..Mods::default()
            },
        );
        assert_eq!(f.rt.state.pane().cursor, before);
        assert_eq!(f.rt.state.pane().selection.len(), 1);
        let [x, y, w, h] =
            f.rt.elements()
                .into_iter()
                .find(|e| e.role.starts_with("menuitem") && e.label.as_deref() == Some("Type"))
                .unwrap()
                .rect;
        f.rt.pointer_move(x + w / 2.0, y + h / 2.0);
        f.rt.pointer_down(x + w / 2.0, y + h / 2.0);
        f.rt.pointer_up(x + w / 2.0, y + h / 2.0);
        f.frame();
        assert_eq!(f.rt.state.pane().group, tally_core::entry::GroupKey::Type);
        assert!(!f.rt.state.menus.display_open);
        f.press(Key::Down);
        assert_ne!(f.rt.state.pane().cursor, before);
    }

    #[test]
    fn a_renamed_file_stays_selected_and_a_deleted_one_selects_nothing_else() {
        let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt", "d.txt"]);
        let old = f.path("c.txt");
        f.set(|s| s.pane_mut().select_only(old.clone()));
        f.press(Key::Function(2));
        f.set(|s| {
            let edit = &mut s.inline_edit.as_mut().unwrap().edit;
            edit.replace_text("e.txt");
        });
        f.set(crate::actions::commit_inline_edit);
        let new = f.path("e.txt");
        until(&mut f, |s| {
            s.pane().entry(&old).is_none() && !s.pane().loading
        });
        let pane = f.rt.state.pane();
        assert_eq!(pane.cursor.as_ref(), Some(&new));
        assert_eq!(pane.selection.iter().collect::<Vec<_>>(), [new]);

        let gone = f.path("b.txt");
        f.set(|s| s.pane_mut().select_only(gone.clone()));
        std::fs::remove_file(&gone).unwrap();
        f.set(crate::actions::refresh);
        until(&mut f, |s| {
            s.pane().entry(&gone).is_none() && !s.pane().loading
        });
        let pane = f.rt.state.pane();
        assert!(pane.selection.is_empty());
        assert_eq!(pane.cursor, Some(f.path("d.txt")));
    }

    #[test]
    fn undo_and_redo_of_a_rename_keep_the_file_selected() {
        crate::isolated_test::run(
            "keys::tests::undo_and_redo_of_a_rename_keep_the_file_selected",
            || {
                let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt"]);
                let (old, new) = (f.path("a.txt"), f.path("z.txt"));
                f.set(|s| s.pane_mut().select_only(old.clone()));
                f.press(Key::Function(2));
                f.set(|s| {
                    let edit = &mut s.inline_edit.as_mut().unwrap().edit;
                    edit.replace_text("z.txt");
                });
                f.set(crate::actions::commit_inline_edit);
                for (gone, here, next) in
                    [(&old, &new, "undo"), (&new, &old, "redo"), (&old, &new, "")]
                {
                    until(&mut f, |s| {
                        s.pane().entry(gone).is_none() && !s.pane().loading && !s.services.working()
                    });
                    let pane = f.rt.state.pane();
                    assert_eq!(pane.cursor.as_ref(), Some(here));
                    assert_eq!(
                        pane.selection.iter().collect::<Vec<_>>(),
                        std::slice::from_ref(here)
                    );
                    f.rt.update(|s, _| crate::actions::run_command(s, next));
                }
            },
        );
    }

    #[test]
    fn long_text_lines_fit_the_quick_look_card_in_a_narrow_window() {
        let mut f = Fixture::new(&["a.txt"]);
        let file = f.path("a.txt");
        std::fs::write(
            &file,
            format!("{}\n{}", "some words ".repeat(20), "x".repeat(300)),
        )
        .unwrap();
        f.set(|s| {
            s.pane_mut().select_only(file.clone());
        });
        f.rt.set_viewport((800.0, SIZE.1), 1.0);
        f.set(crate::actions::open_glance);
        until(&mut f, |s| {
            s.glance.as_ref().is_some_and(|glance| {
                !matches!(glance.content, crate::state::GlanceContent::Loading)
            })
        });
        f.frame();
        let shown =
            f.rt.elements()
                .into_iter()
                .find(|e| {
                    e.text
                        .as_deref()
                        .is_some_and(|text| text.starts_with("some words"))
                })
                .expect("the text of the file");
        let card =
            f.rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("glance-text-body"))
                .unwrap();
        assert!(shown.rect[3] > 6.0 * 18.0, "{:?}", shown.rect);
        assert!(card.rect[3] >= shown.rect[3], "{:?}", card.rect);
    }

    #[test]
    fn select_all_in_quick_look_copies_the_whole_file() {
        let mut f = Fixture::new(&["a.txt"]);
        let mut written: String = (0..2000).map(|line| format!("line {line}\n\n")).collect();
        written.push_str(&"one long line, ".repeat(2000));
        written.push_str("\r\nend\n");
        std::fs::write(f.path("a.txt"), &written).unwrap();
        let clipboard = rune::clipboard::memory();
        f.rt.use_clipboard(&clipboard);
        f.set(|s| s.reload_current());
        until(&mut f, |s| !s.pane().loading);
        f.set(crate::actions::open_glance);
        until(&mut f, |s| {
            s.glance.as_ref().is_some_and(|glance| {
                matches!(glance.content, crate::state::GlanceContent::Text { .. })
            })
        });
        let first =
            f.rt.elements()
                .into_iter()
                .find(|e| {
                    e.text
                        .as_deref()
                        .is_some_and(|text| text.starts_with("line 0"))
                })
                .expect("the text of the file")
                .rect;
        f.rt.pointer_down(first[0] + 2.0, first[1] + 2.0);
        f.rt.pointer_up(first[0] + 2.0, first[1] + 2.0);
        f.frame();
        let ctrl = Mods {
            ctrl: true,
            cmd: true,
            ..Mods::default()
        };
        f.press_with(Key::Command('a'), ctrl);
        f.press_with(Key::Command('c'), ctrl);
        let copied = clipboard.text().expect("something copied");
        assert_eq!(*copied, written);
    }

    #[test]
    fn shift_arrows_skip_within_sound_and_plain_arrows_change_file() {
        let mut f = Fixture::new(&["a.wav", "b.wav"]);
        let rate = 8000u32;
        let data = rate * 2 * 30;
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
        wav.extend_from_slice(&rate.to_le_bytes());
        wav.extend_from_slice(&(rate * 2).to_le_bytes());
        wav.extend_from_slice(b"\x02\0\x10\0data");
        wav.extend_from_slice(&data.to_le_bytes());
        wav.resize(wav.len() + data as usize, 0);
        for name in ["a.wav", "b.wav"] {
            std::fs::write(f.path(name), &wav).unwrap();
        }
        f.set(|s| s.reload_current());
        until(&mut f, |s| !s.pane().loading);
        let first = f.path("a.wav");
        f.set(|s| s.pane_mut().select_only(first.clone()));
        f.set(crate::actions::open_glance);
        let player = |s: &Ui| s.glance.as_ref().and_then(|glance| glance.player.clone());
        until(&mut f, |s| {
            player(s).is_some_and(|player| player.duration().is_some())
        });
        let shift = Mods {
            shift: true,
            ..Mods::default()
        };
        f.press_with(Key::Right, shift);
        f.press_with(Key::Right, shift);
        until(&mut f, |s| {
            player(s).is_some_and(|player| (player.time() - 10.0).abs() < 0.5)
        });
        f.press_with(Key::Left, shift);
        until(&mut f, |s| {
            player(s).is_some_and(|player| (player.time() - 5.0).abs() < 0.5)
        });
        assert_eq!(f.rt.state.glance.as_ref().unwrap().entry.path(), first);
        f.press(Key::Right);
        assert_eq!(
            f.rt.state.glance.as_ref().unwrap().entry.path(),
            f.path("b.wav")
        );
    }

    #[test]
    fn quick_look_lays_out_a_table_from_a_comma_file() {
        let mut f = Fixture::new(&["people.csv"]);
        std::fs::write(f.path("people.csv"), "name,age\nBo,7\n").unwrap();
        f.set(|s| s.reload_current());
        until(&mut f, |s| !s.pane().loading);
        let path = f.path("people.csv");
        f.set(|s| s.pane_mut().select_only(path.clone()));
        f.set(crate::actions::open_glance);
        until(&mut f, |s| {
            matches!(
                &s.glance.as_ref().unwrap().content,
                crate::state::GlanceContent::Table(table) if &*table.header == "name  age"
            )
        });
        f.frame();
        let shown: Vec<String> =
            f.rt.elements()
                .into_iter()
                .filter_map(|element| element.text)
                .collect();
        assert!(shown.iter().any(|text| text == "Bo    7"), "{shown:?}");
    }

    fn keyed(f: &Fixture, key: &str) -> bool {
        f.rt.elements()
            .iter()
            .any(|e| e.key.as_deref() == Some(key))
    }

    fn paper(pages: usize) -> Vec<u8> {
        let kids: Vec<String> = (0..pages).map(|at| format!("{} 0 R", at + 3)).collect();
        let mut objects = vec![
            "<</Type/Catalog/Pages 2 0 R>>".to_owned(),
            format!(
                "<</Type/Pages/Kids[{}]/Count {pages}/MediaBox[0 0 200 300]>>",
                kids.join(" ")
            ),
        ];
        objects.extend((0..pages).map(|_| "<</Type/Page/Parent 2 0 R>>".to_owned()));
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (at, object) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend(format!("{} 0 obj\n{object}\nendobj\n", at + 1).bytes());
        }
        let start = pdf.len();
        let size = objects.len() + 1;
        pdf.extend(format!("xref\n0 {size}\n0000000000 65535 f \n").bytes());
        for offset in offsets {
            pdf.extend(format!("{offset:010} 00000 n \n").bytes());
        }
        pdf.extend(
            format!("trailer\n<</Size {size}/Root 1 0 R>>\nstartxref\n{start}\n%%EOF\n").bytes(),
        );
        pdf
    }

    #[test]
    fn a_page_stays_up_until_the_next_one_is_drawn() {
        if ["pdftoppm", "pdfinfo", "bwrap"]
            .iter()
            .any(|tool| tally_core::xdg::which(tool).is_none())
        {
            return;
        }
        const PAGES: u32 = 12;
        let mut f = Fixture::new(&["paper.pdf"]);
        let file = f.path("paper.pdf");
        std::fs::write(&file, paper(PAGES as usize)).unwrap();
        f.set(|s| s.reload_current());
        until(&mut f, |s| !s.pane().loading);
        f.set(|s| s.pane_mut().select_only(file.clone()));
        f.set(crate::actions::open_glance);
        let shown = |s: &Ui| s.glance.as_ref().unwrap().paper.shown_page();
        let labelled = |f: &Fixture, page: u32| {
            f.rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some(&format!("Page {page} of {PAGES}")))
        };
        until(&mut f, |s| {
            s.glance.as_ref().is_some_and(|g| g.settled) && shown(s) == Some(1)
        });
        f.frame();
        assert!(labelled(&f, 1));
        for page in 2..=PAGES {
            f.press(Key::Right);
            assert!(labelled(&f, page));
            assert!(keyed(&f, "glance-image"), "page {page} left a gap");
            assert!(keyed(&f, "image-preview-zoom-level"));
        }
        until(&mut f, |s| shown(s) == Some(PAGES));
    }

    #[test]
    fn move_to_takes_the_files_to_the_folder_opened_next() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        let (inner, file) = (f.path("inner"), f.path("a.txt"));
        std::fs::create_dir(&inner).unwrap();
        f.set(|s| s.pane_mut().select_only(file.clone()));
        f.set(|s| crate::actions::run_command(s, "move-to"));
        assert!(keyed(&f, "move-bar"));
        assert!(crate::actions::move_destination(&f.rt.state).is_err());
        f.set(crate::actions::finish_move);
        assert!(f.rt.state.moving.is_some());
        f.set(|s| s.navigate(Location::local(inner.clone())));
        until(&mut f, |s| listed(s, "inner"));
        f.set(crate::actions::finish_move);
        assert!(!keyed(&f, "move-bar"));
        until(&mut f, |s| s.pane().entry(&inner.join("a.txt")).is_some());
        assert!(!file.exists());
    }

    #[test]
    fn a_folder_is_never_moved_into_itself() {
        let mut f = Fixture::new(&["a.txt"]);
        let inner = f.path("inner");
        std::fs::create_dir(&inner).unwrap();
        f.set(|s| s.reload_current());
        until(&mut f, |s| s.pane().entry(&inner).is_some());
        f.set(|s| s.pane_mut().select_only(inner.clone()));
        f.set(|s| crate::actions::run_command(s, "move-to"));
        f.set(|s| s.navigate(Location::local(inner.clone())));
        until(&mut f, |s| listed(s, "inner"));
        f.set(crate::actions::finish_move);
        assert!(f.rt.state.moving.is_some());
        f.press(Key::Escape);
        assert!(f.rt.state.moving.is_none());
        assert!(inner.is_dir());
    }

    #[test]
    fn stepping_in_quick_look_shows_a_neighbour_that_was_read_ahead() {
        let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt"]);
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(f.path(name), name).unwrap();
        }
        f.set(|s| s.reload_current());
        until(&mut f, |s| {
            !s.pane().loading && s.pane().visible_entries().all(|entry| entry.size == 5)
        });
        let (first, next, last) = (f.path("a.txt"), f.path("b.txt"), f.path("c.txt"));
        f.set(|s| s.pane_mut().select_only(first.clone()));
        f.set(crate::actions::open_glance);
        let shows = |s: &Ui, name: &str| {
            matches!(
                &s.glance.as_ref().unwrap().content,
                crate::state::GlanceContent::Text { content, .. } if &**content == name
            )
        };
        until(&mut f, |s| {
            let ahead = &s.glance.as_ref().unwrap().ahead;
            shows(s, "a.txt") && ahead.holds(&next) && ahead.holds(&last)
        });
        f.set(|s| crate::glance::step_to(s, 1));
        assert!(shows(&f.rt.state, "b.txt"));
        f.set(|s| crate::glance::step_to(s, 1));
        assert!(shows(&f.rt.state, "c.txt"));
        f.set(|s| crate::glance::step_to(s, -1));
        assert!(shows(&f.rt.state, "b.txt"));
    }

    #[test]
    fn a_folder_link_opens_here_even_when_links_are_not_followed() {
        let mut f = Fixture::new(&["a.txt"]);
        let link = f.path("link");
        std::fs::create_dir(f.path("folder")).unwrap();
        std::os::unix::fs::symlink(f.path("folder"), &link).unwrap();
        f.set(|s| {
            let config = s.services.config();
            let options = tally_core::listing::ListOptions {
                follow_links: false,
                ..Default::default()
            };
            let listing = tally_core::listing::list(&s.pane().location, options);
            s.pane_mut()
                .apply_listing(listing, Default::default(), &config);
            s.pane_mut().select_only(link.clone());
        });
        f.press(Key::Enter);
        until(&mut f, |s| {
            s.pane().location == Location::local(link.clone())
        });
    }

    #[test]
    fn return_compresses_after_a_format_is_clicked() {
        let mut f = Fixture::new(&["a.txt"]);
        f.set(crate::actions::compress_dialog);
        let choice =
            f.rt.elements()
                .into_iter()
                .find(|e| e.text.as_deref() == Some("7z") || e.label.as_deref() == Some("7z"))
                .expect("the 7z choice");
        f.rt.click(&choice.path);
        f.frame();
        assert!(matches!(
            f.rt.state.dialog,
            Some(Dialog::Compress {
                format: tally_core::archive::ArchiveFormat::SevenZip,
                ..
            })
        ));
        f.press(Key::Enter);
        assert_eq!(f.rt.state.jobs.len(), 1);
    }

    #[test]
    fn compress_starts_from_the_format_and_level_used_last() {
        crate::isolated_test::run(
            "keys::tests::compress_starts_from_the_format_and_level_used_last",
            || {
                use tally_core::archive::{ArchiveFormat, Compression};
                let mut f = Fixture::new(&["a.txt"]);
                let source = f.path("a.txt");
                f.set(|s| {
                    s.pane_mut().select_only(source.clone());
                    crate::actions::compress_dialog(s);
                    let Some(Dialog::Compress {
                        name,
                        format,
                        compression,
                        ..
                    }) = &mut s.dialog
                    else {
                        panic!("no dialog");
                    };
                    (*format, *compression) = (ArchiveFormat::TarGz, Compression::Maximum);
                    name.replace_text("first");
                    crate::actions::confirm_compress(s);
                });
                until(&mut f, |s| !s.services.working() && !s.pane().loading);
                f.set(|s| {
                    s.pane_mut().select_only(source);
                    crate::actions::compress_dialog(s);
                });
                assert!(matches!(
                    &f.rt.state.dialog,
                    Some(Dialog::Compress {
                        name,
                        format: ArchiveFormat::TarGz,
                        compression: Compression::Maximum,
                        ..
                    }) if name.text == "a.tar.gz"
                ));
            },
        );
    }

    #[test]
    fn compress_never_offers_or_accepts_a_taken_name() {
        let mut f = Fixture::new(&["big.bin", "big.zip", "big (2).zip"]);
        let source = f.path("big.bin");
        f.set(|s| {
            s.pane_mut().select_only(source);
            crate::actions::compress_dialog(s);
        });
        let Some(Dialog::Compress { name, .. }) = &mut f.rt.state.dialog else {
            panic!("no dialog");
        };
        assert_eq!(name.text, "big (3).zip");
        name.replace_text("big.zip");
        f.set(crate::actions::confirm_compress);
        assert!(matches!(
            &f.rt.state.dialog,
            Some(Dialog::Compress { error: Some(_), .. })
        ));
        assert!(f.rt.state.jobs.is_empty());
    }

    #[test]
    fn a_file_dropped_on_the_path_bar_lands_in_that_folder() {
        let mut f = Fixture::new(&[]);
        let inner = f.path("inner");
        std::fs::create_dir(&inner).unwrap();
        std::fs::write(inner.join("a.txt"), "x").unwrap();
        f.set(|s| s.navigate(Location::local(inner.clone())));
        until(&mut f, |s| s.pane().entry(&inner.join("a.txt")).is_some());
        let crumbs: Vec<_> =
            f.rt.elements()
                .into_iter()
                .filter(|e| {
                    let key = e.key.as_deref().unwrap_or_default();
                    key.starts_with("crumb-") && !key.starts_with("crumb-sep")
                })
                .collect();
        let [x, y, w, h] = crumbs[crumbs.len() - 2].rect;
        f.rt.drop_files(vec![inner.join("a.txt")], Some((x + w / 2.0, y + h / 2.0)));
        let landed = f.path("a.txt");
        until(&mut f, |_| landed.exists());
    }

    #[test]
    fn a_parent_column_that_arrives_late_shows_its_folder_without_moving_the_view() {
        const FOLDERS: usize = 120;
        let mut f = Fixture::new(&[]);
        let names: Vec<_> = (0..FOLDERS).map(|at| format!("folder {at:03}")).collect();
        for name in &names {
            std::fs::create_dir(f.path(name)).unwrap();
        }
        let chosen = f.path(&names[FOLDERS - 20]);
        let deep = chosen.join("inner");
        std::fs::create_dir(&deep).unwrap();
        let to = deep.clone();
        f.set(|s| {
            s.preview_open = false;
            s.navigate(Location::local(to));
        });
        until(&mut f, |s| !s.pane().loading);
        f.rt.update(|s, _| crate::actions::set_view(s, tally_core::config::ViewMode::Miller));
        let rest = |f: &mut Fixture| {
            until(f, |s| s.pane().miller.iter().all(|column| !column.loading));
            for _ in 0..20 {
                f.frame();
            }
        };
        rest(&mut f);
        f.set(|s| {
            let columns = s.pane_mut().miller.iter_mut();
            columns.for_each(|column| column.width = 600.0);
            s.pane_mut().miller_reveal = true;
        });
        rest(&mut f);
        let rect = |f: &Fixture, key: &str| {
            let found = f.rt.elements().into_iter();
            let mut found = found.filter(|e| e.key.as_deref() == Some(key));
            found.next().map(|e| e.rect)
        };
        let id = f.rt.state.pane().id;
        let active = format!("miller-{id}-{}", f.rt.state.pane().miller_active);
        let place = rect(&f, &active);
        let at = f.rt.state.pane().miller_active - 2;
        let column = f.rt.state.pane().miller[at].clone();
        assert_eq!(column.selection.as_deref(), Some(chosen.as_path()));
        f.rt.update(|s, _| {
            let emptied = &mut s.pane_mut().miller[at];
            emptied.entries = Default::default();
            emptied.shown = Default::default();
        });
        rest(&mut f);
        assert_eq!(rect(&f, &active), place);
        f.rt.update(|s, _| {
            s.pane_mut().miller[at] = crate::state::MillerColumn {
                arrived: true,
                ..column
            };
        });
        rest(&mut f);
        assert_eq!(rect(&f, &active), place);
        let [_, top, _, height] = rect(&f, &format!("miller-{id}-{at}-scroll")).unwrap();
        let shown = f.rt.elements().into_iter().find(|e| {
            let named = e.label.as_deref() == Some(names[FOLDERS - 20].as_str());
            named && e.role == "option"
        });
        let [_, y, _, h] = shown.expect("the chosen folder is on screen").rect;
        assert!(y >= top && y + h <= top + height, "{y} in {top} {height}");
    }

    #[test]
    fn a_file_dropped_on_a_column_lands_in_that_columns_folder() {
        crate::isolated_test::run(
            "keys::tests::a_file_dropped_on_a_column_lands_in_that_columns_folder",
            || {
                let mut f = Fixture::new(&[]);
                let (middle, last) = (f.path("middle"), f.path("middle/last"));
                std::fs::create_dir_all(&last).unwrap();
                std::fs::write(middle.join("near.txt"), "x").unwrap();
                let top = f.path("");
                let away = tempfile::tempdir().unwrap();
                f.set(|s| {
                    s.preview_open = false;
                    s.navigate(Location::local(middle.clone()));
                });
                until(&mut f, |s| s.pane().entry(&last).is_some());
                f.set(|s| {
                    crate::actions::set_view(s, tally_core::config::ViewMode::Miller);
                    s.pane_mut().select_only(last.clone());
                });
                let id = f.rt.state.pane().id;
                let place = |s: &Ui, folder: &std::path::Path| {
                    s.pane().miller.iter().position(|column| {
                        column
                            .location
                            .native_path()
                            .is_some_and(|path| path == folder)
                    })
                };
                until(&mut f, |s| {
                    place(s, &last).is_some() && place(s, &top).is_some()
                });
                let spot = |f: &mut Fixture, column: usize| {
                    let key = format!("miller-{id}-{column}");
                    let mut last = None;
                    loop {
                        until(f, |s| !s.pane().loading);
                        let found =
                            f.rt.elements()
                                .into_iter()
                                .find(|e| e.key.as_deref() == Some(key.as_str()))
                                .map(|e| e.rect);
                        if let Some([x, y, w, h]) = found
                            && found == last
                        {
                            return (x + w / 2.0, y + h - 20.0);
                        }
                        last = found;
                    }
                };
                for (at, folder) in [&top, &middle, &last].into_iter().enumerate() {
                    let name = format!("{at}.txt");
                    let from = away.path().join(&name);
                    std::fs::write(&from, "x").unwrap();
                    let column = place(&f.rt.state, folder).unwrap();
                    let at = spot(&mut f, column);
                    f.rt.drop_files(vec![from], Some(at));
                    until(&mut f, |s| {
                        folder.join(&name).exists()
                            && !s.services.working()
                            && s.arrivals.is_empty()
                            && !s.pane().loading
                    });
                    f.set(|s| s.pane_mut().select_only(last.clone()));
                    until(&mut f, |s| place(s, &last).is_some());
                }
                let column = place(&f.rt.state, &top).unwrap();
                let at = spot(&mut f, column);
                let own = f.path("0.txt");
                f.rt.drop_files(vec![own.clone()], Some(at));
                for _ in 0..10 {
                    f.frame();
                }
                assert!(!f.rt.state.services.working());
                assert!(own.exists());
            },
        );
    }

    #[test]
    fn delete_and_backspace_wait_for_the_file_view_to_have_the_keyboard() {
        crate::isolated_test::run(
            "keys::tests::delete_and_backspace_wait_for_the_file_view_to_have_the_keyboard",
            || {
                let mut f = Fixture::new(&["a.txt"]);
                let file = f.path("a.txt");
                f.set(|s| s.pane_mut().select_only(file.clone()));
                let before = f.rt.state.pane().location.clone();
                let pane = crate::state::pane_focus_key(f.rt.state.pane().id);
                let mut visited = 0;
                loop {
                    f.press(Key::Tab);
                    let on_pane =
                        f.rt.elements()
                            .iter()
                            .any(|e| e.focused && e.key.as_deref() == Some(pane.as_str()));
                    if on_pane {
                        break;
                    }
                    f.press(Key::Backspace);
                    f.press(Key::Delete);
                    assert!(f.rt.state.jobs.is_empty());
                    assert_eq!(f.rt.state.pane().location, before);
                    visited += 1;
                }
                assert!(visited > 3);
                f.press(Key::Backspace);
                assert_ne!(f.rt.state.pane().location, before);
                assert!(file.exists());
            },
        );
    }

    #[test]
    fn arrows_choose_a_suggestion_in_the_path_field() {
        let mut f = Fixture::new(&[]);
        for name in ["alpha one", "alpha_two", "beta"] {
            std::fs::create_dir(f.path(name)).unwrap();
        }
        let typed = f.path("al").display().to_string();
        f.press_with(
            Key::Command('l'),
            Mods {
                ctrl: true,
                ..Default::default()
            },
        );
        f.set(|s| s.location_edit.as_mut().unwrap().replace_text(&typed));
        until(&mut f, |s| s.location_suggestion.is_some());
        assert_eq!(f.rt.state.location_suggestions.len(), 2);
        f.press(Key::Down);
        f.press(Key::Down);
        f.press(Key::Enter);
        let wanted = Location::local(f.path("alpha_two"));
        assert!(f.rt.state.location_edit.is_none());
        assert_eq!(f.rt.state.pane().location, wanted);
    }

    #[test]
    fn arrows_walk_the_sidebar_and_return_opens() {
        let mut f = Fixture::new(&["a.txt"]);
        let before = f.rt.state.pane().location.clone();
        let focused = |f: &Fixture| {
            f.rt.elements()
                .into_iter()
                .find(|e| e.focused)
                .and_then(|e| e.label)
        };
        for _ in 0..40 {
            f.press(Key::Tab);
            if focused(&f).as_deref() == Some("Recent") {
                break;
            }
        }
        let mut walked = Vec::new();
        for _ in 0..3 {
            f.press(Key::Down);
            walked.extend(focused(&f));
        }
        assert_eq!(walked.first().map(String::as_str), Some("Home"));
        walked.dedup();
        assert_eq!(walked.len(), 3);
        assert_eq!(f.rt.state.pane().location, before);
        f.press(Key::Up);
        f.press(Key::Up);
        f.press(Key::Enter);
        assert_eq!(f.rt.state.pane().location, Location::home());
    }

    #[test]
    fn leaving_for_a_deleted_column_says_it_is_gone() {
        let mut f = Fixture::new(&[]);
        let (gone, deep) = (f.path("gone"), f.path("gone/deep"));
        std::fs::create_dir_all(&deep).unwrap();
        f.set(|s| {
            crate::actions::set_view(s, tally_core::config::ViewMode::Miller);
            s.navigate(Location::local(deep.clone()));
        });
        until(&mut f, |s| {
            !s.pane().loading && s.pane().miller.iter().all(|c| !c.loading)
        });
        std::fs::remove_dir_all(&gone).unwrap();
        f.set(crate::actions::refresh);
        until(&mut f, |s| {
            s.pane().error.is_some() && s.pane().miller.iter().all(|c| !c.loading)
        });
        f.press(Key::Left);
        assert_eq!(f.rt.state.pane().location, Location::local(gone));
        until(&mut f, |s| s.pane().error.is_some());
    }

    #[test]
    fn going_up_or_back_selects_the_folder_just_left() {
        let mut f = Fixture::new(&["a.txt"]);
        let top = f.path("");
        let (inner, deep) = (f.path("zeta"), f.path("zeta/deep"));
        std::fs::create_dir(f.path("alpha")).unwrap();
        std::fs::create_dir_all(&deep).unwrap();
        for up in [true, false] {
            for (from, wanted) in [(&inner, &inner), (&deep, &inner)] {
                f.set(|s| s.navigate(Location::local(top.clone())));
                until(&mut f, |s| !s.pane().loading);
                f.set(|s| s.navigate(Location::local(from.clone())));
                until(&mut f, |s| !s.pane().loading);
                if up {
                    while f.rt.state.pane().location != Location::local(top.clone()) {
                        f.press(Key::Backspace);
                        until(&mut f, |s| !s.pane().loading);
                    }
                } else {
                    f.set(|s| s.go_back());
                    until(&mut f, |s| !s.pane().loading);
                }
                let pane = f.rt.state.pane();
                assert_eq!(pane.cursor.as_ref(), Some(wanted));
                assert_eq!(
                    pane.selection.iter().collect::<Vec<_>>(),
                    std::slice::from_ref(wanted)
                );
            }
        }
    }

    #[test]
    fn nothing_in_trash_can_be_renamed() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.set(|s| {
            s.pane_mut().location = Location::Trash;
            s.pane_mut().select_all();
        });
        for select in [2, 1] {
            f.press(Key::Function(2));
            assert_eq!(f.rt.state.pane().selection.len(), select);
            assert!(f.rt.state.dialog.is_none() && f.rt.state.inline_edit.is_none());
            assert!(!crate::actions::command_allowed(&f.rt.state, "rename"));
            let one = f.path("a.txt");
            f.set(|s| s.pane_mut().select_only(one));
        }
    }

    #[test]
    fn trash_offers_restore_and_hides_what_needs_a_real_folder() {
        crate::isolated_test::run(
            "keys::tests::trash_offers_restore_and_hides_what_needs_a_real_folder",
            || {
                let mut f = Fixture::new(&["a.zip"]);
                let file = f.path("a.zip");
                let folder = f.path("");
                f.set(|s| s.pane_mut().select_only(file));
                f.set(crate::actions::trash_selection);
                until(&mut f, |s| !s.services.working());
                f.set(|s| s.navigate(Location::Trash));
                until(&mut f, |s| s.pane().entries.len() == 1 && !s.pane().loading);
                f.set(|s| s.pane_mut().select_all());
                for id in [
                    "compress",
                    "open-with",
                    "scripts",
                    "extract-here",
                    "extract-to",
                ] {
                    f.rt.update(|s, _| crate::actions::run_command(s, id));
                    f.frame();
                    assert!(f.rt.state.dialog.is_none(), "{id}");
                    assert!(!crate::palette::command_ready(&f.rt.state, id), "{id}");
                }
                let entry = f.rt.state.pane().visible_entries().next().cloned().unwrap();
                let (place, from) = crate::preview::location_fact(f.rt.state.pane(), &entry);
                assert_eq!(place, "Deleted from");
                assert_eq!(
                    from,
                    tally_core::location::display_local(folder.components().as_path())
                );
                f.set(|s| {
                    crate::actions::set_view(s, tally_core::config::ViewMode::Miller);
                });
                let has = |f: &Fixture, key: &str| {
                    f.rt.elements()
                        .iter()
                        .any(|e| e.key.as_deref() == Some(key))
                };
                assert!(has(&f, "trash-banner"));
                f.focus_button("Empty Trash…");
                f.press(Key::Text(" ".into()));
                until(&mut f, |s| s.dialog.is_some());
                assert!(!f.rt.state.services.working());
                f.set(|s| s.dialog = None);
                f.set(crate::actions::open_glance);
                until(&mut f, |s| s.glance.is_some());
                f.frame();
                assert!(has(&f, "glance-open"));
                let labels: Vec<_> =
                    f.rt.elements()
                        .into_iter()
                        .filter_map(|e| e.label)
                        .collect();
                assert!(!labels.iter().any(|label| label == "Open"), "{labels:?}");
                f.set(|s| s.glance = None);
                f.set(|s| crate::actions::run_command(s, "undo"));
                until(&mut f, |s| !s.services.working());
                for part in ["files", "info"] {
                    std::fs::remove_dir(tally_core::trash::home_trash().join(part)).unwrap();
                }
            },
        );
    }

    #[test]
    fn an_undo_that_keeps_failing_lets_the_earlier_ones_through() {
        crate::isolated_test::run(
            "keys::tests::an_undo_that_keeps_failing_lets_the_earlier_ones_through",
            || {
                let mut f = Fixture::new(&["a.txt"]);
                let (old, new) = (f.path("a.txt"), f.path("z.txt"));
                let parent = f.path("");
                let window = f.rt.state.id;
                let services = f.rt.state.services.clone();
                services.submit_operation(
                    window,
                    tally_core::task::Task::Rename {
                        path: old.clone(),
                        name: "z.txt".into(),
                    },
                );
                until(&mut f, |s| !s.services.working());
                for name in ["box", "tin"] {
                    services.submit_operation(
                        window,
                        tally_core::task::Task::CreateDir {
                            parent: parent.clone(),
                            name: name.into(),
                        },
                    );
                    until(&mut f, |s| !s.services.working());
                    std::fs::write(f.path(name).join("kept"), "x").unwrap();
                }
                let undo = |f: &mut Fixture| {
                    f.set(|s| s.dialog = None);
                    f.rt.update(|s, _| crate::actions::run_command(s, "undo"));
                    until(f, |s| !s.services.working());
                };
                undo(&mut f);
                std::fs::remove_file(f.path("tin/kept")).unwrap();
                undo(&mut f);
                assert!(!f.path("tin").exists());
                undo(&mut f);
                undo(&mut f);
                assert!(f.path("box/kept").exists() && new.exists());
                undo(&mut f);
                assert!(old.exists() && !new.exists());
            },
        );
    }

    #[test]
    fn a_missing_trash_offers_to_delete_only_what_stayed() {
        crate::isolated_test::run(
            "keys::tests::a_missing_trash_offers_to_delete_only_what_stayed",
            || {
                let mut f = Fixture::new(&["a.txt", "b.txt"]);
                let (moved, stayed) = (f.path("a.txt"), f.path("b.txt"));
                let report = tally_core::operations::OpReport {
                    failed: vec![(stayed.clone(), "no Trash".into())],
                    no_trash: vec![
                        tally_core::operations::DeleteTarget::local(stayed.clone()).unwrap(),
                    ],
                    ..Default::default()
                };
                f.set(|s| assert!(crate::actions::offer_delete(s, &report)));
                until(&mut f, |s| s.dialog.is_some());
                f.assert_return_never_confirms("Delete Permanently", |s| {
                    matches!(s.dialog, Some(Dialog::ConfirmDelete { .. })) && stayed.exists()
                });
                f.set(crate::actions::confirm_delete);
                until(&mut f, |s| !s.services.working());
                assert!(!stayed.exists() && moved.exists());
            },
        );
    }

    #[test]
    fn pasted_files_are_selected_unless_the_person_moved_on() {
        crate::isolated_test::run(
            "keys::tests::pasted_files_are_selected_unless_the_person_moved_on",
            || {
                let mut f = Fixture::new(&["a.txt", "b.txt"]);
                let (here, a, b) = (f.path(""), f.path("a.txt"), f.path("b.txt"));
                let paste = |f: &mut Fixture, then: Option<PathBuf>| {
                    f.set(|s| {
                        crate::actions::paste_paths(s, vec![a.clone()], here.clone(), false);
                        if let Some(path) = then {
                            s.pane_mut().select_only(path);
                        }
                    });
                    until(f, |s| {
                        !s.services.working() && !s.pane().loading && s.arrivals.is_empty()
                    });
                };
                paste(&mut f, None);
                let copy = f.path("a (2).txt");
                until(&mut f, |s| s.pane().cursor.as_ref() == Some(&copy));
                assert_eq!(f.rt.state.pane().selection.len(), 1);
                paste(&mut f, Some(b.clone()));
                let second = f.path("a (3).txt");
                until(&mut f, |s| s.pane().entry(&second).is_some());
                assert_eq!(f.rt.state.pane().cursor.as_ref(), Some(&b));
            },
        );
    }

    #[test]
    fn clicking_an_address_suggestion_goes_there_and_tab_only_completes() {
        let mut f = Fixture::new(&[]);
        std::fs::create_dir(f.path("Inner")).unwrap();
        let typed = f.path("In").display().to_string();
        let wanted = format!("{}/", f.path("Inner").display());
        let outer = f.rt.state.pane().location.title();
        let ask = |f: &mut Fixture| {
            let ctrl = Mods {
                ctrl: true,
                ..Mods::default()
            };
            f.press_with(Key::Command('l'), ctrl);
            f.set(|s| s.location_edit.as_mut().unwrap().replace_text(&typed));
            until(f, |s| s.location_suggestions.contains(&wanted));
        };
        ask(&mut f);
        f.press(Key::Tab);
        assert_eq!(f.rt.state.location_edit.as_ref().unwrap().text, wanted);
        assert_eq!(f.rt.state.pane().location.title(), outer);
        f.press(Key::Escape);
        ask(&mut f);
        let item =
            f.rt.elements()
                .into_iter()
                .find(|e| e.label.as_deref() == Some(wanted.as_str()))
                .expect("the suggestion is listed");
        let _ = f.rt.try_click(&item.path);
        f.frame();
        assert!(f.rt.state.location_edit.is_none());
        assert_eq!(f.rt.state.pane().location.title(), "Inner");
    }

    #[test]
    fn pasting_a_path_as_text_goes_to_it() {
        let mut f = Fixture::new(&["a.txt"]);
        let inner = f.path("Inner");
        std::fs::create_dir(&inner).unwrap();
        let file = inner.join("b c.txt");
        std::fs::write(&file, "x").unwrap();
        let outer = f.rt.state.pane().location.clone();
        let paste = |f: &mut Fixture, text: &str| {
            let clipboard = rune::clipboard::memory();
            clipboard.set_text(text);
            f.rt.use_clipboard(&clipboard);
            f.press_with(
                Key::Command('v'),
                Mods {
                    ctrl: true,
                    ..Mods::default()
                },
            );
        };
        for text in ["a.txt", "not a path", "/no/such/place"] {
            paste(&mut f, text);
            until(&mut f, |_| true);
            assert_eq!(f.rt.state.pane().location, outer, "{text}");
        }
        paste(&mut f, &tally_core::location::file_uri(&file));
        until(&mut f, |s| {
            s.pane().location == Location::local(inner.clone())
                && s.pane().cursor.as_ref() == Some(&file)
        });
        let back = format!("{}\n", f.path("").display());
        paste(&mut f, &back);
        until(&mut f, |s| s.pane().location == outer);
    }

    #[test]
    fn a_zip_under_an_unusual_name_opens_as_an_archive() {
        let mut f = Fixture::new(&[]);
        let package = f.path("package.xdc");
        let plain = f.path("a.txt");
        std::fs::write(&plain, "inside").unwrap();
        tally_core::archive::create(
            std::slice::from_ref(&plain),
            &package,
            tally_core::archive::ArchiveFormat::Zip,
            tally_core::archive::Compression::Fast,
            None,
            &Default::default(),
        )
        .unwrap();
        f.set(|s| s.reload_current());
        until(&mut f, |s| s.pane().entry(&package).is_some());
        f.set(|s| s.pane_mut().select_only(package.clone()));
        f.press(Key::Enter);
        until(&mut f, |s| {
            s.pane().location.is_archive() && !s.pane().loading && s.pane().entries.len() == 1
        });
    }

    #[test]
    fn a_template_is_copied_here_ready_to_rename() {
        crate::isolated_test::run(
            "keys::tests::a_template_is_copied_here_ready_to_rename",
            || {
                let home = PathBuf::from(std::env::var_os("HOME").unwrap());
                let config = PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap());
                std::fs::write(
                    config.join("user-dirs.dirs"),
                    "XDG_TEMPLATES_DIR=\"$HOME/Templates\"\n",
                )
                .unwrap();
                std::fs::create_dir(home.join("Templates")).unwrap();
                use std::os::unix::fs::PermissionsExt;
                let letter = home.join("Templates/Letter.txt");
                std::fs::write(&letter, "Dear").unwrap();
                std::fs::set_permissions(&letter, PermissionsExt::from_mode(0o700)).unwrap();
                let mut f = Fixture::new(&["a.txt"]);
                f.set(|s| {
                    let pane = s.pane().id;
                    let point = rune::PointerPress { x: 600.0, y: 400.0 };
                    crate::actions::context_for(s, pane, None, point);
                });
                until(&mut f, |s| !s.templates.is_empty());
                let item =
                    f.rt.elements()
                        .into_iter()
                        .find(|e| e.role == "menuitem" && e.label.as_deref() == Some("Letter.txt"))
                        .expect("the template is in the menu");
                let _ = f.rt.try_click(&item.path);
                until(&mut f, |s| s.inline_edit.is_some());
                assert_eq!(
                    f.rt.state.inline_edit.as_ref().unwrap().edit.text,
                    "Letter.txt"
                );
                assert_eq!(std::fs::read(f.path("Letter.txt")).unwrap(), b"Dear");
                let mode = std::fs::metadata(f.path("Letter.txt"))
                    .unwrap()
                    .permissions();
                assert_eq!(mode.mode() & 0o777, 0o700);
            },
        );
    }

    #[test]
    fn the_projects_folder_named_by_the_desktop_is_a_place() {
        crate::isolated_test::run(
            "keys::tests::the_projects_folder_named_by_the_desktop_is_a_place",
            || {
                let home = PathBuf::from(std::env::var_os("HOME").unwrap());
                let config = PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap());
                std::fs::write(
                    config.join("user-dirs.dirs"),
                    "XDG_PROJECTS_DIR=\"$HOME/Code\"\n",
                )
                .unwrap();
                std::fs::create_dir(home.join("Code")).unwrap();
                let places = tally_core::xdg::UserDirs::load().places();
                assert!(places.contains(&("Projects".into(), home.join("Code"))));
            },
        );
    }

    #[test]
    fn a_file_renamed_in_recent_stays_there() {
        crate::isolated_test::run("keys::tests::a_file_renamed_in_recent_stays_there", || {
            let mut f = Fixture::new(&["a.txt", "b.txt"]);
            let (old, new) = (f.path("a.txt"), f.path("z.txt"));
            for name in ["a.txt", "b.txt"] {
                tally_core::recent::add(&f.path(name)).unwrap();
            }
            f.set(|s| s.navigate(Location::Recent));
            until(&mut f, |s| {
                s.pane().entry(&old).is_some() && !s.pane().loading
            });
            f.set(|s| s.pane_mut().select_only(old.clone()));
            f.press(Key::Function(2));
            f.set(|s| {
                let edit = &mut s.inline_edit.as_mut().unwrap().edit;
                edit.replace_text("z.txt");
            });
            f.set(crate::actions::commit_inline_edit);
            for (gone, here, next) in [(&old, &new, "undo"), (&new, &old, "")] {
                until(&mut f, |s| {
                    s.pane().entry(gone).is_none()
                        && s.pane().entry(here).is_some()
                        && !s.pane().loading
                        && !s.services.working()
                });
                assert_eq!(f.rt.state.pane().cursor.as_ref(), Some(here));
                f.rt.update(|s, _| crate::actions::run_command(s, next));
            }
        });
    }

    #[test]
    fn a_locked_archive_offers_its_password_again() {
        let mut f = Fixture::new(&["a.txt"]);
        let archive = f.path("locked.7z");
        let made = tally_core::archive::create(
            &[f.path("a.txt")],
            &archive,
            tally_core::archive::ArchiveFormat::SevenZip,
            tally_core::archive::Compression::Fast,
            Some("secret"),
            &Default::default(),
        );
        if made.is_err() {
            return;
        }
        f.set(|s| {
            s.navigate(Location::Archive(tally_core::location::ArchiveLocation {
                source: archive,
                inner: Vec::new(),
            }));
        });
        until(&mut f, |s| s.dialog.is_some());
        assert_eq!(
            f.rt.state.pane().error.as_deref(),
            Some(tally_core::archive::PASSWORD_NEEDED)
        );
        f.set(|s| s.dialog = None);
        f.focus_button("Enter Password…");
        f.press(Key::Text(" ".into()));
        let Some(Dialog::Password { edit, wrong, .. }) = &mut f.rt.state.dialog else {
            panic!("no password box");
        };
        assert!(!*wrong);
        edit.replace_text("secret");
        f.set(crate::actions::confirm_archive_password);
        until(&mut f, |s| !s.pane().loading && s.pane().error.is_none());
        assert_eq!(f.rt.state.pane().entries.len(), 1);
    }

    #[test]
    fn parent_columns_show_the_folder_you_are_in() {
        let mut f = Fixture::new(&["a.txt"]);
        for at in 0..80 {
            std::fs::create_dir(f.path(&format!("d{at:02}"))).unwrap();
        }
        let inner = f.path("d79");
        f.set(|s| {
            crate::actions::set_view(s, tally_core::config::ViewMode::Miller);
            s.navigate(Location::local(inner));
        });
        until(&mut f, |s| {
            let pane = s.pane();
            !pane.loading && pane.miller.iter().any(|c| c.entries.len() == 81)
        });
        for _ in 0..20 {
            f.frame();
        }
        let row =
            f.rt.elements()
                .into_iter()
                .find(|e| e.role == "option" && e.label.as_deref() == Some("d79"));
        assert!(row.is_some_and(|row| row.visible[3] >= row.rect[3] - 0.5));
        let top = |f: &Fixture| {
            let shown = |e: &rune::ElementInfo| {
                e.label
                    .as_deref()
                    .is_some_and(|name| f.path(name).is_dir() && name.starts_with('d'))
                    && e.role == "option"
                    && e.visible[3] >= e.rect[3] - 0.5
            };
            f.rt.elements().into_iter().find(shown).unwrap().label
        };
        let column = f.rt.state.pane().miller.len() - 2;
        let scroll = format!("miller-{}-{column}-scroll", f.rt.state.pane().id);
        f.rt.update(|_, tx| tx.scroll_to(scroll.as_str(), 0.0, 0.0));
        for _ in 0..20 {
            f.frame();
        }
        assert_eq!(top(&f).as_deref(), Some("d00"));
        std::fs::create_dir(f.path("c")).unwrap();
        f.set(Ui::reload_current);
        until(&mut f, |s| {
            s.pane().miller.iter().any(|c| c.entries.len() == 82)
        });
        for _ in 0..20 {
            f.frame();
        }
        assert_eq!(top(&f).as_deref(), Some("d00"));
    }

    fn pack(sources: &[PathBuf], to: PathBuf) {
        use tally_core::archive::{ArchiveFormat, Compression, create, format_for};
        let format = format_for(&to).unwrap_or(ArchiveFormat::Zip);
        let ctx = tally_core::operations::OpContext::default();
        let report = create(sources, &to, format, Compression::Fast, None, &ctx).unwrap();
        assert!(report.ok());
    }

    #[test]
    fn archives_with_the_same_stem_extract_into_their_own_folders() {
        crate::isolated_test::run(
            "keys::tests::archives_with_the_same_stem_extract_into_their_own_folders",
            || {
                let mut f = Fixture::new(&["other"]);
                let made = tempfile::tempdir().unwrap();
                for (name, held) in [("same.zip", "one"), ("same.tar", "two")] {
                    let note = made.path().join("note.txt");
                    std::fs::write(&note, held).unwrap();
                    pack(&[note], f.path(name));
                }
                f.set(|s| s.reload_current());
                until(&mut f, |s| s.pane().entries.len() == 3);
                f.set(|s| {
                    let all = ["same.zip", "same.tar"];
                    let folder = s.pane().location.native_path().unwrap().to_owned();
                    s.pane_mut().selection = all.iter().map(|n| folder.join(n)).collect();
                    crate::actions::extract_here(s);
                    crate::actions::extract_here(s);
                });
                until(&mut f, |s| {
                    s.jobs.len() == 4 && s.jobs.iter().all(|job| job.report.is_some())
                });
                let mut held: Vec<_> = ["same", "same (2)", "same (3)", "same (4)"]
                    .iter()
                    .map(|name| {
                        std::fs::read_to_string(f.path(name).join("note.txt")).unwrap_or_default()
                    })
                    .collect();
                held.sort();
                assert_eq!(held, ["one", "one", "two", "two"]);
            },
        );
    }

    #[test]
    fn every_locked_archive_asks_for_its_own_password() {
        crate::isolated_test::run(
            "keys::tests::every_locked_archive_asks_for_its_own_password",
            || {
                let mut f = Fixture::new(&["other"]);
                for name in ["one.zip", "two.zip"] {
                    pack(&[f.path("other")], f.path(name));
                    let mut bytes = std::fs::read(f.path(name)).unwrap();
                    for (mark, flags) in [(b"PK\x03\x04", 6), (b"PK\x01\x02", 8)] {
                        let at = bytes.windows(4).position(|w| w == mark).unwrap();
                        bytes[at + flags] |= 1;
                    }
                    std::fs::write(f.path(name), bytes).unwrap();
                }
                f.set(|s| s.reload_current());
                until(&mut f, |s| s.pane().entries.len() == 3);
                f.set(|s| {
                    let folder = s.pane().location.native_path().unwrap().to_owned();
                    let all = ["one.zip", "two.zip"];
                    s.pane_mut().selection = all.iter().map(|n| folder.join(n)).collect();
                    crate::actions::extract_here(s);
                });
                let mut asked = Vec::new();
                for _ in 0..2 {
                    until(&mut f, |s| {
                        matches!(s.dialog, Some(Dialog::Password { .. }))
                    });
                    f.set(|s| {
                        if let Some(Dialog::Password { action, .. }) = s.dialog.take() {
                            asked.push(action.archive().file_name().unwrap().to_owned());
                        }
                    });
                }
                asked.sort();
                assert_eq!(asked, ["one.zip", "two.zip"]);
            },
        );
    }

    #[test]
    fn folders_leave_the_recent_list_and_clearing_it_asks_first() {
        crate::isolated_test::run(
            "keys::tests::folders_leave_the_recent_list_and_clearing_it_asks_first",
            || {
                let mut f = Fixture::new(&[]);
                let folders = ["one", "two", "three"].map(|name| f.path(name));
                for folder in &folders {
                    std::fs::create_dir(folder).unwrap();
                }
                let file = f.path("one").join("note.txt");
                std::fs::write(&file, "x").unwrap();
                tally_core::recent::add(&file).unwrap();
                f.set(|s| {
                    for folder in &folders {
                        let place = tally_core::location::Location::local(folder.clone());
                        s.services.state.lock().remember_location(&place, 10);
                    }
                    s.navigate(tally_core::location::Location::Recent);
                });
                let listed = |s: &Ui| {
                    let shown = s.pane().visible_entries();
                    shown.map(|e| e.name.to_string()).collect::<Vec<_>>()
                };
                until(&mut f, |s| listed(s).len() >= 4);
                let gone = f.path("two");
                f.set(|s| {
                    s.pane_mut().selection = [gone].into_iter().collect();
                    crate::actions::remove_recent(s);
                });
                until(&mut f, |s| {
                    let names = listed(s);
                    !names.contains(&"two".into()) && names.contains(&"one".into())
                });
                f.set(|s| s.dialog = Some(Dialog::ClearRecent));
                f.frame();
                assert!(listed(&f.rt.state).contains(&"note.txt".into()));
                f.set(crate::actions::confirm_clear_recent);
                until(&mut f, |s| listed(s).is_empty() && !s.pane().loading);
                assert!(file.exists());
            },
        );
    }

    #[test]
    fn search_results_sort_by_the_column_you_pick() {
        let mut f = Fixture::new(&["other"]);
        for (name, size) in [("f1", 30), ("f2", 10), ("f3", 20)] {
            std::fs::write(f.path(name), "x".repeat(size)).unwrap();
        }
        let before = f.rt.state.pane().sort;
        f.set(|s| {
            s.search_edit.replace_text("f");
            crate::actions::run_search(s);
        });
        let found = |s: &Ui| {
            s.pane()
                .search
                .as_ref()
                .is_some_and(|v| v.done && !v.loading)
        };
        until(&mut f, |s| found(s) && s.pane().entries.len() == 3);
        let names = |f: &Fixture| {
            let shown = f.rt.state.pane().visible_entries();
            shown.map(|e| e.name.to_string()).collect::<Vec<_>>()
        };
        let size = tally_core::entry::SortKey::Size;
        assert!(f.rt.state.pane().sorting().is_none());
        f.set(|s| crate::actions::sort_by(s, size));
        assert_eq!(names(&f), ["f2", "f3", "f1"]);
        f.set(|s| crate::actions::sort_by(s, size));
        assert_eq!(names(&f), ["f1", "f3", "f2"]);
        f.set(crate::actions::run_search);
        until(&mut f, |s| found(s) && s.pane().entries.len() == 3);
        assert_eq!(names(&f), ["f1", "f3", "f2"]);
        let modified = tally_core::entry::SortKey::Modified;
        for (name, age) in [("f1", 10), ("f2", 30), ("f3", 20)] {
            let time = std::time::SystemTime::now() - std::time::Duration::from_secs(age);
            let file = std::fs::File::options()
                .write(true)
                .open(f.path(name))
                .unwrap();
            file.set_modified(time).unwrap();
        }
        f.set(crate::actions::run_search);
        until(&mut f, |s| found(s) && s.pane().entries.len() == 3);
        f.set(|s| crate::actions::sort_by(s, modified));
        until(&mut f, |s| !s.pane().stale);
        assert_eq!(names(&f), ["f2", "f3", "f1"]);
        f.rt.click("location");
        f.frame();
        assert_eq!(names(&f), ["f1", "f2", "f3"]);
        f.rt.click("location");
        f.frame();
        assert_eq!(names(&f), ["f3", "f2", "f1"]);
        f.set(crate::actions::clear_search);
        assert_eq!(f.rt.state.pane().sort, before);
    }

    #[test]
    fn default_views_reach_every_open_pane() {
        crate::isolated_test::run("keys::tests::default_views_reach_every_open_pane", || {
            let mut f = Fixture::new(&["a.txt", ".b"]);
            std::fs::create_dir(f.path("z")).unwrap();
            f.set(|s| crate::actions::set_view(s, tally_core::config::ViewMode::Grid));
            f.set(crate::state::Ui::toggle_split);
            until(&mut f, |s| s.tab().panes.iter().all(|p| !p.loading));
            f.rt.state.services.update_config(|c| {
                c.views.show_hidden = true;
                c.views.directories_first = false;
                c.views.group_by = tally_core::entry::GroupKey::Type;
            });
            until(&mut f, |s| {
                s.tab().panes.iter().all(|p| {
                    p.entries.len() == 3
                        && !p.loading
                        && !p.sort.directories_first
                        && p.group == tally_core::entry::GroupKey::Type
                })
            });
        });
    }

    #[test]
    fn a_refresh_keeps_the_view_of_each_pane() {
        crate::isolated_test::run("keys::tests::a_refresh_keeps_the_view_of_each_pane", || {
            let mut f = Fixture::new(&["a.txt"]);
            f.set(|s| crate::actions::set_view(s, tally_core::config::ViewMode::List));
            f.set(crate::state::Ui::toggle_split);
            until(&mut f, |s| s.tab().panes.iter().all(|p| !p.loading));
            f.set(|s| crate::actions::set_view(s, tally_core::config::ViewMode::Grid));
            std::fs::write(f.path("b.txt"), "x").unwrap();
            f.set(|s| {
                let config = s.services.config();
                let ids: Vec<_> = s.tab().panes.iter().map(|p| p.id).collect();
                for id in ids {
                    s.start_pane_listing(id, &config);
                }
            });
            until(&mut f, |s| {
                s.tab()
                    .panes
                    .iter()
                    .all(|p| !p.loading && p.entries.len() == 2)
            });
            let views: Vec<_> = f.rt.state.tab().panes.iter().map(|p| p.view).collect();
            assert_eq!(
                views,
                [
                    tally_core::config::ViewMode::List,
                    tally_core::config::ViewMode::Grid
                ]
            );
        });
    }

    #[test]
    fn long_names_leave_room_for_what_is_next_to_them() {
        crate::isolated_test::run(
            "keys::tests::long_names_leave_room_for_what_is_next_to_them",
            || {
                let long = format!("{}.txt", "W".repeat(250));
                let mut f = Fixture::new(&[&long]);
                f.set(|s| {
                    s.services.update_config(|c| {
                        c.columns.show_accessed = true;
                        c.columns.show_created = true;
                        c.columns.show_items = true;
                    });
                    crate::actions::set_view(s, tally_core::config::ViewMode::List);
                });
                let rect = |f: &Fixture, key: &str| {
                    f.rt.elements()
                        .into_iter()
                        .rfind(|e| e.key.as_deref() == Some(key))
                        .unwrap()
                        .rect
                };
                let plain = rect(&f, "column-Size");
                f.press(Key::Function(2));
                assert!(f.rt.state.inline_edit.is_some());
                for _ in 0..10 {
                    f.frame();
                }
                assert_eq!(rect(&f, "column-Size"), plain);
                f.press(Key::Escape);
                tally_core::recent::add(&f.path(&long)).unwrap();
                f.set(|s| s.navigate(Location::Recent));
                until(&mut f, |s| {
                    !s.pane().loading && !s.pane().entries.is_empty()
                });
                for _ in 0..10 {
                    f.frame();
                }
                assert!(rect(&f, "name")[2] >= 160.0, "{:?}", rect(&f, "name"));
                let bar = rect(&f, "status");
                f.set(|s| {
                    s.status_note = Some(crate::state::StatusNote {
                        text: format!("Moved “{long}” to Trash"),
                        created: std::time::Instant::now(),
                        reveal: None,
                    });
                });
                let note = rect(&f, "status-note");
                assert!(note[0] + note[2] <= bar[0] + bar[2], "{note:?} {bar:?}");
            },
        );
    }

    #[test]
    fn the_palette_keeps_its_highlight_in_view() {
        let mut f = Fixture::new(&["a.txt"]);
        f.set(crate::palette::open);
        for _ in 0..30 {
            f.press(Key::Down);
        }
        for _ in 0..20 {
            f.frame();
        }
        let find = |key: &str| {
            f.rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key))
                .map(|e| e.rect)
                .unwrap()
        };
        let list = find("palette-list");
        let row = find("palette-row-30");
        assert!(row[1] >= list[1] && row[1] + row[3] <= list[1] + list[3]);
    }

    #[test]
    fn tab_stays_in_the_path_field() {
        crate::isolated_test::run("keys::tests::tab_stays_in_the_path_field", || {
            let mut f = Fixture::new(&["a.txt"]);
            let file = f.path("a.txt");
            f.set(|s| s.pane_mut().select_only(file.clone()));
            let before = f.rt.state.pane().location.clone();
            f.press_with(
                Key::Command('l'),
                Mods {
                    ctrl: true,
                    ..Default::default()
                },
            );
            f.type_text("ab");
            for key in [Key::Tab, Key::Backspace, Key::Tab, Key::Delete] {
                f.press(key);
            }
            let text = |f: &Fixture| f.rt.state.location_edit.as_ref().map(|e| e.text.clone());
            assert_eq!(text(&f).as_deref(), Some("a"));
            assert_eq!(f.rt.state.pane().location, before);
            assert!(f.rt.state.jobs.is_empty());
            assert!(file.exists());
        });
    }

    #[test]
    fn a_long_notice_shows_all_of_its_words() {
        let mut f = Fixture::new(&[]);
        let words = "Files that replaced others stay where they are";
        f.set(|s| crate::actions::toast(s, words, None));
        let line = |f: &Fixture, words: &str| {
            f.rt.elements()
                .into_iter()
                .find(|e| e.text.as_deref() == Some(words))
                .map(|e| e.rect[3])
                .unwrap()
        };
        let tall = line(&f, words);
        f.set(|s| crate::actions::toast(s, "Short", None));
        assert!(tall > line(&f, "Short") * 1.5);
    }

    #[test]
    fn one_click_opens_and_ctrl_click_only_chooses() {
        crate::isolated_test::run(
            "keys::tests::one_click_opens_and_ctrl_click_only_chooses",
            || {
                let mut f = Fixture::new(&["a.txt"]);
                let folder = f.path("sub");
                std::fs::create_dir(&folder).unwrap();
                f.rt.update(|s, _| {
                    s.services.update_config(|c| {
                        c.general.activation = tally_core::config::ActivationMode::SingleClick
                    });
                    s.reload_current();
                });
                until(&mut f, |s| s.pane().entries.len() == 2);
                let click = |f: &mut Fixture, mods: Mods| {
                    let path = folder.clone();
                    f.rt.update(move |s, _| {
                        let pane = s.pane().id;
                        crate::actions::click_entry(s, pane, path, mods)
                    });
                    f.frame();
                };
                let here = f.dir.path().to_path_buf();
                let ctrl = Mods {
                    ctrl: true,
                    ..Mods::default()
                };
                click(&mut f, ctrl);
                assert_eq!(f.rt.state.pane().location.native_path(), Some(&*here));
                assert!(f.rt.state.pane().selection.contains(&folder));
                click(&mut f, Mods::default());
                until(&mut f, |s| {
                    s.pane().location.native_path() == Some(folder.as_path())
                });
            },
        );
    }

    #[test]
    fn a_middle_click_scrolls_from_empty_space_but_not_from_a_file() {
        let names: Vec<String> = (0..300).map(|n| format!("{n:03}.txt")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut f = Fixture::new(&names);
        for view in [
            tally_core::config::ViewMode::Grid,
            tally_core::config::ViewMode::List,
        ] {
            f.rt.update(|s, _| crate::actions::set_view(s, view));
            for _ in 0..10 {
                f.frame();
            }
            let tiles: Vec<_> =
                f.rt.elements()
                    .into_iter()
                    .filter(|e| e.role == "option" && e.rect[1] > 150.0 && e.rect[1] < 600.0)
                    .map(|e| e.rect)
                    .collect();
            let [x, y, w, h] = tiles[0];
            let top = |f: &Fixture| {
                f.rt.elements()
                    .into_iter()
                    .find(|e| e.role == "option")
                    .map(|e| (e.path, e.rect[1] as i32))
            };
            let spin = |f: &mut Fixture, from: (f32, f32)| {
                let middle = rune::PointerButton::Middle;
                f.rt.pointer_move(from.0, from.1);
                f.rt.button_down(from.0, from.1, middle);
                f.frame();
                f.rt.pointer_move(from.0, from.1 + 120.0);
                for _ in 0..20 {
                    f.frame();
                }
                f.rt.button_up(from.0, from.1 + 120.0, middle);
                f.frame();
            };
            let before = top(&f);
            spin(&mut f, (x + 40.0, y + h / 2.0));
            assert_eq!(top(&f), before, "{view:?}: a file started it");
            assert_eq!(f.rt.state.tabs.len(), 1);
            let blank = match view {
                tally_core::config::ViewMode::Grid => x - 3.0,
                _ => x + w * 0.45,
            };
            spin(&mut f, (blank, y + h / 2.0));
            assert_ne!(top(&f), before, "{view:?}: empty space did not");
        }
    }

    fn rect_ending(f: &Fixture, end: &str) -> [f32; 4] {
        f.rt.elements()
            .into_iter()
            .find(|e| e.path.ends_with(end))
            .unwrap_or_else(|| panic!("no {end}"))
            .rect
    }

    fn tab_rect(f: &Fixture, index: usize) -> [f32; 4] {
        rect_ending(f, &format!("/t-{}", f.rt.state.tabs[index].id))
    }

    fn chip_rect(f: &Fixture, pane: usize) -> [f32; 4] {
        rect_ending(f, &format!("/chip-{}", f.rt.state.tabs[0].panes[pane].id))
    }

    fn middle([x, y, w, h]: [f32; 4]) -> (f32, f32) {
        (x + w / 2.0, y + h / 2.0)
    }

    fn frames(f: &mut Fixture, count: usize) {
        for _ in 0..count {
            f.frame();
        }
    }

    fn drag(f: &mut Fixture, from: (f32, f32), stops: &[(f32, f32)], rest: usize) {
        f.rt.pointer_move(from.0, from.1);
        f.rt.pointer_down(from.0, from.1);
        f.frame();
        for stop in stops {
            f.rt.pointer_move(stop.0, stop.1);
            frames(f, rest);
        }
        let last = stops.last().unwrap();
        f.rt.pointer_up(last.0, last.1);
        frames(f, 30);
    }

    fn folders_in(f: &mut Fixture, names: &[&str]) -> Vec<std::path::PathBuf> {
        names
            .iter()
            .map(|name| {
                let path = f.path(name);
                std::fs::create_dir(&path).unwrap();
                path
            })
            .collect()
    }

    fn shown(s: &Ui) -> Vec<Vec<String>> {
        s.tabs
            .iter()
            .map(|tab| tab.panes.iter().map(|p| p.location.title()).collect())
            .collect()
    }

    #[test]
    fn a_tab_held_over_another_joins_it_and_a_quick_pass_only_reorders() {
        let mut f = Fixture::new(&["a.txt"]);
        let made = folders_in(&mut f, &["one", "two", "three"]);
        f.rt.update(move |s, _| {
            for path in made {
                s.add_tab(Location::local(path));
            }
            s.close_tab(0);
        });
        frames(&mut f, 30);
        assert_eq!(shown(&f.rt.state), [["one"], ["two"], ["three"]]);

        let (first, last) = (tab_rect(&f, 0), tab_rect(&f, 2));
        drag(&mut f, middle(first), &[middle(last)], 1);
        assert_eq!(shown(&f.rt.state), [["two"], ["three"], ["one"]]);

        let (first, last) = (tab_rect(&f, 0), tab_rect(&f, 2));
        drag(&mut f, middle(first), &[middle(last)], 40);
        assert_eq!(
            shown(&f.rt.state),
            [vec!["three".to_string()], vec!["one".into(), "two".into()]]
        );
        assert_eq!(f.rt.state.active_tab, 1);

        let (first, last) = (tab_rect(&f, 1), tab_rect(&f, 0));
        let grab = (first[0] + 20.0, middle(first).1);
        drag(&mut f, grab, &[middle(last)], 40);
        assert_eq!(f.rt.state.tabs.len(), 2, "a split tab joined another");
    }

    #[test]
    fn a_tab_closed_while_another_is_dragged_leaves_the_rest_alone() {
        for closed in 0..3 {
            let mut f = Fixture::new(&["a.txt"]);
            let made = folders_in(&mut f, &["one", "two", "three"]);
            f.rt.update(move |s, _| {
                for path in made {
                    s.add_tab(Location::local(path));
                }
                s.close_tab(0);
            });
            frames(&mut f, 30);
            let held = middle(tab_rect(&f, 1));
            let body = (held.0, held.1 + 300.0);
            f.rt.pointer_move(held.0, held.1);
            f.rt.pointer_down(held.0, held.1);
            f.frame();
            f.rt.pointer_move(body.0, body.1);
            f.frame();
            let mut left = shown(&f.rt.state);
            left.remove(closed);
            f.rt.update(move |s, _| s.close_tab(closed));
            f.rt.pointer_move(body.0 + 5.0, body.1);
            f.frame();
            f.rt.pointer_up(body.0 + 5.0, body.1);
            frames(&mut f, 10);
            let mut names = shown(&f.rt.state).concat();
            let mut wanted = left.concat();
            names.sort();
            wanted.sort();
            assert_eq!(names, wanted, "closing {closed}");
            assert!(
                f.rt.state.tab_drops.split_side().is_none(),
                "closing {closed}"
            );
        }
    }

    #[test]
    fn a_pane_notices_when_a_folder_far_above_it_goes_away_and_comes_back() {
        let mut f = Fixture::new(&["a.txt"]);
        let deep = f.path("one/two/three");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("kept.txt"), "kept").unwrap();
        let watched = crate::watch::Watched::new(std::sync::Arc::new(|| {})).unwrap();
        f.rt.state.changes = Some(crate::watch::Changes::follow(watched));
        let target = deep.clone();
        f.rt.update(move |s, _| s.navigate(Location::local(target)));
        until(&mut f, |s| s.pane().entries.len() == 1);
        let away = f.path("away");
        std::fs::rename(f.path("one"), &away).unwrap();
        until(&mut f, |s| s.pane().entries.is_empty());
        std::fs::rename(&away, f.path("one")).unwrap();
        until(&mut f, |s| s.pane().entries.len() == 1);
        std::fs::write(deep.join("new.txt"), "new").unwrap();
        until(&mut f, |s| s.pane().entries.len() == 2);
    }

    #[test]
    fn undo_says_when_a_replaced_file_stays_behind() {
        crate::isolated_test::run(
            "keys::tests::undo_says_when_a_replaced_file_stays_behind",
            || {
                let mut f = Fixture::new(&["a.txt", "b.txt"]);
                let into = f.path("sub");
                std::fs::create_dir(&into).unwrap();
                std::fs::write(into.join("a.txt"), "there").unwrap();
                let files = vec![f.path("a.txt"), f.path("b.txt")];
                f.rt.update({
                    let into = into.clone();
                    move |s, _| {
                        crate::actions::paste_paths(s, files, into, true);
                    }
                });
                until(&mut f, |s| !s.conflicts.is_empty());
                let (_, _, reply, _) = f.rt.state.conflicts.remove(0);
                reply.send(ConflictChoice::Replace).unwrap();
                until(&mut f, |s| !s.services.working());
                f.set(|s| s.dialog = None);
                f.rt.update(|s, _| crate::actions::run_command(s, "undo"));
                let told = |s: &Ui| {
                    s.toasts
                        .entries()
                        .iter()
                        .any(|entry| entry.options.title.contains("stay put"))
                };
                assert!(told(&f.rt.state));
                until(&mut f, |s| !s.services.working());
                assert!(f.path("b.txt").exists());
                assert!(!f.path("a.txt").exists());
                assert!(into.join("a.txt").exists());
            },
        );
    }

    #[test]
    fn a_folder_never_offers_to_go_inside_itself() {
        let f = Fixture::new(&[]);
        let ui = &f.rt.state;
        let folder = std::path::Path::new("/x/top");
        let inside = std::path::Path::new("/x/top/inner");
        assert!(!crate::actions::takes_from(ui, inside, &[folder.into()]));
        assert!(!crate::actions::takes_from(ui, folder, &[folder.into()]));
        assert!(!crate::actions::takes_from(ui, folder, &[inside.into()]));
        assert!(crate::actions::takes_from(ui, inside, &["/x/other".into()]));
    }

    #[test]
    fn a_drag_from_this_window_is_judged_like_one_from_outside() {
        let mut f = Fixture::new(&[]);
        let files: Vec<PathBuf> = ["/x/one/a", "/x/one/dir", "/y/two/b", "sftp://host/share/c"]
            .map(PathBuf::from)
            .into();
        let folders = [
            "/",
            "/x",
            "/x/one",
            "/x/one/dir",
            "/x/one/dir/deep/er",
            "/x/one/dirt",
            "/y/two",
            "/y/two/other",
            "sftp://host/share",
            "sftp://host/share/c/in",
            "",
        ];
        for carried in [
            files.clone(),
            files[..2].to_vec(),
            vec![PathBuf::from("/")],
            vec![],
        ] {
            let judged = |ui: &Ui| {
                folders.map(|folder| {
                    let folder = std::path::Path::new(folder);
                    (
                        crate::actions::holds_itself(ui, folder, &carried),
                        crate::actions::takes_from(ui, folder, &carried),
                    )
                })
            };
            f.rt.state.carried = None;
            let outside = judged(&f.rt.state);
            f.rt.state.carried = Some(PathSet::new(carried.clone()));
            assert!(f.rt.state.carried_as(&carried).is_some());
            assert_eq!(judged(&f.rt.state), outside, "{carried:?}");
        }
        f.rt.state.carried = Some(PathSet::new(files.clone()));
        let mut other = files.clone();
        other[1] = "/z/elsewhere".into();
        assert!(f.rt.state.carried_as(&other).is_none());
        assert!(!crate::actions::takes_from(
            &f.rt.state,
            std::path::Path::new("/z"),
            &other
        ));
    }

    #[test]
    fn a_dragged_folder_is_refused_by_itself_and_its_parent_until_let_go() {
        let mut f = Fixture::new(&["a.txt"]);
        let made = folders_in(&mut f, &["held", "other"]);
        let (held, other) = (made[0].clone(), made[1].clone());
        f.set(|s| s.reload_current());
        until(&mut f, |s| s.pane().entry(&other).is_some());
        let row =
            f.rt.elements()
                .into_iter()
                .find(|e| e.text.as_deref() == Some("held"))
                .unwrap()
                .rect;
        let (x, y) = middle(row);
        f.rt.pointer_move(x, y);
        f.rt.pointer_down(x, y);
        f.frame();
        f.rt.pointer_move(x + 48.0, y + 48.0);
        let drag = f.rt.take_drag_out().unwrap();
        frames(&mut f, 1);
        let files = vec![held.clone()];
        let ui = &f.rt.state;
        assert!(ui.carried_as(&files).is_some());
        assert!(!crate::actions::drop_allowed(ui, &held, &files));
        assert!(!crate::actions::drop_allowed(ui, f.dir.path(), &files));
        assert!(crate::actions::drop_allowed(ui, &other, &files));
        f.rt.drag_end_sink()
            .borrow_mut()
            .push((drag.path, rune::DragOutcome::Cancelled));
        frames(&mut f, 2);
        assert!(f.rt.state.carried.is_none());
    }

    #[test]
    fn move_to_from_several_folders_offers_every_folder_but_their_own() {
        let mut f = Fixture::new(&["a.txt"]);
        let made = folders_in(&mut f, &["one", "two"]);
        let (one, two) = (made[0].clone(), made[1].clone());
        let root = f.dir.path().to_path_buf();
        let move_from = |f: &mut Fixture, files: Vec<PathBuf>| {
            f.rt.state.moving = Some(PathSet::new(files));
        };
        let files = vec![f.path("a.txt"), one.join("b.txt")];
        move_from(&mut f, files);
        assert!(crate::actions::move_destination(&f.rt.state).is_ok());
        let files = vec![f.path("a.txt"), two.clone()];
        move_from(&mut f, files);
        assert_eq!(
            crate::actions::move_destination(&f.rt.state),
            Err("Open the folder to move to")
        );
        let files = vec![one.join("b.txt"), two.join("c.txt")];
        move_from(&mut f, files);
        assert_eq!(
            crate::actions::move_destination(&f.rt.state),
            Ok(root.clone())
        );
        assert!(f.rt.state.moving_away(&two.join("c.txt")));
        assert!(!f.rt.state.moving_away(&two));
        let files = vec![one.join("b.txt"), root.clone()];
        move_from(&mut f, files);
        assert_eq!(
            crate::actions::move_destination(&f.rt.state),
            Err("A folder can’t be moved into itself")
        );
    }

    #[test]
    fn a_folder_pulled_out_of_a_split_tab_gets_its_own_tab() {
        let mut f = Fixture::new(&["a.txt"]);
        let made = folders_in(&mut f, &["one", "two", "three"]);
        f.rt.update(move |s, _| {
            for path in made {
                s.add_tab(Location::local(path));
            }
            s.close_tab(0);
            s.merge_tab_into(1, 0, true);
        });
        frames(&mut f, 30);
        let split = vec!["one".to_string(), "two".into()];
        let third = vec!["three".to_string()];
        assert_eq!(shown(&f.rt.state), [split.clone(), third.clone()]);

        let chip = middle(chip_rect(&f, 0));
        drag(&mut f, chip, &[chip], 2);
        assert_eq!(f.rt.state.tabs[0].active, 0);
        assert_eq!(f.rt.state.active_tab, 0);

        let chip = middle(chip_rect(&f, 1));
        drag(&mut f, chip, &[(chip.0, chip.1 + 8.0)], 2);
        assert_eq!(shown(&f.rt.state), [split, third], "a small slip split it");

        let body = (chip.0, chip.1 + 200.0);
        drag(&mut f, chip, &[body], 4);
        assert_eq!(shown(&f.rt.state), [["one"], ["two"], ["three"]]);
        assert!(f.rt.state.tab_drops.pane.is_none());

        f.rt.update(|s, _| s.merge_tab_into(1, 0, true));
        frames(&mut f, 30);
        let chip = middle(chip_rect(&f, 0));
        let target = middle(tab_rect(&f, 1));
        drag(&mut f, chip, &[(chip.0, chip.1 + 200.0), target], 40);
        assert_eq!(
            shown(&f.rt.state),
            [vec!["two".to_string()], vec!["three".into(), "one".into()]]
        );
    }

    #[test]
    fn the_palette_pins_the_chosen_folder_and_offers_to_unpin_it() {
        crate::isolated_test::run(
            "keys::tests::the_palette_pins_the_chosen_folder_and_offers_to_unpin_it",
            || {
                let mut f = Fixture::new(&["a.txt"]);
                let folder = f.path("sub");
                std::fs::create_dir(&folder).unwrap();
                assert!(crate::actions::folder_to_pin(&f.rt.state).is_none());
                f.rt.update(|s, _| s.reload_current());
                until(&mut f, |s| s.pane().entries.len() == 2);
                f.rt.update(|s, _| s.pane_mut().select_only(folder.clone()));
                let label = |s: &Ui| {
                    let command = crate::actions::COMMANDS.iter().find(|c| c.id == "pin");
                    crate::actions::command_label(s, command.unwrap())
                };
                assert_eq!(label(&f.rt.state), "Pin to Sidebar");
                f.rt.update(|s, _| crate::actions::run_command(s, "pin"));
                until(&mut f, |s| {
                    crate::actions::is_pinned(s, &Location::local(folder.clone()))
                });
                assert_eq!(label(&f.rt.state), "Unpin from Sidebar");
                f.rt.update(|s, _| crate::actions::run_command(s, "pin"));
                until(&mut f, |s| s.bookmarks.is_empty());
            },
        );
    }

    #[test]
    fn back_passes_a_file_stop_that_was_left_before_it_resolved() {
        let mut f = Fixture::new(&[]);
        std::fs::create_dir(f.path("sub")).unwrap();
        std::fs::write(f.path("sub/a.txt"), "x").unwrap();
        let first = f.rt.state.pane().location.clone();
        let sub = Location::local(f.path("sub"));
        let file = Location::local(f.path("sub/a.txt"));
        f.rt.update(|s, _| {
            s.navigate(file);
            s.navigate(sub.clone());
        });
        until(&mut f, |s| !s.pane().loading);
        assert_eq!(f.rt.state.pane().location, sub);
        f.set(|s| s.go_back());
        until(&mut f, |s| !s.pane().loading && s.pane().location == first);
        f.set(|s| s.go_forward());
        until(&mut f, |s| !s.pane().loading && s.pane().location == sub);
    }

    #[test]
    fn a_saved_server_can_be_unpinned_from_its_menu() {
        crate::isolated_test::run(
            "keys::tests::a_saved_server_can_be_unpinned_from_its_menu",
            || {
                let mut f = Fixture::new(&["a.txt"]);
                let server = Location::Remote {
                    uri: "sftp://me@nowhere.local/srv".into(),
                    label: "Work".into(),
                };
                f.set(|s| crate::actions::toggle_pin(s, server.clone()));
                until(&mut f, |s| s.bookmarks.len() == 1);
                assert_eq!(f.rt.state.bookmarks[0].label, "Work");
                f.set(|s| s.navigate(Location::Network));
                f.frame();
                let shown = f.rt.elements();
                assert!(
                    shown
                        .iter()
                        .any(|e| e.text.as_deref() == Some("sftp://me@nowhere.local/srv"))
                );
                let point = rune::PointerPress { x: 300.0, y: 200.0 };
                f.set(|s| crate::actions::place_context(s, server.clone(), point));
                f.frame();
                let unpin =
                    f.rt.elements()
                        .into_iter()
                        .find(|e| e.label.as_deref() == Some("Unpin from Sidebar"))
                        .expect("the menu can unpin it")
                        .path;
                f.rt.click(&unpin);
                until(&mut f, |s| s.bookmarks.is_empty());
            },
        );
    }

    #[test]
    fn properties_follow_the_file_they_describe() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        let (old, new) = (f.path("a.txt"), f.path("c.txt"));
        f.rt.update(|s, _| {
            let path = s.pane().cursor.clone().unwrap();
            crate::actions::open_properties(s, path);
        });
        let shows = |path: PathBuf, size: u64| move |s: &Ui| matches!(&s.dialog, Some(Dialog::Properties { entry, .. }) if entry.path() == path && entry.size == size);
        until(&mut f, shows(old.clone(), 1));
        std::fs::write(&old, "longer").unwrap();
        f.rt.update(|s, _| s.reload_current());
        until(&mut f, shows(old.clone(), 6));
        std::fs::rename(&old, &new).unwrap();
        f.rt.update(|s, _| s.reload_current());
        until(&mut f, shows(new.clone(), 6));
        std::fs::remove_file(&new).unwrap();
        f.rt.update(|s, _| s.reload_current());
        until(&mut f, |s| s.dialog.is_none());
    }

    fn archived(f: &Fixture) -> Location {
        let folder = f.path("Notes");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("one.txt"), "first").unwrap();
        std::fs::write(folder.join("two.txt"), "second").unwrap();
        let source = f.path("notes.zip");
        tally_core::archive::create(
            &[folder],
            &source,
            tally_core::archive::ArchiveFormat::Zip,
            tally_core::archive::Compression::Fast,
            None,
            &Default::default(),
        )
        .unwrap();
        Location::Archive(tally_core::location::ArchiveLocation {
            source,
            inner: Vec::new(),
        })
    }

    #[test]
    fn files_dropped_from_an_archive_are_unpacked_beside_what_is_there() {
        crate::isolated_test::run(
            "keys::tests::files_dropped_from_an_archive_are_unpacked_beside_what_is_there",
            || {
                let mut f = Fixture::new(&[]);
                let Location::Archive(archive) = archived(&f) else {
                    unreachable!()
                };
                let source = archive.source;
                let dest = f.path("Out");
                std::fs::create_dir(&dest).unwrap();
                std::fs::write(dest.join("one.txt"), "mine").unwrap();
                let picked = ["one.txt", "two.txt"].map(|name| source.join("Notes").join(name));
                let to = dest.clone();
                f.rt.update(|s, tx| crate::actions::drop_into(s, to, &picked, tx));
                until(&mut f, |s| {
                    s.jobs.len() == 1 && s.jobs.iter().all(|job| !job.running)
                });
                let read = |name: &str| std::fs::read_to_string(dest.join(name)).unwrap();
                assert_eq!(read("one.txt"), "mine");
                assert_eq!(read("one (2).txt"), "first");
                assert_eq!(read("two.txt"), "second");
                assert!(source.is_file());
                let step = |f: &mut Fixture, undo: bool| {
                    let jobs = f.rt.state.jobs.len();
                    f.rt.update(|s, _| {
                        let command = if undo { "undo" } else { "redo" };
                        crate::actions::run_command(s, command);
                    });
                    until(f, |s| {
                        s.jobs.len() == jobs + 1 && s.jobs.iter().all(|job| !job.running)
                    });
                };
                for _ in 0..2 {
                    step(&mut f, true);
                    assert!(!dest.join("one (2).txt").exists());
                    assert!(!dest.join("two.txt").exists());
                    assert_eq!(read("one.txt"), "mine");
                    step(&mut f, false);
                    assert_eq!(read("one (2).txt"), "first");
                    assert_eq!(read("two.txt"), "second");
                }
                let trash = tally_core::trash::home_trash();
                for emptied in ["files", "info"] {
                    std::fs::remove_dir(trash.join(emptied)).unwrap();
                }
            },
        );
    }

    #[test]
    fn extract_all_ignores_the_selection() {
        let mut f = Fixture::new(&[]);
        std::fs::write(f.path("loose.txt"), "loose").unwrap();
        std::fs::create_dir(f.path("Notes")).unwrap();
        let source = f.path("both.zip");
        tally_core::archive::create(
            &[f.path("Notes"), f.path("loose.txt")],
            &source,
            tally_core::archive::ArchiveFormat::Zip,
            tally_core::archive::Compression::Fast,
            None,
            &Default::default(),
        )
        .unwrap();
        let archive = Location::Archive(tally_core::location::ArchiveLocation {
            source,
            inner: Vec::new(),
        });
        f.set(|s| s.navigate(archive));
        until(&mut f, |s| !s.pane().loading);
        assert_eq!(f.rt.state.pane().selection.len(), 1);
        f.set(crate::actions::extract_all_here);
        let out = f.path("both");
        until(&mut f, |_| {
            out.join("loose.txt").exists() && out.join("Notes").exists()
        });
    }

    #[test]
    fn archives_keep_folder_counts_and_preview_what_is_inside() {
        let mut f = Fixture::new(&[]);
        let archive = archived(&f);
        f.set(|s| s.navigate(archive.clone()));
        until(&mut f, |s| !s.pane().loading);
        let counted = |s: &Ui| {
            let folder = s.pane().visible_entries().next().unwrap().clone();
            folder.folder_items()
        };
        assert_eq!(counted(&f.rt.state), Some(2));
        f.set(|s| crate::actions::sort_by(s, tally_core::entry::SortKey::Size));
        until(&mut f, |_| true);
        assert_eq!(counted(&f.rt.state), Some(2));

        let Location::Archive(mut inside) = archive else {
            unreachable!();
        };
        inside.inner.push("Notes".into());
        f.set(|s| s.navigate(Location::Archive(inside)));
        until(&mut f, |s| !s.pane().loading);
        f.type_text("two");
        until(&mut f, |s| s.pane().visible_entries().count() == 1);
        f.set(crate::actions::clear_search);
        until(&mut f, |s| s.pane().visible_entries().count() == 2);
        f.press(Key::Home);
        f.set(crate::actions::open_glance);
        let mut seen = Vec::new();
        for _ in 0..2 {
            until(&mut f, |s| {
                s.glance.as_ref().is_some_and(|glance| {
                    !matches!(glance.content, crate::state::GlanceContent::Loading)
                })
            });
            let glance = f.rt.state.glance.as_ref().unwrap();
            let crate::state::GlanceContent::Text { content, .. } = &glance.content else {
                panic!("{} has no preview", glance.entry.name);
            };
            seen.push(content.to_string());
            f.set(|s| crate::glance::step_to(s, 1));
        }
        seen.sort();
        assert_eq!(seen, ["first", "second"]);
    }

    #[test]
    fn a_dragged_column_edge_stays_under_the_pointer() {
        for width in [900.0, SIZE.0, 2400.0] {
            let mut f = Fixture::new(&["a.txt"]);
            f.set(|s| {
                s.preview_open = false;
                s.sidebar_open = false;
                s.pane_mut().view = tally_core::config::ViewMode::List;
            });
            f.rt.set_viewport((width, SIZE.1), 1.0);
            f.frame();
            f.frame();
            let grip = |f: &Fixture| {
                f.rt.elements()
                    .into_iter()
                    .find(|e| e.path.contains("column-Type") && e.path.ends_with("column-grip"))
                    .expect("a grip on the Type column")
                    .rect
            };
            let before = grip(&f);
            let (x, y) = (before[0] + before[2] / 2.0, before[1] + before[3] / 2.0);
            f.rt.pointer_down(x, y);
            f.rt.pointer_move(x - 10.0, y);
            f.rt.pointer_move(x - 24.0, y);
            f.rt.pointer_up(x - 24.0, y);
            f.frame();
            let moved = grip(&f)[0] - before[0];
            assert!((moved + 24.0).abs() < 1.0, "{moved} at {width}");
        }
    }

    fn open_with(f: &mut Fixture, count: usize) {
        let paths = vec![f.path("a.txt")];
        f.set(|s| {
            s.open_with_apps = apps(count);
            s.open_with_default = None;
            s.open_with_selected = 0;
            s.dialog = Some(Dialog::OpenWith { paths });
        });
    }

    #[test]
    fn filtering_applications_leaves_the_list_as_tall_as_it_was() {
        let mut f = Fixture::new(&["a.txt"]);
        open_with(&mut f, 6);
        f.frame();
        let search = |f: &Fixture| {
            f.rt.elements()
                .into_iter()
                .find(|e| e.label.as_deref() == Some("Search applications"))
                .expect("search field")
                .rect
        };
        let before = search(&f);
        f.type_text("zzqq");
        f.frame();
        assert_eq!(search(&f), before);
    }

    #[test]
    fn clicking_an_application_picks_it_and_a_second_click_opens_it() {
        let mut f = Fixture::new(&["a.txt"]);
        let row = "app-app03.desktop";
        open_with(&mut f, 6);
        f.rt.click(row);
        assert!(f.rt.state.dialog.is_some());
        assert_eq!(f.rt.state.open_with_selected, 3);
        f.rt.click(row);
        f.frame();
        assert!(f.rt.state.dialog.is_none());
        open_with(&mut f, 6);
        f.rt.click("app-app01.desktop");
        f.frame();
        f.press(Key::Down);
        assert_eq!(f.rt.state.open_with_selected, 2);
        f.press(Key::Enter);
        assert!(f.rt.state.dialog.is_none());
    }

    #[test]
    fn a_selection_with_an_unread_folder_shows_its_size_as_a_minimum() {
        let mut f = Fixture::new(&[]);
        std::fs::create_dir(f.path("folder")).unwrap();
        std::fs::write(f.path("a.txt"), "x".repeat(10)).unwrap();
        f.set(Ui::reload_current);
        until(&mut f, |s| s.pane().entries.len() == 2);
        for entry in f.rt.state.pane().entries.iter() {
            entry.set_folder(tally_core::entry::Measured::default());
        }
        f.set(|s| s.pane_mut().select_all());
        assert_eq!(f.rt.state.pane().selected_totals().size_label(), "10 B+");
        for entry in f.rt.state.pane().entries.iter() {
            entry.set_folder(tally_core::entry::Measured::whole(5, 1));
        }
        f.set(|s| {
            let paths = s.pane().selection.iter().collect::<Vec<_>>();
            s.pane_mut().select_only(paths[0].clone());
            s.pane_mut().select_all();
        });
        assert_eq!(f.rt.state.pane().selected_totals().size_label(), "15 B");
    }

    fn says(f: &Fixture, words: &str) -> bool {
        let shown = |e: rune::ElementInfo| e.text.is_some_and(|text| text.contains(words));
        f.rt.elements().into_iter().any(shown)
    }

    #[test]
    fn a_name_that_cannot_be_used_stays_in_the_box_to_be_fixed() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        let old = f.path("a.txt");
        f.set(|s| s.pane_mut().select_only(old.clone()));
        f.press(Key::Function(2));
        let long = "x".repeat(300);
        for (name, reason) in [
            ("a/b", "can’t contain"),
            ("..", "can’t be used"),
            (long.as_str(), "too long"),
        ] {
            f.set(|s| s.inline_edit.as_mut().unwrap().edit.replace_text(name));
            f.press(Key::Enter);
            assert_eq!(f.rt.state.inline_edit.as_ref().unwrap().edit.text, name);
            assert!(says(&f, reason), "{reason}");
        }
        f.set(|s| s.inline_edit.as_mut().unwrap().edit.replace_text("c"));
        f.type_text("d");
        f.press(Key::Enter);
        until(&mut f, |s| s.pane().entry(&old).is_none());
        assert!(f.path("cd").exists());
    }

    #[test]
    fn a_folded_sidebar_section_is_folded_in_the_next_window() {
        crate::isolated_test::run(
            "keys::tests::a_folded_sidebar_section_is_folded_in_the_next_window",
            || {
                let folded = |f: &Fixture| !says(f, "File System");
                let toggle = |f: &mut Fixture| {
                    let header = |e: &rune::ElementInfo| {
                        e.key.as_deref() == Some("section-header")
                            && e.label.as_deref() == Some("Places")
                    };
                    let path = f.rt.elements().into_iter().find(header).unwrap().path;
                    f.rt.click(&path);
                };
                let mut f = Fixture::new(&["a.txt"]);
                assert!(!folded(&f));
                toggle(&mut f);
                f.frame();
                assert!(folded(&f));
                drop(f);
                let mut f = Fixture::new(&["a.txt"]);
                assert!(folded(&f));
                toggle(&mut f);
                f.frame();
                assert!(!folded(&f));
            },
        );
    }

    #[test]
    fn grouping_a_list_scrolled_home_shows_the_first_heading() {
        use tally_core::config::ViewMode;
        for view in [ViewMode::List, ViewMode::Grid] {
            let names: Vec<String> = (0..400).map(|i| format!("{i:03}.txt")).collect();
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            let mut f = Fixture::new(&names);
            f.set(|s| crate::actions::set_view(s, view));
            for key in [Key::End, Key::Home] {
                f.press(key);
                for _ in 0..30 {
                    f.frame();
                }
            }
            f.set(|s| crate::actions::set_group(s, tally_core::entry::GroupKey::Type));
            for _ in 0..30 {
                f.frame();
            }
            let scroll = format!("{}-scroll", f.rt.state.pane().scroll_key_for());
            let elements = f.rt.elements();
            let view_top = elements
                .iter()
                .find(|e| e.key.as_deref() == Some(scroll.as_str()))
                .unwrap()
                .rect[1];
            let heading = elements.iter().find(|e| e.role == "heading").unwrap();
            assert!(heading.rect[1] >= view_top, "{view:?} {:?}", heading.rect);
        }
    }

    #[test]
    fn quick_look_says_why_a_file_cannot_be_opened() {
        use std::os::unix::fs::PermissionsExt;
        for (name, words) in [
            ("broken.link", "This link is broken"),
            ("secret.txt", "You don’t have permission"),
        ] {
            let mut f = Fixture::new(&["secret.txt"]);
            std::os::unix::fs::symlink(f.path("gone"), f.path("broken.link")).unwrap();
            std::fs::set_permissions(f.path("secret.txt"), PermissionsExt::from_mode(0o000))
                .unwrap();
            f.set(Ui::reload_current);
            let path = f.path(name);
            until(&mut f, |s| s.pane().entry(&path).is_some());
            f.set(|s| s.pane_mut().select_only(path.clone()));
            f.press(Key::Text(" ".into()));
            f.set(|s| s.preview_open = false);
            assert!(!says(&f, words), "{name}");
            until(&mut f, |_| true);
            assert!(says(&f, words), "{name}");
        }
    }

    #[test]
    fn a_link_to_nothing_reads_as_broken_when_links_are_not_followed() {
        crate::isolated_test::run(
            "keys::tests::a_link_to_nothing_reads_as_broken_when_links_are_not_followed",
            || {
                let mut f = Fixture::new(&["a.txt"]);
                f.set(|s| {
                    s.services
                        .update_config(|c| c.advanced.follow_symlinks = false)
                });
                let link = f.path("link");
                std::os::unix::fs::symlink("/no/such/place", &link).unwrap();
                f.set(Ui::reload_current);
                until(&mut f, |s| s.pane().entry(&link).is_some());
                f.set(|s| s.pane_mut().select_only(link.clone()));
                until(&mut f, |_| true);
                assert!(says(&f, "This link is broken"));
            },
        );
    }

    #[test]
    fn quick_look_says_plainly_that_a_picture_is_damaged_or_empty() {
        let mut f = Fixture::new(&["a.png", "b.png"]);
        std::fs::write(f.path("b.png"), "").unwrap();
        for (name, words) in [
            ("a.png", "This picture can’t be shown"),
            ("b.png", "This file is empty"),
        ] {
            let file = f.path(name);
            f.set(|s| s.pane_mut().select_only(file.clone()));
            f.set(crate::actions::open_glance);
            until(&mut f, |s| {
                s.glance.as_ref().is_some_and(|glance| {
                    matches!(glance.content, crate::state::GlanceContent::Error(_))
                })
            });
            f.frame();
            assert!(says(&f, words), "{name}");
            f.press(Key::Escape);
        }
    }

    #[test]
    fn a_location_sort_stays_with_the_view_that_shows_locations() {
        crate::isolated_test::run(
            "keys::tests::a_location_sort_stays_with_the_view_that_shows_locations",
            || {
                let mut f = Fixture::new(&["a.txt", "b.txt"]);
                let here = f.rt.state.pane().location.clone();
                let usual = f.rt.state.pane().sort;
                let location = tally_core::entry::SortKey::Location;
                f.set(|s| s.navigate(Location::Recent));
                f.set(|s| crate::actions::sort_by(s, location));
                f.set(|s| crate::actions::sort_by(s, location));
                f.set(|s| s.navigate(here));
                assert_eq!(f.rt.state.pane().sort, usual);
                f.set(|s| s.navigate(Location::Recent));
                assert!(f.rt.state.pane().sorted_by(location));
                assert!(f.rt.state.pane().sort.descending);
            },
        );
    }

    #[test]
    fn a_folder_holding_an_unreadable_one_shows_its_size_as_a_minimum() {
        use std::os::unix::fs::PermissionsExt;
        let mut f = Fixture::new(&[]);
        let shut = f.path("outer/shut");
        std::fs::create_dir_all(&shut).unwrap();
        std::fs::write(f.path("outer/a.txt"), "abc").unwrap();
        std::fs::set_permissions(&shut, PermissionsExt::from_mode(0o000)).unwrap();
        f.set(Ui::reload_current);
        until(&mut f, |s| s.pane().entries.len() == 1);
        let outer = f.path("outer");
        f.set(|s| s.pane_mut().select_only(outer.clone()));
        f.set(|s| crate::actions::open_properties(s, outer.clone()));
        until(&mut f, |s| s.pane().selected_totals().size > 0);
        std::fs::set_permissions(&shut, PermissionsExt::from_mode(0o755)).unwrap();
        assert_eq!(f.rt.state.pane().selected_totals().size_label(), "3 B+");
        assert!(says(&f, "2+"));
    }

    fn row_visible(f: &Fixture, key: &str) -> bool {
        let list =
            f.rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some("open-with-list"))
                .expect("application list");
        let Some(row) =
            f.rt.elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(key))
        else {
            return false;
        };
        let [_, top, _, height] = row.visible;
        let [_, list_top, _, list_height] = list.visible;
        height > 0.0 && top >= list_top - 0.5 && top + height <= list_top + list_height + 0.5
    }

    #[test]
    fn open_with_arrows_follow_the_active_row_and_tab_skips_the_list() {
        let mut f = Fixture::new(&["a.txt"]);
        open_with(&mut f, 40);
        for _ in 0..30 {
            f.press(Key::Down);
        }
        assert_eq!(f.rt.state.open_with_selected, 30);
        assert!(
            row_visible(&f, "app-app30.desktop"),
            "active row scrolled offscreen"
        );
        f.press(Key::PageUp);
        assert_eq!(f.rt.state.open_with_selected, 22);
        assert!(row_visible(&f, "app-app22.desktop"));

        let start = f.focused_key();
        let mut stops = Vec::new();
        for _ in 0..TAB_LIMIT {
            f.press(Key::Tab);
            let at = f.focused_key().unwrap_or_default();
            if Some(&at) == start.as_ref() {
                break;
            }
            stops.push(at);
        }
        let rows = stops.iter().filter(|k| k.starts_with("app-")).count();
        assert!(
            rows <= 1,
            "Tab walked through {rows} application rows: {stops:?}"
        );
        assert!(stops.len() < 8, "too many Tab stops: {stops:?}");
    }

    #[test]
    fn open_with_zero_matches_shows_an_empty_state_and_return_does_nothing() {
        let mut f = Fixture::new(&["a.txt"]);
        open_with(&mut f, 12);
        f.type_text("zzqq");
        assert_eq!(f.rt.state.open_with_filter.text, "zzqq");
        let texts: Vec<String> = f.rt.elements().into_iter().filter_map(|e| e.text).collect();
        assert!(
            texts
                .iter()
                .any(|t| t.contains("No applications match") && t.contains("zzqq")),
            "{texts:?}"
        );
        f.press(Key::Enter);
        assert!(matches!(f.rt.state.dialog, Some(Dialog::OpenWith { .. })));
        f.press(Key::Escape);
        assert!(f.rt.state.dialog.is_none());
        assert!(f.rt.state.open_with_filter.text.is_empty());
    }

    pub(super) fn picker(
        f: &mut Fixture,
        extra: serde_json::Value,
    ) -> crossbeam_channel::Receiver<crate::services::PortalResponse> {
        let mut request = serde_json::json!({
            "id": 1,
            "save": false,
            "multiple": false,
            "directory": false,
            "title": "Open",
            "current_folder": format!("file://{}", f.dir.path().display()),
            "current_name": null,
            "filters": [],
        });
        for (name, value) in extra.as_object().unwrap() {
            request[name] = value.clone();
        }
        let (tx, rx) = crossbeam_channel::bounded(1);
        let mut ui = Ui::new_chooser(serde_json::from_value(request).unwrap(), tx);
        ui.window_size = [SIZE.0, SIZE.1];
        ui.last_frame_size = [SIZE.0, SIZE.1];
        f.rt = Runtime::new(ui, crate::view::view, SIZE, Env::new(true, 1.0));
        f.rt.on_key = Some(super::on_key);
        f.rt.poll = Some(|s: &mut Ui, _, tx: &mut rune::Tx| super::settle_focus(s, tx));
        until(f, |s| !s.pane().loading);
        rx
    }

    #[test]
    fn return_in_a_folder_saving_picker_saves_here_until_a_folder_is_focused() {
        crate::isolated_test::run(
            "keys::tests::return_in_a_folder_saving_picker_saves_here_until_a_folder_is_focused",
            || {
                let mut f = Fixture::new(&[]);
                let inner = f.path("inner");
                std::fs::create_dir(&inner).unwrap();
                let rx = picker(
                    &mut f,
                    serde_json::json!({"save": true, "directory": true, "files": ["x.txt"]}),
                );
                assert_eq!(f.rt.state.pane().cursor, None);
                f.press(Key::Down);
                f.press(Key::Enter);
                until(&mut f, |s| {
                    s.pane().location.native_path() == Some(inner.as_path()) && !s.pane().loading
                });
                assert!(rx.try_recv().is_err());
                assert_eq!(f.rt.state.pane().cursor, None);
                f.press(Key::Enter);
                until(&mut f, |s| s.chooser.is_none());
                assert_eq!(
                    rx.try_recv().unwrap().uris,
                    [tally_core::location::file_uri(&inner.join("x.txt"))]
                );
            },
        );
    }

    #[test]
    fn return_declines_an_incoming_transfer_only_from_its_decline_button() {
        use tally_core::nearby::localsend::{IncomingOffer, OfferDecision};

        let mut f = Fixture::new(&[]);
        let (decision, decided) = crossbeam_channel::bounded(1);
        let dest = f.dir.path().to_path_buf();
        f.set(|s| {
            s.dialog = Some(Dialog::IncomingTransfer {
                offer: Box::new(IncomingOffer {
                    session_id: "s1".into(),
                    sender_alias: "Phone".into(),
                    sender_model: String::new(),
                    sender_ip: std::net::Ipv4Addr::LOCALHOST.into(),
                    files: Vec::new(),
                    total_bytes: 0,
                    default_dest: dest.clone(),
                    decision,
                }),
                dest: rune::TextEdit::new(dest.display().to_string()),
            });
        });
        f.press(Key::Enter);
        assert!(decided.try_recv().is_err());
        f.focus_button("Decline");
        f.press(Key::Enter);
        assert!(f.rt.state.dialog.is_none());
        assert!(matches!(decided.try_recv(), Ok(OfferDecision::Decline)));
    }

    #[test]
    fn a_picker_opens_a_chosen_folder_and_sends_only_a_chosen_file() {
        crate::isolated_test::run(
            "keys::tests::a_picker_opens_a_chosen_folder_and_sends_only_a_chosen_file",
            || {
                let mut f = Fixture::new(&["a.txt"]);
                let inner = f.path("inner");
                std::fs::create_dir(&inner).unwrap();
                std::fs::write(inner.join("b.txt"), "x").unwrap();
                let rx = picker(&mut f, serde_json::json!({}));
                f.rt.click(crate::view::CHOOSER_ACCEPT_KEY);
                for _ in 0..10 {
                    f.rt.update(|s, tx| {
                        crate::runtime::poll(s, 0.0, tx);
                    });
                    f.frame();
                }
                assert!(f.rt.state.toasts.entries().is_empty());
                let folder = inner.clone();
                f.set(move |s| s.pane_mut().select_only(folder));
                f.rt.click(crate::view::CHOOSER_ACCEPT_KEY);
                until(&mut f, |s| {
                    s.pane().location.native_path() == Some(inner.as_path()) && !s.pane().loading
                });
                assert!(rx.try_recv().is_err());
                let file = inner.join("b.txt");
                f.set({
                    let file = file.clone();
                    move |s| s.pane_mut().select_only(file)
                });
                f.rt.click(crate::view::CHOOSER_ACCEPT_KEY);
                until(&mut f, |s| s.chooser.is_none());
                assert_eq!(
                    rx.try_recv().unwrap().uris,
                    [tally_core::location::file_uri(&file)]
                );
            },
        );
    }

    #[test]
    fn escape_in_a_picker_leaves_the_search_before_the_picker() {
        crate::isolated_test::run(
            "keys::tests::escape_in_a_picker_leaves_the_search_before_the_picker",
            || {
                let mut f = Fixture::new(&["a.txt"]);
                let rx = picker(&mut f, serde_json::json!({}));
                f.set(|s| crate::actions::run_command(s, "search"));
                for _ in 0..3 {
                    if f.rt.state.search_open {
                        f.press(Key::Escape);
                    }
                }
                assert!(!f.rt.state.search_open);
                assert!(f.rt.state.chooser.is_some());
                f.press(Key::Escape);
                assert!(rx.try_recv().unwrap().cancelled);
            },
        );
    }

    #[test]
    fn a_save_picker_takes_the_name_of_a_clicked_file_and_asks_before_replacing_it() {
        crate::isolated_test::run(
            "keys::tests::a_save_picker_takes_the_name_of_a_clicked_file_and_asks_before_replacing_it",
            || {
                let mut f = Fixture::new(&["old.txt"]);
                let rx = picker(
                    &mut f,
                    serde_json::json!({"save": true, "current_name": "draft.txt"}),
                );
                f.type_text("new");
                assert_eq!(f.rt.state.chooser.as_ref().unwrap().name.text, "new.txt");
                let (pane, old) = (f.rt.state.pane().id, f.path("old.txt"));
                f.set({
                    let old = old.clone();
                    move |s| crate::actions::click_entry(s, pane, old, Mods::default())
                });
                assert_eq!(f.rt.state.chooser.as_ref().unwrap().name.text, "old.txt");
                f.set({
                    let old = old.clone();
                    move |s| crate::actions::double_click_entry(s, old, Mods::default())
                });
                until(
                    &mut f,
                    |s| matches!(&s.dialog, Some(Dialog::ReplaceSave(paths)) if *paths == [old.clone()]),
                );
                assert!(rx.try_recv().is_err());
            },
        );
    }

    #[test]
    fn a_picker_keeps_its_preview_choice_apart_from_the_main_window() {
        crate::isolated_test::run(
            "keys::tests::a_picker_keeps_its_preview_choice_apart_from_the_main_window",
            || {
                let mut f = Fixture::new(&["a.txt"]);
                let main = f.rt.state.services.config().appearance.show_preview;
                let _rx = picker(&mut f, serde_json::json!({}));
                assert!(!f.rt.state.preview_open);
                f.set(crate::actions::toggle_preview);
                let _rx = picker(&mut f, serde_json::json!({}));
                assert!(f.rt.state.preview_open);
                assert_eq!(f.rt.state.services.config().appearance.show_preview, main);
            },
        );
    }

    #[test]
    fn return_in_trash_asks_before_it_puts_a_file_back() {
        crate::isolated_test::run(
            "keys::tests::return_in_trash_asks_before_it_puts_a_file_back",
            || {
                let mut f = Fixture::new(&["a.txt"]);
                let file = f.path("a.txt");
                let gone = file.clone();
                f.set(|s| s.pane_mut().select_only(gone));
                f.set(crate::actions::trash_selection);
                until(&mut f, |s| !s.services.working());
                f.set(|s| s.navigate(Location::Trash));
                until(&mut f, |s| s.pane().entries.len() == 1 && !s.pane().loading);
                f.set(|s| s.pane_mut().select_all());
                let asked = |s: &Ui| matches!(s.dialog, Some(Dialog::RestoreItem(_)));
                f.press(Key::Enter);
                until(&mut f, asked);
                f.press(Key::Escape);
                assert!(f.rt.state.dialog.is_none() && !file.exists());
                f.press(Key::Enter);
                until(&mut f, asked);
                f.focus_button("Restore");
                f.press(Key::Enter);
                until(&mut f, |s| s.dialog.is_none() && !s.services.working());
                assert!(file.exists());
                for part in ["files", "info"] {
                    std::fs::remove_dir(tally_core::trash::home_trash().join(part)).unwrap();
                }
            },
        );
    }

    #[test]
    fn numbers_pick_tabs_with_ctrl_and_views_with_alt() {
        use tally_core::config::ViewMode;
        crate::isolated_test::run(
            "keys::tests::numbers_pick_tabs_with_ctrl_and_views_with_alt",
            || {
                let mut f = Fixture::new(&["a.txt"]);
                for _ in 0..2 {
                    f.set(|s| {
                        let here = s.pane().location.clone();
                        s.add_tab(here);
                    });
                }
                let ctrl = Mods {
                    ctrl: true,
                    cmd: true,
                    ..Mods::default()
                };
                let alt = Mods {
                    alt: true,
                    ..Mods::default()
                };
                f.press_with(Key::Command('1'), ctrl);
                assert_eq!(f.rt.state.active_tab, 0);
                f.press_with(Key::Command('3'), ctrl);
                assert_eq!(f.rt.state.active_tab, 2);
                f.press_with(Key::Command('9'), ctrl);
                assert_eq!(f.rt.state.active_tab, 2);
                for (n, view) in [
                    ("1", ViewMode::Grid),
                    ("2", ViewMode::List),
                    ("3", ViewMode::Miller),
                ] {
                    f.press_with(Key::Text(n.into()), alt);
                    assert_eq!(f.rt.state.pane().view, view);
                    assert_eq!(f.rt.state.active_tab, 2);
                }
            },
        );
    }

    #[test]
    fn make_default_sets_tally_up_and_switch_back_restores_the_other_app() {
        crate::isolated_test::run(
            "keys::tests::make_default_sets_tally_up_and_switch_back_restores_the_other_app",
            || {
                const APPS: &str = "[Default Applications]\ninode/directory=other.desktop\n";
                let apps = tally_core::xdg::xdg_config_home().join("mimeapps.list");
                let entries = tally_core::xdg::data_home().join("applications");
                std::fs::create_dir_all(&entries).unwrap();
                std::fs::write(&apps, APPS).unwrap();
                std::fs::write(
                    entries.join("other.desktop"),
                    "[Desktop Entry]\nType=Application\nName=App\nExec=/bin/sh %U\n",
                )
                .unwrap();
                let mut f = Fixture::new(&["a.txt"]);
                f.rt.poll = Some(crate::runtime::poll);
                f.set(|s| crate::actions::show_settings(s, None));
                for (button, tally, opens) in [
                    ("Make Default", true, "dev.tally.Tally.desktop"),
                    ("Switch Back", false, "other.desktop"),
                ] {
                    let settled = |f: &mut Fixture, now: bool| {
                        crate::patience::wait_shown("the default file manager", || {
                            f.frame();
                            let settings = f.rt.state.settings.as_ref().unwrap();
                            !settings.choosing_default && settings.is_default == Some(now)
                        });
                    };
                    settled(&mut f, !tally);
                    let at =
                        f.rt.elements()
                            .into_iter()
                            .find(|e| e.role == "button" && e.label.as_deref() == Some(button))
                            .unwrap();
                    let [x, y, w, h] = at.rect;
                    f.rt.pointer_down(x + w / 2.0, y + h / 2.0);
                    f.rt.pointer_up(x + w / 2.0, y + h / 2.0);
                    settled(&mut f, tally);
                    assert_eq!(
                        tally_core::xdg::default_app("inode/directory").as_deref(),
                        Some(opens)
                    );
                }
                assert_eq!(std::fs::read_to_string(&apps).unwrap(), APPS);
                assert_eq!(std::fs::read_dir(&entries).unwrap().count(), 1);
            },
        );
    }

    #[test]
    fn settings_pages_open_from_their_row_and_the_path_leads_back() {
        use crate::settings::PLUGINS_TAB;
        use tally_core::plugins::Bundled;
        crate::isolated_test::run(
            "keys::tests::settings_pages_open_from_their_row_and_the_path_leads_back",
            || {
                let mut f = Fixture::new(&["a.txt"]);
                f.set(|s| crate::actions::show_settings(s, Some(PLUGINS_TAB)));
                let place = |f: &Fixture| {
                    let state = f.rt.state.settings.as_ref().unwrap();
                    (state.tab, state.page.clone())
                };
                let click = |f: &mut Fixture, role: &str, label: &str| {
                    f.frame();
                    let at =
                        f.rt.elements()
                            .into_iter()
                            .find(|e| e.role == role && e.label.as_deref() == Some(label))
                            .unwrap_or_else(|| panic!("no {role} {label}"));
                    let [x, y, w, h] = at.rect;
                    f.rt.pointer_down(x + w / 2.0, y + h / 2.0);
                    f.rt.pointer_up(x + w / 2.0, y + h / 2.0);
                    f.frame();
                };
                click(&mut f, "switch", "OneDrive");
                assert!(f.rt.state.services.bundled().is_on(Bundled::OneDrive));
                assert_eq!(place(&f), (PLUGINS_TAB, None));
                let page = Some(std::path::PathBuf::from(Bundled::LocalSend.id()));
                click(&mut f, "button", "Open LocalSend");
                assert_eq!(place(&f), (PLUGINS_TAB, page.clone()));
                f.press_with(
                    Key::Left,
                    Mods {
                        alt: true,
                        ..Mods::default()
                    },
                );
                assert_eq!(place(&f), (PLUGINS_TAB, None));
                click(&mut f, "button", "Open LocalSend");
                click(&mut f, "link", "Plugins");
                assert_eq!(place(&f), (PLUGINS_TAB, None));
                click(&mut f, "link", "Settings");
                assert_eq!(place(&f), (0, None));
            },
        );
    }

    #[test]
    fn a_device_in_the_sidebar_opens_its_files_and_goes_when_turned_off() {
        use tally_core::nearby::tailscale::{TailscalePeer, TailscaleState};
        use tally_core::plugins::bundled::{OFFLINE, PROTOCOL, USER};
        use tally_core::plugins::{Bundled, SettingValue};
        crate::isolated_test::run(
            "keys::tests::a_device_in_the_sidebar_opens_its_files_and_goes_when_turned_off",
            || {
                let mut f = Fixture::new(&["a.txt"]);
                let peer = |id: &str, online| TailscalePeer {
                    id: id.into(),
                    label: id.into(),
                    host: format!("{id}.tail.ts.net"),
                    ipv4: "100.64.0.9".into(),
                    ipv6: String::new(),
                    os: "linux".into(),
                    online,
                    is_mobile: false,
                    is_own_device: true,
                    can_taildrop: true,
                    no_file_sharing_reason: String::new(),
                };
                let peers = vec![peer("desk", true), peer("attic", false)];
                f.set(|s| {
                    s.sidebar_open = true;
                    s.nearby.tailscale_loaded = true;
                    s.nearby.tailscale = TailscaleState::Ready {
                        taildrop_enabled: true,
                        peers,
                    };
                    for (key, value) in [(PROTOCOL, "sftp"), (USER, "sam")] {
                        s.services.set_plugin_setting(
                            Bundled::Tailscale.id(),
                            key,
                            SettingValue::String(value.into()),
                        );
                    }
                });
                let rows = |f: &Fixture| {
                    f.rt.elements()
                        .into_iter()
                        .filter_map(|e| e.key)
                        .filter(|key| key.starts_with("tailnet-"))
                        .collect::<std::collections::HashSet<_>>()
                };
                assert!(rows(&f).contains("tailnet-desk"));
                assert!(!rows(&f).contains("tailnet-attic"));
                f.set(|s| {
                    s.services.set_plugin_setting(
                        Bundled::Tailscale.id(),
                        OFFLINE,
                        SettingValue::Bool(true),
                    );
                });
                assert!(rows(&f).contains("tailnet-attic"));
                let row =
                    f.rt.elements()
                        .into_iter()
                        .find(|e| e.key.as_deref() == Some("tailnet-desk"))
                        .unwrap();
                let [x, y, w, h] = row.rect;
                let file = f.path("a.txt");
                f.rt.drop_files(vec![file], Some((x + w / 2.0, y + h / 2.0)));
                f.frame();
                until(&mut f, |s| {
                    s.jobs.iter().any(|job| job.label == "Send to desk")
                });
                f.set(|s| {
                    let peer = s.nearby.tailnet_device("desk").cloned().unwrap();
                    crate::nearby::open_device(s, &peer);
                });
                assert!(matches!(
                    &f.rt.state.pane().location,
                    Location::Remote { uri, .. } if uri.starts_with("sftp://sam@")
                ));
                f.set(|s| {
                    s.services
                        .set_plugin_enabled(s.id, Bundled::Tailscale.id(), false);
                });
                assert!(rows(&f).is_empty());
            },
        );
    }
}

#[cfg(test)]
mod focus_pbt;

#[cfg(test)]
mod modal_tests;
