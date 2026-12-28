use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

use parking_lot::Mutex;
use rune::{Cx, El, ScrollSpec, col, el, row, text};
use rune_kit::Kit;

use tally_core::Entry;
use tally_core::entry::{LinkState, Measured, format_size, format_time};
use tally_core::thumbnails::MediaInfo;

use crate::services::newest::Lane;
use crate::state::{Pane, Ui};

const THUMB_MIN: f32 = 120.0;
const FACT_LABEL_W: f32 = 88.0;
const PAD: f32 = 16.0;
const HERO_ICON: f32 = 96.0;
const HERO_HEIGHT: f32 = 112.0;
const STACK_ICON: f32 = 72.0;
const STACK_STEP: f32 = 14.0;
const STACK_SHOWN: usize = 3;
const PROBES_KEPT: usize = 256;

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

pub fn view(s: &Ui, cx: &mut Cx<Ui>) -> El {
    let k = crate::view::kit_for(s, cx);
    let config = s.services.config();
    let pane = s.pane();
    let totals = pane.selected_totals();
    let entry = if totals.count == 1 {
        shown_selection(pane).next().cloned()
    } else {
        pane.cursor_entry().cloned()
    };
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
                &format!("{} items selected", totals.count),
                summary.join(" · "),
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
                    "This link is broken",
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
            "Modified",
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
        push_location_facts(
            &mut facts,
            k,
            &entry,
            location_fact(s.pane(), &entry),
            local,
        );
        let visual = icon_card(crate::browser::entry_icon(s, &entry, HERO_ICON, true));
        body = body.child(scroll_body(
            hero(k, visual, &entry.name, summary.join(" · ")),
            facts,
        ));
        return body;
    }

    let thumb = pane
        .thumbnails
        .get(&entry.path())
        .and_then(|image| image.as_ref());
    if local && !pane.thumbnails.contains_key(&entry.path()) {
        s.services.request_thumbnail(
            s.id,
            entry.path(),
            true,
            &config.thumbnails,
            (entry.size, entry.modified),
        );
    }
    let (visual_w, visual_h) = visual_size(info, thumb_size);
    let visual = if let Some(image) = thumb {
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
    push_location_facts(&mut rows, k, &entry, location_fact(s.pane(), &entry), local);
    body = body.child(scroll_body(hero(k, visual, &entry.name, summary), rows));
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

fn hero(k: &Kit, visual: El, name: &str, summary: String) -> El {
    col().w_full().padding(PAD).gap(PAD).child(visual).child(
        col()
            .w_full()
            .gap(2.0)
            .items_center()
            .child(
                text(name.to_owned())
                    .font(k.ty.ui_medium)
                    .color(k.c.text_base)
                    .align(rune::Align::Center)
                    .max_lines(2)
                    .wrap_anywhere()
                    .elide_middle(),
            )
            .child(
                text(summary)
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_muted)
                    .align(rune::Align::Center)
                    .truncate(),
            ),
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

fn push_location_facts(
    rows: &mut Vec<El>,
    k: &Kit,
    entry: &Entry,
    (place, folder): (&'static str, String),
    local: bool,
) {
    push_fact(rows, k, place, folder);
    if local {
        push_fact(rows, k, "Owner", entry.owner());
        push_fact(rows, k, "Group", entry.group());
        push_fact(rows, k, "Permissions", entry.permissions());
    }
}

fn error_card(k: &Kit, title: &str, detail: String) -> El {
    col()
        .w_full()
        .padding(12.0)
        .gap(4.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .child(
            text(title.to_owned())
                .font(k.ty.text_small_medium)
                .color(k.c.text_base),
        )
        .child(
            text(detail)
                .font(k.ty.text_xsmall)
                .color(k.c.text_muted)
                .max_lines(4),
        )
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
        .child(
            text(value)
                .font(k.ty.text_xsmall)
                .color(k.c.text_base)
                .truncate_middle()
                .min_w(0.0)
                .grow(1.0),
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
