use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use rune::{Env, Key, KeyEvent, Mods, Runtime};
use tally_core::config::ViewMode;
use tally_core::location::Location;
use tear_pbt::prelude::*;

use crate::state::{FocusArea, Ui, pane_focus_key};

const SIZE: (f32, f32) = (1280.0, 800.0);
const STEP: f64 = 0.05;
const FILES_PER_PANE: usize = 12;
const TALL_FOLDER: usize = 200;
const RUNS: usize = 48;
const MAX_STEPS: usize = 10;
const VIEWS: [ViewMode; 3] = [ViewMode::List, ViewMode::Grid, ViewMode::Miller];

#[derive(Clone, Debug, PartialEq, Eq)]
struct PaneSnap {
    id: u64,
    cursor: Option<PathBuf>,
    anchor: Option<PathBuf>,
    selection: BTreeSet<PathBuf>,
}

struct FocusHarness {
    rt: Runtime<Ui>,
    _dir: tempfile::TempDir,
}

impl FocusHarness {
    fn new(dark: bool, view: ViewMode) -> Self {
        Self::with_files(dark, view, FILES_PER_PANE)
    }

    fn with_files(dark: bool, view: ViewMode, files: usize) -> Self {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        assert_eq!(home, std::env::temp_dir().join("home"));
        assert_eq!(tally_core::trash::home_trash(), home.join("trash"));

        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("left");
        let right = dir.path().join("right");
        let second = dir.path().join("second");
        for (folder, prefix) in [(&left, "a"), (&right, "b"), (&second, "c")] {
            std::fs::create_dir_all(folder).unwrap();
            for i in 0..files {
                std::fs::write(folder.join(format!("{prefix}{i:03}.txt")), "x").unwrap();
            }
        }

        let mut ui = Ui::new(Some(Location::local(left)), None);
        ui.window_size = [SIZE.0, SIZE.1];
        ui.last_frame_size = [SIZE.0, SIZE.1];
        ui.toggle_split();
        ui.navigate(Location::local(right));
        ui.add_tab(Location::local(second));
        ui.active_tab = 0;
        ui.tabs[0].active = 0;
        ui.update_window_info();

        let config = ui.services.config();
        for tab in &mut ui.tabs {
            for pane in &mut tab.panes {
                pane.view = view;
                pane.generation += 1;
                let listing = tally_core::listing::list(&pane.location, Default::default());
                pane.apply_listing(listing, Default::default(), &config);
                let first = pane.visible_entries().next().map(|e| e.path());
                if let Some(first) = first {
                    pane.select_only(first);
                }
            }
        }
        let _ = ui.services.drain(ui.id);

        let initial = pane_focus_key(ui.tabs[0].panes[0].id);
        let mut rt = Runtime::new(ui, crate::view::view, SIZE, Env::new(dark, 1.0));
        rt.on_key = Some(super::on_key);
        rt.poll = Some(|s: &mut Ui, _, tx: &mut rune::Tx| super::settle_focus(s, tx));

        let mut harness = Self { rt, _dir: dir };
        harness.frame();
        harness.rt.update(move |s, tx| {
            s.focus = FocusArea::View;
            tx.focus(initial, true);
        });
        harness.frame();
        harness
    }

    fn frame(&mut self) {
        self.rt.frame(STEP);
        self.rt.settle_all();
        self.rt.frame(STEP);
    }

    fn press(&mut self, key: Key, mods: Mods) {
        self.rt.key(KeyEvent { key, mods });
        self.frame();
    }

    fn click_button(&mut self, label: &str) -> bool {
        let target = self
            .rt
            .elements()
            .into_iter()
            .find(|e| e.role == "button" && e.label.as_deref() == Some(label))
            .map(|e| e.path);
        let Some(path) = target else {
            return false;
        };
        self.rt.click(&path);
        self.frame();
        true
    }

    fn focused(&self) -> Option<(String, bool)> {
        self.rt
            .elements()
            .into_iter()
            .find(|e| e.focused)
            .map(|e| (e.key.unwrap_or(e.path), e.focus_visible))
    }

    fn presented_focus_key(&self) -> Option<String> {
        self.rt.presented_focus_key().map(str::to_owned)
    }

    fn active_pane_id(&self) -> u64 {
        self.rt.state.pane().id
    }

    fn expected_focus_key(&self) -> String {
        pane_focus_key(self.active_pane_id())
    }

    fn any_menu_open(&self) -> bool {
        self.rt.state.context_menu.is_some()
            || self.rt.state.menus.main_open
            || self.rt.state.menus.display_open
    }

    fn snapshots(&self) -> [PaneSnap; 3] {
        let snap = |pane: &crate::state::Pane| PaneSnap {
            id: pane.id,
            cursor: pane.cursor.clone(),
            anchor: pane.anchor.clone(),
            selection: pane.selection.iter().collect(),
        };
        [
            snap(&self.rt.state.tabs[0].panes[0]),
            snap(&self.rt.state.tabs[0].panes[1]),
            snap(&self.rt.state.tabs[1].panes[0]),
        ]
    }

    fn rendered_selected_rows(&self) -> BTreeSet<String> {
        self.rt
            .elements()
            .into_iter()
            .filter(|e| e.role == "option" && e.fill.a > 0.0)
            .filter_map(|e| e.key)
            .collect()
    }

    fn item_key(&self, pane: &crate::state::Pane, path: &Path) -> String {
        match pane.layout() {
            ViewMode::Grid => format!("tile-{}-{}", pane.id, path.display()),
            ViewMode::List | ViewMode::Miller => {
                crate::row_key::RowKey::entry(tally_core::listing::path_key(path))
                    .as_str()
                    .to_owned()
            }
        }
    }

    fn expected_rendered_selected_rows(&self) -> BTreeSet<String> {
        self.rt
            .state
            .tab()
            .panes
            .iter()
            .flat_map(|pane| pane.selection.iter().map(|path| self.item_key(pane, &path)))
            .collect()
    }

    fn column_trail_rows(&self) -> BTreeSet<String> {
        self.rt
            .state
            .tab()
            .panes
            .iter()
            .filter(|pane| pane.layout() == ViewMode::Miller)
            .flat_map(|pane| {
                pane.miller
                    .iter()
                    .filter_map(|column| column.selection.as_deref())
                    .map(|path| self.item_key(pane, path))
            })
            .collect()
    }

    fn cursor_rect(&self) -> [f32; 4] {
        let pane = self.rt.state.pane();
        let key = self.item_key(pane, pane.cursor.as_ref().unwrap());
        self.rt
            .elements()
            .into_iter()
            .find(|e| e.role == "option" && e.key.as_deref() == Some(&key))
            .unwrap()
            .rect
    }

    fn menu_point(&self) -> [f32; 2] {
        let point = self.rt.state.context_menu.as_ref().unwrap().point;
        [point.x, point.y]
    }

    fn mounted_pane_focus_keys(&self) -> BTreeSet<String> {
        self.rt
            .elements()
            .into_iter()
            .filter_map(|e| e.key)
            .filter(|k| k.starts_with("pane-focus-"))
            .collect()
    }

    fn expected_mounted_pane_focus_keys(&self) -> BTreeSet<String> {
        self.rt
            .state
            .tab()
            .panes
            .iter()
            .map(|p| pane_focus_key(p.id))
            .collect()
    }

    fn cursor_index(&self, pane_id: u64) -> Option<usize> {
        let pane = self.rt.state.find_pane(pane_id)?;
        let cursor = pane.cursor.as_ref()?;
        pane.visible_entries().position(|e| &e.path() == cursor)
    }

    fn columns(&self, pane_id: u64) -> usize {
        let pane = self.rt.state.find_pane(pane_id).unwrap();
        match pane.layout() {
            ViewMode::Grid => pane.grid_columns.load(std::sync::atomic::Ordering::Relaxed),
            ViewMode::List | ViewMode::Miller => 1,
        }
    }

    fn pane_entry_count(&self, pane_id: u64) -> usize {
        self.rt
            .state
            .find_pane(pane_id)
            .map_or(0, |p| p.visible_entries().count())
    }
}

impl Drop for FocusHarness {
    fn drop(&mut self) {
        let id = self.rt.state.id;
        let _ = self.rt.state.services.drain(id);
        self.rt.state.services.detach(id);
        self.rt.state.services.registry.remove(id);
    }
}

fn ctrl() -> Mods {
    Mods {
        ctrl: true,
        ..Mods::default()
    }
}

fn ctrl_shift() -> Mods {
    Mods {
        ctrl: true,
        shift: true,
        ..Mods::default()
    }
}

fn shift() -> Mods {
    Mods {
        shift: true,
        ..Mods::default()
    }
}

#[derive(Clone, Copy, Debug, Arbitrary)]
enum RoutingStep {
    #[arbitrary(weight = 3)]
    SwitchPaneF6,
    #[arbitrary(weight = 3)]
    NextTabCtrlTab,
    #[arbitrary(weight = 2)]
    PrevTabCtrlShiftTab,
    #[arbitrary(weight = 3)]
    ContextMenuThenEscape,
    #[arbitrary(weight = 2)]
    ChromeTabThenEscape,
    #[arbitrary(weight = 4)]
    MoveDown,
    #[arbitrary(weight = 3)]
    MoveUp,
}

#[derive(Clone, Copy, Debug, Arbitrary)]
enum MenuKind {
    Context,
    Main,
    Display,
}

#[derive(Clone, Copy, Debug, Arbitrary)]
enum MenuStep {
    #[arbitrary(weight = 3)]
    OpenMenu(MenuKind),
    #[arbitrary(weight = 2)]
    DownInMenu,
    #[arbitrary(weight = 3)]
    Escape,
    #[arbitrary(weight = 2)]
    SwitchPaneF6,
    #[arbitrary(weight = 2)]
    NextTabCtrlTab,
    #[arbitrary(weight = 4)]
    MoveDown,
    #[arbitrary(weight = 2)]
    MoveUp,
}

fn views() -> gens::Gen<ViewMode> {
    gens::one_of(VIEWS.map(gens::constant))
}

fn assert_rendered_selection_and_mounts(h: &FocusHarness, step: usize) {
    prop_assert_eq!(
        h.mounted_pane_focus_keys(),
        h.expected_mounted_pane_focus_keys(),
        "step {step}: mounted-pane-focus-keys"
    );
    let rendered = h.rendered_selected_rows();
    let expected = h.expected_rendered_selected_rows();
    let trail = h.column_trail_rows();
    prop_assert!(
        expected.is_subset(&rendered),
        "step {step}: selected rows are not drawn: {expected:?} {rendered:?}"
    );
    prop_assert!(
        rendered
            .iter()
            .all(|row| expected.contains(row) || trail.contains(row)),
        "step {step}: unselected rows are drawn selected: {rendered:?} {expected:?}"
    );
}

fn assert_other_panes_untouched(
    before: &[PaneSnap; 3],
    after: &[PaneSnap; 3],
    allowed_pane_id: Option<u64>,
    step: usize,
    label: &str,
) {
    for (b, a) in before.iter().zip(after.iter()) {
        prop_assert_eq!(b.id, a.id, "step {step}: pane-id-stable");
        if Some(b.id) != allowed_pane_id {
            prop_assert_eq!(
                a,
                b,
                "step {step}: {label} mutated unintended pane {}",
                b.id
            );
        }
    }
}

fn assert_active_pane_focused(h: &FocusHarness, step: usize, label: &str) {
    let expected = h.expected_focus_key();
    prop_assert_eq!(
        h.focused(),
        Some((expected.clone(), true)),
        "step {step}: {label} rendered focus"
    );
    prop_assert_eq!(
        h.presented_focus_key(),
        Some(expected),
        "step {step}: {label} presented focus"
    );
}

fn routing_sequence(
    cx: &mut PropCx<'_>,
    dark: bool,
    view: ViewMode,
    steps: Vec<RoutingStep>,
    require_focus_after_switch: bool,
) {
    let mut h = FocusHarness::new(dark, view);
    assert_rendered_selection_and_mounts(&h, 0);
    assert_active_pane_focused(&h, 0, "initial");

    for (idx, step) in steps.into_iter().enumerate() {
        let step_no = idx + 1;
        let before = h.snapshots();
        let before_tab = h.rt.state.active_tab;
        let before_split = h.rt.state.tabs[0].active;
        let before_active = h.active_pane_id();

        match step {
            RoutingStep::SwitchPaneF6 => {
                cx.collect(if before_tab == 0 {
                    "f6-split"
                } else {
                    "f6-single"
                });
                h.press(Key::Function(6), Mods::default());
                let after = h.snapshots();
                assert_other_panes_untouched(&before, &after, None, step_no, "F6");
                prop_assert_eq!(h.rt.state.active_tab, before_tab, "f6-keeps-tab");
                if before_tab == 0 {
                    prop_assert_eq!(
                        h.rt.state.tabs[0].active,
                        1 - before_split,
                        "f6-toggles-split"
                    );
                    prop_assert_ne!(h.active_pane_id(), before_active, "f6-switches-pane");
                } else {
                    prop_assert_eq!(h.active_pane_id(), before_active, "f6-noop-single-pane");
                }
                if require_focus_after_switch {
                    assert_active_pane_focused(&h, step_no, "F6");
                }
            }
            RoutingStep::NextTabCtrlTab => {
                cx.collect("ctrl-tab");
                h.press(Key::Tab, ctrl());
                let after = h.snapshots();
                assert_other_panes_untouched(&before, &after, None, step_no, "Ctrl+Tab");
                prop_assert_eq!(h.rt.state.active_tab, 1 - before_tab, "ctrl-tab-switches");
                prop_assert_eq!(
                    h.rt.state.tabs[0].active,
                    before_split,
                    "ctrl-tab-preserves-split-active"
                );
                if require_focus_after_switch {
                    assert_active_pane_focused(&h, step_no, "Ctrl+Tab");
                }
            }
            RoutingStep::PrevTabCtrlShiftTab => {
                cx.collect("ctrl-shift-tab");
                h.press(Key::Tab, ctrl_shift());
                let after = h.snapshots();
                assert_other_panes_untouched(&before, &after, None, step_no, "Ctrl+Shift+Tab");
                prop_assert_eq!(
                    h.rt.state.active_tab,
                    1 - before_tab,
                    "ctrl-shift-tab-switches"
                );
                prop_assert_eq!(
                    h.rt.state.tabs[0].active,
                    before_split,
                    "ctrl-shift-tab-preserves-split-active"
                );
                if require_focus_after_switch {
                    assert_active_pane_focused(&h, step_no, "Ctrl+Shift+Tab");
                }
            }
            RoutingStep::ContextMenuThenEscape => {
                cx.collect("context-menu-escape");
                h.press(Key::Function(10), shift());
                prop_assert!(h.rt.state.context_menu.is_some(), "context-menu-opened");
                h.press(Key::Down, Mods::default());
                let mid = h.snapshots();
                assert_other_panes_untouched(&before, &mid, None, step_no, "context-menu-down");
                h.press(Key::Escape, Mods::default());
                prop_assert!(h.rt.state.context_menu.is_none(), "context-menu-closed");
                prop_assert_eq!(
                    h.rt.state.focus,
                    FocusArea::View,
                    "context-escape-focus-area"
                );
                prop_assert_eq!(
                    h.active_pane_id(),
                    before_active,
                    "context-escape-same-pane"
                );
                let after = h.snapshots();
                assert_other_panes_untouched(&before, &after, None, step_no, "context-menu-escape");
                assert_active_pane_focused(&h, step_no, "context-menu-escape");
            }
            RoutingStep::ChromeTabThenEscape => {
                cx.collect("chrome-tab-escape");
                h.press(Key::Tab, Mods::default());
                h.press(Key::Escape, Mods::default());
                prop_assert_eq!(
                    h.rt.state.focus,
                    FocusArea::View,
                    "chrome-escape-focus-area"
                );
                let after = h.snapshots();
                assert_other_panes_untouched(&before, &after, None, step_no, "chrome-escape");
                assert_active_pane_focused(&h, step_no, "chrome-escape");
            }
            RoutingStep::MoveDown => {
                cx.collect("move-down");
                let before_pos = h.cursor_index(before_active);
                let count = h.pane_entry_count(before_active);
                let columns = h.columns(before_active);
                h.press(Key::Down, Mods::default());
                let after = h.snapshots();
                assert_other_panes_untouched(
                    &before,
                    &after,
                    Some(before_active),
                    step_no,
                    "MoveDown",
                );
                let after_pos = h.cursor_index(before_active);
                if let Some(pos) = before_pos {
                    let expected_pos = (pos + columns).min(count.saturating_sub(1));
                    prop_assert_eq!(after_pos, Some(expected_pos), "move-down-advances-active");
                }
                let active_pane = h.rt.state.pane();
                prop_assert_eq!(active_pane.selection.len(), 1, "move-down-single-selection");
                prop_assert_eq!(
                    active_pane.selection.iter().next(),
                    active_pane.cursor.clone(),
                    "move-down-selection-matches-cursor"
                );
            }
            RoutingStep::MoveUp => {
                cx.collect("move-up");
                let before_pos = h.cursor_index(before_active);
                let columns = h.columns(before_active);
                h.press(Key::Up, Mods::default());
                let after = h.snapshots();
                assert_other_panes_untouched(
                    &before,
                    &after,
                    Some(before_active),
                    step_no,
                    "MoveUp",
                );
                let after_pos = h.cursor_index(before_active);
                if let Some(pos) = before_pos {
                    let expected_pos = pos.saturating_sub(columns);
                    prop_assert_eq!(after_pos, Some(expected_pos), "move-up-retreats-active");
                }
                let active_pane = h.rt.state.pane();
                prop_assert_eq!(active_pane.selection.len(), 1, "move-up-single-selection");
                prop_assert_eq!(
                    active_pane.selection.iter().next(),
                    active_pane.cursor.clone(),
                    "move-up-selection-matches-cursor"
                );
            }
        }
        assert_rendered_selection_and_mounts(&h, step_no);
    }
}

fn menu_escape_sequence(cx: &mut PropCx<'_>, dark: bool, view: ViewMode, steps: Vec<MenuStep>) {
    let mut h = FocusHarness::new(dark, view);
    assert_rendered_selection_and_mounts(&h, 0);
    assert_active_pane_focused(&h, 0, "initial");

    for (idx, step) in steps.into_iter().enumerate() {
        let step_no = idx + 1;
        let before = h.snapshots();
        let before_active = h.active_pane_id();
        let was_menu = h.any_menu_open();

        match step {
            MenuStep::OpenMenu(kind) => {
                if was_menu {
                    continue;
                }
                match kind {
                    MenuKind::Context => {
                        cx.collect("open-context-menu");
                        h.press(Key::Function(10), shift());
                        prop_assert!(h.rt.state.context_menu.is_some(), "context-menu-open");
                    }
                    MenuKind::Main => {
                        cx.collect("open-main-menu");
                        prop_assert!(h.click_button("Main menu"), "main-menu-trigger-present");
                        prop_assert!(h.rt.state.menus.main_open, "main-menu-open");
                    }
                    MenuKind::Display => {
                        cx.collect("open-display-menu");
                        let clicked = h.click_button("Sort and group")
                            || h.click_button("View, sort and group");
                        prop_assert!(clicked, "display-menu-trigger-present");
                        prop_assert!(h.rt.state.menus.display_open, "display-menu-open");
                    }
                }
                let after = h.snapshots();
                assert_other_panes_untouched(&before, &after, None, step_no, "open-menu");
            }
            MenuStep::DownInMenu => {
                if !was_menu {
                    continue;
                }
                cx.collect("down-in-menu");
                h.press(Key::Down, Mods::default());
                let after = h.snapshots();
                assert_other_panes_untouched(&before, &after, None, step_no, "down-in-menu");
            }
            MenuStep::Escape => {
                if !was_menu {
                    continue;
                }
                cx.collect("escape-from-menu");
                h.press(Key::Escape, Mods::default());
                prop_assert!(!h.any_menu_open(), "escape-closed-menu");
                prop_assert_eq!(h.rt.state.focus, FocusArea::View, "escape-menu-focus-area");
                prop_assert_eq!(h.active_pane_id(), before_active, "escape-menu-same-pane");
                let after = h.snapshots();
                assert_other_panes_untouched(&before, &after, None, step_no, "escape-from-menu");
                assert_active_pane_focused(&h, step_no, "escape-from-menu");
            }
            MenuStep::SwitchPaneF6 => {
                if was_menu {
                    continue;
                }
                cx.collect("menu-seq-f6");
                h.press(Key::Function(6), Mods::default());
            }
            MenuStep::NextTabCtrlTab => {
                if was_menu {
                    continue;
                }
                cx.collect("menu-seq-ctrl-tab");
                h.press(Key::Tab, ctrl());
            }
            MenuStep::MoveDown => {
                if was_menu {
                    continue;
                }
                cx.collect("menu-seq-down");
                h.press(Key::Down, Mods::default());
                let after = h.snapshots();
                assert_other_panes_untouched(
                    &before,
                    &after,
                    Some(before_active),
                    step_no,
                    "menu-seq-down",
                );
            }
            MenuStep::MoveUp => {
                if was_menu {
                    continue;
                }
                cx.collect("menu-seq-up");
                h.press(Key::Up, Mods::default());
                let after = h.snapshots();
                assert_other_panes_untouched(
                    &before,
                    &after,
                    Some(before_active),
                    step_no,
                    "menu-seq-up",
                );
            }
        }
        assert_rendered_selection_and_mounts(&h, step_no);
    }
}

#[test]
fn pbt_pane_tab_and_context_menu_routing_isolates_navigation() {
    crate::isolated_test::run(
        "keys::focus_pbt::pbt_pane_tab_and_context_menu_routing_isolates_navigation",
        || {
            property(
                (
                    gens::bool(),
                    views(),
                    gens::vec(RoutingStep::arbitrary(), 1..=MAX_STEPS),
                ),
                |cx, (dark, view, steps)| routing_sequence(cx, dark, view, steps, false),
            )
            .id("keys-focus-routing-navigation-isolation")
            .runs(RUNS)
            .failure_dir("none")
            .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
            .check();
        },
    );
}

#[test]
fn focus_routing_renders_dark_and_light_frames() {
    crate::isolated_test::run(
        "keys::focus_pbt::focus_routing_renders_dark_and_light_frames",
        || {
            let mut signatures = Vec::new();
            for dark in [true, false] {
                let mut h = FocusHarness::new(dark, ViewMode::List);
                let init_pixels =
                    h.rt.capture_subtree_pixels("tally-root")
                        .expect("dark/light initial capture");
                assert_eq!(init_pixels.size(), (SIZE.0 as u32, SIZE.1 as u32));
                signatures.push(init_pixels.signature());

                h.press(Key::Function(6), Mods::default());
                h.press(Key::Function(10), shift());
                assert!(h.rt.state.context_menu.is_some());
                h.press(Key::Down, Mods::default());
                h.press(Key::Escape, Mods::default());
                assert!(h.rt.state.context_menu.is_none());
                assert_eq!(h.focused(), Some((h.expected_focus_key(), true)));
                let before = h.snapshots();
                let active_id = h.active_pane_id();
                h.press(Key::Down, Mods::default());
                let after = h.snapshots();
                for (b, a) in before.iter().zip(after.iter()) {
                    if b.id != active_id {
                        assert_eq!(a, b);
                    } else {
                        assert_ne!(a.cursor, b.cursor);
                    }
                }
                let after_pixels =
                    h.rt.capture_subtree_pixels("tally-root")
                        .expect("dark/light post-routing capture");
                assert_eq!(after_pixels.size(), (SIZE.0 as u32, SIZE.1 as u32));
                assert_ne!(after_pixels.signature(), init_pixels.signature());
            }
            assert_ne!(signatures[0], signatures[1]);
        },
    );
}

#[test]
fn pbt_f6_moves_rendered_focus_to_the_active_split_pane() {
    crate::isolated_test::run(
        "keys::focus_pbt::pbt_f6_moves_rendered_focus_to_the_active_split_pane",
        || {
            let step = gens::one_of([
                gens::constant(RoutingStep::SwitchPaneF6),
                gens::constant(RoutingStep::ContextMenuThenEscape),
                gens::constant(RoutingStep::MoveDown),
                gens::constant(RoutingStep::MoveUp),
            ]);
            property(
                (gens::bool(), views(), gens::vec(step, 1..=MAX_STEPS)),
                |cx, (dark, view, steps)| routing_sequence(cx, dark, view, steps, true),
            )
            .id("keys-f6-rendered-focus-split-pane")
            .runs(RUNS)
            .failure_dir("none")
            .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
            .check();
        },
    );
}

#[test]
fn pbt_ctrl_tab_moves_rendered_focus_to_the_active_tab_pane() {
    crate::isolated_test::run(
        "keys::focus_pbt::pbt_ctrl_tab_moves_rendered_focus_to_the_active_tab_pane",
        || {
            let step = gens::one_of([
                gens::constant(RoutingStep::NextTabCtrlTab),
                gens::constant(RoutingStep::PrevTabCtrlShiftTab),
                gens::constant(RoutingStep::ContextMenuThenEscape),
                gens::constant(RoutingStep::MoveDown),
                gens::constant(RoutingStep::MoveUp),
            ]);
            property(
                (gens::bool(), views(), gens::vec(step, 1..=MAX_STEPS)),
                |cx, (dark, view, steps)| routing_sequence(cx, dark, view, steps, true),
            )
            .id("keys-ctrl-tab-rendered-focus")
            .runs(RUNS)
            .failure_dir("none")
            .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
            .check();
        },
    );
}

#[test]
fn pbt_escape_from_menus_returns_rendered_focus_to_intended_pane() {
    crate::isolated_test::run(
        "keys::focus_pbt::pbt_escape_from_menus_returns_rendered_focus_to_intended_pane",
        || {
            property(
                (
                    gens::bool(),
                    views(),
                    gens::vec(MenuStep::arbitrary(), 2..=MAX_STEPS),
                ),
                |cx, (dark, view, steps)| menu_escape_sequence(cx, dark, view, steps),
            )
            .id("keys-menu-escape-rendered-focus")
            .runs(RUNS)
            .failure_dir("none")
            .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
            .check();
        },
    );
}

#[test]
fn pbt_escape_from_display_menu_returns_rendered_focus_to_intended_pane() {
    crate::isolated_test::run(
        "keys::focus_pbt::pbt_escape_from_display_menu_returns_rendered_focus_to_intended_pane",
        || {
            let step = gens::one_of([
                gens::constant(MenuStep::OpenMenu(MenuKind::Display)),
                gens::constant(MenuStep::DownInMenu),
                gens::constant(MenuStep::Escape),
                gens::constant(MenuStep::MoveDown),
            ]);
            property(
                (gens::bool(), views(), gens::vec(step, 2..=MAX_STEPS)),
                |cx, (dark, view, steps)| menu_escape_sequence(cx, dark, view, steps),
            )
            .id("keys-display-menu-escape-rendered-focus")
            .runs(RUNS)
            .failure_dir("none")
            .suppress_health_check(tear_pbt::HealthCheck::TooSlow)
            .check();
        },
    );
}

#[test]
fn space_after_switching_tabs_opens_quick_look_for_the_new_selection() {
    crate::isolated_test::run(
        "keys::focus_pbt::space_after_switching_tabs_opens_quick_look_for_the_new_selection",
        || {
            for view in VIEWS {
                let mut h = FocusHarness::new(true, view);
                h.press(Key::Tab, ctrl());
                assert_eq!(h.rt.state.active_tab, 1);
                let selected = h.rt.state.pane().selection.clone();
                assert_eq!(selected.len(), 1);
                let preview = h.rt.state.preview_open;
                h.press(Key::Text(" ".into()), Mods::default());
                assert_eq!(h.rt.state.pane().selection, selected);
                assert_eq!(
                    (h.rt.state.preview_open, h.rt.state.glance.is_some()),
                    (preview, true)
                );
            }
        },
    );
}

#[test]
fn the_menu_key_opens_the_menu_at_the_focused_item() {
    crate::isolated_test::run(
        "keys::focus_pbt::the_menu_key_opens_the_menu_at_the_focused_item",
        || {
            for view in VIEWS {
                let mut h = FocusHarness::new(true, view);
                for split in 0..2 {
                    h.press(Key::Down, Mods::default());
                    h.press(Key::Down, Mods::default());
                    let [x, y, w, height] = h.cursor_rect();
                    h.press(Key::Function(10), shift());
                    let [at_x, at_y] = h.menu_point();
                    if view == ViewMode::Grid {
                        let off = (at_x - x - w).abs().max((at_y - y).abs());
                        assert!(off < 0.5, "{split}: {off}");
                    } else {
                        assert!((x..=x + w).contains(&at_x), "{view:?} {split}");
                        assert_eq!(at_y, y + height, "{view:?} {split}");
                    }
                    h.press(Key::Escape, Mods::default());
                    h.press(Key::Function(6), Mods::default());
                }
            }
        },
    );
}

#[test]
fn the_menu_key_falls_back_to_the_pane_corner_without_a_visible_cursor() {
    crate::isolated_test::run(
        "keys::focus_pbt::the_menu_key_falls_back_to_the_pane_corner_without_a_visible_cursor",
        || {
            for view in VIEWS {
                let mut h = FocusHarness::with_files(true, view, TALL_FOLDER);
                let [left, top, ..] = h.rt.state.tab_drops.panes;
                let corner = [left + super::CONTEXT_INSET, top + super::CONTEXT_INSET];
                let (scroll, _) = crate::browser::cursor_layout_keys(h.rt.state.pane()).unwrap();
                h.rt.update(move |_, tx| tx.scroll_to_instant(scroll, 0.0, f32::MAX));
                h.frame();
                h.press(Key::Function(10), shift());
                assert_eq!(h.menu_point(), corner, "{view:?} scrolled away");
                h.press(Key::Escape, Mods::default());
                h.press(Key::Escape, Mods::default());
                assert_eq!(h.rt.state.pane().cursor, None);
                h.press(Key::Function(10), shift());
                assert_eq!(h.menu_point(), corner, "{view:?} no cursor");
            }
        },
    );
}
