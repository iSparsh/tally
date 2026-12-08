use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use rune::{Cx, El, Key, KeyEvent, Player, PlayerState, SurfaceFit, Tx, col, el, row, text};
use rune_kit::{
    Button, ButtonVariant, IconButton, IconButtonVariant, ImageZoom, Kit, Preview, PreviewFrame,
    Progress, Spinner,
};
use rune_theme_opencode::icons;

use tally_core::Entry;
use tally_core::entry::format_size;
use tally_core::thumbnails::MediaInfo;

use crate::actions;
use crate::services::NEXT_ID;
use crate::state::{Glance, GlanceContent, Ui};

const IMAGE_PREVIEW_PT: f32 = 1600.0;
const PDF_SCALE_TO: &str = "1600";
const ARTWORK_PX: u32 = 512;
const TEXT_MAX_BYTES: usize = 512 * 1024;
const TEXT_MAX_LINES: usize = 512;
const VIDEO_MAX_W: f32 = 960.0;
const AUDIO_ART_PX: f32 = 180.0;
const PANEL_MAX_W: f32 = 440.0;

const IMAGE_EXT: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "tif", "tiff", "avif", "jxl", "svg", "svgz",
];
const VIDEO_EXT: &[&str] = &[
    "mp4", "mov", "m4v", "mkv", "webm", "avi", "mpg", "mpeg", "wmv", "flv", "3gp",
];
const AUDIO_EXT: &[&str] = &[
    "mp3", "m4a", "aac", "wav", "aif", "aiff", "flac", "ogg", "opus", "oga", "wma",
];
const TEXT_EXT: &[&str] = &[
    "txt", "md", "markdown", "json", "toml", "yaml", "yml", "xml", "html", "htm", "css", "js",
    "ts", "tsx", "jsx", "rs", "c", "h", "cpp", "hpp", "py", "sh", "bash", "zsh", "fish", "ini",
    "conf", "cfg", "log", "csv", "tsv", "sql", "nix", "go", "java", "kt", "swift", "rb", "php",
    "lua", "vim", "diff", "patch",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Folder,
    Pdf,
    Video,
    Audio,
    Image,
    Text,
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    size: u64,
    modified: Option<SystemTime>,
}

#[derive(Clone)]
struct Facts {
    stamp: Stamp,
    kind: Option<Kind>,
    info: Option<MediaInfo>,
    info_pending: bool,
    pdf_page: u32,
    page_handle: Option<rune::Image>,
    page_error: Option<String>,
    page_pending: bool,
    poster: Option<PathBuf>,
    artwork: Option<PathBuf>,
}

impl Facts {
    fn new(stamp: Stamp) -> Facts {
        Facts {
            stamp,
            kind: None,
            info: None,
            info_pending: false,
            pdf_page: 1,
            page_handle: None,
            page_error: None,
            page_pending: false,
            poster: None,
            artwork: None,
        }
    }
}

static FACTS: OnceLock<Mutex<HashMap<PathBuf, Facts>>> = OnceLock::new();

thread_local! {
    static HANDLES: RefCell<HashMap<PathBuf, rune::Image>> = RefCell::new(HashMap::new());
}

fn keep_image(services: &crate::services::Services, path: &Path, points: f32) -> rune::Image {
    HANDLES.with(|handles| {
        let mut handles = handles.borrow_mut();
        if let Some(image) = handles.get(path) {
            return image.clone();
        }
        let image = services.images().file(path, points, 2.0);
        if handles.len() > 8 {
            handles.clear();
        }
        handles.insert(path.to_path_buf(), image.clone());
        image
    })
}

fn facts_map() -> &'static Mutex<HashMap<PathBuf, Facts>> {
    FACTS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn stamp_of(entry: &Entry) -> Stamp {
    Stamp {
        size: entry.size,
        modified: entry.modified,
    }
}

fn facts_snapshot(entry: &Entry) -> Facts {
    let stamp = stamp_of(entry);
    let mut map = facts_map().lock();
    match map.get(&entry.path) {
        Some(facts) if facts.stamp == stamp => facts.clone(),
        _ => {
            let facts = Facts::new(stamp);
            map.insert(entry.path.clone(), facts.clone());
            facts
        }
    }
}

fn update_facts(path: &Path, stamp: Stamp, f: impl FnOnce(&mut Facts)) {
    let mut map = facts_map().lock();
    match map.get_mut(path) {
        Some(facts) if facts.stamp == stamp => f(facts),
        _ => {
            let mut facts = Facts::new(stamp);
            f(&mut facts);
            map.insert(path.to_path_buf(), facts);
        }
    }
}

pub fn request_preview(ui: &mut Ui, _request: u64) {
    let Some(glance) = &ui.glance else { return };
    let entry = glance.entry.clone();
    let config = ui.services.config();
    let path = entry.path.clone();
    let mime = tally_core::xdg::detect_mime(&path);
    let kind = kind_of(&entry, Some(&mime));
    let stamp = stamp_of(&entry);
    update_facts(&path, stamp, |facts| facts.kind = Some(kind));

    match kind {
        Kind::Folder => {
            ui.services
                .request_folder_size(ui.id, path, config.views.folder_size_limit);
        }
        Kind::Pdf => {
            ensure_media(ui, &entry);
            ensure_pdf_page(ui, &entry, stamp);
        }
        Kind::Video => {
            ensure_player(ui, &entry, false);
            ensure_media(ui, &entry);
            ui.services.request_thumbnail(
                ui.id,
                path,
                true,
                config.thumbnails.policy,
                config.thumbnails.max_file_mib,
                tally_core::mounts::is_local(&entry.path),
            );
        }
        Kind::Audio => {
            ensure_player(ui, &entry, true);
            ensure_media(ui, &entry);
        }
        Kind::Image => prepare_image(ui, &entry),
        Kind::Text => {
            if let Some(glance) = &mut ui.glance {
                if !matches!(
                    glance.content,
                    GlanceContent::Text(_) | GlanceContent::Error(_)
                ) {
                    glance.content =
                        match tally_core::thumbnails::read_text_preview(&path, TEXT_MAX_BYTES) {
                            Ok(text) => GlanceContent::Text(text),
                            Err(e) => GlanceContent::Error(e.to_string()),
                        };
                }
            }
        }
        Kind::Other => {
            if let Some(glance) = &mut ui.glance {
                if matches!(glance.content, GlanceContent::Loading) {
                    glance.content =
                        GlanceContent::Error("No preview is available for this file".into());
                }
            }
        }
    }
}

pub fn on_thumbnail(
    ui: &mut Ui,
    path: &std::path::Path,
    result: &Result<Option<std::path::PathBuf>, String>,
) {
    let Some(glance) = &mut ui.glance else { return };
    if glance.entry.path != path {
        return;
    }
    let stamp = stamp_of(&glance.entry);
    let kind = facts_snapshot(&glance.entry)
        .kind
        .unwrap_or_else(|| kind_of(&glance.entry, None));
    match result {
        Ok(Some(cached)) => {
            if kind == Kind::Image {
                let replace = !matches!(glance.content, GlanceContent::Image { .. });
                if replace {
                    let size = image_size(path).unwrap_or([1600.0, 1000.0]);
                    let image = ui
                        .services
                        .images()
                        .file_scaled(cached, IMAGE_PREVIEW_PT, 1.0);
                    glance.content = GlanceContent::Image { image, size };
                }
            } else {
                let cached = cached.clone();
                update_facts(path, stamp, |facts| facts.poster = Some(cached));
            }
        }
        Ok(None) => {
            if matches!(kind, Kind::Other) && matches!(glance.content, GlanceContent::Loading) {
                glance.content =
                    GlanceContent::Error("No preview is available for this file".into());
            }
        }
        Err(e) => {
            if matches!(kind, Kind::Image | Kind::Other)
                && matches!(glance.content, GlanceContent::Loading)
            {
                glance.content = GlanceContent::Error(e.clone());
            }
        }
    }
    ui.services.wake();
}

fn prepare_image(ui: &mut Ui, entry: &Entry) {
    let path = entry.path.clone();
    let size = image_size(&path).unwrap_or([1600.0, 1000.0]);
    let limits = rune::ImageLimits::new()
        .with_max_source_side(16_384)
        .with_max_source_pixels(200_000_000);
    let image = ui
        .services
        .images()
        .file_scaled_with_limits(&path, IMAGE_PREVIEW_PT, 1.0, limits);
    if let Some(glance) = &mut ui.glance {
        if glance.entry.path == path {
            glance.content = GlanceContent::Image { image, size };
        }
    }
}

fn image_size(path: &Path) -> Option<[f32; 2]> {
    let info = tally_core::thumbnails::media_info(path);
    match (info.width, info.height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Some([w as f32, h as f32]),
        _ => None,
    }
}

fn ensure_player(ui: &mut Ui, entry: &Entry, audio: bool) {
    let Some(glance) = &mut ui.glance else { return };
    if glance.entry.path != entry.path || glance.player.is_some() {
        return;
    }
    let player = if audio {
        Player::audio(entry.path.clone())
    } else {
        Player::file(entry.path.clone())
    };
    player.set_looping(false);
    if !audio {
        player.set_muted(true);
    }
    glance.player = Some(player);
}

fn ensure_media(ui: &mut Ui, entry: &Entry) {
    let stamp = stamp_of(entry);
    let facts = facts_snapshot(entry);
    if facts.info.is_some() || facts.info_pending {
        return;
    }
    update_facts(&entry.path, stamp, |facts| facts.info_pending = true);
    let services = ui.services.clone();
    let path = entry.path.clone();
    std::thread::Builder::new()
        .name("tally-media".into())
        .spawn(move || {
            let info = tally_core::thumbnails::media_info(&path);
            let audio = is_audio(&info, &path);
            update_facts(&path, stamp, |facts| {
                facts.info = Some(info);
                facts.info_pending = false;
            });
            services.wake();
            if audio {
                if let Some(artwork) = extract_artwork(&path, stamp) {
                    update_facts(&path, stamp, |facts| facts.artwork = Some(artwork));
                    services.wake();
                }
            }
        })
        .ok();
}

fn ensure_pdf_page(ui: &mut Ui, entry: &Entry, stamp: Stamp) {
    let facts = facts_snapshot(entry);
    if facts.page_handle.is_some() || facts.page_pending {
        return;
    }
    let page = facts.pdf_page.max(1);
    update_facts(&entry.path, stamp, |facts| {
        facts.page_error = None;
        facts.page_pending = true;
    });
    let services = ui.services.clone();
    let path = entry.path.clone();
    std::thread::Builder::new()
        .name("tally-pdf".into())
        .spawn(move || {
            let result = render_pdf_page(&path, stamp, page);
            let handle = result
                .as_ref()
                .ok()
                .map(|page_path| services.images().file(page_path, 760.0, 2.0));
            if let Some(image) = handle.as_ref() {
                let watcher = services.clone();
                let image = image.clone();
                std::thread::Builder::new()
                    .name("tally-page-wake".into())
                    .spawn(move || {
                        for _ in 0..25 {
                            if image.is_ready() || image.error().is_some() {
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(120));
                            watcher.wake();
                        }
                        watcher.wake();
                    })
                    .ok();
            }
            update_facts(&path, stamp, |facts| {
                if facts.pdf_page != page {
                    return;
                }
                facts.page_pending = false;
                match result {
                    Ok(_) => {
                        facts.page_handle = handle;
                        facts.page_error = None;
                    }
                    Err(e) => {
                        facts.page_handle = None;
                        facts.page_error = Some(e);
                    }
                }
            });
            services.wake();
        })
        .ok();
}

fn pdf_page_step(ui: &mut Ui, delta: i32) -> bool {
    let Some(glance) = &ui.glance else {
        return false;
    };
    let entry = glance.entry.clone();
    let stamp = stamp_of(&entry);
    let facts = facts_snapshot(&entry);
    let Some(pages) = facts
        .info
        .as_ref()
        .and_then(|info| info.pages)
        .filter(|pages| *pages > 0)
    else {
        return false;
    };
    let next = (facts.pdf_page.max(1) as i32 + delta).clamp(1, pages as i32) as u32;
    if next == facts.pdf_page.max(1) {
        return false;
    }
    update_facts(&entry.path, stamp, |facts| {
        facts.pdf_page = next;
        facts.page_handle = None;
        facts.page_error = None;
        facts.page_pending = false;
    });
    ensure_pdf_page(ui, &entry, stamp);
    true
}

fn toggle_video(ui: &mut Ui) {
    let Some(player) = ui.glance.as_mut().and_then(|glance| glance.player.as_mut()) else {
        return;
    };
    if player.is_playing() {
        player.pause();
    } else {
        player.set_muted(false);
        player.play();
    }
}

fn toggle_audio(ui: &mut Ui) {
    toggle_video(ui);
}

pub fn view(s: &Ui, cx: &mut Cx<Ui>) -> Option<El> {
    let glance = s.glance.as_ref()?;
    let k = crate::view::kit_for(s, cx);
    let window = rune::memo::layout_size("tally-root").unwrap_or([1200.0, 800.0]);
    let entry = &glance.entry;
    let facts = facts_snapshot(entry);
    let kind = facts.kind.unwrap_or_else(|| kind_of(entry, None));
    let leading = title_bar(&k, entry);
    let info = meta_line(s, entry, &facts);
    let trailing = text(info.clone())
        .font(k.ty.text_xsmall)
        .color(k.c.text_muted)
        .max_lines(1);

    match kind {
        Kind::Folder => {
            return Some(frame(
                &k,
                folder_card(s, &k, entry),
                leading,
                trailing,
                gallery_key,
            ));
        }
        Kind::Pdf => {
            return Some(frame(
                &k,
                pdf_card(&k, &facts, window),
                leading,
                trailing,
                pdf_key,
            ));
        }
        Kind::Video => {
            return Some(frame(
                &k,
                video_card(s, &k, entry, &facts, window),
                leading,
                trailing,
                video_key,
            ));
        }
        Kind::Audio => {
            return Some(frame(
                &k,
                audio_card(s, &k, entry, &facts),
                leading,
                trailing,
                audio_key,
            ));
        }
        Kind::Image => {
            if let GlanceContent::Image { image, size } = &glance.content {
                if image.error().is_none() && !image.is_ready() {
                    let body = spinner_card(&k, "Loading image", 360.0, 220.0);
                    return Some(frame(&k, body, leading, trailing, gallery_key));
                }
                if let Some(error) = image.error() {
                    return Some(frame(
                        &k,
                        error_card(&k, error.to_string()),
                        leading,
                        trailing,
                        gallery_key,
                    ));
                }
                let el = el()
                    .key("glance-image")
                    .pixels_fit(image.pixels(), SurfaceFit::Fit);
                let total = s.pane().visible_entries().count();
                let mut arrows = row().gap(2.0).items_center();
                if total > 1 {
                    arrows = arrows
                        .child(
                            IconButton::new(&icons::OUTLINE_ARROW_LEFT)
                                .variant(IconButtonVariant::GhostMuted)
                                .help("Previous (←)")
                                .disabled(glance.index == 0)
                                .on_press(|s: &mut Ui| step(s, -1))
                                .build(&k)
                                .focusable(false),
                        )
                        .child(
                            IconButton::new(&icons::OUTLINE_ARROW_RIGHT)
                                .variant(IconButtonVariant::GhostMuted)
                                .help("Next (→)")
                                .disabled(glance.index + 1 >= total)
                                .on_press(|s: &mut Ui| step(s, 1))
                                .build(&k)
                                .focusable(false),
                        );
                }
                let image_trailing = row()
                    .gap(8.0)
                    .items_center()
                    .child(
                        text(entry.name.clone())
                            .font(k.ty.text_small_medium)
                            .color(k.c.text_base)
                            .max_lines(1),
                    )
                    .child(text(info).font(k.ty.text_xsmall).color(k.c.text_muted));
                let mut preview =
                    Preview::new(|s: &mut Ui| &mut s.glance.as_mut().unwrap().zoom, *size, el)
                        .on_close(|s, tx| actions::close_glance(s, tx))
                        .on_key(|s, ev, _| match &ev.key {
                            Key::Left => {
                                step(s, -1);
                                true
                            }
                            Key::Right => {
                                step(s, 1);
                                true
                            }
                            _ => false,
                        })
                        .leading(arrows)
                        .trailing(image_trailing);
                if s.glance.as_ref().is_some_and(|g| g.show_details) {
                    preview = preview.trailing(details_card(s, &k, &facts));
                }
                return Some(preview.build(&glance.zoom, &k, window, false));
            }
            if let GlanceContent::Error(message) = &glance.content {
                return Some(frame(
                    &k,
                    error_card(&k, message.clone()),
                    leading,
                    trailing,
                    gallery_key,
                ));
            }
            let body = spinner_card(&k, "Loading image", 360.0, 220.0);
            return Some(frame(&k, body, leading, trailing, gallery_key));
        }
        Kind::Text => {
            return match &glance.content {
                GlanceContent::Text(content) if text_is_binary(content) => Some(frame(
                    &k,
                    error_card(
                        &k,
                        "This file looks binary and can't be shown as text".into(),
                    ),
                    leading,
                    trailing,
                    gallery_key,
                )),
                GlanceContent::Text(content) => Some(frame(
                    &k,
                    text_card(&k, content, window),
                    leading,
                    trailing,
                    gallery_key,
                )),
                GlanceContent::Error(message) => Some(frame(
                    &k,
                    error_card(&k, message.clone()),
                    leading,
                    trailing,
                    gallery_key,
                )),
                _ => Some(frame(
                    &k,
                    spinner_card(&k, "Loading file", 360.0, 200.0),
                    leading,
                    trailing,
                    gallery_key,
                )),
            };
        }
        Kind::Other => {
            let body = match &glance.content {
                GlanceContent::Text(content) if !text_is_binary(content) => {
                    text_card(&k, content, window)
                }
                GlanceContent::Text(_) => error_card(
                    &k,
                    "This file looks binary and can't be shown as text".into(),
                ),
                GlanceContent::Error(message) => error_card(&k, message.clone()),
                GlanceContent::Loading => spinner_card(&k, "Loading preview", 360.0, 220.0),
                _ => {
                    if let Some(poster) = facts.poster.clone() {
                        let image = keep_image(s.services.as_ref(), &poster, 640.0);
                        el().key("glance-poster")
                            .w(520.0)
                            .h(320.0)
                            .radius(k.radius.md)
                            .clip_rounded(k.radius.md)
                            .pixels_fit(image.pixels(), SurfaceFit::Fit)
                    } else {
                        error_card(&k, "No preview is available for this file".into())
                    }
                }
            };
            Some(frame(&k, body, leading, trailing, gallery_key))
        }
    }
}

fn frame(
    k: &Kit,
    body: El,
    leading: El,
    trailing: El,
    on_key: impl Fn(&mut Ui, &KeyEvent, &mut Tx) -> bool + 'static,
) -> El {
    PreviewFrame::new(body)
        .on_close(|s: &mut Ui, tx| actions::close_glance(s, tx))
        .on_key(on_key)
        .leading(leading)
        .trailing(trailing)
        .build(k)
}

fn step(ui: &mut Ui, delta: isize) {
    let Some(glance) = &ui.glance else { return };
    let entries: Vec<Entry> = ui.pane().visible_entries().cloned().collect();
    if entries.is_empty() {
        return;
    }
    let current = entries
        .iter()
        .position(|entry| entry.path == glance.entry.path)
        .unwrap_or_else(|| glance.index.min(entries.len() - 1));
    let next = (current as isize + delta).clamp(0, entries.len() as isize - 1) as usize;
    if next == current {
        return;
    }
    let entry = entries[next].clone();
    let request = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    ui.glance = Some(Glance {
        entry,
        index: next,
        zoom: ImageZoom::new(),
        content: GlanceContent::Loading,
        player: None,
        show_details: false,
    });
    request_preview(ui, request);
}

fn gallery_key(s: &mut Ui, ev: &KeyEvent, _: &mut Tx) -> bool {
    match &ev.key {
        Key::Left => {
            step(s, -1);
            true
        }
        Key::Right => {
            step(s, 1);
            true
        }
        _ => false,
    }
}

fn pdf_key(s: &mut Ui, ev: &KeyEvent, _: &mut Tx) -> bool {
    match &ev.key {
        Key::Left => {
            if !pdf_page_step(s, -1) {
                step(s, -1);
            }
            true
        }
        Key::Right => {
            if !pdf_page_step(s, 1) {
                step(s, 1);
            }
            true
        }
        _ => false,
    }
}

fn video_key(s: &mut Ui, ev: &KeyEvent, tx: &mut Tx) -> bool {
    match &ev.key {
        Key::Text(t) if t == " " => {
            toggle_video(s);
            true
        }
        _ => gallery_key(s, ev, tx),
    }
}

fn audio_key(s: &mut Ui, ev: &KeyEvent, tx: &mut Tx) -> bool {
    match &ev.key {
        Key::Text(t) if t == " " => {
            toggle_audio(s);
            true
        }
        _ => gallery_key(s, ev, tx),
    }
}

fn title_bar(k: &Kit, entry: &Entry) -> El {
    row().gap(8.0).child(
        text(entry.name.clone())
            .font(k.ty.text_small_medium)
            .color(k.c.text_base)
            .max_lines(1),
    )
}

fn meta_line(s: &Ui, entry: &Entry, facts: &Facts) -> String {
    let mut parts = vec![entry.type_label()];
    if entry.is_dir_like() {
        let (size, items) = folder_facts(s, entry);
        if let Some(size) = size {
            parts.push(format_size(size));
        }
        if let Some(items) = items {
            parts.push(items_label(items));
        }
    } else {
        parts.push(format_size(entry.size));
        if let Some(info) = &facts.info {
            if let Some(pages) = info.pages.filter(|pages| *pages > 0) {
                if facts.kind == Some(Kind::Pdf) {
                    parts.push(format!("Page {} of {pages}", facts.pdf_page.max(1)));
                } else {
                    parts.push(format!(
                        "{pages} {}",
                        if pages == 1 { "page" } else { "pages" }
                    ));
                }
            }
            if let Some(duration) = info.duration.filter(|d| *d > 0.0) {
                parts.push(format_duration(duration));
            }
            if let Some(codec) = &info.codec {
                if !(facts.kind == Some(Kind::Audio) && image_codec(codec)) {
                    parts.push(codec.to_ascii_uppercase());
                }
            }
            if let (Some(title), Some(artist)) = (&info.title, &info.artist) {
                parts.push(format!("{artist} · {title}"));
            }
        }
    }
    if let Some(modified) = entry.modified {
        let config = crate::services::Services::global().config();
        parts.push(tally_core::entry::format_time(
            Some(modified),
            config.views.date_format,
            config.views.time_format,
        ));
    }
    parts.join(" · ")
}

fn folder_facts(s: &Ui, entry: &Entry) -> (Option<u64>, Option<u64>) {
    let known = s.pane().folder_sizes.get(&entry.path).copied();
    let size = entry.folder_size.or(known.and_then(|(size, _)| size));
    let items = entry.folder_items.or(known.and_then(|(_, items)| items));
    (size, items)
}

fn items_label(items: u64) -> String {
    if items == 0 {
        "Empty folder".into()
    } else if items == 1 {
        "1 item".into()
    } else {
        format!("{items} items")
    }
}

fn folder_card(s: &Ui, k: &Kit, entry: &Entry) -> El {
    let (size, items) = folder_facts(s, entry);
    let config = crate::services::Services::global().config();
    let sub = match items {
        Some(items) => items_label(items),
        None => "Calculating size".into(),
    };
    let header = row()
        .gap(12.0)
        .items_center()
        .child(
            el().size(44.0, 44.0)
                .center()
                .child(rune::icon(&icons::FOLDER, 30.0)),
        )
        .child(
            col()
                .gap(2.0)
                .child(
                    text(entry.name.clone())
                        .font(k.ty.ui_medium)
                        .color(k.c.text_base)
                        .max_lines(1),
                )
                .child(text(sub).font(k.ty.text_small).color(k.c.text_muted)),
        );
    let mut card = col()
        .w(PANEL_MAX_W)
        .padding(20.0)
        .gap(14.0)
        .radius(k.radius.lg)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .child(header);
    for (label, value) in [
        ("Size", size.map(format_size).unwrap_or_default()),
        (
            "Location",
            entry
                .path
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        ),
        (
            "Modified",
            tally_core::entry::format_time(
                entry.modified,
                config.views.date_format,
                config.views.time_format,
            ),
        ),
    ] {
        if value.is_empty() {
            continue;
        }
        card = card.child(
            row()
                .gap(10.0)
                .child(
                    text(label)
                        .w(74.0)
                        .font(k.ty.text_xsmall)
                        .color(k.c.text_muted),
                )
                .child(
                    text(value)
                        .grow(1.0)
                        .font(k.ty.text_xsmall)
                        .color(k.c.text_base)
                        .truncate_middle(),
                ),
        );
    }
    card
}

fn pdf_card(k: &Kit, facts: &Facts, window: [f32; 2]) -> El {
    if let Some(error) = &facts.page_error {
        return error_card(k, error.clone());
    }
    let Some(image) = facts.page_handle.as_ref() else {
        return spinner_card(k, "Loading page", 420.0, 360.0);
    };
    let width = (window[0] * 0.64).clamp(320.0, 900.0);
    let height = (window[1] * 0.72).clamp(240.0, 700.0);
    if let Some(error) = image.error() {
        return error_card(k, error.to_string());
    }
    if !image.is_ready() {
        return spinner_card(k, "Loading page", 420.0, 360.0);
    }
    let pages = facts.info.as_ref().and_then(|info| info.pages).unwrap_or(0);
    let mut body = col().w(width).gap(8.0).items_center();
    body = body.child(
        el().key("glance-pdf-page")
            .w(width)
            .h(height)
            .radius(k.radius.md)
            .clip_rounded(k.radius.md)
            .pixels_fit(image.pixels(), SurfaceFit::Fit),
    );
    if pages > 1 {
        body = body.child(
            text(format!("Page {} of {pages}", facts.pdf_page.max(1)))
                .font(k.ty.text_small)
                .color(k.c.text_muted),
        );
    }
    body
}

fn video_card(s: &Ui, k: &Kit, entry: &Entry, facts: &Facts, window: [f32; 2]) -> El {
    let Some(player) = s.glance.as_ref().and_then(|glance| glance.player.as_ref()) else {
        return spinner_card(k, "Loading video", 420.0, 260.0);
    };
    let width = (window[0] * 0.7).clamp(320.0, VIDEO_MAX_W);
    let (nw, nh) = player
        .natural_size()
        .or_else(|| {
            facts
                .info
                .as_ref()
                .and_then(|info| match (info.width, info.height) {
                    (Some(w), Some(h)) if w > 0 && h > 0 => Some((w, h)),
                    _ => None,
                })
        })
        .unwrap_or((16, 9));
    let height = (width * nh as f32 / nw.max(1) as f32).clamp(180.0, window[1] * 0.62);
    let state = player.state();
    let failed = matches!(state, PlayerState::Failed(_));
    let poster = facts.poster.clone();
    let pane_thumb = s
        .pane()
        .thumbnails
        .get(&entry.path)
        .and_then(|image| image.as_ref());
    let mut body = col().w(width).gap(10.0);
    let frame = el()
        .key("glance-video")
        .w(width)
        .h(height)
        .radius(k.radius.md)
        .clip_rounded(k.radius.md);
    if failed {
        body = body.child(video_still(
            s,
            k,
            &frame,
            poster.as_deref(),
            pane_thumb,
            width,
        ));
        if let PlayerState::Failed(error) = &state {
            body = body.child(
                text(playback_note(error))
                    .font(k.ty.text_small)
                    .color(k.c.text_muted)
                    .max_lines(2),
            );
        }
    } else {
        body = body.child(
            frame
                .on_press(|s: &mut Ui| toggle_video(s))
                .video(player, SurfaceFit::Fit),
        );
        let duration = player.duration().filter(|d| *d > 0.0).unwrap_or(0.0);
        let progress = if duration > 0.0 {
            (player.time() / duration).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        body = body.child(Progress::new(Some(progress)).build(k));
        let label = if duration > 0.0 {
            format!(
                "{} / {}",
                format_duration(player.time()),
                format_duration(duration)
            )
        } else {
            format_duration(player.time())
        };
        let mut controls = row().w_full().gap(10.0).items_center();
        controls = controls.child(
            Button::new(if player.is_playing() { "Pause" } else { "Play" })
                .variant(ButtonVariant::Ghost)
                .on_press(|s: &mut Ui| toggle_video(s))
                .build(k),
        );
        controls = controls.child(text(label).font(k.ty.text_small).color(k.c.text_muted));
        body = body.child(controls);
    }
    if let Some(info) = &facts.info {
        let mut details = vec![entry.type_label()];
        if let Some(codec) = &info.codec {
            details.push(codec.to_ascii_uppercase());
        }
        if let (Some(w), Some(h)) = (info.width, info.height) {
            details.push(format!("{w} × {h}"));
        }
        body = body.child(
            text(details.join(" · "))
                .font(k.ty.text_xsmall)
                .color(k.c.text_muted),
        );
    }
    body
}

fn video_still(
    s: &Ui,
    k: &Kit,
    frame: &El,
    poster: Option<&Path>,
    pane_thumb: Option<&rune::Image>,
    width: f32,
) -> El {
    let frame = frame.to_owned();
    if let Some(image) = pane_thumb {
        return frame.pixels_fit(image.pixels(), SurfaceFit::Fit);
    }
    if let Some(poster) = poster {
        let image = keep_image(s.services.as_ref(), poster, width);
        return frame.pixels_fit(image.pixels(), SurfaceFit::Fit);
    }
    frame
        .fill(k.c.layer_01)
        .center()
        .child(rune::icon(&icons::OUTLINE_VIDEO, 48.0))
}

fn image_codec(codec: &str) -> bool {
    matches!(
        codec.to_ascii_lowercase().as_str(),
        "png" | "mjpeg" | "jpeg" | "jpg" | "bmp" | "gif" | "webp"
    )
}

fn audio_note(error: &str) -> String {
    let lower = error.to_ascii_lowercase();
    if lower.contains("isn't supported") || lower.contains("not supported") {
        "This build can't play audio here.".into()
    } else {
        format!("Can't play this file: {error}")
    }
}

fn playback_note(error: &str) -> String {
    let lower = error.to_ascii_lowercase();
    if lower.contains("isn't supported") || lower.contains("not supported") {
        "This build can't play the file here. Showing a still frame.".into()
    } else {
        format!("Can't play this file: {error}")
    }
}

fn audio_card(s: &Ui, k: &Kit, entry: &Entry, facts: &Facts) -> El {
    let info = facts.info.as_ref();
    let title = info
        .and_then(|info| info.title.clone())
        .unwrap_or_else(|| entry.name.clone());
    let artist = info
        .and_then(|info| info.artist.clone())
        .unwrap_or_else(|| entry.type_label());
    let art = facts
        .artwork
        .as_deref()
        .map(|art| keep_image(s.services.as_ref(), art, AUDIO_ART_PX));
    let art_el = match art {
        Some(image) => el()
            .key("glance-artwork")
            .size(AUDIO_ART_PX, AUDIO_ART_PX)
            .radius(k.radius.md)
            .clip_rounded(k.radius.md)
            .pixels_fit(image.pixels(), SurfaceFit::Fit),
        None => el()
            .size(AUDIO_ART_PX, AUDIO_ART_PX)
            .radius(k.radius.md)
            .fill(k.c.layer_02)
            .center()
            .child(rune::icon(&icons::OUTLINE_AUDIO, 54.0)),
    };
    let player = s.glance.as_ref().and_then(|glance| glance.player.as_ref());
    let state = player.map(|player| player.state());
    let failed = matches!(state, Some(PlayerState::Failed(_)));
    let mut body = col()
        .w(380.0)
        .padding(20.0)
        .gap(14.0)
        .radius(k.radius.lg)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .items_center()
        .child(art_el)
        .child(
            text(title)
                .font(k.ty.ui_medium)
                .color(k.c.text_base)
                .max_lines(2)
                .center(),
        )
        .child(
            text(artist)
                .font(k.ty.text_small)
                .color(k.c.text_muted)
                .max_lines(1),
        );
    if let Some(player) = player {
        if failed {
            if let Some(PlayerState::Failed(error)) = &state {
                body = body.child(
                    text(audio_note(error))
                        .font(k.ty.text_small)
                        .color(k.c.text_muted)
                        .max_lines(2)
                        .center(),
                );
            }
        } else {
            let duration = player.duration().filter(|d| *d > 0.0).unwrap_or(0.0);
            let progress = if duration > 0.0 {
                (player.time() / duration).clamp(0.0, 1.0) as f32
            } else {
                0.0
            };
            body = body.child(Progress::new(Some(progress)).build(k));
            let label = if duration > 0.0 {
                format!(
                    "{} / {}",
                    format_duration(player.time()),
                    format_duration(duration)
                )
            } else {
                format_duration(player.time())
            };
            let mut controls = row().gap(10.0).items_center();
            controls = controls.child(
                Button::new(if player.is_playing() { "Pause" } else { "Play" })
                    .variant(ButtonVariant::Ghost)
                    .on_press(|s: &mut Ui| toggle_audio(s))
                    .build(k),
            );
            controls = controls.child(text(label).font(k.ty.text_small).color(k.c.text_muted));
            body = body.child(controls);
        }
    }
    if let Some(info) = info {
        let mut details = Vec::new();
        if let Some(codec) = &info.codec {
            if !image_codec(codec) {
                details.push(codec.to_ascii_uppercase());
            }
        }
        if let Some(bitrate) = info.bitrate.filter(|b| *b > 0) {
            details.push(format!("{} kbps", bitrate / 1000));
        }
        if !details.is_empty() {
            body = body.child(
                text(details.join(" · "))
                    .font(k.ty.text_xsmall)
                    .color(k.c.text_muted),
            );
        }
    }
    body
}

fn text_card(k: &Kit, content: &str, window: [f32; 2]) -> El {
    let width = (window[0] * 0.72).clamp(360.0, 900.0);
    let max_height = (window[1] * 0.74).clamp(240.0, 700.0);
    let lines = content.lines().count().clamp(1, TEXT_MAX_LINES);
    let height = ((lines as f32) * 18.0 + 32.0).min(max_height).max(160.0);
    col()
        .key("glance-text-body")
        .w(width)
        .h(height)
        .padding(16.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
        .child(
            text(content.to_owned())
                .font(k.ty.mono)
                .color(k.c.text_base)
                .selectable(true)
                .w_full(),
        )
}

fn spinner_card(k: &Kit, label: &str, width: f32, height: f32) -> El {
    col()
        .w(width)
        .h(height)
        .center()
        .gap(12.0)
        .radius(k.radius.lg)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .child(Spinner::new().size(20.0).build(k))
        .child(text(label.to_owned()).font(k.ty.ui).color(k.c.text_muted))
}

fn error_card(k: &Kit, message: String) -> El {
    col()
        .w(PANEL_MAX_W)
        .padding(22.0)
        .gap(10.0)
        .radius(k.radius.lg)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .items_center()
        .child(rune::icon(&icons::FILE_DOCUMENT, 36.0))
        .child(
            text(message)
                .font(k.ty.ui)
                .color(k.c.text_muted)
                .max_lines(4)
                .center(),
        )
}

fn details_card(s: &Ui, k: &Kit, facts: &Facts) -> El {
    let Some(glance) = &s.glance else { return el() };
    let info = facts.info.clone().unwrap_or_default();
    let mut card = col()
        .w(300.0)
        .padding(12.0)
        .gap(6.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted);
    card = card.child(text("Details").font(k.ty.small_medium).color(k.c.text_base));
    for (label, value) in [
        ("Type", info.mime.clone()),
        ("Size", format_size(glance.entry.size)),
        ("Format", info.format.clone().unwrap_or_default()),
        (
            "Dimensions",
            match (info.width, info.height) {
                (Some(w), Some(h)) => format!("{w} × {h}"),
                _ => String::new(),
            },
        ),
        (
            "Pages",
            info.pages.map(|p| p.to_string()).unwrap_or_default(),
        ),
        (
            "Duration",
            info.duration.map(format_duration).unwrap_or_default(),
        ),
        (
            "Location",
            glance
                .entry
                .path
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
        ),
    ] {
        if value.is_empty() {
            continue;
        }
        card = card.child(
            row()
                .gap(8.0)
                .child(
                    text(label)
                        .w(82.0)
                        .font(k.ty.text_xsmall)
                        .color(k.c.text_muted),
                )
                .child(
                    text(value)
                        .font(k.ty.text_xsmall)
                        .color(k.c.text_base)
                        .truncate_middle(),
                ),
        );
    }
    card
}

fn text_is_binary(content: &str) -> bool {
    let bytes = content.as_bytes();
    if bytes.iter().take(8192).any(|byte| *byte == 0) {
        return true;
    }
    let sample = &bytes[..bytes.len().min(8192)];
    if sample.is_empty() {
        return false;
    }
    let odd = sample
        .iter()
        .filter(|byte| **byte < 9 || (**byte > 13 && **byte < 32))
        .count();
    odd * 100 / sample.len() > 1 || content.contains('\u{FFFD}')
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

fn kind_of(entry: &Entry, mime: Option<&str>) -> Kind {
    if entry.is_dir_like() {
        return Kind::Folder;
    }
    let mime = mime.or(entry.mime.as_deref()).unwrap_or_default();
    if mime == "application/pdf" {
        return Kind::Pdf;
    }
    if mime.starts_with("video/") {
        return Kind::Video;
    }
    if mime.starts_with("audio/") {
        return Kind::Audio;
    }
    if mime.starts_with("image/") {
        return Kind::Image;
    }
    let ext = entry
        .path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if ext == "pdf" {
        Kind::Pdf
    } else if VIDEO_EXT.contains(&ext.as_str()) {
        Kind::Video
    } else if AUDIO_EXT.contains(&ext.as_str()) {
        Kind::Audio
    } else if IMAGE_EXT.contains(&ext.as_str()) {
        Kind::Image
    } else if mime.starts_with("text/") || TEXT_EXT.contains(&ext.as_str()) {
        Kind::Text
    } else {
        Kind::Other
    }
}

fn is_audio(info: &MediaInfo, path: &Path) -> bool {
    if info.mime.starts_with("audio/") {
        return true;
    }
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    AUDIO_EXT.contains(&ext.as_str())
}

fn cache_root() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(|| std::env::temp_dir().join("tally-cache"))
        .join("tally")
}

fn stamp_hash(stamp: Stamp) -> u64 {
    let modified = stamp
        .modified
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    stamp.size.hash(&mut hasher);
    modified.hash(&mut hasher);
    hasher.finish()
}

fn pdf_cache_path(path: &Path, stamp: Stamp, page: u32) -> PathBuf {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    path.to_string_lossy().hash(&mut hasher);
    stamp_hash(stamp).hash(&mut hasher);
    page.hash(&mut hasher);
    cache_root()
        .join("pdf")
        .join(format!("{:016x}.png", hasher.finish()))
}

fn render_pdf_page(path: &Path, stamp: Stamp, page: u32) -> Result<PathBuf, String> {
    let out = pdf_cache_path(path, stamp, page);
    if out.exists() {
        return Ok(out);
    }
    let Some(tool) = tally_core::xdg::which("pdftoppm") else {
        return Err("Install pdftoppm to preview PDF pages".into());
    };
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let prefix = out.with_extension("");
    let page = page.max(1).to_string();
    let status = Command::new(tool)
        .args([
            "-f",
            &page,
            "-l",
            &page,
            "-singlefile",
            "-scale-to",
            PDF_SCALE_TO,
            "-png",
        ])
        .arg(path)
        .arg(&prefix)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| e.to_string())?;
    let generated = prefix.with_extension("png");
    if status.success() && generated.exists() {
        if generated != out {
            std::fs::rename(&generated, &out).map_err(|e| e.to_string())?;
        }
        Ok(out)
    } else {
        Err(format!("Could not render page {page}"))
    }
}

fn artwork_cache_path(path: &Path, stamp: Stamp) -> PathBuf {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    path.to_string_lossy().hash(&mut hasher);
    stamp_hash(stamp).hash(&mut hasher);
    cache_root()
        .join("artwork")
        .join(format!("{:x}.png", hasher.finish()))
}

fn extract_artwork(path: &Path, stamp: Stamp) -> Option<PathBuf> {
    let out = artwork_cache_path(path, stamp);
    if out.exists() {
        return Some(out);
    }
    let tool = tally_core::xdg::which("ffmpeg")?;
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent).ok()?;
    }
    let status = Command::new(tool)
        .args(["-v", "quiet", "-i"])
        .arg(path)
        .args([
            "-an",
            "-frames:v",
            "1",
            "-vf",
            &format!("scale={ARTWORK_PX}:-2"),
            "-y",
        ])
        .arg(&out)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()?;
    (status.success() && out.exists()).then_some(out)
}
