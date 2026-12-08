use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::SystemTime;

use parking_lot::Mutex;
use rune::{Cx, El, ScrollSpec, col, el, row, text};
use rune_kit::{IconButton, IconButtonVariant, Kit};
use rune_theme_opencode::icons;

use tally_core::Entry;
use tally_core::entry::{format_size, format_time};
use tally_core::thumbnails::MediaInfo;

use crate::actions;
use crate::state::Ui;

const PANE_MAX: f32 = 296.0;
const THUMB_MIN: f32 = 120.0;
const FACT_LABEL_W: f32 = 74.0;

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
    let selected: Vec<&Entry> = pane.selected_entries();
    let entry = if selected.len() == 1 {
        Some(selected[0].clone())
    } else {
        pane.cursor_entry().cloned()
    };
    let mut head = row()
        .w_full()
        .h(36.0)
        .px(10.0)
        .items_center()
        .justify_between()
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_muted);
    head = head.child(
        text("Preview")
            .font(k.ty.small_medium)
            .color(k.c.text_muted),
    );
    head = head.child(
        IconButton::new(&icons::CLOSE)
            .variant(IconButtonVariant::GhostMuted)
            .help("Hide preview")
            .on_press(|s: &mut Ui| actions::toggle_preview(s))
            .build(&k),
    );
    let mut body = col()
        .w_full()
        .h_full()
        .min_h(0.0)
        .fill(k.c.bg_base)
        .child(head);
    if selected.len() > 1 {
        body = body.child(
            col()
                .w_full()
                .grow(1.0)
                .center()
                .gap(6.0)
                .child(rune::icon(&icons::FOLDER, 42.0))
                .child(
                    text(format!("{} items selected", selected.len()))
                        .font(k.ty.ui)
                        .color(k.c.text_base),
                )
                .child(
                    text(format_size(selected.iter().map(|e| e.size).sum()))
                        .font(k.ty.text_small)
                        .color(k.c.text_muted),
                ),
        );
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

    let width = s.preview_width.clamp(208.0, 800.0);
    let thumb_size = (width - 24.0).clamp(THUMB_MIN, PANE_MAX);
    let probe = if entry.archive_index.is_some() {
        None
    } else {
        probe_for(s, &entry)
    };
    let info = probe.as_ref().map(|probe| &probe.info);

    if let Some(error) = entry
        .error
        .clone()
        .or_else(|| probe.as_ref().and_then(|probe| probe.error.clone()))
    {
        body = body.child(
            col()
                .w_full()
                .padding(12.0)
                .gap(10.0)
                .child(error_card(&k, "Can't read this item", error))
                .child(
                    text(entry.name.clone())
                        .font(k.ty.ui_medium)
                        .color(k.c.text_base)
                        .max_lines(2),
                )
                .child(fact_row(&k, "Location", entry.path.display().to_string())),
        );
        return body;
    }

    if entry.is_dir_like() {
        let known = pane.folder_sizes.get(&entry.path).copied();
        let size = entry.folder_size.or(known.and_then(|(size, _)| size));
        let items = entry.folder_items.or(known.and_then(|(_, items)| items));
        if size.is_none() || items.is_none() {
            s.services.request_folder_size(
                s.id,
                entry.path.clone(),
                config.views.folder_size_limit,
            );
        }
        let mut facts = Vec::new();
        push_fact(&mut facts, &k, "Kind", "Folder".into());
        if let Some(items) = items {
            push_fact(
                &mut facts,
                &k,
                "Items",
                if items == 0 {
                    "Empty".into()
                } else if items == 1 {
                    "1 item".into()
                } else {
                    format!("{items} items")
                },
            );
        }
        push_fact(
            &mut facts,
            &k,
            "Size",
            size.map(format_size).unwrap_or_default(),
        );
        push_fact(
            &mut facts,
            &k,
            "Modified",
            format_time(
                entry.modified,
                config.views.date_format,
                config.views.time_format,
            ),
        );
        push_fact(
            &mut facts,
            &k,
            "Created",
            format_time(
                entry.created,
                config.views.date_format,
                config.views.time_format,
            ),
        );
        push_fact(
            &mut facts,
            &k,
            "Owner",
            format!("{} · {}", entry.owner(), entry.group()),
        );
        push_fact(&mut facts, &k, "Permissions", entry.permissions());
        push_fact(
            &mut facts,
            &k,
            "Location",
            entry
                .path
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        );
        let content = col()
            .w_full()
            .gap(10.0)
            .child(
                row()
                    .w_full()
                    .px(12.0)
                    .pt(12.0)
                    .gap(8.0)
                    .items_center()
                    .child(rune::icon(&icons::FOLDER, 24.0).color(k.c.icon_muted))
                    .child(
                        text(entry.name.clone())
                            .font(k.ty.ui_medium)
                            .color(k.c.text_base)
                            .max_lines(2),
                    ),
            )
            .child(col().w_full().padding(12.0).gap(8.0).children(facts));
        body = body.child(
            col()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(
                    el().w_full()
                        .grow(1.0)
                        .min_h(0.0)
                        .scroll(ScrollSpec {
                            stick_bottom: false,
                        })
                        .child(content),
                )
                .child(open_actions(&k, entry.clone())),
        );
        return body;
    }

    let thumb = pane
        .thumbnails
        .get(&entry.path)
        .and_then(|image| image.as_ref());
    if thumb.is_none() {
        s.services.request_thumbnail(
            s.id,
            entry.path.clone(),
            true,
            config.thumbnails.policy,
            config.thumbnails.max_file_mib,
            tally_core::mounts::is_local(&entry.path),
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
        let icon: &'static rune::Icon = icon_for(&entry);
        k.elevate(
            el().size(visual_w, visual_h)
                .radius(k.radius.md)
                .fill(k.c.layer_01)
                .center()
                .child(rune::icon(icon, (visual_h * 0.38).min(88.0))),
            &k.elevation.raised,
        )
    };

    let mut rows = Vec::new();
    push_fact(&mut rows, &k, "Size", format_size(entry.size));
    push_fact(
        &mut rows,
        &k,
        "Modified",
        format_time(
            entry.modified,
            config.views.date_format,
            config.views.time_format,
        ),
    );
    push_fact(
        &mut rows,
        &k,
        "Created",
        format_time(
            entry.created,
            config.views.date_format,
            config.views.time_format,
        ),
    );
    push_fact(
        &mut rows,
        &k,
        "Owner",
        format!("{} · {}", entry.owner(), entry.group()),
    );
    push_fact(&mut rows, &k, "Permissions", entry.permissions());
    push_fact(
        &mut rows,
        &k,
        "Location",
        entry
            .path
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
    );
    push_fact(
        &mut rows,
        &k,
        "Kind",
        info.map(|info| info.mime.clone())
            .or_else(|| entry.mime.clone())
            .unwrap_or_default(),
    );
    if let Some(info) = info {
        let audio = info.mime.starts_with("audio/");
        if !audio {
            push_fact(
                &mut rows,
                &k,
                "Dimensions",
                match (info.width, info.height) {
                    (Some(w), Some(h)) => format!("{w} × {h}"),
                    _ => String::new(),
                },
            );
        }
        push_fact(
            &mut rows,
            &k,
            "Duration",
            info.duration.map(format_duration).unwrap_or_default(),
        );
        push_fact(
            &mut rows,
            &k,
            "Codec",
            info.codec
                .clone()
                .filter(|codec| !(audio && image_codec(codec)))
                .map(|codec| codec.to_ascii_uppercase())
                .unwrap_or_default(),
        );
        push_fact(
            &mut rows,
            &k,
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
            &k,
            "Bitrate",
            info.bitrate
                .filter(|bitrate| *bitrate > 0)
                .map(|bitrate| format!("{} kbps", bitrate / 1000))
                .unwrap_or_default(),
        );
    }
    if let Some(target) = &entry.link_target {
        push_fact(&mut rows, &k, "Target", target.display().to_string());
        if let Some(resolved) = probe.as_ref().and_then(|probe| probe.resolved.clone()) {
            if resolved != *target {
                push_fact(&mut rows, &k, "Resolved", resolved.display().to_string());
            }
        }
    }
    let content = col()
        .w_full()
        .gap(10.0)
        .child(col().w_full().padding(12.0).child(visual))
        .child(
            col().w_full().px(12.0).gap(2.0).child(
                text(entry.name.clone())
                    .font(k.ty.ui_medium)
                    .color(k.c.text_base)
                    .max_lines(2),
            ),
        )
        .child(col().w_full().padding(12.0).gap(8.0).children(rows));
    body = body.child(
        col()
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(
                el().w_full()
                    .grow(1.0)
                    .min_h(0.0)
                    .scroll(ScrollSpec {
                        stick_bottom: false,
                    })
                    .child(content),
            )
            .child(open_actions(&k, entry.clone())),
    );
    body
}

fn open_actions(k: &Kit, entry: Entry) -> El {
    row()
        .w_full()
        .px(12.0)
        .py(8.0)
        .gap(6.0)
        .items_center()
        .border_sides([1.0, 0.0, 0.0, 0.0], k.c.border_muted)
        .child(
            rune_kit::Button::new("Open")
                .variant(rune_kit::ButtonVariant::Submit)
                .on_press(move |s: &mut Ui| {
                    actions::open_entry(s, entry.path.clone(), Default::default())
                })
                .build(k),
        )
        .child(
            IconButton::new(&icons::OUTLINE_EYE)
                .variant(IconButtonVariant::GhostMuted)
                .help("Quick Look")
                .shortcut("Space")
                .on_press(|s: &mut Ui| actions::open_glance(s))
                .build(k),
        )
        .child(
            text("Space")
                .font(k.ty.text_xsmall)
                .color(k.c.text_faint)
                .px(5.0)
                .h(18.0)
                .center()
                .radius(k.radius.sm)
                .fill(k.c.layer_02),
        )
}

fn probe_for(s: &Ui, entry: &Entry) -> Option<Probe> {
    let stamp = Stamp {
        size: entry.size,
        modified: entry.modified,
    };
    {
        let cache = cache().lock();
        if let Some(probe) = cache.get(&entry.path) {
            if probe.stamp == stamp {
                return Some(probe.clone());
            }
        }
    }
    let mut waiting = pending().lock();
    if !waiting.insert(entry.path.clone()) {
        return None;
    }
    drop(waiting);
    let services = s.services.clone();
    let entry = entry.clone();
    std::thread::Builder::new()
        .name("tally-preview".into())
        .spawn(move || {
            let path = entry
                .real_path
                .clone()
                .unwrap_or_else(|| entry.path.clone());
            let resolved = std::fs::canonicalize(&path).ok();
            let error = std::fs::metadata(&path).err().map(|e| e.to_string());
            let info = tally_core::thumbnails::media_info(&path);
            cache().lock().insert(
                entry.path.clone(),
                Probe {
                    stamp,
                    info,
                    resolved,
                    error,
                },
            );
            pending().lock().remove(&entry.path);
            services.wake();
        })
        .ok();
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

fn icon_for(entry: &Entry) -> &'static rune::Icon {
    let mime = entry.mime.as_deref().unwrap_or_default();
    if mime.starts_with("audio/") {
        &icons::OUTLINE_AUDIO
    } else if mime.starts_with("video/") {
        &icons::OUTLINE_VIDEO
    } else if mime.starts_with("image/") {
        &icons::OUTLINE_PHOTO
    } else if mime == "application/pdf" {
        &icons::FILE_DOCUMENT
    } else if entry.is_symlink() {
        &icons::LINK
    } else {
        &icons::FILE_DOCUMENT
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
                .grow(1.0),
        )
}

fn image_codec(codec: &str) -> bool {
    matches!(
        codec.to_ascii_lowercase().as_str(),
        "png" | "mjpeg" | "jpeg" | "jpg" | "bmp" | "gif" | "webp"
    )
}

fn format_duration(seconds: f64) -> String {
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
