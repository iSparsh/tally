use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use tally_core::config::{Config, ViewMode};
use tally_core::entry::{Entry, GroupKey, Sort, SortKey};
use tally_core::listing::Listing;
use tally_core::location::Location;
use tear_pbt::prelude::*;

use super::{CursorMove, Pane, Row, Tab, split_pane};

const FOLDERS: [&str; 4] = ["/v", "/v/a", "/v/a/b", "/v/c"];
const BASE_SEED: u64 = 0x7a11_0001;
const MILLER_SEED: u64 = 0x7a11_0002;
const VIEW_SEED: u64 = 0x7a11_0003;
const UNMOUNT_SEED: u64 = 0x7a11_0006;
const NAV_RUNS: usize = 120;
const NAV_MAX_STEPS: usize = 20;
const MILLER_RUNS: usize = 200;
const MILLER_MAX_STEPS: usize = 24;
const VIEW_RUNS: usize = 120;
const VIEW_MAX_STEPS: usize = 20;
const UNMOUNT_RUNS: usize = 120;
const UNMOUNT_MAX_STEPS: usize = 16;

#[derive(Clone, Copy, Debug)]
enum SinglePaneAction {
    Navigate(usize),
    Back,
    Forward,
    ToggleFolderExists(usize),
    MoveCursor(isize, CursorMove),
    ToggleCursor,
    SelectAll,
    InvertSelection,
    ClearSelection,
    StaleOtherListing(usize),
}

fn synthetic_entry(parent: &Path, name: &str, is_dir: bool, size: u64, id: u64) -> Entry {
    let modified = Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000 + id * 60));
    let mut entry = Entry::from_archive(parent, &[], name.to_owned(), is_dir, size, modified, 0);
    entry.set_archive_index(None);
    entry.dev = 1;
    entry.inode = id;
    entry
}

fn folder_location(index: usize) -> Location {
    Location::Local(PathBuf::from(FOLDERS[index % FOLDERS.len()]))
}

fn folder_entries(location: &Location) -> Vec<Entry> {
    let Some(path) = location.native_path() else {
        return Vec::new();
    };
    match path.to_str() {
        Some("/v") => vec![
            synthetic_entry(path, "a", true, 0, 10),
            synthetic_entry(path, "c", true, 0, 11),
            synthetic_entry(path, "readme.txt", false, 128, 12),
            synthetic_entry(path, "notes.md", false, 64, 13),
        ],
        Some("/v/a") => vec![
            synthetic_entry(path, "b", true, 0, 20),
            synthetic_entry(path, "alpha.rs", false, 512, 21),
            synthetic_entry(path, "beta.txt", false, 256, 22),
        ],
        Some("/v/a/b") => vec![
            synthetic_entry(path, "deep.log", false, 1024, 30),
            synthetic_entry(path, "spec.json", false, 48, 31),
        ],
        Some("/v/c") => vec![
            synthetic_entry(path, "empty.bin", false, 0, 40),
            synthetic_entry(path, "report.pdf", false, 4096, 41),
            synthetic_entry(path, "image.png", false, 2048, 42),
        ],
        _ => Vec::new(),
    }
}

fn synthetic_listing(location: &Location) -> Listing {
    Listing {
        location: location.clone(),
        entries: Arc::new(folder_entries(location).into()),
        error: None,
    }
}

fn gen_cursor_move() -> Gen<CursorMove> {
    gens::one_of([
        gens::constant(CursorMove::Select),
        gens::constant(CursorMove::Extend),
        gens::constant(CursorMove::Focus),
    ])
}

fn gen_single_pane_action() -> Gen<SinglePaneAction> {
    gens::one_of([
        gens::usize_range(0..=FOLDERS.len() - 1).map(SinglePaneAction::Navigate),
        gens::constant(SinglePaneAction::Back),
        gens::constant(SinglePaneAction::Forward),
        gens::usize_range(1..=FOLDERS.len() - 1).map(SinglePaneAction::ToggleFolderExists),
        gens::tuple((gens::i64_range(-3..=3), gen_cursor_move()))
            .map(|(delta, how)| SinglePaneAction::MoveCursor(delta as isize, how)),
        gens::constant(SinglePaneAction::ToggleCursor),
        gens::constant(SinglePaneAction::SelectAll),
        gens::constant(SinglePaneAction::InvertSelection),
        gens::constant(SinglePaneAction::ClearSelection),
        gens::usize_range(0..=FOLDERS.len() - 1).map(SinglePaneAction::StaleOtherListing),
    ])
}

fn assert_pane_invariants(pane: &Pane, step: usize) {
    prop_assert!(
        !pane.history.is_empty(),
        "step {step}: history must never be empty"
    );
    prop_assert!(
        pane.history_index < pane.history.len(),
        "step {step}: history_index {} out of bounds {}",
        pane.history_index,
        pane.history.len()
    );
    prop_assert_eq!(
        &pane.history[pane.history_index],
        &pane.location,
        "step {step}: history cursor must match pane location"
    );
    prop_assert!(
        pane.history.windows(2).all(|w| w[0] != w[1]),
        "step {step}: adjacent duplicate in history {:?}",
        pane.history
    );

    let entry_paths: BTreeSet<PathBuf> = pane.entries.iter().map(|e| e.path()).collect();
    for selected in &pane.selection {
        prop_assert!(
            entry_paths.contains(&selected),
            "step {step}: selected path {selected:?} missing from entries"
        );
    }
    if let Some(cursor) = &pane.cursor {
        prop_assert!(
            entry_paths.contains(cursor),
            "step {step}: cursor {cursor:?} missing from entries"
        );
    }

    let mut focus_rings = 0usize;
    for entry in pane.entries.iter() {
        let shown = pane.shows_focus_ring(&entry.path());
        let expected =
            pane.cursor.as_ref() == Some(&entry.path()) && !pane.selection.contains(entry.path());
        prop_assert_eq!(
            shown,
            expected,
            "step {step}: shows_focus_ring mismatch for {:?}",
            entry.path()
        );
        if shown {
            focus_rings += 1;
        }
    }
    prop_assert!(
        focus_rings <= 1,
        "step {step}: at most one entry may show focus ring, got {focus_rings}"
    );

    let mut seen_order = BTreeSet::new();
    for &idx in &pane.shown.order {
        prop_assert!(
            idx < pane.entries.len(),
            "step {step}: order index {idx} out of bounds {}",
            pane.entries.len()
        );
        prop_assert!(
            seen_order.insert(idx),
            "step {step}: duplicate order index {idx}"
        );
    }
    let sort: Sort = pane.sort;
    for pair in pane.shown.order.windows(2) {
        prop_assert!(
            tally_core::entry::compare(&pane.entries[pair[0]], &pane.entries[pair[1]], sort)
                != std::cmp::Ordering::Greater,
            "step {step}: order not sorted"
        );
    }

    let mut row_entries = Vec::new();
    for row in &pane.shown.rows {
        if let Row::Entry(idx) = *row {
            prop_assert!(
                idx < pane.entries.len(),
                "step {step}: row entry index {idx} out of bounds"
            );
            row_entries.push(idx);
        }
    }
    prop_assert_eq!(
        row_entries.len(),
        pane.shown.order.len(),
        "step {step}: row entry count must match order len"
    );
    prop_assert_eq!(
        row_entries.into_iter().collect::<BTreeSet<_>>(),
        seen_order,
        "step {step}: displayed rows must contain each visible item once"
    );
}

fn navigate_pane(pane: &mut Pane, location: Location, config: &Config) {
    pane.history_push(location.clone());
    pane.location = location.clone();
    pane.selection.clear();
    pane.cursor = None;
    pane.anchor = None;
    pane.filter = None;
    pane.loading = true;
    pane.error = None;
    pane.generation += 1;
    pane.apply_listing(synthetic_listing(&location), Default::default(), config);
}

#[test]
fn pbt_single_pane_navigation_selection_and_history() {
    property(
        gens::vec(gen_single_pane_action(), 1..=NAV_MAX_STEPS),
        |cx, actions| {
            let config = Config::default();
            let start = folder_location(0);
            let mut pane = Pane::new(1, start.clone(), &config);
            pane.apply_listing(synthetic_listing(&start), Default::default(), &config);
            let mut existing: HashSet<Location> = (0..FOLDERS.len()).map(folder_location).collect();
            assert_pane_invariants(&pane, 0);

            for (step_idx, action) in actions.into_iter().enumerate() {
                let step = step_idx + 1;
                match action {
                    SinglePaneAction::Navigate(target) => {
                        cx.collect("navigate");
                        let loc = folder_location(target);
                        existing.insert(loc.clone());
                        navigate_pane(&mut pane, loc.clone(), &config);
                        prop_assert_eq!(&pane.location, &loc);
                        prop_assert!(!pane.loading);
                    }
                    SinglePaneAction::Back => {
                        cx.collect("back");
                        let before_loc = pane.location.clone();
                        let moved = pane.history_step(false, |loc| existing.contains(loc));
                        if moved {
                            let target = pane.location.clone();
                            prop_assert_ne!(&target, &before_loc);
                            pane.loading = true;
                            pane.generation += 1;
                            pane.apply_listing(
                                synthetic_listing(&target),
                                Default::default(),
                                &config,
                            );
                        } else {
                            prop_assert_eq!(&pane.location, &before_loc);
                        }
                    }
                    SinglePaneAction::Forward => {
                        cx.collect("forward");
                        let before_loc = pane.location.clone();
                        let moved = pane.history_step(true, |loc| existing.contains(loc));
                        if moved {
                            let target = pane.location.clone();
                            prop_assert_ne!(&target, &before_loc);
                            pane.loading = true;
                            pane.generation += 1;
                            pane.apply_listing(
                                synthetic_listing(&target),
                                Default::default(),
                                &config,
                            );
                        } else {
                            prop_assert_eq!(&pane.location, &before_loc);
                        }
                    }
                    SinglePaneAction::ToggleFolderExists(target) => {
                        cx.collect("toggle-exists");
                        let loc = folder_location(target);
                        if loc != pane.location {
                            if existing.contains(&loc) {
                                existing.remove(&loc);
                            } else {
                                existing.insert(loc);
                            }
                        }
                    }
                    SinglePaneAction::MoveCursor(delta, how) => {
                        cx.collect("move-cursor");
                        let prev_selection = pane.selection.clone();
                        let prev_anchor = pane.anchor.clone();
                        pane.move_cursor(delta, how);
                        match how {
                            CursorMove::Select => {
                                if !pane.shown.order.is_empty() {
                                    prop_assert_eq!(pane.selection.len(), 1);
                                    prop_assert_eq!(pane.anchor, pane.cursor);
                                }
                            }
                            CursorMove::Focus => {
                                prop_assert_eq!(&pane.selection, &prev_selection);
                                prop_assert_eq!(&pane.anchor, &prev_anchor);
                            }
                            CursorMove::Extend => {
                                if !pane.shown.order.is_empty() {
                                    prop_assert!(pane.cursor.is_some());
                                    if let Some(c) = &pane.cursor {
                                        prop_assert!(pane.selection.contains(c));
                                    }
                                }
                            }
                        }
                    }
                    SinglePaneAction::ToggleCursor => {
                        cx.collect("toggle-cursor");
                        let before = pane.cursor.clone();
                        let was_selected =
                            before.as_ref().is_some_and(|p| pane.selection.contains(p));
                        pane.toggle_cursor();
                        if let Some(path) = before {
                            prop_assert_eq!(pane.selection.contains(&path), !was_selected);
                            prop_assert_eq!(pane.shows_focus_ring(&path), was_selected);
                        }
                    }
                    SinglePaneAction::SelectAll => {
                        cx.collect("select-all");
                        pane.select_all();
                        let expected: BTreeSet<PathBuf> =
                            pane.visible_entries().map(|e| e.path()).collect();
                        prop_assert_eq!(&pane.selection, &expected);
                    }
                    SinglePaneAction::InvertSelection => {
                        cx.collect("invert-selection");
                        let before = pane.selection.clone();
                        pane.invert_selection();
                        let expected: BTreeSet<PathBuf> = pane
                            .visible_entries()
                            .map(|e| e.path())
                            .filter(|p| !before.contains(p))
                            .collect();
                        prop_assert_eq!(&pane.selection, &expected);
                    }
                    SinglePaneAction::ClearSelection => {
                        cx.collect("clear-selection");
                        pane.clear_selection();
                        prop_assert!(pane.selection.is_empty());
                        prop_assert!(pane.cursor.is_none());
                        prop_assert!(pane.anchor.is_none());
                    }
                    SinglePaneAction::StaleOtherListing(target) => {
                        let stale_loc = folder_location(target);
                        if stale_loc != pane.location {
                            cx.collect("stale-other-listing");
                            let before_entries: Vec<PathBuf> =
                                pane.entries.iter().map(|e| e.path()).collect();
                            let before_selection = pane.selection.clone();
                            let before_cursor = pane.cursor.clone();
                            let before_anchor = pane.anchor.clone();
                            let before_loading = pane.loading;
                            let before_error = pane.error.clone();
                            pane.apply_listing(
                                synthetic_listing(&stale_loc),
                                Default::default(),
                                &config,
                            );
                            let after_entries: Vec<PathBuf> =
                                pane.entries.iter().map(|e| e.path()).collect();
                            prop_assert_eq!(after_entries, before_entries);
                            prop_assert_eq!(pane.selection, before_selection);
                            prop_assert_eq!(pane.cursor, before_cursor);
                            prop_assert_eq!(pane.anchor, before_anchor);
                            prop_assert_eq!(pane.loading, before_loading);
                            prop_assert_eq!(pane.error, before_error);
                        }
                    }
                }
                assert_pane_invariants(&pane, step);
            }
        },
    )
    .id("browser-single-pane-nav-selection-history")
    .seed(BASE_SEED)
    .runs(NAV_RUNS)
    .failure_dir("none")
    .check();
}

#[derive(Clone, Copy, Debug)]
enum MillerAction {
    Navigate(usize),
    Back,
    Forward,
    MillerRight,
    MillerLeft,
    MillerSelectActive(usize),
    MillerSelectParent(usize),
    StaleMillerColumn(usize),
    StaleOtherListing(usize),
}

fn gen_miller_action() -> Gen<MillerAction> {
    gens::one_of([
        gens::usize_range(0..=FOLDERS.len() - 1).map(MillerAction::Navigate),
        gens::constant(MillerAction::Back),
        gens::constant(MillerAction::Forward),
        gens::constant(MillerAction::MillerRight),
        gens::constant(MillerAction::MillerLeft),
        gens::usize_range(0..=4).map(MillerAction::MillerSelectActive),
        gens::usize_range(0..=4).map(MillerAction::MillerSelectParent),
        gens::usize_range(0..=FOLDERS.len() - 1).map(MillerAction::StaleMillerColumn),
        gens::usize_range(0..=FOLDERS.len() - 1).map(MillerAction::StaleOtherListing),
    ])
}

fn reload_miller_pane(pane: &mut Pane, config: &Config, stale_ids: &mut Vec<u64>) {
    let old_ids: Vec<u64> = pane
        .miller
        .iter()
        .map(|c| c.id)
        .filter(|&id| id != pane.id)
        .collect();
    stale_ids.extend(old_ids);
    pane.generation += 1;
    let requests = pane.reset_miller(config);
    for (id, location) in requests {
        pane.miller_listed(id, synthetic_listing(&location), Default::default());
    }
    let current = pane.location.clone();
    pane.apply_listing(synthetic_listing(&current), Default::default(), config);
    stale_ids.retain(|id| !pane.miller.iter().any(|c| c.id == *id));
}

fn assert_miller_invariants(pane: &Pane, step: usize) {
    assert_pane_invariants(pane, step);
    prop_assert!(
        !pane.miller.is_empty(),
        "step {step}: miller columns must not be empty"
    );
    prop_assert!(
        pane.miller_active < pane.miller.len(),
        "step {step}: miller_active {} out of bounds {}",
        pane.miller_active,
        pane.miller.len()
    );
    prop_assert!(
        pane.miller.len() <= pane.miller_active + 2,
        "step {step}: too many trailing miller columns ({} vs active {})",
        pane.miller.len(),
        pane.miller_active
    );
    prop_assert_eq!(
        &pane.miller[pane.miller_active].location,
        &pane.location,
        "step {step}: active miller column location must match pane location"
    );
    for pair in pane.miller.windows(2) {
        prop_assert_eq!(
            pair[1].location.parent().as_ref(),
            Some(&pair[0].location),
            "step {step}: miller columns must form a parent-child chain"
        );
    }
}

fn run_miller_sequence(cx: &mut PropCx<'_>, actions: Vec<MillerAction>) {
    let mut config = Config::default();
    config.views.miller_show_parents = true;
    let start = folder_location(0);
    let mut pane = Pane::new(7, start, &config);
    pane.view = ViewMode::Miller;
    let mut stale_ids = Vec::new();
    reload_miller_pane(&mut pane, &config, &mut stale_ids);
    assert_miller_invariants(&pane, 0);

    for (step_idx, action) in actions.into_iter().enumerate() {
        let step = step_idx + 1;
        match action {
            MillerAction::Navigate(target) => {
                cx.collect("miller-navigate");
                let loc = folder_location(target);
                pane.history_push(loc.clone());
                pane.location = loc;
                pane.selection.clear();
                pane.cursor = None;
                pane.anchor = None;
                pane.filter = None;
                reload_miller_pane(&mut pane, &config, &mut stale_ids);
            }
            MillerAction::Back => {
                cx.collect("miller-back");
                if pane.history_step(false, |_| true) {
                    reload_miller_pane(&mut pane, &config, &mut stale_ids);
                }
            }
            MillerAction::Forward => {
                cx.collect("miller-forward");
                if pane.history_step(true, |_| true) {
                    reload_miller_pane(&mut pane, &config, &mut stale_ids);
                }
            }
            MillerAction::MillerRight => {
                cx.collect("miller-right");
                let wanted = pane.miller_wanted();
                if wanted.is_some()
                    && wanted != pane.miller_child_path()
                    && let Some((id, location)) = pane.miller_set_child(wanted, &config)
                {
                    pane.miller_listed(id, synthetic_listing(&location), Default::default());
                }
                pane.miller_enter();
            }
            MillerAction::MillerLeft => {
                cx.collect("miller-left");
                pane.miller_leave();
            }
            MillerAction::MillerSelectActive(pick) => {
                cx.collect("miller-select-active");
                let count = pane.visible_entries().count();
                if count > 0 {
                    let path = pane.visible_entries().nth(pick % count).map(|e| e.path());
                    if let Some(path) = path {
                        pane.miller_select(pane.miller_active, path);
                    }
                }
            }
            MillerAction::MillerSelectParent(pick) => {
                if pane.miller_active > 0 {
                    cx.collect("miller-select-parent");
                    let pos = pane.miller_active - 1;
                    let count = pane.miller[pos].entries.len();
                    if count > 0 {
                        let path = pane.miller[pos].entries[pick % count].path();
                        pane.miller_select(pos, path);
                    }
                }
            }
            MillerAction::StaleMillerColumn(folder_idx) => {
                if let Some(&stale_id) = stale_ids.last() {
                    cx.collect("stale-miller-column");
                    let before_entries: Vec<PathBuf> =
                        pane.entries.iter().map(|e| e.path()).collect();
                    let before_cols: Vec<(u64, Location, usize)> = pane
                        .miller
                        .iter()
                        .map(|c| (c.id, c.location.clone(), c.entries.len()))
                        .collect();
                    pane.miller_listed(
                        stale_id,
                        synthetic_listing(&folder_location(folder_idx)),
                        Default::default(),
                    );
                    let after_entries: Vec<PathBuf> =
                        pane.entries.iter().map(|e| e.path()).collect();
                    let after_cols: Vec<(u64, Location, usize)> = pane
                        .miller
                        .iter()
                        .map(|c| (c.id, c.location.clone(), c.entries.len()))
                        .collect();
                    prop_assert_eq!(after_entries, before_entries);
                    prop_assert_eq!(after_cols, before_cols);
                }
            }
            MillerAction::StaleOtherListing(folder_idx) => {
                let loc = folder_location(folder_idx);
                if loc != pane.location
                    && !pane
                        .miller
                        .iter()
                        .any(|c| c.id == pane.id && c.location == loc)
                {
                    cx.collect("miller-stale-other-listing");
                    let before_entries: Vec<PathBuf> =
                        pane.entries.iter().map(|e| e.path()).collect();
                    pane.apply_listing(synthetic_listing(&loc), Default::default(), &config);
                    let after_entries: Vec<PathBuf> =
                        pane.entries.iter().map(|e| e.path()).collect();
                    prop_assert_eq!(after_entries, before_entries);
                }
            }
        }
        assert_miller_invariants(&pane, step);
    }
}

#[test]
fn pbt_miller_column_chain_and_stale_column_rejection() {
    property(
        gens::vec(gen_miller_action(), 1..=MILLER_MAX_STEPS),
        run_miller_sequence,
    )
    .id("browser-miller-columns-and-stale-ids")
    .seed(MILLER_SEED + 10)
    .runs(MILLER_RUNS)
    .failure_dir("none")
    .check();
}

#[test]
fn pbt_miller_navigation_keeps_distinct_history_entries() {
    property(
        gens::vec(gen_miller_action(), 1..=MILLER_MAX_STEPS),
        run_miller_sequence,
    )
    .id("browser-miller-navigation-history")
    .seed(MILLER_SEED)
    .runs(MILLER_RUNS)
    .failure_dir("none")
    .check();
}

#[derive(Clone, Copy, Debug)]
enum UnmountAction {
    Navigate(usize),
    Back,
    Forward,
    UnmountMedia,
}

fn unmount_location(index: usize) -> Location {
    const LOCS: [&str; 4] = ["/v", "/media/disk/a", "/media/disk/b", "/media/disk_2/stay"];
    Location::Local(PathBuf::from(LOCS[index % LOCS.len()]))
}

fn gen_unmount_action() -> Gen<UnmountAction> {
    gens::one_of([
        gens::usize_range(0..=3).map(UnmountAction::Navigate),
        gens::constant(UnmountAction::Back),
        gens::constant(UnmountAction::Forward),
        gens::constant(UnmountAction::UnmountMedia),
    ])
}

#[test]
fn pbt_unmount_keeps_distinct_history_entries() {
    unmount_property("browser-leave-unmounted-history", UNMOUNT_SEED);
}

#[test]
fn pbt_unmount_only_resets_affected_panes() {
    unmount_property("browser-unmount-split", UNMOUNT_SEED + 10);
}

fn unmount_property(id: &'static str, seed: u64) {
    property(
        gens::vec(gen_unmount_action(), 1..=UNMOUNT_MAX_STEPS),
        |cx, actions| {
            let config = Config::default();
            let mut tab = Tab::new(Pane::new(3, unmount_location(0), &config));
            tab.panes.push(split_pane(tab.active_pane(), 4, &config));
            tab.active = 1;
            let sibling = unmount_location(3);
            navigate_pane(&mut tab.panes[0], sibling.clone(), &config);
            let initial = tab.panes[0].generation;
            let removed = [PathBuf::from("/media/disk")];
            for (step_idx, action) in actions.into_iter().enumerate() {
                let step = step_idx + 1;
                let pane = tab.active_pane_mut();
                match action {
                    UnmountAction::Navigate(target) => {
                        cx.collect("unmount-navigate");
                        let loc = unmount_location(target);
                        pane.history_push(loc.clone());
                        pane.location = loc;
                    }
                    UnmountAction::Back => {
                        cx.collect("unmount-back");
                        pane.history_step(false, |_| true);
                    }
                    UnmountAction::Forward => {
                        cx.collect("unmount-forward");
                        pane.history_step(true, |_| true);
                    }
                    UnmountAction::UnmountMedia => {
                        cx.collect("unmount-media");
                        let before_gen = pane.generation;
                        let covered = pane
                            .location
                            .native_path()
                            .is_some_and(|p| p.starts_with("/media/disk"));
                        let reset = pane.leave_unmounted(&removed, &[], &config);
                        prop_assert_eq!(reset, covered);
                        prop_assert_eq!(pane.generation > before_gen, covered);
                        if reset {
                            prop_assert!(pane.history.iter().all(|location| {
                                !location
                                    .native_path()
                                    .is_some_and(|p| p.starts_with(&removed[0]))
                            }));
                        }
                        prop_assert!(!tab.panes[0].leave_unmounted(&removed, &[], &config));
                        prop_assert_eq!(&tab.panes[0].location, &sibling);
                        prop_assert_eq!(tab.panes[0].generation, initial);
                    }
                }
                assert_pane_invariants(tab.active_pane(), step);
            }
        },
    )
    .id(id)
    .seed(seed)
    .runs(UNMOUNT_RUNS)
    .failure_dir("none")
    .check();
}

#[derive(Clone, Copy, Debug)]
enum ViewStateAction {
    SetSort(SortKey, bool),
    SetGroup(GroupKey),
    SetFilter(u8),
    MoveCursor(isize, CursorMove),
    SelectRangeToVisible(usize),
    ApplyFreshListing { bump_inode: bool, with_error: bool },
    ApplyPendingSelection(usize),
}

fn gen_sort_key() -> Gen<SortKey> {
    gens::one_of([
        gens::constant(SortKey::Name),
        gens::constant(SortKey::Size),
        gens::constant(SortKey::Modified),
        gens::constant(SortKey::Type),
    ])
}

fn gen_group_key() -> Gen<GroupKey> {
    gens::one_of([
        gens::constant(GroupKey::None),
        gens::constant(GroupKey::Type),
        gens::constant(GroupKey::Modified),
    ])
}

fn gen_view_state_action() -> Gen<ViewStateAction> {
    gens::one_of([
        gens::tuple((gen_sort_key(), gens::bool())).map(|(k, d)| ViewStateAction::SetSort(k, d)),
        gen_group_key().map(ViewStateAction::SetGroup),
        gens::u8_range(0..=3).map(ViewStateAction::SetFilter),
        gens::tuple((gens::i64_range(-3..=3), gen_cursor_move()))
            .map(|(delta, how)| ViewStateAction::MoveCursor(delta as isize, how)),
        gens::usize_range(0..=4).map(ViewStateAction::SelectRangeToVisible),
        gens::tuple((gens::bool(), gens::bool())).map(|(bump_inode, with_error)| {
            ViewStateAction::ApplyFreshListing {
                bump_inode,
                with_error,
            }
        }),
        gens::usize_range(0..=4).map(ViewStateAction::ApplyPendingSelection),
    ])
}

#[test]
fn pbt_pane_sort_group_filter_and_listing_stamps() {
    property(
        gens::vec(gen_view_state_action(), 1..=VIEW_MAX_STEPS),
        |cx, actions| {
            let config = Config::default();
            let loc = folder_location(0);
            let mut pane = Pane::new(11, loc.clone(), &config);
            let mut inode_epoch = 0u64;
            pane.apply_listing(synthetic_listing(&loc), Default::default(), &config);
            let tracked_dir = PathBuf::from("/v/a");
            pane.folder_sizes
                .insert(tracked_dir.clone(), (Some(100), Some(3)));
            assert_pane_invariants(&pane, 0);

            for (step_idx, action) in actions.into_iter().enumerate() {
                let step = step_idx + 1;
                match action {
                    ViewStateAction::SetSort(key, descending) => {
                        cx.collect("set-sort");
                        pane.sort.key = key;
                        pane.sort.descending = descending;
                        pane.rebuild_rows();
                    }
                    ViewStateAction::SetGroup(group) => {
                        cx.collect("set-group");
                        pane.group = group;
                        pane.rebuild_rows();
                        for pair in pane.shown.rows.windows(2) {
                            if let (Row::Group(_), Row::Group(_)) = (&pair[0], &pair[1]) {
                                prop_assert!(false, "step {step}: consecutive empty group header");
                            }
                        }
                        if let Some(Row::Group(_)) = pane.shown.rows.last() {
                            prop_assert!(false, "step {step}: trailing empty group header");
                        }
                    }
                    ViewStateAction::SetFilter(choice) => {
                        cx.collect("set-filter");
                        pane.filter = match choice {
                            0 => None,
                            1 => Some("a".into()),
                            2 => Some(".txt".into()),
                            _ => Some("zzz".into()),
                        };
                        pane.rebuild_rows();
                        if let Some(needle) = &pane.filter {
                            let lower = needle.to_lowercase();
                            for entry in pane.visible_entries() {
                                prop_assert!(entry.name.to_lowercase().contains(&lower));
                            }
                        }
                    }
                    ViewStateAction::MoveCursor(delta, how) => {
                        cx.collect("view-move-cursor");
                        pane.move_cursor(delta, how);
                    }
                    ViewStateAction::SelectRangeToVisible(pick) => {
                        let visible: Vec<PathBuf> =
                            pane.visible_entries().map(|e| e.path()).collect();
                        if !visible.is_empty() {
                            cx.collect("select-range");
                            let target = visible[pick % visible.len()].clone();
                            let before_anchor = pane.anchor.clone();
                            pane.select_range_to(target.clone());
                            prop_assert_eq!(pane.cursor.as_ref(), Some(&target));
                            prop_assert!(pane.selection.contains(&target));
                            if let Some(anchor) = before_anchor
                                && visible.contains(&anchor)
                            {
                                prop_assert_eq!(pane.anchor.as_ref(), Some(&anchor));
                                let a = visible.iter().position(|p| p == &anchor).unwrap();
                                let b = visible.iter().position(|p| p == &target).unwrap();
                                for path in &visible[a.min(b)..=a.max(b)] {
                                    prop_assert!(
                                        pane.selection.contains(path),
                                        "step {step}: range selection missed {path:?}"
                                    );
                                }
                            }
                        }
                    }
                    ViewStateAction::ApplyFreshListing {
                        bump_inode,
                        with_error,
                    } => {
                        cx.collect("fresh-listing");
                        let had_cached_size = pane.folder_sizes.contains_key(&tracked_dir);
                        if bump_inode {
                            inode_epoch += 1;
                        }
                        let mut entries = folder_entries(&loc);
                        for entry in &mut entries {
                            entry.inode += inode_epoch * 100;
                        }
                        let error = with_error.then(|| "permission denied".to_owned());
                        pane.apply_listing(
                            Listing {
                                location: loc.clone(),
                                entries: Arc::new(entries.into()),
                                error: error.clone(),
                            },
                            Default::default(),
                            &config,
                        );
                        prop_assert!(!pane.loading);
                        prop_assert_eq!(&pane.error, &error);
                        if had_cached_size && bump_inode {
                            prop_assert!(!pane.folder_sizes.contains_key(&tracked_dir));
                        } else if had_cached_size && !bump_inode {
                            prop_assert!(pane.folder_sizes.contains_key(&tracked_dir));
                        }
                        if !pane.folder_sizes.contains_key(&tracked_dir) {
                            pane.folder_sizes
                                .insert(tracked_dir.clone(), (Some(100), Some(3)));
                        }
                    }
                    ViewStateAction::ApplyPendingSelection(pick) => {
                        cx.collect("pending-selection");
                        let mut entries = folder_entries(&loc);
                        for entry in &mut entries {
                            entry.inode += inode_epoch * 100;
                        }
                        let needle = pane.filter.as_ref().map(|f| f.to_lowercase());
                        let matching: Vec<_> = entries
                            .iter()
                            .filter(|entry| {
                                needle
                                    .as_ref()
                                    .is_none_or(|needle| entry.name.to_lowercase().contains(needle))
                            })
                            .map(|entry| entry.path())
                            .collect();
                        let target =
                            (!matching.is_empty()).then(|| matching[pick % matching.len()].clone());
                        pane.pending_selection = target.iter().cloned().collect();
                        pane.apply_listing(
                            Listing {
                                location: loc.clone(),
                                entries: Arc::new(entries.into()),
                                error: None,
                            },
                            Default::default(),
                            &config,
                        );
                        prop_assert!(pane.pending_selection.is_empty());
                        if let Some(target) = target {
                            prop_assert_eq!(pane.cursor.as_ref(), Some(&target));
                            prop_assert_eq!(pane.anchor.as_ref(), Some(&target));
                            prop_assert!(pane.selection.contains(&target));
                        } else {
                            prop_assert!(pane.cursor.is_none());
                            prop_assert!(pane.anchor.is_none());
                            prop_assert!(pane.selection.is_empty());
                        }
                    }
                }
                assert_pane_invariants(&pane, step);
            }
        },
    )
    .id("browser-pane-sort-group-filter-stamps")
    .seed(VIEW_SEED)
    .runs(VIEW_RUNS)
    .failure_dir("none")
    .check();
}
