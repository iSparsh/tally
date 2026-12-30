use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

use parking_lot::Mutex;
use rune::{Cursor, Cx, El, HasPopup, Key, KeyEvent, ScrollSpec, Tx, col, el, icon, row, text};
use rune_kit::{
    Button, ButtonMetrics, ButtonVariant, Checkbox, ControlSize, Field, Kit, Placement, Popover,
    Select, SelectOption,
};

use tally_core::Entry;
use tally_core::config::{ThumbnailPolicy, Thumbnails};
use tally_core::entry::{
    LinkState, Measured, Rights, all_users, format_size, format_time, joinable_groups, mode_string,
};
use tally_core::needs::Need;
use tally_core::operations::DeleteTarget;
use tally_core::thumbnails::MediaInfo;

use crate::actions;
use crate::lucide;
use crate::services::CHANGEABLE;
use crate::services::newest::Lane;
use crate::state::{AccessEdit, AccessField, InlineEdit, InlineKind, InlineSpot, Pane, Ui};

const THUMB_MIN: f32 = 120.0;
const FACT_LABEL_W: f32 = 88.0;
const PAD: f32 = 16.0;
const HERO_ICON: f32 = 96.0;
const HERO_HEIGHT: f32 = 112.0;
const STACK_ICON: f32 = 72.0;
const STACK_STEP: f32 = 14.0;
const STACK_SHOWN: usize = 3;
const PROBES_KEPT: usize = 256;
const NAME_PAD_X: f32 = 8.0;
const NAME_PAD_Y: f32 = 4.0;
const NAME_INPUT_HEIGHT: f32 = 28.0;
const RING: [f32; 2] = [2.0, 0.0];
const CHEVRON: f32 = 12.0;
const EDIT_SIZE: ControlSize = ControlSize::Small;
const PERMISSIONS_KEY: &str = "preview-permissions";
const OWNER_KEY: &str = "preview-owner";
const GROUP_KEY: &str = "preview-group";
const ACCESS_PAD: f32 = 12.0;
const ACCESS_GAP: f32 = 8.0;
const ACCESS_WHO_W: f32 = 64.0;
const ACCESS_CELL_W: f32 = 56.0;
const ACCESS_ROW_H: f32 = 24.0;
const WHO: [(&str, u32); 3] = [("Owner", 6), ("Group", 3), ("Others", 0)];
const MAY: [(&str, u32); 3] = [("Read", 4), ("Write", 2), ("Execute", 1)];
const PERMISSION_BITS: u32 = 0o777;
const FIRST_BIT: u32 = MAY[0].1 << WHO[0].1;
const LAST_BIT: u32 = MAY[MAY.len() - 1].1 << WHO[WHO.len() - 1].1;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    size: u64,
    modified: Option<SystemTime>,
}

#[derive(Clone)]
struct Probe {
    stamp: Stamp,
    info: MediaInfo,
    resolved: Option<PathBuf>,
    error: Option<String>,
    dangling: bool,
}

static CACHE: OnceLock<Mutex<HashMap<PathBuf, Probe>>> = OnceLock::new();
static PENDING: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

fn cache() -> &'static Mutex<HashMap<PathBuf, Probe>> {
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn pending() -> &'static Mutex<HashSet<PathBuf>> {
    PENDING.get_or_init(|| Mutex::new(HashSet::new()))
}

fn shown_entry(pane: &Pane) -> Option<&Entry> {
    match pane.selected_totals().count {
        0 => pane.cursor_entry(),
        1 => shown_selection(pane).next(),
        _ => None,
    }
}

pub(crate) fn shows(s: &Ui, path: &Path) -> bool {
    s.preview_open && shown_entry(s.pane()).is_some_and(|entry| entry.path() == path)
}

fn changeable(s: &Ui, entry: &Entry) -> bool {
    let path = entry.path();
    s.chooser.is_none()
        && s.pane().location.is_native()
        && entry.has_details()
        && entry.archive_index().is_none()
        && path.is_absolute()
        && path
            .parent()
            .is_some_and(|folder| CHANGEABLE.get(folder).unwrap_or(false))
}

fn may_rename(s: &Ui, entry: &Entry) -> bool {
    changeable(s, entry)
        && actions::command_allowed(s, "rename")
        && entry.path().parent().is_some_and(actions::can_write_into)
}

fn rights(s: &Ui, entry: &Entry) -> Rights {
    if changeable(s, entry) {
        entry.rights(euid())
    } else {
        Rights::default()
    }
}

fn euid() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn choices(field: AccessField, entry: &Entry) -> Vec<(u32, String)> {
    let (mut ids, current) = match field {
        AccessField::Permissions => return Vec::new(),
        AccessField::Owner => (all_users(), (entry.uid, entry.owner())),
        AccessField::Group => (joinable_groups(euid()), (entry.gid, entry.group())),
    };
    if !ids.iter().any(|(id, _)| *id == current.0) {
        ids.insert(0, current);
    }
    ids
}

fn offered(s: &Ui, entry: &Entry, field: AccessField) -> bool {
    let rights = rights(s, entry);
    match field {
        AccessField::Permissions => rights.permissions,
        AccessField::Owner => rights.owner && choices(field, entry).len() > 1,
        AccessField::Group => rights.group && choices(field, entry).len() > 1,
    }
}

fn rename(s: &mut Ui) {
    let Some(entry) = shown_entry(s.pane()).cloned() else {
        return;
    };
    if may_rename(s, &entry) {
        let spot = InlineSpot::Preview {
            dev: entry.dev,
            inode: entry.inode,
        };
        actions::rename_at(s, &entry, spot);
    }
}

fn toggle_access(s: &mut Ui, field: AccessField) {
    if s.access_edit.take().is_some() {
        return;
    }
    let Some(entry) = shown_entry(s.pane()).cloned() else {
        return;
    };
    if offered(s, &entry, field) {
        s.access_edit = Some(AccessEdit {
            field,
            target: DeleteTarget::selected(&entry),
            seen: entry.mode & PERMISSION_BITS,
            mode: entry.mode & PERMISSION_BITS,
        });
    }
}

pub fn settle(s: &mut Ui) -> bool {
    let renaming = settle_name(s);
    let changing = settle_access(s);
    renaming || changing
}

fn settle_name(s: &mut Ui) -> bool {
    let Some(InlineEdit {
        pane,
        kind: InlineKind::Rename(path),
        spot: InlineSpot::Preview { dev, inode },
        ..
    }) = s.inline_edit.clone()
    else {
        return false;
    };
    let shown = s.preview_open && s.pane().id == pane;
    let Some(listed) = s.find_pane(pane) else {
        actions::cancel_inline_edit(s);
        return true;
    };
    if listed.loading {
        return false;
    }
    if listed.entries.find(&path).is_some() {
        let still = shown && shown_entry(listed).is_some_and(|entry| entry.path() == path);
        if !still {
            actions::commit_inline_edit(s);
        }
        return !still;
    }
    let moved = listed
        .entries
        .iter()
        .find(|entry| entry.inode != 0 && (entry.dev, entry.inode) == (dev, inode))
        .map(|entry| (entry.path(), entry.name.clone(), entry.is_dir_like()));
    let name = |path: &Path| {
        path.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    };
    let Some((now, now_named, folder)) = moved.filter(|_| shown) else {
        actions::cancel_inline_edit(s);
        actions::toast(s, &format!("“{}” is no longer here", name(&path)), None);
        return true;
    };
    s.pane_mut().select_only(now.clone());
    if let Some(inline) = &mut s.inline_edit {
        if *inline.edit.text == *name(&path) {
            let focused = inline.edit.focused;
            inline.edit = crate::state::stem_selected(now_named.into(), folder);
            inline.edit.focused = focused;
        }
        inline.kind = InlineKind::Rename(now);
    }
    true
}

fn settle_access(s: &mut Ui) -> bool {
    let Some(edit) = &s.access_edit else {
        return false;
    };
    if s.pane().loading {
        return false;
    }
    let entry = shown_entry(s.pane()).filter(|entry| {
        s.preview_open && entry.path() == edit.target.path && offered(s, entry, edit.field)
    });
    let Some(mode) = entry.map(|entry| entry.mode & PERMISSION_BITS) else {
        actions::close_access(s);
        return true;
    };
    let follows = mode != edit.seen && edit.mode == edit.seen;
    if follows && let Some(edit) = &mut s.access_edit {
        edit.seen = mode;
        edit.mode = mode;
    }
    follows
}

pub fn access_key(s: &mut Ui, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let toggling = s
        .access_edit
        .as_ref()
        .is_some_and(|edit| edit.field == AccessField::Permissions);
    match &ev.key {
        Key::Tab if toggling => {
            let (from, to) = if ev.mods.shift {
                (FIRST_BIT, LAST_BIT)
            } else {
                (LAST_BIT, FIRST_BIT)
            };
            let wraps = tx.focused() == Some(permission_key(from).as_str());
            if wraps {
                tx.focus(permission_key(to), true);
            }
            return wraps;
        }
        Key::Enter if toggling => actions::commit_permissions(s),
        Key::Escape => actions::close_access(s),
        _ => return false,
    }
    tx.instant();
    true
}

pub fn overlay(s: &Ui, k: &Kit, layer: &mut Vec<El>) {
    let Some(edit) = &s.access_edit else {
        return;
    };
    let Some(entry) = shown_entry(s.pane()).filter(|entry| entry.path() == edit.target.path) else {
        return;
    };
    match edit.field {
        AccessField::Permissions => permissions_overlay(k, edit.mode, layer),
        AccessField::Owner => people_overlay(k, OWNER_KEY, "Owner", entry.uid, edit, entry, layer),
        AccessField::Group => people_overlay(k, GROUP_KEY, "Group", entry.gid, edit, entry, layer),
    }
}

fn people_overlay(
    k: &Kit,
    key: &str,
    label: &str,
    current: u32,
    edit: &AccessEdit,
    entry: &Entry,
    layer: &mut Vec<El>,
) {
    let options = choices(edit.field, entry)
        .into_iter()
        .map(|(id, name)| SelectOption::new(id.to_string(), name))
        .collect::<Vec<_>>();
    Select::options(key, options)
        .label(label)
        .current(Some(&current.to_string()))
        .open(true)
        .on_close(actions::close_access)
        .on_choose(move |s: &mut Ui, id, _| match id.parse() {
            Ok(id) if id != current => actions::choose_owner(s, id),
            _ => actions::close_access(s),
        })
        .build_overlay(k, layer);
}

fn permission_key(bit: u32) -> String {
    format!("{PERMISSIONS_KEY}-{bit:o}")
}

fn permissions_overlay(k: &Kit, mode: u32, layer: &mut Vec<El>) {
    let cell = || row().w(ACCESS_CELL_W).justify_center().items_center();
    let line = || row().h(ACCESS_ROW_H).items_center();
    let quiet = |label: &str| {
        text(label.to_owned())
            .font(k.ty.text_xsmall)
            .color(k.c.text_muted)
    };
    let mut head = line().child(el().w(ACCESS_WHO_W));
    for (may, _) in MAY {
        head = head.child(cell().child(quiet(may)));
    }
    let mut grid = col()
        .gap(ACCESS_GAP)
        .on_key_preview(access_key)
        .child(head.a11y_hidden());
    for (who, shift) in WHO {
        let mut line = line().child(
            text(who)
                .w(ACCESS_WHO_W)
                .font(k.ty.text_small)
                .color(k.c.text_base)
                .a11y_hidden(),
        );
        for (may, bit) in MAY {
            let bit = bit << shift;
            let check = Checkbox::new(mode & bit != 0)
                .label(format!("{who}: {}", may.to_lowercase()))
                .hide_label()
                .on_toggle(move |s: &mut Ui| {
                    if let Some(edit) = &mut s.access_edit {
                        edit.mode ^= bit;
                    }
                })
                .build(k)
                .press_scale(crate::view::PRESS_SCALE)
                .key(permission_key(bit));
            line = line.child(cell().child(check));
        }
        grid = grid.child(line);
    }
    let octal = line().child(quiet("Octal").w(ACCESS_WHO_W)).child(
        cell().child(
            text(format!("{mode:03o}"))
                .key("preview-octal")
                .font(k.ty.text_small.features("'tnum' 1"))
                .color(k.c.text_base),
        ),
    );
    Popover::new(PERMISSIONS_KEY)
        .open(true)
        .label("Permissions")
        .placement(Placement::BottomEnd)
        .width(ACCESS_PAD * 2.0 + ACCESS_WHO_W + ACCESS_CELL_W * MAY.len() as f32)
        .padding(ACCESS_PAD)
        .close_on_escape(false)
        .on_close(actions::commit_permissions)
        .child(grid.child(octal))
        .build_overlay(k, layer);
}

pub fn view(s: &Ui, cx: &mut Cx<Ui>) -> El {
    let k = crate::view::kit_for(s, cx);
    let config = s.services.config();
    let pane = s.pane();
    let totals = pane.selected_totals();
    let entry = shown_entry(pane).cloned();
    let mut body = crate::view::landing(col(), pane)
        .w_full()
        .h_full()
        .min_h(0.0)
        .fill(k.c.bg_base);
    if pane.opening() {
        return body;
    }
    if totals.count > 1 {
        let (stack, breakdown) = selection_face(s, pane, STACK_ICON);
        let mut summary = vec![breakdown];
        if totals.size > 0 {
            summary.push(totals.size_label());
        }
        body = body.child(scroll_body(
            hero(
                k,
                icon_card(stack),
                title(k, &format!("{} items selected", totals.count)),
                Some(summary.join(" · ")),
            ),
            Vec::new(),
        ));
        return body;
    }
    if entry.as_ref().is_some_and(|entry| !entry.has_details()) {
        return body;
    }
    let Some(entry) = entry else {
        body = body.child(
            col().w_full().grow(1.0).center().gap(8.0).child(
                text("Select a file to preview")
                    .font(k.ty.text_small)
                    .color(k.c.text_muted),
            ),
        );
        return body;
    };

    let width = crate::view::preview_span(s);
    let thumb_size = (width - PAD * 2.0).max(THUMB_MIN);
    let local = entry.path().is_absolute() && entry.archive_index().is_none();
    let probe = if !local { None } else { probe_for(s, &entry) };
    let info = probe.as_ref().map(|probe| &probe.info);

    if let Some(error) = entry
        .error
        .as_deref()
        .map(str::to_owned)
        .or_else(|| probe.as_ref().and_then(|probe| probe.error.clone()))
    {
        let (title, detail) = match entry.link_target() {
            Some(target)
                if entry.link_state == LinkState::Missing
                    || probe.as_ref().is_some_and(|probe| probe.dangling) =>
            {
                (
                    crate::diagnostics::BROKEN_LINK,
                    format!("{} is no longer there", target.display()),
                )
            }
            _ => (
                "Can't read this item",
                crate::diagnostics::plain_cause(&error),
            ),
        };
        let (place, folder) = location_fact(pane, &entry);
        body = body.child(
            col()
                .w_full()
                .padding(12.0)
                .gap(10.0)
                .child(error_card(k, title, detail))
                .child(
                    text(entry.name.to_string())
                        .font(k.ty.ui_medium)
                        .color(k.c.text_base)
                        .max_lines(2),
                )
                .child(fact_row(k, place, folder)),
        );
        return body;
    }

    if entry.is_dir_like() {
        let known = pane.folder_sizes.get(&entry.path()).copied();
        let Measured {
            size,
            items,
            partial,
        } = folder_facts(pane, &entry);
        if local && known.is_none() && (size.is_none() || items.is_none()) {
            s.services.request_folder_size(
                s.id,
                pane.id,
                entry.path(),
                config.views.folder_size_limit,
            );
        }
        let mut summary = vec!["Folder".to_owned()];
        if let Some(items) = items {
            summary.push(crate::browser::items_label(items, partial));
        }
        if let Some(size) = size.filter(|size| *size > 0) {
            summary.push(crate::browser::size_label(size, partial));
        }
        let mut facts = Vec::new();
        push_fact(
            &mut facts,
            k,
            if s.pane().location.is_trash() {
                "Deleted"
            } else {
                "Modified"
            },
            format_time(
                entry.modified,
                config.views.date_format,
                config.views.time_format,
            ),
        );
        push_fact(
            &mut facts,
            k,
            "Created",
            format_time(
                entry.created,
                config.views.date_format,
                config.views.time_format,
            ),
        );
        push_location_facts(&mut facts, s, k, &entry, local);
        let visual = icon_card(crate::browser::entry_icon(s, &entry, HERO_ICON, true));
        body = body.child(scroll_body(
            entry_hero(s, k, visual, &entry, summary.join(" · ")),
            facts,
        ));
        return body;
    }

    let kind = crate::glance::kind_of(&entry, None);
    let thumb = pane.thumbnails.sharpest(&entry.path(), |cached| {
        crate::browser::full_image(s, cached)
    });
    let blocked = local && thumbnail_blocked(&config.thumbnails, &entry, kind);
    let pending = local && !blocked && !pane.thumbnails.contains_key(&entry.path());
    if pending {
        s.services.request_thumbnail(
            s.id,
            Some(pane.id),
            entry.path(),
            true,
            &config.thumbnails,
            (entry.size, entry.modified),
        );
    }
    let (visual_w, visual_h) = visual_size(info, thumb_size);
    let visual = if let Some(image) = &thumb {
        k.elevate(
            el().size(visual_w, visual_h)
                .radius(k.radius.md)
                .clip_rounded(k.radius.md)
                .fill(k.c.layer_01)
                .pixels_fit(image.pixels(), rune::SurfaceFit::Fit),
            &k.elevation.raised,
        )
    } else {
        icon_card(crate::browser::entry_icon(s, &entry, HERO_ICON, true))
    };

    let summary = [
        entry.known_type_label().unwrap_or_default(),
        format_size(entry.size),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(" · ");
    let mut rows = Vec::new();
    if let Some(info) = info {
        let audio = tally_core::thumbnails::is_audio(&entry.path(), &info.mime);
        if !audio {
            push_fact(
                &mut rows,
                k,
                "Dimensions",
                match (info.width, info.height) {
                    (Some(w), Some(h)) => format!("{w} × {h}"),
                    _ => String::new(),
                },
            );
        }
        push_fact(
            &mut rows,
            k,
            "Duration",
            info.duration.map(format_duration).unwrap_or_default(),
        );
        push_fact(
            &mut rows,
            k,
            "Codec",
            info.codec
                .clone()
                .filter(|codec| !(audio && image_codec(codec)))
                .map(|codec| codec.to_ascii_uppercase())
                .unwrap_or_default(),
        );
        push_fact(
            &mut rows,
            k,
            "Pages",
            info.pages
                .filter(|pages| *pages > 0)
                .map(|pages| {
                    if pages == 1 {
                        "1 page".into()
                    } else {
                        format!("{pages} pages")
                    }
                })
                .unwrap_or_default(),
        );
        push_fact(
            &mut rows,
            k,
            "Bitrate",
            info.bitrate
                .filter(|bitrate| *bitrate > 0)
                .map(|bitrate| format!("{} kbps", bitrate / 1000))
                .unwrap_or_default(),
        );
    }
    if let Some(target) = &entry.link_target() {
        push_fact(&mut rows, k, "Target", target.display().to_string());
        if let Some(resolved) = probe.as_ref().and_then(|probe| probe.resolved.clone())
            && resolved != *target
        {
            push_fact(&mut rows, k, "Resolved", resolved.display().to_string());
        }
    }
    let trashed = s.pane().location.is_trash();
    push_fact(
        &mut rows,
        k,
        if trashed { "Deleted" } else { "Modified" },
        format_time(
            entry.modified,
            config.views.date_format,
            config.views.time_format,
        ),
    );
    push_fact(
        &mut rows,
        k,
        "Created",
        format_time(
            entry.created,
            config.views.date_format,
            config.views.time_format,
        ),
    );
    push_location_facts(&mut rows, s, k, &entry, local);
    let mut top = entry_hero(s, k, visual, &entry, summary);
    if thumb.is_none()
        && (!local || !pending)
        && let Some(notice) = preview_notice(s, &entry, kind, local)
    {
        top = col()
            .w_full()
            .child(top)
            .child(el().w_full().px(PAD).pb(PAD).child(notice_card(k, notice)));
    }
    body = body.child(scroll_body(top, rows));
    body
}

struct Asked(PathBuf);

impl Drop for Asked {
    fn drop(&mut self) {
        pending().lock().remove(&self.0);
    }
}

pub fn folder_facts(pane: &Pane, entry: &Entry) -> Measured {
    let held = entry.folder();
    let known = pane.folder_sizes.get(&entry.path()).copied();
    let known = known.unwrap_or_default();
    Measured {
        size: held.size.or(known.size),
        items: held.items.or(known.items),
        partial: held.partial || known.partial,
    }
}

fn probe_for(s: &Ui, entry: &Entry) -> Option<Probe> {
    let stamp = Stamp {
        size: entry.size,
        modified: entry.modified,
    };
    {
        let cache = cache().lock();
        if let Some(probe) = cache.get(&entry.path())
            && probe.stamp == stamp
        {
            return Some(probe.clone());
        }
    }
    let mut waiting = pending().lock();
    if !waiting.insert(entry.path()) {
        return None;
    }
    drop(waiting);
    let services = s.services.clone();
    let mut entry = entry.clone();
    if s.pane().location.is_trash() {
        entry.set_real_path(None);
    }
    let asked = Asked(entry.path());
    s.services.newest(s.id, Lane::Details, move || {
        let _asked = asked;
        let probed = crate::services::guarded(|| {
            let path = entry
                .real_path()
                .filter(|p| p.symlink_metadata().is_ok())
                .map_or_else(|| entry.path(), Path::to_path_buf);
            let resolved = std::fs::canonicalize(&path).ok();
            let error = std::fs::metadata(&path).err();
            let dangling = error
                .as_ref()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                && path.is_symlink();
            let error = error.map(|e| e.to_string());
            let info = tally_core::thumbnails::media_info(&path);
            Probe {
                stamp,
                info,
                resolved,
                error,
                dangling,
            }
        });
        let probe = probed.unwrap_or_else(|message| Probe {
            stamp,
            info: MediaInfo::default(),
            resolved: None,
            error: Some(message),
            dangling: false,
        });
        let mut kept = cache().lock();
        if kept.len() >= PROBES_KEPT {
            kept.clear();
        }
        kept.insert(entry.path(), probe);
        drop(kept);
        services.wake();
    });
    None
}

fn visual_size(info: Option<&MediaInfo>, max: f32) -> (f32, f32) {
    let height = if let Some(info) = info {
        if let (Some(width), Some(height)) = (info.width, info.height) {
            if width > 0 && height > 0 {
                (max * height as f32 / width as f32).clamp(88.0, max * 0.9)
            } else {
                max * 0.66
            }
        } else {
            max * 0.66
        }
    } else {
        max * 0.66
    };
    (max, height)
}

fn icon_card(icon: El) -> El {
    el().w_full().h(HERO_HEIGHT).center().child(icon)
}

fn shown_selection(pane: &Pane) -> impl Iterator<Item = &Entry> {
    pane.selection
        .iter()
        .filter_map(|path| pane.entry(&path))
        .take(STACK_SHOWN)
}

pub fn selection_face(s: &Ui, pane: &Pane, icon: f32) -> (El, String) {
    let totals = pane.selected_totals();
    let folders = totals.folders;
    let files = totals.count - folders;
    let plural =
        |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    let breakdown = match (folders, files) {
        (0, n) => plural(n, "file", "files"),
        (n, 0) => plural(n, "folder", "folders"),
        (d, f) => format!(
            "{} · {}",
            plural(d, "folder", "folders"),
            plural(f, "file", "files")
        ),
    };
    let mut stack = el().size(icon + STACK_STEP * 2.0, icon + STACK_STEP * 2.0);
    let front: Vec<&Entry> = shown_selection(pane).collect();
    for (depth, entry) in front.into_iter().rev().enumerate() {
        let offset = STACK_STEP * (2 - depth.min(2)) as f32;
        stack = stack.child(
            crate::browser::entry_icon(s, entry, icon, true)
                .absolute(STACK_STEP * 2.0 - offset, offset),
        );
    }
    (stack, breakdown)
}

fn title(k: &Kit, name: &str) -> El {
    text(name.to_owned())
        .font(k.ty.ui_medium)
        .color(k.c.text_base)
        .align(rune::Align::Center)
        .max_lines(2)
        .wrap_anywhere()
        .elide_middle()
}

fn entry_hero(s: &Ui, k: &Kit, visual: El, entry: &Entry, summary: String) -> El {
    let path = entry.path();
    let editing = s.inline_edit.as_ref().filter(|inline| {
        inline.pane == s.pane().id
            && matches!(inline.spot, InlineSpot::Preview { .. })
            && matches!(&inline.kind, InlineKind::Rename(renamed) if *renamed == path)
    });
    if let Some(inline) = editing {
        let problem = actions::name_problem(s, inline);
        let input = crate::browser::inline_input(inline, k, NAME_INPUT_HEIGHT, problem.is_some());
        let below = problem.is_none().then_some(summary);
        let field = Field::new()
            .error_opt(problem)
            .control(input)
            .build(k)
            .my(-NAME_PAD_Y);
        return hero(k, visual, field, below);
    }
    hero(k, visual, name_button(s, k, entry), Some(summary))
}

fn name_button(s: &Ui, k: &Kit, entry: &Entry) -> El {
    let name = title(k, &entry.name);
    if !may_rename(s, entry) {
        return name;
    }
    let button = col()
        .key("preview-name")
        .role("button")
        .label(format!("Rename {}", entry.name))
        .max_w_full()
        .px(NAME_PAD_X)
        .py(NAME_PAD_Y)
        .my(-NAME_PAD_Y)
        .radius(k.radius.sm)
        .hover(k.c.hover)
        .press(k.c.pressed)
        .press_scale(crate::view::PRESS_SCALE)
        .cursor(Cursor::Text)
        .help("Rename")
        .shortcut_hint("F2")
        .on_press(rename)
        .child(name);
    k.focus_ring(button, RING[0], RING[1])
}

fn hero(k: &Kit, visual: El, name: El, summary: Option<String>) -> El {
    let summary = summary.map(|summary| {
        text(summary)
            .font(k.ty.text_xsmall)
            .color(k.c.text_muted)
            .align(rune::Align::Center)
            .truncate()
    });
    col().w_full().padding(PAD).gap(PAD).child(visual).child(
        col()
            .w_full()
            .gap(2.0)
            .items_center()
            .child(name)
            .children(summary),
    )
}

fn scroll_body(hero: El, facts: Vec<El>) -> El {
    el().w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(
            col()
                .w_full()
                .child(hero)
                .child(col().w_full().px(PAD).pb(PAD).gap(8.0).children(facts)),
        )
}

pub fn location_fact(pane: &Pane, entry: &Entry) -> (&'static str, String) {
    if pane.location.is_trash() {
        let folder = entry.real_path().and_then(Path::parent);
        return (
            "Deleted from",
            folder.map_or_else(String::new, tally_core::location::display_local),
        );
    }
    let folder = if pane.location.is_remote() {
        pane.location.uri()
    } else {
        tally_core::archive::shown_path(&entry.path())
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    };
    ("Location", folder)
}

fn push_location_facts(rows: &mut Vec<El>, s: &Ui, k: &Kit, entry: &Entry, local: bool) {
    let (place, folder) = location_fact(s.pane(), entry);
    push_fact(rows, k, place, folder);
    if !local {
        return;
    }
    let drafted = s
        .access_edit
        .as_ref()
        .filter(|edit| edit.field == AccessField::Permissions && edit.target.path == entry.path())
        .map_or_else(
            || entry.permissions(),
            |edit| mode_string(edit.mode, entry.kind),
        );
    for (label, key, field, value) in [
        ("Owner", OWNER_KEY, AccessField::Owner, entry.owner()),
        ("Group", GROUP_KEY, AccessField::Group, entry.group()),
        (
            "Permissions",
            PERMISSIONS_KEY,
            AccessField::Permissions,
            drafted,
        ),
    ] {
        if offered(s, entry, field) {
            rows.push(edit_row(s, k, label, key, field, value));
        } else {
            push_fact(rows, k, label, value);
        }
    }
}

fn edit_row(
    s: &Ui,
    k: &Kit,
    label: &str,
    key: &'static str,
    field: AccessField,
    value: String,
) -> El {
    let metrics = k
        .metrics
        .button
        .unwrap_or_else(|| ButtonMetrics::kit(k))
        .get(EDIT_SIZE);
    let (font, ink) = (k.ty.text_xsmall, k.c.text_base);
    let named = format!("{label}: {value}");
    let popup = match field {
        AccessField::Permissions => HasPopup::Dialog,
        AccessField::Owner | AccessField::Group => HasPopup::Listbox,
    };
    let button = Button::new(named)
        .variant(ButtonVariant::Ghost)
        .control_size(EDIT_SIZE)
        .label_with(move |_, _| text(value).font(font).color(ink).truncate_middle())
        .trailing(icon(&lucide::CHEVRON_DOWN, CHEVRON).color(k.c.icon_muted))
        .on_press(move |s: &mut Ui, tx: &mut Tx| {
            toggle_access(s, field);
            if s.access_edit
                .as_ref()
                .is_some_and(|edit| edit.field == AccessField::Permissions)
            {
                tx.focus(permission_key(FIRST_BIT), tx.by_keys());
            }
        })
        .build(k)
        .press_scale(crate::view::PRESS_SCALE);
    let open = s
        .access_edit
        .as_ref()
        .is_some_and(|edit| edit.field == field);
    let trigger = Popover::new(key)
        .trigger(button)
        .has_popup(Some(popup))
        .open(open)
        .build_trigger(k);
    let inset = (metrics.height - font.line_height) / 2.0;
    fact_line(k, label).child(
        row()
            .grow(1.0)
            .min_w(0.0)
            .ml(-metrics.padding_x)
            .my(-inset)
            .child(trigger),
    )
}

struct Notice {
    title: String,
    detail: Option<String>,
    command: Option<String>,
}

fn notice_card(k: &Kit, notice: Notice) -> El {
    let mut card = col()
        .w_full()
        .padding(12.0)
        .gap(4.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .child(
            text(notice.title)
                .font(k.ty.text_small_medium)
                .color(k.c.text_base),
        );
    if let Some(detail) = notice.detail.filter(|detail| !detail.is_empty()) {
        card = card.child(
            text(detail)
                .font(k.ty.text_xsmall)
                .color(k.c.text_muted)
                .max_lines(4),
        );
    }
    if let Some(command) = notice.command {
        card = card.child(crate::bundled::command_line(k, &command));
    }
    card
}

fn error_card(k: &Kit, title: &str, detail: String) -> El {
    notice_card(
        k,
        Notice {
            title: title.to_owned(),
            detail: Some(detail),
            command: None,
        },
    )
}

fn failure_title(kind: crate::glance::Kind) -> &'static str {
    use crate::glance::Kind;
    match kind {
        Kind::Image => "This picture can’t be shown",
        Kind::Video => "This video can’t be shown",
        Kind::Pdf => "This PDF can’t be shown",
        _ => "No preview is available",
    }
}

fn thumbnail_blocked(thumbs: &Thumbnails, entry: &Entry, kind: crate::glance::Kind) -> bool {
    use crate::glance::Kind;
    if thumbs.policy == ThumbnailPolicy::Never || !thumbs.allows(entry.size) {
        return true;
    }
    match kind {
        Kind::Pdf => !thumbs.show_pdf,
        Kind::Video => !thumbs.show_video,
        _ => false,
    }
}

fn missing_need(s: &Ui, entry: &Entry, kind: crate::glance::Kind) -> Option<Need> {
    use crate::glance::Kind;
    match kind {
        Kind::Image => crate::glance::picture_need(entry).filter(|need| s.missing.lacks(*need)),
        Kind::Video => [Need::Ffmpeg, Need::Sandbox]
            .into_iter()
            .find(|need| s.missing.lacks(*need)),
        Kind::Pdf => [Need::Poppler, Need::Sandbox]
            .into_iter()
            .find(|need| s.missing.lacks(*need)),
        _ => None,
    }
}

fn need_notice(s: &Ui, need: Need) -> Notice {
    let title = match need {
        Need::Ffmpeg => "Install FFmpeg to show video frames".into(),
        Need::Poppler => "Install Poppler to show PDF pages".into(),
        Need::Sandbox => "Install Bubblewrap to show previews".into(),
        Need::Heif | Need::Avif => format!("Install {} to open this file", need.label()),
        other => format!("Install {} to show previews", other.label()),
    };
    Notice {
        title,
        detail: None,
        command: s.missing.command(need).map(str::to_owned),
    }
}

fn preview_notice(s: &Ui, entry: &Entry, kind: crate::glance::Kind, local: bool) -> Option<Notice> {
    use crate::glance::Kind;
    if !matches!(kind, Kind::Image | Kind::Video | Kind::Pdf) {
        return None;
    }
    if !local {
        if entry.archive_index().is_some() {
            return Some(Notice {
                title: "Preview isn’t available inside archives".into(),
                detail: Some("Press Space to preview it.".into()),
                command: None,
            });
        }
        return Some(Notice {
            title: "Preview isn’t available for remote files".into(),
            detail: Some("Open the file to view it.".into()),
            command: None,
        });
    }
    let config = s.services.config();
    let thumbs = &config.thumbnails;
    if thumbs.policy == ThumbnailPolicy::Never {
        return Some(Notice {
            title: "Thumbnails are turned off".into(),
            detail: Some("Turn on Show thumbnails in Settings.".into()),
            command: None,
        });
    }
    if !thumbs.allows(entry.size) {
        return Some(Notice {
            title: "This file is too large to preview".into(),
            detail: Some(format!(
                "The preview limit is {} MiB. Raise it in Settings.",
                thumbs.max_file_mib
            )),
            command: None,
        });
    }
    match kind {
        Kind::Pdf if !thumbs.show_pdf => {
            return Some(Notice {
                title: "PDF previews are turned off".into(),
                detail: Some("Turn on PDF first page in Settings.".into()),
                command: None,
            });
        }
        Kind::Video if !thumbs.show_video => {
            return Some(Notice {
                title: "Video previews are turned off".into(),
                detail: Some("Turn on Video frames in Settings.".into()),
                command: None,
            });
        }
        _ => {}
    }
    if let Some(need) = missing_need(s, entry, kind) {
        return Some(need_notice(s, need));
    }
    if let Some(error) = s.pane().thumbnails.error(&entry.path()) {
        if error.contains("file changed during thumbnail generation") {
            return Some(Notice {
                title: "This file changed while its preview was made".into(),
                detail: Some("Refresh to try again.".into()),
                command: None,
            });
        }
        return Some(Notice {
            title: failure_title(kind).into(),
            detail: Some(crate::diagnostics::plain_cause(error)),
            command: None,
        });
    }
    Some(Notice {
        title: failure_title(kind).into(),
        detail: Some("Open it in another app to view it.".into()),
        command: None,
    })
}

fn push_fact(rows: &mut Vec<El>, k: &Kit, label: &str, value: String) {
    if !value.is_empty() {
        rows.push(fact_row(k, label, value));
    }
}

fn fact_row(k: &Kit, label: &str, value: String) -> El {
    if value.is_empty() {
        return el().key(format!("fact-{}", label.to_ascii_lowercase()));
    }
    fact_line(k, label).child(
        text(value)
            .font(k.ty.text_xsmall)
            .color(k.c.text_base)
            .truncate_middle()
            .min_w(0.0)
            .grow(1.0),
    )
}

fn fact_line(k: &Kit, label: &str) -> El {
    row()
        .key(format!("fact-{}", label.to_ascii_lowercase()))
        .w_full()
        .gap(8.0)
        .child(
            text(label.to_owned())
                .w(FACT_LABEL_W)
                .font(k.ty.text_xsmall)
                .color(k.c.text_muted),
        )
}

pub fn image_codec(codec: &str) -> bool {
    matches!(
        codec.to_ascii_lowercase().as_str(),
        "png" | "mjpeg" | "jpeg" | "jpg" | "bmp" | "gif" | "webp"
    )
}

pub fn format_duration(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let secs = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes}:{secs:02}")
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use tally_core::location::{ArchiveLocation, Location};

    use super::*;
    use crate::isolated_test;
    use crate::keys::tests::{Fixture, until};

    const NAME: &str = "preview-name";
    const INPUT: &str = "inline-name";
    const OPEN: [u32; 2] = [0o644, 0o600];

    fn fixture(files: &[&str]) -> Fixture {
        let mut f = Fixture::new(files);
        CHANGEABLE.learn(f.dir.path());
        f.set(|s| s.preview_open = true);
        f
    }

    fn mode(path: &Path) -> u32 {
        path.metadata().unwrap().permissions().mode() & PERMISSION_BITS
    }

    fn put_mode(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn rect(f: &Fixture, key: &str) -> Option<[f32; 4]> {
        f.rt.elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .map(|e| e.rect)
    }

    fn count(f: &Fixture, key: &str) -> usize {
        f.rt.elements()
            .iter()
            .filter(|e| e.key.as_deref() == Some(key))
            .count()
    }

    fn click_at(f: &mut Fixture, [x, y, w, h]: [f32; 4]) {
        f.rt.pointer_down(x + w / 2.0, y + h / 2.0);
        f.rt.pointer_up(x + w / 2.0, y + h / 2.0);
        f.frame();
    }

    fn click(f: &mut Fixture, key: &str) {
        let at = rect(f, key).unwrap_or_else(|| panic!("{key} is not shown"));
        click_at(f, at);
    }

    fn trigger(key: &str) -> String {
        format!("{key}-trigger")
    }

    fn type_name(f: &mut Fixture, name: &str) {
        f.set(|s| s.inline_edit.as_mut().unwrap().edit.replace_text(name));
    }

    fn select(f: &mut Fixture, path: PathBuf) {
        f.set(|s| s.pane_mut().select_only(path));
    }

    fn relist(f: &mut Fixture) {
        f.set(actions::refresh);
        until(f, |s| !s.pane().loading);
    }

    fn texts(f: &Fixture) -> Vec<String> {
        f.rt.elements()
            .into_iter()
            .flat_map(|element| [element.text, element.label])
            .flatten()
            .collect()
    }

    fn settled(f: &mut Fixture) {
        until(f, |s| !s.pane().loading && !s.services.working());
    }

    #[test]
    fn a_name_is_edited_in_place_and_undone() {
        isolated_test::run(
            "preview::tests::a_name_is_edited_in_place_and_undone",
            || {
                let mut f = fixture(&["a.txt", "b.txt"]);
                let (old, new) = (f.path("a.txt"), f.path("z.txt"));
                click(&mut f, NAME);
                assert_eq!(count(&f, INPUT), 1);
                f.press(Key::Escape);
                assert!(f.rt.state.inline_edit.is_none() && old.exists());

                click(&mut f, NAME);
                f.type_text("z");
                f.press(Key::Enter);
                until(&mut f, |s| s.pane().entry(&new).is_some());
                settled(&mut f);
                assert_eq!(
                    f.rt.state.pane().selection.iter().collect::<Vec<_>>(),
                    [new]
                );

                f.set(|s| actions::run_command(s, "undo"));
                until(&mut f, |s| s.pane().entry(&old).is_some());
                assert!(old.exists());
            },
        );
    }

    #[test]
    fn a_name_that_is_taken_is_marked_before_it_is_sent() {
        let mut f = fixture(&["a.txt", "b.txt"]);
        click(&mut f, NAME);
        type_name(&mut f, "b.txt");
        assert_eq!(count(&f, "error"), 1);
        f.press(Key::Enter);
        assert!(f.rt.state.inline_edit.is_some() && f.rt.state.jobs.is_empty());
        type_name(&mut f, "c.txt");
        assert_eq!(count(&f, "error"), 0);
    }

    #[test]
    fn picking_another_file_saves_the_name_and_keeps_the_new_pick() {
        let mut f = fixture(&["a.txt", "b.txt"]);
        let other = f.path("b.txt");
        click(&mut f, NAME);
        type_name(&mut f, "z.txt");
        let row =
            f.rt.elements()
                .into_iter()
                .find(|e| e.text.as_deref() == Some("b.txt"))
                .unwrap()
                .rect;
        click_at(&mut f, row);
        settled(&mut f);
        assert!(f.path("z.txt").exists() && !f.path("a.txt").exists());
        assert_eq!(
            f.rt.state.pane().selection.iter().collect::<Vec<_>>(),
            [other]
        );
    }

    #[test]
    fn closing_the_preview_saves_the_name() {
        let mut f = fixture(&["a.txt"]);
        click(&mut f, NAME);
        type_name(&mut f, "z.txt");
        f.set(|s| s.preview_open = false);
        until(&mut f, |s| s.inline_edit.is_none());
        settled(&mut f);
        assert!(f.path("z.txt").exists());
    }

    #[test]
    fn a_name_being_edited_follows_a_file_moved_by_something_else() {
        let mut f = fixture(&["a.txt", "b.txt"]);
        let (old, moved) = (f.path("a.txt"), f.path("moved.txt"));
        click(&mut f, NAME);
        std::fs::rename(&old, &moved).unwrap();
        std::fs::write(f.path("c.txt"), "x").unwrap();
        relist(&mut f);
        let shown = |f: &Fixture| {
            f.rt.state
                .inline_edit
                .as_ref()
                .unwrap()
                .edit
                .text
                .to_string()
        };
        assert_eq!(shown(&f), "moved.txt");

        type_name(&mut f, "mine.txt");
        std::fs::rename(&moved, &old).unwrap();
        relist(&mut f);
        assert_eq!(shown(&f), "mine.txt");
        f.press(Key::Enter);
        settled(&mut f);
        assert!(f.path("mine.txt").exists() && !old.exists() && f.path("b.txt").exists());
    }

    #[test]
    fn a_name_being_edited_closes_when_the_file_is_gone() {
        let mut f = fixture(&["a.txt", "b.txt"]);
        click(&mut f, NAME);
        type_name(&mut f, "z.txt");
        std::fs::remove_file(f.path("a.txt")).unwrap();
        relist(&mut f);
        assert!(f.rt.state.inline_edit.is_none() && f.rt.state.jobs.is_empty());
        assert_eq!(f.rt.state.toasts.entries().len(), 1);
        assert!(f.path("b.txt").exists());
    }

    #[test]
    fn permissions_change_from_the_popover_and_undo() {
        isolated_test::run(
            "preview::tests::permissions_change_from_the_popover_and_undo",
            || {
                let mut f = fixture(&["a.txt"]);
                let file = f.path("a.txt");
                put_mode(&file, OPEN[0]);
                relist(&mut f);
                let toggles = [(3, 4), (0, 4)]
                    .map(|(who, may): (u32, u32)| format!("{PERMISSIONS_KEY}-{:o}", may << who));
                let toggle = |f: &mut Fixture| {
                    click(f, &trigger(PERMISSIONS_KEY));
                    for key in &toggles {
                        click(f, key);
                    }
                };

                toggle(&mut f);
                f.press(Key::Escape);
                assert!(f.rt.state.access_edit.is_none() && f.rt.state.jobs.is_empty());

                toggle(&mut f);
                f.press(Key::Enter);
                settled(&mut f);
                assert_eq!(mode(&file), OPEN[1]);

                f.set(|s| actions::run_command(s, "undo"));
                settled(&mut f);
                assert_eq!(mode(&file), OPEN[0]);
                until(&mut f, |s| {
                    s.pane().entry(&file).unwrap().mode & PERMISSION_BITS == OPEN[0]
                });

                toggle(&mut f);
                click_at(&mut f, [4.0, 4.0, 0.0, 0.0]);
                settled(&mut f);
                assert_eq!(mode(&file), OPEN[1]);
            },
        );
    }

    #[test]
    fn permissions_changed_elsewhere_meanwhile_are_kept_and_explained() {
        let mut f = fixture(&["a.txt"]);
        let file = f.path("a.txt");
        put_mode(&file, OPEN[0]);
        relist(&mut f);
        click(&mut f, &trigger(PERMISSIONS_KEY));
        put_mode(&file, 0o640);
        relist(&mut f);
        assert_eq!(f.rt.state.access_edit.as_ref().unwrap().mode, 0o640);

        click(&mut f, &format!("{PERMISSIONS_KEY}-1"));
        put_mode(&file, 0o666);
        relist(&mut f);
        f.press(Key::Enter);
        settled(&mut f);

        assert_eq!(mode(&file), 0o666);
        let entries = f.rt.state.toasts.entries();
        assert!(entries.iter().any(|toast| toast.options.error.is_some()));
    }

    #[test]
    fn a_group_is_picked_from_the_ones_the_user_is_in() {
        use std::os::unix::fs::MetadataExt;
        let mut f = fixture(&["a.txt"]);
        let file = f.path("a.txt");
        let before = file.metadata().unwrap().gid();
        let Some((gid, _)) = joinable_groups(euid())
            .into_iter()
            .find(|(id, _)| *id != before)
        else {
            assert!(rect(&f, &trigger(GROUP_KEY)).is_none());
            return;
        };
        click(&mut f, &trigger(GROUP_KEY));
        assert!(rect(&f, &format!("{GROUP_KEY}-content")).is_some());
        f.set(|s| actions::choose_owner(s, gid));
        settled(&mut f);
        assert_eq!(file.metadata().unwrap().gid(), gid);
        assert_eq!(rect(&f, &trigger(OWNER_KEY)).is_some(), euid() == 0);
    }

    #[test]
    fn what_cannot_be_changed_is_plain_text() {
        let mut f = fixture(&["a.txt", "b.txt"]);
        let editable = |f: &Fixture| {
            [
                NAME.to_owned(),
                trigger(GROUP_KEY),
                trigger(PERMISSIONS_KEY),
            ]
            .map(|key| rect(f, &key).is_some())
        };
        let picks = joinable_groups(euid()).len() > 1;
        assert_eq!(editable(&f), [true, picks, true]);

        std::os::unix::fs::symlink(f.path("a.txt"), f.path("link")).unwrap();
        relist(&mut f);
        let link = f.path("link");
        select(&mut f, link);
        assert_eq!(editable(&f), [true, false, false]);

        f.set(|s| s.pane_mut().select_all());
        assert_eq!(editable(&f), [false; 3]);

        let one = f.path("a.txt");
        select(&mut f, one);
        for location in [Location::Trash, Location::Recent] {
            f.set(|s| s.pane_mut().location = location);
            assert_eq!(editable(&f), [false; 3]);
        }
    }

    #[test]
    fn a_missing_preview_tool_says_what_to_install_in_the_preview() {
        let mut f = fixture(&["book.pdf"]);
        let path = f.path("book.pdf");
        f.set(|s| {
            s.missing = tally_core::needs::Missing::of([(
                Need::Poppler,
                Some("sudo apt install poppler-utils".into()),
            )]);
            s.pane_mut().thumbnails.insert(path.clone(), None);
        });
        f.frame();
        let shown = texts(&f);
        assert!(
            shown
                .iter()
                .any(|text| text == "Install Poppler to show PDF pages"),
            "{shown:?}"
        );
        assert!(
            shown
                .iter()
                .any(|text| text == "sudo apt install poppler-utils"),
            "{shown:?}"
        );
    }

    #[test]
    fn a_damaged_picture_explains_the_failure_in_the_preview() {
        let mut f = fixture(&["broken.png"]);
        let path = f.path("broken.png");
        f.set(|s| {
            s.pane_mut()
                .thumbnails
                .insert_error(path.clone(), "decoder failed".into());
        });
        let shown = texts(&f);
        assert!(
            shown
                .iter()
                .any(|text| text == "This picture can’t be shown"),
            "{shown:?}"
        );
        assert!(
            shown.iter().any(|text| text == "Decoder failed"),
            "{shown:?}"
        );
    }

    #[test]
    fn archive_and_remote_previews_explain_why_they_are_unavailable() {
        let f = Fixture::new(&[]);
        let archive = Entry::from_archive(
            Path::new("/srv/bundle.zip"),
            &[],
            "book.pdf".into(),
            false,
            1,
            None,
            0,
        );
        let notice = preview_notice(&f.rt.state, &archive, crate::glance::Kind::Pdf, false)
            .expect("an archive notice");
        assert_eq!(notice.title, "Preview isn’t available inside archives");
        assert_eq!(notice.detail.as_deref(), Some("Press Space to preview it."));

        let remote = Entry::from_path("sftp://host/photo.png", false);
        let notice = preview_notice(&f.rt.state, &remote, crate::glance::Kind::Image, false)
            .expect("a remote notice");
        assert_eq!(notice.title, "Preview isn’t available for remote files");
        assert_eq!(notice.detail.as_deref(), Some("Open the file to view it."));
    }

    #[test]
    fn preview_locations_name_archive_members_remote_folders_and_trash_origins() {
        let config = tally_core::config::Config::default();

        let remote = Location::Remote {
            label: "host".into(),
            uri: "sftp://me:secret@host/projects".into(),
        };
        let pane = Pane::new(1, remote, &config);
        let entry = Entry::from_path("/unused/notes.txt", false);
        assert_eq!(
            location_fact(&pane, &entry),
            ("Location", "sftp://me@host/projects".into())
        );

        let archive = Location::Archive(ArchiveLocation {
            source: "/srv/bundle.zip".into(),
            inner: vec!["docs".into()],
        });
        let pane = Pane::new(2, archive, &config);
        let entry = Entry::from_archive(
            Path::new("/srv/bundle.zip"),
            &["docs".into()],
            "notes.txt".into(),
            false,
            12,
            None,
            0,
        );
        assert_eq!(
            location_fact(&pane, &entry),
            ("Location", "/srv/bundle.zip/docs".into())
        );

        let pane = Pane::new(3, Location::Trash, &config);
        let mut entry = Entry::from_path("/tmp/trash/files/notes.txt", false);
        entry.set_real_path(Some("/srv/work/notes.txt".into()));
        assert_eq!(
            location_fact(&pane, &entry),
            ("Deleted from", "/srv/work".into())
        );
    }

    #[test]
    fn only_the_owner_or_root_may_change_a_file() {
        let f = Fixture::new(&["a.txt"]);
        let entry = f.rt.state.pane().cursor_entry().unwrap();
        let (mine, other) = (entry.uid, entry.uid + 1);
        let shown = |euid| {
            let Rights {
                permissions,
                owner,
                group,
            } = entry.rights(euid);
            [permissions, owner, group]
        };
        assert_eq!(shown(other), [false; 3]);
        assert_eq!(shown(tally_core::entry::ROOT), [true; 3]);
        if mine != tally_core::entry::ROOT {
            assert_eq!(shown(mine), [true, false, true]);
        }
    }
}
