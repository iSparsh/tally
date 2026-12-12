use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{Sender, unbounded};
use parking_lot::{Mutex, RwLock};

use fff_search::{
    FFFMode, FilePicker, FilePickerOptions, FuzzySearchOptions, PaginationArgs, QueryParser,
    SharedFilePicker, SharedFrecency,
};

use tally_core::agent::WindowDef;
use tally_core::archive::{self, ArchiveFormat, Compression};
use tally_core::config::{Config, ThumbnailPolicy};
use tally_core::listing::{self, ListOptions};
use tally_core::location::{ArchiveLocation, Location};
use tally_core::operations::{
    self, Conflict, ConflictChoice, HistoryAction, OpContext, OpReport, Progress,
};
use tally_core::search::{self, SearchControl, SearchEvent, SearchOptions};
use tally_core::state::State;
use tally_core::thumbnails::{self, MediaInfo};
use tally_core::trash;

pub static NEXT_ID: AtomicU64 = AtomicU64::new(1);

pub const PANIC_MESSAGE: &str = "Tally could not read this file safely";
const PALETTE_INDEX_CACHE: usize = 4;
const PALETTE_INDEX_WAIT: Duration = Duration::from_secs(8);
const PALETTE_INDEX_POLL: Duration = Duration::from_millis(150);
const PALETTE_INDEX_LIMIT: usize = 200;

#[derive(Debug)]
pub enum Event {
    Listed {
        pane: u64,
        generation: u64,
        listing: tally_core::listing::Listing,
    },
    Search {
        pane: u64,
        generation: u64,
        event: SearchEvent,
    },
    PaletteSearch {
        generation: u64,
        event: SearchEvent,
    },
    Thumbnail {
        path: PathBuf,
        large: bool,
        result: Result<Option<PathBuf>, String>,
    },
    FolderSize {
        path: PathBuf,
        size: Option<u64>,
        items: Option<u64>,
    },
    Text {
        path: PathBuf,
        result: Result<String, String>,
    },
    Picture {
        path: PathBuf,
        result: Result<crate::decoder::Shown, String>,
    },
    Media {
        path: PathBuf,
        info: MediaInfo,
    },
    Member {
        result: Result<PathBuf, String>,
    },
    Op {
        id: u64,
        event: OpEvent,
    },
    Places {
        drives: Vec<tally_core::mounts::Drive>,
        remote: Vec<(String, String)>,
        bookmarks: Vec<tally_core::xdg::Bookmark>,
    },
}

#[derive(Debug)]
pub enum OpEvent {
    Progress(Progress),
    Conflict {
        conflict: Conflict,
        reply: Sender<ConflictChoice>,
    },
    Done {
        report: OpReport,
    },
    Password {
        archive: PathBuf,
        members: Option<Vec<String>>,
        dest: PathBuf,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryDirection {
    Undo,
    Redo,
}

#[derive(Clone, Debug)]
pub enum Operation {
    Copy {
        paths: Vec<PathBuf>,
        dest: PathBuf,
    },
    Move {
        paths: Vec<PathBuf>,
        dest: PathBuf,
    },
    Trash {
        paths: Vec<PathBuf>,
    },
    EmptyTrash,
    DeleteTrashed {
        paths: Vec<PathBuf>,
    },
    Delete {
        paths: Vec<PathBuf>,
    },
    CreateDir {
        parent: PathBuf,
        name: String,
    },
    CreateFile {
        parent: PathBuf,
        name: String,
        contents: Vec<u8>,
    },
    CreateLink {
        target: PathBuf,
        link: PathBuf,
        hard: bool,
    },
    Rename {
        path: PathBuf,
        name: String,
    },
    BatchRename {
        pairs: Vec<(PathBuf, PathBuf)>,
    },
    Compress {
        sources: Vec<PathBuf>,
        dest: PathBuf,
        format: ArchiveFormat,
        compression: Compression,
        password: Option<String>,
    },
    Extract {
        archive: PathBuf,
        members: Option<Vec<String>>,
        dest: PathBuf,
        password: Option<String>,
    },
    History {
        action: HistoryAction,
        direction: HistoryDirection,
    },
}

impl Operation {}

#[derive(Default, Debug, Clone)]
pub struct JobView {
    pub id: u64,
    pub label: String,
    pub progress: Progress,
    pub running: bool,
    pub paused: bool,
    pub report: Option<OpReport>,
}

struct ThumbJob {
    window: u64,
    path: PathBuf,
    large: bool,
    policy: ThumbnailPolicy,
    max_mib: u64,
    local: bool,
}

struct TextJob {
    window: u64,
    path: PathBuf,
    max_bytes: usize,
}

struct MemberJob {
    window: u64,
    location: ArchiveLocation,
    name: String,
    password: Option<String>,
}

struct SizeJob {
    window: u64,
    path: PathBuf,
    limit: u64,
}

enum Job {
    List {
        window: u64,
        pane: u64,
        generation: u64,
        location: Location,
        opts: ListOptions,
    },
    Thumb(ThumbJob),
    Size(SizeJob),
    Text(TextJob),
    Picture {
        window: u64,
        path: PathBuf,
        px: u32,
    },
    Media {
        window: u64,
        path: PathBuf,
    },
    Member(MemberJob),
}

pub fn guarded<T>(work: impl FnOnce() -> T) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(work)).map_err(|_| PANIC_MESSAGE.to_string())
}

struct OperationRequest {
    window: u64,
    id: u64,
    operation: Operation,
}

pub struct Services {
    pub config: RwLock<Arc<Config>>,
    pub state: Mutex<State>,
    pub config_mtime: Mutex<Option<SystemTime>>,
    pub last_config_check: Mutex<Instant>,
    pub registry: Arc<Registry>,
    inboxes: Mutex<HashMap<u64, VecDeque<Event>>>,
    wakers: Mutex<HashMap<u64, rune::Waker>>,
    dirty: Mutex<HashSet<u64>>,
    images: OnceLock<rune::ImageCache>,
    frecency: OnceLock<SharedFrecency>,
    jobs: Sender<Job>,
    operations: Sender<OperationRequest>,
    thumb_pending: Mutex<HashSet<(PathBuf, bool)>>,
    thumb_done: Mutex<HashSet<(PathBuf, bool)>>,
    size_done: Mutex<HashSet<PathBuf>>,
    member_pending: Mutex<HashSet<(PathBuf, Vec<String>, String)>>,
    searches: Mutex<HashMap<u64, SearchControl>>,
    palette_search: Mutex<Option<SearchControl>>,
    palette_indexes: Mutex<Vec<(PathBuf, SharedFilePicker)>>,
    op_controls: Mutex<HashMap<u64, OpControl>>,
    pub history: Mutex<History>,
    history_pending: Mutex<HashMap<u64, (HistoryDirection, HistoryAction)>>,
    commands: Mutex<VecDeque<AppCommand>>,
}

#[derive(Default)]
pub struct History {
    pub undo: Vec<HistoryAction>,
    pub redo: Vec<HistoryAction>,
}

#[derive(Clone)]
pub struct OpControl {
    pub cancel: Arc<AtomicBool>,
    pub paused: Arc<AtomicBool>,
}

pub struct Registry {
    windows: Mutex<HashMap<u64, WindowInfo>>,
    focused: Mutex<Option<u64>>,
    next_window: AtomicU64,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct WindowInfo {
    pub id: u64,
    pub title: String,
    pub definition: WindowDef,
    pub active_location: String,
    pub active_pane: String,
    pub focused: bool,
}

impl Registry {
    fn new() -> Registry {
        Registry {
            windows: Mutex::new(HashMap::new()),
            focused: Mutex::new(None),
            next_window: AtomicU64::new(1),
        }
    }

    pub fn next_id(&self) -> u64 {
        self.next_window.fetch_add(1, Ordering::Relaxed)
    }

    pub fn upsert(&self, info: WindowInfo) {
        self.windows.lock().insert(info.id, info);
    }

    pub fn remove(&self, id: u64) {
        self.windows.lock().remove(&id);
        if *self.focused.lock() == Some(id) {
            *self.focused.lock() = None;
        }
    }

    pub fn focus(&self, id: u64) {
        *self.focused.lock() = Some(id);
        for info in self.windows.lock().values_mut() {
            info.focused = info.id == id;
        }
    }

    pub fn focused(&self) -> Option<u64> {
        *self.focused.lock()
    }

    pub fn get(&self, id: u64) -> Option<WindowInfo> {
        self.windows.lock().get(&id).cloned()
    }

    pub fn list(&self) -> Vec<WindowInfo> {
        let mut out: Vec<_> = self.windows.lock().values().cloned().collect();
        out.sort_by_key(|w| w.id);
        out
    }
}

pub enum AppCommand {
    OpenWindow {
        def: WindowDef,
        reply: Option<Sender<Result<u64, String>>>,
    },
    SetWindow {
        window: u64,
        def: WindowDef,
        reply: Option<Sender<Result<(), String>>>,
    },
    Action {
        window: Option<u64>,
        action: String,
        args: serde_json::Value,
        reply: Option<Sender<Result<serde_json::Value, String>>>,
    },
    Chooser {
        request: PortalRequest,
        reply: Sender<PortalResponse>,
    },
    Focus {
        window: Option<u64>,
    },
    Quit,
}

impl AppCommand {
    pub fn target(&self) -> Option<u64> {
        match self {
            AppCommand::SetWindow { window, .. } => Some(*window),
            AppCommand::Action { window, .. } => *window,
            AppCommand::Chooser { .. } => None,
            AppCommand::Focus { window } => *window,
            AppCommand::OpenWindow { .. } | AppCommand::Quit => None,
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PortalRequest {
    pub id: u64,
    pub save: bool,
    pub multiple: bool,
    pub directory: bool,
    pub title: String,
    pub current_folder: Option<String>,
    pub current_name: Option<String>,
    pub filters: Vec<(String, Vec<String>)>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PortalResponse {
    pub cancelled: bool,
    pub uris: Vec<String>,
    pub choices: Vec<(String, String)>,
}

static SERVICES: OnceLock<Arc<Services>> = OnceLock::new();

impl Services {
    pub fn global() -> Arc<Services> {
        SERVICES.get_or_init(Services::new).clone()
    }

    fn new() -> Arc<Services> {
        let loaded = Config::load();
        for warning in &loaded.warnings {
            tracing::warn!("{warning}");
        }
        if let Some(error) = &loaded.error {
            tracing::error!("{error}");
        }
        let config = Arc::new(loaded.config);
        let state = State::load();
        let (jobs, receive) = unbounded::<Job>();
        let (operations, operation_rx) = unbounded::<OperationRequest>();
        let count = if config.advanced.listing_workers > 0 {
            config.advanced.listing_workers.clamp(1, 16)
        } else {
            available_parallelism().clamp(2, 6)
        };
        let services = Arc::new(Services {
            config: RwLock::new(config),
            state: Mutex::new(state),
            config_mtime: Mutex::new(config_mtime()),
            last_config_check: Mutex::new(Instant::now()),
            registry: Arc::new(Registry::new()),
            inboxes: Mutex::new(HashMap::new()),
            wakers: Mutex::new(HashMap::new()),
            dirty: Mutex::new(HashSet::new()),
            images: OnceLock::new(),
            frecency: OnceLock::new(),
            jobs,
            operations,
            thumb_pending: Mutex::new(HashSet::new()),
            thumb_done: Mutex::new(HashSet::new()),
            size_done: Mutex::new(HashSet::new()),
            member_pending: Mutex::new(HashSet::new()),
            searches: Mutex::new(HashMap::new()),
            palette_search: Mutex::new(None),
            palette_indexes: Mutex::new(Vec::new()),
            op_controls: Mutex::new(HashMap::new()),
            history: Mutex::new(History::default()),
            history_pending: Mutex::new(HashMap::new()),
            commands: Mutex::new(VecDeque::new()),
        });
        for _ in 0..count {
            let rx = receive.clone();
            let services = services.clone();
            std::thread::Builder::new()
                .name("tally-files".into())
                .spawn(move || {
                    while let Ok(job) = rx.recv() {
                        let _ = guarded(|| services.run_job(job));
                    }
                })
                .expect("file worker");
        }
        let worker = services.clone();
        std::thread::Builder::new()
            .name("tally-ops".into())
            .spawn(move || {
                while let Ok(item) = operation_rx.recv() {
                    worker.execute_operation(item.window, item.id, item.operation);
                }
            })
            .expect("operation worker");
        services
    }

    pub fn attach(&self, window: u64, waker: rune::Waker) {
        self.wakers.lock().insert(window, waker);
        self.images.get_or_init(Self::image_waker);
    }

    fn image_waker() -> rune::ImageCache {
        rune::ImageCache::new(Arc::new(|| {
            if let Some(services) = SERVICES.get() {
                services.wake();
            }
        }))
    }

    pub fn detach(&self, window: u64) {
        self.wakers.lock().remove(&window);
    }

    pub fn take_dirty(&self, window: u64) -> bool {
        self.dirty.lock().remove(&window)
    }

    pub fn images(&self) -> &rune::ImageCache {
        self.images.get_or_init(Self::image_waker)
    }

    pub fn wake(&self) {
        let wakers: Vec<(u64, rune::Waker)> = self
            .wakers
            .lock()
            .iter()
            .map(|(id, waker)| (*id, waker.clone()))
            .collect();
        self.dirty.lock().extend(wakers.iter().map(|(id, _)| *id));
        for (_, waker) in wakers {
            waker();
        }
    }

    pub fn push(&self, window: u64, event: Event) {
        self.inboxes
            .lock()
            .entry(window)
            .or_default()
            .push_back(event);
        self.wake();
    }

    pub fn drain(&self, window: u64) -> Vec<Event> {
        self.inboxes
            .lock()
            .get_mut(&window)
            .map(|q| q.drain(..).collect())
            .unwrap_or_default()
    }

    pub fn config(&self) -> Arc<Config> {
        self.reload_config_if_changed();
        self.config.read().clone()
    }

    pub fn update_config(&self, f: impl FnOnce(&mut Config)) {
        let mut guard = self.config.write();
        let mut next = (**guard).clone();
        f(&mut next);
        let _ = next.save();
        *guard = Arc::new(next);
        *self.config_mtime.lock() = config_mtime();
    }

    pub fn config_path(&self) -> PathBuf {
        Config::path()
    }

    fn reload_config_if_changed(&self) {
        let mut last = self.last_config_check.lock();
        if last.elapsed() < Duration::from_millis(500) {
            return;
        }
        *last = Instant::now();
        drop(last);
        let current = config_mtime();
        if current == *self.config_mtime.lock() {
            return;
        }
        let loaded = Config::load();
        if loaded.error.is_none() {
            *self.config.write() = Arc::new(loaded.config);
            *self.config_mtime.lock() = current;
        }
    }

    pub fn save_state(&self) {
        self.state.lock().save();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_listing(
        &self,
        window: u64,
        pane: u64,
        generation: u64,
        location: Location,
        show_hidden: bool,
        show_backups: bool,
        follow_links: bool,
        archive_password: Option<String>,
    ) {
        let opts = ListOptions {
            show_hidden,
            show_backups,
            follow_links,
            archive_password,
        };
        let _ = self.jobs.send(Job::List {
            window,
            pane,
            generation,
            location,
            opts,
        });
    }

    pub fn request_thumbnail(
        &self,
        window: u64,
        path: PathBuf,
        large: bool,
        policy: ThumbnailPolicy,
        max_mib: u64,
        local: bool,
    ) {
        if self.thumb_done.lock().contains(&(path.clone(), large)) {
            return;
        }
        if !self.thumb_pending.lock().insert((path.clone(), large)) {
            return;
        }
        let _ = self.jobs.send(Job::Thumb(ThumbJob {
            window,
            path,
            large,
            policy,
            max_mib,
            local,
        }));
    }

    pub fn request_text(&self, window: u64, path: PathBuf, max_bytes: usize) {
        let _ = self.jobs.send(Job::Text(TextJob {
            window,
            path,
            max_bytes,
        }));
    }

    pub fn request_picture(&self, window: u64, path: PathBuf, px: u32) {
        let _ = self.jobs.send(Job::Picture { window, path, px });
    }

    pub fn request_media_info(&self, window: u64, path: PathBuf) {
        let _ = self.jobs.send(Job::Media { window, path });
    }

    pub fn request_member(
        &self,
        window: u64,
        location: ArchiveLocation,
        name: String,
        password: Option<String>,
    ) {
        let key = (
            location.source.clone(),
            location.inner.clone(),
            name.clone(),
        );
        if !self.member_pending.lock().insert(key) {
            return;
        }
        let _ = self.jobs.send(Job::Member(MemberJob {
            window,
            location,
            name,
            password,
        }));
    }

    pub fn request_folder_size(&self, window: u64, path: PathBuf, limit: u64) {
        if !self.size_done.lock().insert(path.clone()) {
            return;
        }
        let _ = self.jobs.send(Job::Size(SizeJob {
            window,
            path,
            limit,
        }));
    }

    pub fn start_search(
        &self,
        window: u64,
        pane: u64,
        generation: u64,
        root: PathBuf,
        query: String,
        opts: SearchOptions,
    ) -> SearchControl {
        let control = SearchControl::default();
        self.cancel_search(pane);
        self.searches.lock().insert(pane, control.clone());
        let services = SERVICES.get().cloned().unwrap_or_else(Services::global);
        let cancel = control.cancel.clone();
        std::thread::Builder::new()
            .name("tally-search".into())
            .spawn(move || {
                let (tx, rx) = unbounded();
                let worker = std::thread::spawn(move || {
                    search::run(root, query, opts, SearchControl { cancel }, tx)
                });
                while let Ok(event) = rx.recv() {
                    let done = matches!(event, SearchEvent::Done { .. } | SearchEvent::Failed(_));
                    services.push(
                        window,
                        Event::Search {
                            pane,
                            generation,
                            event,
                        },
                    );
                    if done {
                        break;
                    }
                }
                let _ = worker.join();
            })
            .ok();
        control
    }

    fn frecency(&self) -> SharedFrecency {
        self.frecency
            .get_or_init(|| {
                let shared = SharedFrecency::default();
                let dir = tally_core::config::cache_dir().join("frecency");
                let opened = std::fs::create_dir_all(&dir)
                    .map_err(anyhow::Error::from)
                    .and_then(|_| {
                        fff_search::frecency::FrecencyTracker::open(&dir).map_err(Into::into)
                    })
                    .and_then(|tracker| shared.init(tracker).map_err(Into::into));
                if let Err(error) = opened {
                    tracing::warn!("file history at {}: {error}", dir.display());
                }
                shared
            })
            .clone()
    }

    pub fn track_open(&self, path: &Path) {
        let frecency = self.frecency();
        let path = path.to_path_buf();
        std::thread::spawn(move || {
            if let Ok(guard) = frecency.read()
                && let Some(tracker) = guard.as_ref()
            {
                let _ = tracker.track_access(&path);
            }
        });
    }

    fn palette_index(&self, root: &Path) -> Option<SharedFilePicker> {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let mut indexes = self.palette_indexes.lock();
        if let Some((_, picker)) = indexes.iter().find(|(path, _)| path == &root) {
            return Some(picker.clone());
        }
        let shared = SharedFilePicker::default();
        let options = FilePickerOptions {
            base_path: root.to_string_lossy().into_owned(),
            mode: FFFMode::Neovim,
            watch: true,
            enable_fs_root_scanning: true,
            enable_home_dir_scanning: true,
            ..FilePickerOptions::default()
        };
        if let Err(error) =
            FilePicker::new_with_shared_state(shared.clone(), self.frecency(), options)
        {
            tracing::warn!("palette index for {}: {error}", root.display());
            return None;
        }
        indexes.push((root, shared.clone()));
        while indexes.len() > PALETTE_INDEX_CACHE {
            indexes.remove(0);
        }
        Some(shared)
    }

    pub fn prewarm_palette_index(&self, root: PathBuf) {
        if root == Path::new("/") {
            return;
        }
        let services = SERVICES.get().cloned().unwrap_or_else(Services::global);
        std::thread::spawn(move || {
            services.palette_index(&root);
        });
    }

    fn run_indexed_palette(
        &self,
        window: u64,
        generation: u64,
        root: &Path,
        query: &str,
        opts: &SearchOptions,
        cancel: &AtomicBool,
    ) -> bool {
        let Some(shared) = self.palette_index(root) else {
            return false;
        };
        let deadline = Instant::now() + PALETTE_INDEX_WAIT;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return true;
            }
            if shared.wait_for_scan(PALETTE_INDEX_POLL) || Instant::now() >= deadline {
                break;
            }
        }
        let Ok(guard) = shared.read() else {
            return false;
        };
        let Some(picker) = guard.as_ref() else {
            return false;
        };
        let parser = QueryParser::default();
        let parsed = parser.parse(query);
        let found = picker.fuzzy_search_mixed(
            &parsed,
            None,
            FuzzySearchOptions {
                max_threads: 0,
                current_file: None,
                pagination: PaginationArgs {
                    offset: 0,
                    limit: opts.max_results.min(PALETTE_INDEX_LIMIT),
                },
                ..FuzzySearchOptions::default()
            },
        );
        let total = found.items.len();
        let mut entries = Vec::new();
        for (rank, item) in found.items.iter().enumerate() {
            let path = match item {
                fff_search::MixedItemRef::File(file) => {
                    file.absolute_path(picker, picker.base_path())
                }
                fff_search::MixedItemRef::Dir(dir) => {
                    picker.base_path().join(dir.relative_path(picker))
                }
            };
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            if !opts.list.show_backups && name.ends_with('~') {
                continue;
            }
            if !opts.list.show_hidden && name.starts_with('.') {
                continue;
            }
            let mut entry = tally_core::entry::Entry::from_path(&path, opts.list.follow_links);
            entry.path = path;
            entry.folder_items = Some((total - rank) as u64 * 1000);
            entries.push(entry);
        }
        if !entries.is_empty() {
            self.push(
                window,
                Event::PaletteSearch {
                    generation,
                    event: SearchEvent::Batch(entries),
                },
            );
        }
        self.push(
            window,
            Event::PaletteSearch {
                generation,
                event: SearchEvent::Done {
                    scanned: found.total_files,
                    elapsed: Duration::ZERO,
                },
            },
        );
        true
    }

    pub fn start_palette_search(
        &self,
        window: u64,
        generation: u64,
        root: PathBuf,
        query: String,
        opts: SearchOptions,
    ) {
        let control = SearchControl::default();
        if let Some(previous) = self.palette_search.lock().replace(control.clone()) {
            previous.cancel();
        }
        let services = SERVICES.get().cloned().unwrap_or_else(Services::global);
        let cancel = control.cancel.clone();
        std::thread::Builder::new()
            .name("tally-palette-search".into())
            .spawn(move || {
                if root != Path::new("/")
                    && services
                        .run_indexed_palette(window, generation, &root, &query, &opts, &cancel)
                {
                    return;
                }
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                let (tx, rx) = unbounded();
                let worker = std::thread::spawn(move || {
                    search::run(root, query, opts, SearchControl { cancel }, tx)
                });
                while let Ok(event) = rx.recv() {
                    let done = matches!(event, SearchEvent::Done { .. } | SearchEvent::Failed(_));
                    services.push(window, Event::PaletteSearch { generation, event });
                    if done {
                        break;
                    }
                }
                let _ = worker.join();
            })
            .ok();
    }

    pub fn cancel_palette_search(&self) {
        if let Some(control) = self.palette_search.lock().take() {
            control.cancel();
        }
    }

    pub fn cancel_search(&self, pane: u64) {
        if let Some(control) = self.searches.lock().remove(&pane) {
            control.cancel();
        }
    }

    pub fn submit_operation(&self, window: u64, operation: Operation) -> u64 {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        self.op_controls.lock().insert(
            id,
            OpControl {
                cancel: Arc::new(AtomicBool::new(false)),
                paused: Arc::new(AtomicBool::new(false)),
            },
        );
        let _ = self.operations.send(OperationRequest {
            window,
            id,
            operation,
        });
        id
    }

    pub fn cancel_operation(&self, id: u64) {
        if let Some(control) = self.op_controls.lock().get(&id) {
            control.cancel.store(true, Ordering::Relaxed);
        }
    }

    pub fn pause_operation(&self, id: u64, paused: bool) {
        if let Some(control) = self.op_controls.lock().get(&id) {
            control.paused.store(paused, Ordering::Relaxed);
        }
    }

    pub fn push_command(&self, command: AppCommand) {
        self.commands.lock().push_back(command);
        self.wake();
    }

    pub fn take_commands_for(&self, window: u64) -> Vec<AppCommand> {
        let focused = self.registry.focused();
        let primary = self.registry.list().first().map(|w| w.id);
        let mut queue = self.commands.lock();
        let mut out = Vec::new();
        let mut keep = VecDeque::new();
        for command in queue.drain(..) {
            let target = command.target();
            let mine = match target {
                Some(target) => target == window,
                None => focused == Some(window) || (focused.is_none() && primary == Some(window)),
            };
            if mine {
                out.push(command);
            } else {
                keep.push_back(command);
            }
        }
        *queue = keep;
        out
    }

    pub fn update_config_silent(&self, f: impl FnOnce(&mut Config)) {
        let mut guard = self.config.write();
        let mut next = (**guard).clone();
        f(&mut next);
        *guard = Arc::new(next);
    }

    pub fn save_config(&self) {
        let config = self.config.read().clone();
        let _ = config.save();
        *self.config_mtime.lock() = config_mtime();
    }

    pub fn refresh_places(&self, window: u64) {
        let services = SERVICES.get().cloned().unwrap_or_else(Services::global);
        std::thread::spawn(move || {
            let drives = tally_core::mounts::drives();
            let remote = tally_core::remote::mounts();
            let bookmarks = tally_core::xdg::read_bookmarks();
            services.push(
                window,
                Event::Places {
                    drives,
                    remote,
                    bookmarks,
                },
            );
        });
    }

    pub fn submit_history(&self, window: u64, direction: HistoryDirection) -> Option<u64> {
        let action = match direction {
            HistoryDirection::Undo => self.history.lock().undo.pop()?,
            HistoryDirection::Redo => self.history.lock().redo.pop()?,
        };
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        self.history_pending
            .lock()
            .insert(id, (direction, action.clone()));
        self.op_controls.lock().insert(
            id,
            OpControl {
                cancel: Arc::new(AtomicBool::new(false)),
                paused: Arc::new(AtomicBool::new(false)),
            },
        );
        let _ = self.operations.send(OperationRequest {
            window,
            id,
            operation: Operation::History { action, direction },
        });
        Some(id)
    }

    fn run_job(&self, job: Job) {
        match job {
            Job::List {
                window,
                pane,
                generation,
                location,
                opts,
            } => {
                let mut listing = guarded(|| listing::list(&location, opts)).unwrap_or_else(|e| {
                    let mut failed = tally_core::listing::Listing::empty(location.clone());
                    failed.error = Some(e);
                    failed
                });
                if location.is_recent() {
                    let folders = self.state.lock().recent_folders();
                    tally_core::recent::merge_folders(&mut listing.entries, folders);
                }
                self.push(
                    window,
                    Event::Listed {
                        pane,
                        generation,
                        listing,
                    },
                );
            }
            Job::Thumb(job) => {
                let result = guarded(|| {
                    thumbnails::thumbnail(&job.path, job.large, job.policy, job.max_mib, job.local)
                        .map_err(|e| e.to_string())
                })
                .and_then(|result| result);
                self.thumb_pending
                    .lock()
                    .remove(&(job.path.clone(), job.large));
                self.thumb_done.lock().insert((job.path.clone(), job.large));
                self.push(
                    job.window,
                    Event::Thumbnail {
                        path: job.path,
                        large: job.large,
                        result,
                    },
                );
            }
            Job::Size(job) => {
                let (size, items) =
                    guarded(|| folder_size(&job.path, job.limit)).unwrap_or((None, None));
                self.push(
                    job.window,
                    Event::FolderSize {
                        path: job.path,
                        size,
                        items,
                    },
                );
            }
            Job::Text(job) => {
                let result = guarded(|| {
                    thumbnails::read_text_preview(&job.path, job.max_bytes)
                        .map_err(|e| e.to_string())
                })
                .and_then(|result| result);
                self.push(
                    job.window,
                    Event::Text {
                        path: job.path,
                        result,
                    },
                );
            }
            Job::Picture { window, path, px } => {
                let result = guarded(|| {
                    tally_core::worker::decode_animation(&path, px)
                        .and_then(crate::decoder::shown)
                        .map_err(|e| e.to_string())
                })
                .and_then(|result| result);
                self.push(window, Event::Picture { path, result });
            }
            Job::Media { window, path } => {
                let info = guarded(|| thumbnails::media_info(&path)).unwrap_or_default();
                self.push(window, Event::Media { path, info });
            }
            Job::Member(job) => {
                let result = guarded(|| {
                    archive::extract_member_to_temp(
                        &job.location,
                        &job.name,
                        job.password.as_deref(),
                    )
                    .map_err(|e| e.to_string())
                })
                .and_then(|result| result);
                self.member_pending.lock().remove(&(
                    job.location.source,
                    job.location.inner,
                    job.name,
                ));
                self.push(job.window, Event::Member { result });
            }
        }
    }

    fn execute_operation(&self, window: u64, id: u64, operation: Operation) {
        let control = self
            .op_controls
            .lock()
            .get(&id)
            .cloned()
            .unwrap_or(OpControl {
                cancel: Arc::new(AtomicBool::new(false)),
                paused: Arc::new(AtomicBool::new(false)),
            });
        let services = SERVICES.get().cloned().unwrap_or_else(Services::global);
        let tx_progress = {
            let services = services.clone();
            Arc::new(move |progress: Progress| {
                services.push(
                    window,
                    Event::Op {
                        id,
                        event: OpEvent::Progress(progress),
                    },
                );
            })
        };
        let tx_conflict = {
            let services = services.clone();
            Arc::new(move |conflict: &Conflict| {
                let (tx, rx) = unbounded();
                services.push(
                    window,
                    Event::Op {
                        id,
                        event: OpEvent::Conflict {
                            conflict: conflict.clone(),
                            reply: tx,
                        },
                    },
                );
                rx.recv_timeout(Duration::from_secs(600))
                    .unwrap_or(ConflictChoice::Skip)
            })
        };
        let ctx = OpContext {
            cancel: control.cancel.clone(),
            paused: control.paused.clone(),
            progress: Some(tx_progress),
            conflict: Some(tx_conflict),
        };
        let mut history: Option<HistoryAction> = None;
        let mut history_direction = None;
        let mut password_prompt: Option<(PathBuf, Option<Vec<String>>, PathBuf)> = None;
        let report = match operation {
            Operation::Copy { paths, dest } => {
                let report = operations::copy(&paths, &dest, &ctx);
                if !report.copied.is_empty() {
                    history = Some(HistoryAction::Copy {
                        pairs: report.copied.clone(),
                    });
                }
                report
            }
            Operation::Move { paths, dest } => {
                let report = operations::move_paths(&paths, &dest, &ctx);
                if !report.moved.is_empty() {
                    history = Some(HistoryAction::Move {
                        pairs: report.moved.clone(),
                    });
                }
                report
            }
            Operation::Trash { paths } => match trash::trash_paths(&paths) {
                Ok(items) => {
                    history = (!items.is_empty()).then_some(HistoryAction::Trash {
                        items: items.clone(),
                    });
                    OpReport {
                        operation: "Move to Trash".into(),
                        succeeded: items.len(),
                        items: items.len() as u64,
                        trashed: items,
                        ..OpReport::default()
                    }
                }
                Err(e) => OpReport {
                    operation: "Move to Trash".into(),
                    failed: vec![(paths.first().cloned().unwrap_or_default(), e.to_string())],
                    ..OpReport::default()
                },
            },
            Operation::EmptyTrash => trash::empty(&ctx),
            Operation::DeleteTrashed { paths } => trash::delete_items(&paths, &ctx),
            Operation::Delete { paths } => operations::delete_permanently(&paths, &ctx),
            Operation::CreateDir { parent, name } => match operations::create_dir(&parent, &name) {
                Ok(path) => {
                    history = Some(HistoryAction::CreateDir {
                        paths: vec![path.clone()],
                    });
                    OpReport {
                        operation: "New Folder".into(),
                        succeeded: 1,
                        items: 1,
                        created: vec![path],
                        ..OpReport::default()
                    }
                }
                Err(e) => OpReport {
                    operation: "New Folder".into(),
                    failed: vec![(parent.join(&name), e.to_string())],
                    ..OpReport::default()
                },
            },
            Operation::CreateFile {
                parent,
                name,
                contents,
            } => match operations::create_file(&parent, &name, &contents) {
                Ok(path) => {
                    history = Some(HistoryAction::CreateFile {
                        paths: vec![path.clone()],
                    });
                    OpReport {
                        operation: "New File".into(),
                        succeeded: 1,
                        items: 1,
                        created: vec![path],
                        ..OpReport::default()
                    }
                }
                Err(e) => OpReport {
                    operation: "New File".into(),
                    failed: vec![(parent.join(&name), e.to_string())],
                    ..OpReport::default()
                },
            },
            Operation::CreateLink { target, link, hard } => {
                match operations::create_link(&target, &link, hard) {
                    Ok(()) => {
                        history = Some(HistoryAction::Link {
                            links: vec![(link.clone(), target)],
                        });
                        OpReport {
                            operation: "Create Link".into(),
                            succeeded: 1,
                            items: 1,
                            created: vec![link],
                            ..OpReport::default()
                        }
                    }
                    Err(e) => OpReport {
                        operation: "Create Link".into(),
                        failed: vec![(link, e.to_string())],
                        ..OpReport::default()
                    },
                }
            }
            Operation::Rename { path, name } => match operations::rename_one(&path, &name) {
                Ok(new) => {
                    history = Some(HistoryAction::Move {
                        pairs: vec![(path.clone(), new.clone())],
                    });
                    OpReport {
                        operation: "Rename".into(),
                        succeeded: 1,
                        items: 1,
                        moved: vec![(path, new)],
                        ..OpReport::default()
                    }
                }
                Err(e) => OpReport {
                    operation: "Rename".into(),
                    failed: vec![(path, e.to_string())],
                    ..OpReport::default()
                },
            },
            Operation::BatchRename { pairs } => {
                let mut report = OpReport {
                    operation: "Rename".into(),
                    ..OpReport::default()
                };
                let sources: HashSet<PathBuf> =
                    pairs.iter().map(|(from, _)| from.clone()).collect();
                let mut staged = Vec::new();
                for (index, (from, to)) in pairs.iter().enumerate() {
                    if to.exists() && !sources.contains(to) {
                        report
                            .failed
                            .push((from.clone(), "a file of that name already exists".into()));
                        continue;
                    }
                    let temp = from
                        .parent()
                        .unwrap_or(Path::new("/"))
                        .join(format!(".tally-rename-{}-{index}", std::process::id()));
                    match std::fs::rename(from, &temp) {
                        Ok(()) => staged.push((from.clone(), temp, to.clone())),
                        Err(e) => report.failed.push((from.clone(), e.to_string())),
                    }
                }
                let mut done = Vec::new();
                for (from, temp, to) in staged {
                    if to.exists() {
                        let _ = std::fs::rename(&temp, &from);
                        report
                            .failed
                            .push((from, "a file of that name already exists".into()));
                        continue;
                    }
                    match std::fs::rename(&temp, &to) {
                        Ok(()) => {
                            report.succeeded += 1;
                            report.items += 1;
                            done.push((from, to));
                        }
                        Err(e) => {
                            let _ = std::fs::rename(&temp, &from);
                            report.failed.push((from, e.to_string()));
                        }
                    }
                }
                if !done.is_empty() {
                    history = Some(HistoryAction::Move { pairs: done });
                }
                report
            }
            Operation::Compress {
                sources,
                dest,
                format,
                compression,
                password,
            } => archive::create(
                &sources,
                &dest,
                format,
                compression,
                password.as_deref(),
                &ctx,
            )
            .unwrap_or_else(|e| OpReport {
                operation: "Compress".into(),
                failed: vec![(dest, e.to_string())],
                ..OpReport::default()
            }),
            Operation::Extract {
                archive,
                members,
                dest,
                password,
            } => match archive::extract(
                &archive,
                members.as_deref(),
                &dest,
                password.as_deref(),
                &ctx,
            ) {
                Ok(report) => report,
                Err(e) if archive::is_password_error(&e) => {
                    password_prompt = Some((archive.clone(), members.clone(), dest.clone()));
                    OpReport {
                        operation: "Extract".into(),
                        failed: vec![(archive, e.to_string())],
                        ..OpReport::default()
                    }
                }
                Err(e) => OpReport {
                    operation: "Extract".into(),
                    failed: vec![(archive, e.to_string())],
                    ..OpReport::default()
                },
            },
            Operation::History { action, direction } => {
                let result = match direction {
                    HistoryDirection::Undo => action.reverse(),
                    HistoryDirection::Redo => action.forward(&ctx),
                };
                history_direction = Some(direction);
                result.unwrap_or_else(|e| OpReport {
                    operation: "History".into(),
                    failed: vec![(PathBuf::from("<history>"), e.to_string())],
                    ..OpReport::default()
                })
            }
        };
        if let Some(action) = history.clone() {
            let mut h = self.history.lock();
            h.undo.push(action);
            h.redo.clear();
        }
        if let Some(direction) = history_direction
            && let Some((_, action)) = self.history_pending.lock().remove(&id)
        {
            if report.ok() {
                let mut h = self.history.lock();
                match direction {
                    HistoryDirection::Undo => h.redo.push(action),
                    HistoryDirection::Redo => h.undo.push(action),
                }
            } else {
                let mut h = self.history.lock();
                match direction {
                    HistoryDirection::Undo => h.undo.push(action),
                    HistoryDirection::Redo => h.redo.push(action),
                }
            }
        }
        if let Some((archive, members, dest)) = password_prompt {
            self.push(
                window,
                Event::Op {
                    id,
                    event: OpEvent::Password {
                        archive,
                        members,
                        dest,
                    },
                },
            );
        }
        self.op_controls.lock().remove(&id);
        let _ = history_direction;
        self.push(
            window,
            Event::Op {
                id,
                event: OpEvent::Done { report },
            },
        );
    }
}

fn available_parallelism() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
}

fn config_mtime() -> Option<SystemTime> {
    std::fs::metadata(Config::path())
        .and_then(|m| m.modified())
        .ok()
}

fn folder_size(path: &Path, limit: u64) -> (Option<u64>, Option<u64>) {
    let mut total = 0u64;
    let mut items = 0u64;
    for entry in walkdir::WalkDir::new(path)
        .follow_links(false)
        .into_iter()
        .flatten()
    {
        if entry.path() == path {
            continue;
        }
        items += 1;
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            total += meta.len();
        }
        if limit > 0 && items >= limit {
            return (Some(total), Some(items));
        }
    }
    (Some(total), Some(items))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panicking_job_reports_instead_of_unwinding() {
        let failed: Result<u32, String> = guarded(|| panic!("decoder blew up"));
        assert_eq!(failed.unwrap_err(), PANIC_MESSAGE);
        assert_eq!(guarded(|| 7).unwrap(), 7);
    }

    #[test]
    fn workers_keep_serving_after_a_panic() {
        let (tx, rx) = unbounded::<Option<u32>>();
        let (done_tx, done_rx) = unbounded::<u32>();
        let worker = std::thread::spawn(move || {
            while let Ok(job) = rx.recv() {
                if let Ok(value) = guarded(|| job.expect("bad file")) {
                    done_tx.send(value).unwrap();
                }
            }
        });
        tx.send(None).unwrap();
        tx.send(Some(5)).unwrap();
        drop(tx);
        worker.join().unwrap();
        assert_eq!(done_rx.try_iter().collect::<Vec<_>>(), vec![5]);
    }
}
