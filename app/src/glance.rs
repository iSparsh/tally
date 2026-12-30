use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;
use std::time::{Duration, Instant};

use crate::lucide;
use parking_lot::Mutex;
use rune::{
    Cx, El, GrowthSpec, Key, KeyEvent, Player, PlayerState, SurfaceFit, Tx,
    VirtualDocumentCopyRange, col, el, row, text,
};
use rune_kit::{
    Button, ButtonVariant, IconButton, IconButtonVariant, Kit, Preview, PreviewFrame, Slider,
    Spinner,
};

use tally_core::Entry;
use tally_core::entry::Measured;
use tally_core::location::{ArchiveLocation, Location};
use tally_core::needs::Need;
use tally_core::thumbnails::{MediaInfo, is_audio};

use crate::actions;
use crate::services::newest::Lane;
use crate::state::{Glance, GlanceContent, Playhead, Ui};

const PREVIEW_MIN_PX: f32 = 960.0;
const PREVIEW_MAX_PX: f32 = 3200.0;
const SHOWN_LIMITS: rune::ImageLimits = rune::ImageLimits::new().with_gpu_only(true);
const FALLBACK_LONG_SIDE: f32 = 1600.0;
const DEFAULT_PIXEL_RATIO: f32 = 2.0;
const PAGE_DETAIL_PX: u32 = 4800;
const BAR_NAME_MAX_W: f32 = 480.0;
const PILL_PAD: f32 = 2.0;
const PILL_RADIUS: f32 = 8.0;
const COUNTER_PAD_X: f32 = 6.0;
const GAP_NOTES: f32 = 8.0;
const TITLE_PAD_X: f32 = 12.0;
const TITLE_PAD_Y: f32 = 6.0;
const TITLE_TOP: f32 = 16.0;
const BAR_LIFT: f32 = 24.0;
const SCRIM_ALPHA: f32 = 0.82;
const TEXT_MAX_BYTES: usize = 512 * 1024;
const TEXT_BLOCK_BYTES: usize = 2 * 1024;
const TEXT_BLOCK_LIMIT: usize = 2 * TEXT_BLOCK_BYTES;
const TEXT_LINE_MIN_H: f32 = 16.0;
const TEXT_LINE_MAX_CHARS: usize = 120;
const TEXT_MIME_HINTS: &[&str] = &["json", "toml", "xml", "shellscript"];
const PDF_RENDER_TIMEOUT: Duration = Duration::from_secs(30);
const PAGE_HEADER_BYTES: usize = 64;
const PDF_PAGE_KEY_TAG: [u8; 8] = *b"tlypdfpg";
const FRAME_KEY: &str = "image-preview";
const UNSUPPORTED: &str = "This file type isn’t supported";
const PDF_ERROR: &str = "Could not render this page";
const PICTURE_ERROR: &str = "This picture can’t be shown";
const EMPTY_ERROR: &str = "This file is empty";
const BLANK_ERROR: &str = "This file has only blank lines";
const BINARY_ERROR: &str = "This file looks binary and can't be shown as text";
const PLUGIN_ERROR: &str = "This format isn’t supported.";
const DEVICE_ERROR: &str = "Tally can’t reach your sound output.";
const UNREADABLE_ERROR: &str = "Tally can’t read this file.";
const DAMAGED_AUDIO: &str = "This file is damaged or isn’t a real audio file.";
const DAMAGED_VIDEO: &str = "This file is damaged or isn’t a real video file.";
const SKIP_SECONDS: f64 = 5.0;
const SKIP_HELP: &str = "Shift+← and Shift+→ skip 5 seconds";
const CUT_NOTE: &str = "Only the start of this file is shown.";
const PAGES_KEPT: usize = 8;
const PAGES_MAX_BYTES: usize = 96 << 20;
const AHEAD_MAX_BYTES: usize = 96 << 20;
const NEXT_PREPARED: isize = 3;
const HEAVY_PREPARED: isize = 1;
const PREPARED_AT_ONCE: usize = 4;
const SPINNER_AFTER: Duration = Duration::from_millis(150);
const FACTS_KEPT: usize = 256;
const TEXT_MIN_H: f32 = 160.0;
const PLAYHEAD_EVERY: Duration = Duration::from_millis(250);
const VIDEO_MAX_W: f32 = 960.0;
const VIDEO_SHAPE: (u32, u32) = (16, 9);
const PLAYER_MIN_W: f32 = 380.0;
const PLAYER_PAD_X: f32 = 8.0;
const GAP_CONTROLS: f32 = 8.0;
const VIDEO_MIN_H: f32 = 180.0;
const VIDEO_MAX_SHARE: f32 = 0.62;
const AUDIO_ART_PX: f32 = 180.0;
const PANEL_MAX_W: f32 = 440.0;
const CARD_MARGIN: f32 = 16.0;

const IMAGE_EXT: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "tif", "tiff", "avif", "jxl", "heic",
    "heif", "exr", "qoi", "tga", "hdr", "svg", "svgz",
];
const VIDEO_EXT: &[&str] = &[
    "mp4", "mov", "m4v", "mkv", "webm", "avi", "mpg", "mpeg", "wmv", "flv", "3gp",
];
const TEXT_EXT: &[&str] = &[
    "txt", "md", "markdown", "json", "toml", "yaml", "yml", "xml", "html", "htm", "css", "js",
    "ts", "tsx", "jsx", "rs", "c", "h", "cpp", "hpp", "py", "sh", "bash", "zsh", "fish", "ini",
    "conf", "cfg", "log", "csv", "tsv", "sql", "nix", "go", "java", "kt", "swift", "rb", "php",
    "lua", "vim", "diff", "patch",
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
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
    poster: Option<PathBuf>,
}

impl Facts {
    fn new(stamp: Stamp) -> Facts {
        Facts {
            stamp,
            kind: None,
            info: None,
            info_pending: false,
            pdf_page: 1,
            poster: None,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Page {
    path: PathBuf,
    stamp: Stamp,
    number: u32,
    px: u32,
}

impl Page {
    fn covers(&self, other: &Page) -> bool {
        self.px >= other.px && self.same_place(other)
    }

    fn same_place(&self, other: &Page) -> bool {
        self.number == other.number && self.stamp == other.stamp && self.path == other.path
    }
}

#[derive(Default)]
pub struct Paper {
    shown: Option<(Page, rune::Image)>,
    asked: Option<Page>,
    error: Option<String>,
}

#[cfg(test)]
impl Paper {
    pub fn shown_page(&self) -> Option<u32> {
        self.shown.as_ref().map(|(page, _)| page.number)
    }
}

struct CachedPage {
    page: Page,
    image: rune::Image,
    bytes: usize,
}

static PAGES: Mutex<VecDeque<CachedPage>> = Mutex::new(VecDeque::new());
static PIXEL_RATIO: AtomicU32 = AtomicU32::new(DEFAULT_PIXEL_RATIO.to_bits());
static FACTS: OnceLock<Mutex<Remembered>> = OnceLock::new();

#[derive(Default)]
struct Remembered {
    facts: HashMap<PathBuf, Facts>,
    oldest: VecDeque<PathBuf>,
}

thread_local! {
    static HANDLES: RefCell<HashMap<PathBuf, rune::Image>> = RefCell::new(HashMap::new());
}

fn keep_image(services: &crate::services::Services, path: &Path, points: f32) -> rune::Image {
    HANDLES.with(|handles| {
        let mut handles = handles.borrow_mut();
        if let Some(image) = handles.get(path) {
            return image.clone();
        }
        let image = services
            .images()
            .file_scaled_with_limits(path, points, 2.0, SHOWN_LIMITS);
        if handles.len() > 8 {
            handles.clear();
        }
        handles.insert(path.to_path_buf(), image.clone());
        image
    })
}

fn facts_map() -> &'static Mutex<Remembered> {
    FACTS.get_or_init(Mutex::default)
}

fn keep_facts(kept: &mut Remembered, path: PathBuf, facts: Facts) {
    if kept.facts.insert(path.clone(), facts).is_none() {
        kept.oldest.push_back(path);
    }
    if kept.oldest.len() > FACTS_KEPT
        && let Some(oldest) = kept.oldest.pop_front()
    {
        kept.facts.remove(&oldest);
    }
}

fn stamp_of(entry: &Entry) -> Stamp {
    Stamp {
        size: entry.size,
        modified: entry.modified,
    }
}

fn facts_snapshot(entry: &Entry) -> Facts {
    facts_at(&entry.path(), stamp_of(entry))
}

fn facts_at(path: &Path, stamp: Stamp) -> Facts {
    let mut map = facts_map().lock();
    if let Some(facts) = map.facts.get(path)
        && facts.stamp == stamp
    {
        return facts.clone();
    }
    let facts = Facts::new(stamp);
    keep_facts(&mut map, path.to_path_buf(), facts.clone());
    facts
}

fn update_facts(path: &Path, stamp: Stamp, f: impl FnOnce(&mut Facts)) {
    let mut map = facts_map().lock();
    if let Some(facts) = map.facts.get_mut(path)
        && facts.stamp == stamp
    {
        f(facts);
        return;
    }
    let mut facts = Facts::new(stamp);
    f(&mut facts);
    keep_facts(&mut map, path.to_path_buf(), facts);
}

fn archive_member(
    pane: &crate::state::Pane,
    entry: &Entry,
) -> Option<(ArchiveLocation, String, Option<String>)> {
    let Location::Archive(archive) = &pane.location else {
        return None;
    };
    if entry.is_dir_like() {
        return None;
    }
    let path = entry.path();
    let folder = path.strip_prefix(&archive.source).ok()?.parent()?;
    let location = ArchiveLocation {
        source: archive.source.clone(),
        inner: folder
            .iter()
            .map(|part| part.to_string_lossy().into_owned())
            .collect(),
    };
    Some((
        location,
        entry.name.to_string(),
        pane.archive_password.clone(),
    ))
}

#[derive(Default)]
pub struct Ahead {
    ready: HashMap<PathBuf, (Stamp, Prepared)>,
    loading: HashMap<PathBuf, tally_core::plugins::CancelHandle>,
    backward: bool,
}

impl Drop for Ahead {
    fn drop(&mut self) {
        for cancel in self.loading.values() {
            cancel.cancel();
        }
        PAGES.lock().clear();
        HANDLES.with(|handles| handles.borrow_mut().clear());
    }
}

#[cfg(test)]
impl Ahead {
    pub fn holds(&self, path: &Path) -> bool {
        self.ready.contains_key(path)
    }
}

#[derive(Clone)]
pub struct Document {
    id: u64,
    text: Arc<str>,
    blocks: Arc<[Block]>,
}

#[derive(Clone, Copy)]
struct Block {
    start: usize,
    least_height: f32,
}

impl Document {
    fn new(text: Arc<str>) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut blocks = Vec::new();
        let mut start = 0;
        while start < text.len() {
            let end = start + block_len(&text[start..]);
            let lines: usize = text[start..end]
                .lines()
                .map(|line| line.chars().count().div_ceil(TEXT_LINE_MAX_CHARS).max(1))
                .sum();
            blocks.push(Block {
                start,
                least_height: lines as f32 * TEXT_LINE_MIN_H,
            });
            start = end;
        }
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            text,
            blocks: blocks.into(),
        }
    }

    fn shown_block(&self, index: usize) -> &str {
        let end = self
            .blocks
            .get(index + 1)
            .map_or(self.text.len(), |next| next.start);
        let block = &self.text[self.blocks[index].start..end];
        block
            .strip_suffix("\r\n")
            .or_else(|| block.strip_suffix('\n'))
            .unwrap_or(block)
    }

    fn selected(&self, range: &VirtualDocumentCopyRange) -> Option<String> {
        let (first, last) = (range.start(), range.end());
        let from = self.blocks.get(first.row_index())?.start + first.byte_offset();
        let last_block = last.row_index();
        let to = if last_block + 1 == self.blocks.len()
            && last.byte_offset() == self.shown_block(last_block).len()
        {
            self.text.len()
        } else {
            self.blocks.get(last_block)?.start + last.byte_offset()
        };
        self.text.get(from..to).map(str::to_owned)
    }
}

impl std::ops::Deref for Document {
    type Target = str;

    fn deref(&self) -> &str {
        &self.text
    }
}

fn block_len(rest: &str) -> usize {
    if rest.len() <= TEXT_BLOCK_BYTES {
        return rest.len();
    }
    let bytes = rest.as_bytes();
    let limit = TEXT_BLOCK_LIMIT.min(bytes.len());
    let newline = |byte: &u8| *byte == b'\n';
    let end = if let Some(at) = bytes[TEXT_BLOCK_BYTES - 1..limit].iter().position(newline) {
        TEXT_BLOCK_BYTES + at
    } else if let Some(at) = bytes[..TEXT_BLOCK_BYTES].iter().rposition(newline) {
        at + 1
    } else if let Some(at) = bytes[..TEXT_BLOCK_BYTES]
        .iter()
        .rposition(|byte| matches!(byte, b' ' | b'\t' | b','))
    {
        at + 1
    } else {
        rest.floor_char_boundary(TEXT_BLOCK_BYTES)
    };
    if matches!(&rest[end..], "\n" | "\r\n") {
        rest.len()
    } else {
        end
    }
}

#[derive(Clone)]
enum Prepared {
    Ready(Box<Loaded>),
    Refused(String),
    Skipped,
}

#[derive(Clone)]
struct Loaded {
    entry: Entry,
    kind: Kind,
    playable: bool,
    body: Option<Body>,
}

#[derive(Clone)]
enum Body {
    Picture(rune::Image),
    Text { content: Document, cut: bool },
    Table(crate::table::Table),
    Video,
    Failed(String),
}

impl Body {
    fn approx_bytes(&self) -> usize {
        match self {
            Self::Picture(image) => image.size().map_or(0, |[w, h]| {
                (w as usize).saturating_mul(h as usize).saturating_mul(4)
            }),
            Self::Text { content, .. } => content.text.len(),
            Self::Table(table) => {
                table.header.len() + table.rows.iter().map(|row| row.len()).sum::<usize>()
            }
            Self::Video | Self::Failed(_) => 0,
        }
    }
}

impl Prepared {
    fn approx_bytes(&self) -> usize {
        match self {
            Self::Ready(loaded) => loaded.body.as_ref().map_or(0, Body::approx_bytes),
            Self::Refused(_) | Self::Skipped => 0,
        }
    }
}

fn is_heavy_preview(entry: &Entry) -> bool {
    matches!(kind_of(entry, None), Kind::Image | Kind::Pdf)
}

fn trim_ahead(
    ready: &mut HashMap<PathBuf, (Stamp, Prepared)>,
    shown: &Path,
    order: &[(Entry, bool)],
) {
    let mut total: usize = ready.values().map(|(_, found)| found.approx_bytes()).sum();
    if total <= AHEAD_MAX_BYTES {
        return;
    }
    for (entry, early) in order.iter().rev() {
        if !early {
            continue;
        }
        let path = entry.path();
        if path == shown {
            continue;
        }
        if let Some((_, removed)) = ready.remove(&path) {
            total = total.saturating_sub(removed.approx_bytes());
            if total <= AHEAD_MAX_BYTES {
                break;
            }
        }
    }
}

impl From<Body> for GlanceContent {
    fn from(body: Body) -> Self {
        match body {
            Body::Picture(image) => Self::Image { image },
            Body::Table(table) => Self::Table(table),
            Body::Text { content, cut } => Self::Text { content, cut },
            Body::Video => Self::Video,
            Body::Failed(error) => Self::Error(error),
        }
    }
}

type Member = (ArchiveLocation, String, Option<String>);

struct Request {
    entry: Entry,
    member: Option<Member>,
    px: u32,
    ahead: bool,
    cancel: tally_core::plugins::CancelHandle,
}

fn wanted(ui: &Ui) -> Vec<(Entry, bool)> {
    let Some(glance) = &ui.glance else {
        return Vec::new();
    };
    let mut wanted = Vec::new();
    if !glance.settled {
        wanted.push((glance.entry.clone(), false));
    }
    let pane = ui.pane();
    if pane.location.is_archive() || pane.location.is_remote() {
        return wanted;
    }
    let onward = if glance.ahead.backward { -1 } else { 1 };
    let steps = [onward, 2 * onward, -onward]
        .into_iter()
        .chain((3..=NEXT_PREPARED).map(|far| far * onward));
    for step in steps {
        let Some(index) = glance.index.checked_add_signed(step) else {
            continue;
        };
        if let Some(entry) = pane.nth_visible(index).map(|at| pane.entries[at].clone())
            && !entry.is_dir_like()
            && (step.abs() <= HEAVY_PREPARED || !is_heavy_preview(&entry))
        {
            wanted.push((entry, true));
        }
    }
    wanted
}

pub fn request_preview(ui: &mut Ui) {
    settle(ui);
    let wanted = wanted(ui);
    let px = preview_px(ui.window_size).round() as u32;
    let mut started = Vec::new();
    let Some(glance) = &mut ui.glance else { return };
    let shown = glance.listed_path();
    let ahead = &mut glance.ahead;
    ahead
        .ready
        .retain(|path, _| *path == shown || wanted.iter().any(|(entry, _)| entry.path() == *path));
    trim_ahead(&mut ahead.ready, &shown, &wanted);
    for (path, cancel) in &ahead.loading {
        if *path != shown && !wanted.iter().any(|(entry, _)| entry.path() == *path) {
            cancel.cancel();
        }
    }
    for (entry, early) in wanted {
        let path = entry.path();
        if ahead.loading.len() >= PREPARED_AT_ONCE {
            break;
        }
        let known = ahead.ready.get(&path).is_some_and(|(stamp, found)| {
            *stamp == stamp_of(&entry) && (early || !matches!(found, Prepared::Skipped))
        });
        if known || ahead.loading.contains_key(&path) {
            continue;
        }
        let cancel = tally_core::plugins::CancelHandle::new();
        ahead.loading.insert(path, cancel.clone());
        started.push((entry, early, cancel));
    }
    for (entry, ahead, cancel) in started {
        let member = archive_member(ui.pane(), &entry);
        prepare(
            ui,
            Request {
                entry,
                member,
                px,
                ahead,
                cancel,
            },
        );
    }
}

fn prepare(ui: &Ui, request: Request) {
    let path = request.entry.path();
    let stamp = stamp_of(&request.entry);
    let services = ui.services.clone();
    ui.services.offload(
        ui.id,
        move || {
            crate::services::guarded(move || load(&services, request))
                .unwrap_or_else(Prepared::Refused)
        },
        move |ui, _, found| {
            let Some(glance) = &mut ui.glance else { return };
            if glance.ahead.loading.remove(&path).is_none() {
                return;
            }
            glance.ahead.ready.insert(path, (stamp, found));
            request_preview(ui);
        },
    );
}

fn load(services: &Arc<crate::services::Services>, request: Request) -> Prepared {
    let Request {
        mut entry,
        member,
        px,
        ahead,
        cancel,
    } = request;
    if cancel.is_cancelled() || (ahead && !tally_core::mounts::is_local(&entry.path())) {
        return Prepared::Skipped;
    }
    if let Some((location, name, password)) = member {
        match tally_core::archive::extract_member_to_temp(&location, &name, password.as_deref()) {
            Ok(copy) => entry = Entry::from_path(&copy, true),
            Err(error) => {
                return Prepared::Refused(crate::diagnostics::plain_cause(&error.to_string()));
            }
        }
    }
    entry.read_details();
    let path = entry.path();
    let stamp = stamp_of(&entry);
    if let Some(problem) = open_problem(&path) {
        update_facts(&path, stamp, |facts| facts.kind = Some(Kind::Other));
        return Prepared::Refused(problem);
    }
    let detected_mime = tally_core::xdg::detect_mime(&path);
    let kind = kind_of(&entry, Some(&detected_mime));
    let playable = path.is_file();
    let body = match kind {
        Kind::Image => Some(match services.read_picture(&path, px) {
            Ok(image) => Body::Picture(image),
            Err(error) => Body::Failed(error),
        }),
        Kind::Text => Some(match services.read_text(&path, TEXT_MAX_BYTES) {
            Ok(found) if found.text.is_empty() => Body::Failed(EMPTY_ERROR.into()),
            Ok(found) if found.text.trim().is_empty() => Body::Failed(BLANK_ERROR.into()),
            Ok(found) if text_is_binary(&found.text) => Body::Failed(BINARY_ERROR.into()),
            Ok(found) => match crate::table::read(&entry.name, &found.text, found.cut) {
                Some(table) => Body::Table(table),
                None => Body::Text {
                    content: Document::new(found.text.into()),
                    cut: found.cut,
                },
            },
            Err(error) => Body::Failed(error),
        }),
        Kind::Video if playable => Some(Body::Video),
        Kind::Video | Kind::Audio if !playable => Some(Body::Failed(UNREADABLE_ERROR.into())),
        Kind::Other => {
            if playable
                && let Some(preview) = crate::plugins::preview_for_glance(
                    services,
                    &path,
                    Some(&detected_mime),
                    px,
                    &cancel,
                )
            {
                if cancel.is_cancelled() && preview.is_err() {
                    return Prepared::Skipped;
                }
                Some(match preview {
                    Ok(tally_core::plugins::PreviewContent::Text(text)) => Body::Text {
                        content: Document::new(text.into()),
                        cut: false,
                    },
                    Ok(tally_core::plugins::PreviewContent::Png {
                        path: png_path,
                        dir,
                    }) => {
                        let out = match services.read_picture(&png_path, px) {
                            Ok(image) => Body::Picture(image),
                            Err(error) => Body::Failed(error),
                        };
                        let _ = tally_core::safe_fs::remove_whole(&dir);
                        out
                    }
                    Err(error) => Body::Failed(error),
                })
            } else {
                Some(Body::Failed(UNSUPPORTED.into()))
            }
        }
        Kind::Folder | Kind::Pdf | Kind::Video | Kind::Audio => None,
    };
    update_facts(&path, stamp, |facts| facts.kind = Some(kind));
    if ahead {
        prepare_facts(services, &path, stamp, kind, px, &cancel);
    }
    Prepared::Ready(Box::new(Loaded {
        entry,
        kind,
        playable,
        body,
    }))
}

fn open_problem(path: &Path) -> Option<String> {
    if !path.is_absolute() {
        return None;
    }
    let error = match std::fs::metadata(path) {
        Ok(found) if found.is_file() => std::fs::File::open(path).err()?,
        Ok(_) => return None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && path.is_symlink() => {
            return Some(crate::diagnostics::BROKEN_LINK.into());
        }
        Err(error) => error,
    };
    Some(crate::diagnostics::plain_cause(&error.to_string()))
}

fn prepare_facts(
    services: &Arc<crate::services::Services>,
    path: &Path,
    stamp: Stamp,
    kind: Kind,
    px: u32,
    cancel: &tally_core::plugins::CancelHandle,
) {
    if cancel.is_cancelled() {
        return;
    }
    let facts = facts_at(path, stamp);
    if kind == Kind::Pdf {
        let _ = read_page(
            services,
            &Page {
                path: path.to_path_buf(),
                stamp,
                number: facts.pdf_page,
                px,
            },
        );
    }
    if cancel.is_cancelled() {
        return;
    }
    if matches!(kind, Kind::Video | Kind::Audio) && facts.poster.is_none() {
        let poster = services.read_still(path, &services.config().thumbnails);
        update_facts(path, stamp, |facts| facts.poster = poster);
    }
    if cancel.is_cancelled() {
        return;
    }
    let probed = matches!(kind, Kind::Image | Kind::Pdf | Kind::Video | Kind::Audio);
    if probed && facts.info.is_none() {
        let info = tally_core::thumbnails::media_info(path);
        update_facts(path, stamp, |facts| facts.info = Some(info));
    }
}

fn settle(ui: &mut Ui) {
    let Some(glance) = &mut ui.glance else { return };
    if glance.settled {
        return;
    }
    let listed = glance.listed_path();
    let found = match glance.ahead.ready.get(&listed) {
        Some((stamp, found)) if *stamp == stamp_of(&glance.entry) => found.clone(),
        _ => return,
    };
    match found {
        Prepared::Skipped => {}
        Prepared::Refused(error) => {
            glance.settled = true;
            glance.content = GlanceContent::Error(error);
        }
        Prepared::Ready(loaded) => {
            glance.settled = true;
            glance.member = (loaded.entry.path() != listed).then_some(listed);
            glance.entry = loaded.entry.clone();
            if let Some(body) = loaded.body {
                glance.content = body.into();
            }
            show_preview(ui, loaded.entry, loaded.kind, loaded.playable);
        }
    }
}

fn show_preview(ui: &mut Ui, entry: Entry, kind: Kind, playable: bool) {
    let config = ui.services.config();
    let path = entry.path();
    match kind {
        Kind::Folder => {
            ui.services.request_folder_size(
                ui.id,
                ui.pane().id,
                path,
                config.views.folder_size_limit,
            );
        }
        Kind::Pdf => {
            ensure_media(ui, &entry);
            ensure_page(ui);
        }
        Kind::Video if playable => {
            ensure_player(ui, &entry, false);
            ensure_media(ui, &entry);
            ensure_still(ui, &entry);
        }
        Kind::Audio if playable => {
            ensure_player(ui, &entry, true);
            ensure_media(ui, &entry);
            ensure_still(ui, &entry);
        }
        Kind::Image => ensure_media(ui, &entry),
        Kind::Video | Kind::Audio | Kind::Text | Kind::Other => {}
    }
}

fn ensure_still(ui: &Ui, entry: &Entry) {
    if facts_snapshot(entry).poster.is_none() {
        ui.services.request_thumbnail(
            ui.id,
            None,
            entry.path(),
            true,
            &ui.services.config().thumbnails,
            (entry.size, entry.modified),
        );
    }
}

pub fn on_thumbnail(
    ui: &mut Ui,
    path: &std::path::Path,
    result: &Result<Option<std::path::PathBuf>, String>,
) {
    let Some(glance) = &mut ui.glance else { return };
    if glance.entry.path() != path {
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
                    let image = ui.services.images().file_scaled_with_limits(
                        cached,
                        preview_px(ui.window_size),
                        1.0,
                        SHOWN_LIMITS,
                    );
                    glance.content = GlanceContent::Image { image };
                }
            } else {
                let cached = cached.clone();
                update_facts(path, stamp, |facts| facts.poster = Some(cached));
            }
        }
        Ok(None) | Err(_) => {
            if matches!(kind, Kind::Other) && matches!(glance.content, GlanceContent::Loading) {
                glance.content = GlanceContent::Error(UNSUPPORTED.into());
            }
        }
    }
}

fn pixel_ratio() -> f32 {
    f32::from_bits(PIXEL_RATIO.load(Ordering::Relaxed))
}

fn preview_px(window: [f32; 2]) -> f32 {
    (window[0].max(window[1]) * pixel_ratio()).clamp(PREVIEW_MIN_PX, PREVIEW_MAX_PX)
}

pub fn picture_problem(path: &Path, error: &str) -> String {
    if error.contains(crate::diagnostics::OS_ERROR) {
        crate::diagnostics::plain_cause(error)
    } else if std::fs::metadata(path).is_ok_and(|meta| meta.len() == 0) {
        EMPTY_ERROR.into()
    } else if known_picture(path) {
        PICTURE_ERROR.into()
    } else {
        UNSUPPORTED.into()
    }
}

fn known_picture(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| IMAGE_EXT.contains(&ext.to_ascii_lowercase().as_str()))
}

pub(crate) fn picture_need(entry: &Entry) -> Option<Need> {
    let name = entry.name.to_ascii_lowercase();
    match name.rsplit_once('.')?.1 {
        "avif" => Some(Need::Avif),
        "heic" | "heif" => Some(Need::Heif),
        _ => None,
    }
}

fn failure_card(s: &Ui, k: &Kit, message: &str, need: Option<Need>) -> El {
    let Some(need) = need.filter(|need| s.missing.lacks(*need)) else {
        return error_card(k, message.to_owned());
    };
    let card = error_card(k, format!("Install {} to open this file", need.label()));
    match s.missing.command(need) {
        Some(command) => card.child(crate::bundled::command_line(k, command)),
        None => card,
    }
}

fn natural_size(info: Option<&MediaInfo>, shown: &rune::Image) -> [f32; 2] {
    let header = info.and_then(|info| match (info.width, info.height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Some([w as f32, h as f32]),
        _ => None,
    });
    let decoded = shown.size().map(|[w, h]| [w as f32, h as f32]);
    match (header, decoded) {
        (Some([w, h]), Some([dw, dh])) if (w > h) != (dw > dh) => [h, w],
        (Some(size), _) => size,
        (None, Some([w, h])) => {
            let grow = FALLBACK_LONG_SIDE / w.max(h).max(1.0);
            [w * grow, h * grow]
        }
        (None, None) => [FALLBACK_LONG_SIDE, FALLBACK_LONG_SIDE * 0.625],
    }
}

fn ensure_player(ui: &mut Ui, entry: &Entry, audio: bool) {
    let Some(glance) = &mut ui.glance else { return };
    if glance.entry.path() != entry.path() || glance.player.is_some() {
        return;
    }
    let player = if audio {
        Player::audio(entry.path())
    } else {
        Player::file(entry.path())
    };
    let (services, window) = (ui.services.clone(), ui.id);
    player.set_waker(Arc::new(move || services.wake_window(window)));
    let path = entry.path();
    ui.services.newest_offload(
        ui.id,
        Lane::Player,
        move || {
            if audio {
                let _ = player.state();
            } else {
                player.preload();
            }
            player.set_looping(false);
            player.set_muted(false);
            player
        },
        move |ui, _, player| {
            if let Some(glance) = &mut ui.glance
                && glance.entry.path() == path
                && glance.player.is_none()
            {
                glance.player = Some(player);
            }
        },
    );
}

struct Settle<F: Fn(&mut Facts)> {
    path: PathBuf,
    stamp: Stamp,
    clear: F,
}

impl<F: Fn(&mut Facts)> Drop for Settle<F> {
    fn drop(&mut self) {
        update_facts(&self.path, self.stamp, &self.clear);
    }
}

fn ensure_media(ui: &mut Ui, entry: &Entry) {
    let stamp = stamp_of(entry);
    let facts = facts_snapshot(entry);
    if facts.info.is_some() || facts.info_pending {
        return;
    }
    update_facts(&entry.path(), stamp, |facts| facts.info_pending = true);
    let services = ui.services.clone();
    let path = entry.path();
    let settled = Settle {
        path: path.clone(),
        stamp,
        clear: |facts: &mut Facts| facts.info_pending = false,
    };
    ui.services.newest(ui.id, Lane::Media, move || {
        let _settled = settled;
        let probed = crate::services::guarded(|| {
            let info = tally_core::thumbnails::media_info(&path);
            update_facts(&path, stamp, |facts| {
                facts.info = Some(info);
                facts.info_pending = false;
            });
            services.wake();
        });
        if probed.is_err() {
            update_facts(&path, stamp, |facts| {
                facts.info = Some(MediaInfo::default());
                facts.info_pending = false;
            });
            services.wake();
        }
    });
}

fn page_bytes(width: u32, height: u32) -> usize {
    (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4)
}

fn store_page(pages: &mut VecDeque<CachedPage>, page: Page, image: rune::Image, bytes: usize) {
    if page.px >= PAGE_DETAIL_PX {
        return;
    }
    if let Some(at) = pages.iter().position(|entry| entry.page == page) {
        pages.remove(at);
    }
    pages.push_back(CachedPage { page, image, bytes });
    while pages.len() > PAGES_KEPT
        || (pages.len() > 1
            && pages.iter().map(|entry| entry.bytes).sum::<usize>() > PAGES_MAX_BYTES)
    {
        pages.pop_front();
    }
}

fn kept_page(wanted: &Page) -> Option<rune::Image> {
    let mut pages = PAGES.lock();
    let at = pages.iter().position(|entry| entry.page == *wanted)?;
    let found = pages.remove(at)?;
    let image = found.image.clone();
    pages.push_back(found);
    Some(image)
}

fn read_page(services: &crate::services::Services, page: &Page) -> Result<rune::Image, String> {
    if let Some(image) = kept_page(page) {
        return Ok(image);
    }
    let (image, bytes) = crate::services::guarded(|| {
        let (width, height, rgba) = render_page(page)?;
        let bytes = page_bytes(width, height);
        let image = services.images().rgba_keyed(
            crate::decoder::unique_image_key(PDF_PAGE_KEY_TAG),
            width,
            height,
            rgba,
        );
        match image.wait() {
            Ok(_) => Ok((image, bytes)),
            Err(_) => Err(PDF_ERROR.to_owned()),
        }
    })
    .unwrap_or_else(|_| Err(PDF_ERROR.into()))?;
    image.warm();
    let mut pages = PAGES.lock();
    store_page(&mut pages, page.clone(), image.clone(), bytes);
    Ok(image)
}

fn page_px(glance: &Glance, base: u32) -> u32 {
    let across = FALLBACK_LONG_SIDE * glance.zoom.level() as f32 / 100.0 * pixel_ratio();
    if across > base as f32 {
        base.max(PAGE_DETAIL_PX)
    } else {
        base
    }
}

fn ensure_page(ui: &mut Ui) {
    let base = preview_px(ui.window_size).round() as u32;
    let Some(glance) = &mut ui.glance else { return };
    let plain = Page {
        path: glance.entry.path(),
        stamp: stamp_of(&glance.entry),
        number: facts_snapshot(&glance.entry).pdf_page,
        px: base,
    };
    let page = Page {
        px: page_px(glance, base),
        ..plain.clone()
    };
    let paper = &mut glance.paper;
    if paper
        .asked
        .as_ref()
        .is_some_and(|asked| asked.covers(&page))
    {
        return;
    }
    let turned = !paper
        .shown
        .as_ref()
        .is_some_and(|(shown, _)| shown.same_place(&page));
    if turned {
        paper.error = None;
        if let Some(image) = kept_page(&plain) {
            paper.shown = Some((plain, image));
        }
    }
    paper.asked = Some(page.clone());
    if let Some(image) = kept_page(&page) {
        show_page(ui, page, Ok(image), base);
        return;
    }
    let services = ui.services.clone();
    let wanted = page.clone();
    ui.services.newest_offload(
        ui.id,
        Lane::Page,
        move || read_page(&services, &wanted),
        move |ui, _, read| show_page(ui, page, read, base),
    );
}

fn show_page(ui: &mut Ui, page: Page, read: Result<rune::Image, String>, base: u32) {
    let Some(glance) = &mut ui.glance else { return };
    let paper = &mut glance.paper;
    if paper.asked.as_ref() != Some(&page) {
        return;
    }
    match read {
        Ok(image) => paper.shown = Some((page.clone(), image)),
        Err(error) => {
            if !paper
                .shown
                .as_ref()
                .is_some_and(|(shown, _)| shown.same_place(&page))
            {
                paper.error = Some(error);
            }
            return;
        }
    }
    let last = facts_snapshot(&glance.entry)
        .info
        .and_then(|info| info.pages)
        .unwrap_or(u32::MAX);
    let around: Vec<Page> = [page.number + 1, page.number - 1]
        .into_iter()
        .filter(|number| (1..=last).contains(number))
        .map(|number| Page {
            number,
            px: base,
            ..page.clone()
        })
        .collect();
    let services = ui.services.clone();
    ui.services.newest(ui.id, Lane::Page, move || {
        for page in &around {
            let _ = read_page(&services, page);
        }
    });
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
    let next = (facts.pdf_page as i32 + delta).clamp(1, pages as i32) as u32;
    if next == facts.pdf_page {
        return false;
    }
    update_facts(&entry.path(), stamp, |facts| {
        facts.pdf_page = next;
    });
    ensure_page(ui);
    true
}

fn toggle_player(ui: &mut Ui) {
    let Some(player) = ui.glance.as_mut().and_then(|glance| glance.player.as_mut()) else {
        return;
    };
    if player.is_playing() {
        player.pause();
    } else {
        player.play();
    }
}

pub fn view(s: &Ui, cx: &mut Cx<Ui>) -> Option<El> {
    let glance = s.glance.as_ref()?;
    PIXEL_RATIO.store(cx.env().scale.to_bits(), Ordering::Relaxed);
    let k = crate::view::kit_for(s, cx);
    let window = window_size();
    let window = [window[0], (window[1] - BAR_LIFT).max(0.0)];
    let entry = &glance.entry;
    let facts = facts_snapshot(entry);
    let kind = facts.kind.unwrap_or_else(|| kind_of(entry, None));
    let pages = (kind == Kind::Pdf).then(|| page_count(&facts)).flatten();
    let chrome = k;
    let media = matches!(kind, Kind::Video | Kind::Audio);
    let framed = |body: El, on_key: fn(&mut Ui, &KeyEvent, &mut Tx) -> bool| {
        frame(chrome, body, s, glance, pages, media, on_key)
    };

    let root = match kind {
        Kind::Folder => framed(folder_card(s, k, entry), gallery_key),
        Kind::Pdf => match pdf_picture(s, glance, &facts) {
            Ok(shown) => {
                let size = natural_size(None, &shown);
                picture(s, chrome, glance, &shown, size, pages, window, pdf_key)
            }
            Err(Some(error)) => framed(failure_card(s, k, error, Some(Need::Poppler)), pdf_key),
            Err(None) => framed(
                spinner_card(k, glance.opened, "Loading page", 420.0, 360.0),
                pdf_key,
            ),
        },
        Kind::Video => framed(video_card(s, k, glance, &facts, window), player_key),
        Kind::Audio => framed(audio_card(s, k, glance, &facts), player_key),
        Kind::Image => image_view(s, k, chrome, glance, &facts, window),
        Kind::Text => match &glance.content {
            GlanceContent::Text { content, cut } => {
                framed(text_card(k, content, *cut, window), gallery_key)
            }
            GlanceContent::Error(message) => framed(error_card(k, message.clone()), gallery_key),
            GlanceContent::Table(table) => framed(table_card(k, table, window), gallery_key),
            _ => framed(
                spinner_card(k, glance.opened, "Loading file", 360.0, 200.0),
                gallery_key,
            ),
        },
        Kind::Other => {
            let body = match &glance.content {
                GlanceContent::Text { content, cut } => text_card(k, content, *cut, window),
                GlanceContent::Error(message) => error_card(k, message.clone()),
                GlanceContent::Loading => {
                    spinner_card(k, glance.opened, "Loading preview", 360.0, 220.0)
                }
                _ => {
                    if let Some(poster) = facts.poster.clone() {
                        let image = keep_image(s.services.as_ref(), &poster, 640.0);
                        el().key("glance-poster")
                            .w(card_width(520.0))
                            .h(320.0)
                            .radius(k.radius.md)
                            .clip_rounded(k.radius.md)
                            .pixels_fit(image.pixels(), SurfaceFit::Fit)
                    } else {
                        error_card(k, UNSUPPORTED.into())
                    }
                }
            };
            framed(body, gallery_key)
        }
    };
    Some(
        el().key("glance-area")
            .absolute(0.0, 0.0)
            .w_full()
            .h(window[1])
            .transition(rune::Transition::none())
            .instant_entrances()
            .child(root.child(title(chrome, entry, window[0]))),
    )
}

fn pane_thumb(s: &Ui, entry: &Entry) -> Option<rune::Image> {
    s.pane()
        .thumbnails
        .original(&entry.path(), |cached| {
            crate::browser::full_image(s, cached)
        })
        .filter(|image| image.is_ready())
}

fn image_view(
    s: &Ui,
    k: &Kit,
    chrome: &Kit,
    glance: &Glance,
    facts: &Facts,
    window: [f32; 2],
) -> El {
    let framed = |body: El| frame(chrome, body, s, glance, None, false, gallery_key);
    let image = match &glance.content {
        GlanceContent::Image { image, .. } => image,
        GlanceContent::Error(message) => {
            return framed(failure_card(s, k, message, picture_need(&glance.entry)));
        }
        _ => {
            return framed(spinner_card(
                k,
                glance.opened,
                "Loading image",
                360.0,
                220.0,
            ));
        }
    };
    if image.error().is_some() {
        return framed(error_card(k, PICTURE_ERROR.into()));
    }
    let shown = if image.is_ready() {
        image.clone()
    } else if let Some(thumb) = pane_thumb(s, &glance.entry) {
        thumb
    } else {
        return framed(spinner_card(
            k,
            glance.opened,
            "Loading image",
            360.0,
            220.0,
        ));
    };
    let size = natural_size(facts.info.as_ref(), &shown);
    picture(s, chrome, glance, &shown, size, None, window, gallery_key)
}

fn page_count(facts: &Facts) -> Option<(u32, u32)> {
    let pages = facts.info.as_ref()?.pages.filter(|pages| *pages > 1)?;
    Some((facts.pdf_page, pages))
}

fn pdf_picture<'a>(
    s: &Ui,
    glance: &'a Glance,
    facts: &Facts,
) -> Result<rune::Image, Option<&'a str>> {
    let paper = &glance.paper;
    if let Some(error) = &paper.error {
        return Err(Some(error));
    }
    let first = || {
        (facts.pdf_page == 1)
            .then(|| pane_thumb(s, &glance.entry))
            .flatten()
    };
    paper
        .shown
        .as_ref()
        .map(|(_, image)| image.clone())
        .or_else(first)
        .ok_or(None)
}

#[expect(clippy::too_many_arguments)]
fn picture(
    s: &Ui,
    chrome: &Kit,
    glance: &Glance,
    shown: &rune::Image,
    size: [f32; 2],
    pages: Option<(u32, u32)>,
    window: [f32; 2],
    on_key: fn(&mut Ui, &KeyEvent, &mut Tx) -> bool,
) -> El {
    let body = el()
        .key("glance-image")
        .pixels_fit(shown.pixels(), SurfaceFit::Fit);
    Preview::new(
        |s: &mut Ui| match s.glance.as_mut() {
            Some(glance) => &mut glance.zoom,
            None => &mut s.stray_zoom,
        },
        size,
        body,
    )
    .on_close(close)
    .on_key(on_key)
    .leading(nav_pill(chrome, s, glance, pages))
    .trailing(open_pill(chrome, s, false))
    .build(&glance.zoom, chrome, window, false)
}

fn frame(
    k: &Kit,
    body: El,
    s: &Ui,
    glance: &Glance,
    pages: Option<(u32, u32)>,
    media: bool,
    on_key: impl Fn(&mut Ui, &KeyEvent, &mut Tx) -> bool + 'static,
) -> El {
    PreviewFrame::new(body)
        .on_close(close)
        .on_key(on_key)
        .leading(nav_pill(k, s, glance, pages))
        .trailing(open_pill(k, s, media))
        .build(k)
}

pub fn scrim(k: &Kit) -> rune::Color {
    k.c.scrim.alpha(k.c.scrim.a.max(SCRIM_ALPHA))
}

fn pill(k: &Kit, key: &'static str) -> El {
    k.elevate(
        row()
            .key(key)
            .padding(PILL_PAD)
            .gap(PILL_PAD)
            .center_y()
            .radius(PILL_RADIUS)
            .fill(k.c.layer_01),
        &k.elevation.floating,
    )
}

fn title(k: &Kit, entry: &Entry, window: f32) -> El {
    let name_w = BAR_NAME_MAX_W.min(window - 2.0 * (TITLE_PAD_X + TITLE_TOP));
    row()
        .key("glance-title-row")
        .pin(Some(0.0), Some(TITLE_TOP), Some(0.0), None)
        .justify_center()
        .child(
            pill(k, "glance-title")
                .px(TITLE_PAD_X)
                .py(TITLE_PAD_Y)
                .no_window_drag()
                .child(
                    text(entry.name.clone())
                        .font(k.ty.text_small_medium)
                        .color(k.c.text_base)
                        .max_lines(1)
                        .max_w(name_w)
                        .truncate_middle(),
                ),
        )
}

fn open_pill(k: &Kit, s: &Ui, media: bool) -> El {
    let (label, help) = if s.pane().location.is_trash() {
        ("Restore", "Put it back where it was")
    } else {
        ("Open", "Open with the default app")
    };
    let button = Button::new(label).variant(ButtonVariant::Ghost).help(help);
    let button = if media {
        button
    } else {
        button.shortcut("Return")
    };
    pill(k, "glance-open").child(
        button
            .on_press(|s: &mut Ui, _tx: &mut Tx| open_glanced(s))
            .build(k)
            .press_scale(crate::view::PRESS_SCALE)
            .focusable(false),
    )
}

fn open_glanced(s: &mut Ui) {
    let Some(glance) = s.glance.take() else {
        return;
    };
    actions::open_entry(s, glance.listed_path(), Default::default());
}

fn nav_pill(k: &Kit, s: &Ui, glance: &Glance, pages: Option<(u32, u32)>) -> El {
    let total = s.pane().shown.order.len();
    if total < 2 && pages.is_none() {
        return row();
    }
    let (page, last) = pages.unwrap_or((1, 1));
    let place = match pages {
        Some(_) => format!("Page {page} of {last}"),
        None => format!("{} of {total}", glance.index + 1),
    };
    let button =
        |icon, help: &'static str, shortcut: &'static str, disabled: bool, delta: isize| {
            IconButton::new(icon)
                .variant(IconButtonVariant::Ghost)
                .help(help)
                .shortcut(shortcut)
                .disabled(disabled)
                .on_press(move |s: &mut Ui, tx: &mut Tx| {
                    if !(pages.is_some() && pdf_page_step(s, delta as i32)) {
                        step(s, delta, tx);
                    }
                })
                .build(k)
                .press_scale(crate::view::PRESS_SCALE)
                .focusable(false)
        };
    pill(k, "glance-nav")
        .child(button(
            &lucide::CHEVRON_LEFT,
            "Previous",
            "Left",
            glance.index == 0 && page <= 1,
            -1,
        ))
        .child(
            text(place)
                .font(k.ty.ui_compact.features("'tnum' 1"))
                .color(k.c.text_muted)
                .px(COUNTER_PAD_X),
        )
        .child(button(
            &lucide::CHEVRON_RIGHT,
            "Next",
            "Right",
            glance.index + 1 >= total && page >= last,
            1,
        ))
}

pub fn step(ui: &mut Ui, delta: isize, tx: &mut Tx) {
    tx.instant();
    step_to(ui, delta);
}

pub fn step_to(ui: &mut Ui, delta: isize) {
    let Some(glance) = &ui.glance else { return };
    let pane = ui.pane();
    let Some(last) = pane.shown.order.len().checked_sub(1) else {
        return;
    };
    let current = pane
        .visible_place(&glance.listed_path())
        .unwrap_or(glance.index.min(last));
    let next = current.saturating_add_signed(delta).min(last);
    if next == current {
        return;
    }
    let Some(entry) = pane.nth_visible(next).map(|i| pane.entries[i].clone()) else {
        return;
    };
    ui.pane_mut().select_only(entry.path());
    let mut ahead = ui
        .glance
        .take()
        .map(|glance| glance.ahead)
        .unwrap_or_default();
    ahead.backward = delta < 0;
    ui.glance = Some(Glance::new(entry, next, ahead));
    request_preview(ui);
}

fn close(s: &mut Ui, tx: &mut Tx) {
    actions::close_glance(s, tx);
    if s.glance.is_none() {
        crate::keys::back_from_glance(s, tx);
    }
}

fn on_a_button(tx: &Tx) -> bool {
    tx.focus_visible() && tx.focused().is_some_and(|key| key != FRAME_KEY)
}

fn gallery_key(s: &mut Ui, ev: &KeyEvent, tx: &mut Tx) -> bool {
    match &ev.key {
        Key::Enter if on_a_button(tx) => false,
        Key::Enter if !ev.mods.ctrl && !ev.mods.alt && !ev.mods.shift => {
            open_glanced(s);
            true
        }
        Key::Text(t) if t == " " && !ev.mods.ctrl && !ev.mods.cmd => {
            close(s, tx);
            true
        }
        Key::Left => {
            step(s, -1, tx);
            true
        }
        Key::Right => {
            step(s, 1, tx);
            true
        }
        _ => false,
    }
}

fn pdf_key(s: &mut Ui, ev: &KeyEvent, tx: &mut Tx) -> bool {
    match &ev.key {
        Key::Left => {
            if !pdf_page_step(s, -1) {
                step(s, -1, tx);
            }
            true
        }
        Key::Right => {
            if !pdf_page_step(s, 1) {
                step(s, 1, tx);
            }
            true
        }
        _ => gallery_key(s, ev, tx),
    }
}

pub fn skip(ui: &mut Ui, key: &Key) -> bool {
    let direction = match key {
        Key::Left => -1.0,
        Key::Right => 1.0,
        _ => return false,
    };
    let Some(player) = ui.glance.as_ref().and_then(|glance| glance.player.as_ref()) else {
        return false;
    };
    let end = player.duration().unwrap_or(f64::MAX);
    player.seek((player.time() + direction * SKIP_SECONDS).clamp(0.0, end));
    true
}

fn player_key(s: &mut Ui, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.mods.shift && skip(s, &ev.key) {
        return true;
    }
    match &ev.key {
        Key::Enter if !on_a_button(tx) => {
            toggle_player(s);
            true
        }
        _ => gallery_key(s, ev, tx),
    }
}

fn items_label(items: u64, partial: bool) -> String {
    if items == 0 && !partial {
        "Empty folder".into()
    } else {
        crate::browser::items_label(items, partial)
    }
}

fn folder_card(s: &Ui, k: &Kit, entry: &Entry) -> El {
    let Measured {
        size,
        items,
        partial,
    } = crate::preview::folder_facts(s.pane(), entry);
    let config = crate::services::Services::global().config();
    let sub = match items {
        Some(items) => items_label(items, partial),
        None => "Calculating size".into(),
    };
    let header = row()
        .gap(12.0)
        .items_center()
        .child(
            el().size(44.0, 44.0)
                .center()
                .child(rune::icon(&lucide::FOLDER, 30.0)),
        )
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(entry.name.clone())
                        .font(k.ty.ui_medium)
                        .color(k.c.text_base)
                        .w_full()
                        .truncate_middle(),
                )
                .child(text(sub).font(k.ty.text_small).color(k.c.text_muted)),
        );
    let mut card = col()
        .w(card_width(PANEL_MAX_W))
        .padding(20.0)
        .gap(14.0)
        .radius(k.radius.lg)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .child(header);
    let (place, folder) = crate::preview::location_fact(s.pane(), entry);
    for (label, value) in [
        (
            "Size",
            size.map(|size| crate::browser::size_label(size, partial))
                .unwrap_or_default(),
        ),
        (place, folder),
        (
            crate::browser::column_label(s.pane(), tally_core::entry::SortKey::Modified),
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

fn player_kit(k: &Kit) -> Kit {
    let mut lifted = k.clone();
    lifted.c.layer_03 = k.c.icon_faint;
    if !k.dark {
        lifted.c.border_base = k.c.icon_muted;
    }
    lifted
}

fn clock(k: &Kit, seconds: f64) -> El {
    text(crate::preview::format_duration(seconds))
        .font(k.ty.text_small.features("'tnum' 1"))
        .color(k.c.text_base)
}

fn player_controls(k: &Kit, player: Option<&Player>, info: Option<&MediaInfo>) -> El {
    let duration = player
        .and_then(Player::duration)
        .or_else(|| info?.duration)
        .filter(|seconds| *seconds > 0.0);
    let time = player.map_or(0.0, Player::time);
    let playing = player.is_some_and(Player::is_playing);
    let muted = player.is_some_and(Player::muted);
    let silent = player.and_then(Player::has_sound) == Some(false);
    let whole = duration.unwrap_or(1.0);
    row()
        .key("glance-controls")
        .w_full()
        .gap(GAP_CONTROLS)
        .items_center()
        .child(
            IconButton::new(if playing {
                &lucide::PAUSE
            } else {
                &lucide::PLAY
            })
            .variant(IconButtonVariant::Ghost)
            .help(if playing { "Pause" } else { "Play" })
            .shortcut("Return")
            .disabled(player.is_none())
            .on_press(toggle_player)
            .build(k)
            .press_scale(crate::view::PRESS_SCALE)
            .focusable(false),
        )
        .child(clock(k, time))
        .child(
            Slider::new("glance-seek", time.min(whole) as f32)
                .label("Position")
                .hide_label()
                .range(0.0..=whole as f32)
                .disabled(player.is_none() || duration.is_none())
                .on_change(|s: &mut Ui, seconds, _| seek(s, seconds))
                .fill()
                .build(&player_kit(k))
                .help(SKIP_HELP)
                .grow(1.0)
                .min_w(0.0),
        )
        .children(duration.map(|duration| clock(k, duration)))
        .child(
            IconButton::new(if muted || silent {
                &lucide::VOLUME_X
            } else {
                &lucide::VOLUME_2
            })
            .variant(IconButtonVariant::Ghost)
            .help(match (silent, muted) {
                (true, _) => "No sound",
                (false, true) => "Unmute",
                (false, false) => "Mute",
            })
            .disabled(player.is_none() || silent)
            .on_press(toggle_sound)
            .build(k)
            .press_scale(crate::view::PRESS_SCALE)
            .focusable(false),
        )
}

fn toggle_sound(ui: &mut Ui) {
    if let Some(player) = ui.glance.as_ref().and_then(|glance| glance.player.as_ref()) {
        player.set_muted(!player.muted());
    }
}

fn seek(ui: &mut Ui, seconds: f32) {
    if let Some(player) = ui.glance.as_ref().and_then(|glance| glance.player.as_ref()) {
        player.seek(f64::from(seconds));
    }
}

pub fn poll(ui: &mut Ui, tx: &mut Tx) -> bool {
    let Some(glance) = &mut ui.glance else {
        return false;
    };
    if let Some(wait) = SPINNER_AFTER.checked_sub(glance.opened.elapsed()) {
        tx.wake_after(wait);
    } else if !glance.playhead.late {
        glance.playhead.late = true;
        return true;
    }
    if glance.paper.shown.is_some() && !glance.zoom.gliding() {
        ensure_page(ui);
    }
    let Some(glance) = &mut ui.glance else {
        return false;
    };
    let Some(player) = &glance.player else {
        return false;
    };
    if player.is_playing() {
        tx.wake_after(PLAYHEAD_EVERY);
    }
    let playhead = Playhead {
        at: (player.time() / PLAYHEAD_EVERY.as_secs_f64()) as u64,
        playing: player.is_playing(),
        loading: player.state() == PlayerState::Loading,
        failed: matches!(player.state(), PlayerState::Failed(_)),
        late: glance.playhead.late,
    };
    std::mem::replace(&mut glance.playhead, playhead) != playhead
}

fn video_size(player: Option<&Player>, info: Option<&MediaInfo>, window: [f32; 2]) -> [f32; 2] {
    let (w, h) = player
        .and_then(Player::natural_size)
        .or_else(|| info?.width.zip(info?.height))
        .filter(|(w, h)| *w > 0 && *h > 0)
        .unwrap_or(VIDEO_SHAPE);
    let room = [
        (window[0] - 2.0 * CARD_MARGIN).min(VIDEO_MAX_W),
        VIDEO_MIN_H.max(window[1] * VIDEO_MAX_SHARE),
    ];
    let scale = (room[0] / w as f32).min(room[1] / h as f32);
    [w as f32 * scale, h as f32 * scale]
}

fn video_card(s: &Ui, k: &Kit, glance: &Glance, facts: &Facts, window: [f32; 2]) -> El {
    if let GlanceContent::Error(message) = &glance.content {
        return error_card(k, message.clone());
    }
    let player = glance.player.as_ref();
    let [width, height] = video_size(player, facts.info.as_ref(), window);
    let bar = width.max(card_width(PLAYER_MIN_W));
    let still = video_still(
        s,
        k,
        el().key("glance-video")
            .w(width)
            .h(height)
            .radius(k.radius.md)
            .clip_rounded(k.radius.md),
        facts.poster.as_deref(),
        pane_thumb(s, &glance.entry).as_ref(),
        width,
    );
    let body = col().w(bar).gap(GAP_NOTES).items_center();
    let failure = player.and_then(|player| match player.state() {
        PlayerState::Failed(error) => Some(playback_note(&error, Kind::Video)),
        _ => None,
    });
    if failure == Some(PLUGIN_ERROR) && s.missing.lacks(Need::Playback) {
        return failure_card(s, k, PLUGIN_ERROR, Some(Need::Playback));
    }
    let (frame, bar) = match (failure, player) {
        (Some(note), _) => (
            still,
            text(note)
                .font(k.ty.text_small)
                .color(k.c.text_muted)
                .max_lines(2),
        ),
        (None, Some(player)) => (
            still.on_press(toggle_player).child(
                el().absolute(0.0, 0.0)
                    .w(width)
                    .h(height)
                    .video(player, SurfaceFit::Fit),
            ),
            player_controls(k, Some(player), facts.info.as_ref()),
        ),
        (None, None) => (still, player_controls(k, None, facts.info.as_ref())),
    };
    body.child(frame).child(
        pill(k, "glance-player")
            .w_full()
            .px(PLAYER_PAD_X)
            .child(bar),
    )
}

fn video_still(
    s: &Ui,
    k: &Kit,
    frame: El,
    poster: Option<&Path>,
    pane_thumb: Option<&rune::Image>,
    width: f32,
) -> El {
    if let Some(image) = pane_thumb {
        return frame.pixels_fit(image.pixels(), SurfaceFit::Fit);
    }
    if let Some(poster) = poster {
        let image = keep_image(s.services.as_ref(), poster, width);
        return frame.pixels_fit(image.pixels(), SurfaceFit::Fit);
    }
    frame
        .fill(rune::Color::BLACK)
        .center()
        .child(rune::icon(&lucide::VIDEO, 48.0).color(k.c.icon_faint))
}

fn playback_note(error: &str, kind: Kind) -> &'static str {
    let lower = error.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| lower.contains(word));
    if has(&[
        "missing a plug-in",
        "missing gstreamer",
        "missing element",
        "is not installed",
        "gstreamer runtime library",
    ]) {
        PLUGIN_ERROR
    } else if has(&["audio device", "audio sink", "connection refused"]) {
        DEVICE_ERROR
    } else if has(&[
        "permission denied",
        "not authorized",
        "no such file",
        "not found",
    ]) {
        UNREADABLE_ERROR
    } else if kind == Kind::Audio {
        DAMAGED_AUDIO
    } else {
        DAMAGED_VIDEO
    }
}

fn audio_card(s: &Ui, k: &Kit, glance: &Glance, facts: &Facts) -> El {
    if let GlanceContent::Error(message) = &glance.content {
        return error_card(k, message.clone());
    }
    let entry = &glance.entry;
    let info = facts.info.as_ref();
    let title = info
        .and_then(|info| info.title.clone())
        .unwrap_or_else(|| entry.name.to_string());
    let artist = info
        .and_then(|info| info.artist.clone())
        .unwrap_or_else(|| entry.known_type_label().unwrap_or_default());
    let art = facts
        .poster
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
            .child(rune::icon(&lucide::MUSIC, 54.0)),
    };
    let player = glance.player.as_ref();
    let state = player.map(|player| player.state());
    let mut body = col()
        .w(card_width(PLAYER_MIN_W))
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
    body = match &state {
        Some(PlayerState::Failed(error))
            if playback_note(error, Kind::Audio) == PLUGIN_ERROR
                && s.missing.lacks(Need::Playback) =>
        {
            return failure_card(s, k, PLUGIN_ERROR, Some(Need::Playback));
        }
        Some(PlayerState::Failed(error)) => body.child(
            text(playback_note(error, Kind::Audio))
                .font(k.ty.text_small)
                .color(k.c.text_muted)
                .max_lines(2)
                .center(),
        ),
        _ => body.child(player_controls(k, player, info)),
    };
    if let Some(info) = info {
        let mut details = Vec::new();
        if let Some(codec) = &info.codec
            && !crate::preview::image_codec(codec)
        {
            details.push(codec.to_ascii_uppercase());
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

fn text_card(k: &'static Kit, content: &Document, cut: bool, window: [f32; 2]) -> El {
    let [width, max_height] = text_room(window);
    let id = content.id;
    let shown = content.clone();
    let sized = content.clone();
    let copied = content.clone();
    let blocks = col()
        .key("glance-text-blocks")
        .w_full()
        .selection_group(true)
        .growth(GrowthSpec::default())
        .virtual_rows(
            content.blocks.len(),
            TEXT_LINE_MIN_H,
            move |_: &Ui, i| format!("{id}-{i}").into(),
            move |_: &Ui, i| {
                text(shown.shown_block(i).to_owned())
                    .font(k.ty.mono)
                    .color(k.c.text_base)
                    .selectable(true)
                    .wrap_anywhere()
                    .w_full()
            },
        )
        .virtual_rows_version(id)
        .virtual_row_estimates(move |_: &Ui, i| sized.blocks[i].least_height)
        .virtual_row_estimates_version(id)
        .virtual_document_copy(id, move |range| copied.selected(range));
    col()
        .key("glance-text-body")
        .w(width)
        .min_h(TEXT_MIN_H)
        .max_h(max_height)
        .padding(16.0)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
        .child(blocks)
        .children(cut.then(|| cut_note(k)))
}

fn text_room(window: [f32; 2]) -> [f32; 2] {
    [
        (window[0] * 0.72).clamp(360.0, 900.0),
        (window[1] * 0.74).clamp(240.0, 700.0),
    ]
}

fn cut_note(k: &Kit) -> El {
    text(CUT_NOTE).font(k.ty.text_xsmall).color(k.c.text_muted)
}

fn table_card(k: &Kit, table: &crate::table::Table, window: [f32; 2]) -> El {
    let [width, max_height] = text_room(window);
    let line = |content: &Arc<str>, color| {
        text(content.to_string())
            .font(k.ty.mono)
            .color(color)
            .selectable(true)
            .single_line()
    };
    let rows = col()
        .key("glance-table-body")
        .w_full()
        .max_h(max_height)
        .scroll_xy()
        .child(line(&table.header, k.c.text_muted))
        .child(el().h(1.0).w_full().fill(k.c.border_muted))
        .children(table.rows.iter().map(|row| line(row, k.c.text_base)));
    col()
        .w(width)
        .padding(16.0)
        .gap(GAP_NOTES)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .child(rows)
        .children(table.cut.then(|| cut_note(k)))
}

fn window_size() -> [f32; 2] {
    rune::memo::layout_size("tally-root").unwrap_or([1200.0, 800.0])
}

fn card_width(wanted: f32) -> f32 {
    wanted.min(window_size()[0] - 2.0 * CARD_MARGIN)
}

fn spinner_card(k: &Kit, since: Instant, label: &str, width: f32, height: f32) -> El {
    if since.elapsed() < SPINNER_AFTER {
        return el().w(card_width(width)).h(height);
    }
    col()
        .w(card_width(width))
        .h(height)
        .center()
        .gap(12.0)
        .radius(k.radius.lg)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .child(
            Spinner::new()
                .size(20.0)
                .build(k)
                .time_scale(1.0 / crate::view::ANIMATION_SPEED),
        )
        .child(text(label.to_owned()).font(k.ty.ui).color(k.c.text_muted))
}

fn error_card(k: &Kit, message: String) -> El {
    col()
        .w(card_width(PANEL_MAX_W))
        .padding(22.0)
        .gap(10.0)
        .radius(k.radius.lg)
        .fill(k.c.layer_01)
        .border(1.0, k.c.border_muted)
        .items_center()
        .child(rune::icon(&lucide::FILE_TEXT, 36.0))
        .child(
            text(message)
                .font(k.ty.ui)
                .color(k.c.text_muted)
                .max_lines(4)
                .center(),
        )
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

pub(crate) fn kind_of(entry: &Entry, mime: Option<&str>) -> Kind {
    if entry.is_dir_like() {
        return Kind::Folder;
    }
    let mime = mime.or(entry.known_mime()).unwrap_or_default();
    if mime == "application/pdf" {
        return Kind::Pdf;
    }
    if is_audio(Path::new(&*entry.name), mime) {
        return Kind::Audio;
    }
    if mime.starts_with("video/") {
        return Kind::Video;
    }
    if mime.starts_with("image/") {
        return Kind::Image;
    }
    let ext = Path::new(&*entry.name)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if ext == "pdf" {
        Kind::Pdf
    } else if VIDEO_EXT.contains(&ext.as_str()) {
        Kind::Video
    } else if IMAGE_EXT.contains(&ext.as_str()) {
        Kind::Image
    } else if mime.starts_with("text/")
        || TEXT_MIME_HINTS.iter().any(|hint| mime.contains(hint))
        || TEXT_EXT.contains(&ext.as_str())
    {
        Kind::Text
    } else {
        Kind::Other
    }
}

fn render_page(page: &Page) -> Result<(u32, u32, Vec<u8>), String> {
    let Some(tool) = tally_core::xdg::which("pdftoppm") else {
        return Err("Install pdftoppm to preview PDF pages".into());
    };
    let number = page.number.to_string();
    let side = page.px as usize;
    let mut command = Command::new(tool);
    command
        .args(["-f", &number, "-l", &number, "-singlefile", "-scale-to"])
        .arg(page.px.to_string())
        .arg(tally_core::process::path_arg(&page.path));
    tally_core::process::run_limited(
        &mut command,
        PDF_RENDER_TIMEOUT,
        side * side * 3 + PAGE_HEADER_BYTES,
    )
    .ok()
    .filter(|output| output.status.success())
    .and_then(|output| pixels(&output.stdout))
    .ok_or_else(|| format!("Could not render page {number}"))
}

fn pixels(ppm: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut parts = ppm.splitn(5, |byte| byte.is_ascii_whitespace());
    if parts.next()? != b"P6" {
        return None;
    }
    let mut number = || std::str::from_utf8(parts.next()?).ok()?.parse::<u32>().ok();
    let (width, height, depth) = (number()?, number()?, number()?);
    let rgb = parts.next()?;
    let whole = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(3)?;
    (depth == 255 && whole > 0 && rgb.len() == whole).then(|| {
        let rgba = rgb
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|&[red, green, blue]| [red, green, blue, u8::MAX])
            .collect();
        (width, height, rgba)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_that_is_not_media_is_called_damaged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("junk.mp3");
        std::fs::write(&path, "not a song ".repeat(400)).unwrap();
        let player = Player::audio(path.clone());
        player.set_muted(true);
        player.play();
        let mut failure = None;
        crate::patience::wait("the player", || {
            if let PlayerState::Failed(error) = player.state() {
                failure = Some(error);
            }
            failure.is_some()
        });
        let error = failure.unwrap();
        let note = playback_note(&error, Kind::Audio);
        assert!(note == DAMAGED_AUDIO || note == PLUGIN_ERROR, "{error}");
    }

    #[test]
    fn sound_files_named_like_video_still_open_as_sound() {
        let dir = tempfile::tempdir().unwrap();
        for (name, mime) in [
            ("talk.weba", "video/webm"),
            ("part.mp2", "video/mpeg"),
            ("book.M4B", "application/octet-stream"),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, b"x").unwrap();
            let entry = Entry::from_path(&path, true);
            assert!(kind_of(&entry, Some(mime)) == Kind::Audio, "{name}");
        }
    }

    #[test]
    fn a_device_tree_source_opens_as_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("board.dts");
        std::fs::write(&path, "/dts-v1/;\n/ {\n\tmodel = \"board\";\n};\n").unwrap();
        let entry = Entry::from_path(&path, true);
        let mime = tally_core::xdg::detect_mime(&path);
        assert!(kind_of(&entry, Some(&mime)) == Kind::Text, "{mime}");
    }

    #[test]
    fn remembered_file_facts_stay_bounded() {
        let kept = FACTS_KEPT;
        for at in 0..kept * 3 {
            let stamp = Stamp {
                size: at as u64,
                modified: None,
            };
            update_facts(
                Path::new(&format!("/tmp/tally-facts-{at}")),
                stamp,
                |facts| {
                    facts.poster = Some("kept".into());
                },
            );
        }
        let held = facts_map().lock();
        assert_eq!(held.facts.len(), held.oldest.len());
        assert!(held.facts.len() <= kept);
    }

    #[test]
    fn page_cache_skips_zoomed_detail_and_honors_byte_budget() {
        let cache = rune::ImageCache::new(Arc::new(|| {}));
        let image = || cache.rgba(1, 1, vec![0, 0, 0, 255]);
        let stamp = Stamp {
            size: 1,
            modified: None,
        };
        let make = |number, px| Page {
            path: PathBuf::from("/tmp/doc.pdf"),
            stamp,
            number,
            px,
        };
        let mut pages = VecDeque::new();
        store_page(&mut pages, make(1, PAGE_DETAIL_PX), image(), 90 << 20);
        assert!(pages.is_empty());

        store_page(&mut pages, make(1, 1600), image(), 40 << 20);
        store_page(&mut pages, make(2, 1600), image(), 40 << 20);
        store_page(&mut pages, make(3, 1600), image(), 40 << 20);
        let kept: Vec<u32> = pages.iter().map(|entry| entry.page.number).collect();
        let total: usize = pages.iter().map(|entry| entry.bytes).sum();
        assert_eq!(kept, [2, 3]);
        assert!(total <= PAGES_MAX_BYTES);
    }

    #[test]
    fn closing_glance_clears_cached_pages_and_handles() {
        let cache = rune::ImageCache::new(Arc::new(|| {}));
        let image = cache.rgba(1, 1, vec![0, 0, 0, 255]);
        let page = Page {
            path: PathBuf::from("/tmp/close.pdf"),
            stamp: Stamp {
                size: 1,
                modified: None,
            },
            number: 1,
            px: 1600,
        };
        {
            let mut pages = PAGES.lock();
            store_page(&mut pages, page, image.clone(), 4);
            assert!(!pages.is_empty());
        }
        HANDLES.with(|handles| {
            handles
                .borrow_mut()
                .insert(PathBuf::from("/tmp/poster.png"), image);
        });
        drop(Ahead::default());
        assert!(PAGES.lock().is_empty());
        assert!(HANDLES.with(|handles| handles.borrow().is_empty()));
    }

    #[test]
    fn heavy_neighbor_prefetch_stays_bounded_while_text_keeps_three_ahead() {
        let dir = tempfile::tempdir().unwrap();
        let entry = |name: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, b"x").unwrap();
            Entry::from_path(&path, true)
        };
        assert!(is_heavy_preview(&entry("photo.jpg")));
        assert!(is_heavy_preview(&entry("slides.pdf")));
        assert!(!is_heavy_preview(&entry("notes.txt")));

        let cache = rune::ImageCache::new(Arc::new(|| {}));
        let big = |v: u8| {
            let image = cache.rgba(2048, 2048, vec![v; 2048 * 2048 * 4]);
            image.wait().unwrap();
            image
        };
        let stamp = Stamp {
            size: 1,
            modified: None,
        };
        let make_ready = |e: &Entry, v: u8| {
            Prepared::Ready(Box::new(Loaded {
                entry: e.clone(),
                kind: Kind::Image,
                playable: true,
                body: Some(Body::Picture(big(v))),
            }))
        };
        let mut ready = HashMap::new();
        let mut order = Vec::new();
        let shown = entry("0.png");
        ready.insert(shown.path(), (stamp, make_ready(&shown, 1)));
        order.push((shown.clone(), false));
        for i in 1..=7u8 {
            let e = entry(&format!("{i}.png"));
            ready.insert(e.path(), (stamp, make_ready(&e, i + 1)));
            order.push((e, true));
        }
        trim_ahead(&mut ready, &shown.path(), &order);
        let total: usize = ready.values().map(|(_, found)| found.approx_bytes()).sum();
        assert!(ready.contains_key(&shown.path()));
        assert!(total <= AHEAD_MAX_BYTES);
    }
}
