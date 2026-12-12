use rune::{El, PointerPress, Tx, el, row, text};
use rune_kit::shell::{
    TabItem, TabOrientation, TabOverflow, TabStrip, TabTearMove, TabTearOut, TearOutSpec,
};
use rune_kit::{ControlSize, IconButton, IconButtonVariant, Kit};

use crate::lucide;
use crate::state::Ui;

pub const TAB_BAR_HEIGHT: f32 = 36.0;
const TAB_ROW_HEIGHT: f32 = 28.0;
const TAB_GAP: f32 = 6.0;
const TRAILING_WIDTH: f32 = 28.0;
const CHIP_INSET: f32 = 3.0;
const CHIP_GAP: f32 = 2.0;
const CHIP_PAD_X: f32 = 8.0;
const CHIP_ICON: f32 = 14.0;
const CHIP_ICON_GAP: f32 = 6.0;
const CHIP_CLOSE_ROOM: f32 = 28.0;
const PANE_CLOSE_INSET: f32 = 6.0;
const GHOST_OFFSET: [f32; 2] = [12.0, 10.0];
const GHOST_HEIGHT: f32 = 28.0;
const GHOST_MAX_WIDTH: f32 = 220.0;
const DROP_INSET: f32 = 4.0;
const DROP_BORDER: f32 = 1.5;
const DROP_FILL_ALPHA: f32 = 0.16;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DropSide {
    Leading,
    Trailing,
}

#[derive(Clone, Copy, Debug)]
pub struct PaneDrag {
    pub pane: usize,
    pub point: [f32; 2],
}

#[derive(Default)]
pub struct TabDrops {
    pub drag: rune_kit::shell::TabDragState,
    pub panes: [f32; 4],
    pub strip: [f32; 4],
    pub split: Option<DropSide>,
    pub pane: Option<PaneDrag>,
}

fn contains(rect: [f32; 4], point: [f32; 2]) -> bool {
    point[0] >= rect[0]
        && point[0] < rect[0] + rect[2]
        && point[1] >= rect[1]
        && point[1] < rect[1] + rect[3]
}

fn inside_window(s: &Ui, point: Option<[f32; 2]>) -> bool {
    point.is_some_and(|p| contains([0.0, 0.0, s.window_size[0], s.window_size[1]], p))
}

pub fn tab_bar(s: &Ui, k: &Kit, layer: &mut Vec<El>) -> El {
    let config = s.services.config();
    let active_id = s.active_tab.to_string();
    let closable = config.appearance.show_close_buttons && s.tabs.len() > 1;
    let items: Vec<TabItem<Ui>> = s
        .tabs
        .iter()
        .enumerate()
        .map(|(index, tab)| {
            let split = tab.panes.len() > 1;
            let item = TabItem::new(
                index.to_string(),
                if split { String::new() } else { tab.title() },
            )
            .closable(closable);
            let chips = split.then(|| pane_chips(s, k, index, closable));
            let item = if split {
                item
            } else {
                item.icon(&lucide::FOLDER)
            };
            item.decorate(move |slot, _| {
                slot.on_secondary_press(move |s: &mut Ui, point, _| tab_context(s, index, point))
                    .children(chips)
            })
        })
        .collect();
    let add = IconButton::new(&lucide::PLUS)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .help("New tab")
        .shortcut("Ctrl+T")
        .on_press(|s: &mut Ui| {
            let location = s.pane().location.clone();
            s.add_tab(location);
        })
        .build(k);
    let tear = (!config.general.single_window).then(TearOutSpec::default);
    let strip = TabStrip::new("tabs", TabOrientation::Horizontal)
        .tabs(items)
        .active(Some(active_id.as_str()))
        .row_height(TAB_ROW_HEIGHT)
        .gap(TAB_GAP)
        .overflow(TabOverflow::HORIZONTAL_DEFAULT)
        .trailing_action(add)
        .trailing_width(TRAILING_WIDTH)
        .drag_state(&s.tab_drops.drag, |s: &mut Ui| &mut s.tab_drops.drag)
        .select_on_drag_start(false)
        .tear_out(tear)
        .on_select(|s: &mut Ui, id, _| {
            if let Ok(index) = id.parse::<usize>() {
                s.active_tab = index.min(s.tabs.len().saturating_sub(1));
                s.update_window_info();
            }
        })
        .on_close(|s: &mut Ui, id, _| {
            if let Ok(index) = id.parse::<usize>() {
                s.close_tab(index);
            }
        })
        .on_double_click(|s: &mut Ui, _, _| {
            let location = s.pane().location.clone();
            s.add_tab(location);
        })
        .on_reorder(|s: &mut Ui, reorder, _| s.move_tab(reorder.from, reorder.to))
        .on_tear_move(tear_move)
        .on_tear_out(tear_out)
        .build_layered(k, layer);
    row()
        .key("tab-bar")
        .w_full()
        .h(TAB_BAR_HEIGHT)
        .px(8.0)
        .items_center()
        .gap(4.0)
        .fill(k.c.bg_deep)
        .child(
            el().key("tab-strip")
                .grow(1.0)
                .min_w(0.0)
                .on_layout(|s: &mut Ui, rect| s.tab_drops.strip = rect)
                .child(strip),
        )
        .children(
            config
                .appearance
                .show_window_close
                .then(|| crate::view::window_close(k)),
        )
}

fn pane_chips(s: &Ui, k: &Kit, tab: usize, closable: bool) -> El {
    let raised = crate::settings::segment_kit(k).c.bg_base;
    let model = &s.tabs[tab];
    let focused = tab == s.active_tab;
    let chips = model.panes.iter().enumerate().map(|(index, pane)| {
        let lit = index == model.active;
        let ink = if lit && focused {
            k.c.text_base
        } else {
            k.c.text_faint
        };
        let mut chip = row()
            .key(format!("chip-{index}"))
            .w_frac(0.5)
            .shrink()
            .min_w(0.0)
            .h_full()
            .px(CHIP_PAD_X)
            .gap(CHIP_ICON_GAP)
            .items_center()
            .radius(k.radius.sm)
            .child(rune::icon(&lucide::FOLDER, k.text_size(CHIP_ICON)).color(ink))
            .child(
                text(pane.location.title())
                    .font(k.ty.text_xsmall_medium)
                    .color(ink)
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0)
                    .truncate_fade(),
            )
            .on_any_press(move |s: &mut Ui, button, p, _| {
                if button == rune::PointerButton::Primary
                    && contains([0.0, 0.0, p.w, p.h], [p.x, p.y])
                {
                    s.focus_pane(tab, index);
                }
            });
        if lit {
            chip = crate::depth::raised(k, chip.fill(raised));
        }
        chip
    });
    row()
        .key("pane-chips")
        .pin(
            Some(CHIP_INSET),
            Some(CHIP_INSET),
            Some(if closable {
                CHIP_CLOSE_ROOM
            } else {
                CHIP_INSET
            }),
            Some(CHIP_INSET),
        )
        .gap(CHIP_GAP)
        .children(chips)
}

fn tab_context(s: &mut Ui, tab: usize, point: PointerPress) {
    s.context_menu = Some(crate::menus::ContextMenuState {
        point,
        target: None,
        drive: None,
        place: None,
        tab: Some(tab),
    });
}

fn tear_move(s: &mut Ui, tear: TabTearMove, _: &mut Tx) {
    let target = s.active_tab;
    let mergeable = tear.torn
        && tear.index != target
        && s.tabs[target].panes.len() == 1
        && s.tabs[tear.index].panes.len() == 1;
    let rect = s.tab_drops.panes;
    s.tab_drops.split = (mergeable && contains(rect, tear.window_point)).then(|| {
        if tear.window_point[0] < rect[0] + rect[2] / 2.0 {
            DropSide::Leading
        } else {
            DropSide::Trailing
        }
    });
}

fn tear_out(s: &mut Ui, tear: TabTearOut, _: &mut Tx) {
    if let Some(side) = s.tab_drops.split.take() {
        s.merge_tab_into(tear.index, s.active_tab, side == DropSide::Trailing);
        return;
    }
    if inside_window(s, tear.window_point) {
        return;
    }
    move_tab_to_window(s, tear.index);
}

pub fn move_tab_to_window(s: &mut Ui, index: usize) {
    if s.tabs.len() < 2 || index >= s.tabs.len() {
        return;
    }
    crate::windows::open_tab_window(s, &s.tabs[index]);
    s.remove_tab(index);
}

pub fn split_drop(s: &Ui, k: &Kit, layer: &mut Vec<El>) {
    let Some(side) = s.tab_drops.split else {
        return;
    };
    let rect = s.tab_drops.panes;
    let half = rect[2] / 2.0;
    let x = rect[0]
        + if side == DropSide::Trailing {
            half
        } else {
            0.0
        };
    layer.push(
        el().key("split-drop")
            .absolute(x + DROP_INSET, rect[1] + DROP_INSET)
            .size(half - DROP_INSET * 2.0, rect[3] - DROP_INSET * 2.0)
            .radius(k.radius.xl)
            .fill(k.c.bg_accent.alpha(DROP_FILL_ALPHA))
            .border(DROP_BORDER, k.c.border_focus)
            .a11y_hidden(),
    );
}

pub fn panes_area(child: El) -> El {
    el().key("panes-area")
        .w_full()
        .h_full()
        .min_h(0.0)
        .on_layout(|s: &mut Ui, rect| s.tab_drops.panes = rect)
        .child(child)
}

pub fn pane_close(k: &Kit, index: usize) -> El {
    IconButton::new(&lucide::X)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .help("Close pane")
        .shortcut("Ctrl+Alt+W")
        .on_press(move |s: &mut Ui| s.close_pane(s.active_tab, index))
        .build(k)
        .key(format!("pane-close-{index}"))
        .pin(None, Some(PANE_CLOSE_INSET), Some(PANE_CLOSE_INSET), None)
        .group_opacity(0.0, 1.0)
}

pub fn pane_grip(header: El, pane: usize) -> El {
    header
        .claims_drag_axis(false)
        .on_drag(move |s: &mut Ui, drag, _| {
            if s.tab().panes.len() < 2 {
                return;
            }
            let point = drag.window_point();
            match drag.phase {
                rune::Phase::Down => {}
                rune::Phase::Move => {
                    s.tab_drops.pane = Some(PaneDrag { pane, point });
                    let over = contains(s.tab_drops.strip, point).then_some(point);
                    s.tab_drops.drag.set_incoming(over);
                }
                rune::Phase::Up => {
                    let Some(dragged) = s.tab_drops.pane.take() else {
                        return;
                    };
                    let slot = s.tab_drops.drag.incoming_slot();
                    s.tab_drops.drag.set_incoming(None);
                    if drag.cancelled() {
                        return;
                    }
                    let tab = s.active_tab;
                    if contains(s.tab_drops.strip, point) {
                        let at = slot.unwrap_or(s.tabs.len());
                        s.move_pane_to_new_tab(tab, dragged.pane, at);
                    } else if !inside_window(s, Some(point))
                        && !s.services.config().general.single_window
                        && let Some(location) = s.take_pane(tab, dragged.pane)
                    {
                        crate::windows::open_new_window(s, location);
                    }
                }
            }
        })
}

pub fn pane_ghost(s: &Ui, k: &Kit, layer: &mut Vec<El>) {
    let Some(drag) = s.tab_drops.pane else {
        return;
    };
    let Some(pane) = s.tab().panes.get(drag.pane) else {
        return;
    };
    let chip = row()
        .key("pane-ghost")
        .absolute(
            drag.point[0] + GHOST_OFFSET[0],
            drag.point[1] + GHOST_OFFSET[1],
        )
        .h(GHOST_HEIGHT)
        .max_w(GHOST_MAX_WIDTH)
        .px(CHIP_PAD_X + 2.0)
        .gap(CHIP_ICON_GAP)
        .items_center()
        .radius(k.radius.md)
        .fill(k.c.layer_02)
        .border(1.0, k.c.border_muted)
        .child(rune::icon(&lucide::FOLDER, k.text_size(16.0)).color(k.c.icon_base))
        .child(
            text(pane.location.title())
                .font(k.ty.ui_medium)
                .color(k.c.text_base)
                .shrink()
                .min_w(0.0)
                .truncate_fade(),
        )
        .offset_motion(rune::Anim::INSTANT)
        .a11y_hidden();
    layer.push(k.elevate(chip, &k.elevation.floating));
}
