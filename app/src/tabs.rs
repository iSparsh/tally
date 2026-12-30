use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use rune::{Drag, DropFeedback, El, PointerPress, Tx, el, row, text};
use rune_kit::shell::{
    TabDragMode, TabDragPhase, TabDropOnto, TabItem, TabOrientation, TabOverflow, TabStrip,
    TabTearMove, TabTearOut, TearOutSpec,
};
use rune_kit::{ControlSize, Kit};
use tally_core::location::Location;

use crate::lucide;
use crate::selection::Selection;
use crate::state::Ui;

const TAB_STRIP: &str = "tabs";
pub const TAB_BAR_HEIGHT: f32 = 36.0;
const TAB_ROW_HEIGHT: f32 = 28.0;
const TAB_NUMBER: f32 = 16.0;
const TAB_GAP: f32 = 6.0;
const TRAILING_WIDTH: f32 = 28.0;
const CHIP_INSET: f32 = 3.0;
const CHIP_GAP: f32 = 2.0;
const CHIP_PAD_X: f32 = 8.0;
const CHIP_ICON: f32 = 14.0;
const CHIP_ICON_GAP: f32 = 6.0;
const CHIP_CLOSE_ROOM: f32 = 28.0;
const PANE_CLOSE_INSET: f32 = 6.0;
pub const PANE_CLOSE_ROOM: f32 = 40.0;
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
    pub pane: u64,
    pub point: [f32; 2],
}

#[derive(Default)]
pub struct TabDrops {
    pub drag: rune_kit::shell::TabDragState,
    pub panes: [f32; 4],
    pub strip: [f32; 4],
    split: Option<DropSide>,
    pub pane: Option<PaneDrag>,
    folder_over: bool,
    pub dragged_folders: HashSet<PathBuf>,
}

impl TabDrops {
    pub fn split_side(&self) -> Option<DropSide> {
        let pulled = matches!(
            self.drag.phase(),
            TabDragPhase::Dragging(TabDragMode::TearOut { .. })
        );
        self.split.filter(|_| pulled)
    }

    pub fn forget_split(&mut self) {
        self.split = None;
    }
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

pub fn reveal_active(s: &mut Ui, tx: &mut Tx) {
    let shown = (s.active_tab, s.tabs.len());
    if s.tab_revealed != shown {
        s.tab_revealed = shown;
        tx.scroll_into_view_in(format!("{TAB_STRIP}-scroll"), format!("t-{}", s.tab().id));
    }
}

fn dragging_split(s: &Ui) -> bool {
    let from = match s.tab_drops.drag.phase() {
        TabDragPhase::Dragging(TabDragMode::Reorder { from, .. }) => from,
        _ => return false,
    };
    s.tabs.get(from).is_some_and(|tab| tab.panes.len() > 1)
}

pub fn tab_bar(s: &Ui, k: &Kit, layer: &mut Vec<El>) -> El {
    let config = s.services.config();
    let active_id = s.tab().id.to_string();
    let closable = config.appearance.show_close_buttons && s.tabs.len() > 1;
    let joins = !dragging_split(s);
    let items: Vec<TabItem<Ui>> = s
        .tabs
        .iter()
        .enumerate()
        .map(|(index, tab)| {
            let split = tab.panes.len() > 1;
            let item = TabItem::new(
                tab.id.to_string(),
                if split { String::new() } else { tab.title() },
            )
            .closable(closable)
            .allow_drop_onto(joins && !split);
            let chips = split.then(|| pane_chips(s, k, index, closable));
            let name = split.then(|| {
                let titles: Vec<String> =
                    tab.panes.iter().map(|pane| pane.location.title()).collect();
                titles.join(" and ")
            });
            let numbered = numbered(s, index);
            let item = match numbered {
                Some(n) => item.help_detail(format!("Ctrl+{n}")),
                None => item,
            };
            let item = match numbered {
                _ if split => item,
                Some(n) => item.avatar(tab_number(k, n, index == s.active_tab)),
                None => item.icon(&lucide::FOLDER),
            };
            item.decorate(move |mut slot, _| {
                if let Some(name) = name
                    && let Some(pill) = slot
                        .children
                        .iter_mut()
                        .find(|child| child.key_ref() == Some("pill"))
                {
                    *pill = std::mem::replace(pill, rune::el()).label(name);
                }
                slot.on_secondary_press(move |s: &mut Ui, point, _| tab_context(s, index, point))
                    .children(chips)
            })
        })
        .collect();
    let add = crate::toolbar::command_button(s, "new-tab", &lucide::PLUS, "New Tab")
        .control_size(ControlSize::Small)
        .on_press(|s: &mut Ui| {
            let location = s.pane().location.clone();
            s.add_tab(location);
        })
        .build(k)
        .press_scale(crate::view::PRESS_SCALE);
    let tear = (!config.general.single_window).then(TearOutSpec::default);
    let strip = TabStrip::new(TAB_STRIP, TabOrientation::Horizontal)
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
            if let Some(index) = s.tab_index(id) {
                s.active_tab = index;
                s.update_window_info();
            }
        })
        .on_close(|s: &mut Ui, id, _| {
            if let Some(index) = s.tab_index(id) {
                s.close_tab(index);
            }
        })
        .on_double_click(|s: &mut Ui, _, _| {
            let location = s.pane().location.clone();
            s.add_tab(location);
        })
        .on_reorder(|s: &mut Ui, reorder, _| s.move_tab(reorder.from, reorder.to))
        .allow_drop_onto(true)
        .on_drop_onto(drop_onto)
        .on_tear_move(tear_move)
        .on_tear_out(tear_out)
        .build_layered(k, layer);
    let folder_over = s.tab_drops.folder_over;
    row()
        .key("tab-bar")
        .w_full()
        .h(TAB_BAR_HEIGHT)
        .px(8.0)
        .items_center()
        .gap(4.0)
        .fill(if folder_over {
            crate::shade::drop_target(k)
        } else {
            k.c.bg_deep
        })
        .border_sides(
            [0.0, 0.0, if folder_over { DROP_BORDER } else { 0.0 }, 0.0],
            k.c.border_focus,
        )
        .accepts_drag(folder_drop_accepts)
        .on_drop_files(folder_drop)
        .on_drop_hover(|s: &mut Ui, over, _| s.tab_drops.folder_over = over)
        .on_drop_rejected(folder_drop_rejected)
        .drop_feedback(|s: &Ui, info| folder_feedback(folder_drop_accepts(s, info.paths())))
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

fn is_known_dir(pane: &crate::state::Pane, path: &Path) -> bool {
    if pane.location.is_trash() || pane.location.is_archive() {
        return false;
    }
    std::iter::once(&pane.entries)
        .chain(pane.miller.iter().map(|column| &column.entries))
        .find_map(|entries| entries.find(path))
        .is_some_and(|entry| entry.is_dir_like())
}

pub fn dragged_folders(pane: &crate::state::Pane, paths: &Selection) -> HashSet<PathBuf> {
    if pane.location.is_trash() || pane.location.is_archive() {
        return HashSet::new();
    }
    paths
        .iter()
        .filter(|path| is_known_dir(pane, path))
        .collect()
}

fn remote_folder_known(s: &Ui, path: &Path) -> bool {
    !path.is_absolute()
        && path
            .to_str()
            .and_then(Location::from_desktop_uri)
            .is_some_and(|location| location.is_remote())
        && (s.tab_drops.dragged_folders.contains(path)
            || s.tabs
                .iter()
                .flat_map(|tab| &tab.panes)
                .filter(|pane| pane.location.is_remote())
                .any(|pane| is_known_dir(pane, path)))
}

fn folder_drop(s: &mut Ui, files: &[PathBuf], _: &mut Tx) {
    s.tab_drops.folder_over = false;
    if s.chooser_mode || files.is_empty() {
        return;
    }
    let remote: HashSet<_> = files
        .iter()
        .filter(|p| remote_folder_known(s, p))
        .cloned()
        .collect();
    s.services.probe_folders(s.id, files.to_vec(), remote);
}

fn opens_in_tab(s: &Ui, path: &Path) -> bool {
    if path.is_absolute() {
        !trash_path(path) && path.is_dir()
    } else {
        remote_folder_known(s, path)
    }
}

fn folder_drop_accepts(s: &Ui, paths: &[PathBuf]) -> bool {
    !s.chooser_mode && paths.iter().any(|path| opens_in_tab(s, path))
}

fn folder_drop_rejected(s: &mut Ui, _: &[PathBuf], _: &mut Tx) {
    s.tab_drops.folder_over = false;
    if s.chooser_mode {
        return;
    }
    crate::actions::toast(s, "Only folders open in new tabs", None);
}

fn folder_feedback(accept: bool) -> DropFeedback {
    if accept {
        DropFeedback::copy()
    } else {
        DropFeedback::none()
    }
}

fn trash_dir(name: &str) -> bool {
    name == ".Trash"
        || name
            .strip_prefix(".Trash-")
            .is_some_and(|uid| !uid.is_empty() && uid.bytes().all(|byte| byte.is_ascii_digit()))
}

fn trash_path(path: &Path) -> bool {
    if path.as_os_str().to_string_lossy().starts_with("trash:") {
        return true;
    }
    if path.starts_with(tally_core::trash::home_trash()) {
        return true;
    }
    let names: Vec<String> = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    names
        .windows(2)
        .any(|pair| trash_dir(&pair[0]) && pair[1] == "files")
        || names.windows(3).any(|triple| {
            triple[0] == ".Trash"
                && !triple[1].is_empty()
                && triple[1].bytes().all(|byte| byte.is_ascii_digit())
                && triple[2] == "files"
        })
}

pub fn dropped_folders(paths: &[PathBuf], remote: &HashSet<PathBuf>) -> (Vec<Location>, usize) {
    let mut seen = HashSet::new();
    let mut folders = Vec::new();
    for path in paths {
        if !seen.insert(path) {
            continue;
        }
        if path.is_absolute() {
            if !trash_path(path) && path.is_dir() {
                folders.push(Location::local(path));
            }
        } else if remote.contains(path)
            && let Some(location) = path.to_str().and_then(Location::from_desktop_uri)
            && location.is_remote()
        {
            folders.push(location);
        }
    }
    let skipped = seen.len() - folders.len();
    (folders, skipped)
}

pub fn open_folders(s: &mut Ui, folders: Vec<Location>, skipped: usize) {
    if s.chooser_mode {
        return;
    }
    let activate = s.services.config().general.switch_to_new_tab;
    s.add_tabs(folders, activate);
    if skipped > 0 {
        crate::actions::toast(
            s,
            "Only folders open in new tabs",
            Some(format!("Skipped {skipped}")),
        );
    }
}

fn numbered(s: &Ui, index: usize) -> Option<usize> {
    (s.tabs.len() > 1 && index < crate::keys::TABS_NUMBERED).then_some(index + 1)
}

fn tab_number(k: &Kit, n: usize, lit: bool) -> El {
    el().size(TAB_NUMBER, TAB_NUMBER)
        .center()
        .radius(k.radius.sm)
        .border(1.0, k.c.border_muted)
        .a11y_hidden()
        .child(
            text(n.to_string())
                .font(k.ty.text_xsmall_medium.features("'tnum' 1"))
                .color(if lit { k.c.text_muted } else { k.c.text_faint }),
        )
}

fn pane_chips(s: &Ui, k: &Kit, tab: usize, closable: bool) -> El {
    let raised = crate::settings::segment_kit(k).c.bg_base;
    let model = &s.tabs[tab];
    let focused = tab == s.active_tab;
    let chips = model.panes.iter().enumerate().map(|(index, pane)| {
        let id = pane.id;
        let lit = index == model.active;
        let ink = if lit && focused {
            k.c.text_base
        } else {
            k.c.text_faint
        };
        let mut chip = row()
            .key(format!("chip-{id}"))
            .w_frac(0.5)
            .shrink()
            .min_w(0.0)
            .h_full()
            .px(CHIP_PAD_X)
            .gap(CHIP_ICON_GAP)
            .items_center()
            .radius(k.radius.sm)
            .child(match numbered(s, tab).filter(|_| index == 0) {
                Some(n) => tab_number(k, n, focused),
                None => rune::icon(&lucide::FOLDER, k.text_size(CHIP_ICON)).color(ink),
            })
            .child(
                text(pane.location.title())
                    .font(k.ty.text_xsmall_medium)
                    .color(ink)
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0)
                    .truncate_fade(),
            )
            .claims_drag_axis(false)
            .touch_drag_axis(false)
            .on_press(move |s: &mut Ui| {
                if let Some((tab, pane)) = s.pane_place(id) {
                    s.focus_pane(tab, pane);
                }
            })
            .on_drag(move |s: &mut Ui, drag, _| {
                let point = drag.window_point();
                let pulled = s.tab_drops.pane.is_some() || !contains(s.tab_drops.strip, point);
                if pulled {
                    drag_pane(s, drag, id, true);
                }
            });
        if lit && focused {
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
        tailnet: None,
    });
}

fn drop_onto(s: &mut Ui, drop: TabDropOnto) {
    if let (Some(from), Some(onto)) = (s.tab_index(&drop.id), s.tab_index(&drop.target_id)) {
        s.merge_tab_into(from, onto, true);
    }
}

fn tear_move(s: &mut Ui, tear: TabTearMove, _: &mut Tx) {
    let target = s.active_tab;
    let mergeable = tear.torn
        && s.tabs[target].panes.len() == 1
        && s.tab_index(&tear.id)
            .is_some_and(|from| from != target && s.tabs[from].panes.len() == 1);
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
    let split = s.tab_drops.split.take();
    let Some(from) = s.tab_index(&tear.id) else {
        return;
    };
    if let Some(side) = split {
        s.merge_tab_into(from, s.active_tab, side == DropSide::Trailing);
        return;
    }
    if inside_window(s, tear.window_point) {
        return;
    }
    move_tab_to_window(s, from);
}

pub fn move_tab_to_window(s: &mut Ui, index: usize) {
    if s.tabs.len() < 2 || index >= s.tabs.len() {
        return;
    }
    crate::windows::open_tab_window(s, &s.tabs[index]);
    s.remove_tab(index);
}

pub fn split_drop(s: &Ui, k: &Kit, layer: &mut Vec<El>) {
    let Some(side) = s.tab_drops.split_side() else {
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

pub fn pane_close(s: &Ui, k: &Kit, index: usize) -> El {
    crate::toolbar::command_button(s, "close-pane", &lucide::X, "Close Pane")
        .control_size(ControlSize::Small)
        .on_press(move |s: &mut Ui, tx: &mut Tx| {
            s.close_pane(s.active_tab, index);
            crate::keys::back_to_pane(s, tx);
        })
        .build(k)
        .press_scale(crate::view::PRESS_SCALE)
        .key(format!("pane-close-{index}"))
        .pin(None, Some(PANE_CLOSE_INSET), Some(PANE_CLOSE_INSET), None)
        .group_opacity(0.0, 1.0)
}

pub fn pane_grip(header: El, pane: u64) -> El {
    header
        .claims_drag_axis(false)
        .on_drag(move |s: &mut Ui, drag, _| drag_pane(s, drag, pane, false))
}

fn drag_pane(s: &mut Ui, drag: &Drag, pane: u64, unsplits: bool) {
    let point = drag.window_point();
    match drag.phase {
        rune::Phase::Down => {}
        rune::Phase::Move => {
            let split = s
                .pane_place(pane)
                .is_some_and(|(tab, _)| s.tabs[tab].panes.len() > 1);
            if !split {
                return;
            }
            s.tab_drops.pane = Some(PaneDrag { pane, point });
            let over = contains(s.tab_drops.strip, point).then_some(point);
            s.tab_drops.drag.set_incoming(over);
        }
        rune::Phase::Up => {
            let Some(dragged) = s.tab_drops.pane.take() else {
                return;
            };
            let slot = s.tab_drops.drag.incoming_slot();
            let onto = s.tab_drops.drag.incoming_target();
            s.tab_drops.drag.set_incoming(None);
            if drag.cancelled() {
                return;
            }
            let Some((tab, pane)) = s.pane_place(dragged.pane) else {
                return;
            };
            if contains(s.tab_drops.strip, point) {
                match onto {
                    Some(target) => s.move_pane_to_tab(tab, pane, target),
                    None => s.move_pane_to_new_tab(tab, pane, slot.unwrap_or(s.tabs.len())),
                }
            } else if inside_window(s, Some(point)) {
                if unsplits {
                    s.move_pane_to_new_tab(tab, pane, tab + 1);
                }
            } else if !s.services.config().general.single_window
                && let Some(pane) = s.take_pane(tab, pane)
            {
                crate::windows::open_pane_window(s, &pane);
            }
        }
    }
}

pub fn pane_ghost(s: &Ui, k: &Kit, layer: &mut Vec<El>) {
    let Some(drag) = s.tab_drops.pane else {
        return;
    };
    let Some(pane) = s.find_pane(drag.pane) else {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    use rune::{Env, Runtime};

    use crate::isolated_test;

    fn drop_runtime(root: &Path) -> Runtime<Ui> {
        let location = Location::local(root.to_path_buf());
        let mut ui = Ui::new(Some(location.clone()), None);
        ui.window_size = [1280.0, 800.0];
        ui.last_frame_size = [1280.0, 800.0];
        ui.add_tab(location);
        let mut rt = Runtime::new(ui, crate::view::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.poll = Some(crate::runtime::poll);
        rt.frame(0.0);
        rt
    }

    fn tab_bar_center(rt: &Runtime<Ui>) -> (f32, f32) {
        let [x, y, w, h] = rt
            .elements()
            .into_iter()
            .find(|element| element.key.as_deref() == Some("tab-bar"))
            .expect("tab bar")
            .rect;
        (x + w / 2.0, y + h / 2.0)
    }

    #[test]
    fn the_active_tab_is_scrolled_into_view() {
        let tmp = tempfile::tempdir().unwrap();
        let location = tally_core::location::Location::local(tmp.path().to_path_buf());
        let mut ui = Ui::new(Some(location.clone()), None);
        ui.window_size = [1280.0, 800.0];
        let mut rt = rune::Runtime::new(
            ui,
            crate::view::view,
            (1280.0, 800.0),
            rune::Env::new(true, 1.0),
        );
        rt.poll = Some(crate::runtime::poll);
        rt.frame(0.0);
        for _ in 0..15 {
            rt.state.add_tab(location.clone());
        }
        for wanted in [15, 0, 9] {
            rt.state.active_tab = wanted;
            for _ in 0..60 {
                rt.frame(1.0 / 60.0);
            }
            let id = rt.state.tabs[wanted].id;
            let tab = rt
                .elements()
                .into_iter()
                .find(|e| e.key.as_deref() == Some(&format!("t-{id}")))
                .expect("active tab");
            assert!(
                tab.visible[2] >= tab.rect[2] - 1.0,
                "tab {wanted}: {:?} of {:?}",
                tab.visible,
                tab.rect
            );
        }
    }

    #[test]
    fn trash_is_refused_without_touching_the_filesystem() {
        let trash = tally_core::trash::home_trash();
        assert!(trash_path(&trash.join("files/notes.txt")));
        assert!(trash_path(Path::new(
            "/media/usb/.Trash-1000/files/notes.txt"
        )));
        assert!(trash_path(Path::new(
            "/media/usb/.Trash/1000/files/notes.txt"
        )));
        assert!(trash_path(Path::new("trash:///notes.txt")));
        assert!(!trash_path(Path::new("/media/usb/.Trash-notes/files")));
        assert!(!trash_path(Path::new("/home/me/projects/.Trashy")));
    }

    #[test]
    fn only_known_remote_folders_open() {
        let folder = PathBuf::from("sftp://host/project");
        let paths = [
            folder.clone(),
            PathBuf::from("sftp://host/file"),
            folder.clone(),
        ];
        let (opened, skipped) = dropped_folders(&paths, &HashSet::from([folder]));
        assert_eq!(opened.len(), 1);
        assert_eq!(opened[0].uri(), "sftp://host/project");
        assert_eq!(skipped, 1);
    }

    #[test]
    fn only_real_directories_survive_the_worker_probe() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        let file = dir.path().join("note.txt");
        std::fs::write(&file, b"note").unwrap();
        let folder_link = dir.path().join("folder-link");
        symlink(&folder, &folder_link).unwrap();
        let file_link = dir.path().join("file-link");
        symlink(&file, &file_link).unwrap();
        let broken = dir.path().join("broken-link");
        symlink(dir.path().join("missing"), &broken).unwrap();
        let relative = PathBuf::from("folder");

        let paths = vec![
            folder.clone(),
            file,
            folder_link.clone(),
            file_link,
            broken,
            relative,
            PathBuf::from("sftp://host/project"),
        ];

        let (opened, skipped) = dropped_folders(&paths, &HashSet::new());
        assert_eq!(
            opened,
            vec![Location::local(folder), Location::local(folder_link)]
        );
        assert_eq!(skipped, 5);
    }

    #[test]
    fn archive_members_and_trash_never_become_tabs() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        let archive = dir.path().join("bundle.zip");
        std::fs::write(&archive, b"archive").unwrap();
        let member = archive.join("docs");
        let trashed = dir.path().join(".Trash-1000/files/old");
        std::fs::create_dir_all(&trashed).unwrap();
        let paths = vec![member, trashed, folder.clone()];

        let (opened, skipped) = dropped_folders(&paths, &HashSet::new());

        assert_eq!(opened, vec![Location::local(folder)]);
        assert_eq!(skipped, 2);
    }

    #[test]
    fn several_folders_open_in_the_order_they_were_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();

        let (opened, skipped) = dropped_folders(&[second.clone(), first.clone()], &HashSet::new());

        assert_eq!(
            opened,
            vec![Location::local(second), Location::local(first)]
        );
        assert_eq!(skipped, 0);
    }

    #[test]
    fn tab_drops_ask_the_source_for_a_copy_never_a_move() {
        let feedback = folder_feedback(true);
        assert_eq!(feedback.operation(), Some(rune::DragOperation::Copy));
        assert_eq!(feedback.accepted_operations(), rune::DragOperations::COPY);
        assert_eq!(folder_feedback(false).operation(), None);
    }

    #[test]
    fn external_files_are_refused_by_the_tab_strip() {
        isolated_test::run(
            "tabs::tests::external_files_are_refused_by_the_tab_strip",
            || {
                let dir = tempfile::tempdir().unwrap();
                let file = dir.path().join("note.txt");
                std::fs::write(&file, "x").unwrap();
                let mut rt = drop_runtime(dir.path());
                let at = tab_bar_center(&rt);
                rt.drag_files(vec![file.clone()], Some(at));
                for _ in 0..3 {
                    rt.frame(1.0 / 60.0);
                }
                assert_eq!(rt.drop_feedback().and_then(|f| f.operation()), None);
                assert!(!rt.state.tab_drops.folder_over);
                rt.drop_files(vec![file], Some(at));
                for _ in 0..3 {
                    rt.frame(1.0 / 60.0);
                }
                assert_eq!(rt.state.tabs.len(), 2);
                let toasts = rt.state.toasts.entries();
                assert!(
                    toasts
                        .iter()
                        .any(|toast| toast.options.title == "Only folders open in new tabs"),
                    "{:?}",
                    toasts
                        .iter()
                        .map(|toast| &toast.options.title)
                        .collect::<Vec<_>>()
                );
            },
        );
    }

    #[test]
    fn external_folders_open_in_tabs_and_mixed_drops_skip_files() {
        isolated_test::run(
            "tabs::tests::external_folders_open_in_tabs_and_mixed_drops_skip_files",
            || {
                let dir = tempfile::tempdir().unwrap();
                let folder = dir.path().join("folder");
                std::fs::create_dir(&folder).unwrap();
                let file = dir.path().join("note.txt");
                std::fs::write(&file, "x").unwrap();
                let mut rt = drop_runtime(dir.path());
                let at = tab_bar_center(&rt);
                rt.drag_files(vec![folder.clone(), file.clone()], Some(at));
                for _ in 0..3 {
                    rt.frame(1.0 / 60.0);
                }
                assert_eq!(
                    rt.drop_feedback().and_then(|f| f.operation()),
                    Some(rune::DragOperation::Copy)
                );
                assert!(rt.state.tab_drops.folder_over);
                rt.drop_files(vec![folder.clone(), file], Some(at));
                crate::patience::wait_shown("the dropped folder tab", || {
                    rt.update(|s, tx| {
                        crate::runtime::poll(s, 0.0, tx);
                    });
                    rt.frame(1.0 / 60.0);
                    rt.state.tabs.len() == 3 && rt.state.services.quiet(rt.state.id)
                });
                assert_eq!(
                    rt.state.tabs.last().unwrap().panes[0].location,
                    Location::local(folder)
                );
                let toasts = rt.state.toasts.entries();
                assert!(
                    toasts.iter().any(|toast| {
                        toast.options.title == "Only folders open in new tabs"
                            && toast.options.detail.as_deref() == Some("Skipped 1")
                    }),
                    "{:?}",
                    toasts
                        .iter()
                        .map(|toast| (&toast.options.title, &toast.options.detail))
                        .collect::<Vec<_>>()
                );
            },
        );
    }

    fn remote_entry(parent: &Path, name: &str, is_dir: bool) -> tally_core::Entry {
        let mut entry =
            tally_core::Entry::from_archive(parent, &[], name.to_owned(), is_dir, 0, None, 0);
        entry.set_archive_index(None);
        entry
    }

    #[test]
    fn pane_listed_remote_folders_are_accepted_while_remote_files_are_refused() {
        isolated_test::run(
            "tabs::tests::pane_listed_remote_folders_are_accepted_while_remote_files_are_refused",
            || {
                let dir = tempfile::tempdir().unwrap();
                let mut rt = drop_runtime(dir.path());
                let remote_root = Path::new("sftp://host/root");
                let remote_parent = Path::new("sftp://host/parent");
                let sub = remote_root.join("sub");
                let file = remote_root.join("note.txt");
                let miller_dir = remote_parent.join("miller-sub");
                let unknown = PathBuf::from("sftp://host/other/unknown");
                let location = Location::from_desktop_uri("sftp://host/root").unwrap();
                let parent_location = Location::from_desktop_uri("sftp://host/parent").unwrap();
                let config = rt.state.services.config();
                {
                    let pane = &mut rt.state.tabs[0].panes[0];
                    pane.location = location;
                    pane.entries = std::sync::Arc::new(tally_core::listing::Entries::from(vec![
                        remote_entry(remote_root, "sub", true),
                        remote_entry(remote_root, "note.txt", false),
                    ]));
                    let mut column = pane.current_column(&config, None);
                    column.location = parent_location;
                    column.entries = std::sync::Arc::new(tally_core::listing::Entries::from(vec![
                        remote_entry(remote_parent, "miller-sub", true),
                    ]));
                    pane.miller.push(column);
                }
                rt.state.tab_drops.dragged_folders.clear();
                rt.frame(1.0 / 60.0);
                let at = tab_bar_center(&rt);

                for refused in [file, unknown] {
                    rt.drag_files(vec![refused.clone()], Some(at));
                    for _ in 0..3 {
                        rt.frame(1.0 / 60.0);
                    }
                    assert_eq!(
                        rt.drop_feedback().and_then(|f| f.operation()),
                        None,
                        "{refused:?}"
                    );
                    assert!(!rt.state.tab_drops.folder_over, "{refused:?}");
                    rt.drop_files(vec![refused], Some(at));
                    for _ in 0..3 {
                        rt.frame(1.0 / 60.0);
                    }
                    assert_eq!(rt.state.tabs.len(), 2);
                }

                for accepted in [sub.clone(), miller_dir] {
                    rt.drag_files(vec![accepted.clone()], Some(at));
                    for _ in 0..3 {
                        rt.frame(1.0 / 60.0);
                    }
                    let feedback = rt.drop_feedback().expect("remote folder feedback");
                    assert_eq!(
                        feedback.operation(),
                        Some(rune::DragOperation::Copy),
                        "{accepted:?}"
                    );
                    assert_eq!(
                        feedback.accepted_operations(),
                        rune::DragOperations::COPY,
                        "{accepted:?}"
                    );
                    assert!(rt.state.tab_drops.folder_over, "{accepted:?}");
                    rt.drag_files_leave();
                    rt.frame(1.0 / 60.0);
                }

                let (folders, skipped) = dropped_folders(
                    std::slice::from_ref(&sub),
                    &rt.state
                        .tabs
                        .iter()
                        .flat_map(|tab| &tab.panes)
                        .filter(|pane| pane.location.is_remote())
                        .flat_map(|pane| {
                            dragged_folders(pane, &std::iter::once(sub.clone()).collect())
                        })
                        .collect(),
                );
                assert_eq!(
                    folders,
                    vec![Location::from_desktop_uri("sftp://host/root/sub").unwrap()]
                );
                assert_eq!(skipped, 0);
            },
        );
    }

    #[test]
    fn read_only_tab_drops_open_folders_as_copy_and_refuse_files() {
        use std::os::unix::fs::PermissionsExt;

        struct Unlock(PathBuf);
        impl Drop for Unlock {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }

        isolated_test::run(
            "tabs::tests::read_only_tab_drops_open_folders_as_copy_and_refuse_files",
            || {
                let dir = tempfile::tempdir().unwrap();
                let locked = dir.path().join("locked");
                let open = dir.path().join("open");
                std::fs::create_dir(&locked).unwrap();
                std::fs::create_dir(&open).unwrap();
                std::fs::write(locked.join("keep.txt"), "ro").unwrap();
                std::fs::write(open.join("keep.txt"), "rw").unwrap();
                let file = dir.path().join("note.txt");
                std::fs::write(&file, "x").unwrap();
                std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
                let _unlock = Unlock(locked.clone());

                let mut rt = drop_runtime(&locked);
                rt.state
                    .services
                    .update_config(|c| c.general.switch_to_new_tab = false);
                rt.frame(1.0 / 60.0);
                let at = tab_bar_center(&rt);
                let original_tab = rt.state.active_tab;

                rt.drag_files(vec![file.clone()], Some(at));
                for _ in 0..3 {
                    rt.frame(1.0 / 60.0);
                }
                assert_eq!(rt.drop_feedback().and_then(|f| f.operation()), None);
                assert!(!rt.state.tab_drops.folder_over);
                rt.drop_files(vec![file], Some(at));
                for _ in 0..3 {
                    rt.frame(1.0 / 60.0);
                }
                assert_eq!(rt.state.tabs.len(), 2);
                assert!(
                    rt.state
                        .toasts
                        .entries()
                        .iter()
                        .any(|toast| toast.options.title == "Only folders open in new tabs")
                );

                let mods = rune::Mods {
                    shift: true,
                    ..rune::Mods::default()
                };
                let allowed = rune::DragOperations::COPY | rune::DragOperations::MOVE;
                rt.drag_files_with(vec![locked.clone(), open.clone()], Some(at), mods, allowed);
                for _ in 0..3 {
                    rt.frame(1.0 / 60.0);
                }
                let feedback = rt.drop_feedback().expect("folder drop feedback");
                assert_eq!(feedback.operation(), Some(rune::DragOperation::Copy));
                assert_eq!(feedback.accepted_operations(), rune::DragOperations::COPY);
                assert!(rt.state.tab_drops.folder_over);

                rt.drop_files_with(
                    vec![locked.clone(), open.clone()],
                    Some(at),
                    mods,
                    allowed,
                    Some(rune::DragOperation::Move),
                );
                crate::patience::wait_shown("read-only and writable tabs", || {
                    rt.update(|s, tx| {
                        crate::runtime::poll(s, 0.0, tx);
                    });
                    rt.frame(1.0 / 60.0);
                    rt.state.tabs.len() == 4 && rt.state.services.quiet(rt.state.id)
                });
                assert_eq!(rt.state.active_tab, original_tab);
                assert_eq!(
                    rt.state.tabs[2].panes[0].location,
                    Location::local(locked.clone())
                );
                assert_eq!(
                    rt.state.tabs[3].panes[0].location,
                    Location::local(open.clone())
                );
                assert_eq!(
                    std::fs::metadata(&locked).unwrap().permissions().mode() & 0o777,
                    0o555
                );
                assert_eq!(
                    std::fs::read_to_string(locked.join("keep.txt")).unwrap(),
                    "ro"
                );
                assert_eq!(
                    std::fs::read_to_string(open.join("keep.txt")).unwrap(),
                    "rw"
                );

                rt.state
                    .services
                    .update_config(|c| c.general.switch_to_new_tab = true);
                rt.drop_files(vec![open.clone()], Some(at));
                crate::patience::wait_shown("focused new tab", || {
                    rt.update(|s, tx| {
                        crate::runtime::poll(s, 0.0, tx);
                    });
                    rt.frame(1.0 / 60.0);
                    rt.state.tabs.len() == 5 && rt.state.services.quiet(rt.state.id)
                });
                assert_eq!(rt.state.active_tab, 4);
                assert_eq!(rt.state.tabs[4].panes[0].location, Location::local(open));
            },
        );
    }

    #[test]
    fn columns_drag_and_navigation_preserve_folder_tab_drops() {
        isolated_test::run(
            "tabs::tests::columns_drag_and_navigation_preserve_folder_tab_drops",
            || {
                let dir = tempfile::tempdir().unwrap();
                let source = dir.path().join("source");
                let other = dir.path().join("other");
                std::fs::create_dir(&source).unwrap();
                std::fs::create_dir(&other).unwrap();
                let mut rt = drop_runtime(dir.path());
                let remote_parent = Path::new("sftp://host/parent");
                let col_dir = remote_parent.join("col-dir");
                let col_file = remote_parent.join("col-file");
                let config = rt.state.services.config();
                let dragged = {
                    let pane = rt.state.pane_mut();
                    pane.view = tally_core::config::ViewMode::Miller;
                    pane.location = Location::from_desktop_uri("sftp://host/child").unwrap();
                    let mut column = pane.current_column(&config, None);
                    column.location = Location::from_desktop_uri("sftp://host/parent").unwrap();
                    column.entries = std::sync::Arc::new(tally_core::listing::Entries::from(vec![
                        remote_entry(remote_parent, "col-dir", true),
                        remote_entry(remote_parent, "col-file", false),
                    ]));
                    pane.miller.push(column);
                    let selection: Selection =
                        [col_dir.clone(), col_file.clone()].into_iter().collect();
                    dragged_folders(pane, &selection)
                };
                assert_eq!(dragged, HashSet::from([col_dir.clone()]));
                rt.state.tab_drops.dragged_folders = dragged;

                rt.state.navigate(Location::local(other));
                rt.frame(1.0 / 60.0);
                let at = tab_bar_center(&rt);

                rt.drag_files(vec![col_dir.clone()], Some(at));
                for _ in 0..3 {
                    rt.frame(1.0 / 60.0);
                }
                assert_eq!(
                    rt.drop_feedback().and_then(|f| f.operation()),
                    Some(rune::DragOperation::Copy)
                );
                assert!(rt.state.tab_drops.folder_over);

                rt.drag_files(vec![col_file], Some(at));
                for _ in 0..3 {
                    rt.frame(1.0 / 60.0);
                }
                assert_eq!(rt.drop_feedback().and_then(|f| f.operation()), None);
                assert!(!rt.state.tab_drops.folder_over);

                rt.state.navigate(Location::Trash);
                rt.frame(1.0 / 60.0);
                rt.drag_files(vec![source.clone()], Some(at));
                for _ in 0..3 {
                    rt.frame(1.0 / 60.0);
                }
                assert_eq!(
                    rt.drop_feedback().and_then(|f| f.operation()),
                    Some(rune::DragOperation::Copy)
                );
                assert!(rt.state.tab_drops.folder_over);
                rt.drop_files(vec![source.clone()], Some(at));
                crate::patience::wait_shown("dragged folder tab after navigation", || {
                    rt.update(|s, tx| {
                        crate::runtime::poll(s, 0.0, tx);
                    });
                    rt.frame(1.0 / 60.0);
                    rt.state.tabs.len() == 3 && rt.state.services.quiet(rt.state.id)
                });
                assert_eq!(
                    rt.state.tabs.last().unwrap().panes[0].location,
                    Location::local(source.clone())
                );
                assert!(source.is_dir());
            },
        );
    }

    #[test]
    fn hidden_single_tab_bar_has_no_drop_target() {
        isolated_test::run(
            "tabs::tests::hidden_single_tab_bar_has_no_drop_target",
            || {
                let dir = tempfile::tempdir().unwrap();
                let folder = dir.path().join("folder");
                std::fs::create_dir(&folder).unwrap();
                let location = Location::local(dir.path().to_path_buf());
                let mut ui = Ui::new(Some(location), None);
                ui.window_size = [1280.0, 800.0];
                ui.last_frame_size = [1280.0, 800.0];
                ui.services
                    .update_config(|c| c.appearance.always_show_tab_bar = false);
                let mut rt =
                    Runtime::new(ui, crate::view::view, (1280.0, 800.0), Env::new(true, 1.0));
                rt.poll = Some(crate::runtime::poll);
                rt.frame(0.0);

                assert!(!crate::view::tab_bar_shown(&rt.state));
                assert!(
                    rt.elements()
                        .into_iter()
                        .all(|element| element.key.as_deref() != Some("tab-bar"))
                );
                rt.drag_files(vec![folder.clone()], Some((640.0, 12.0)));
                for _ in 0..3 {
                    rt.frame(1.0 / 60.0);
                }
                assert!(!rt.state.tab_drops.folder_over);
                assert_eq!(rt.drop_feedback().and_then(|f| f.operation()), None);
                rt.drop_files(vec![folder.clone()], Some((640.0, 12.0)));
                for _ in 0..3 {
                    rt.frame(1.0 / 60.0);
                }
                assert_eq!(rt.state.tabs.len(), 1);
                assert!(folder.is_dir());

                rt.update(|s, _| s.add_tab(Location::local(dir.path().to_path_buf())));
                rt.frame(1.0 / 60.0);
                let at = tab_bar_center(&rt);
                rt.drag_files(vec![folder], Some(at));
                for _ in 0..3 {
                    rt.frame(1.0 / 60.0);
                }
                assert!(rt.state.tab_drops.folder_over);
                rt.update(|s, _| s.close_tab(1));
                rt.frame(1.0 / 60.0);
                assert!(!crate::view::tab_bar_shown(&rt.state));
                rt.drag_files_leave();
                rt.frame(1.0 / 60.0);
                assert!(!rt.state.tab_drops.folder_over);
            },
        );
    }
}
