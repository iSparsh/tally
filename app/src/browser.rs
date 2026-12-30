use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};

use crossbeam_channel::Sender;
use rune::{
    Align, Anim, Color, Cx, DropFeedback, El, GrowthSpec, ScrollSpec, Transition, Tx, col, el, row,
    text,
};
use rune_kit::{Kit, Spinner, TextInput};
use rune_theme_opencode::file_icons;

use tally_core::config::{Columns, Config, DateFormat, Density, IconTheme, TimeFormat, ViewMode};
use tally_core::entry::{Entry, GroupKey, Sort, SortKey, format_size, format_time};
use tally_core::listing::Entries;
use tally_core::location::Location;

use crate::actions;
use crate::drag_card::{self, CardStyle};
use crate::marquee;
use crate::row_key::RowKey;
use crate::selection::Selection;
use crate::state::{
    CursorSeat, DropSite, InlineEdit, InlineKind, InlineSpot, Pane, PathSet, Row, SpringTarget, Ui,
    stray,
};
use crate::thumbs::{Bounds, Cached};

const NEED_WIDTH: f32 = 420.0;
const ROW_HEIGHT_COMPACT: f32 = 28.0;
const ROW_HEIGHT_COMFORTABLE: f32 = 36.0;
const ROW_ICON_PADDING: f32 = 8.0;
pub(crate) const GROUP_HEADER_HEIGHT: f32 = 32.0;
const COLUMN_HEADER_HEIGHT: f32 = 28.0;
pub const MILLER_MIN_WIDTH: f32 = 180.0;
const MILLER_MAX_WIDTH: f32 = 640.0;
const NAME_MIN_WIDTH: f32 = 180.0;
const COLUMN_MIN_WIDTH: f32 = 48.0;
const LONG_DATE_WIDTH: f32 = 156.0;
const LOCATION_MIN_WIDTH: f32 = 140.0;
const NAME_MAX_WIDTH: f32 = 720.0;
const BANNER_HEIGHT: f32 = 36.0;
const BANNER_PAD_X: f32 = 12.0;
const BANNER_ACTION_GAP: f32 = 12.0;
const NUMERIC_TRAIL: f32 = 16.0;
const THOUSAND: u64 = 1_000;
const MILLION: u64 = 1_000_000;
const COLUMN_PRIORITY: [SortKey; 10] = [
    SortKey::Modified,
    SortKey::Size,
    SortKey::Type,
    SortKey::Items,
    SortKey::Created,
    SortKey::Accessed,
    SortKey::Location,
    SortKey::Owner,
    SortKey::Group,
    SortKey::Permissions,
];
const MILLER_SPINNER_SIZE: f32 = 16.0;
const READING_SPINNER_SIZE: f32 = 18.0;
const READING_GRACE: f32 = 0.15;
const MILLER_CHEVRON: f32 = 12.0;
const ROW_PAD_X: f32 = 8.0;
pub(crate) const LIST_INSET: f32 = 4.0;
const ROW_GAP: f32 = 8.0;
const COLUMN_GRIP: f32 = 12.0;
const COLUMN_DIVIDER: f32 = 12.0;
pub(crate) const GRID_PAD: f32 = 16.0;
pub(crate) const GRID_GAP: f32 = 4.0;
pub(crate) const GRID_ROW_GAP: f32 = 12.0;
const GRID_MAX_COLUMNS: usize = 20;
const TILE_MIN_WIDTH: f32 = 96.0;
const TILE_EXTRA_WIDTH: f32 = 32.0;
const TILE_LABEL_LINES: f32 = 2.0;
const TILE_PAD: f32 = 8.0;
const TILE_ICON_GLYPH_SCALE: f32 = 0.75;
const TILE_ICON_GLYPH_MAX: f32 = 128.0;
const EMBLEM_SIZE: f32 = 16.0;
const EMBLEM_TILE_INSET: f32 = 0.18;
const LINK_EMBLEM: Emblem = Emblem {
    name: "emblem-symbolic-link",
    png: include_bytes!("../assets/emblems/symbolic-link.png"),
};
const DRIVE_EMBLEM: Emblem = Emblem {
    name: "drive-harddisk",
    png: include_bytes!("../assets/emblems/drive.png"),
};
const DEFAULT_SCALE: f32 = 2.0;
const THEMED_ICON_CACHE_CAP: usize = 512;
const GENERIC_ICON_NAMES: &[&str] = &["text-x-generic"];
const WHEEL_ZOOM_DIRECTION: f32 = 1.0;

static SCALE_BITS: AtomicU32 = AtomicU32::new(DEFAULT_SCALE.to_bits());

pub(crate) fn display_scale() -> f32 {
    f32::from_bits(SCALE_BITS.load(Ordering::Relaxed))
}

fn label_line_height() -> f32 {
    line_height(rune_theme_opencode::kit(true).ty.text_small)
}

fn caption_line_height() -> f32 {
    line_height(rune_theme_opencode::kit(true).ty.text_xsmall)
}

fn grid_captions(pane: &Pane, config: &Config) -> usize {
    [
        pane.search.is_some(),
        config.views.show_size_caption,
        config.views.show_type_caption,
        config.views.show_modified_caption,
    ]
    .into_iter()
    .filter(|on| *on)
    .count()
}

fn line_height(style: rune::TextStyle) -> f32 {
    if style.line_height > 0.0 {
        style.line_height
    } else {
        style.size * 1.25
    }
}
const CUT_OPACITY: f32 = 0.55;
const DRAG_SOURCE_OPACITY: f32 = 0.35;
const FALLBACK_VIEWPORT: [f32; 2] = [760.0, 600.0];
const FALLBACK_GRID_WIDTH: f32 = 900.0;
const ROW_INPUT_INSET: f32 = 2.0;
const TILE_INPUT_HEIGHT: f32 = 28.0;

#[derive(Clone, Copy, Debug)]
pub struct GridLayout {
    pub columns: usize,
    pub tile_w: f32,
    pub tile_h: f32,
    pub cell_w: f32,
}

fn snap4(value: f32) -> f32 {
    (value / 4.0).ceil() * 4.0
}

pub fn row_height(density: Density, icon: f32) -> f32 {
    let base = if density == Density::Compact {
        ROW_HEIGHT_COMPACT
    } else {
        ROW_HEIGHT_COMFORTABLE
    };
    snap4(base.max(icon + ROW_ICON_PADDING))
}

pub fn grid_layout(width: f32, icon: f32, captions: usize) -> GridLayout {
    let tile_w = snap4((icon + TILE_EXTRA_WIDTH).max(TILE_MIN_WIDTH));
    let available = (width - GRID_PAD * 2.0).max(tile_w);
    let columns = (((available + GRID_GAP) / (tile_w + GRID_GAP)).floor() as usize)
        .clamp(1, GRID_MAX_COLUMNS);
    let cell_w = (available / columns as f32).floor().max(tile_w);
    let caption_h = match captions {
        0 => 0.0,
        lines => TILE_PAD + lines as f32 * caption_line_height(),
    };
    let label_h = TILE_LABEL_LINES * label_line_height() + caption_h;
    GridLayout {
        columns,
        tile_w,
        tile_h: snap4(icon + TILE_PAD * 3.0 + label_h),
        cell_w,
    }
}

fn wheel_zoom(ev_dy: f32) -> f32 {
    if ev_dy < 0.0 {
        WHEEL_ZOOM_DIRECTION
    } else {
        -WHEEL_ZOOM_DIRECTION
    }
}

fn hoverable(k: &Kit, e: El) -> El {
    k.interactive(e.hover_group().hover_motion(Anim::INSTANT, Anim::INSTANT))
}

pub(crate) fn no_autoscroll(e: El) -> El {
    e.on_middle_press(|_: &mut Ui| ())
}

fn is_drop_target(s: &Ui, pane_id: u64, path: &Path) -> bool {
    matches!(&s.spring, Some((SpringTarget::Folder(p, DropSite::Pane(id)), _)) if p == path && *id == pane_id)
}

fn drag_source(
    e: El,
    s: &Ui,
    k: &Kit,
    pane_id: u64,
    path: &Arc<Path>,
    whole_selection: bool,
) -> El {
    let card = CardStyle::from_kit(k);
    let carried = path.clone();
    let lifted = path.clone();
    e.opacity(entry_opacity(s, path))
        .opacity_motion(k.motion.control)
        .drag_out(move |s: &Ui| {
            if renaming(s, pane_id, &carried).is_some() {
                return None;
            }
            let pane = s.find_pane(pane_id)?;
            let paths = drag_paths(pane, &carried, whole_selection);
            let item = crate::clipboard::drag_item(&paths);
            Some(with_card(s, pane, &carried, paths.len(), card, item))
        })
        .on_drag_start(move |s: &mut Ui, _| {
            s.dragging = s
                .find_pane(pane_id)
                .map(|pane| dragged(pane, &lifted, whole_selection))
                .unwrap_or_default();
            s.carried = Some(PathSet::new(s.dragging.iter().collect()));
            s.tab_drops.dragged_folders = s
                .find_pane(pane_id)
                .map(|pane| crate::tabs::dragged_folders(pane, &s.dragging))
                .unwrap_or_default();
        })
        .on_drag_end(|s: &mut Ui, _, _| {
            s.dragging.clear();
            s.carried = None;
            s.tab_drops.dragged_folders.clear();
        })
}

fn dragged(pane: &Pane, path: &Path, whole_selection: bool) -> Selection {
    if whole_selection && pane.selection.contains(path) {
        pane.selection.clone()
    } else {
        std::iter::once(path.to_path_buf()).collect()
    }
}

fn drag_paths(pane: &Pane, path: &Path, whole_selection: bool) -> Vec<PathBuf> {
    dragged(pane, path, whole_selection).iter().collect()
}

fn entry_opacity(s: &Ui, path: &Path) -> f32 {
    if s.dragging.contains(path) {
        DRAG_SOURCE_OPACITY
    } else if crate::clipboard::is_cut(path) || s.moving_away(path) {
        CUT_OPACITY
    } else {
        1.0
    }
}

fn with_card(
    s: &Ui,
    pane: &Pane,
    path: &Path,
    count: usize,
    card: CardStyle,
    item: rune::DragItem,
) -> rune::DragItem {
    let item = item.within_app().allow_move();
    let Some(entry) = find_entry(pane, path) else {
        return item;
    };
    let image = drag_card::image(
        card,
        drag_visual(s, pane, entry),
        &entry.name,
        count,
        display_scale(),
    );
    match image {
        Some(image) => item.image(image),
        None => item,
    }
}

fn find_entry<'a>(pane: &'a Pane, path: &Path) -> Option<&'a Entry> {
    std::iter::once(&pane.entries)
        .chain(pane.miller.iter().map(|column| &column.entries))
        .find_map(|entries| entries.find(path))
}

pub(crate) fn thumb_bounds(view: ViewMode, zoom: Option<f32>, config: &Config) -> Bounds {
    let (side, fill) = match view {
        ViewMode::List => (config.list_icon_size(), false),
        ViewMode::Grid => (zoom.unwrap_or(config.views.grid_icon_size), true),
        ViewMode::Miller => (config.miller_icon_size(), false),
    };
    Bounds {
        side,
        fill,
        scale: display_scale(),
    }
}

pub(crate) fn full_image(s: &Ui, cached: &Cached) -> rune::Image {
    s.services
        .images()
        .file(&cached.file, cached.natural, display_scale())
}

fn drag_visual(s: &Ui, pane: &Pane, entry: &Entry) -> drag_card::Visual {
    let original = |cached: &Cached| full_image(s, cached);
    if let Some(image) = pane.thumbnails.original(&entry.path(), original) {
        image.pixels();
        if image.wait().is_ok() {
            return drag_card::Visual::Picture(image);
        }
    }
    if let Some(image) = system_icon(s, &s.services.config(), entry, drag_card::VISUAL)
        && image.size().is_some()
    {
        return drag_card::Visual::Picture(image);
    }
    drag_card::Visual::Icon(builtin_icon(entry))
}

fn folder_drop(e: El, pane_id: u64, target: &Arc<Path>) -> El {
    let accept = target.clone();
    let hover = target.clone();
    let feedback = target.clone();
    let rejected = target.clone();
    let target = target.clone();
    e.on_drop_files(move |s: &mut Ui, files, tx| {
        actions::drop_files(s, pane_id, Some(target.to_path_buf()), files, tx)
    })
    .accepts_drag(move |s: &Ui, paths| actions::drop_allowed(s, &accept, paths))
    .on_drop_hover(move |s: &mut Ui, over, tx: &mut Tx| {
        actions::spring_hover(
            s,
            SpringTarget::Folder(hover.to_path_buf(), DropSite::Pane(pane_id)),
            over,
            tx,
        )
    })
    .on_drop_rejected(move |s: &mut Ui, paths, _| {
        actions::refuse_drop(s, Some(rejected.as_ref()), paths)
    })
    .drop_feedback(move |s: &Ui, info| actions::drop_feedback(s, &feedback, info))
}

fn background_drop(e: El, pane_id: u64, current: Option<PathBuf>) -> El {
    let accept = current.clone();
    let feedback = current.clone();
    let rejected = current;
    let target = accept.clone();
    e.on_drop_files(move |s: &mut Ui, files, tx| {
        actions::drop_files(s, pane_id, target.clone(), files, tx)
    })
    .accepts_drag(move |s: &Ui, paths| {
        accept
            .as_deref()
            .is_some_and(|dest| actions::drop_allowed(s, dest, paths))
    })
    .on_drop_rejected(move |s: &mut Ui, paths, _| {
        actions::refuse_drop(s, rejected.as_deref(), paths)
    })
    .drop_feedback(move |s: &Ui, info| match &feedback {
        Some(dest) => actions::drop_feedback(s, dest, info),
        None => DropFeedback::none(),
    })
}

fn selection_lit(s: &Ui, focused: bool) -> bool {
    focused
        && matches!(s.focus, crate::state::FocusArea::View)
        && !s.modal_open()
        && !s.operations_open
}

fn selection_fill(s: &Ui, k: &Kit, focused: bool) -> Color {
    if selection_lit(s, focused) {
        crate::shade::selected(k)
    } else {
        crate::shade::selected_idle(k)
    }
}

fn tile_selection_fill(s: &Ui, k: &Kit, focused: bool) -> Color {
    if selection_lit(s, focused) {
        crate::shade::selected_tile(k)
    } else {
        crate::shade::selected_idle(k)
    }
}

fn context_handler(
    pane_id: u64,
    path: Arc<Path>,
) -> impl Fn(&mut Ui, rune::PointerPress, &mut Tx) + Clone + 'static {
    move |s, point, _| actions::context_for(s, pane_id, Some(path.to_path_buf()), point)
}

fn current_folder(pane: &Pane) -> Option<PathBuf> {
    pane.location.transfer_destination()
}

fn reading(k: &Kit, size: f32) -> El {
    col().w_full().center().animated_changes().child(
        col()
            .transition(Transition::opacity())
            .enter_delay(READING_GRACE)
            .time_scale(1.0 / crate::view::ANIMATION_SPEED)
            .child(Spinner::new().size(size).build(k)),
    )
}

pub fn browser(s: &Ui, cx: &mut Cx<Ui>, pane_id: u64, focused: bool) -> El {
    let config = s.services.config();
    let k = crate::view::kit_for(s, cx);
    SCALE_BITS.store(cx.env().scale.to_bits(), Ordering::Relaxed);
    let Some(pane) = s.find_pane(pane_id) else {
        return el();
    };
    if pane.location.is_network() {
        return crate::nearby::network_page(s, cx, pane_id);
    }
    let view = pane.layout();
    if view == ViewMode::Miller {
        return crate::view::landing(col(), pane)
            .w_full()
            .h_full()
            .min_h(0.0)
            .child(place_banner(s, pane, k))
            .child(miller(s, cx, pane, &config).grow(1.0));
    }
    let measured = cx.layout_size(&format!("{}-scroll", pane.scroll_key_for()));
    let viewport = measured.unwrap_or(FALLBACK_VIEWPORT);
    let grid_width = measured.map_or(FALLBACK_GRID_WIDTH, |size| size[0]);
    let columns = if view == ViewMode::List {
        fitted_columns(&config, viewport[0], pane.shows_location())
    } else {
        Vec::new()
    };
    let header = if view == ViewMode::List {
        let header = list_header(pane, k, &config, &columns, viewport[0]);
        crate::tabs::pane_grip(header, pane_id)
    } else {
        el()
    };
    let body = if view == ViewMode::Grid {
        grid(s, pane, k, &config, focused, [grid_width, viewport[1]])
    } else {
        list(s, pane, k, &config, &columns, focused, viewport)
    };
    let draft = draft_inline(s, pane).map_or_else(el, |inline| {
        if view == ViewMode::Grid {
            let layout = grid_layout(
                grid_width,
                grid_icon_size(s, &config),
                grid_captions(pane, &config),
            );
            draft_tile(s, inline, k, grid_icon_size(s, &config), layout)
        } else {
            let icon_size = config.list_icon_size();
            let height = row_height(config.views.density, icon_size);
            draft_row(s, inline, k, icon_size, height)
        }
    });
    let dest = pane.location.transfer_destination();
    let accept = dest.clone();
    let feedback = dest.clone();
    let rejected = dest.clone();
    let area = crate::view::landing(col(), pane)
        .key(format!("browser-{pane_id}"))
        .w_full()
        .h_full()
        .min_h(0.0)
        .fill(k.c.bg_base)
        .on_drop_files(move |s: &mut Ui, files, tx| {
            actions::drop_files(s, pane_id, dest.clone(), files, tx)
        })
        .accepts_drag(move |s: &Ui, paths| {
            accept
                .as_deref()
                .is_some_and(|dest| actions::drop_allowed(s, dest, paths))
        })
        .on_drop_rejected(move |s: &mut Ui, paths, _| {
            actions::refuse_drop(s, rejected.as_deref(), paths)
        })
        .drop_feedback(move |s: &Ui, info| match &feedback {
            Some(dest) => actions::drop_feedback(s, dest, info),
            None => DropFeedback::none(),
        });
    area.child(place_banner(s, pane, k))
        .child(header)
        .child(draft)
        .child(body)
}

type Column = (SortKey, f32);

fn long_dates(config: &Config) -> bool {
    config.views.date_format == DateFormat::Iso && config.views.time_format == TimeFormat::H12
}

fn least_width(config: &Config, key: SortKey) -> f32 {
    let dated = matches!(
        key,
        SortKey::Modified | SortKey::Accessed | SortKey::Created
    );
    if dated && long_dates(config) {
        LONG_DATE_WIDTH
    } else {
        COLUMN_MIN_WIDTH
    }
}

fn fitted_columns(config: &Config, width: f32, located: bool) -> Vec<Column> {
    let usual = Columns::default();
    let place = if located {
        LOCATION_MIN_WIDTH + ROW_GAP
    } else {
        0.0
    };
    let mut available = (width - (ROW_PAD_X + LIST_INSET) * 2.0 - NAME_MIN_WIDTH - place).max(0.0);
    let visible: Vec<SortKey> = config
        .columns
        .visible_columns()
        .into_iter()
        .filter(|key| *key != SortKey::Name)
        .collect();
    let mut ranked = visible.clone();
    ranked.sort_by_key(|key| {
        COLUMN_PRIORITY
            .iter()
            .position(|p| p == key)
            .unwrap_or(COLUMN_PRIORITY.len())
    });
    let mut kept: Vec<Column> = Vec::new();
    for key in ranked {
        let least = least_width(config, key);
        let fitting = [config.columns.width(key), usual.width(key)]
            .map(|width| width.max(least))
            .into_iter()
            .find(|width| width + ROW_GAP <= available);
        if let Some(width) = fitting {
            available -= width + ROW_GAP;
            kept.push((key, width));
        }
    }
    kept.sort_by_key(|(key, _)| visible.iter().position(|shown| shown == key));
    kept
}

fn list_header(pane: &Pane, k: &Kit, config: &Config, columns: &[Column], room: f32) -> El {
    let mut header = row()
        .key("list-header")
        .w_full()
        .h(COLUMN_HEADER_HEIGHT)
        .px(ROW_PAD_X + LIST_INSET)
        .gap(ROW_GAP)
        .items_center()
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_muted)
        .fill(k.c.bg_base);
    let name = header_cell(pane.id, "Name", SortKey::Name, pane.sorting(), k, true);
    let located = pane.shows_location();
    let spare = columns.iter().fold(
        room - (ROW_PAD_X + LIST_INSET) * 2.0,
        |spare, (_, width)| spare - width - ROW_GAP,
    );
    let least_name = NAME_MIN_WIDTH
        + if located {
            LOCATION_MIN_WIDTH + ROW_GAP
        } else {
            0.0
        };
    let flexes = move |spare: f32| {
        let name = if located {
            (spare - ROW_GAP) / 2.0
        } else {
            spare
        };
        name < NAME_MAX_WIDTH
    };
    header = header.child(name.key("name").max_w(NAME_MAX_WIDTH));
    for (key, width) in columns.iter().copied() {
        let least = least_width(config, key);
        let most = (width + spare - least_name).max(least);
        let cell = el()
            .key(format!("column-{key:?}"))
            .w(width)
            .h_full()
            .child(el().w_full().h_full().child(header_cell(
                pane.id,
                column_label(pane, key),
                key,
                pane.sorting(),
                k,
                false,
            )))
            .child(
                el().absolute(
                    if flexes(spare) { 0.0 } else { width + ROW_GAP }
                        - (COLUMN_GRIP + ROW_GAP) / 2.0,
                    0.0,
                )
                .key("column-grip")
                .w(COLUMN_GRIP)
                .h_full()
                .center()
                .child(el().size(1.0, COLUMN_DIVIDER).fill(k.c.border_base))
                .cursor(rune::Cursor::ResizeEw)
                .on_drag(move |s: &mut Ui, drag, _| match drag.phase {
                    rune::Phase::Down => drag.data = width,
                    rune::Phase::Move => {
                        let pull = match (flexes(spare + width - drag.data), located) {
                            (true, true) => -2.0,
                            (true, false) => -1.0,
                            (false, _) => 1.0,
                        };
                        let next = (drag.data + drag.dx * pull).clamp(least, most);
                        s.services
                            .update_config_silent(move |c| c.columns.set_width(key, next));
                    }
                    rune::Phase::Up => s.services.save_config(),
                }),
            );
        header = header.child(cell);
    }
    if located {
        header = header.child(
            header_cell(
                pane.id,
                column_label(pane, SortKey::Location),
                SortKey::Location,
                pane.sorting(),
                k,
                true,
            )
            .key("location")
            .min_w(LOCATION_MIN_WIDTH),
        );
    }
    header
}

pub fn column_label(pane: &Pane, key: SortKey) -> &'static str {
    match key {
        SortKey::Modified if pane.location.is_trash() => "Deleted",
        SortKey::Location if pane.location.is_trash() => "Original Location",
        _ => key.label(),
    }
}

fn header_cell(
    pane_id: u64,
    label: &str,
    key: SortKey,
    sort: Option<Sort>,
    k: &Kit,
    grow: bool,
) -> El {
    let sort = sort.filter(|sort| sort.key == key);
    let active = sort.is_some();
    let mut cell = row()
        .h_full()
        .items_center()
        .gap(4.0)
        .cursor(rune::Cursor::Pointer)
        .on_press(move |s: &mut Ui| {
            s.focus_pane_id(pane_id);
            actions::sort_by(s, key)
        })
        .child(
            text(label.to_owned())
                .font(k.ty.text_xsmall_medium)
                .color(if active {
                    k.c.text_base
                } else {
                    k.c.text_muted
                }),
        );
    if let Some(sort) = sort {
        cell = cell.child(
            text(if sort.descending { "↓" } else { "↑" })
                .font(k.ty.text_xsmall)
                .color(k.c.text_muted),
        );
    }
    if matches!(key, SortKey::Size | SortKey::Items) {
        cell = cell.justify_end().pr(NUMERIC_TRAIL);
    }
    if grow {
        cell.grow(1.0).min_w(120.0)
    } else {
        cell.w_full()
    }
}

fn height_key(height: f32) -> RowKey {
    RowKey::indexed('h', height as usize)
}

fn list_row_key(pane: Option<&Pane>, row: usize, height: f32) -> RowKey {
    let place = pane.and_then(|pane| match pane.shown.rows.get(row)? {
        Row::Group(_) => Some(RowKey::indexed('g', row)),
        Row::Entry(index) => pane
            .entries
            .keys()
            .get(*index)
            .map(|key| RowKey::entry(*key)),
    });
    place.unwrap_or_else(|| height_key(height))
}

fn cursor_index(pane: &Pane) -> Option<usize> {
    pane.entries.position(pane.cursor.as_ref()?)
}

pub fn reveal_reordered_cursor(s: &mut Ui, tx: &mut Tx) {
    let pane = s.pane();
    let seat = cursor_index(pane).and_then(|i| {
        Some(CursorSeat {
            pane: pane.id,
            entry: pane.entries.keys()[i],
            row: pane.shown.row_of(i)?,
            sort: pane.sorting(),
            group: pane.group,
        })
    });
    let place = |seat: &CursorSeat| (seat.pane, seat.entry, seat.row);
    if seat.is_some() && s.cursor_seat.as_ref().map(place) == seat.as_ref().map(place) {
        return;
    }
    let (Some(old), Some(new)) = (std::mem::replace(&mut s.cursor_seat, seat), seat) else {
        return;
    };
    let reordered = (old.sort, old.group) != (new.sort, new.group);
    if (old.pane, old.entry) != (new.pane, new.entry)
        || !reordered
        || s.marquee
            .as_ref()
            .is_some_and(|drag| drag.active_in(new.pane))
    {
        return;
    }
    let row = new.row;
    let pane = s.pane();
    let Some((scroll, mut item)) = cursor_layout_keys(pane) else {
        return;
    };
    if pane.layout() == ViewMode::Grid {
        let columns = pane.grid_columns.load(Ordering::Relaxed).max(1);
        let rows = GridRows::new(pane, columns);
        let Some(key) = rows.holding(row).and_then(|i| grid_row_key(pane, &rows, i)) else {
            return;
        };
        item = format!("{}-grid-rows/{}", pane.scroll_key_for(), key.as_str());
    }
    tx.scroll_into_view_in(scroll, item);
}

pub fn cursor_layout_keys(pane: &Pane) -> Option<(String, String)> {
    let cursor = pane.cursor.as_ref()?;
    let row = RowKey::entry(pane.entries.keys()[pane.entries.position(cursor)?]);
    let scroll = format!("{}-scroll", pane.scroll_key_for());
    Some(match pane.layout() {
        ViewMode::List => {
            let item = format!("{}/{}", list_rows_key(pane), row.as_str());
            (scroll, item)
        }
        ViewMode::Grid => (scroll, tile_key(pane.id, cursor)),
        ViewMode::Miller => {
            let column = pane.miller_active.min(pane.miller.len().saturating_sub(1));
            let item = format!("{}/{}", miller_rows_key(pane.id, column), row.as_str());
            (miller_scroll_key(pane.id, column), item)
        }
    })
}

fn list_rows_key(pane: &Pane) -> String {
    format!("{}-rows", pane.scroll_key_for())
}

fn tile_key(pane_id: u64, path: &Path) -> String {
    format!("tile-{pane_id}-{}", path.to_string_lossy())
}

fn miller_rows_key(pane_id: u64, column: usize) -> String {
    format!("miller-{pane_id}-{column}-rows")
}

fn miller_scroll_key(pane_id: u64, column: usize) -> String {
    format!("miller-{pane_id}-{column}-scroll")
}

fn want(pane: &Pane, index: usize) {
    want_from(pane.wanted.as_ref(), &pane.entries, index)
}

fn want_from(wanted: Option<&Sender<u32>>, entries: &Entries, index: usize) {
    if let Some(wanted) = wanted
        && let Some(entry) = entries.get(index)
        && !(entry.has_details() && entry.has_mime())
    {
        let _ = wanted.try_send(index as u32);
    }
}

fn miller_row_key(
    pane: Option<&Pane>,
    column: usize,
    active: bool,
    row: usize,
    height: f32,
) -> RowKey {
    let place = pane.and_then(|pane| {
        let index = miller_index(pane, column, active, row)?;
        let entries = if active {
            &pane.entries
        } else {
            &pane.miller.get(column)?.entries
        };
        entries.keys().get(index).map(|key| RowKey::entry(*key))
    });
    place.unwrap_or_else(|| height_key(height))
}

fn list(
    s: &Ui,
    pane: &Pane,
    k: &'static Kit,
    config: &Arc<Config>,
    columns: &[Column],
    focused: bool,
    viewport: [f32; 2],
) -> El {
    if pane.opening() {
        return reading(k, READING_SPINNER_SIZE).h_full();
    }
    let count = pane.shown.rows.len();
    let icon_size = config.list_icon_size();
    let height = row_height(config.views.density, icon_size);
    let version = (pane.shown.stamp(), height.to_bits());
    pane.show_lines(viewport[1], height);
    let key_prefix = pane.id;
    let cfg = config.clone();
    let cols = columns.to_vec();
    let selected_key = cursor_index(pane).map(|i| RowKey::entry(pane.entries.keys()[i]));
    let reveal = s.marquee.as_ref().is_none_or(|m| !m.active_in(pane.id));
    let grouped = pane.shown.headers() > 0;
    let shown = pane.shown.clone();
    let rows = col()
        .key(list_rows_key(pane))
        .role("listbox")
        .label(pane.location.title())
        .multiselectable(true)
        .w_full()
        .px(LIST_INSET)
        .py(LIST_INSET)
        .growth(GrowthSpec::default())
        .virtual_rows_key_with(
            count + 1,
            height,
            move |s: &Ui, i, emit| {
                emit(list_row_key(s.find_pane(key_prefix), i, height).as_str());
            },
            move |s: &Ui, i| {
                let Some(pane) = s.find_pane(key_prefix) else {
                    return el();
                };
                match pane.shown.rows.get(i) {
                    Some(Row::Group(label)) => group_header(label, k),
                    Some(Row::Entry(index)) => {
                        let joined = |j: Option<usize>| {
                            j.and_then(|j| pane.shown.rows.get(j))
                                .is_some_and(|row| match row {
                                    Row::Entry(other) => pane.is_selected(*other),
                                    Row::Group(_) => false,
                                })
                        };
                        list_row(
                            s,
                            pane,
                            *index,
                            k,
                            &cfg,
                            &cols,
                            icon_size,
                            viewport[0],
                            height,
                            focused,
                            [joined(i.checked_sub(1)), joined(Some(i + 1))],
                        )
                    }
                    None => el(),
                }
            },
        )
        .virtual_rows_version(version)
        .virtual_row_heights(move |s: &Ui, i| {
            let header = || {
                let row = s.find_pane(key_prefix).and_then(|p| p.shown.rows.get(i));
                matches!(row, Some(Row::Group(_)))
            };
            if i == count {
                0.0
            } else if grouped && header() {
                GROUP_HEADER_HEIGHT
            } else {
                height
            }
        })
        .virtual_row_heights_version(version)
        .virtual_row_set_pos(move |i| match shown.rows.get(i)? {
            Row::Entry(_) => Some((i - shown.headers_before(i) + 1, Some(shown.order.len()))),
            Row::Group(_) => None,
        })
        .reveal_selected(reveal)
        .virtual_selected_row(selected_key.as_ref().map(RowKey::as_str));
    if pane.shown.rows.is_empty() && !pane.loading {
        return pane_scroll(pane).child(empty_state(s, pane, k));
    }
    marquee::attach(
        pane_scroll(pane),
        rows,
        s,
        k,
        key_prefix,
        format!("{}-scroll", pane.scroll_key_for()),
        marquee::Layout::List {
            width: viewport[0],
            row_height: height,
        },
        viewport[1],
    )
}

fn group_header(label: &str, k: &Kit) -> El {
    col()
        .role("heading")
        .label(label.to_owned())
        .w_full()
        .h(GROUP_HEADER_HEIGHT)
        .justify_end()
        .px(10.0)
        .gap(2.0)
        .child(
            text(label.to_owned())
                .font(k.ty.small_medium)
                .color(k.c.text_muted)
                .a11y_hidden(),
        )
        .child(el().h(1.0).w_full().fill(k.c.border_muted))
}

#[allow(clippy::too_many_arguments)]
fn list_row(
    s: &Ui,
    pane: &Pane,
    index: usize,
    k: &Kit,
    config: &Config,
    columns: &[Column],
    icon_size: f32,
    width: f32,
    height: f32,
    focused: bool,
    joined: [bool; 2],
) -> El {
    let entry = &pane.entries[index];
    want(pane, index);
    let path: Arc<Path> = entry.path().into();
    let selected = pane.is_selected(index);
    let carries = selected && s.marquee.is_none();
    let pane_id = pane.id;
    let dropping = entry.is_dir_like() && is_drop_target(s, pane_id, &path);
    let press = {
        let path = path.clone();
        move |s: &mut Ui, tx: &mut Tx| {
            actions::click_entry(s, pane_id, path.to_path_buf(), tx.mods())
        }
    };
    let open = {
        let path = path.clone();
        move |s: &mut Ui, tx: &mut Tx| actions::double_click_entry(s, path.to_path_buf(), tx.mods())
    };
    let context = context_handler(pane_id, path.clone());
    let mut r = hoverable(
        k,
        row()
            .key(format!("{}-row", path.to_string_lossy()))
            .role("option")
            .label(entry.name.clone())
            .checked(selected)
            .w_full()
            .h(height)
            .px(ROW_PAD_X)
            .gap(ROW_GAP)
            .items_center()
            .cursor(rune::Cursor::Default)
            .radius(k.radius.md),
    )
    .fill(if dropping {
        crate::shade::drop_target(k)
    } else if selected {
        selection_fill(s, k, focused)
    } else {
        Color::TRANSPARENT
    })
    .on_press(press.clone())
    .on_double_press(open.clone())
    .on_secondary_press(context);
    if selected && !dropping && joined.contains(&true) {
        let [top, bottom] = joined.map(|j| if j { 0.0 } else { k.radius.md });
        r = r.corners([top, top, bottom, bottom]);
    }
    if carries {
        r = drag_source(r, s, k, pane_id, &path, true);
    } else {
        r = marquee::from_row(
            r,
            pane_id,
            format!("{}-scroll", pane.scroll_key_for()),
            marquee::Layout::List {
                width,
                row_height: height,
            },
        );
    }
    if dropping {
        r = r.border(1.0, k.c.border_focus);
    } else if pane.shows_focus_ring(&path) {
        r = r.border(1.0, k.c.border_strong);
    }
    if entry.is_dir_like() {
        r = folder_drop(r, pane_id, &path);
    }
    if entry.is_dir_like()
        && !pane.location.is_archive()
        && !pane.folder_sizes.contains_key(&*path)
        && config.views.calculate_folder_sizes
    {
        s.services.request_folder_size(
            s.id,
            pane_id,
            path.to_path_buf(),
            config.views.folder_size_limit,
        );
    }
    let item = row()
        .key(format!("{}-item", path.to_string_lossy()))
        .gap(ROW_GAP)
        .items_center()
        .shrink()
        .cursor(rune::Cursor::Default)
        .child(entry_visual(
            s, pane, entry, &path, k, config, icon_size, false,
        ));
    let item = match renaming(s, pane_id, &path) {
        Some(inline) => item.grow(1.0).child(
            inline_input(inline, k, height - ROW_INPUT_INSET * 2.0, false)
                .grow(1.0)
                .shrink()
                .min_w(0.0),
        ),
        None => item.child(name_text(entry, k, config).shrink()),
    };
    let item = if carries {
        item
    } else {
        drag_source(item, s, k, pane_id, &path, true)
            .role("none")
            .focusable(false)
            .on_press(press)
            .on_double_press(open)
            .on_secondary_press(context_handler(pane_id, path.clone()))
    };
    let located = pane.shows_location();
    let name_cell = row()
        .key("name")
        .grow(1.0)
        .min_w(120.0)
        .max_w(NAME_MAX_WIDTH)
        .items_center()
        .child(no_autoscroll(item));
    r = r.child(name_cell);
    for (key, width) in columns.iter().copied() {
        r = r.child(
            row()
                .key(format!("column-{key:?}"))
                .w(width)
                .items_center()
                .child(
                    text(detail_value(entry, key, config))
                        .font(k.ty.text_small)
                        .color(if selected && selection_lit(s, focused) {
                            k.c.text_base
                        } else {
                            k.c.text_muted
                        })
                        .truncate()
                        .w_full()
                        .pr(if matches!(key, SortKey::Size | SortKey::Items) {
                            NUMERIC_TRAIL
                        } else {
                            0.0
                        })
                        .align(if matches!(key, SortKey::Size | SortKey::Items) {
                            Align::End
                        } else {
                            Align::Start
                        }),
                ),
        );
    }
    if located {
        let parent = entry
            .place()
            .parent()
            .map(tally_core::location::display_local)
            .unwrap_or_default();
        r = r.child(
            row()
                .key("location")
                .grow(1.0)
                .min_w(LOCATION_MIN_WIDTH)
                .pr(ROW_PAD_X)
                .items_center()
                .child(
                    text(parent)
                        .font(k.ty.text_small)
                        .color(k.c.text_muted)
                        .truncate_middle(),
                ),
        );
    }
    r
}

fn renaming<'a>(s: &'a Ui, pane_id: u64, path: &Path) -> Option<&'a InlineEdit> {
    s.inline_edit.as_ref().filter(|inline| {
        inline.pane == pane_id
            && inline.spot == InlineSpot::List
            && matches!(&inline.kind, InlineKind::Rename(p) if p == path)
    })
}

pub fn inline_input(inline: &InlineEdit, k: &Kit, height: f32, invalid: bool) -> El {
    TextInput::new(&inline.edit)
        .invalid(invalid)
        .width(None)
        .label("Name")
        .height(height)
        .autofocus()
        .on_edit(|s: &mut Ui| match &mut s.inline_edit {
            Some(inline) => &mut inline.edit,
            None => stray(&mut s.stray),
        })
        .on_submit(|s: &mut Ui, _| actions::submit_inline_edit(s))
        .on_focus_change(|s: &mut Ui, focused, _| {
            if !focused && s.field_menu.is_none() {
                actions::commit_inline_edit(s);
            }
        })
        .on_key(|s: &mut Ui, ev, tx| {
            if matches!(&ev.key, rune::Key::Escape) {
                actions::cancel_inline_edit(s);
                crate::keys::back_to_pane(s, tx);
                true
            } else {
                false
            }
        })
        .build(k)
        .key("inline-name")
        .focus_return(crate::state::pane_focus_key(inline.pane))
}

fn draft_entry(inline: &InlineEdit) -> Entry {
    let folder = !matches!(inline.kind, InlineKind::NewFile);
    let mut entry = Entry::from_archive(Path::new("/"), &[], String::new(), folder, 0, None, 0);
    entry.rename(inline.edit.text.as_ref());
    entry
}

fn draft_inline<'a>(s: &'a Ui, pane: &Pane) -> Option<&'a InlineEdit> {
    s.inline_edit
        .as_ref()
        .filter(|inline| inline.pane == pane.id && !matches!(inline.kind, InlineKind::Rename(_)))
}

fn draft_row(s: &Ui, inline: &InlineEdit, k: &Kit, icon_size: f32, height: f32) -> El {
    row()
        .key("inline-draft")
        .w_full()
        .h(height)
        .px(ROW_PAD_X)
        .gap(ROW_GAP)
        .items_center()
        .child(entry_icon(s, &draft_entry(inline), icon_size, false))
        .child(inline_input(inline, k, height - ROW_INPUT_INSET * 2.0, false).grow(1.0))
}

fn draft_tile(s: &Ui, inline: &InlineEdit, k: &Kit, icon_size: f32, layout: GridLayout) -> El {
    row().w_full().px(GRID_PAD).py(GRID_ROW_GAP / 2.0).child(
        col()
            .key("inline-draft")
            .size(layout.tile_w, layout.tile_h)
            .padding(TILE_PAD)
            .gap(TILE_PAD)
            .center()
            .child(el().size(icon_size, icon_size).center().child(entry_icon(
                s,
                &draft_entry(inline),
                icon_size,
                true,
            )))
            .child(inline_input(inline, k, TILE_INPUT_HEIGHT, false)),
    )
}

fn name_text(entry: &Entry, k: &Kit, config: &Config) -> El {
    let mut t = text(entry.name.clone())
        .font(k.ty.ui_compact)
        .color(k.c.text_base)
        .help_when_truncated(crate::view::wrappable(&entry.name));
    t = match config.views.filename_truncation {
        tally_core::config::FilenameTruncation::Middle => t.truncate_middle(),
        tally_core::config::FilenameTruncation::End => t.truncate(),
    };
    t
}

fn pane_scroll(pane: &Pane) -> El {
    let id = pane.id;
    background_drop(
        col()
            .key(format!("{}-scroll", pane.scroll_key_for()))
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .scroll_anchor_off_top()
            .role("none")
            .focusable(false)
            .scroll_margin(match (&pane.group, pane.layout()) {
                (GroupKey::None, ViewMode::Grid) => GRID_PAD,
                (GroupKey::None, _) => LIST_INSET,
                _ => GROUP_HEADER_HEIGHT,
            })
            .on_press(move |s: &mut Ui| {
                s.focus_pane_id(id);
                s.pane_mut().clear_selection()
            })
            .on_secondary_press(move |s: &mut Ui, point, _| {
                actions::context_for(s, id, None, point)
            })
            .on_wheel(move |s: &mut Ui, ev, _| {
                if ev.mods.cmd || ev.mods.ctrl {
                    actions::zoom(s, wheel_zoom(ev.dy));
                    true
                } else {
                    false
                }
            }),
        pane.id,
        current_folder(pane),
    )
}

fn tile_row(layout: GridLayout) -> El {
    row()
        .w_full()
        .h(layout.tile_h + GRID_ROW_GAP)
        .px(GRID_PAD)
        .items_start()
}

fn tile_cell(layout: GridLayout, path: &Path, tile: El) -> El {
    row()
        .key(format!("cell-{}", path.to_string_lossy()))
        .size(layout.cell_w, layout.tile_h)
        .justify_center()
        .items_start()
        .child(tile)
}

fn grid(
    s: &Ui,
    pane: &Pane,
    k: &'static Kit,
    config: &Arc<Config>,
    focused: bool,
    [width, viewport_h]: [f32; 2],
) -> El {
    if pane.opening() {
        return reading(k, READING_SPINNER_SIZE).h_full();
    }
    let layout = grid_layout(
        width,
        grid_icon_size(s, config),
        grid_captions(pane, config),
    );
    pane.grid_columns
        .store(layout.columns, std::sync::atomic::Ordering::Relaxed);
    let columns = layout.columns;
    let grid_rows = Arc::new(GridRows::new(pane, columns));
    let grouped = pane.shown.headers() > 0;
    let row_height = layout.tile_h + GRID_ROW_GAP;
    pane.show_lines(viewport_h, row_height);
    let version = (pane.shown.stamp(), columns, row_height.to_bits());
    let key_prefix = pane.id;
    let cfg = config.clone();
    let source = grid_rows.clone();
    let source_key = grid_rows.clone();
    let heights = grid_rows.clone();
    let selected_key = cursor_index(pane)
        .and_then(|i| pane.shown.row_of(i))
        .and_then(|row| grid_row_key(pane, &grid_rows, grid_rows.holding(row)?));
    let reveal = s.marquee.as_ref().is_none_or(|m| !m.active_in(pane.id));
    let pad = if grouped { 0.0 } else { GRID_PAD };
    let rows = col()
        .key(format!("{}-grid-rows", pane.scroll_key_for()))
        .role("listbox")
        .label(pane.location.title())
        .multiselectable(true)
        .w_full()
        .pt(pad)
        .pb(pad)
        .growth(GrowthSpec::default())
        .virtual_rows_key_with(
            grid_rows.count + 1,
            row_height,
            move |s: &Ui, index, emit| {
                let key = s
                    .find_pane(key_prefix)
                    .and_then(|pane| grid_row_key(pane, &source_key, index))
                    .unwrap_or_else(|| height_key(row_height));
                emit(key.as_str());
            },
            move |s: &Ui, index| {
                let Some(pane) = s.find_pane(key_prefix) else {
                    return el();
                };
                match source.get(index) {
                    Some(GridRow::Group(header)) => match &pane.shown.rows[header] {
                        Row::Group(label) => {
                            row().w_full().px(GRID_PAD).child(group_header(label, k))
                        }
                        Row::Entry(_) => el(),
                    },
                    Some(GridRow::Tiles(tiles)) => {
                        let mut r = tile_row(layout);
                        for row in &pane.shown.rows[tiles] {
                            if let Row::Entry(i) = row {
                                r = r.child(grid_tile(s, pane, *i, k, &cfg, layout, focused));
                            }
                        }
                        r
                    }
                    None => el(),
                }
            },
        )
        .virtual_rows_version(version)
        .virtual_row_heights(move |_s: &Ui, index| match heights.get(index) {
            Some(GridRow::Group(_)) => GROUP_HEADER_HEIGHT,
            Some(GridRow::Tiles(_)) => row_height,
            None => 0.0,
        })
        .virtual_row_heights_version(version)
        .virtual_row_set_pos(|_| None)
        .reveal_selected(reveal)
        .virtual_selected_row(selected_key.as_ref().map(RowKey::as_str));
    if pane.shown.rows.is_empty() && !pane.loading {
        return pane_scroll(pane).child(empty_state(s, pane, k));
    }
    marquee::attach(
        pane_scroll(pane),
        rows,
        s,
        k,
        key_prefix,
        format!("{}-scroll", pane.scroll_key_for()),
        marquee::Layout::Grid(layout),
        viewport_h,
    )
}

fn grid_icon_size(s: &Ui, config: &Config) -> f32 {
    s.icon_size.unwrap_or(config.views.grid_icon_size)
}

fn grid_tile(
    s: &Ui,
    pane: &Pane,
    index: usize,
    k: &Kit,
    config: &Config,
    layout: GridLayout,
    focused: bool,
) -> El {
    let entry = &pane.entries[index];
    want(pane, index);
    let path: Arc<Path> = entry.path().into();
    let selected = pane.is_selected(index);
    let pane_id = pane.id;
    let icon_size = grid_icon_size(s, config);
    let dropping = entry.is_dir_like() && is_drop_target(s, pane_id, &path);
    if entry.is_dir_like()
        && !pane.location.is_archive()
        && !pane.folder_sizes.contains_key(&*path)
        && config.views.calculate_folder_sizes
    {
        s.services.request_folder_size(
            s.id,
            pane_id,
            path.to_path_buf(),
            config.views.folder_size_limit,
        );
    }
    let mut tile = no_autoscroll(hoverable(
        k,
        col()
            .key(tile_key(pane_id, &path))
            .role("option")
            .label(entry.name.clone())
            .checked(selected)
            .w(layout.tile_w)
            .max_h(layout.tile_h)
            .padding(TILE_PAD)
            .gap(TILE_PAD)
            .items_center()
            .radius(k.radius.md),
    ))
    .fill(if dropping {
        crate::shade::drop_target(k)
    } else if selected {
        tile_selection_fill(s, k, focused)
    } else {
        Color::TRANSPARENT
    })
    .cursor(rune::Cursor::Default)
    .on_press({
        let path = path.clone();
        move |s: &mut Ui, tx: &mut Tx| {
            actions::click_entry(s, pane_id, path.to_path_buf(), tx.mods())
        }
    })
    .on_double_press({
        let path = path.clone();
        move |s: &mut Ui, tx: &mut Tx| actions::double_click_entry(s, path.to_path_buf(), tx.mods())
    })
    .on_secondary_press(context_handler(pane_id, path.clone()));
    if let Some(row) = pane.shown.row_of(index) {
        let place = row - pane.shown.headers_before(row);
        tile = tile.position_in_set(place + 1, pane.shown.order.len());
    }
    tile = drag_source(tile, s, k, pane_id, &path, true);
    if dropping {
        tile = tile.border(1.0, k.c.border_focus);
    } else if pane.shows_focus_ring(&path) {
        tile = tile.border(1.0, k.c.border_strong);
    }
    if entry.is_dir_like() {
        tile = folder_drop(tile, pane_id, &path);
    }
    tile = tile.child(entry_visual(
        s, pane, entry, &path, k, config, icon_size, true,
    ));
    let mut label = text(entry.name.clone())
        .font(k.ty.text_small)
        .color(k.c.text_base)
        .align(Align::Center)
        .w_full()
        .max_lines(2)
        .wrap_anywhere()
        .help_when_truncated(crate::view::wrappable(&entry.name));
    label = match config.views.filename_truncation {
        tally_core::config::FilenameTruncation::Middle => label.elide_middle(),
        tally_core::config::FilenameTruncation::End => label,
    };
    tile = match renaming(s, pane_id, &path) {
        Some(inline) => tile.child(inline_input(inline, k, TILE_INPUT_HEIGHT, false)),
        None => tile.child(label),
    };
    let mut captions = Vec::new();
    if pane.search.is_some() {
        captions.push(
            path.parent()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        );
    }
    if config.views.show_size_caption {
        captions.push(detail_value(entry, SortKey::Size, config));
    }
    if config.views.show_type_caption {
        captions.extend(entry.known_type_label());
    }
    if config.views.show_modified_caption && entry.has_details() {
        let when = format_time(
            entry.modified,
            config.views.date_format,
            config.views.time_format,
        );
        captions.push(match when.split_once(' ') {
            Some((day, _)) if long_dates(config) => day.to_owned(),
            _ => when,
        });
    }
    if !captions.is_empty() {
        tile = tile.child(col().w_full().children(captions.into_iter().map(|caption| {
            text(caption)
                .font(k.ty.text_xsmall)
                .color(k.c.text_muted)
                .align(Align::Center)
                .w_full()
                .truncate_middle()
        })));
    }
    tile_cell(layout, &path, tile)
}

static USER_DIRS: OnceLock<tally_core::xdg::UserDirs> = OnceLock::new();

pub fn learn_user_dirs() {
    USER_DIRS.get_or_init(tally_core::xdg::UserDirs::load);
}

fn special_folder_icons(path: &Path) -> &'static [&'static str] {
    let Some(dirs) = USER_DIRS.get() else {
        return &[];
    };
    if path == dirs.home {
        return &["user-home", "folder-home"];
    }
    let matches = |dir: &Option<PathBuf>| dir.as_deref() == Some(path);
    if matches(&dirs.desktop) {
        &["user-desktop", "folder-desktop"]
    } else if matches(&dirs.documents) {
        &["folder-documents"]
    } else if matches(&dirs.downloads) {
        &["folder-download", "folder-downloads"]
    } else if matches(&dirs.music) {
        &["folder-music"]
    } else if matches(&dirs.pictures) {
        &["folder-pictures"]
    } else if matches(&dirs.videos) {
        &["folder-videos"]
    } else if matches(&dirs.public) {
        &["folder-publicshare"]
    } else if matches(&dirs.templates) {
        &["folder-templates"]
    } else if matches(&dirs.projects) {
        &["folder-projects"]
    } else {
        &[]
    }
}

fn folder_icon_names(path: &Path) -> Vec<&'static str> {
    special_folder_icons(path)
        .iter()
        .copied()
        .chain(["folder", "inode-directory"])
        .collect()
}

struct Emblem {
    name: &'static str,
    png: &'static [u8],
}

#[allow(clippy::too_many_arguments)]
fn entry_visual(
    s: &Ui,
    pane: &Pane,
    entry: &Entry,
    path: &Path,
    k: &Kit,
    config: &Config,
    size: f32,
    tile: bool,
) -> El {
    let bounds = Bounds {
        side: size,
        fill: tile,
        scale: display_scale(),
    };
    let thumb = pane.thumbnails.sized(path, bounds, |cached| {
        bounds.load(s.services.images(), cached)
    });
    if pane.thumbnails.get(path).is_none()
        && entry.has_details()
        && !entry.is_dir_like()
        && (entry.is_symlink() || config.thumbnails.allows(entry.size))
    {
        s.services.request_thumbnail(
            s.id,
            Some(pane.id),
            path.to_path_buf(),
            false,
            &config.thumbnails,
            (entry.size, entry.modified),
        );
    }
    let visual = match &thumb {
        Some(image) if tile => el()
            .size(size, size)
            .radius(k.radius.md)
            .clip_rounded(k.radius.md)
            .pixels_fit(image.pixels(), rune::SurfaceFit::Fill),
        Some(image) => el().size(size, size).center().child(
            el().size(size, size)
                .radius(k.radius.sm)
                .clip_rounded(k.radius.sm)
                .pixels_fit(image.pixels(), rune::SurfaceFit::Fit),
        ),
        None if tile => el()
            .size(size, size)
            .center()
            .child(icon_of(s, config, entry, size, true)),
        None => icon_of(s, config, entry, size, false),
    };
    if !config.views.show_emblems {
        return visual;
    }
    let emblem = if entry.is_symlink() {
        &LINK_EMBLEM
    } else if entry.is_dir()
        && s.drives
            .iter()
            .any(|d| d.mountpoint.as_deref() == Some(path))
    {
        &DRIVE_EMBLEM
    } else {
        return visual;
    };
    let side = EMBLEM_SIZE.min(size * 0.6);
    let inset = if tile {
        (size * EMBLEM_TILE_INSET).round()
    } else {
        0.0
    };
    let image = image_in(s, config, &[emblem.name], side).unwrap_or_else(|| {
        s.services
            .images()
            .load_scaled(emblem.png, side, display_scale())
    });
    let badge = el()
        .size(side, side)
        .pixels_fit(image.pixels(), rune::SurfaceFit::Fit);
    el().size(size, size)
        .child(visual)
        .child(badge.absolute(inset, size - side - inset))
}

struct IconKey {
    names: Box<[Box<str>]>,
    theme: Option<Box<str>>,
    size_bits: u32,
    scale_bits: u32,
}

impl IconKey {
    fn new(names: &[&str], theme: Option<&str>, size_bits: u32, scale_bits: u32) -> Self {
        Self {
            names: names.iter().map(|&name| Box::from(name)).collect(),
            theme: theme.map(Box::from),
            size_bits,
            scale_bits,
        }
    }

    fn matches(
        &self,
        names: &[&str],
        theme: Option<&str>,
        size_bits: u32,
        scale_bits: u32,
    ) -> bool {
        self.size_bits == size_bits
            && self.scale_bits == scale_bits
            && self.theme.as_deref() == theme
            && self.names.len() == names.len()
            && self.names.iter().zip(names).all(|(a, b)| a.as_ref() == *b)
    }
}

struct CachedIcon {
    key: IconKey,
    used: u64,
    image: rune::Image,
}

pub(crate) struct ThemedIconCache {
    cap: usize,
    tick: u64,
    len: usize,
    buckets: std::collections::HashMap<u64, Vec<CachedIcon>>,
}

impl Default for ThemedIconCache {
    fn default() -> Self {
        Self::new(THEMED_ICON_CACHE_CAP)
    }
}

impl ThemedIconCache {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            cap,
            tick: 0,
            len: 0,
            buckets: std::collections::HashMap::new(),
        }
    }

    pub(crate) fn clear(&mut self) {
        self.tick = 0;
        self.len = 0;
        self.buckets.clear();
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn get(
        &mut self,
        names: &[&str],
        theme: Option<&str>,
        size: f32,
        scale: f32,
    ) -> Option<rune::Image> {
        if self.cap == 0 {
            return None;
        }
        let size_bits = f32_bits(size);
        let scale_bits = f32_bits(scale);
        let hash = icon_key_hash(names, theme, size_bits, scale_bits);
        let bucket = self.buckets.get_mut(&hash)?;
        let entry = bucket
            .iter_mut()
            .find(|entry| entry.key.matches(names, theme, size_bits, scale_bits))?;
        self.tick = self.tick.wrapping_add(1);
        entry.used = self.tick;
        Some(entry.image.clone())
    }

    pub(crate) fn insert(
        &mut self,
        names: &[&str],
        theme: Option<&str>,
        size: f32,
        scale: f32,
        image: rune::Image,
    ) {
        if self.cap == 0 {
            return;
        }
        let size_bits = f32_bits(size);
        let scale_bits = f32_bits(scale);
        let hash = icon_key_hash(names, theme, size_bits, scale_bits);
        self.tick = self.tick.wrapping_add(1);
        let now = self.tick;
        if let Some(bucket) = self.buckets.get_mut(&hash)
            && let Some(entry) = bucket
                .iter_mut()
                .find(|entry| entry.key.matches(names, theme, size_bits, scale_bits))
        {
            entry.used = now;
            return;
        }
        if self.len >= self.cap {
            self.evict_lru();
        }
        self.buckets.entry(hash).or_default().push(CachedIcon {
            key: IconKey::new(names, theme, size_bits, scale_bits),
            used: now,
            image,
        });
        self.len += 1;
    }

    fn evict_lru(&mut self) {
        let mut oldest: Option<(u64, usize, u64)> = None;
        for (&hash, bucket) in &self.buckets {
            for (index, entry) in bucket.iter().enumerate() {
                if oldest.is_none_or(|(_, _, used)| entry.used < used) {
                    oldest = Some((hash, index, entry.used));
                }
            }
        }
        if let Some((hash, index, _)) = oldest
            && let Some(bucket) = self.buckets.get_mut(&hash)
        {
            bucket.swap_remove(index);
            self.len -= 1;
            if bucket.is_empty() {
                self.buckets.remove(&hash);
            }
        }
    }
}

fn f32_bits(value: f32) -> u32 {
    if value == 0.0 {
        0.0f32.to_bits()
    } else {
        value.to_bits()
    }
}

fn icon_key_hash(names: &[&str], theme: Option<&str>, size_bits: u32, scale_bits: u32) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    names.hash(&mut hasher);
    theme.hash(&mut hasher);
    size_bits.hash(&mut hasher);
    scale_bits.hash(&mut hasher);
    hasher.finish()
}

fn cached_themed_icon(s: &Ui, names: &[&str], size: f32) -> rune::Image {
    s.services.themed_icon(names, None, size, display_scale())
}

fn system_icon(s: &Ui, config: &Config, entry: &Entry, side: f32) -> Option<rune::Image> {
    if config.appearance.icon_theme != IconTheme::System {
        return None;
    }
    let known = entry
        .known_mime()
        .filter(|mime| !entry.is_dir_like() && !mime.is_empty())
        .and_then(tally_core::xdg::known_mime_icons);
    let image = match &known {
        Some(names) => {
            let refs: Vec<&str> = names.iter().map(String::as_str).collect();
            cached_themed_icon(s, &refs, side)
        }
        None if entry.is_dir_like() => {
            let refs = folder_icon_names(&entry.path());
            cached_themed_icon(s, &refs, side)
        }
        None => cached_themed_icon(s, GENERIC_ICON_NAMES, side),
    };
    (!image.is_not_found()).then_some(image)
}

pub(crate) const CHEVRON_NAMES: [&str; 2] = ["go-next-symbolic", "pan-end-symbolic"];

pub(crate) fn theme_image(s: &Ui, names: &[&str], size: f32) -> Option<rune::Image> {
    image_in(s, &s.services.config(), names, size)
}

fn image_in(s: &Ui, config: &Config, names: &[&str], size: f32) -> Option<rune::Image> {
    if names.is_empty() || config.appearance.icon_theme != IconTheme::System {
        return None;
    }
    let image = cached_themed_icon(s, names, size);
    (!image.is_not_found()).then_some(image)
}

pub(crate) fn folder_icon(s: &Ui, path: &Path, size: f32) -> El {
    match theme_image(s, &folder_icon_names(path), size) {
        Some(image) => el()
            .size(size, size)
            .pixels_fit(image.pixels(), rune::SurfaceFit::Fit),
        None => rune::icon(
            file_icons::folder(&crate::diagnostics::shown_name(path), false),
            size,
        ),
    }
}

pub(crate) fn theme_glyph(
    s: &Ui,
    names: &[&str],
    fallback: &'static rune::Icon,
    size: f32,
    color: Color,
) -> El {
    glyph(s, &s.services.config(), names, fallback, size, color)
}

fn glyph(
    s: &Ui,
    config: &Config,
    names: &[&str],
    fallback: &'static rune::Icon,
    size: f32,
    color: Color,
) -> El {
    match image_in(s, config, names, size) {
        Some(image) => el()
            .size(size, size)
            .pixels_fit(image.pixels(), rune::SurfaceFit::Fit)
            .pixels_tint(color),
        None => rune::icon(fallback, size).color(color),
    }
}

fn builtin_icon(entry: &Entry) -> &'static rune::Icon {
    if entry.is_dir_like() {
        file_icons::folder(&entry.name, false)
    } else if entry.is_symlink() {
        file_icons::file("link")
    } else {
        file_icons::file(&entry.name)
    }
}

pub(crate) fn entry_icon(s: &Ui, entry: &Entry, size: f32, tile: bool) -> El {
    icon_of(s, &s.services.config(), entry, size, tile)
}

fn icon_of(s: &Ui, config: &Config, entry: &Entry, size: f32, tile: bool) -> El {
    let side = size.round();
    if let Some(image) = system_icon(s, config, entry, side) {
        return el()
            .size(side, side)
            .pixels_fit(image.pixels(), rune::SurfaceFit::Fit);
    }
    let size = if tile {
        (size * TILE_ICON_GLYPH_SCALE).min(TILE_ICON_GLYPH_MAX)
    } else {
        size
    };
    rune::icon(builtin_icon(entry), size)
}

pub fn items_label(items: u64, partial: bool) -> String {
    match items {
        0 if !partial => "Empty".into(),
        1 if !partial => "1 item".into(),
        n => format!("{} items", items_count(n, partial)),
    }
}

pub fn items_count(items: u64, partial: bool) -> String {
    match items {
        n if !partial => n.to_string(),
        0 => "0+".into(),
        n if n % MILLION == 0 => format!("{}M+", n / MILLION),
        n if n % THOUSAND == 0 => format!("{}k+", n / THOUSAND),
        n => format!("{n}+"),
    }
}

pub fn size_label(size: u64, partial: bool) -> String {
    format!("{}{}", format_size(size), if partial { "+" } else { "" })
}

fn detail_value(entry: &Entry, key: SortKey, config: &Config) -> String {
    let named = matches!(
        key,
        SortKey::Name | SortKey::Type | SortKey::Location | SortKey::Items
    );
    if !named && !entry.has_details() {
        return String::new();
    }
    let views = &config.views;
    let time = |at| format_time(at, views.date_format, views.time_format);
    match key {
        SortKey::Name => entry.name.to_string(),
        SortKey::Type => entry.known_type_label().unwrap_or_default(),
        SortKey::Size => {
            if entry.is_dir_like() {
                let found = entry.folder();
                let label = |items| items_label(items, found.partial);
                found.items.map(label).unwrap_or_default()
            } else {
                format_size(entry.size)
            }
        }
        SortKey::Modified => time(entry.modified),
        SortKey::Accessed => time(entry.accessed),
        SortKey::Created => time(entry.created),
        SortKey::Owner => entry.owner(),
        SortKey::Group => entry.group(),
        SortKey::Permissions => entry.permissions(),
        SortKey::Location => entry
            .place()
            .parent()
            .map(tally_core::location::display_local)
            .unwrap_or_default(),
        SortKey::Items => {
            let found = entry.folder();
            let count = |items| items_count(items, found.partial);
            found.items.map(count).unwrap_or_default()
        }
    }
}

fn empty_state(s: &Ui, pane: &Pane, k: &Kit) -> El {
    if pane.locked() {
        let pane_id = pane.id;
        return col()
            .w_full()
            .h_full()
            .center()
            .gap(12.0)
            .child(rune::icon(&crate::lucide::LOCK, 32.0).color(k.c.icon_muted))
            .child(
                text(tally_core::archive::PASSWORD_NEEDED)
                    .font(k.ty.ui)
                    .color(k.c.text_muted),
            )
            .child(
                rune_kit::Button::new("Enter Password…")
                    .variant(rune_kit::ButtonVariant::Neutral)
                    .on_press(move |s: &mut Ui| actions::ask_to_unlock(s, pane_id))
                    .build(k)
                    .press_scale(crate::view::PRESS_SCALE)
                    .key("pane-unlock"),
            );
    }
    if let Some(error) = &pane.error {
        if let tally_core::location::Location::Remote { uri, .. } = &pane.location
            && let Some(need) = s.missing.for_address(uri)
        {
            return col()
                .w_full()
                .h_full()
                .center()
                .px(16.0)
                .gap(12.0)
                .child(rune::icon(&crate::lucide::SERVER, 32.0).color(k.c.icon_muted))
                .child(
                    text(format!("Install {} to open this address", need.label()))
                        .font(k.ty.ui)
                        .color(k.c.text_muted)
                        .center(),
                )
                .children(s.missing.command(need).map(|command| {
                    el().w_full()
                        .max_w(NEED_WIDTH)
                        .child(crate::bundled::command_line(k, command))
                }));
        }
        let location = pane.location.clone();
        let err = error.clone();
        let display_error = crate::diagnostics::sanitize_text(&crate::diagnostics::folder_problem(
            &location, error,
        ));
        return col()
            .w_full()
            .h_full()
            .center()
            .gap(12.0)
            .child(rune::icon(&crate::lucide::CIRCLE_X, 32.0).color(k.c.danger.icon))
            .child(
                text(display_error)
                    .font(k.ty.ui)
                    .color(k.c.text_muted)
                    .wrap()
                    .max_w(420.0),
            )
            .child(
                rune_kit::Button::new("More Info")
                    .variant(rune_kit::ButtonVariant::Neutral)
                    .on_press(move |s: &mut Ui| {
                        let report = crate::diagnostics::ErrorReport::new(
                            "Could not open folder",
                            err.clone(),
                        )
                        .operation("Open Folder")
                        .location(&location)
                        .target(location.display_path());
                        actions::open_error_report(s, report);
                    })
                    .build(k)
                    .press_scale(crate::view::PRESS_SCALE)
                    .key("pane-error-more-info"),
            );
    }
    let message = if pane.filter.is_some() {
        "Nothing matches this filter"
    } else if pane.search.as_ref().is_some_and(|search| search.loading) {
        "Searching…"
    } else if pane.search.is_some() {
        "Nothing matches this search"
    } else if pane.location.is_trash() {
        "Trash is empty"
    } else {
        s.nothing_to_choose()
            .unwrap_or(if pane.location.is_recent() {
                "No recent files"
            } else {
                "This folder is empty"
            })
    };
    col()
        .w_full()
        .h_full()
        .center()
        .gap(8.0)
        .child(rune::icon(&crate::lucide::FOLDER, 36.0))
        .child(text(message).font(k.ty.ui).color(k.c.text_muted))
}

fn miller(s: &Ui, cx: &mut Cx<Ui>, pane: &Pane, config: &Arc<Config>) -> El {
    let k = crate::view::kit_for(s, cx);
    let icon_size = config.miller_icon_size();
    let height = row_height(config.views.density, icon_size);
    let count = pane.miller.len().max(1);
    let active_index = pane.miller_active.min(count - 1);
    let marqueeing = s.marquee.as_ref().is_some_and(|m| m.active_in(pane.id));
    if let Some([room, _]) = cx.layout_size(&format!("miller-{}-scroll", pane.id)) {
        pane.miller_room.store(room as usize, Ordering::Relaxed);
    }
    let mut columns = row().w_full().h_full().min_h(0.0);
    let mut before = None;
    for index in 0..count {
        let column = pane.miller.get(index);
        let active = index == active_index;
        let width = pane.miller_width(column.map_or(config.views.miller_column_width, |c| c.width));
        let location = column.map_or_else(|| pane.location.clone(), |c| c.location.clone());
        let row_count = miller_len(pane, index, active);
        let loading = if active {
            pane.loading
        } else {
            column.is_some_and(|c| c.loading)
        };
        let pane_id = pane.id;
        let body = if loading && row_count == 0 {
            reading(k, MILLER_SPINNER_SIZE).grow(1.0)
        } else if active && pane.error.is_some() {
            empty_state(s, pane, k).grow(1.0).min_h(0.0).px(LIST_INSET)
        } else {
            let selected_key = if active {
                cursor_index(pane).map(|index| RowKey::entry(pane.entries.keys()[index]))
            } else {
                column.and_then(|column| {
                    let index = column.entries.position(column.selection.as_ref()?)?;
                    Some(RowKey::entry(column.entries.keys()[index]))
                })
            };
            let stamp = match column {
                Some(column) if !active => column.shown.stamp(),
                _ => pane.shown.stamp(),
            };
            let version = (stamp, height.to_bits());
            let cfg = config.clone();
            let rows = col()
                .key(miller_rows_key(pane.id, index))
                .role("listbox")
                .label(location.title())
                .multiselectable(active)
                .w_full()
                .px(LIST_INSET)
                .growth(GrowthSpec::default())
                .virtual_rows_key_with(
                    row_count + 1,
                    height,
                    move |s: &Ui, i, emit| {
                        let pane = s.find_pane(pane_id);
                        emit(miller_row_key(pane, index, active, i, height).as_str());
                    },
                    move |s: &Ui, i| miller_row(s, pane_id, index, i, k, &cfg, icon_size, height),
                )
                .reveal_selected(active && !marqueeing)
                .virtual_rows_version(version)
                .virtual_row_heights(move |_: &Ui, i| if i == row_count { 0.0 } else { height })
                .virtual_row_heights_version(version)
                .virtual_row_set_pos(move |i| (i < row_count).then_some((i + 1, Some(row_count))))
                .virtual_selected_row(selected_key.as_ref().map(RowKey::as_str));
            let scroll_key = miller_scroll_key(pane.id, index);
            let viewport = cx.layout_size(&scroll_key).unwrap_or([width, 0.0]);
            if active {
                pane.show_lines(viewport[1], height);
            }
            let scroll = col()
                .key(scroll_key.clone())
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .on_secondary_press(move |s: &mut Ui, point, _| {
                    actions::context_for(s, pane_id, None, point)
                })
                .on_wheel(move |s: &mut Ui, ev, _| {
                    if ev.mods.cmd || ev.mods.ctrl {
                        actions::zoom(s, wheel_zoom(ev.dy));
                        true
                    } else {
                        false
                    }
                });
            if active {
                marquee::attach(
                    scroll,
                    rows,
                    s,
                    k,
                    pane_id,
                    scroll_key,
                    marquee::Layout::Column {
                        width: viewport[0],
                        row_height: height,
                    },
                    viewport[1],
                )
            } else {
                scroll.child(rows)
            }
        };
        let last = index + 1 == count;
        let frame = background_drop(col(), pane_id, location.transfer_destination())
            .key(format!("miller-{}-{index}", pane.id))
            .w(width)
            .h_full()
            .min_h(0.0)
            .border_sides(
                [0.0, 0.0, 0.0, if index == 0 { 0.0 } else { 1.0 }],
                k.c.border_muted,
            );
        let frame = if last {
            frame.min_w(MILLER_MIN_WIDTH).grow(1.0).shrink()
        } else {
            frame.min_w(width).max_w(width)
        };
        columns = columns.child(
            frame
                .child(
                    row()
                        .w_full()
                        .h(COLUMN_HEADER_HEIGHT)
                        .px(ROW_PAD_X + LIST_INSET)
                        .items_center()
                        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_muted)
                        .child(
                            text(location.title())
                                .font(k.ty.text_xsmall_medium)
                                .color(if active {
                                    k.c.text_base
                                } else {
                                    k.c.text_muted
                                })
                                .truncate(),
                        )
                        .children((!last).then(|| {
                            miller_grip(index, width)
                                .key("column-grip")
                                .absolute(width - COLUMN_GRIP, 0.0)
                                .w(COLUMN_GRIP)
                        })),
                )
                .child(
                    draft_inline(s, pane)
                        .filter(|_| active)
                        .map_or_else(el, |inline| draft_row(s, inline, k, icon_size, height)),
                )
                .child(body)
                .children(before.map(|before| {
                    miller_grip(index - 1, before)
                        .key("column-edge")
                        .absolute(-LIST_INSET, 0.0)
                        .w(2.0 * LIST_INSET)
                })),
        );
        before = Some(width);
    }
    crate::view::landing(col(), pane)
        .key(format!("miller-{}-scroll", pane.id))
        .w_full()
        .h_full()
        .min_h(0.0)
        .scroll_x()
        .child(columns)
}

fn miller_grip(index: usize, width: f32) -> El {
    el().h_full()
        .cursor(rune::Cursor::ResizeEw)
        .on_drag(move |s: &mut Ui, drag, _| match drag.phase {
            rune::Phase::Down => drag.data = width,
            rune::Phase::Move => {
                let next = (drag.data + drag.dx / (index + 1) as f32)
                    .clamp(MILLER_MIN_WIDTH, MILLER_MAX_WIDTH);
                for pane in s.tabs.iter_mut().flat_map(|tab| tab.panes.iter_mut()) {
                    for column in &mut pane.miller {
                        column.width = next;
                    }
                }
                s.services
                    .update_config_silent(move |c| c.views.miller_column_width = next);
            }
            rune::Phase::Up => s.services.save_config(),
        })
}

fn miller_len(pane: &Pane, column_index: usize, active: bool) -> usize {
    if active {
        pane.shown.order.len()
    } else {
        pane.miller
            .get(column_index)
            .map_or(0, |column| column.shown.order.len())
    }
}

fn miller_index(pane: &Pane, column_index: usize, active: bool, place: usize) -> Option<usize> {
    let shown = if active {
        &pane.shown
    } else {
        &pane.miller.get(column_index)?.shown
    };
    shown.order.get(place).copied()
}

#[allow(clippy::too_many_arguments)]
fn miller_row(
    s: &Ui,
    pane_id: u64,
    column_index: usize,
    index: usize,
    k: &Kit,
    config: &Config,
    icon_size: f32,
    height: f32,
) -> El {
    let Some(pane) = s.find_pane(pane_id) else {
        return el();
    };
    let active = column_index == pane.miller_active.min(pane.miller.len().saturating_sub(1));
    let Some(position) = miller_index(pane, column_index, active, index) else {
        return el();
    };
    let column = pane.miller.get(column_index);
    let (entries, wanted) = match column {
        Some(column) if !active => (&column.entries, column.wanted.as_ref()),
        _ => (&pane.entries, pane.wanted.as_ref()),
    };
    let Some(entry) = entries.get(position) else {
        return el();
    };
    want_from(wanted, entries, position);
    let path: Arc<Path> = entry.path().into();
    let dropping = entry.is_dir_like() && is_drop_target(s, pane_id, &path);
    let selected = if active {
        pane.is_selected(position)
    } else {
        column.is_some_and(|column| column.selection.as_deref() == Some(&*path))
    };
    let location = pane
        .miller
        .get(column_index)
        .map_or_else(|| pane.location.clone(), |column| column.location.clone());
    let press = {
        let path = path.clone();
        let location = location.clone();
        move |s: &mut Ui| actions::miller_click(s, pane_id, location.clone(), path.to_path_buf())
    };
    let context = {
        let path = path.clone();
        move |s: &mut Ui, point: rune::PointerPress, _: &mut Tx| {
            if !s
                .find_pane(pane_id)
                .is_some_and(|pane| pane.selection.contains(&path))
            {
                actions::miller_click(s, pane_id, location.clone(), path.to_path_buf());
            }
            actions::context_for(s, pane_id, Some(path.to_path_buf()), point);
        }
    };
    let open = {
        let path = path.clone();
        move |s: &mut Ui| actions::miller_open(s, path.to_path_buf())
    };
    let mut r = hoverable(
        k,
        row()
            .key(format!("miller-row-{pane_id}-{column_index}-{index}"))
            .role("option")
            .label(entry.name.clone())
            .checked(selected)
            .w_full()
            .h(height)
            .px(ROW_PAD_X)
            .items_center()
            .radius(k.radius.md),
    )
    .fill(if dropping {
        crate::shade::drop_target(k)
    } else if selected && active {
        selection_fill(s, k, s.pane().id == pane_id)
    } else if selected {
        crate::shade::selected_idle(k)
    } else {
        Color::TRANSPARENT
    })
    .on_press(press)
    .on_double_press(open)
    .on_secondary_press(context);
    r = drag_source(r, s, k, pane_id, &path, active);
    if dropping {
        r = r.border(1.0, k.c.border_focus);
    } else if active && pane.shows_focus_ring(&path) {
        r = r.border(1.0, k.c.border_strong);
    }
    if entry.is_dir_like() {
        r = folder_drop(r, pane_id, &path);
    }
    let item = row().gap(6.0).items_center().shrink().child(entry_visual(
        s, pane, entry, &path, k, config, icon_size, false,
    ));
    let item = match renaming(s, pane_id, &path) {
        Some(inline) => item
            .grow(1.0)
            .child(inline_input(inline, k, height - ROW_INPUT_INSET * 2.0, false).grow(1.0)),
        None => item.child(
            text(entry.name.clone())
                .font(k.ty.ui_compact)
                .color(k.c.text_base)
                .truncate()
                .shrink()
                .help_when_truncated(crate::view::wrappable(&entry.name)),
        ),
    };
    let r = r.child(row().grow(1.0).min_w(0.0).child(no_autoscroll(item)));
    if entry.is_dir_like() {
        r.child(glyph(
            s,
            config,
            &CHEVRON_NAMES,
            &crate::lucide::CHEVRON_RIGHT,
            MILLER_CHEVRON,
            if selected {
                k.c.text_base
            } else {
                k.c.icon_muted
            },
        ))
    } else {
        r
    }
}

pub(crate) enum GridRow {
    Group(usize),
    Tiles(Range<usize>),
}

struct GridSection {
    start: usize,
    header: Option<usize>,
    rows: Range<usize>,
}

pub(crate) fn lines_away(pane: &Pane, columns: usize, lines: isize) -> Option<isize> {
    let row = pane.shown.row_of(cursor_index(pane)?)?;
    let place = |row: usize| (row - pane.shown.headers_before(row)) as isize;
    let target = GridRows::new(pane, columns).moved(row, lines)?;
    Some(place(target) - place(row))
}

pub(crate) struct GridRows {
    columns: usize,
    sections: Vec<GridSection>,
    pub count: usize,
}

impl GridRows {
    pub fn new(pane: &Pane, columns: usize) -> Self {
        let mut count = 0;
        let mut sections = Vec::new();
        for (header, rows) in pane.shown.sections() {
            let start = count;
            count += usize::from(header.is_some()) + rows.len().div_ceil(columns);
            sections.push(GridSection {
                start,
                header,
                rows,
            });
        }
        Self {
            columns,
            sections,
            count,
        }
    }

    pub fn get(&self, index: usize) -> Option<GridRow> {
        if index >= self.count {
            return None;
        }
        let section = &self.sections[self.sections.partition_point(|s| s.start <= index) - 1];
        let line = match (section.header, index - section.start) {
            (Some(header), 0) => return Some(GridRow::Group(header)),
            (Some(_), line) => line - 1,
            (None, line) => line,
        };
        let first = section.rows.start + line * self.columns;
        Some(GridRow::Tiles(
            first..(first + self.columns).min(section.rows.end),
        ))
    }

    fn holding(&self, row: usize) -> Option<usize> {
        let section = self.sections.iter().find(|s| s.rows.contains(&row))?;
        let line = (row - section.rows.start) / self.columns;
        Some(section.start + usize::from(section.header.is_some()) + line)
    }

    fn moved(&self, row: usize, lines: isize) -> Option<usize> {
        let mut line = self.holding(row)?;
        let tiles = |line| match self.get(line)? {
            GridRow::Tiles(tiles) => Some(tiles),
            GridRow::Group(_) => None,
        };
        let column = row - tiles(line)?.start;
        for _ in 0..lines.unsigned_abs() {
            line = line.checked_add_signed(lines.signum())?;
            if matches!(self.get(line)?, GridRow::Group(_)) {
                line = line.checked_add_signed(lines.signum())?;
            }
        }
        let landed = tiles(line)?;
        Some((landed.start + column).min(landed.end - 1))
    }

    pub fn between(
        &self,
        top: f32,
        bottom: f32,
        start: f32,
        row_height: f32,
        mut each: impl FnMut(Range<usize>, f32),
    ) {
        let mut y = start;
        for section in &self.sections {
            if section.header.is_some() {
                y += GROUP_HEADER_HEIGHT;
            }
            let lines = section.rows.len().div_ceil(self.columns);
            let first = ((top - y) / row_height).floor().max(0.0) as usize;
            let last = ((bottom - y) / row_height).ceil().max(0.0) as usize;
            for line in first..last.min(lines) {
                let from = section.rows.start + line * self.columns;
                each(
                    from..(from + self.columns).min(section.rows.end),
                    y + line as f32 * row_height,
                );
            }
            y += lines as f32 * row_height;
        }
    }
}

fn grid_row_key(pane: &Pane, rows: &GridRows, index: usize) -> Option<RowKey> {
    Some(match rows.get(index)? {
        GridRow::Group(_) => RowKey::indexed('g', index),
        GridRow::Tiles(tiles) => match pane.shown.rows.get(tiles.start)? {
            Row::Entry(i) => RowKey::entry(pane.entries.keys()[*i]),
            Row::Group(_) => return None,
        },
    })
}

fn place_banner(s: &Ui, pane: &Pane, k: &Kit) -> El {
    archive_banner(s, pane, k)
        .or_else(|| trash_banner(s, pane, k))
        .unwrap_or_else(el)
}

fn trash_banner(s: &Ui, pane: &Pane, k: &Kit) -> Option<El> {
    if !pane.location.is_trash() || pane.entries.is_empty() {
        return None;
    }
    let count = pane.entries.len();
    let size = pane.entries.total().unwrap_or_default();
    let label = format!(
        "Trash · {} · {}",
        if count == 1 {
            "1 item".to_string()
        } else {
            format!("{count} items")
        },
        tally_core::entry::format_size(size),
    );
    Some(
        banner(s, k, "trash-banner", &crate::lucide::TRASH_2, label).child(
            row()
                .gap(BANNER_ACTION_GAP)
                .child(
                    rune_kit::Button::new("Restore")
                        .variant(rune_kit::ButtonVariant::Neutral)
                        .help("Put the selected items back where they were")
                        .disabled(pane.selection.is_empty())
                        .on_press(|s: &mut Ui| actions::restore_selection(s))
                        .build(k)
                        .press_scale(crate::view::PRESS_SCALE),
                )
                .child(
                    rune_kit::Button::new("Empty Trash…")
                        .variant(rune_kit::ButtonVariant::Neutral)
                        .on_press(|s: &mut Ui| actions::empty_trash(s))
                        .build(k)
                        .press_scale(crate::view::PRESS_SCALE),
                ),
        ),
    )
}

fn banner(s: &Ui, k: &Kit, key: &str, icon: &'static rune::Icon, label: String) -> El {
    let split = s.tab().panes.len() > 1;
    row()
        .key(key)
        .w_full()
        .h(BANNER_HEIGHT)
        .pl(BANNER_PAD_X)
        .pr(if split {
            crate::tabs::PANE_CLOSE_ROOM
        } else {
            BANNER_PAD_X
        })
        .gap(8.0)
        .items_center()
        .fill(k.c.layer_01)
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_muted)
        .child(rune::icon(icon, 16.0).color(k.c.icon_muted))
        .child(
            text(label)
                .font(k.ty.text_small)
                .color(k.c.text_base)
                .grow(1.0)
                .truncate(),
        )
}

fn archive_banner(s: &Ui, pane: &Pane, k: &Kit) -> Option<El> {
    let Location::Archive(a) = &pane.location else {
        return None;
    };
    let catalog = tally_core::archive::cached_catalog(&a.source)?;
    let files = catalog.files;
    let label = format!(
        "{} · {} · {} · {}",
        catalog
            .source
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Archive".into()),
        catalog.format.label(),
        if files == 1 {
            "1 file".into()
        } else {
            format!("{files} files")
        },
        tally_core::entry::format_size(catalog.compressed_size),
    );
    Some(
        banner(s, k, "archive-banner", &crate::lucide::ARCHIVE, label).child(
            rune_kit::Button::new("Extract All")
                .variant(rune_kit::ButtonVariant::Ghost)
                .on_press(|s: &mut Ui| actions::extract_all_here(s))
                .build(k)
                .press_scale(crate::view::PRESS_SCALE),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_image(
        services: &crate::services::Services,
        name: &str,
        size: f32,
        scale: f32,
    ) -> rune::Image {
        services
            .images()
            .themed_icon(&[name], Some("hicolor"), size, scale)
    }

    #[test]
    fn themed_icon_cache_hits_and_evicts_lru_at_cap() {
        let ui = Ui::new(None, None);
        let mut cache = ThemedIconCache::new(2);
        let a = test_image(&ui.services, "icon-a", 16.0, 2.0);
        let b = test_image(&ui.services, "icon-b", 16.0, 2.0);
        let c = test_image(&ui.services, "icon-c", 16.0, 2.0);

        assert!(cache.get(&["icon-a"], Some("hicolor"), 16.0, 2.0).is_none());
        cache.insert(&["icon-a"], Some("hicolor"), 16.0, 2.0, a.clone());
        cache.insert(&["icon-b"], Some("hicolor"), 16.0, 2.0, b.clone());
        assert_eq!(cache.len(), 2);

        let hit_a = cache.get(&["icon-a"], Some("hicolor"), 16.0, 2.0).unwrap();
        assert_eq!(hit_a.id(), a.id());

        cache.insert(&["icon-c"], Some("hicolor"), 16.0, 2.0, c.clone());
        assert_eq!(cache.len(), 2);
        assert!(cache.get(&["icon-b"], Some("hicolor"), 16.0, 2.0).is_none());
        assert_eq!(
            cache
                .get(&["icon-a"], Some("hicolor"), 16.0, 2.0)
                .unwrap()
                .id(),
            a.id()
        );
        assert_eq!(
            cache
                .get(&["icon-c"], Some("hicolor"), 16.0, 2.0)
                .unwrap()
                .id(),
            c.id()
        );

        cache.clear();
        assert_eq!(cache.len(), 0);
        assert!(cache.get(&["icon-a"], Some("hicolor"), 16.0, 2.0).is_none());
    }

    #[test]
    fn themed_icon_cache_separates_keys_and_respects_zero_cap() {
        let ui = Ui::new(None, None);
        let mut cache = ThemedIconCache::new(8);
        let base = test_image(&ui.services, "text-x-generic", 16.0, 1.0);
        let other_size = test_image(&ui.services, "text-x-generic", 32.0, 1.0);
        let other_scale = test_image(&ui.services, "text-x-generic", 16.0, 2.0);
        let other_theme = test_image(&ui.services, "text-x-generic", 16.0, 1.0);

        cache.insert(
            &["text-x-generic"],
            Some("hicolor"),
            16.0,
            1.0,
            base.clone(),
        );
        cache.insert(
            &["text-x-generic"],
            Some("hicolor"),
            32.0,
            1.0,
            other_size.clone(),
        );
        cache.insert(
            &["text-x-generic"],
            Some("hicolor"),
            16.0,
            2.0,
            other_scale.clone(),
        );
        cache.insert(
            &["text-x-generic"],
            Some("Adwaita"),
            16.0,
            1.0,
            other_theme.clone(),
        );
        cache.insert(&["text-x-generic"], None, 0.0, 1.0, base.clone());
        assert_eq!(cache.len(), 5);
        assert_eq!(
            cache
                .get(&["text-x-generic"], Some("hicolor"), 16.0, 1.0)
                .unwrap()
                .id(),
            base.id()
        );
        assert_eq!(
            cache
                .get(&["text-x-generic"], Some("hicolor"), 32.0, 1.0)
                .unwrap()
                .id(),
            other_size.id()
        );
        assert_eq!(
            cache
                .get(&["text-x-generic"], Some("hicolor"), 16.0, 2.0)
                .unwrap()
                .id(),
            other_scale.id()
        );
        assert!(
            cache
                .get(&["text-x-generic"], Some("Breeze"), 16.0, 1.0)
                .is_none()
        );
        assert!(
            cache
                .get(&["text-x-generic", "other"], Some("hicolor"), 16.0, 1.0)
                .is_none()
        );
        assert_eq!(
            cache
                .get(&["text-x-generic"], None, -0.0, 1.0)
                .unwrap()
                .id(),
            base.id()
        );

        let mut disabled = ThemedIconCache::new(0);
        disabled.insert(&["text-x-generic"], Some("hicolor"), 16.0, 1.0, base);
        assert_eq!(disabled.len(), 0);
        assert!(
            disabled
                .get(&["text-x-generic"], Some("hicolor"), 16.0, 1.0)
                .is_none()
        );
    }

    #[test]
    fn system_icon_caches_per_size_and_clears_on_theme_change() {
        crate::isolated_test::run(
            "browser::tests::system_icon_caches_per_size_and_clears_on_theme_change",
            || {
                let tmp = tempfile::tempdir().unwrap();
                let file = tmp.path().join("note.txt");
                std::fs::write(&file, "x").unwrap();
                let entry = Entry::from_path(&file, false);
                let ui = Ui::new(Some(Location::local(tmp.path().to_path_buf())), None);
                ui.services.update_config_silent(|c| {
                    c.appearance.icon_theme = IconTheme::System;
                });
                let config = ui.services.config();

                let first = system_icon(&ui, &config, &entry, 16.0);
                let second = system_icon(&ui, &config, &entry, 16.0);
                assert_eq!(
                    first.as_ref().map(rune::Image::id),
                    second.as_ref().map(rune::Image::id)
                );
                assert_eq!(ui.services.themed_icons.lock().len(), 1);

                let _ = system_icon(&ui, &config, &entry, 32.0);
                assert_eq!(ui.services.themed_icons.lock().len(), 2);

                ui.services.update_config(|c| {
                    c.appearance.icon_theme = IconTheme::Tally;
                });
                assert_eq!(ui.services.themed_icons.lock().len(), 0);
                assert!(system_icon(&ui, &ui.services.config(), &entry, 16.0).is_none());
            },
        );
    }
}
