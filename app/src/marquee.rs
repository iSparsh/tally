use std::collections::BTreeSet;
use std::path::PathBuf;

use rune::{El, el};
use rune_kit::Kit;

use crate::browser::{
    GRID_PAD, GRID_ROW_GAP, GROUP_HEADER_HEIGHT, GridLayout, GridRow, LIST_INSET, build_grid_rows,
};
use crate::state::{FocusArea, Pane, Row, Ui};

const THRESHOLD: f32 = 4.0;
const BORDER: f32 = 1.0;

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
    base: BTreeSet<PathBuf>,
    mode: Mode,
    active: bool,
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
}

pub fn attach(
    scroll: El,
    rows: El,
    s: &Ui,
    k: &Kit,
    pane_id: u64,
    layout: Layout,
    viewport_h: f32,
) -> El {
    scroll
        .child(overlay(s, pane_id, k))
        .child(gesture(rows.min_h(viewport_h), pane_id, layout))
}

fn gesture(rows: El, pane_id: u64, layout: Layout) -> El {
    rows.on_drag(move |s: &mut Ui, d, _| match d.phase {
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
            let base = s
                .find_pane(pane_id)
                .map(|pane| pane.selection.clone())
                .unwrap_or_default();
            s.focus = FocusArea::View;
            s.marquee = Some(Marquee {
                pane: pane_id,
                from: [d.start_x, d.start_y],
                to: [d.x, d.y],
                base,
                mode,
                active: false,
            });
        }
        rune::Phase::Move => {
            let Some(marquee) = s.marquee.as_mut() else {
                return;
            };
            marquee.to = [d.x, d.y];
            if !marquee.active && d.dx.hypot(d.dy) < THRESHOLD {
                return;
            }
            marquee.active = true;
            let marquee = marquee.clone();
            if let Some(pane) = s.find_pane_mut(pane_id) {
                select(pane, &marquee, layout);
            }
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
            } else if !marquee.active && marquee.mode == Mode::Replace {
                pane.clear_selection();
            }
        }
    })
}

fn overlay(s: &Ui, pane_id: u64, k: &Kit) -> El {
    let shown = s
        .marquee
        .as_ref()
        .filter(|m| m.pane == pane_id && m.active)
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
    each_item(pane, layout, |index, item| {
        if overlaps(rect, item) {
            hits.push(index);
        }
    });
    let hits: Vec<PathBuf> = hits
        .into_iter()
        .filter_map(|index| pane.entries.get(index).map(|e| e.path.clone()))
        .collect();
    let mut selection = match marquee.mode {
        Mode::Replace => BTreeSet::new(),
        Mode::Extend | Mode::Toggle => marquee.base.clone(),
    };
    for path in &hits {
        if marquee.mode == Mode::Toggle && marquee.base.contains(path) {
            selection.remove(path);
        } else {
            selection.insert(path.clone());
        }
    }
    if let Some(first) = hits.first() {
        pane.anchor = Some(first.clone());
    }
    if let Some(last) = hits.last() {
        pane.cursor = Some(last.clone());
    }
    pane.selection = selection;
}

fn each_item(pane: &Pane, layout: Layout, mut f: impl FnMut(usize, [f32; 4])) {
    match layout {
        Layout::List { width, row_height } => {
            let mut y = LIST_INSET;
            let x = LIST_INSET;
            let width = (width - LIST_INSET * 2.0).max(0.0);
            for row in &pane.rows {
                match row {
                    Row::Group(_) => y += GROUP_HEADER_HEIGHT,
                    Row::Entry(index) => {
                        f(*index, [x, y, width, row_height]);
                        y += row_height;
                    }
                }
            }
        }
        Layout::Grid(grid) => {
            let row_height = grid.tile_h + GRID_ROW_GAP;
            let tile = |column: usize, y: f32| {
                let x = GRID_PAD + column as f32 * grid.cell_w + (grid.cell_w - grid.tile_w) / 2.0;
                [x, y, grid.tile_w, grid.tile_h]
            };
            if pane.group == tally_core::entry::GroupKey::None {
                for (i, index) in pane.order.iter().enumerate() {
                    let y = GRID_PAD + (i / grid.columns) as f32 * row_height;
                    f(*index, tile(i % grid.columns, y));
                }
                return;
            }
            let mut y = 0.0;
            for row in build_grid_rows(pane, grid.columns) {
                match row {
                    GridRow::Group(_) => y += GROUP_HEADER_HEIGHT,
                    GridRow::Tiles(items) => {
                        for (column, index) in items.into_iter().enumerate() {
                            f(index, tile(column, y));
                        }
                        y += row_height;
                    }
                }
            }
        }
    }
}

fn overlaps(a: [f32; 4], b: [f32; 4]) -> bool {
    a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3]
}
