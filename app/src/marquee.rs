use std::cell::Cell;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;

use rune::{El, Tx, el};
use rune_kit::Kit;
use rune_kit::sortable::{AutoScrollConfig, compute_auto_scroll_axis};

use crate::browser::{GRID_PAD, GRID_ROW_GAP, GridLayout, GridRows, LIST_INSET};
use crate::selection::Selection;
use crate::state::{FocusArea, Pane, Row, Ui};

const THRESHOLD: f32 = 4.0;
const BORDER: f32 = 1.0;
const MAX_STEP_SECS: f32 = 0.05;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Replace,
    Extend,
    Toggle,
}

#[derive(Clone, Debug)]
pub struct Marquee {
    pane: u64,
    from: [f32; 2],
    to: [f32; 2],
    base: Selection,
    base_cursor: Option<PathBuf>,
    base_anchor: Option<PathBuf>,
    mode: Mode,
    active: bool,
    view: Option<View>,
    tick: Option<f64>,
}

impl Marquee {
    pub fn active_in(&self, pane_id: u64) -> bool {
        self.active && self.pane == pane_id
    }

    fn rect(&self) -> [f32; 4] {
        [
            self.from[0].min(self.to[0]),
            self.from[1].min(self.to[1]),
            (self.from[0] - self.to[0]).abs(),
            (self.from[1] - self.to[1]).abs(),
        ]
    }
}

#[derive(Clone, Copy)]
pub enum Layout {
    List { width: f32, row_height: f32 },
    Grid(GridLayout),
    Column { width: f32, row_height: f32 },
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct View {
    left: f32,
    top: f32,
    width: f32,
    height: f32,
    offset: f32,
    max: f32,
}

impl View {
    fn new([left, top, width, height]: [f32; 4], offset: f32, max: f32) -> Option<View> {
        (height > 0.0).then_some(View {
            left,
            top,
            width,
            height,
            offset,
            max,
        })
    }

    fn point(&self, window: [f32; 2]) -> [f32; 2] {
        [window[0] - self.left, window[1] - self.top + self.offset]
    }

    fn clamp(&self, point: [f32; 2]) -> [f32; 2] {
        [
            point[0].clamp(0.0, self.width),
            point[1].clamp(self.offset, self.offset + self.height),
        ]
    }

    fn step(&self, pointer_y: f32, dt: f32) -> Option<f32> {
        compute_auto_scroll_axis(
            &AutoScrollConfig::default(),
            pointer_y,
            self.top,
            self.height,
            self.offset,
            self.max,
            dt,
        )
        .map(|step| step.next_offset)
    }

    fn engaged(&self, pointer_y: f32) -> bool {
        rune_kit::sortable::can_auto_scroll_axis(
            &AutoScrollConfig::default(),
            pointer_y,
            self.top,
            self.height,
            self.offset,
            self.max,
        )
    }
}

fn elapsed(last: Option<f64>, now: f64) -> f32 {
    last.map_or(0.0, |last| ((now - last) as f32).clamp(0.0, MAX_STEP_SECS))
}

#[allow(clippy::too_many_arguments)]
pub fn attach(
    scroll: El,
    rows: El,
    s: &Ui,
    k: &Kit,
    pane_id: u64,
    scroll_key: String,
    layout: Layout,
    viewport_h: f32,
) -> El {
    scroll.child(overlay(s, pane_id, k)).child(gesture(
        rows.min_h(viewport_h),
        pane_id,
        scroll_key,
        layout,
        true,
    ))
}

fn read_view(tx: &mut Tx, scroll_key: &str, f: impl FnOnce(&mut Ui, View, &mut Tx) + 'static) {
    let rect = Rc::new(Cell::new(None));
    let seen = rect.clone();
    tx.read_layout(scroll_key.to_owned(), move |_: &mut Ui, rect, _| {
        seen.set(rect);
    });
    tx.read_scroll_offset(scroll_key.to_owned(), move |s: &mut Ui, pos, tx| {
        let view = rect
            .get()
            .zip(pos)
            .and_then(|(rect, pos)| View::new(rect, pos.offset[1], pos.max[1]));
        if let Some(view) = view {
            f(s, view, tx);
        }
    });
}

pub fn from_row(row: El, pane_id: u64, scroll_key: String, layout: Layout) -> El {
    gesture(row, pane_id, scroll_key, layout, false).touch_drag_axis(true)
}

fn gesture(area: El, pane_id: u64, scroll_key: String, layout: Layout, press_clears: bool) -> El {
    area.on_drag(move |s: &mut Ui, d, tx| match d.phase {
        rune::Phase::Down => {
            s.focus_pane_id(pane_id);
            let mods = d.press_mods();
            let mode = if mods.ctrl || mods.cmd {
                Mode::Toggle
            } else if mods.shift {
                Mode::Extend
            } else {
                Mode::Replace
            };
            let (base, base_cursor, base_anchor) = s
                .find_pane(pane_id)
                .map(|pane| {
                    (
                        pane.selection.clone(),
                        pane.cursor.clone(),
                        pane.anchor.clone(),
                    )
                })
                .unwrap_or_default();
            s.focus = FocusArea::View;
            s.marquee = Some(Marquee {
                pane: pane_id,
                from: [0.0; 2],
                to: [0.0; 2],
                base,
                base_cursor,
                base_anchor,
                mode,
                active: false,
                view: None,
                tick: None,
            });
            let press = d.window_point();
            read_view(tx, &scroll_key, move |s, view, _| {
                if let Some(marquee) = s.marquee.as_mut() {
                    marquee.from = view.point(press);
                    marquee.to = marquee.from;
                    marquee.view = Some(view);
                }
            });
        }
        rune::Phase::Move => {
            let Some(marquee) = s.marquee.as_mut() else {
                return;
            };
            if !marquee.active && d.dx.hypot(d.dy) < THRESHOLD {
                return;
            }
            marquee.active = true;
            let window = d.window_point();
            if marquee.view.is_some_and(|view| view.engaged(window[1])) {
                tx.drag_repeat_after(AutoScrollConfig::default().interval);
            }
            let now = tx.clock();
            let key = scroll_key.clone();
            read_view(tx, &scroll_key, move |s, view, tx| {
                follow(s, view, window, now, key, layout, tx);
            });
        }
        rune::Phase::Up => {
            let Some(marquee) = s.marquee.take() else {
                return;
            };
            let Some(pane) = s.find_pane_mut(pane_id) else {
                return;
            };
            if d.cancelled() {
                pane.selection = marquee.base;
                pane.selection.rebase(&pane.entries);
                pane.selection.drop_missing();
                pane.cursor = marquee.base_cursor;
                pane.anchor = marquee.base_anchor;
                pane.retain_shown();
            } else if press_clears && !marquee.active && marquee.mode == Mode::Replace {
                pane.clear_selection();
            }
            s.update_window_info();
        }
    })
}

fn follow(
    s: &mut Ui,
    view: View,
    window: [f32; 2],
    now: f64,
    scroll_key: String,
    layout: Layout,
    tx: &mut Tx,
) {
    let Some(marquee) = s.marquee.as_mut() else {
        return;
    };
    marquee.view = Some(view);
    marquee.to = view.clamp(view.point(window));
    if view.engaged(window[1]) {
        if let Some(next) = view.step(window[1], elapsed(marquee.tick, now)) {
            tx.scroll_to_y(scroll_key, next);
        }
        marquee.tick = Some(now);
    } else {
        marquee.tick = None;
    }
    let marquee = marquee.clone();
    if let Some(pane) = s.find_pane_mut(marquee.pane).filter(|pane| !pane.single) {
        select(pane, &marquee, layout);
    }
}

fn overlay(s: &Ui, pane_id: u64, k: &Kit) -> El {
    let shown = s
        .marquee
        .as_ref()
        .filter(|m| m.pane == pane_id && m.active)
        .filter(|_| s.find_pane(pane_id).is_some_and(|pane| !pane.single))
        .map(Marquee::rect);
    let Some([x, y, w, h]) = shown else {
        return el().key("marquee-idle");
    };
    el().key("marquee")
        .paint_order(1)
        .absolute(x, y)
        .size(w.max(BORDER), h.max(BORDER))
        .fill(k.selection())
        .border(BORDER, k.c.border_focus)
        .radius(k.radius.sm)
}

fn select(pane: &mut Pane, marquee: &Marquee, layout: Layout) {
    let rect = marquee.rect();
    let mut hits = Vec::new();
    items_within(pane, layout, rect, |index, item| {
        if overlaps(rect, item) {
            hits.push((index, item));
        }
    });
    let nearest = |point: [f32; 2]| {
        hits.iter()
            .min_by(|a, b| distance(a.1, point).total_cmp(&distance(b.1, point)))
            .and_then(|(index, _)| pane.entries.get(*index))
            .map(|e| e.path())
    };
    let anchor = nearest(marquee.from);
    let cursor = nearest(marquee.to);
    let mut selection = match marquee.mode {
        Mode::Replace => Selection::on(&pane.entries),
        Mode::Extend | Mode::Toggle => {
            let mut base = marquee.base.clone();
            base.rebase(&pane.entries);
            base
        }
    };
    for (index, _) in &hits {
        if marquee.mode == Mode::Toggle && selection.has(*index) {
            selection.unmark(*index);
        } else {
            selection.mark(*index);
        }
    }
    if anchor.is_some() {
        pane.anchor = anchor;
    }
    if cursor.is_some() {
        pane.cursor = cursor;
    }
    if !pane.selection.based_on(&pane.entries) || pane.selection != selection {
        pane.selection = selection;
    }
}

fn items_within(pane: &Pane, layout: Layout, rect: [f32; 4], mut f: impl FnMut(usize, [f32; 4])) {
    let (top, bottom) = (rect[1], rect[1] + rect[3]);
    let mut rows = |range: Range<usize>, tile: &dyn Fn(usize) -> [f32; 4]| {
        for (column, row) in pane.shown.rows[range].iter().enumerate() {
            if let Row::Entry(index) = row {
                f(*index, tile(column));
            }
        }
    };
    match layout {
        Layout::List { width, row_height } => {
            let width = (width - LIST_INSET * 2.0).max(0.0);
            GridRows::new(pane, 1).between(top, bottom, LIST_INSET, row_height, |range, y| {
                rows(range, &|_| [LIST_INSET, y, width, row_height]);
            });
        }
        Layout::Column { width, row_height } => {
            let width = (width - LIST_INSET * 2.0).max(0.0);
            let first = (top / row_height).floor().max(0.0) as usize;
            let last = (bottom / row_height).ceil().max(0.0) as usize;
            let order = &pane.shown.order;
            for (place, index) in order.iter().enumerate().take(last).skip(first) {
                f(
                    *index,
                    [LIST_INSET, place as f32 * row_height, width, row_height],
                );
            }
        }
        Layout::Grid(grid) => {
            let start = if pane.shown.headers() > 0 {
                0.0
            } else {
                GRID_PAD
            };
            let row_height = grid.tile_h + GRID_ROW_GAP;
            GridRows::new(pane, grid.columns).between(
                top,
                bottom,
                start,
                row_height,
                |range, y| {
                    rows(range, &|column| {
                        let x = GRID_PAD
                            + column as f32 * grid.cell_w
                            + (grid.cell_w - grid.tile_w) / 2.0;
                        [x, y, grid.tile_w, grid.tile_h]
                    });
                },
            );
        }
    }
}

fn overlaps(a: [f32; 4], b: [f32; 4]) -> bool {
    a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3]
}

fn distance(rect: [f32; 4], point: [f32; 2]) -> f32 {
    let dx = (rect[0] - point[0])
        .max(point[0] - rect[0] - rect[2])
        .max(0.0);
    let dy = (rect[1] - point[1])
        .max(point[1] - rect[1] - rect[3])
        .max(0.0);
    dx.hypot(dy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::GROUP_HEADER_HEIGHT;
    use std::sync::Arc;
    use tally_core::arrange::Arrangement;
    use tally_core::config::Config;
    use tally_core::entry::{Entry, GroupKey};
    use tally_core::location::Location;

    const ROW: f32 = 28.0;
    const WIDTH: f32 = 600.0;
    const VIEWPORT: [f32; 4] = [0.0, 100.0, WIDTH, 400.0];

    fn pane(count: usize) -> Pane {
        let mut pane = Pane::new(1, Location::local("/nowhere"), &Config::default());
        let entries: Vec<_> = (0..count)
            .map(|i| Entry::from_path(format!("/nowhere/marquee-{i:04}"), false))
            .collect();
        pane.entries = Arc::new(entries.into());
        arrange(&mut pane, (0..count).map(Row::Entry).collect());
        pane
    }

    fn arrange(pane: &mut Pane, rows: Vec<Row>) {
        let order = rows
            .iter()
            .filter_map(|row| match row {
                Row::Entry(i) => Some(*i),
                Row::Group(_) => None,
            })
            .collect();
        pane.shown = Arc::new(Arrangement::of(&pane.entries, order, rows));
    }

    fn marquee(from: [f32; 2], to: [f32; 2], mode: Mode, base: &Selection) -> Marquee {
        Marquee {
            pane: 1,
            from,
            to,
            base: base.clone(),
            base_cursor: None,
            base_anchor: None,
            mode,
            active: true,
            view: None,
            tick: None,
        }
    }

    fn names(pane: &Pane) -> Vec<usize> {
        pane.selection
            .iter()
            .map(|p| {
                p.to_string_lossy()
                    .rsplit('-')
                    .next()
                    .and_then(|n| n.parse().ok())
                    .expect("fixture name")
            })
            .collect()
    }

    fn index_of(pane: &Pane, path: &Option<PathBuf>) -> usize {
        pane.entries
            .iter()
            .position(|e| path.as_ref().is_some_and(|path| e.is_at(path)))
            .expect("path in pane")
    }

    fn view(offset: f32, content_h: f32) -> View {
        View::new(VIEWPORT, offset, (content_h - VIEWPORT[3]).max(0.0)).expect("view")
    }

    #[test]
    fn points_follow_the_scroll_position() {
        let v = view(2000.0, 14_000.0);
        assert_eq!(v.point([10.0, 300.0]), [10.0, 2200.0]);
        assert_eq!(v.clamp([-5.0, 0.0]), [0.0, 2000.0]);
        assert_eq!(v.clamp([WIDTH + 40.0, 9000.0]), [WIDTH, 2400.0]);
        assert_eq!(View::new([0.0, 0.0, 10.0, 0.0], 0.0, 0.0), None);
    }

    #[test]
    fn centre_of_viewport_never_scrolls() {
        let v = view(500.0, 14_000.0);
        let centre = VIEWPORT[1] + VIEWPORT[3] / 2.0;
        assert!(!v.engaged(centre));
        assert_eq!(v.step(centre, 0.016), None);
    }

    #[test]
    fn speed_grows_with_distance_into_and_past_the_edge() {
        let v = view(500.0, 14_000.0);
        let bottom = VIEWPORT[1] + VIEWPORT[3];
        let travel = |y: f32| v.step(y, 0.016).expect("scrolls") - v.offset;
        let shallow = travel(bottom - 40.0);
        let deep = travel(bottom - 10.0);
        let edge = travel(bottom);
        let past = travel(bottom + 200.0);
        assert!(
            0.0 < shallow && shallow < deep && deep < edge,
            "{shallow} {deep} {edge}"
        );
        assert_eq!(edge, past);
        let up = v.step(VIEWPORT[1] - 200.0, 0.016).expect("scrolls up") - v.offset;
        assert_eq!(up, -past);
    }

    #[test]
    fn edges_stop_at_scroll_limits() {
        let top = view(0.0, 14_000.0);
        assert!(!top.engaged(VIEWPORT[1] - 50.0));
        assert!(top.engaged(VIEWPORT[1] + VIEWPORT[3] + 50.0));
        let end = view(14_000.0 - VIEWPORT[3], 14_000.0);
        assert!(!end.engaged(VIEWPORT[1] + VIEWPORT[3] + 50.0));
        let short = view(0.0, VIEWPORT[3]);
        assert!(!short.engaged(VIEWPORT[1] + VIEWPORT[3] + 50.0));
    }

    #[test]
    fn late_frames_never_jump_far() {
        assert_eq!(elapsed(None, 3.0), 0.0);
        assert_eq!(elapsed(Some(1.0), 3.0), MAX_STEP_SECS);
        assert!((elapsed(Some(1.0), 1.016) - 0.016).abs() < 1e-4);
    }

    #[test]
    fn list_selection_reaches_rows_that_started_offscreen() {
        let mut p = pane(500);
        let layout = Layout::List {
            width: WIDTH,
            row_height: ROW,
        };
        let from = [20.0, LIST_INSET + ROW * 2.0 + 4.0];
        let to = view(3000.0, 14_000.0).clamp([20.0, 3000.0 + VIEWPORT[3] + 300.0]);
        select(
            &mut p,
            &marquee(from, to, Mode::Replace, &Selection::default()),
            layout,
        );
        let last = ((to[1] - LIST_INSET) / ROW) as usize;
        assert_eq!(names(&p), (2..=last).collect::<Vec<_>>());
        assert!(last > 100);
        assert_eq!(index_of(&p, &p.anchor), 2);
        assert_eq!(index_of(&p, &p.cursor), last);
    }

    #[test]
    fn upward_drag_keeps_the_cursor_at_the_pointer() {
        let mut p = pane(500);
        let layout = Layout::List {
            width: WIDTH,
            row_height: ROW,
        };
        let from = [20.0, LIST_INSET + ROW * 300.0 + 4.0];
        let to = [20.0, LIST_INSET + ROW * 40.0 + 4.0];
        select(
            &mut p,
            &marquee(from, to, Mode::Replace, &Selection::default()),
            layout,
        );
        assert_eq!(names(&p), (40..=300).collect::<Vec<_>>());
        assert_eq!(index_of(&p, &p.cursor), 40);
        assert_eq!(index_of(&p, &p.anchor), 300);
    }

    #[test]
    fn grouped_list_headers_shift_rows_and_are_never_selected() {
        let mut p = pane(6);
        let rows = vec![
            Row::Group("A".into()),
            Row::Entry(0),
            Row::Entry(1),
            Row::Group("B".into()),
            Row::Entry(2),
            Row::Entry(3),
            Row::Group("C".into()),
            Row::Entry(4),
            Row::Entry(5),
        ];
        arrange(&mut p, rows);
        let layout = Layout::List {
            width: WIDTH,
            row_height: ROW,
        };
        let header_b = LIST_INSET + GROUP_HEADER_HEIGHT + ROW * 2.0;
        let from = [20.0, header_b + 2.0];
        let to = [20.0, header_b + GROUP_HEADER_HEIGHT + ROW * 2.0 + 2.0];
        select(
            &mut p,
            &marquee(from, to, Mode::Replace, &Selection::default()),
            layout,
        );
        assert_eq!(names(&p), vec![2, 3]);
    }

    #[test]
    fn extend_and_toggle_build_on_the_base_selection() {
        let mut p = pane(50);
        let layout = Layout::List {
            width: WIDTH,
            row_height: ROW,
        };
        p.selection = [0, 5].iter().map(|i| p.entries[*i].path()).collect();
        let base = p.selection.clone();
        let from = [20.0, LIST_INSET + ROW * 4.0 + 4.0];
        let to = [20.0, LIST_INSET + ROW * 6.0 + 4.0];
        select(&mut p, &marquee(from, to, Mode::Extend, &base), layout);
        assert_eq!(names(&p), vec![0, 4, 5, 6]);
        p.selection = base.clone();
        select(&mut p, &marquee(from, to, Mode::Toggle, &base), layout);
        assert_eq!(names(&p), vec![0, 4, 6]);
    }

    #[test]
    fn grouped_grid_selects_tiles_below_the_first_screen() {
        let mut p = pane(40);
        p.group = GroupKey::Type;
        let mut rows = vec![Row::Group("A".into())];
        rows.extend((0..10).map(Row::Entry));
        rows.push(Row::Group("B".into()));
        rows.extend((10..40).map(Row::Entry));
        arrange(&mut p, rows);
        let grid = GridLayout {
            columns: 4,
            tile_w: 96.0,
            tile_h: 120.0,
            cell_w: 120.0,
        };
        let row = grid.tile_h + GRID_ROW_GAP;
        let group_b = GROUP_HEADER_HEIGHT + row * 3.0;
        let tiles_b = group_b + GROUP_HEADER_HEIGHT;
        let from = [2.0, tiles_b + row * 4.0 + 10.0];
        let to = [WIDTH, group_b + 4.0];
        select(
            &mut p,
            &marquee(from, to, Mode::Replace, &Selection::default()),
            Layout::Grid(grid),
        );
        assert_eq!(names(&p), (10..30).collect::<Vec<_>>());
        assert_eq!(index_of(&p, &p.anchor), 26);
        assert_eq!(index_of(&p, &p.cursor), 13);
    }

    #[test]
    fn column_selection_follows_sorted_order_without_inset_top() {
        let mut p = pane(300);
        arrange(&mut p, (0..300).rev().map(Row::Entry).collect());
        let layout = Layout::Column {
            width: 240.0,
            row_height: ROW,
        };
        let from = [10.0, ROW * 1.0 + 2.0];
        let to = [10.0, ROW * 200.0 + 2.0];
        select(
            &mut p,
            &marquee(from, to, Mode::Replace, &Selection::default()),
            layout,
        );
        assert_eq!(names(&p), (99..=298).collect::<Vec<_>>());
        assert_eq!(index_of(&p, &p.anchor), 298);
        assert_eq!(index_of(&p, &p.cursor), 99);
    }
}

#[cfg(test)]
mod runtime_tests {
    use rune::{Env, Key, KeyEvent, Mods, Runtime};
    use tally_core::config::{Config, Density, ViewMode};
    use tally_core::entry::GroupKey;
    use tally_core::location::Location;

    use crate::browser::{GRID_PAD, GROUP_HEADER_HEIGHT, LIST_INSET};
    use crate::state::Ui;

    const SIZE: (f32, f32) = (1280.0, 800.0);
    const FRAME: f64 = 1.0 / 60.0;

    fn runtime(dir: &tempfile::TempDir, view: ViewMode) -> Runtime<Ui> {
        for n in 0..500 {
            std::fs::write(dir.path().join(format!("file-{n:03}.txt")), b"").unwrap();
        }
        let mut ui = Ui::new(Some(Location::local(dir.path().to_path_buf())), None);
        ui.window_size = [SIZE.0, SIZE.1];
        ui.last_frame_size = [SIZE.0, SIZE.1];
        let config = ui.services.config();
        let listing = tally_core::listing::list(&ui.pane().location, Default::default());
        let pane = ui.pane_mut();
        pane.view = view;
        pane.apply_listing(listing, Default::default(), &config);
        pane.clear_selection();
        let mut rt = Runtime::new(ui, crate::view::view, SIZE, Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(FRAME);
        rt
    }

    fn scroll_key(rt: &Runtime<Ui>) -> String {
        let pane = rt.state.pane();
        if pane.layout() == ViewMode::Miller {
            format!("miller-{}-{}-scroll", pane.id, pane.miller_active)
        } else {
            format!("{}-scroll", pane.scroll_key_for())
        }
    }

    fn viewport(rt: &Runtime<Ui>) -> [f32; 4] {
        let key = scroll_key(rt);
        rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key.as_str()))
            .map(|e| e.rect)
            .expect("scroll viewport")
    }

    fn position(rt: &Runtime<Ui>, path: &Option<std::path::PathBuf>) -> usize {
        let pane = rt.state.pane();
        pane.shown
            .order
            .iter()
            .position(|i| {
                path.as_ref()
                    .is_some_and(|path| pane.entries[*i].is_at(path))
            })
            .expect("cursor in listing")
    }

    fn hold(rt: &mut Runtime<Ui>, secs: f64) {
        for _ in 0..(secs / FRAME).ceil() as usize {
            rt.frame(FRAME);
        }
    }

    fn drag_past_bottom(rt: &mut Runtime<Ui>) -> [f32; 4] {
        let [x, y, w, h] = viewport(rt);
        rt.pointer_move(x + 6.0, y + 6.0);
        rt.pointer_down(x + 6.0, y + 6.0);
        rt.frame(FRAME);
        rt.pointer_move(x + 40.0, y + 60.0);
        rt.frame(FRAME);
        rt.pointer_move(x + w / 2.0, y + h / 2.0);
        rt.frame(FRAME);
        let before = rt.state.pane().selection.len();
        hold(rt, 0.5);
        assert_eq!(
            rt.state.pane().selection.len(),
            before,
            "the centre of the view never scrolls"
        );
        rt.pointer_move(x + w / 2.0, y + h + 40.0);
        hold(rt, 2.0);
        [x, y, w, h]
    }

    #[test]
    fn a_refresh_keeps_the_scroll_position() {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = runtime(&dir, ViewMode::List);
        rt.poll = Some(crate::runtime::poll);
        rt.update(|s, _| s.reload_current());
        settle(&mut rt);
        let [x, y, w, h] = viewport(&rt);
        rt.wheel(x + w / 2.0, y + h / 2.0, -400.0);
        hold(&mut rt, 0.5);
        let names = |rt: &Runtime<Ui>| -> Vec<_> {
            rt.elements()
                .into_iter()
                .filter(|e| e.role == "option" && e.rect[1] >= y && e.rect[1] < y + h)
                .filter_map(|e| Some((e.label?, e.rect[1].to_bits())))
                .collect()
        };
        let before = names(&rt);
        assert!(!before.is_empty());
        rt.update(|s, _| s.reload_current());
        settle(&mut rt);
        hold(&mut rt, 0.5);
        assert_eq!(names(&rt), before);
    }

    fn settle(rt: &mut Runtime<Ui>) {
        crate::patience::wait_shown("the listing", || {
            rt.frame(FRAME);
            !rt.state.pane().loading && rt.state.services.quiet(rt.state.id)
        });
    }

    fn content_height(rt: &Runtime<Ui>) -> f64 {
        let (_, max) = rt.scroll_max_f64(&scroll_key(rt)).expect("scrolls");
        max + f64::from(viewport(rt)[3])
    }

    fn assert_marquee_takes_the_items_under_it(rt: &mut Runtime<Ui>, height: f32) {
        let [x, y, w, h] = viewport(rt);
        let (top, bottom) = (y + h * 0.25, y + h * 0.75);
        let gutter = x + w - LIST_INSET / 2.0;
        rt.pointer_move(gutter, top);
        rt.pointer_down(gutter, top);
        rt.frame(FRAME);
        rt.pointer_move(x + w / 2.0, bottom);
        rt.frame(FRAME);
        let mut under: Vec<String> = rt
            .elements()
            .into_iter()
            .filter(|e| e.role == "option" && e.rect[0] >= x && e.rect[0] < x + w)
            .filter(|e| e.rect[0] < gutter && e.rect[0] + e.rect[2] > x + w / 2.0)
            .filter(|e| e.rect[1] < bottom && e.rect[1] + height > top)
            .filter_map(|e| e.label)
            .collect();
        under.sort();
        let pane = rt.state.pane();
        let mut selected: Vec<String> = pane
            .selected_entries()
            .iter()
            .map(|e| e.name.to_string())
            .collect();
        selected.sort();
        assert_eq!(selected, under);
        let drawn = rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref().is_some_and(|key| key.ends_with("marquee")))
            .map(|e| e.rect)
            .expect("marquee drawn");
        let expected = [x + w / 2.0, top, gutter - (x + w / 2.0), bottom - top];
        assert!(
            drawn.iter().zip(expected).all(|(a, b)| (a - b).abs() < 1.0),
            "{drawn:?} {expected:?}"
        );
        rt.pointer_up(x + w / 2.0, bottom);
        rt.frame(FRAME);
        rt.update(|s, _| s.pane_mut().clear_selection());
        rt.frame(FRAME);
    }

    #[test]
    fn a_marquee_is_what_describe_reports() {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = runtime(&dir, ViewMode::List);
        let reported = |rt: &Runtime<Ui>| {
            let window = rt.state.services.registry.get(rt.state.id);
            window.map_or(0, |window| {
                window.definition.tabs[0].panes[0].selection.len()
            })
        };
        let [x, y, w, h] = viewport(&rt);
        let gutter = x + w - LIST_INSET / 2.0;
        rt.pointer_move(gutter, y + h * 0.25);
        rt.pointer_down(gutter, y + h * 0.25);
        rt.frame(FRAME);
        rt.pointer_move(x + w / 2.0, y + h * 0.75);
        rt.frame(FRAME);
        rt.pointer_up(x + w / 2.0, y + h * 0.75);
        rt.frame(FRAME);
        let picked = rt.state.pane().selection.len();
        assert!(picked > 1);
        assert_eq!(reported(&rt), picked);
    }

    #[test]
    fn a_drag_from_the_empty_part_of_a_row_draws_a_box() {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = runtime(&dir, ViewMode::List);
        let [x, _, w, _] = viewport(&rt);
        rt.set_os_drag(true);
        let row = |rt: &Runtime<Ui>, name: &str| {
            rt.elements()
                .into_iter()
                .find(|e| e.role == "option" && e.label.as_deref() == Some(name))
                .map(|e| e.rect)
                .expect("row")
        };
        let blank = x + w * 0.45;
        let drag = |rt: &mut Runtime<Ui>, from: [f32; 2], to: [f32; 2]| {
            rt.pointer_move(from[0], from[1]);
            rt.pointer_down(from[0], from[1]);
            rt.frame(FRAME);
            rt.pointer_move(to[0], to[1]);
            let carried = rt.take_drag_out().is_some();
            rt.frame(FRAME);
            (carried, rt.state.marquee.is_some())
        };
        let middle = |rect: [f32; 4]| rect[1] + rect[3] / 2.0;
        let (first, last) = (row(&rt, "file-001.txt"), row(&rt, "file-004.txt"));
        let held = drag(&mut rt, [blank, middle(first)], [blank + 9.0, middle(last)]);
        assert_eq!(held, (false, true));
        rt.pointer_up(blank + 9.0, middle(last));
        rt.frame(FRAME);
        assert_eq!(rt.state.pane().selection.len(), 4);
        hold(&mut rt, 1.0);

        let held = drag(&mut rt, [blank, middle(first)], [blank + 9.0, middle(last)]);
        assert_eq!(held, (true, false));
        rt.pointer_up(blank + 9.0, middle(last));
        hold(&mut rt, 1.0);
        rt.update(|s, _| s.pane_mut().clear_selection());
        rt.frame(FRAME);

        let name = [x + 60.0, middle(first)];
        for spot in [[blank, middle(first)], name] {
            rt.pointer_move(spot[0], spot[1]);
            rt.pointer_down(spot[0], spot[1]);
            rt.pointer_up(spot[0], spot[1]);
            rt.frame(FRAME);
            assert_eq!(rt.state.pane().selection.len(), 1, "{spot:?}");
            rt.update(|s, _| s.pane_mut().clear_selection());
            hold(&mut rt, 1.0);
        }
        let held = drag(&mut rt, name, [name[0], middle(last)]);
        assert_eq!(held, (true, false));
    }

    #[test]
    fn a_finger_swiping_over_rows_still_scrolls() {
        use rune::TouchPhase;
        let dir = tempfile::tempdir().unwrap();
        let mut rt = runtime(&dir, ViewMode::List);
        let [x, y, w, h] = viewport(&rt);
        let (blank, start) = (x + w * 0.45, y + h * 0.8);
        rt.touch(1, TouchPhase::Started, blank, start, 0.0);
        for step in 1..=10u8 {
            let at = f64::from(step) * FRAME;
            let to = start - f32::from(step) * 20.0;
            rt.touch(1, TouchPhase::Moved, blank, to, at);
            rt.frame(FRAME);
        }
        assert!(rt.state.marquee.is_none());
        rt.touch(1, TouchPhase::Ended, blank, start - 200.0, 11.0 * FRAME);
        rt.frame(FRAME);
        assert!(rt.scroll_offset_f64(&scroll_key(&rt)).unwrap().1 > 100.0);
        assert!(rt.state.pane().selection.is_empty());
    }

    #[test]
    fn a_box_started_on_a_row_keeps_growing_past_the_edge() {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = runtime(&dir, ViewMode::List);
        let [x, y, w, h] = viewport(&rt);
        let blank = x + w * 0.45;
        rt.pointer_move(blank, y + 20.0);
        rt.pointer_down(blank, y + 20.0);
        rt.frame(FRAME);
        rt.pointer_move(blank, y + h / 2.0);
        rt.frame(FRAME);
        rt.pointer_move(blank, y + h + 40.0);
        hold(&mut rt, 2.0);
        let early = rt.state.pane().selection.len();
        hold(&mut rt, 2.0);
        let late = rt.state.pane().selection.len();
        assert!(late > early, "{early} {late}");
        rt.pointer_up(blank, y + h + 40.0);
        rt.frame(FRAME);
        assert!(rt.state.marquee.is_none());
        assert_eq!(rt.state.pane().selection.len(), late);
    }

    fn row_heights_follow(view: ViewMode, group: GroupKey, change: fn(&mut Config)) {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = runtime(&dir, view);
        rt.poll = Some(crate::runtime::poll);
        rt.update(|s, _| {
            s.services.update_config(|c| {
                c.views = Default::default();
                c.views.density = Density::Comfortable;
            });
            crate::actions::set_view(s, view);
            crate::actions::set_group(s, group);
        });
        settle(&mut rt);
        let [x, y, w, h] = viewport(&rt);
        for _ in 0..4 {
            rt.wheel(x + w / 2.0, y + h / 2.0, -400.0);
            hold(&mut rt, 0.25);
        }
        let (top, _) = rt
            .elements()
            .into_iter()
            .filter(|e| e.role == "option" && e.rect[0] >= x && e.rect[1] >= y)
            .filter_map(|e| Some((e.label?, e.rect[1])))
            .next()
            .expect("a row on screen");
        rt.update(|s, _| s.services.update_config(change));
        hold(&mut rt, 0.5);
        let config = rt.state.services.config();
        let icon = if view == ViewMode::Miller {
            config.miller_icon_size()
        } else {
            config.list_icon_size()
        };
        let line = crate::browser::row_height(config.views.density, icon);
        let pane = rt.state.pane();
        let insets = if view == ViewMode::Miller {
            0.0
        } else {
            2.0 * LIST_INSET
        };
        let expected = insets
            + pane.shown.order.len() as f32 * line
            + pane.shown.headers() as f32 * GROUP_HEADER_HEIGHT;
        assert_eq!(
            content_height(&rt),
            f64::from(expected),
            "{view:?} {group:?}"
        );
        let moved = rt
            .elements()
            .into_iter()
            .find(|e| e.role == "option" && e.label.as_ref() == Some(&top))
            .map(|e| (e.rect[1] - y).abs());
        assert!(
            moved.is_some_and(|moved| moved < 2.0 * line),
            "{view:?} {group:?} lost {top}"
        );
        assert_marquee_takes_the_items_under_it(&mut rt, line);
    }

    #[test]
    fn off_screen_rows_and_marquee_follow_a_new_row_height() {
        crate::isolated_test::run(
            "marquee::runtime_tests::off_screen_rows_and_marquee_follow_a_new_row_height",
            || {
                let changes: [fn(&mut Config); 2] = [
                    |c| c.views.density = Density::Compact,
                    |c| {
                        c.views.list_icon_size = 48.0;
                        c.views.miller_icon_size = 48.0;
                    },
                ];
                for change in changes {
                    row_heights_follow(ViewMode::List, GroupKey::None, change);
                    row_heights_follow(ViewMode::List, GroupKey::Type, change);
                    row_heights_follow(ViewMode::Miller, GroupKey::None, change);
                }
            },
        );
    }

    #[test]
    fn off_screen_tiles_and_marquee_follow_a_new_icon_size() {
        crate::isolated_test::run(
            "marquee::runtime_tests::off_screen_tiles_and_marquee_follow_a_new_icon_size",
            || {
                const FROM: f32 = 64.0;
                const TO: f32 = 48.0;
                let dir = tempfile::tempdir().unwrap();
                for n in 0..1500 {
                    std::fs::write(dir.path().join(format!("more-{n:04}.txt")), b"").unwrap();
                }
                let mut rt = runtime(&dir, ViewMode::Grid);
                rt.poll = Some(crate::runtime::poll);
                let zoom = |rt: &mut Runtime<Ui>, icon: f32| {
                    rt.update(|s, _| {
                        s.services
                            .update_config(move |c| c.views.grid_icon_size = icon)
                    });
                    hold(rt, 0.5);
                };
                zoom(&mut rt, FROM);
                let [x, y, w, h] = viewport(&rt);
                for _ in 0..4 {
                    rt.wheel(x + w / 2.0, y + h / 2.0, -400.0);
                    hold(&mut rt, 0.25);
                }
                zoom(&mut rt, TO);
                let grid = crate::browser::grid_layout(w, TO, 0);
                let lines = rt.state.pane().shown.order.len().div_ceil(grid.columns);
                let expected = 2.0 * GRID_PAD + lines as f32 * (grid.tile_h + super::GRID_ROW_GAP);
                assert_eq!(content_height(&rt), f64::from(expected));
                assert_marquee_takes_the_items_under_it(&mut rt, grid.tile_h);
            },
        );
    }

    #[test]
    fn marquee_takes_the_items_under_it_deep_in_a_large_folder() {
        crate::isolated_test::run(
            "marquee::runtime_tests::marquee_takes_the_items_under_it_deep_in_a_large_folder",
            || {
                let dir = tempfile::tempdir().unwrap();
                for n in 0..2500 {
                    std::fs::write(dir.path().join(format!("more-{n:04}.txt")), b"").unwrap();
                }
                for view in [ViewMode::List, ViewMode::Grid, ViewMode::Miller] {
                    let mut rt = runtime(&dir, view);
                    rt.poll = Some(crate::runtime::poll);
                    rt.update(|s, _| crate::actions::set_view(s, view));
                    settle(&mut rt);
                    for offset in [4000.0, 8000.0, 13_000.0] {
                        let key = scroll_key(&rt);
                        rt.update(|_, tx| tx.scroll_to_y(key, offset));
                        hold(&mut rt, 0.5);
                        let config = rt.state.services.config();
                        let height = match view {
                            ViewMode::Grid => {
                                crate::browser::grid_layout(
                                    viewport(&rt)[2],
                                    config.views.grid_icon_size,
                                    0,
                                )
                                .tile_h
                            }
                            ViewMode::List => crate::browser::row_height(
                                config.views.density,
                                config.list_icon_size(),
                            ),
                            ViewMode::Miller => crate::browser::row_height(
                                config.views.density,
                                config.miller_icon_size(),
                            ),
                        };
                        assert_marquee_takes_the_items_under_it(&mut rt, height);
                    }
                }
            },
        );
    }

    #[test]
    fn grid_marquee_scrolls_and_selects_past_the_first_screen() {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = runtime(&dir, ViewMode::Grid);
        let shown = {
            let [_, _, _, h] = viewport(&rt);
            let icon = rt.state.services.config().views.grid_icon_size;
            let grid = crate::browser::grid_layout(viewport(&rt)[2], icon, 0);
            let rows = (h / (grid.tile_h + super::GRID_ROW_GAP)).ceil() as usize + 1;
            rows * grid.columns
        };
        let [x, y, w, h] = drag_past_bottom(&mut rt);
        let pane = rt.state.pane();
        assert!(
            pane.selection.len() > shown,
            "{} selected, {shown} fit on screen",
            pane.selection.len()
        );
        assert_eq!(position(&rt, &pane.anchor.clone()), 0);
        assert!(position(&rt, &pane.cursor.clone()) > shown);
        rt.pointer_up(x + w / 2.0, y + h + 40.0);
        rt.frame(FRAME);
        assert!(rt.state.marquee.is_none());
        assert!(rt.state.pane().selection.len() > shown);
    }

    #[test]
    fn escape_restores_the_selection_from_before_the_drag() {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = runtime(&dir, ViewMode::Grid);
        let first = rt.state.pane().entries[rt.state.pane().shown.order[3]]
            .path()
            .clone();
        rt.state.pane_mut().select_only(first.clone());
        let base = rt.state.pane().selection.clone();
        drag_past_bottom(&mut rt);
        assert!(rt.state.pane().selection.len() > 1);
        rt.key(KeyEvent {
            key: Key::Escape,
            mods: Mods::default(),
        });
        rt.frame(FRAME);
        assert!(rt.state.marquee.is_none());
        assert_eq!(rt.state.pane().selection, base);
        assert_eq!(rt.state.pane().cursor.as_ref(), Some(&first));
    }
}
