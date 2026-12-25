use std::collections::HashSet;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rune::{Env, Key, KeyEvent, Mods, Runtime};
use serde_json::{Value, json};
use tally_core::agent::{PaneDef, TabDef, WindowDef};
use tally_core::config::Config;
use tally_core::location::Location;
use tally_core::state::State;

use super::*;
use crate::state::{DropSite, SpringTarget, Ui};

const TAB_SETTLE: usize = 12;
const TAB_HOLDS: [usize; 4] = [1, 4, 24, 40];
const LARGE: usize = 3000;

fn ctrl() -> Mods {
    Mods {
        ctrl: true,
        ..Mods::default()
    }
}

fn reset_services() {
    let services = crate::services::Services::global();
    *services.config.write() = Arc::new(Config::default());
    *services.state.lock() = State::default();
}

fn open_at(path: &str) -> App {
    open_with(path, |_| {})
}

fn open_with(path: &str, configure: impl FnOnce(&mut Config)) -> App {
    reset_services();
    let services = crate::services::Services::global();
    let mut config = (**services.config.read()).clone();
    configure(&mut config);
    *services.config.write() = Arc::new(config);
    let home = home();
    let ui = Ui::new(Some(Location::from_input(path, Some(&home))), None);
    let size = SIZES[0];
    let mut rt = Runtime::new(ui, crate::view::view, size, Env::new(true, 1.0));
    rt.on_key = Some(crate::keys::on_key);
    rt.poll = Some(crate::runtime::poll);
    rt.update(|s, _| crate::runtime::setup(s, Arc::new(|| ())));
    let mut app = App { rt, size };
    app.frame(FRAMES[1]);
    pump_until(&mut app, "initial listing", |app| {
        let pane = app.rt.state.pane();
        !pane.loading && !pane.filling()
    });
    app
}

fn pump_until(app: &mut App, what: &str, mut ready: impl FnMut(&App) -> bool) {
    let started = Instant::now();
    let mut steps = 0usize;
    while !ready(app) {
        app.frame(if steps.is_multiple_of(4) {
            0.05
        } else {
            FRAMES[1]
        });
        steps += 1;
        if steps.is_multiple_of(16) {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "timed out waiting for {what}"
        );
    }
}

fn press(app: &mut App, key: Key, mods: Mods) {
    app.rt.key(KeyEvent { key, mods });
    app.frame(FRAMES[1]);
    app.frame(FRAMES[1]);
}

fn type_text(app: &mut App, text: &str) {
    for letter in text.chars() {
        press(app, Key::Text(letter.to_string()), Mods::default());
    }
}

fn probe_folder() {
    let folder = home().join("probe");
    std::fs::create_dir_all(&folder).unwrap();
    for name in ["alpha.txt", "beta.txt", "gamma.log", "notes.md"] {
        put(&folder.join(name), b"x");
    }
}

static SEAL: Mutex<()> = Mutex::new(());

fn sealed(name: &str) -> bool {
    let _guard = SEAL.lock().unwrap_or_else(|held| held.into_inner());
    seal(name)
}

fn enter_probe(name: &str) -> Option<App> {
    if !sealed(name) {
        return None;
    }
    let _ = TESTER.set(std::thread::current().id());
    std::panic::set_hook(Box::new(record_panic));
    watch_for_deadlock();
    furnish();
    probe_folder();
    Some(open_at("~/probe"))
}

fn selected_and_shown(
    app: &App,
    pane_index: usize,
) -> (HashSet<std::path::PathBuf>, HashSet<std::path::PathBuf>) {
    let pane = &app.rt.state.tab().panes[pane_index];
    let selected = pane.selection.iter().collect();
    let shown = pane
        .shown
        .order
        .iter()
        .map(|&i| pane.entries[i].path())
        .collect();
    (selected, shown)
}

const COMMAND_IDS: [&str; 22] = [
    "back",
    "forward",
    "up",
    "home",
    "refresh",
    "new-tab",
    "close-tab",
    "next-tab",
    "previous-tab",
    "split",
    "close-pane",
    "switch-pane",
    "select-all",
    "invert-selection",
    "clear-selection",
    "hidden",
    "grid",
    "list",
    "miller",
    "sidebar",
    "preview",
    "goto",
];
const SORT_KEYS: [&str; 11] = [
    "name",
    "type",
    "size",
    "modified",
    "accessed",
    "created",
    "owner",
    "group",
    "permissions",
    "location",
    "items",
];
const GROUPS: [&str; 3] = ["none", "type", "modified"];
const VIEWS: [&str; 3] = ["grid", "list", "miller"];

#[derive(Clone, Debug, Arbitrary)]
enum MoveAct {
    #[arbitrary(weight = 8)]
    Act(Act),
    #[arbitrary(weight = 5)]
    Key(u8, u8),
    #[arbitrary(weight = 4)]
    Command(u8),
    #[arbitrary(weight = 2)]
    Sort(u8),
    #[arbitrary(weight = 2)]
    Group(u8),
    #[arbitrary(weight = 2)]
    View(u8),
    #[arbitrary(weight = 2)]
    Destruct(u8, u8),
    #[arbitrary(weight = 2)]
    Sleep(u8),
    #[arbitrary(weight = 2)]
    Restore(u8, u8, i8),
    #[arbitrary(weight = 2)]
    Typing(u8),
    #[arbitrary(weight = 4)]
    Tabs(u8, [u8; 2], [u8; 2], u8),
}

fn modifiers(bits: u8) -> Mods {
    Mods {
        shift: bits & 1 != 0,
        ctrl: bits & 2 != 0,
        alt: bits & 4 != 0,
        cmd: bits & 8 != 0,
        ..Mods::default()
    }
}

fn moving_act(app: &mut App, act: &MoveAct) {
    match act {
        MoveAct::Act(act) => app.act(act),
        MoveAct::Key(key, bits) => {
            let key = pick(&keys(), *key).clone();
            let mods = modifiers(*bits);
            app.rt.key(KeyEvent { key, mods });
        }
        MoveAct::Command(command) => {
            let id = *pick(&COMMAND_IDS, *command);
            app.command(id, Value::Null);
        }
        MoveAct::Sort(key) => {
            let key = *pick(&SORT_KEYS, *key);
            app.command("sort", json!({ "key": key }));
        }
        MoveAct::Group(group) => {
            let group = *pick(&GROUPS, *group);
            app.command("group", json!({ "key": group }));
        }
        MoveAct::View(view) => {
            let view = *pick(&VIEWS, *view);
            app.command("set-view", json!({ "view": view }));
        }
        MoveAct::Destruct(how, name) => disturb(*how, *name),
        MoveAct::Sleep(how) => std::thread::sleep(Duration::from_millis(*pick(&WAITS, *how))),
        MoveAct::Restore(place, view, far) => app.restore(*place, *view, *far),
        MoveAct::Tabs(from, stops, holds, twist) => {
            drag_tab(app, *from, *stops, *holds, *twist);
        }
        MoveAct::Typing(which) => {
            let typing = *pick(
                &[
                    tally_core::config::TypingMode::Search,
                    tally_core::config::TypingMode::Filter,
                    tally_core::config::TypingMode::TypeAhead,
                ],
                *which,
            );
            app.rt
                .state
                .services
                .update_config_silent(move |config| config.general.typing = typing);
        }
    }
}

fn drag_tab(app: &mut App, from: u8, stops: [u8; 2], holds: [u8; 2], twist: u8) {
    if app.rt.state.chooser_mode {
        return;
    }
    while app.rt.state.tabs.len() < 3 {
        let location = app.rt.state.pane().location.clone();
        app.rt.update(move |s, _| s.add_tab(location));
        app.frame(FRAMES[1]);
    }
    if twist & 1 == 0 {
        app.rt.update(|s, _| s.merge_tab_into(1, 0, true));
    }
    for _ in 0..TAB_SETTLE {
        app.frame(FRAMES[1]);
    }
    let handles = app.targets_of(|key| key.starts_with("t-") || key.starts_with("chip-"));
    if handles.is_empty() {
        return;
    }
    let (width, height) = app.size;
    let mut places = handles.clone();
    places.extend([(width / 2.0, height / 2.0), (width * 0.9, height * 0.6)]);
    places.push((width + 80.0, height / 2.0));
    let (x, y) = *pick(&handles, from);
    app.rt.pointer_move(x, y);
    app.rt.pointer_down(x, y);
    app.frame(FRAMES[1]);
    for (at, (stop, hold)) in stops.into_iter().zip(holds).enumerate() {
        let (x, y) = *pick(&places, stop);
        app.rt.pointer_move(x, y);
        for _ in 0..*pick(&TAB_HOLDS, hold) {
            app.frame(FRAMES[1]);
        }
        if at == 0 {
            match twist % 8 {
                2 => press(app, Key::Escape, Mods::default()),
                3 => app.command("close-tab", Value::Null),
                4 => app.command("close-pane", Value::Null),
                5 => app.command("next-tab", Value::Null),
                _ => {}
            }
        }
    }
    let (x, y) = *pick(&places, stops[1]);
    app.rt.pointer_up(x, y);
    app.frame(FRAMES[1]);
    let drops = &app.rt.state.tab_drops;
    prop_assert!(
        drops.pane.is_none(),
        "a pulled folder stayed on the pointer"
    );
    prop_assert!(drops.split_side().is_none(), "a split preview stayed");
    prop_assert!(
        drops.drag.incoming_slot().is_none() && drops.drag.incoming_target().is_none(),
        "the tab bar still waits for a drop"
    );
}

fn check_moving(app: &App, act: &str) {
    app.check(act);
    let ui = &app.rt.state;
    let mut ids = HashSet::new();
    for (tab_index, tab) in ui.tabs.iter().enumerate() {
        prop_assert!(!tab.panes.is_empty(), "{act}: tab {tab_index} has no panes");
        prop_assert!(
            tab.panes.len() <= 2,
            "{act}: tab {tab_index} has {} panes",
            tab.panes.len()
        );
        prop_assert!(
            tab.active < tab.panes.len(),
            "{act}: tab {tab_index} active {} of {}",
            tab.active,
            tab.panes.len()
        );
        prop_assert!(
            tab.split_ratio.is_finite(),
            "{act}: tab {tab_index} split ratio is not finite"
        );
        prop_assert!(
            (crate::view::SPLIT_MIN..=crate::view::SPLIT_MAX).contains(&tab.split_ratio),
            "{act}: tab {tab_index} split ratio {} is outside its usable range",
            tab.split_ratio
        );
        for (pane_index, pane) in tab.panes.iter().enumerate() {
            prop_assert!(ids.insert(pane.id), "{act}: two panes share id {}", pane.id);
            let mut own_active = false;
            for column in &pane.miller {
                if column.id == pane.id {
                    prop_assert!(
                        !own_active,
                        "{act}: tab {tab_index} pane {pane_index} repeats its own column id"
                    );
                    own_active = true;
                } else {
                    prop_assert!(
                        ids.insert(column.id),
                        "{act}: tab {tab_index} pane {pane_index} column id {} collides",
                        column.id
                    );
                }
            }
            prop_assert!(
                !pane.history.is_empty(),
                "{act}: tab {tab_index} pane {pane_index} has no history"
            );
            prop_assert!(
                pane.history_index < pane.history.len(),
                "{act}: tab {tab_index} pane {pane_index} history index {} of {}",
                pane.history_index,
                pane.history.len()
            );
            prop_assert_eq!(
                &pane.history[pane.history_index],
                &pane.location,
                "{act}: tab {tab_index} pane {pane_index} history cursor differs from folder"
            );
            prop_assert!(
                pane.history.windows(2).all(|pair| pair[0] != pair[1]),
                "{act}: tab {tab_index} pane {pane_index} repeats a neighbour in history {:?}",
                pane.history
            );
            let mut order_seen = HashSet::new();
            for &index in &pane.shown.order {
                prop_assert!(
                    index < pane.entries.len(),
                    "{act}: tab {tab_index} pane {pane_index} order index {index} of {}",
                    pane.entries.len()
                );
                prop_assert!(
                    order_seen.insert(index),
                    "{act}: tab {tab_index} pane {pane_index} repeats order index {index}"
                );
            }
            let mut row_seen = HashSet::new();
            for row in &pane.shown.rows {
                match row {
                    crate::state::Row::Entry(index) => {
                        prop_assert!(
                            index < &pane.entries.len(),
                            "{act}: tab {tab_index} pane {pane_index} row index {index} of {}",
                            pane.entries.len()
                        );
                        prop_assert!(
                            row_seen.insert(*index),
                            "{act}: tab {tab_index} pane {pane_index} repeats row {index}"
                        );
                    }
                    crate::state::Row::Group(label) => {
                        prop_assert!(
                            !label.is_empty(),
                            "{act}: tab {tab_index} pane {pane_index} has an empty group title"
                        );
                    }
                }
            }
            prop_assert_eq!(
                &row_seen,
                &order_seen,
                "{act}: tab {tab_index} pane {pane_index} rows differ from order"
            );
            let visible: HashSet<std::path::PathBuf> = pane
                .shown
                .order
                .iter()
                .filter_map(|&index| pane.entries.get(index))
                .map(|entry| entry.path())
                .collect();
            for selected in pane.selection.iter() {
                prop_assert!(
                    pane.entries.find(&selected).is_some(),
                    "{act}: tab {tab_index} pane {pane_index} selects missing {:?}",
                    selected
                );
                prop_assert!(
                    visible.contains(&selected),
                    "{act}: tab {tab_index} pane {pane_index} selects hidden {:?}",
                    selected
                );
            }
            if let Some(cursor) = &pane.cursor {
                prop_assert!(
                    pane.entries.find(cursor).is_some(),
                    "{act}: tab {tab_index} pane {pane_index} cursor is missing {:?}",
                    cursor
                );
                prop_assert!(
                    visible.contains(cursor),
                    "{act}: tab {tab_index} pane {pane_index} cursor is hidden {:?}",
                    cursor
                );
            }
            if let Some(anchor) = &pane.anchor {
                prop_assert!(
                    visible.contains(anchor),
                    "{act}: tab {tab_index} pane {pane_index} anchor is hidden {:?}",
                    anchor
                );
            }
        }
    }
    prop_assert!(
        ui.active_tab < ui.tabs.len(),
        "{act}: active tab {} of {}",
        ui.active_tab,
        ui.tabs.len()
    );
    if let Some(inline) = &ui.inline_edit {
        prop_assert!(
            ui.find_pane(inline.pane).is_some(),
            "{act}: inline edit targets missing pane {}",
            inline.pane
        );
    }
    prop_assert!(
        (crate::view::SIDEBAR_MIN..=crate::view::SIDEBAR_MAX).contains(&ui.sidebar_width),
        "{act}: sidebar width {} is outside its usable range",
        ui.sidebar_width
    );
    prop_assert!(
        (crate::view::PREVIEW_MIN_WIDTH..=crate::view::PREVIEW_MAX_WIDTH)
            .contains(&ui.preview_width),
        "{act}: preview width {} is outside its usable range",
        ui.preview_width
    );
}

fn moving_session(cx: &mut PropCx<'_>, dark: bool, kind: u8, start: u8, acts: Vec<MoveAct>) {
    furnish();
    reset_services();
    let _ = std::mem::take(&mut *PANICS.lock().unwrap_or_else(|held| held.into_inner()));
    let request = chooser(kind);
    cx.collect(if request.is_some() {
        "chooser"
    } else {
        "window"
    });
    let mut app = App::new(dark, request, start);
    check_moving(&app, "start");
    for (at, act) in acts.iter().enumerate() {
        let what = format!("step {at} {act:?}");
        let (began, waited) = (Instant::now(), queued());
        *STEP.lock().unwrap() = Some((began, what.clone()));
        let done = catch_unwind(AssertUnwindSafe(|| {
            moving_act(&mut app, act);
            app.frame(*pick(&FRAMES, at));
            app.frame(FRAMES[1]);
        }));
        *STEP.lock().unwrap() = None;
        if let Err(cause) = done {
            resume_unwind(cause);
        }
        let took = began.elapsed().saturating_sub(queued() - waited);
        prop_assert!(took < SLOWEST_STEP, "too slow: {what} took {took:?}");
        check_moving(&app, &what);
        if app.rt.quitted() {
            break;
        }
    }
}

#[test]
fn arrow_down_from_no_cursor_selects_the_first_item() {
    let Some(mut app) =
        enter_probe("fuzz::moving::arrow_down_from_no_cursor_selects_the_first_item")
    else {
        return;
    };
    let first = app.rt.state.pane().first_path().unwrap();
    app.rt.state.pane_mut().clear_selection();
    press(&mut app, Key::Down, Mods::default());
    let pane = app.rt.state.pane();
    assert_eq!(pane.cursor.as_ref(), Some(&first));
    assert!(pane.selection.contains(&first));
}

#[test]
fn filtering_keeps_selection_and_cursor_on_shown_items() {
    let Some(mut app) =
        enter_probe("fuzz::moving::filtering_keeps_selection_and_cursor_on_shown_items")
    else {
        return;
    };
    press(&mut app, Key::Command('a'), ctrl());
    assert_eq!(app.rt.state.pane().selection.len(), 4);
    let services = crate::services::Services::global();
    let mut config = (**services.config.read()).clone();
    config.general.typing = tally_core::config::TypingMode::Filter;
    *services.config.write() = Arc::new(config);
    type_text(&mut app, "beta");
    let (selected, shown) = selected_and_shown(&app, 0);
    assert!(!shown.is_empty());
    assert!(
        selected.is_subset(&shown),
        "selected hidden items: {:?}",
        selected.difference(&shown).collect::<Vec<_>>()
    );
    if let Some(cursor) = &app.rt.state.pane().cursor {
        assert!(shown.contains(cursor), "cursor hidden: {cursor:?}");
    }
}

#[test]
fn filtering_a_large_folder_keeps_selection_on_shown_items() {
    let Some(mut app) =
        enter_probe("fuzz::moving::filtering_a_large_folder_keeps_selection_on_shown_items")
    else {
        return;
    };
    let folder = home().join("large");
    std::fs::create_dir_all(&folder).unwrap();
    for index in 0..LARGE {
        put(&folder.join(format!("{index:05}.txt")), b"");
    }
    let settled = |app: &App| {
        let pane = app.rt.state.pane();
        !pane.loading && !pane.filling() && pane.shown.follows(&pane.how())
    };
    app.rt.state.navigate(Location::local(folder));
    pump_until(&mut app, "large listing", settled);
    press(&mut app, Key::Command('a'), ctrl());
    assert_eq!(app.rt.state.pane().selection.len(), LARGE);
    app.rt.state.search_edit.replace_text("0001");
    crate::actions::set_search_scope(&mut app.rt.state, tally_core::config::TypingMode::Filter);
    pump_until(&mut app, "large filter", settled);
    let (selected, shown) = selected_and_shown(&app, 0);
    assert!(!shown.is_empty() && shown.len() < LARGE);
    assert_eq!(selected, shown);
}

#[test]
fn searching_keeps_selection_on_shown_results() {
    let Some(mut app) = enter_probe("fuzz::moving::searching_keeps_selection_on_shown_results")
    else {
        return;
    };
    press(&mut app, Key::Command('a'), ctrl());
    assert_eq!(app.rt.state.pane().selection.len(), 4);
    type_text(&mut app, "alp");
    pump_until(&mut app, "search to finish", |app| {
        app.rt
            .state
            .pane()
            .search
            .as_ref()
            .is_some_and(|search| search.done)
    });
    let (selected, shown) = selected_and_shown(&app, 0);
    assert!(!shown.is_empty());
    assert!(
        selected.is_subset(&shown),
        "selected items outside results: {:?}",
        selected.difference(&shown).collect::<Vec<_>>()
    );
}

#[test]
fn selecting_a_missing_path_through_the_api_changes_nothing() {
    let Some(mut app) =
        enter_probe("fuzz::moving::selecting_a_missing_path_through_the_api_changes_nothing")
    else {
        return;
    };
    let missing = home().join("probe/missing.txt");
    app.command("select", json!({ "paths": [missing.to_string_lossy()] }));
    app.frame(FRAMES[1]);
    app.frame(FRAMES[1]);
    let pane = app.rt.state.pane();
    assert!(
        pane.selection
            .iter()
            .all(|path| pane.entries.find(&path).is_some())
    );
    assert!(
        pane.cursor
            .as_ref()
            .is_none_or(|cursor| pane.entries.find(cursor).is_some())
    );
}

#[test]
fn parent_column_picks_up_a_new_file_from_disk() {
    let Some(app) = enter_probe("fuzz::moving::parent_column_picks_up_a_new_file_from_disk") else {
        return;
    };
    let root = home().join("miller");
    std::fs::create_dir_all(root.join("a/b")).unwrap();
    put(&root.join("a/readme.txt"), b"x");
    put(&root.join("a/b/leaf.txt"), b"x");
    drop(app);
    let mut app = open_at("~/miller/a/b");
    app.command("set-view", json!({ "view": "miller" }));
    pump_until(&mut app, "miller columns", |app| {
        let pane = app.rt.state.pane();
        pane.view == tally_core::config::ViewMode::Miller
            && !pane.loading
            && pane.miller.len() >= 2
            && pane.miller.iter().all(|column| !column.loading)
    });
    put(&root.join("a/new.txt"), b"new");
    pump_until(&mut app, "new file in parent column", |app| {
        app.rt
            .state
            .pane()
            .miller
            .iter()
            .any(|column| column.entries.iter().any(|entry| &*entry.name == "new.txt"))
    });
}

#[test]
fn right_arrow_while_searching_in_miller_stays_in_the_folder() {
    let Some(app) =
        enter_probe("fuzz::moving::right_arrow_while_searching_in_miller_stays_in_the_folder")
    else {
        return;
    };
    let root = home().join("probe");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    put(&root.join("sub/inside.txt"), b"x");
    drop(app);
    let mut app = open_at("~/probe");
    app.command("set-view", json!({ "view": "miller" }));
    pump_until(&mut app, "miller child column", |app| {
        let pane = app.rt.state.pane();
        pane.view == tally_core::config::ViewMode::Miller
            && pane.miller.len() >= 2
            && pane.miller.iter().all(|column| !column.loading)
    });
    let before = app.rt.state.pane().location.clone();
    press(&mut app, Key::Command('f'), ctrl());
    app.frame(FRAMES[1]);
    press(&mut app, Key::Right, Mods::default());
    app.frame(FRAMES[1]);
    assert_eq!(app.rt.state.pane().location, before);
}

#[test]
fn restoring_an_extreme_split_keeps_it_usable() {
    let Some(mut app) = enter_probe("fuzz::moving::restoring_an_extreme_split_keeps_it_usable")
    else {
        return;
    };
    let window = app.rt.state.id;
    let pane = || PaneDef {
        location: "~/probe".into(),
        ..PaneDef::default()
    };
    let def = WindowDef {
        tabs: vec![TabDef {
            panes: vec![pane(), pane()],
            active_pane: 0,
            split: Some(1e30),
        }],
        sidebar_width: Some(-5.0),
        preview_width: Some(1e30),
        ..WindowDef::default()
    };
    app.rt
        .state
        .services
        .push_command(crate::services::AppCommand::SetWindow {
            window,
            def,
            reply: None,
        });
    pump_until(&mut app, "restored split", |app| {
        app.rt.state.tabs.len() == 1
            && app.rt.state.tab().panes.len() == 2
            && app.rt.state.tab().panes.iter().all(|pane| !pane.loading)
    });
    let ratio = app.rt.state.tab().split_ratio;
    assert!(
        (crate::view::SPLIT_MIN..=crate::view::SPLIT_MAX).contains(&ratio),
        "split ratio {ratio}"
    );
    assert!(
        (crate::view::SIDEBAR_MIN..=crate::view::SIDEBAR_MAX).contains(&app.rt.state.sidebar_width)
    );
    assert!(
        (crate::view::PREVIEW_MIN_WIDTH..=crate::view::PREVIEW_MAX_WIDTH)
            .contains(&app.rt.state.preview_width)
    );
    for element in app.rt.elements() {
        if element.role == "option" {
            assert!(element.rect[2] > 0.0 && element.rect[3] > 0.0);
        }
    }
}

#[test]
fn grid_down_moves_by_the_drawn_columns_in_a_narrow_window() {
    let Some(app) =
        enter_probe("fuzz::moving::grid_down_moves_by_the_drawn_columns_in_a_narrow_window")
    else {
        return;
    };
    let root = home().join("probe");
    for index in 0..12 {
        put(&root.join(format!("grid-{index:02}.txt")), b"x");
    }
    drop(app);
    let mut app = open_at("~/probe");
    app.command("set-view", json!({ "view": "grid" }));
    app.act(&Act::Resize(1, false));
    pump_until(&mut app, "narrow grid", |app| {
        let pane = app.rt.state.pane();
        pane.view == tally_core::config::ViewMode::Grid
            && !pane.loading
            && !pane.filling()
            && app
                .rt
                .elements()
                .iter()
                .filter(|e| e.role == "option")
                .count()
                > 4
    });
    app.frame(FRAMES[1]);
    let options: Vec<_> = app
        .rt
        .elements()
        .into_iter()
        .filter(|e| e.role == "option")
        .collect();
    let top = options
        .iter()
        .map(|e| e.rect[1])
        .fold(f32::INFINITY, f32::min);
    let columns = options
        .iter()
        .filter(|e| (e.rect[1] - top).abs() < 0.5)
        .count();
    assert!(columns > 1, "one column: {columns}");
    let order: Vec<_> = app.rt.state.pane().shown.order.clone();
    assert!(order.len() > columns);
    let expected = app.rt.state.pane().entries[order[columns]].path();
    press(&mut app, Key::Down, Mods::default());
    assert_eq!(app.rt.state.pane().cursor.as_ref(), Some(&expected));
}

#[test]
fn accept_then_click_in_a_save_chooser_does_not_panic() {
    if !sealed("fuzz::moving::accept_then_click_in_a_save_chooser_does_not_panic") {
        return;
    }
    let _ = TESTER.set(std::thread::current().id());
    std::panic::set_hook(Box::new(record_panic));
    watch_for_deadlock();
    furnish();
    reset_services();
    let request = chooser(40).unwrap();
    let mut app = App::new(false, Some(request), 0);
    app.rt.key(KeyEvent {
        key: Key::Enter,
        mods: Mods::default(),
    });
    app.frame(FRAMES[1]);
    app.frame(FRAMES[1]);
    app.act(&Act::Click(0));
    app.frame(FRAMES[1]);
    app.frame(FRAMES[1]);
    check_moving(&app, "after chooser accept and click");
}

#[test]
fn watch_keeps_the_listing_and_selection_matching_the_disk() {
    let Some(mut app) =
        enter_probe("fuzz::moving::watch_keeps_the_listing_and_selection_matching_the_disk")
    else {
        return;
    };
    pump_until(&mut app, "folder watcher", |app| {
        app.rt.state.changes.is_some()
    });
    let root = home().join("probe");
    put(&root.join("added.txt"), b"x");
    pump_until(&mut app, "added file", |app| {
        let pane = app.rt.state.pane();
        !pane.loading && !pane.filling() && pane.entries.find(&root.join("added.txt")).is_some()
    });
    app.rt.state.pane_mut().select_only(root.join("added.txt"));
    std::fs::remove_file(root.join("added.txt")).unwrap();
    pump_until(&mut app, "removed file", |app| {
        let pane = app.rt.state.pane();
        !pane.loading && !pane.filling() && pane.entries.find(&root.join("added.txt")).is_none()
    });
    assert!(
        app.rt
            .state
            .pane()
            .selection
            .iter()
            .all(|path| { path != root.join("added.txt") })
    );
    check_moving(&app, "after external removal");
    std::fs::rename(root.join("beta.txt"), root.join("delta.txt")).unwrap();
    pump_until(&mut app, "renamed file", |app| {
        let pane = app.rt.state.pane();
        !pane.loading
            && !pane.filling()
            && pane.entries.find(&root.join("delta.txt")).is_some()
            && pane.entries.find(&root.join("beta.txt")).is_none()
    });
    check_moving(&app, "after external rename");
}

fn click_label(app: &mut App, label: &str, sidebar: bool) -> bool {
    let target = app
        .rt
        .elements()
        .into_iter()
        .find(|e| {
            e.label.as_deref() == Some(label)
                && (!sidebar || e.rect[0] + e.rect[2] < SIDEBAR_EDGE)
                && !e.inert
        })
        .map(|e| e.path);
    if let Some(path) = target {
        app.rt.click(&path);
        app.frame(FRAMES[1]);
        app.frame(FRAMES[1]);
        true
    } else {
        false
    }
}

#[test]
fn sidebar_places_and_bookmarks_navigate_and_select_the_file() {
    if !sealed("fuzz::moving::sidebar_places_and_bookmarks_navigate_and_select_the_file") {
        return;
    }
    let _ = TESTER.set(std::thread::current().id());
    std::panic::set_hook(Box::new(record_panic));
    watch_for_deadlock();
    furnish();
    let mut app = open_at("~");
    pump_until(&mut app, "sidebar places", |app| {
        !app.rt.state.bookmarks.is_empty() && !app.rt.state.places.is_empty()
    });
    app.frame(FRAMES[1]);
    for (label, expected) in [("Recent", Location::Recent), ("Trash", Location::Trash)] {
        assert!(
            click_label(&mut app, label, true),
            "missing sidebar row {label}"
        );
        pump_until(&mut app, label, |app| {
            let pane = app.rt.state.pane();
            pane.location == expected && !pane.loading
        });
        assert_eq!(app.rt.state.pane().location, expected);
    }
    assert!(click_label(&mut app, "Home", true), "missing Home row");
    pump_until(&mut app, "home", |app| {
        let pane = app.rt.state.pane();
        pane.location == Location::home() && !pane.loading
    });
    let gone = Location::local("/gone");
    assert!(click_label(&mut app, "Gone", true), "missing Gone bookmark");
    pump_until(&mut app, "gone bookmark", |app| {
        let pane = app.rt.state.pane();
        pane.location == gone && !pane.loading
    });
    press(
        &mut app,
        Key::Left,
        Mods {
            alt: true,
            ..Mods::default()
        },
    );
    pump_until(&mut app, "back home", |app| {
        let pane = app.rt.state.pane();
        pane.location == Location::home() && !pane.loading
    });
    let photo = home().join("good/photo.png");
    let good = Location::local(home().join("good"));
    assert!(
        click_label(&mut app, "photo.png", true),
        "missing photo bookmark"
    );
    pump_until(&mut app, "bookmark file", |app| {
        let pane = app.rt.state.pane();
        pane.location == good
            && !pane.loading
            && !pane.filling()
            && pane.cursor.as_ref() == Some(&photo)
    });
    assert_eq!(app.rt.state.pane().cursor.as_ref(), Some(&photo));
    assert!(app.rt.state.pane().selection.contains(&photo));
}

#[test]
fn a_pending_spring_on_another_tab_does_not_move_the_active_pane() {
    let Some(mut app) =
        enter_probe("fuzz::moving::a_pending_spring_on_another_tab_does_not_move_the_active_pane")
    else {
        return;
    };
    let sub = home().join("probe/sub");
    std::fs::create_dir_all(&sub).unwrap();
    put(&sub.join("inside.txt"), b"x");
    let old_pane = app.rt.state.pane().id;
    press(&mut app, Key::Command('t'), ctrl());
    pump_until(&mut app, "new tab", |app| {
        app.rt.state.tabs.len() == 2 && app.rt.state.active_tab == 1 && !app.rt.state.pane().loading
    });
    let before = app.rt.state.pane().location.clone();
    app.rt.state.spring = Some((
        SpringTarget::Folder(sub.clone(), DropSite::Pane(old_pane)),
        std::time::Instant::now()
            - crate::actions::SPRING_DELAY
            - std::time::Duration::from_millis(10),
    ));
    app.frame(FRAMES[1]);
    app.frame(FRAMES[1]);
    assert_eq!(app.rt.state.pane().location, before);
}

#[test]
fn split_panes_keep_their_own_folder_selection_and_settings() {
    let Some(mut app) =
        enter_probe("fuzz::moving::split_panes_keep_their_own_folder_selection_and_settings")
    else {
        return;
    };
    press(&mut app, Key::Down, Mods::default());
    press(&mut app, Key::Down, Mods::default());
    let source_id = app.rt.state.pane().id;
    let source_location = app.rt.state.pane().location.clone();
    let source_selection = app.rt.state.pane().selection.clone();
    let source_cursor = app.rt.state.pane().cursor.clone();
    assert_eq!(
        source_cursor.as_ref().and_then(|path| path.file_name()),
        Some(std::ffi::OsStr::new("gamma.log"))
    );
    press(&mut app, Key::Function(3), Mods::default());
    pump_until(&mut app, "split panes", |app| {
        let tab = app.rt.state.tab();
        tab.panes.len() == 2 && tab.active == 1 && tab.panes.iter().all(|pane| !pane.loading)
    });
    let tab = app.rt.state.tab();
    assert_eq!(tab.panes[0].id, source_id);
    assert_eq!(tab.panes[0].location, source_location);
    assert_eq!(tab.panes[0].selection, source_selection);
    assert_eq!(tab.panes[0].cursor, source_cursor);
    assert_ne!(tab.panes[1].selection, source_selection);
    assert_eq!(
        tab.panes[1]
            .cursor
            .as_ref()
            .and_then(|path| path.file_name()),
        Some(std::ffi::OsStr::new("alpha.txt"))
    );
    assert_eq!(tab.panes[1].location, source_location);
    press(
        &mut app,
        Key::Home,
        Mods {
            alt: true,
            ..Mods::default()
        },
    );
    pump_until(&mut app, "active pane home", |app| {
        let tab = app.rt.state.tab();
        tab.panes[1].location == Location::home() && !tab.panes[1].loading
    });
    {
        let tab = app.rt.state.tab();
        assert_eq!(tab.panes[0].location, source_location);
        assert_eq!(tab.panes[0].selection, source_selection);
        assert_eq!(tab.panes[0].cursor, source_cursor);
    }
    press(&mut app, Key::Command('h'), ctrl());
    pump_until(&mut app, "hidden active pane", |app| {
        let pane = &app.rt.state.tab().panes[1];
        pane.show_hidden && !pane.loading
    });
    assert!(!app.rt.state.tab().panes[0].show_hidden);
    press(&mut app, Key::Function(6), Mods::default());
    assert_eq!(app.rt.state.tab().active, 0);
    press(&mut app, Key::Function(6), Mods::default());
    assert_eq!(app.rt.state.tab().active, 1);
    press(
        &mut app,
        Key::Command('w'),
        Mods {
            ctrl: true,
            alt: true,
            ..Mods::default()
        },
    );
    app.frame(FRAMES[1]);
    app.frame(FRAMES[1]);
    let tab = app.rt.state.tab();
    assert_eq!(tab.panes.len(), 1);
    assert_eq!(tab.active, 0);
    assert_eq!(tab.panes[0].id, source_id);
    assert_eq!(tab.panes[0].location, source_location);
    assert_eq!(tab.panes[0].selection, source_selection);
    assert_eq!(tab.panes[0].cursor, source_cursor);
    assert!(!tab.panes[0].show_hidden);
    check_moving(&app, "after closing split pane");
}

#[test]
fn marquee_drag_selects_the_rows_it_covers() {
    let Some(mut app) = enter_probe("fuzz::moving::marquee_drag_selects_the_rows_it_covers") else {
        return;
    };
    let rect = |app: &App, label: &str| {
        app.rt
            .elements()
            .into_iter()
            .find(|e| e.role == "option" && e.label.as_deref() == Some(label))
            .map(|e| e.rect)
            .unwrap_or_else(|| panic!("missing row {label}"))
    };
    let beta = rect(&app, "beta.txt");
    let notes = rect(&app, "notes.md");
    let x = beta[0] + beta[2] / 2.0;
    let y_from = notes[1] + notes[3] + 40.0;
    let y_to = beta[1] + beta[3] / 2.0;
    app.rt.pointer_move(x, y_from);
    app.rt.pointer_down(x, y_from);
    for part in [0.2, 0.5, 0.8, 1.0] {
        app.rt.pointer_move(x, y_from + (y_to - y_from) * part);
        app.frame(FRAMES[1]);
    }
    app.rt.pointer_up(x, y_to);
    app.frame(FRAMES[1]);
    app.frame(FRAMES[1]);
    let pane = app.rt.state.pane();
    let names: HashSet<String> = pane
        .selection
        .iter()
        .filter_map(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .collect();
    assert_eq!(
        names,
        HashSet::from([
            "beta.txt".to_string(),
            "gamma.log".to_string(),
            "notes.md".to_string()
        ])
    );
    assert_eq!(
        pane.cursor.as_ref().and_then(|p| p.file_name()),
        Some(std::ffi::OsStr::new("beta.txt"))
    );
    assert_eq!(
        pane.anchor.as_ref().and_then(|p| p.file_name()),
        Some(std::ffi::OsStr::new("notes.md"))
    );
    check_moving(&app, "after marquee");
}

#[test]
fn a_window_definition_with_three_panes_keeps_only_two() {
    let Some(mut app) =
        enter_probe("fuzz::moving::a_window_definition_with_three_panes_keeps_only_two")
    else {
        return;
    };
    let window = app.rt.state.id;
    let pane = || PaneDef {
        location: "~/probe".into(),
        ..PaneDef::default()
    };
    let def = WindowDef {
        tabs: vec![TabDef {
            panes: vec![pane(), pane(), pane()],
            active_pane: 2,
            split: Some(0.5),
        }],
        ..WindowDef::default()
    };
    app.rt
        .state
        .services
        .push_command(crate::services::AppCommand::SetWindow {
            window,
            def,
            reply: None,
        });
    pump_until(&mut app, "restored panes", |app| {
        app.rt.state.tabs.len() == 1 && app.rt.state.tab().panes.iter().all(|pane| !pane.loading)
    });
    let tab = app.rt.state.tab();
    assert!(tab.panes.len() <= 2, "{} panes", tab.panes.len());
    assert!(tab.active < tab.panes.len());
    check_moving(&app, "after three-pane definition");
}

#[test]
fn sidebar_folder_tree_picks_up_a_new_folder_from_disk() {
    if !sealed("fuzz::moving::sidebar_folder_tree_picks_up_a_new_folder_from_disk") {
        return;
    }
    let _ = TESTER.set(std::thread::current().id());
    std::panic::set_hook(Box::new(record_panic));
    watch_for_deadlock();
    furnish();
    let tree = home().join("tree");
    std::fs::create_dir_all(tree.join("first")).unwrap();
    let mut app = open_with("~/tree/first", |config| {
        config.appearance.sidebar_tree = true;
    });
    let first = crate::actions::tree_id(&tree.join("first")).unwrap();
    pump_until(&mut app, "folder tree", |app| {
        app.rt.state.folder_tree_ready
            && app.rt.state.folder_tree.contains(&first)
            && app
                .rt
                .state
                .folder_tree
                .get(&first)
                .is_some_and(|node| node.dir)
    });
    let added = tree.join("second");
    std::fs::create_dir_all(&added).unwrap();
    let added_id = crate::actions::tree_id(&added).unwrap();
    pump_until(&mut app, "new folder in tree", |app| {
        app.rt.state.folder_tree.contains(&added_id)
    });
    app.frame(FRAMES[1]);
    let target = app
        .rt
        .elements()
        .into_iter()
        .find(|element| {
            element.label.as_deref() == Some("second")
                && element.rect[0] + element.rect[2] < SIDEBAR_EDGE
        })
        .map(|element| element.path);
    let target = target.expect("new folder row in the sidebar tree");
    app.rt.click(&target);
    pump_until(&mut app, "tree navigation", |app| {
        let pane = app.rt.state.pane();
        pane.location == Location::local(added.clone()) && !pane.loading
    });
    assert!(app.rt.state.folder_tree.is_selected(&added_id));
    assert!(!app.rt.state.folder_tree.is_branch(&added_id));
    let row = app
        .rt
        .elements()
        .into_iter()
        .find(|element| element.path == target)
        .expect("the folder row is still shown")
        .rect;
    app.rt
        .secondary_down(row[0] + row[2] / 2.0, row[1] + row[3] / 2.0);
    app.rt
        .secondary_up(row[0] + row[2] / 2.0, row[1] + row[3] / 2.0);
    app.frame(FRAMES[1]);
    let menu = app.rt.state.context_menu.as_ref();
    assert_eq!(
        menu.and_then(|menu| menu.place.clone()),
        Some(Location::local(added.clone()))
    );
    app.rt.update(|s, _| {
        s.context_menu = None;
        s.navigate(Location::local(tree.clone()));
    });
    let shown = crate::actions::tree_id(&tree).unwrap();
    pump_until(&mut app, "tree follows the folder on screen", |app| {
        app.rt.state.folder_tree.is_selected(&shown)
    });
    let carried = home().join("carried.txt");
    std::fs::write(&carried, "x").unwrap();
    let at = (row[0] + row[2] / 2.0, row[1] + row[3] / 2.0);
    app.rt.drop_files(vec![carried], Some(at));
    pump_until(&mut app, "file dropped on a tree row", |_| {
        added.join("carried.txt").exists()
    });
}

#[test]
fn sidebar_folder_tree_opens_folders_at_any_depth() {
    if !sealed("fuzz::moving::sidebar_folder_tree_opens_folders_at_any_depth") {
        return;
    }
    let _ = TESTER.set(std::thread::current().id());
    std::panic::set_hook(Box::new(record_panic));
    watch_for_deadlock();
    furnish();
    let names = ["chain", "links", "only", "deeper", "deepest"];
    let paths: Vec<_> = names
        .iter()
        .scan(home().to_path_buf(), |path, name| {
            path.push(name);
            Some(path.clone())
        })
        .collect();
    std::fs::create_dir_all(paths.last().unwrap()).unwrap();
    let mut app = open_with("~", |config| config.appearance.sidebar_tree = true);
    pump_until(&mut app, "folder tree", |app| {
        app.rt.state.folder_tree_ready
    });
    for (name, path) in names.iter().zip(&paths) {
        let id = crate::actions::tree_id(path).unwrap();
        pump_until(&mut app, "the next folder down", |app| {
            app.rt.state.folder_tree.contains(&id)
        });
        app.frame(FRAMES[1]);
        let row = app
            .rt
            .elements()
            .into_iter()
            .find(|element| {
                element.label.as_deref() == Some(name)
                    && element.rect[0] + element.rect[2] < SIDEBAR_EDGE
            })
            .unwrap_or_else(|| panic!("{name} has no row"));
        assert_eq!(
            app.rt.state.folder_tree.is_branch(&id),
            path != paths.last().unwrap()
        );
        app.rt.click(&row.path);
        app.frame(FRAMES[1]);
    }
}

#[test]
fn a_folder_sorted_by_size_opens_at_its_top() {
    if !sealed("fuzz::moving::a_folder_sorted_by_size_opens_at_its_top") {
        return;
    }
    let _ = TESTER.set(std::thread::current().id());
    std::panic::set_hook(Box::new(record_panic));
    watch_for_deadlock();
    furnish();
    let sized = home().join("sized");
    let folders = 80;
    for n in 0..folders {
        std::fs::create_dir_all(sized.join(format!("d{n:03}"))).unwrap();
    }
    let mut app = open_with("~", |config| {
        config.views.view_mode = tally_core::config::ViewMode::List;
        config.views.sort_by = tally_core::entry::SortKey::Size;
        config.views.sort_descending = true;
        config.views.calculate_folder_sizes = false;
        config.appearance.reduce_animations = true;
    });
    app.rt
        .update(|s, _| s.navigate(Location::local(sized.clone())));
    pump_until(&mut app, "the sized folder", |app| {
        let pane = app.rt.state.pane();
        pane.entries.len() == folders && !pane.loading && !pane.filling()
    });
    for n in 0..folders {
        let s = &app.rt.state;
        s.services.push(
            s.id,
            crate::services::Event::FolderSize {
                path: sized.join(format!("d{n:03}")),
                found: tally_core::entry::Measured::whole(9, 9),
            },
        );
        app.frame(FRAMES[1]);
    }
    let scroll = format!("{}-scroll", app.rt.state.pane().scroll_key_for());
    assert_eq!(app.rt.scroll_offset_f64(&scroll), Some((0.0, 0.0)));
}

#[test]
fn restoring_a_window_drops_stale_inline_edits() {
    let Some(mut app) = enter_probe("fuzz::moving::restoring_a_window_drops_stale_inline_edits")
    else {
        return;
    };
    press(&mut app, Key::Function(2), Mods::default());
    assert!(app.rt.state.inline_edit.is_some());
    let window = app.rt.state.id;
    let old_pane = app.rt.state.pane().id;
    let def = WindowDef {
        tabs: vec![TabDef {
            panes: vec![PaneDef {
                location: "~/probe".into(),
                ..PaneDef::default()
            }],
            active_pane: 0,
            split: None,
        }],
        ..WindowDef::default()
    };
    app.rt
        .state
        .services
        .push_command(crate::services::AppCommand::SetWindow {
            window,
            def,
            reply: None,
        });
    pump_until(&mut app, "restored window", |app| {
        app.rt.state.tabs.len() == 1
            && app.rt.state.tab().panes.len() == 1
            && app.rt.state.pane().id != old_pane
            && !app.rt.state.pane().loading
    });
    assert!(app.rt.state.inline_edit.is_none());
}

#[test]
fn filter_field_follows_the_active_split_pane() {
    if !sealed("fuzz::moving::filter_field_follows_the_active_split_pane") {
        return;
    }
    let _ = TESTER.set(std::thread::current().id());
    std::panic::set_hook(Box::new(record_panic));
    watch_for_deadlock();
    furnish();
    probe_folder();
    let mut app = open_with("~/probe", |config| {
        config.general.typing = tally_core::config::TypingMode::Filter;
    });
    press(&mut app, Key::Function(3), Mods::default());
    pump_until(&mut app, "split", |app| {
        let tab = app.rt.state.tab();
        tab.panes.len() == 2 && tab.panes.iter().all(|pane| !pane.loading)
    });
    press(&mut app, Key::Function(6), Mods::default());
    type_text(&mut app, "beta");
    assert_eq!(app.rt.state.pane().filter.as_deref(), Some("beta"));
    assert_eq!(app.rt.state.search_edit.text, "beta");
    let middle = app.rt.state.tab_drops.panes;
    let middle_x = middle[0] + middle[2] / 2.0;
    let right_row = app
        .rt
        .elements()
        .into_iter()
        .find(|element| {
            element.role == "option"
                && element.label.as_deref() == Some("alpha.txt")
                && element.rect[0] > middle_x
        })
        .map(|element| element.path)
        .expect("row in the right pane");
    app.rt.click(&right_row);
    app.frame(FRAMES[1]);
    app.frame(FRAMES[1]);
    assert_eq!(app.rt.state.tab().active, 1);
    assert!(app.rt.state.pane().filter.is_none());
    assert_eq!(app.rt.state.search_edit.text, "");
    type_text(&mut app, "alpha");
    assert_eq!(app.rt.state.pane().filter.as_deref(), Some("alpha"));
    assert_eq!(app.rt.state.search_edit.text, "alpha");
    let left_row = app
        .rt
        .elements()
        .into_iter()
        .find(|element| {
            element.role == "option"
                && element.label.as_deref() == Some("beta.txt")
                && element.rect[0] < middle_x
        })
        .map(|element| element.path)
        .expect("row in the left pane");
    app.rt.click(&left_row);
    app.frame(FRAMES[1]);
    app.frame(FRAMES[1]);
    assert_eq!(app.rt.state.tab().active, 0);
    assert_eq!(app.rt.state.pane().filter.as_deref(), Some("beta"));
    assert_eq!(app.rt.state.search_edit.text, "beta");
}

#[test]
fn moving_around_the_window_keeps_state_consistent() {
    if !sealed("fuzz::moving::moving_around_the_window_keeps_state_consistent") {
        return;
    }
    let _ = TESTER.set(std::thread::current().id());
    std::panic::set_hook(Box::new(record_panic));
    watch_for_deadlock();
    property(
        (
            gens::bool(),
            u8::arbitrary(),
            u8::arbitrary(),
            gens::vec(MoveAct::arbitrary(), 1..=24),
        ),
        |cx, (dark, kind, start, acts)| moving_session(cx, dark, kind, start, acts),
    )
    .id("moving-window-consistent")
    .runs(12)
    .failure_dir("none")
    .check();
}
