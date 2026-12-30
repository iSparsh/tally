pub mod awake;
mod busy;
mod jobs;
pub mod listings;
pub mod nearby;
pub mod newest;
pub mod notify;
pub use nearby::{NearbyEvent, RECEIVE_ENDED, TailscaleAsk, sign_in_key};
mod readers;
mod remembered;
mod removal;
mod saver;
mod session;
pub(crate) use jobs::Record;
pub use jobs::{OpControl, Question};
pub use listings::{ListRequest, Reply, resolve};
pub use remembered::{CHANGEABLE, DEVICE, FREE_SPACE, IS_FOLDER, WRITABLE};
pub use removal::Removal;

use busy::Busy;
use removal::{Reach, Removals, Work};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{Sender, unbounded};
use parking_lot::{Condvar, Mutex, RwLock};

use tally_core::agent::WindowDef;
use tally_core::archive;
use tally_core::arrange::{Arrange, Arrangement};
use tally_core::config::{Config, ThumbnailPolicy, Thumbnails};
use tally_core::entry::Measured;
use tally_core::listing::{Entries, ListOptions};
use tally_core::location::{ArchiveLocation, Location};
use tally_core::operations::{
    self, Conflict, ConflictChoice, DeleteTarget, HistoryAction, OpContext, OpReport, Progress,
};
use tally_core::plugins::{Bundled, BundledSettings, PluginStore};
use tally_core::search::{
    self, SearchControl, SearchEngine, SearchEvent, SearchOptions, SearchRules,
};
use tally_core::state::State;
use tally_core::thumbnails::{self, MediaInfo, TextPreview};
use tally_core::trash;

const ID_BASE: u64 = 1 << 50;

pub static NEXT_ID: AtomicU64 = AtomicU64::new(ID_BASE);

const BACKGROUND_THREAD: &str = "tally-background";
pub const PANIC_MESSAGE: &str = "Tally could not read this file safely";
const FOUND_EVERY: Duration = Duration::from_millis(50);
const FOUND_REST: u32 = 4;
const PROGRESS_EVERY: Duration = Duration::from_millis(100);
const SEARCH_INDEX_REST: Duration = Duration::from_secs(60);
const SIZE_WORKERS: usize = 2;
const PALETTE_INDEX_LIMIT: usize = 200;

type MemberKey = (u64, PathBuf, Vec<String>, String);
type ReaperWork = Box<dyn FnOnce() + Send + 'static>;

static REAPER: OnceLock<Option<Sender<ReaperWork>>> = OnceLock::new();

#[derive(Debug)]
pub enum Event {
    Listed {
        pane: u64,
        generation: u64,
        listing: tally_core::listing::Listing,
        reply: Reply,
    },
    Filled {
        pane: u64,
        generation: u64,
    },
    Redirected {
        pane: u64,
        generation: u64,
        location: Location,
        select: Option<PathBuf>,
    },
    Then(Followup),
    Search {
        pane: u64,
        generation: u64,
        event: SearchEvent,
    },
    Found {
        pane: u64,
        generation: u64,
        entries: Arc<Entries>,
        shown: Arrangement,
    },
    PaletteSearch {
        generation: u64,
        event: SearchEvent,
    },
    Thumbnail {
        settings: Thumbnails,
        stamp: (u64, Option<SystemTime>),
        path: PathBuf,
        large: bool,
        result: Result<Option<PathBuf>, String>,
    },
    FolderSize {
        path: PathBuf,
        found: Measured,
    },
    Media {
        path: PathBuf,
        info: MediaInfo,
    },
    Member {
        location: ArchiveLocation,
        name: String,
        result: Result<PathBuf, String>,
    },
    Op {
        id: u64,
        event: OpEvent,
    },
    Unfinished(Box<tally_core::journal::Unfinished>),
    Running(tally_core::journal::Running),
    Mounted {
        pane: u64,
        location: Location,
        device: PathBuf,
        result: Result<PathBuf, String>,
    },
    Unmounted {
        mounts: Vec<PathBuf>,
        roots: Vec<String>,
    },
    CacheSize(u64, Option<Result<usize, String>>),
    TrashSummary(Result<(Vec<DeleteTarget>, u64), String>),
    EjectCheck {
        drive: tally_core::mounts::Drive,
        result: Result<(usize, u64), String>,
    },
    DriveDone {
        device: PathBuf,
        name: String,
        action: DriveAction,
        result: Result<(), String>,
    },
    DriveError(String),
    RemovalCancelled(PathBuf),
    DisconnectDone {
        uri: String,
        result: Result<(), String>,
    },
    RemoteAuth(u64),
    RemoteAuthEnded(u64),
    Places {
        drives: Vec<tally_core::mounts::Drive>,
        remote: Vec<(String, String)>,
        network_mounts: Vec<tally_core::mounts::NetworkMount>,
        managed_mounts: Vec<tally_core::nearby::connect::ManagedMount>,
        cloud_remotes: Vec<tally_core::nearby::rclone::CloudRemote>,
        dropbox_folders: Vec<tally_core::nearby::rclone::DropboxFolder>,
        places: Arc<Vec<(String, PathBuf)>>,
        bookmarks: Vec<tally_core::xdg::Bookmark>,
    },
    Nearby(NearbyEvent),
    FoldersProbed {
        folders: Vec<Location>,
        skipped: usize,
    },
}

type Follow = dyn FnOnce(&mut crate::state::Ui, &mut rune::Tx) + Send;

pub struct Followup(Box<Follow>);

impl Followup {
    pub fn run(self, ui: &mut crate::state::Ui, tx: &mut rune::Tx) {
        (self.0)(ui, tx)
    }
}

impl std::fmt::Debug for Followup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Followup")
    }
}

#[derive(Debug)]
pub enum OpEvent {
    Adopted {
        job: Box<JobView>,
    },
    Started {
        items: Vec<PathBuf>,
        destination: Option<PathBuf>,
    },
    Progress(Progress),
    Conflict {
        conflict: Conflict,
        reply: Sender<ConflictChoice>,
    },
    Done {
        report: Box<OpReport>,
    },
    Gone,
    Password {
        archive: PathBuf,
        members: Option<Vec<String>>,
        named: Vec<(String, String)>,
        dest: PathBuf,
        wrong: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriveAction {
    Unmount,
    Eject,
}

impl DriveAction {
    pub fn done(self) -> &'static str {
        match self {
            Self::Unmount => "Drive unmounted",
            Self::Eject => "Drive ejected",
        }
    }

    pub fn failed(self) -> &'static str {
        match self {
            Self::Unmount => "Could not unmount drive",
            Self::Eject => "Could not eject drive",
        }
    }
}

pub use tally_core::task::{HistoryDirection, Task as Operation};

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    #[default]
    File,
    Transfer,
    Plugin,
}

#[derive(Default, Debug, Clone)]
pub struct JobView {
    pub queued: bool,
    pub id: u64,
    pub label: String,
    pub progress: Progress,
    pub running: bool,
    pub paused: bool,
    pub kind: JobKind,
    pub started: Option<Instant>,
    pub ended: Option<Instant>,
    pub heard: Option<Instant>,
    pub pace: Option<crate::operations_ui::Pace>,
    pub first: Option<PathBuf>,
    pub items: usize,
    pub trail: VecDeque<PathBuf>,
    pub opened: Option<bool>,
    pub destination: Option<PathBuf>,
    pub report: Option<Arc<OpReport>>,
    pub origin: Option<Location>,
    pub diagnostic: Option<crate::diagnostics::ErrorReport>,
    pub seen: bool,
    pub note: Option<String>,
}

impl JobView {
    pub fn is_plugin(&self) -> bool {
        self.kind == JobKind::Plugin
    }

    pub fn pausable(&self) -> bool {
        self.kind == JobKind::File
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ThumbKey {
    window: u64,
    path: PathBuf,
    large: bool,
}

enum ThumbOwners {
    One(u64),
    Many(Vec<u64>),
    Window,
}

impl ThumbOwners {
    fn new(pane: Option<u64>) -> Self {
        match pane {
            Some(pane) => Self::One(pane),
            None => Self::Window,
        }
    }

    fn add(&mut self, pane: Option<u64>) {
        let Some(pane) = pane else {
            *self = Self::Window;
            return;
        };
        match self {
            Self::Window => {}
            Self::One(existing) if *existing != pane => {
                let first = *existing;
                *self = Self::Many(vec![first, pane]);
            }
            Self::Many(panes) if !panes.contains(&pane) => panes.push(pane),
            _ => {}
        }
    }

    fn remove_pane(&mut self, pane: u64) -> bool {
        match self {
            Self::Window => false,
            Self::One(existing) => *existing == pane,
            Self::Many(panes) => {
                panes.retain(|&id| id != pane);
                panes.is_empty()
            }
        }
    }
}

struct PendingThumb {
    token: u64,
    owners: ThumbOwners,
}

struct ThumbJob {
    key: ThumbKey,
    token: u64,
    settings: Thumbnails,
    stamp: (u64, Option<SystemTime>),
}

#[derive(Default)]
struct JobQueueInner {
    interactive: VecDeque<(Busy, Job)>,
    thumbs: Vec<(Busy, ThumbJob)>,
    pending: HashMap<ThumbKey, PendingThumb>,
    next_token: u64,
    closed: bool,
}

#[derive(Default)]
struct JobQueue {
    inner: Mutex<JobQueueInner>,
    wake: Condvar,
}

impl JobQueue {
    fn new() -> Self {
        Self::default()
    }

    fn enqueue_interactive(&self, busy: Busy, job: Job) {
        let mut inner = self.inner.lock();
        if inner.closed {
            return;
        }
        inner.interactive.push_back((busy, job));
        drop(inner);
        self.wake.notify_one();
    }

    fn enqueue_thumb(
        &self,
        window: u64,
        pane: Option<u64>,
        path: PathBuf,
        large: bool,
        settings: &Thumbnails,
        stamp: (u64, Option<SystemTime>),
    ) -> bool {
        let mut inner = self.inner.lock();
        if inner.closed {
            return false;
        }
        let key = ThumbKey {
            window,
            path,
            large,
        };
        if let Some(existing) = inner.pending.get_mut(&key) {
            existing.owners.add(pane);
            return false;
        }
        inner.next_token = inner.next_token.wrapping_add(1);
        let token = inner.next_token;
        inner.pending.insert(
            key.clone(),
            PendingThumb {
                token,
                owners: ThumbOwners::new(pane),
            },
        );
        inner.thumbs.push((
            Busy::on(window),
            ThumbJob {
                key,
                token,
                settings: settings.clone(),
                stamp,
            },
        ));
        drop(inner);
        self.wake.notify_one();
        true
    }

    fn pop(&self) -> Option<(Busy, Job)> {
        let mut inner = self.inner.lock();
        loop {
            if let Some(item) = inner.interactive.pop_front() {
                return Some(item);
            }
            if let Some((busy, thumb)) = inner.thumbs.pop() {
                return Some((busy, Job::Thumb(thumb)));
            }
            if inner.closed {
                return None;
            }
            self.wake.wait(&mut inner);
        }
    }

    fn finish_thumb(&self, key: &ThumbKey, token: u64) {
        let mut inner = self.inner.lock();
        if inner
            .pending
            .get(key)
            .is_some_and(|entry| entry.token == token)
        {
            inner.pending.remove(key);
        }
    }

    fn cancel_pane(&self, pane: u64) -> usize {
        let mut inner = self.inner.lock();
        if inner.pending.is_empty() {
            return 0;
        }
        let mut dropped = false;
        inner.pending.retain(|_, entry| {
            if entry.owners.remove_pane(pane) {
                dropped = true;
                false
            } else {
                true
            }
        });
        if !dropped {
            return 0;
        }
        let JobQueueInner {
            pending, thumbs, ..
        } = &mut *inner;
        let before = thumbs.len();
        thumbs.retain(|(_, job)| {
            pending
                .get(&job.key)
                .is_some_and(|entry| entry.token == job.token)
        });
        before - thumbs.len()
    }

    fn cancel_window(&self, window: u64) -> usize {
        let mut inner = self.inner.lock();
        if inner.pending.is_empty() && inner.thumbs.is_empty() {
            return 0;
        }
        inner.pending.retain(|key, _| key.window != window);
        let before = inner.thumbs.len();
        inner.thumbs.retain(|(_, job)| job.key.window != window);
        before - inner.thumbs.len()
    }

    fn shutdown(&self) {
        let mut inner = self.inner.lock();
        inner.closed = true;
        inner.interactive.clear();
        inner.thumbs.clear();
        inner.pending.clear();
        drop(inner);
        self.wake.notify_all();
    }

    #[cfg(test)]
    fn pending_for_window(&self, window: u64) -> usize {
        self.inner
            .lock()
            .pending
            .keys()
            .filter(|key| key.window == window)
            .count()
    }

    #[cfg(test)]
    fn has_pending(&self, window: u64, path: &Path, large: bool) -> bool {
        self.inner.lock().pending.contains_key(&ThumbKey {
            window,
            path: path.to_path_buf(),
            large,
        })
    }

    #[cfg(test)]
    fn queued_thumbs(&self) -> usize {
        self.inner.lock().thumbs.len()
    }
}

struct MemberJob {
    window: u64,
    location: ArchiveLocation,
    name: String,
    password: Option<String>,
}

struct SizeJob {
    window: u64,
    pane: u64,
    left: Arc<AtomicBool>,
    path: PathBuf,
    limit: u64,
}

struct Visit {
    window: u64,
    left: Arc<AtomicBool>,
}

enum Job {
    Thumb(ThumbJob),
    Media {
        window: u64,
        path: PathBuf,
    },
    Member(MemberJob),
    Folders {
        window: u64,
        paths: Vec<PathBuf>,
        remote: HashSet<PathBuf>,
    },
}

pub fn next_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

pub fn detached(work: impl FnOnce() + Send + 'static) {
    if let Err(error) = std::thread::Builder::new()
        .name(BACKGROUND_THREAD.into())
        .spawn(work)
    {
        tracing::error!("starting background work: {error}");
    }
}

fn reaper() -> Option<&'static Sender<ReaperWork>> {
    REAPER
        .get_or_init(|| {
            let (sender, receiver) = unbounded::<ReaperWork>();
            match std::thread::Builder::new()
                .name(BACKGROUND_THREAD.into())
                .spawn(move || {
                    while let Ok(work) = receiver.recv() {
                        let _ = catch_unwind(AssertUnwindSafe(work));
                    }
                }) {
                Ok(_) => Some(sender),
                Err(error) => {
                    tracing::error!("starting background work: {error}");
                    None
                }
            }
        })
        .as_ref()
}

pub fn discard<T: Send + 'static>(value: T) {
    let work: ReaperWork = Box::new(move || drop(value));
    let Some(sender) = reaper() else {
        return;
    };
    if let Err(error) = sender.send(work) {
        let _ = catch_unwind(AssertUnwindSafe(move || drop(error.0)));
    }
}

pub fn guarded<T>(work: impl FnOnce() -> T) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(work)).map_err(|_| PANIC_MESSAGE.to_string())
}

pub struct SearchRequest {
    pub root: PathBuf,
    pub query: String,
    pub opts: SearchOptions,
    pub filter: Option<Arc<crate::state::ChooserFilter>>,
}

struct OperationRequest {
    window: u64,
    id: u64,
    operation: Arc<Operation>,
    record: Record,
}

fn stream_search(
    root: PathBuf,
    query: String,
    opts: SearchOptions,
    control: SearchControl,
    mut deliver: impl FnMut(SearchEvent),
) {
    if control.cancelled() {
        return;
    }
    let (tx, rx) = unbounded();
    let worker_control = control.clone();
    let worker = std::thread::spawn(move || {
        let _ = guarded(|| search::run(root, query, opts, worker_control, tx));
    });
    let mut finished = false;
    for event in rx {
        if control.cancelled() {
            break;
        }
        let done = matches!(event, SearchEvent::Done { .. } | SearchEvent::Failed(_));
        deliver(event);
        if done {
            finished = true;
            break;
        }
    }
    let _ = worker.join();
    if !finished && !control.cancelled() {
        deliver(SearchEvent::Failed(PANIC_MESSAGE.to_string()));
    }
}

pub struct Services {
    pub config: RwLock<Arc<Config>>,
    pub state: Mutex<State>,
    saver: saver::Saver,
    listings: listings::Listings,
    pub registry: Arc<Registry>,
    inboxes: Mutex<HashMap<u64, VecDeque<Event>>>,
    windows: Mutex<HashMap<u64, rune::WindowHandle>>,
    pending_activation: Mutex<Option<String>>,
    choosers: ChooserLinks,
    refresh: Sender<()>,
    desktop: RwLock<tally_core::mounts::DesktopVolumes>,
    volume_roots: RwLock<Vec<PathBuf>>,
    wakers: Mutex<HashMap<u64, rune::Waker>>,
    dirty: Mutex<HashSet<u64>>,
    images: OnceLock<rune::ImageCache>,
    pub(crate) themed_icons: Mutex<crate::browser::ThemedIconCache>,
    search_engine: OnceLock<Arc<SearchEngine>>,
    jobs: JobQueue,
    operations: Sender<Work>,
    joined: Mutex<HashSet<String>>,
    finding: Mutex<()>,
    removals: Mutex<Removals>,
    readers: readers::Readers,

    sizes: Sender<(Busy, SizeJob)>,
    size_pending: Mutex<HashSet<(u64, PathBuf)>>,
    visits: Mutex<HashMap<u64, Visit>>,
    newest: newest::Newest,
    palettes_opened: AtomicU64,
    member_pending: Mutex<HashSet<MemberKey>>,
    closed: Mutex<HashSet<u64>>,
    searches: Mutex<HashMap<u64, (u64, SearchControl)>>,
    palette_searches: Mutex<HashMap<u64, SearchControl>>,
    op_controls: Mutex<HashMap<u64, OpControl>>,
    claimed: Mutex<HashSet<PathBuf>>,
    pub away: AtomicBool,
    notice: AtomicU32,
    awake: Mutex<awake::Awake>,
    session: Mutex<Vec<WindowDef>>,
    session_file: Mutex<()>,
    config_error: Mutex<Option<String>>,
    pub history: Mutex<History>,
    commands: Mutex<VecDeque<AppCommand>>,
    plugins: RwLock<crate::plugins::PluginCatalog>,
    bundled: RwLock<Arc<BundledSettings>>,
    plugins_io: Mutex<()>,
    plugins_gen: AtomicU64,
    plugin_cancels: Mutex<HashMap<u64, (tally_core::plugins::CancelHandle, bool)>>,
    pub nearby: nearby::NearbyServices,
}

#[derive(Default)]
pub struct History {
    pub undo: Vec<HistoryAction>,
    pub redo: Vec<HistoryAction>,
    lasting: Vec<(usize, &'static str)>,
    partial: Vec<usize>,
    stuck: Option<(HistoryDirection, usize)>,
}

impl History {
    fn retry(&mut self, direction: HistoryDirection, action: HistoryAction, moved_on: bool) {
        let steps = match direction {
            HistoryDirection::Undo => &mut self.undo,
            HistoryDirection::Redo => &mut self.redo,
        };
        let place = Some((direction, steps.len()));
        if !moved_on && self.stuck == place {
            self.stuck = None;
            return;
        }
        self.stuck = place.filter(|_| !moved_on);
        steps.push(action);
    }

    fn last(&mut self, what: &'static str) {
        let depth = self.undo.len();
        self.lasting.retain(|(at, _)| *at < depth);
        self.lasting.push((depth, what));
        self.redo.clear();
    }

    fn done(&mut self, action: HistoryAction, replaced: bool) {
        self.undo.push(action);
        self.redo.clear();
        self.stuck = None;
        let depth = self.undo.len();
        self.partial.retain(|at| *at < depth);
        if replaced {
            self.partial.push(depth);
        }
    }

    fn step_back(&mut self) -> Option<(HistoryAction, bool)> {
        let depth = self.undo.len();
        let action = self.undo.pop()?;
        Some((action, self.partial.pop_if(|at| *at >= depth).is_some()))
    }

    fn take_lasting(&mut self) -> Option<&'static str> {
        let depth = self.undo.len();
        self.lasting
            .pop_if(|(at, _)| *at >= depth)
            .map(|(_, what)| what)
    }
}

pub struct HistoryStep {
    pub id: u64,
    pub partial: bool,
    pub renames: Vec<(PathBuf, PathBuf)>,
}

type Picked = Vec<Vec<(u64, crate::selection::Selection)>>;

pub struct Registry {
    windows: Mutex<BTreeMap<u64, (WindowInfo, Picked)>>,
    focused: Mutex<Option<u64>>,
    next_window: AtomicU64,
}

fn described((info, picked): &(WindowInfo, Picked)) -> WindowInfo {
    let mut info = info.clone();
    for (tab, picked) in info.definition.tabs.iter_mut().zip(picked) {
        for (pane, picked) in tab.panes.iter_mut().zip(picked) {
            pane.selection = picked
                .1
                .iter()
                .map(|path| path.display().to_string())
                .collect();
        }
    }
    info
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
            windows: Mutex::default(),
            focused: Mutex::new(None),
            next_window: AtomicU64::new(1),
        }
    }

    pub fn next_id(&self) -> u64 {
        self.next_window.fetch_add(1, Ordering::Relaxed)
    }

    #[cfg(test)]
    pub fn upsert(&self, info: WindowInfo) {
        let _ = self.show(info, &[]);
    }

    pub fn show(
        &self,
        info: WindowInfo,
        picked: &[Vec<(u64, &crate::selection::Selection)>],
    ) -> bool {
        let definition = info.definition.clone();
        let mut windows = self.windows.lock();
        let previous = windows.remove(&info.id);
        let changed = previous
            .as_ref()
            .is_none_or(|(previous, _)| previous.definition != definition);
        let mut old_tabs = previous
            .map(|(_, picked)| picked)
            .unwrap_or_default()
            .into_iter();
        let mut stored = Vec::with_capacity(picked.len());
        for tab in picked {
            let mut old_panes = old_tabs.next().unwrap_or_default().into_iter();
            let mut stored_tab = Vec::with_capacity(tab.len());
            for &(revision, selection) in tab {
                let kept = old_panes.next().and_then(|(old_revision, old_selection)| {
                    (old_revision == revision).then_some(old_selection)
                });
                let selection = kept.unwrap_or_else(|| selection.clone());
                stored_tab.push((revision, selection));
            }
            stored.push(stored_tab);
        }
        windows.insert(info.id, (info, stored));
        changed
    }

    pub fn remove(&self, id: u64) {
        self.windows.lock().remove(&id);
        if *self.focused.lock() == Some(id) {
            *self.focused.lock() = None;
        }
    }

    pub fn focus(&self, id: u64) {
        *self.focused.lock() = Some(id);
        for (info, _) in self.windows.lock().values_mut() {
            info.focused = info.id == id;
        }
    }

    pub fn focused(&self) -> Option<u64> {
        *self.focused.lock()
    }

    pub fn contains(&self, id: u64) -> bool {
        self.windows.lock().contains_key(&id)
    }

    pub fn first(&self) -> Option<u64> {
        self.windows.lock().keys().next().copied()
    }

    pub fn ids(&self) -> Vec<u64> {
        self.windows.lock().keys().copied().collect()
    }

    pub fn get(&self, id: u64) -> Option<WindowInfo> {
        let window = self.windows.lock().get(&id).cloned();
        window.as_ref().map(described)
    }

    pub fn list(&self) -> Vec<WindowInfo> {
        let windows: Vec<_> = self.windows.lock().values().cloned().collect();
        windows.iter().map(described).collect()
    }
}

#[derive(Default)]
pub struct ChooserLinks {
    inner: Mutex<ChooserLinksInner>,
}

#[derive(Default)]
struct ChooserLinksInner {
    open: HashMap<u64, u64>,
    cancelled: HashSet<u64>,
}

impl ChooserLinks {
    fn claim(&self, request: u64, window: u64) -> bool {
        let mut inner = self.inner.lock();
        if inner.cancelled.remove(&request) {
            return false;
        }
        inner.open.insert(request, window);
        true
    }

    fn shown_in(&self, window: u64) -> bool {
        self.inner
            .lock()
            .open
            .values()
            .any(|shown| *shown == window)
    }

    fn release(&self, request: u64) {
        let mut inner = self.inner.lock();
        inner.open.remove(&request);
        inner.cancelled.remove(&request);
    }

    fn close(&self, request: u64) -> Option<u64> {
        let mut inner = self.inner.lock();
        if let Some(window) = inner.open.get(&request).copied() {
            return Some(window);
        }
        if inner.cancelled.len() >= 256 {
            inner.cancelled.clear();
        }
        inner.cancelled.insert(request);
        None
    }

    fn is_open(&self) -> bool {
        !self.inner.lock().open.is_empty()
    }
}

pub enum AppCommand {
    Reveal {
        folder: Location,
        selection: Vec<PathBuf>,
        properties: bool,
    },
    Properties(PathBuf),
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
    CloseChooser {
        window: u64,
        id: u64,
    },
    Chooser {
        request: PortalRequest,
        reply: Sender<PortalResponse>,
    },
    Focus {
        window: Option<u64>,
    },
    Close {
        window: u64,
    },
    Quit,
}

impl AppCommand {
    pub fn needs_browser(&self) -> bool {
        matches!(
            self,
            AppCommand::Reveal { .. }
                | AppCommand::Properties(_)
                | AppCommand::Action { .. }
                | AppCommand::Focus { .. }
        )
    }

    pub fn target(&self) -> Option<u64> {
        match self {
            AppCommand::SetWindow { window, .. }
            | AppCommand::CloseChooser { window, .. }
            | AppCommand::Close { window } => Some(*window),
            AppCommand::Action { window, .. } => *window,
            AppCommand::Chooser { .. } | AppCommand::Reveal { .. } | AppCommand::Properties(_) => {
                None
            }
            AppCommand::Focus { window } => *window,
            AppCommand::OpenWindow { .. } | AppCommand::Quit => None,
        }
    }
}

pub type PortalFilter = (String, Vec<(u32, String)>);
pub type PortalChoice = (String, String, Vec<(String, String)>, String);

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PortalRequest {
    pub id: u64,
    pub save: bool,
    pub multiple: bool,
    pub directory: bool,
    pub title: String,
    pub current_folder: Option<String>,
    pub current_name: Option<String>,
    pub filters: Vec<PortalFilter>,
    #[serde(default)]
    pub current_filter: Option<PortalFilter>,
    #[serde(default)]
    pub choices: Vec<PortalChoice>,
    #[serde(default)]
    pub show_hidden: Option<bool>,
    #[serde(default)]
    pub accept_label: Option<String>,
    #[serde(default)]
    pub parent_window: Option<String>,
    #[serde(default)]
    pub modal: bool,
    #[serde(default)]
    pub files: Vec<String>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PortalResponse {
    pub cancelled: bool,
    pub uris: Vec<String>,
    pub choices: Vec<(String, String)>,
    #[serde(default)]
    pub current_filter: Option<PortalFilter>,
}

static SERVICES: OnceLock<Arc<Services>> = OnceLock::new();

fn indexed_entry(
    root: &Path,
    hit: &tally_core::search::QueryHit,
    opts: &SearchOptions,
    score: u32,
) -> Option<tally_core::entry::Entry> {
    let path = root.join(std::ffi::OsStr::from_bytes(&hit.rel_path));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !opts.list.show_backups && name.ends_with('~') {
        return None;
    }
    let mut entry = tally_core::entry::Entry::from_path(&path, opts.list.follow_links);
    let gone = |error: std::io::Error| {
        matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
    };
    if entry.error().is_some() && path.symlink_metadata().is_err_and(gone) {
        return None;
    }
    entry.hidden = hit.rule_hidden || name.starts_with('.');
    entry.set_score(score);
    Some(entry)
}

impl Services {
    pub fn global() -> Arc<Services> {
        SERVICES
            .get_or_init(|| Services::new_with(Config::load()))
            .clone()
    }

    pub fn init_global(loaded: tally_core::config::Loaded) -> Arc<Services> {
        let mut loaded = Some(loaded);
        SERVICES
            .get_or_init(|| {
                let loaded = loaded.take().unwrap_or_else(Config::load);
                Services::new_with(loaded)
            })
            .clone()
    }

    pub fn saved_appearance(&self) -> Option<rune::Appearance> {
        self.state.lock().appearance.map(|saved| rune::Appearance {
            dark: saved.dark,
            reduced_motion: saved.reduced_motion,
        })
    }

    pub fn save_appearance(&self, appearance: rune::Appearance) {
        let next = Some(tally_core::state::SavedAppearance {
            dark: appearance.dark,
            reduced_motion: appearance.reduced_motion,
        });
        let mut state = self.state.lock();
        if state.appearance != next {
            state.appearance = next;
            drop(state);
            self.save_state();
        }
    }

    #[expect(clippy::expect_used)]
    fn new_with(loaded: tally_core::config::Loaded) -> Arc<Services> {
        for warning in &loaded.warnings {
            tracing::warn!("{warning}");
        }
        if let Some(error) = &loaded.error {
            tracing::error!("{error}");
        }
        let config = Arc::new(loaded.config);
        let state = State::load();
        let (saver, saves) = saver::Saver::new();
        let (refresh, requests) = crossbeam_channel::bounded(1);
        let jobs = JobQueue::new();
        let (sizes, size_jobs) = unbounded::<(Busy, SizeJob)>();
        let (operations, submitted) = unbounded::<Work>();
        let (recorded, operation_rx) = unbounded::<Work>();
        let count = if config.advanced.listing_workers > 0 {
            config.advanced.listing_workers.clamp(1, 16)
        } else {
            available_parallelism().clamp(2, 6)
        };
        let services = Arc::new(Services {
            config: RwLock::new(config),
            state: Mutex::new(state),
            saver,
            listings: Mutex::default(),
            registry: Arc::new(Registry::new()),
            inboxes: Mutex::new(HashMap::new()),
            windows: Mutex::new(HashMap::new()),
            pending_activation: Mutex::new(None),
            choosers: ChooserLinks::default(),
            refresh,
            desktop: Default::default(),
            volume_roots: Default::default(),
            wakers: Mutex::new(HashMap::new()),
            dirty: Mutex::new(HashSet::new()),
            images: OnceLock::new(),
            themed_icons: Default::default(),
            search_engine: OnceLock::new(),
            jobs,
            operations,
            joined: Mutex::default(),
            finding: Mutex::default(),
            removals: Mutex::default(),
            readers: Default::default(),

            sizes,
            size_pending: Mutex::new(HashSet::new()),
            visits: Mutex::default(),
            newest: Default::default(),
            palettes_opened: AtomicU64::new(0),
            member_pending: Mutex::new(HashSet::new()),
            closed: Mutex::new(HashSet::new()),
            searches: Mutex::new(HashMap::new()),
            palette_searches: Mutex::new(HashMap::new()),
            op_controls: Mutex::new(HashMap::new()),
            claimed: Default::default(),
            away: AtomicBool::new(false),
            notice: AtomicU32::new(0),
            awake: Mutex::default(),
            session: Mutex::default(),
            session_file: Mutex::default(),
            config_error: Mutex::new(loaded.error),
            history: Mutex::new(History::default()),
            commands: Mutex::new(VecDeque::new()),
            plugins: RwLock::new(crate::plugins::PluginCatalog::default()),
            bundled: RwLock::default(),
            plugins_io: Mutex::default(),
            plugins_gen: AtomicU64::new(0),
            plugin_cancels: Mutex::new(HashMap::new()),
            nearby: nearby::NearbyServices::default(),
        });
        for _ in 0..count {
            let services = services.clone();
            std::thread::Builder::new()
                .name("tally-files".into())
                .spawn(move || {
                    while let Some((busy, job)) = services.jobs.pop() {
                        let _busy = busy.begin();
                        let _ = guarded(|| services.run_job(job));
                    }
                })
                .expect("file worker");
        }
        for _ in 0..SIZE_WORKERS {
            let rx = size_jobs.clone();
            let services = services.clone();
            std::thread::Builder::new()
                .name("tally-sizes".into())
                .spawn(move || {
                    while let Ok((busy, job)) = rx.recv() {
                        let _busy = busy.begin();
                        let _ = guarded(|| services.measure_folder(job));
                    }
                })
                .expect("folder size worker");
        }
        let worker = services.clone();
        std::thread::Builder::new()
            .name("tally-saver".into())
            .spawn(move || worker.run_saver(saves))
            .expect("settings worker");
        std::thread::Builder::new()
            .name("tally-ledger".into())
            .spawn(move || jobs::keep_ledger(&submitted, &recorded))
            .expect("ledger worker");
        let worker = services.clone();
        std::thread::Builder::new()
            .name("tally-ops".into())
            .spawn(move || {
                while let Ok(item) = operation_rx.recv() {
                    worker.run_work(item);
                }
            })
            .expect("operation worker");
        let worker = services.clone();
        std::thread::Builder::new()
            .name("tally-places".into())
            .spawn(move || {
                use tally_core::mounts::MountSnapshot;

                let mut previous = MountSnapshot::default();
                let mut previous_roots: Vec<String> = Vec::new();
                let mut drives = Vec::new();

                let mut failed = false;
                while requests.recv().is_ok() {
                    let mut removed = Vec::new();
                    if let Ok(current) = MountSnapshot::read() {
                        removed = previous.removed(&current);
                        previous = current;
                    }
                    let windows: Vec<_> = worker.wakers.lock().keys().copied().collect();
                    if windows.is_empty() {
                        continue;
                    }
                    let volumes = worker.desktop.read().clone();
                    let connected = volumes.connected_portable();
                    let gone: Vec<String> = previous_roots
                        .iter()
                        .filter(|root| {
                            !connected
                                .iter()
                                .any(|other| tally_core::mounts::same_root(root, other))
                        })
                        .cloned()
                        .collect();
                    previous_roots = connected;
                    if !removed.is_empty() || !gone.is_empty() {
                        if let Some(engine) = worker.search_engine.get() {
                            for mount in &removed {
                                engine.evict_under(mount);
                            }
                        }
                        for &window in &windows {
                            worker.push(
                                window,
                                Event::Unmounted {
                                    mounts: removed.clone(),
                                    roots: gone.clone(),
                                },
                            );
                        }
                    }
                    let scan = volumes.drives();
                    if !failed && let Err(e) = &scan {
                        for &window in &windows {
                            worker.push(window, Event::DriveError(e.to_string()));
                        }
                    }
                    failed = scan.is_err();
                    match scan {
                        Ok(current) => drives = current,
                        Err(_) => {
                            drives.retain(|d| d.root_uri().is_none());
                            drives.extend(volumes.portable_drives());
                        }
                    }
                    let remote = volumes.remote;
                    *worker.volume_roots.write() = drives
                        .iter()
                        .filter_map(|drive| {
                            drive
                                .mountpoint
                                .clone()
                                .or_else(|| drive.root_uri().map(PathBuf::from))
                        })
                        .filter(|root| root != Path::new("/"))
                        .chain(remote.iter().map(|(_, uri)| PathBuf::from(uri)))
                        .collect();
                    let network_mounts = previous.network_mounts();
                    let managed_mounts = worker.managed_mounts_snapshot();
                    let cloud_remotes = worker.wanted_drives();
                    let dropbox_folders = tally_core::nearby::rclone::discover_dropbox_folders();
                    let bookmarks = tally_core::xdg::read_bookmarks();
                    let places = Arc::new(tally_core::xdg::UserDirs::load().places());
                    for window in windows {
                        worker.push(
                            window,
                            Event::Places {
                                drives: drives.clone(),
                                remote: remote.clone(),
                                network_mounts: network_mounts.clone(),
                                managed_mounts: managed_mounts.clone(),
                                cloud_remotes: cloud_remotes.clone(),
                                dropbox_folders: dropbox_folders.clone(),
                                bookmarks: bookmarks.clone(),
                                places: places.clone(),
                            },
                        );
                    }
                }
            })
            .expect("places worker");
        let worker = services.clone();
        std::thread::Builder::new()
            .name("tally-mounts".into())
            .spawn(move || {
                let followed = tally_core::mounts::follow(|| worker.refresh_places());
                if let Err(error) = followed {
                    tracing::warn!("following mounted drives: {error}");
                }
            })
            .expect("mount worker");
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
        self.closed.lock().insert(window);
        self.dirty.lock().remove(&window);
        {
            let mut visits = self.visits.lock();
            visits.retain(|_, visit| {
                if visit.window == window {
                    visit.left.store(true, Ordering::Relaxed);
                    false
                } else {
                    true
                }
            });
        }
        self.stay_awake(window, false);
        crate::auth::release_window(window);
        self.removals.lock().detach(window);
        self.cancel_palette_search(window);
        self.cancel_listings(window);
        self.jobs.cancel_window(window);
        let cancelled_searches: Vec<SearchControl> = {
            let mut searches = self.searches.lock();
            let mut out = Vec::new();
            searches.retain(|_, (owner, control)| {
                if *owner == window {
                    out.push(control.clone());
                    false
                } else {
                    true
                }
            });
            out
        };
        for control in cancelled_searches {
            control.cancel();
        }
        for control in self
            .op_controls
            .lock()
            .values()
            .filter(|op| op.window == window && !op.apart.load(Ordering::Acquire))
        {
            control.cancel();
        }
        self.wakers.lock().remove(&window);
        self.windows.lock().remove(&window);
        self.inboxes.lock().remove(&window);
        let closed = self.closed.lock();
        let no_other = self
            .registry
            .ids()
            .iter()
            .all(|id| *id == window || closed.contains(id))
            && self
                .wakers
                .lock()
                .keys()
                .all(|id| *id == window || closed.contains(id));
        self.commands
            .lock()
            .retain(|command| match command.target() {
                Some(target) => target != window && !closed.contains(&target),
                None => !no_other,
            });
    }

    pub fn attach_window(&self, window: u64, handle: rune::WindowHandle) {
        let pending = self.pending_activation.lock().take();
        if let Some(token) = pending {
            handle.activate(token);
        }
        self.windows.lock().insert(window, handle);
    }

    pub fn activate(&self, token: &str) -> bool {
        let target = self.registry.focused().or_else(|| self.registry.first());
        let handle = {
            let windows = self.windows.lock();
            match target {
                Some(id) => windows.get(&id).cloned(),
                None => windows.values().next().cloned(),
            }
        };
        let Some(handle) = handle else {
            *self.pending_activation.lock() = Some(token.to_owned());
            return false;
        };
        handle.activate(token.to_owned());
        true
    }

    pub fn claim_chooser(&self, request: u64, window: u64) -> bool {
        self.choosers.claim(request, window)
    }

    pub fn release_chooser(&self, request: u64) {
        self.choosers.release(request);
    }

    pub fn close_chooser(&self, request: u64) {
        if let Some(window) = self.choosers.close(request) {
            self.push_command(AppCommand::CloseChooser {
                window,
                id: request,
            });
        }
    }

    pub fn chooser_open(&self) -> bool {
        self.choosers.is_open()
    }

    pub fn serving(&self) -> bool {
        self.chooser_open() || self.registry.first().is_some() || self.working()
    }

    pub fn take_dirty(&self, window: u64) -> bool {
        self.dirty.lock().remove(&window)
    }

    #[cfg(test)]
    pub(crate) fn inbox_open(&self, window: u64) -> bool {
        self.inboxes.lock().contains_key(&window)
    }

    #[cfg(test)]
    pub(crate) fn is_dirty(&self, window: u64) -> bool {
        self.dirty.lock().contains(&window)
    }

    #[cfg(test)]
    pub(crate) fn is_visited(&self, pane: u64) -> bool {
        self.visits.lock().contains_key(&pane)
    }

    #[cfg(test)]
    pub(crate) fn quiet(&self, window: u64) -> bool {
        !Busy::is(window)
            && self
                .inboxes
                .lock()
                .get(&window)
                .is_none_or(VecDeque::is_empty)
    }

    pub fn images(&self) -> &rune::ImageCache {
        self.images.get_or_init(Self::image_waker)
    }

    pub(crate) fn themed_icon(
        &self,
        names: &[&str],
        theme: Option<&str>,
        size: f32,
        scale: f32,
    ) -> rune::Image {
        if let Some(image) = self.themed_icons.lock().get(names, theme, size, scale) {
            return image;
        }
        let image = self.images().themed_icon(names, theme, size, scale);
        self.themed_icons
            .lock()
            .insert(names, theme, size, scale, image.clone());
        image
    }

    pub fn wake(&self) {
        let wakers: Vec<(u64, rune::Waker)> = self
            .wakers
            .lock()
            .iter()
            .map(|(id, waker)| (*id, waker.clone()))
            .collect();
        let closed = self.closed.lock();
        let mut dirty = self.dirty.lock();
        for &(id, _) in &wakers {
            if !closed.contains(&id) {
                dirty.insert(id);
            }
        }
        drop(dirty);
        drop(closed);
        for (_, waker) in wakers {
            waker();
        }
    }

    pub fn push(&self, window: u64, event: Event) {
        let Some(window) = self.event_window(window, &event) else {
            return;
        };
        let done = matches!(
            event,
            Event::Op {
                event: OpEvent::Done { .. },
                ..
            }
        );
        let mut inboxes = self.inboxes.lock();
        if !done && self.closed.lock().contains(&window) {
            return;
        }
        inboxes.entry(window).or_default().push_back(event);
        drop(inboxes);
        self.wake_window(window);
    }

    pub fn wake_window(&self, window: u64) {
        let waker = self.wakers.lock().get(&window).cloned();
        if let Some(waker) = waker {
            waker();
        }
    }

    fn event_window(&self, window: u64, event: &Event) -> Option<u64> {
        let done = matches!(
            event,
            Event::Op {
                event: OpEvent::Done { .. },
                ..
            }
        );
        if !done || self.registry.contains(window) || self.wakers.lock().contains_key(&window) {
            return Some(window);
        }
        self.registry
            .focused()
            .filter(|id| self.registry.contains(*id))
            .or_else(|| self.registry.first())
            .or_else(|| (!self.closed.lock().contains(&window)).then_some(window))
    }

    pub fn drain(&self, window: u64) -> Vec<Event> {
        self.inboxes
            .lock()
            .get_mut(&window)
            .map(|q| q.drain(..).collect())
            .unwrap_or_default()
    }

    pub fn config_path(&self) -> PathBuf {
        Config::path()
    }

    pub fn shared(&self) -> Arc<Services> {
        SERVICES.get().cloned().unwrap_or_else(Services::global)
    }

    pub fn offload<T: Send + 'static>(
        &self,
        window: u64,
        work: impl FnOnce() -> T + Send + 'static,
        then: impl FnOnce(&mut crate::state::Ui, &mut rune::Tx, T) + Send + 'static,
    ) {
        let services = self.shared();
        let busy = Busy::on(window);
        detached(move || {
            let _busy = busy.begin();
            let follow: Box<Follow> = match guarded(work) {
                Ok(done) => Box::new(move |ui, tx| then(ui, tx, done)),
                Err(error) => Box::new(move |ui, _| {
                    crate::actions::error_with_location(ui, "Something went wrong", error, None)
                }),
            };
            services.push(window, Event::Then(Followup(follow)));
        });
    }

    pub fn newest_offload<T: Send + 'static>(
        &self,
        window: u64,
        lane: newest::Lane,
        work: impl FnOnce() -> T + Send + 'static,
        then: impl FnOnce(&mut crate::state::Ui, &mut rune::Tx, T) + Send + 'static,
    ) {
        let services = self.shared();
        self.newest(window, lane, move || {
            if services.closed.lock().contains(&window) {
                return;
            }
            let follow: Box<Follow> = match guarded(work) {
                Ok(done) => Box::new(move |ui, tx| then(ui, tx, done)),
                Err(error) => Box::new(move |ui, _| {
                    crate::actions::error_with_location(ui, "Something went wrong", error, None)
                }),
            };
            services.push(window, Event::Then(Followup(follow)));
        });
    }

    pub fn background(&self, work: impl FnOnce() + Send + 'static) {
        detached(move || {
            let _ = guarded(work);
        });
    }

    pub fn request_thumbnail(
        &self,
        window: u64,
        pane: Option<u64>,
        path: PathBuf,
        large: bool,
        settings: &Thumbnails,
        stamp: (u64, Option<SystemTime>),
    ) {
        if !path.is_absolute() {
            return;
        }
        self.jobs
            .enqueue_thumb(window, pane, path, large, settings, stamp);
    }

    pub fn read_text(&self, path: &Path, max_bytes: usize) -> Result<TextPreview, String> {
        let _lease = self.readers.enter(path, None)?;
        thumbnails::read_text_preview(path, max_bytes).map_err(|e| e.to_string())
    }

    pub fn read_picture(&self, path: &Path, px: u32) -> Result<rune::Image, String> {
        let _lease = self.readers.enter(path, None)?;
        tally_core::worker::decode_animation(path, px)
            .and_then(crate::decoder::shown)
            .map(|shown| shown.image(self.images()))
            .map_err(|e| crate::glance::picture_problem(path, &e.to_string()))
    }

    pub fn read_still(&self, path: &Path, settings: &Thumbnails) -> Option<PathBuf> {
        let _lease = self.readers.enter(path, None).ok()?;
        thumbnails::thumbnail_with_settings(path, true, settings, true).ok()?
    }

    pub fn request_media_info(&self, window: u64, path: PathBuf) {
        self.jobs
            .enqueue_interactive(Busy::on(window), Job::Media { window, path });
    }

    pub fn request_member(
        &self,
        window: u64,
        location: ArchiveLocation,
        name: String,
        password: Option<String>,
    ) {
        let key = (
            window,
            location.source.clone(),
            location.inner.clone(),
            name.clone(),
        );
        if !self.member_pending.lock().insert(key) {
            return;
        }
        self.jobs.enqueue_interactive(
            Busy::on(window),
            Job::Member(MemberJob {
                window,
                location,
                name,
                password,
            }),
        );
    }

    pub fn request_folder_size(&self, window: u64, pane: u64, path: PathBuf, limit: u64) {
        let closed = self.closed.lock();
        if closed.contains(&window)
            || !path.is_absolute()
            || !self.size_pending.lock().insert((pane, path.clone()))
        {
            return;
        }
        let left = self.visit(window, pane);
        let _ = self.sizes.send((
            Busy::on(window),
            SizeJob {
                window,
                pane,
                left,
                path,
                limit,
            },
        ));
        drop(closed);
    }

    fn visit(&self, window: u64, pane: u64) -> Arc<AtomicBool> {
        let mut visits = self.visits.lock();
        if let Some(visit) = visits.get(&pane)
            && !visit.left.load(Ordering::Relaxed)
        {
            return visit.left.clone();
        }
        let left = Arc::new(AtomicBool::new(false));
        visits.insert(
            pane,
            Visit {
                window,
                left: left.clone(),
            },
        );
        left
    }

    pub fn leave(&self, pane: u64) {
        if let Some(visit) = self.visits.lock().remove(&pane) {
            visit.left.store(true, Ordering::Relaxed);
        }
        self.jobs.cancel_pane(pane);
    }

    pub fn shutdown_jobs(&self) {
        self.jobs.shutdown();
    }

    fn measure_folder(&self, job: SizeJob) {
        let measured = (!job.left.load(Ordering::Relaxed)).then(|| {
            self.readers
                .enter(&job.path, Some(job.left.clone()))
                .and_then(|_lease| {
                    if !tally_core::mounts::is_local(&job.path) {
                        return Ok(Measured::default());
                    }
                    guarded(|| folder_size(&job.path, job.limit, &job.left))
                })
                .unwrap_or_default()
        });
        self.size_pending
            .lock()
            .remove(&(job.pane, job.path.clone()));
        if let Some(found) = measured
            && !job.left.load(Ordering::Relaxed)
        {
            self.push(
                job.window,
                Event::FolderSize {
                    path: job.path,
                    found,
                },
            );
        }
    }

    pub fn probe_folders(&self, window: u64, paths: Vec<PathBuf>, remote: HashSet<PathBuf>) {
        self.jobs.enqueue_interactive(
            Busy::on(window),
            Job::Folders {
                window,
                paths,
                remote,
            },
        );
    }

    pub fn start_search(
        &self,
        window: u64,
        pane: u64,
        generation: u64,
        wanted: SearchRequest,
    ) -> SearchControl {
        let SearchRequest {
            root,
            query,
            opts,
            filter,
        } = wanted;
        let control = SearchControl::default();
        self.cancel_search(pane);
        self.searches.lock().insert(pane, (window, control.clone()));
        let services = self.shared();
        let cancel = control.cancel.clone();
        let busy = Busy::on(window);
        std::thread::Builder::new()
            .name("tally-search".into())
            .spawn(move || {
                let _busy = busy.begin();
                let stop = cancel.clone();
                let run = services.clone();
                let failed = catch_unwind(AssertUnwindSafe(move || {
                    let _lease = match run.readers.enter(&root, Some(stop.clone())) {
                        Ok(lease) => lease,
                        Err(error) => {
                            if !stop.load(Ordering::Relaxed) {
                                run.push(
                                    window,
                                    Event::Search {
                                        pane,
                                        generation,
                                        event: SearchEvent::Failed(error),
                                    },
                                );
                            }
                            return;
                        }
                    };
                    if tally_core::nearby::rclone::drive_holding(&root).is_none()
                        && run.run_indexed_pane_search(
                            window,
                            pane,
                            generation,
                            &root,
                            &query,
                            &opts,
                            filter.as_deref(),
                            &stop,
                        )
                    {
                        return;
                    }
                    let mut found = Vec::new();
                    let mut fresh = false;
                    let mut due = Instant::now();
                    let mut told = Instant::now();
                    stream_search(
                        root,
                        query,
                        opts,
                        SearchControl {
                            cancel: stop.clone(),
                        },
                        |event| {
                            let done =
                                matches!(event, SearchEvent::Done { .. } | SearchEvent::Failed(_));
                            let news = match event {
                                SearchEvent::Batch(mut entries) => {
                                    for entry in &entries {
                                        entry.read_details();
                                        entry.mime();
                                    }
                                    entries.retain(|e| filter.as_ref().is_none_or(|f| f.allows(e)));
                                    fresh |= !entries.is_empty();
                                    found.append(&mut entries);
                                    None
                                }
                                SearchEvent::Progress { .. } if told.elapsed() < PROGRESS_EVERY => {
                                    None
                                }
                                other => {
                                    told = Instant::now();
                                    Some(other)
                                }
                            };
                            let started = Instant::now();
                            if fresh && (done || started >= due) {
                                fresh = false;
                                search::sort_hits(&mut found);
                                let entries =
                                    Arc::new(tally_core::listing::Entries::from(found.clone()));
                                let shown = Arrange {
                                    filter: None,
                                    sort: Default::default(),
                                    group: tally_core::entry::GroupKey::None,
                                    ranked: true,
                                }
                                .apply(&entries);
                                run.push(
                                    window,
                                    Event::Found {
                                        pane,
                                        generation,
                                        entries,
                                        shown,
                                    },
                                );
                                due = Instant::now()
                                    + FOUND_EVERY.max(started.elapsed() * FOUND_REST);
                            }
                            if let Some(event) = news {
                                run.push(
                                    window,
                                    Event::Search {
                                        pane,
                                        generation,
                                        event,
                                    },
                                );
                            }
                        },
                    );
                }));
                if failed.is_err() {
                    let was = cancel.swap(true, Ordering::Release);
                    if !was {
                        services.push(
                            window,
                            Event::Search {
                                pane,
                                generation,
                                event: SearchEvent::Failed(PANIC_MESSAGE.to_string()),
                            },
                        );
                    }
                }
            })
            .ok();
        control
    }

    fn search_engine(&self) -> Arc<SearchEngine> {
        self.search_engine
            .get_or_init(|| {
                let rules = SearchRules::from_config(&self.config().search);
                Arc::new(SearchEngine::with_rules(
                    &tally_core::config::cache_dir(),
                    rules,
                ))
            })
            .clone()
    }

    pub fn rebuild_search_index(&self, prewarm_root: Option<PathBuf>) {
        let services = self.shared();
        std::thread::spawn(move || {
            let engine = services.search_engine();
            engine.set_rules(SearchRules::from_config(&services.config().search));
            engine.rebuild();
            if let Some(root) = prewarm_root
                && root != Path::new("/")
                && let Ok(_lease) = services.readers.enter(&root, None)
            {
                engine.prewarm(&root, false);
            }
        });
    }

    pub fn track_open(&self, path: &Path) {
        let services = self.shared();
        let path = path.to_path_buf();
        detached(move || services.search_engine().track_open(&path));
    }

    pub fn track_choice(&self, query: &str, path: &Path) {
        let services = self.shared();
        let query = query.to_owned();
        let path = path.to_path_buf();
        detached(move || services.search_engine().track_choice(&query, &path));
    }

    pub fn rest_palette_indexes(&self) {
        let services = self.shared();
        let opened = self.palettes_opened.load(Ordering::Relaxed);
        self.background(move || {
            std::thread::sleep(SEARCH_INDEX_REST);
            if services.palettes_opened.load(Ordering::Relaxed) == opened
                && let Some(engine) = services.search_engine.get()
            {
                engine.trim_idle();
            }
        });
    }

    pub fn prewarm_palette_index(&self, root: PathBuf) {
        self.palettes_opened.fetch_add(1, Ordering::Relaxed);
        if root == Path::new("/") {
            return;
        }
        let services = self.shared();
        std::thread::spawn(move || {
            if let Ok(_lease) = services.readers.enter(&root, None) {
                services.search_engine().prewarm(&root, false);
            }
        });
    }

    #[expect(clippy::too_many_arguments)]
    fn run_indexed_pane_search(
        &self,
        window: u64,
        pane: u64,
        generation: u64,
        root: &Path,
        query: &str,
        opts: &SearchOptions,
        filter: Option<&crate::state::ChooserFilter>,
        cancel: &AtomicBool,
    ) -> bool {
        let engine = self.search_engine();
        if !engine.is_indexable(root) {
            return false;
        }
        let started = Instant::now();
        engine.query_streaming(
            root,
            root,
            query,
            opts.list.show_hidden,
            opts.max_results,
            cancel,
            |answer| {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                let done = !answer.walking;
                let scanned = answer.indexed;
                let capped = answer.total > opts.max_results;
                let total = answer.hits.len();
                let mut entries = Vec::with_capacity(total);
                for (rank, hit) in answer.hits.iter().enumerate() {
                    let Some(entry) = indexed_entry(root, hit, opts, (total - rank) as u32) else {
                        continue;
                    };
                    entry.read_details();
                    entry.mime();
                    if filter.is_some_and(|f| !f.allows(&entry)) {
                        continue;
                    }
                    entries.push(entry);
                }
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                let wrapped = Arc::new(Entries::from(entries));
                let shown = Arrange {
                    filter: None,
                    sort: Default::default(),
                    group: tally_core::entry::GroupKey::None,
                    ranked: true,
                }
                .apply(&wrapped);
                self.push(
                    window,
                    Event::Found {
                        pane,
                        generation,
                        entries: wrapped,
                        shown,
                    },
                );
                if done {
                    self.push(
                        window,
                        Event::Search {
                            pane,
                            generation,
                            event: SearchEvent::Done {
                                scanned,
                                elapsed: started.elapsed(),
                                capped,
                            },
                        },
                    );
                } else {
                    self.push(
                        window,
                        Event::Search {
                            pane,
                            generation,
                            event: SearchEvent::Progress { scanned },
                        },
                    );
                }
            },
        )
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
        let engine = self.search_engine();
        if !engine.is_indexable(root) {
            return false;
        }
        let near = opts.priority.first().map(PathBuf::as_path).unwrap_or(root);
        let limit = opts.max_results.min(PALETTE_INDEX_LIMIT);
        let started = Instant::now();
        engine.query_streaming(
            root,
            near,
            query,
            opts.list.show_hidden,
            limit,
            cancel,
            |answer| {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                let done = !answer.walking;
                let scanned = answer.indexed;
                let total = answer.hits.len();
                let entries: Vec<_> = answer
                    .hits
                    .iter()
                    .enumerate()
                    .filter_map(|(rank, hit)| indexed_entry(root, hit, opts, (total - rank) as u32))
                    .collect();
                if cancel.load(Ordering::Relaxed) {
                    return;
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
                if done && !cancel.load(Ordering::Relaxed) {
                    self.push(
                        window,
                        Event::PaletteSearch {
                            generation,
                            event: SearchEvent::Done {
                                scanned,
                                elapsed: started.elapsed(),
                                capped: false,
                            },
                        },
                    );
                }
            },
        )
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
        if let Some(previous) = self.palette_searches.lock().insert(window, control.clone()) {
            previous.cancel();
        }
        let services = self.shared();
        let cancel = control.cancel.clone();
        let busy = Busy::on(window);
        std::thread::Builder::new()
            .name("tally-palette-search".into())
            .spawn(move || {
                let _busy = busy.begin();
                let stop = cancel.clone();
                let run = services.clone();
                let failed = catch_unwind(AssertUnwindSafe(move || {
                    let _lease = match run.readers.enter(&root, Some(stop.clone())) {
                        Ok(lease) => lease,
                        Err(error) => {
                            if !stop.load(Ordering::Relaxed) {
                                run.push(
                                    window,
                                    Event::PaletteSearch {
                                        generation,
                                        event: SearchEvent::Failed(error),
                                    },
                                );
                            }
                            return;
                        }
                    };
                    if root != Path::new("/")
                        && run.run_indexed_palette(window, generation, &root, &query, &opts, &stop)
                    {
                        return;
                    }
                    stream_search(
                        root,
                        query,
                        opts,
                        SearchControl {
                            cancel: stop.clone(),
                        },
                        |event| {
                            if !matches!(event, SearchEvent::Progress { .. }) {
                                run.push(window, Event::PaletteSearch { generation, event });
                            }
                        },
                    );
                }));
                if failed.is_err() {
                    let was = cancel.swap(true, Ordering::Release);
                    if !was {
                        services.push(
                            window,
                            Event::PaletteSearch {
                                generation,
                                event: SearchEvent::Failed(PANIC_MESSAGE.to_string()),
                            },
                        );
                    }
                }
            })
            .ok();
    }

    pub fn cancel_palette_search(&self, window: u64) {
        if let Some(control) = self.palette_searches.lock().remove(&window) {
            control.cancel();
        }
    }

    pub fn leave_pane(&self, pane: &crate::state::Pane) {
        self.cancel_search(pane.id);
        self.cancel_listing(pane.id);
        for column in &pane.miller {
            self.cancel_listing(column.id);
        }
    }

    pub fn cancel_search(&self, pane: u64) {
        if let Some((_, control)) = self.searches.lock().remove(&pane) {
            control.cancel();
        }
    }

    #[cfg(test)]
    pub(crate) fn search_control(&self, pane: u64) -> Option<SearchControl> {
        self.searches
            .lock()
            .get(&pane)
            .map(|(_, control)| control.clone())
    }

    #[cfg(test)]
    pub(crate) fn palette_search_control(&self, window: u64) -> Option<SearchControl> {
        self.palette_searches.lock().get(&window).cloned()
    }

    pub fn submit_operation(&self, window: u64, operation: Operation) -> u64 {
        self.submit_with(window, operation, Record::New(Vec::new()))
    }

    pub(crate) fn submit_with(&self, window: u64, operation: Operation, record: Record) -> u64 {
        let pending = self.removals.lock();
        let id = next_id();
        if pending.conflicts(&operation) {
            drop(pending);
            if let Record::Open(journal) = record {
                journal.leave();
            }
            self.reject_operation(
                window,
                id,
                operation,
                "A drive is being removed. Cancel its removal or reconnect it before retrying.",
            );
            return id;
        }
        let operation = Arc::new(operation);
        let control = OpControl::new(
            window,
            Some(operation.clone()),
            operation.affected_roots(&self.volume_roots.read()),
        );
        let rejoined = matches!(record, Record::Running(_));
        control.begun.store(rejoined, Ordering::Release);
        let beside = {
            let mut controls = self.op_controls.lock();
            let beside = operation.small().filter(|paths| {
                !rejoined
                    && !controls.is_empty()
                    && controls.values().all(|other| {
                        let scope = other.scope.as_ref();
                        scope.is_some_and(|scope| paths.iter().all(|path| scope.clear_of(path)))
                    })
            });
            controls.insert(id, control);
            beside
        };
        let work = Work::Files(Box::new(OperationRequest {
            window,
            id,
            operation,
            record,
        }));
        let result = match beside {
            Some(paths) => self.run_beside(work, &paths[0]),
            None => self.operations.send(work),
        };
        drop(pending);
        if let Err(crossbeam_channel::SendError(Work::Files(request))) = result {
            self.op_controls.lock().remove(&id);
            self.reject_operation(
                window,
                id,
                Arc::unwrap_or_clone(request.operation),
                "The file operation worker is unavailable",
            );
        }
        id
    }

    fn run_beside(
        &self,
        work: Work,
        path: &Path,
    ) -> Result<(), crossbeam_channel::SendError<Work>> {
        let services = self.shared();
        let path = path.to_path_buf();
        let (tx, rx) = crossbeam_channel::bounded(1);
        let spawned = std::thread::Builder::new()
            .name("tally-op-beside".into())
            .spawn(move || {
                if let Ok(work) = rx.recv() {
                    let _lease = services.readers.enter(&path, None);
                    services.run_work(jobs::keep_record(work));
                }
            });
        match spawned {
            Ok(_) => tx.send(work),
            Err(_) => self.operations.send(work),
        }
    }

    fn reject_operation(&self, window: u64, id: u64, operation: Operation, reason: &str) {
        self.restore_history(operation);
        let report = OpReport {
            failed: vec![(PathBuf::new(), reason.into())],
            ..Default::default()
        };
        self.push(
            window,
            Event::Op {
                id,
                event: OpEvent::Done {
                    report: Box::new(report),
                },
            },
        );
    }

    fn restore_history(&self, operation: Operation) {
        if let Operation::History { action, direction } = operation {
            let mut history = self.history.lock();
            match direction {
                HistoryDirection::Undo => history.undo.push(action),
                HistoryDirection::Redo => history.redo.push(action),
            }
        }
    }

    pub fn cancel_operation(&self, id: u64) {
        if let Some((cancel, _)) = self.plugin_cancels.lock().get(&id).cloned() {
            cancel.cancel();
            return;
        }
        let Some(control) = self.op_controls.lock().get(&id).cloned() else {
            return;
        };
        control.cancel();
        if control.begun.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(operation) = &control.scope {
            self.restore_history((**operation).clone());
        }
        let report = OpReport {
            cancelled: true,
            ..Default::default()
        };
        self.tell(
            control.window,
            id,
            OpEvent::Done {
                report: Box::new(report),
            },
        );
    }

    pub fn claim_folder(&self, wanted: &Path) -> PathBuf {
        let mut claimed = self.claimed.lock();
        let free = operations::unused_path(wanted, |path| {
            claimed.contains(path) || self.extracting_to(path) || path.symlink_metadata().is_ok()
        });
        claimed.insert(free.clone());
        free
    }

    pub fn release_folder(&self, folder: &Path) {
        self.claimed.lock().remove(folder);
    }

    pub fn plugins(&self) -> parking_lot::RwLockReadGuard<'_, crate::plugins::PluginCatalog> {
        self.plugins.read()
    }

    pub fn bundled(&self) -> Arc<BundledSettings> {
        self.bundled.read().clone()
    }

    fn settle_bundled(&self, store: &PluginStore) {
        *self.bundled.write() = Arc::new(BundledSettings::read(store));
    }

    pub fn plugins_stamp(&self) -> u64 {
        self.plugins_gen.load(Ordering::Acquire)
    }

    pub fn refresh_plugins(&self) {
        let services = self.shared();
        self.background(move || {
            let _io = services.plugins_io.lock();
            let start_gen = services.plugins_gen.load(Ordering::Acquire);
            let fresh = crate::plugins::PluginCatalog::load();
            let drives_changed = {
                let mut current = services.plugins.write();
                let before = services.bundled();
                let errors = std::mem::take(&mut current.runtime_errors);
                if services.plugins_gen.load(Ordering::Acquire) == start_gen {
                    *current = fresh;
                } else {
                    let store = current.store.clone();
                    let store_error = current.store_error.clone();
                    let records = tally_core::plugins::discover(&store);
                    let watched_dirs =
                        crate::plugins::PluginCatalog::compute_watched_dirs(&records);
                    current.records = records;
                    current.watched_dirs = watched_dirs;
                    current.store_error = store_error;
                }
                let ids: HashSet<&str> = current.records.iter().map(|r| r.id.as_str()).collect();
                current.runtime_errors = errors
                    .into_iter()
                    .filter(|(id, _)| ids.contains(id.as_str()))
                    .collect();
                services.plugins_gen.fetch_add(1, Ordering::AcqRel);
                services.settle_bundled(&current.store);
                !services.bundled().drives().eq(before.drives())
            };
            if drives_changed {
                services.refresh_places();
            }
            services.wake();
        });
    }

    pub fn plugins_store_error(&self) -> Option<String> {
        self.plugins.read().store_error.clone()
    }

    pub fn reset_plugins_store(&self) {
        let services = self.shared();
        self.background(move || {
            let _io = services.plugins_io.lock();
            let fresh_store = tally_core::plugins::PluginStore::default();
            if let Err(error) = fresh_store.save() {
                services.report_plugins_save_error(error.to_string());
                return;
            }
            services.plugins_gen.fetch_add(1, Ordering::AcqRel);
            let fresh = crate::plugins::PluginCatalog::load();
            {
                let mut current = services.plugins.write();
                *current = fresh;
                services.settle_bundled(&current.store);
                services.plugins_gen.fetch_add(1, Ordering::AcqRel);
            }
            services.wake();
        });
    }

    #[cfg(test)]
    pub fn reload_plugins_sync(&self) {
        let _io = self.plugins_io.lock();
        let fresh = crate::plugins::PluginCatalog::load();
        let mut current = self.plugins.write();
        let errors = std::mem::take(&mut current.runtime_errors);
        *current = fresh;
        self.settle_bundled(&current.store);
        self.plugins_gen.fetch_add(1, Ordering::AcqRel);
        let ids: HashSet<&str> = current.records.iter().map(|r| r.id.as_str()).collect();
        current.runtime_errors = errors
            .into_iter()
            .filter(|(id, _)| ids.contains(id.as_str()))
            .collect();
    }

    fn save_plugins_store_async(&self) {
        let services = self.shared();
        self.background(move || {
            let _io = services.plugins_io.lock();
            let snapshot = services.plugins.read().store.clone();
            if snapshot.broken {
                return;
            }
            if let Err(error) = snapshot.save() {
                services.report_plugins_save_error(error.to_string());
            }
        });
    }

    fn report_plugins_save_error(&self, message: String) {
        tracing::warn!("saving plugins.toml: {message}");
        let target = self.registry.focused().or_else(|| self.registry.first());
        if let Some(window) = target {
            self.push_followup(window, move |ui, _| {
                crate::actions::error_toast(
                    ui,
                    crate::diagnostics::ErrorReport::new("Could not save plugin settings", message)
                        .target_path(&tally_core::plugins::state_path()),
                );
            });
        }
    }

    pub fn set_plugin_enabled(&self, window: u64, id: &str, enabled: bool) {
        {
            let mut catalog = self.plugins.write();
            if catalog.store.broken {
                return;
            }
            catalog.store.set_enabled(id, enabled);
            for record in &mut catalog.records {
                if record.id == id {
                    record.enabled = enabled;
                }
            }
            catalog.runtime_errors.remove(id);
            self.settle_bundled(&catalog.store);
            self.plugins_gen.fetch_add(1, Ordering::AcqRel);
        }
        self.save_plugins_store_async();
        if let Some(which) = Bundled::from_id(id) {
            self.shared().bundled_switched(window, which, enabled);
        }
        self.wake();
    }

    pub fn set_plugin_setting(
        &self,
        plugin_id: &str,
        key: &str,
        value: tally_core::plugins::SettingValue,
    ) {
        {
            let mut catalog = self.plugins.write();
            if catalog.store.broken {
                return;
            }
            let clamped = catalog
                .record(plugin_id)
                .and_then(|r| r.manifest.as_ref())
                .and_then(|m| m.settings.iter().find(|s| s.key == key))
                .map(|def| def.clamp(Some(&value)))
                .unwrap_or(value);
            catalog.store.set_setting(plugin_id, key, clamped);
            self.settle_bundled(&catalog.store);
            self.plugins_gen.fetch_add(1, Ordering::AcqRel);
        }
        self.save_plugins_store_async();
        self.wake();
    }

    pub fn reset_plugin_settings(
        &self,
        plugin_id: &str,
    ) -> Option<std::collections::BTreeMap<String, tally_core::plugins::SettingValue>> {
        let previous = {
            let mut catalog = self.plugins.write();
            if catalog.store.broken {
                return None;
            }
            let prev = catalog.store.settings.remove(plugin_id)?;
            self.settle_bundled(&catalog.store);
            if prev.is_empty() {
                return None;
            }
            self.plugins_gen.fetch_add(1, Ordering::AcqRel);
            prev
        };
        self.save_plugins_store_async();
        self.wake();
        Some(previous)
    }

    pub fn restore_plugin_settings(
        &self,
        plugin_id: &str,
        values: std::collections::BTreeMap<String, tally_core::plugins::SettingValue>,
    ) {
        {
            let mut catalog = self.plugins.write();
            if catalog.store.broken {
                return;
            }
            let clamped = catalog
                .record(plugin_id)
                .and_then(|r| r.manifest.as_ref())
                .map(|m| m.clamped_settings(Some(&values)))
                .unwrap_or(values);
            catalog.store.settings.insert(plugin_id.to_owned(), clamped);
            self.settle_bundled(&catalog.store);
            self.plugins_gen.fetch_add(1, Ordering::AcqRel);
        }
        self.save_plugins_store_async();
        self.wake();
    }

    pub fn trash_plugin(&self, window: u64, path: PathBuf, id: String, name: String) {
        let services = self.shared();
        self.background(
            move || match tally_core::plugins::trash_plugin_path(&path) {
                Ok(trashed) => {
                    services.history.lock().done(
                        HistoryAction::Trash {
                            items: vec![trashed],
                        },
                        false,
                    );
                    let _io = services.plugins_io.lock();
                    let save_error = {
                        let store_snapshot = {
                            let mut catalog = services.plugins.write();
                            let still_present = catalog
                                .records
                                .iter()
                                .any(|r| r.id == id && r.source.path() != path);
                            if !still_present {
                                catalog.runtime_errors.remove(&id);
                            }
                            catalog.store.clone()
                        };
                        let records = tally_core::plugins::discover(&store_snapshot);
                        let watched_dirs =
                            crate::plugins::PluginCatalog::compute_watched_dirs(&records);
                        {
                            let mut catalog = services.plugins.write();
                            catalog.records = records;
                            catalog.watched_dirs = watched_dirs;
                            services.plugins_gen.fetch_add(1, Ordering::AcqRel);
                        }
                        if store_snapshot.broken {
                            None
                        } else {
                            store_snapshot.save().err()
                        }
                    };
                    let closed_path = path.clone();
                    services.push_followup(window, move |ui, _| {
                        if let Some(state) = ui.settings.as_mut()
                            && state.page == Some(closed_path.clone())
                        {
                            state.page = None;
                        }
                        crate::actions::toast(ui, &format!("Moved “{name}” to Trash"), None);
                        if let Some(error) = save_error {
                            crate::actions::error_toast(
                                ui,
                                crate::diagnostics::ErrorReport::new(
                                    "Could not save plugin settings",
                                    error.to_string(),
                                )
                                .target_path(&tally_core::plugins::state_path()),
                            );
                        }
                    });
                    services.wake();
                }
                Err(error) => {
                    let target = path.clone();
                    services.push_followup(window, move |ui, _| {
                        crate::actions::error_toast(
                            ui,
                            crate::diagnostics::ErrorReport::new(
                                "Could not move plugin to Trash",
                                error.to_string(),
                            )
                            .target_path(&target),
                        );
                    });
                }
            },
        );
    }

    pub fn record_plugin_error(&self, id: &str, message: String) {
        self.plugins
            .write()
            .runtime_errors
            .insert(id.to_owned(), message);
        self.wake();
    }

    pub fn clear_plugin_error(&self, id: &str) {
        if self.plugins.write().runtime_errors.remove(id).is_some() {
            self.wake();
        }
    }

    pub fn register_plugin_cancel(
        &self,
        job_id: u64,
        cancel: tally_core::plugins::CancelHandle,
        cancel_on_quit: bool,
    ) {
        self.plugin_cancels
            .lock()
            .insert(job_id, (cancel, cancel_on_quit));
    }

    pub fn unregister_plugin_cancel(&self, job_id: u64) {
        self.plugin_cancels.lock().remove(&job_id);
    }

    pub fn push_plugin_op(&self, window: u64, id: u64, event: OpEvent) {
        self.push(window, Event::Op { id, event });
    }

    pub fn push_followup(
        &self,
        window: u64,
        followup: impl FnOnce(&mut crate::state::Ui, &mut rune::Tx) + Send + 'static,
    ) {
        self.push(window, Event::Then(Followup(Box::new(followup))));
    }

    fn extracting_to(&self, folder: &Path) -> bool {
        self.op_controls.lock().values().any(|control| {
            matches!(
                control.scope.as_deref(),
                Some(Operation::Extract { dest, named, .. }) if named.is_empty() && dest == folder
            )
        })
    }

    pub fn pause_operation(&self, id: u64, paused: bool) {
        if let Some(control) = self.op_controls.lock().get(&id) {
            control.paused.store(paused, Ordering::Relaxed);
            operations::control_changed();
        }
    }

    pub fn push_command(&self, command: AppCommand) {
        self.commands.lock().push_back(command);
        self.wake();
    }

    pub fn stand_in(&self) -> Option<u64> {
        let closed = self.closed.lock();
        self.wakers
            .lock()
            .keys()
            .filter(|id| !closed.contains(id))
            .min()
            .copied()
    }

    pub fn answers_commands(&self) -> bool {
        self.registry.first().or_else(|| self.stand_in()).is_some()
    }

    pub fn take_commands_for(&self, window: u64) -> Vec<AppCommand> {
        let focused = self.registry.focused();
        let primary = self.registry.first().or_else(|| self.stand_in());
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

    pub fn follow_volumes(&self) {
        static FOLLOWING: std::sync::Once = std::sync::Once::new();
        FOLLOWING.call_once(|| {
            let services = self.shared();
            std::thread::Builder::new()
                .name("tally-volumes".into())
                .spawn(move || {
                    tally_core::mounts::Volumes::follow(|snapshot| {
                        *services.desktop.write() = snapshot;
                        WRITABLE.expire();
                        CHANGEABLE.expire();
                        FREE_SPACE.expire();
                        DEVICE.expire();
                        IS_FOLDER.expire();
                        services.refresh_places();
                        services.find_unfinished();
                    })
                })
                .ok();
        });
    }

    pub fn refresh_places(&self) {
        let _ = self.refresh.try_send(());
    }

    pub fn submit_history(
        &self,
        window: u64,
        direction: HistoryDirection,
    ) -> Result<Option<HistoryStep>, &'static str> {
        if !self.op_controls.lock().is_empty() {
            return Ok(None);
        }
        let mut history = self.history.lock();
        let action = match direction {
            HistoryDirection::Undo => {
                if let Some(what) = history.take_lasting() {
                    return Err(what);
                }
                history.step_back()
            }
            HistoryDirection::Redo => history.redo.pop().map(|action| (action, false)),
        };
        drop(history);
        Ok(action.map(|(action, partial)| {
            let renames = match &action {
                HistoryAction::Rename { pairs } | HistoryAction::Move { pairs, .. } => pairs
                    .iter()
                    .filter(|(from, to)| from.parent() == to.parent())
                    .cloned()
                    .map(|(from, to)| match direction {
                        HistoryDirection::Undo => (to, from),
                        HistoryDirection::Redo => (from, to),
                    })
                    .collect(),
                _ => Vec::new(),
            };
            HistoryStep {
                id: self.submit_operation(window, Operation::History { action, direction }),
                partial,
                renames,
            }
        }))
    }

    fn run_job(&self, job: Job) {
        match job {
            Job::Thumb(job) => {
                let key = job.key;
                let token = job.token;
                let result = guarded(|| {
                    let _lease = self.readers.enter(&key.path, None)?;
                    thumbnails::thumbnail_with_settings(
                        &key.path,
                        key.large,
                        &job.settings,
                        job.settings.policy != ThumbnailPolicy::Local
                            || tally_core::mounts::is_local(&key.path),
                    )
                    .map_err(|e| e.to_string())
                })
                .and_then(|result| result);
                self.jobs.finish_thumb(&key, token);

                self.push(
                    key.window,
                    Event::Thumbnail {
                        settings: job.settings,
                        stamp: job.stamp,
                        path: key.path,
                        large: key.large,
                        result,
                    },
                );
            }
            Job::Media { window, path } => {
                let info = self
                    .readers
                    .enter(&path, None)
                    .and_then(|_lease| guarded(|| thumbnails::media_info(&path)))
                    .unwrap_or_default();
                self.push(window, Event::Media { path, info });
            }
            Job::Member(job) => {
                let result = guarded(|| {
                    let _lease = self.readers.enter(&job.location.source, None)?;
                    archive::extract_member_to_temp(
                        &job.location,
                        &job.name,
                        job.password.as_deref(),
                    )
                    .map_err(|e| e.to_string())
                })
                .and_then(|result| result);
                self.member_pending.lock().remove(&(
                    job.window,
                    job.location.source.clone(),
                    job.location.inner.clone(),
                    job.name.clone(),
                ));
                self.push(
                    job.window,
                    Event::Member {
                        location: job.location,
                        name: job.name,
                        result,
                    },
                );
            }
            Job::Folders {
                window,
                paths,
                remote,
            } => {
                let (folders, skipped) = guarded(|| crate::tabs::dropped_folders(&paths, &remote))
                    .unwrap_or_else(|_| (Vec::new(), paths.len()));
                self.push(window, Event::FoldersProbed { folders, skipped });
            }
        }
    }

    fn execute_operation(&self, window: u64, id: u64, operation: Operation, record: Record) {
        let control = self
            .op_controls
            .lock()
            .get(&id)
            .cloned()
            .unwrap_or_else(|| OpControl::new(window, None, Arc::default()));
        let settled =
            !matches!(record, Record::Running(_)) && control.begun.swap(true, Ordering::AcqRel);
        let services = self.shared();
        let tx_progress = {
            let services = services.clone();
            let told = Mutex::new(None::<Instant>);
            Arc::new(move |progress: Progress| {
                let window = {
                    let controls = services.op_controls.lock();
                    let window = controls.get(&id).map_or(window, |control| control.window);
                    enqueue_progress(
                        services.inboxes.lock().entry(window).or_default(),
                        id,
                        progress,
                    );
                    window
                };
                let mut told = told.lock();
                if told.is_none_or(|at| at.elapsed() >= PROGRESS_EVERY) {
                    *told = Some(Instant::now());
                    drop(told);
                    services.wake_window(window);
                }
            })
        };
        let tx_conflict = {
            let services = services.clone();
            let control = control.clone();
            Arc::new(move |conflict: &Conflict| {
                if let Some(choice) = control.standing(conflict.is_dir) {
                    return choice;
                }
                let (tx, rx) = unbounded();
                services.tell(
                    window,
                    id,
                    OpEvent::Conflict {
                        conflict: conflict.clone(),
                        reply: tx,
                    },
                );
                control.answer(&rx)
            })
        };
        let (journal, running) = match record {
            Record::Open(journal) => (Some(*journal), None),
            Record::Running(running) => (None, Some(running)),
            Record::New(_) => (None, None),
        };
        let mut ctx = OpContext {
            journal,
            cancel: control.cancel.clone(),
            paused: control.paused.clone(),
            suspended: control.suspended.clone(),
            progress: Some(tx_progress),
            conflict: Some(tx_conflict),
            replace_all: control.replace_all.clone(),
            ..OpContext::default()
        };
        if running.is_none() && !ctx.wait_here() {
            let report = OpReport {
                cancelled: ctx.cancelled(),
                suspended: !ctx.cancelled(),
                ..Default::default()
            };
            if let Some(journal) = ctx.journal {
                journal.conclude(&operation, &report, false);
            }
            if settled {
                self.op_controls.lock().remove(&id);
                self.wake_window(control.window);
            } else {
                self.restore_history(operation);
                self.finish_operation(window, id, report);
            }
            return;
        }
        self.tell(
            window,
            id,
            OpEvent::Started {
                items: operation.items(),
                destination: operation.destination().map(Path::to_owned),
            },
        );
        let started = || {
            control.apart.store(true, Ordering::Release);
            self.wake_window(window);
        };
        let report = match running {
            Some(running) => {
                let report = tally_core::background::attach(&running, &ctx, started);
                self.joined.lock().remove(&running.line);
                let Some(report) = report else {
                    self.op_controls.lock().remove(&id);
                    self.tell(window, id, OpEvent::Gone);
                    self.find_unfinished();
                    return;
                };
                report
            }
            None => tally_core::background::run(&operation, &mut ctx, started)
                .unwrap_or_else(|| operation.perform(&ctx)),
        };
        if let Some(action) = operation.undoable(&report) {
            self.history.lock().done(action, report.replaced > 0);
        } else if let Some(what) = operation.lasting(&report) {
            self.history.lock().last(what);
        }
        if report.locked
            && let Operation::Extract {
                archive,
                members,
                named,
                dest,
                password,
            } = &operation
        {
            self.tell(
                window,
                id,
                OpEvent::Password {
                    archive: archive.clone(),
                    members: members.clone(),
                    named: named.clone(),
                    dest: dest.clone(),
                    wrong: password.is_some(),
                },
            );
        }
        if let Some(journal) = ctx.journal.take() {
            journal.conclude(&operation, &report, self.away.load(Ordering::Acquire));
        }
        let relocated = operation.relocated(&report);
        if !relocated.is_empty()
            && let Err(error) = tally_core::xdg::edit_bookmarks(|bookmarks| {
                tally_core::xdg::follow_moves(bookmarks, relocated)
            })
        {
            tracing::warn!("{error:#}");
        }
        if !relocated.is_empty() {
            if self.state.lock().follow_moves(relocated) {
                self.save_state();
            }
            if let Err(error) = tally_core::recent::follow_moves(relocated) {
                tracing::warn!("{error:#}");
            }
        }
        if let Operation::History { action, direction } = operation {
            let undo = direction == HistoryDirection::Undo;
            let before = action.clone();
            let (done, retry) = action.reconciled(undo, &report);
            let mut h = self.history.lock();
            if let Some(done) = &done {
                let waiting = if undo { &mut h.undo } else { &mut h.redo };
                HistoryAction::follow_trash(waiting, &before, done, undo);
            }
            let moved_on = done.is_some() || report.cancelled || report.suspended;
            if undo {
                h.redo.extend(done);
            } else {
                h.undo.extend(done);
            }
            match retry {
                Some(action) => h.retry(direction, action, moved_on),
                None => h.stuck = None,
            }
        }
        let stopped = control.apart.load(Ordering::Acquire) && !report.failed.is_empty();
        self.finish_operation(window, id, report);
        if stopped {
            self.find_unfinished();
        }
    }

    fn finish_operation(&self, window: u64, id: u64, report: OpReport) {
        let mut removals = self.removals.lock();
        let mut controls = self.op_controls.lock();
        let control = controls.remove(&id);
        let window = control.as_ref().map_or(window, |control| control.window);
        if !report.ok() {
            let scope = control.and_then(|control| control.scope);
            removals.block(id, scope.as_deref(), &report.operation);
        }
        drop(removals);
        if let Some(engine) = self.search_engine.get() {
            let mut changed = Vec::new();
            changed.extend(report.created.iter().cloned());
            for (from, to) in &report.completed {
                changed.push(from.clone());
                changed.push(to.clone());
            }
            for (from, to) in &report.moved {
                changed.push(from.clone());
                changed.push(to.clone());
            }
            for (_, to) in &report.copied {
                changed.push(to.clone());
            }
            for item in &report.trashed {
                changed.push(item.original_path.clone());
                changed.push(item.trashed_path.clone());
            }
            for item in &report.restored {
                changed.push(item.original.clone());
                changed.push(item.target.clone());
            }
            if !changed.is_empty() {
                engine.patch_paths(&changed);
            }
        }
        self.push(
            window,
            Event::Op {
                id,
                event: OpEvent::Done {
                    report: Box::new(report),
                },
            },
        );
    }
}

fn enqueue_progress(inbox: &mut VecDeque<Event>, id: u64, progress: Progress) {
    if let Some(Event::Op {
        id: job,
        event: OpEvent::Progress(previous),
    }) = inbox.back_mut()
        && *job == id
    {
        *previous = progress.after(std::mem::take(previous));
        return;
    }
    inbox.push_back(Event::Op {
        id,
        event: OpEvent::Progress(progress),
    });
}

fn available_parallelism() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
}

fn folder_size(path: &Path, limit: u64, cancel: &AtomicBool) -> Measured {
    let total = AtomicU64::new(0);
    let items = AtomicU64::new(0);
    let partial = AtomicBool::new(false);
    let cancelled = AtomicBool::new(false);
    let root_error = AtomicBool::new(false);
    let mut builder = ignore::WalkBuilder::new(path);
    builder
        .hidden(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .ignore(false)
        .parents(false)
        .follow_links(false);
    builder.build_parallel().run(|| {
        Box::new(|result| {
            if cancel.load(Ordering::Acquire) {
                cancelled.store(true, Ordering::Release);
                return ignore::WalkState::Quit;
            }
            let entry = match result {
                Ok(entry) => entry,
                Err(error) => {
                    if error.depth() == Some(0) {
                        root_error.store(true, Ordering::Release);
                        return ignore::WalkState::Quit;
                    }
                    partial.store(true, Ordering::Release);
                    return ignore::WalkState::Continue;
                }
            };
            if entry.depth() == 0 {
                return ignore::WalkState::Continue;
            }
            let slot = items.fetch_add(1, Ordering::Relaxed) + 1;
            if limit > 0 && slot > limit {
                return ignore::WalkState::Quit;
            }
            if let Ok(meta) = entry.path().symlink_metadata()
                && meta.is_file()
            {
                total.fetch_add(meta.len(), Ordering::Relaxed);
            }
            if limit > 0 && slot == limit {
                partial.store(true, Ordering::Release);
                return ignore::WalkState::Quit;
            }
            ignore::WalkState::Continue
        })
    });
    if cancelled.load(Ordering::Acquire) || root_error.load(Ordering::Acquire) {
        return Measured::default();
    }
    let count = items.load(Ordering::Acquire);
    let count = if limit > 0 { count.min(limit) } else { count };
    Measured {
        partial: partial.load(Ordering::Acquire),
        ..Measured::whole(total.load(Ordering::Acquire), count)
    }
}

#[cfg(test)]
mod operation_order;

#[cfg(test)]
mod tests {
    use super::*;

    fn restore(entries: &[tally_core::Entry]) -> Operation {
        Operation::Restore {
            items: entries.iter().map(Into::into).collect(),
        }
    }

    #[test]
    fn undo_stops_once_at_a_change_that_cannot_be_undone() {
        let step = |name: &str| HistoryAction::CreateDir {
            paths: vec![name.into()],
        };
        let mut history = History::default();
        history.undo.push(step("older"));
        history.last("Deleting");
        history.last("Replacing files");
        history.undo.push(step("newer"));
        assert_eq!(history.take_lasting(), None);
        history.undo.pop();
        assert_eq!(history.take_lasting(), Some("Replacing files"));
        assert_eq!(history.take_lasting(), None);
        assert_eq!(history.undo.len(), 1);
    }

    #[test]
    fn restore_rejects_reused_paths_and_honors_cancellation_before_access() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("item");
        std::fs::write(&file, b"first").unwrap();
        let entry = tally_core::Entry::from_path(&file, false);
        std::fs::rename(&file, dir.path().join("old")).unwrap();
        std::fs::write(&file, b"replacement").unwrap();
        let ctx = OpContext::default();
        let report = restore(std::slice::from_ref(&entry)).perform(&ctx);
        assert!(report.failed[0].1.contains("selected item has changed"));
        assert_eq!(std::fs::read(&file).unwrap(), b"replacement");
        ctx.cancel.store(true, Ordering::Release);
        let report = restore(&[entry]).perform(&ctx);
        assert!(report.cancelled && report.failed.is_empty());
    }

    #[test]
    fn closing_a_window_during_a_conflict_cancels_and_reports_to_an_open_window() {
        let services = Services::global();
        let closed = services.registry.next_id() + 1_000_000;
        let open = closed + 1;
        services.registry.upsert(WindowInfo {
            id: open,
            title: String::new(),
            definition: WindowDef::default(),
            active_location: String::new(),
            active_pane: String::new(),
            focused: false,
        });
        services.registry.upsert(WindowInfo {
            id: closed,
            title: String::new(),
            definition: WindowDef::default(),
            active_location: String::new(),
            active_pane: String::new(),
            focused: false,
        });
        let dir = tempfile::tempdir().unwrap();
        let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
        std::fs::create_dir(&src).unwrap();
        std::fs::create_dir(&dst).unwrap();
        std::fs::write(src.join("note"), "new").unwrap();
        std::fs::write(dst.join("note"), "kept").unwrap();
        let id = services.submit_operation(
            closed,
            Operation::Copy {
                paths: vec![src.join("note")],
                dest: dst.clone(),
            },
        );
        let wait = |window: u64, done: bool| {
            let mut found = None;
            crate::patience::wait("the job", || {
                found = services.drain(window).into_iter().find(|e| match e {
                    Event::Op { id: job, event } if *job == id => {
                        matches!(event, OpEvent::Done { .. }) == done
                            && (done || matches!(event, OpEvent::Conflict { .. }))
                    }
                    _ => false,
                });
                found.is_some()
            });
            found.unwrap()
        };
        let conflict = wait(closed, false);

        services.registry.focus(open);
        services.registry.remove(closed);
        services.detach(closed);

        let Event::Op {
            event: OpEvent::Done { report },
            ..
        } = wait(open, true)
        else {
            unreachable!()
        };
        drop(conflict);
        services.registry.remove(open);
        assert!(report.cancelled, "{report:?}");
        assert!(report.copied.is_empty());
        assert_eq!(std::fs::read(dst.join("note")).unwrap(), b"kept");
    }

    #[test]
    fn a_job_finishing_after_the_last_browser_closed_leaves_no_inbox() {
        crate::isolated_test::run(
            "services::tests::a_job_finishing_after_the_last_browser_closed_leaves_no_inbox",
            || {
                let services = Services::global();
                let closed = services.registry.next_id();
                let picker = services.registry.next_id();
                services.attach(picker, Arc::new(|| {}));
                services.detach(closed);
                services.push(
                    closed,
                    Event::Op {
                        id: 1,
                        event: OpEvent::Done {
                            report: Default::default(),
                        },
                    },
                );
                assert!(!services.inbox_open(closed));
                assert!(!services.inbox_open(picker));
            },
        );
    }

    #[test]
    fn single_step_operations_need_no_helper_process() {
        crate::isolated_test::run(
            "services::tests::single_step_operations_need_no_helper_process",
            || {
                tally_core::worker::enable("/bin/false");
                let services = Services::global();
                let window = services.registry.next_id();
                services.attach(window, Arc::new(|| {}));
                let finish = |operation: Operation, cancelled: bool| {
                    let id = next_id();
                    let control = OpControl::new(window, None, Arc::default());
                    control.cancel.store(cancelled, Ordering::Release);
                    services.op_controls.lock().insert(id, control);
                    let journal = tally_core::journal::Journal::begin(&operation).unwrap();
                    let record = Record::Open(Box::new(journal));
                    services.execute_operation(window, id, operation, record);
                    let records = std::fs::read_dir(tally_core::journal::folder()).unwrap();
                    assert_eq!(records.count(), 0);
                    assert!(!services.working());
                    services
                        .drain(window)
                        .into_iter()
                        .find_map(|event| match event {
                            Event::Op {
                                event: OpEvent::Done { report },
                                ..
                            } => Some(*report),
                            _ => None,
                        })
                        .unwrap()
                };
                let dir = tempfile::tempdir().unwrap();
                let parent = dir.path().to_owned();
                let [folder, note, renamed, link] =
                    ["folder", "note", "renamed", "link"].map(|name| parent.join(name));
                let new_folder = Operation::CreateDir {
                    parent: parent.clone(),
                    name: "folder".into(),
                };

                let report = finish(new_folder.clone(), true);
                assert!(report.cancelled && !folder.exists());
                assert!(services.history.lock().undo.is_empty());

                for operation in [
                    new_folder.clone(),
                    Operation::CreateFile {
                        parent: parent.clone(),
                        name: "note".into(),
                        contents: Arc::from(&b"text"[..]),
                        mode: operations::new_file_mode(),
                    },
                    Operation::CreateLink {
                        target: note.clone(),
                        link: link.clone(),
                        hard: false,
                    },
                    Operation::Rename {
                        path: note.clone(),
                        name: "renamed".into(),
                    },
                    Operation::BatchRename {
                        pairs: vec![(renamed.clone(), note.clone())],
                    },
                ] {
                    let report = finish(operation, false);
                    assert!(report.ok(), "{:?}", report.failed);
                }
                assert!(folder.is_dir());
                assert_eq!(std::fs::read(&link).unwrap(), b"text");

                let entry = tally_core::Entry::from_path(&note, false);
                let report = finish(
                    Operation::Chmod {
                        target: operations::DeleteTarget::selected(&entry),
                        seen: entry.mode,
                        mode: 0o600,
                    },
                    false,
                );
                assert!(report.ok(), "{:?}", report.failed);
                assert_eq!(report.access[0].after.mode & 0o777, 0o600);
                assert_eq!(services.history.lock().undo.len(), 6);

                let report = finish(new_folder, false);
                assert_eq!(report.failed[0].0, folder);
                let report = finish(
                    Operation::Rename {
                        path: note.clone(),
                        name: "folder".into(),
                    },
                    false,
                );
                assert_eq!(report.failed[0].0, note);
                assert_eq!(std::fs::read(&note).unwrap(), b"text");
                assert_eq!(services.history.lock().undo.len(), 6);
            },
        );
    }

    #[test]
    fn restore_reports_the_renamed_path_and_each_failure() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Trash");
        std::fs::create_dir_all(root.join("files")).unwrap();
        std::fs::create_dir_all(root.join("info")).unwrap();
        let note = dir.path().join("note.txt");
        let other = dir.path().join("other.txt");
        std::fs::write(&note, b"old").unwrap();
        std::fs::write(&other, b"other").unwrap();
        let first = trash::trash_one_at(&note, &root).unwrap();
        let second = trash::trash_one_at(&other, &root).unwrap();
        std::fs::write(&note, b"new").unwrap();
        let entries: Vec<_> = [&first, &second]
            .iter()
            .map(|item| tally_core::Entry::from_path(&item.trashed_path, false))
            .collect();
        std::fs::remove_file(&second.info_path).unwrap();
        let renamed = tally_core::operations::unique_path(&note);

        let operation = restore(&entries);
        let report = operation.perform(&OpContext::default());
        let Some(HistoryAction::Restore { items }) = operation.undoable(&report) else {
            panic!("nothing to undo");
        };

        assert_eq!(
            report.restored,
            vec![trash::Restored {
                original: note.clone(),
                target: renamed.clone(),
            }]
        );
        assert_eq!(report.created, vec![renamed.clone()]);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].0, second.trashed_path);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].original_path, renamed);
        assert_eq!(std::fs::read(&note).unwrap(), b"new");
        assert_eq!(std::fs::read(&renamed).unwrap(), b"old");
    }

    #[test]
    fn progress_bursts_preserve_the_latest_sample_and_operation_boundaries() {
        let mut events = VecDeque::new();
        for done_bytes in 0..5000 {
            enqueue_progress(
                &mut events,
                1,
                Progress {
                    done_bytes,
                    ..Default::default()
                },
            );
        }
        enqueue_progress(&mut events, 2, Progress::default());
        assert_eq!(events.len(), 2);
        assert!(
            matches!(events.front(), Some(Event::Op { id: 1, event: OpEvent::Progress(p) }) if p.done_bytes == 4999)
        );
    }

    #[test]
    fn cancelling_a_conflict_does_not_wait_for_a_dialog() {
        let (_sender, receiver) = unbounded();
        let control = OpControl::new(1, None, Arc::default());
        control.cancel();
        assert_eq!(control.answer(&receiver), ConflictChoice::Skip);
    }

    const CROWD: usize = 2000;

    struct Asking {
        ui: crate::state::Ui,
        window: u64,
        waiting: VecDeque<(u64, OpEvent)>,
        from: PathBuf,
        to: PathBuf,
        _dir: tempfile::TempDir,
    }

    impl Asking {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let (from, to) = (dir.path().join("from"), dir.path().join("to"));
            std::fs::create_dir_all(&from).unwrap();
            std::fs::create_dir_all(&to).unwrap();
            let ui = crate::state::Ui::new(None, None);
            Self {
                window: ui.id,
                waiting: VecDeque::new(),
                ui,
                from,
                to,
                _dir: dir,
            }
        }

        fn file(&self, name: &str) -> PathBuf {
            std::fs::write(self.from.join(name), "new").unwrap();
            std::fs::write(self.to.join(name), "old").unwrap();
            self.from.join(name)
        }

        fn folder(&self, name: &str) -> PathBuf {
            std::fs::create_dir(self.from.join(name)).unwrap();
            std::fs::create_dir(self.to.join(name)).unwrap();
            std::fs::write(self.from.join(name).join("inside"), "new").unwrap();
            self.from.join(name)
        }

        fn copy(&self, paths: Vec<PathBuf>) -> u64 {
            let dest = self.to.clone();
            self.ui
                .services
                .submit_operation(self.window, Operation::Copy { paths, dest })
        }

        fn next(&mut self) -> (u64, OpEvent) {
            crate::patience::wait("the job", || {
                self.waiting
                    .extend(
                        self.ui
                            .services
                            .drain(self.window)
                            .into_iter()
                            .filter_map(|event| match event {
                                Event::Op { id, event }
                                    if matches!(
                                        event,
                                        OpEvent::Conflict { .. } | OpEvent::Done { .. }
                                    ) =>
                                {
                                    Some((id, event))
                                }
                                _ => None,
                            }),
                    );
                !self.waiting.is_empty()
            });
            self.waiting.pop_front().unwrap()
        }

        fn answer(&mut self, question: Question, choice: ConflictChoice, apply_to_all: bool) {
            self.ui.dialog = Some(crate::state::Dialog::Conflict {
                conflict: question.1.clone(),
                apply_to_all,
            });
            self.ui.conflicts.push(question);
            crate::actions::resolve_conflict(&mut self.ui, choice);
        }

        fn run(
            &mut self,
            job: u64,
            apply_to_all: bool,
            pick: impl Fn(&Conflict) -> ConflictChoice,
        ) -> (Vec<bool>, OpReport) {
            let mut asked = Vec::new();
            loop {
                match self.next() {
                    (id, OpEvent::Conflict { conflict, reply }) => {
                        assert_eq!(id, job);
                        asked.push(conflict.is_dir);
                        let choice = pick(&conflict);
                        self.answer((id, conflict, reply, false), choice, apply_to_all);
                    }
                    (id, OpEvent::Done { report }) if id == job => return (asked, *report),
                    _ => {}
                }
            }
        }

        fn holds(&self, name: &str) -> String {
            std::fs::read_to_string(self.to.join(name)).unwrap()
        }
    }

    #[test]
    fn skipping_all_asks_once_for_a_crowd_of_files() {
        crate::isolated_test::run(
            "services::tests::skipping_all_asks_once_for_a_crowd_of_files",
            || {
                let mut asking = Asking::new();
                let names: Vec<String> = (0..CROWD).map(|i| format!("{i:05}")).collect();
                let job = asking.copy(names.iter().map(|name| asking.file(name)).collect());
                let (asked, report) = asking.run(job, true, |_| ConflictChoice::Skip);
                assert_eq!(asked, [false]);
                assert!(report.ok() && report.created.is_empty());
                assert!(names.iter().all(|name| asking.holds(name) == "old"));
            },
        );
    }

    #[test]
    fn an_answer_for_all_stays_with_its_kind() {
        crate::isolated_test::run(
            "services::tests::an_answer_for_all_stays_with_its_kind",
            || {
                for folders_first in [false, true] {
                    let mut asking = Asking::new();
                    let files = [asking.file("a"), asking.file("b")];
                    let folders = [asking.folder("c"), asking.folder("d")];
                    let paths = if folders_first {
                        [folders, files].concat()
                    } else {
                        [files, folders].concat()
                    };
                    let job = asking.copy(paths);
                    let (asked, report) = asking.run(job, true, |conflict| {
                        if conflict.is_dir {
                            ConflictChoice::Merge
                        } else {
                            ConflictChoice::Replace
                        }
                    });
                    assert_eq!(asked, [folders_first, !folders_first]);
                    assert!(report.ok(), "{:?}", report.failed);
                    for name in ["a", "b", "c/inside", "d/inside"] {
                        assert_eq!(asking.holds(name), "new");
                    }
                }
            },
        );
    }

    #[test]
    fn skip_and_keep_both_for_all_cover_files_and_folders() {
        crate::isolated_test::run(
            "services::tests::skip_and_keep_both_for_all_cover_files_and_folders",
            || {
                for choice in [ConflictChoice::Skip, ConflictChoice::KeepBoth] {
                    let mut asking = Asking::new();
                    let paths = vec![asking.file("a"), asking.folder("c"), asking.file("b")];
                    let job = asking.copy(paths);
                    let (asked, report) = asking.run(job, true, |_| choice);
                    assert_eq!(asked.len(), 1);
                    assert!(report.ok(), "{:?}", report.failed);
                    assert_eq!(asking.holds("a"), "old");
                    let kept = if choice == ConflictChoice::KeepBoth {
                        3
                    } else {
                        0
                    };
                    assert_eq!(report.created.len(), kept);
                }
            },
        );
    }

    #[test]
    fn a_single_answer_is_asked_again_and_cancel_still_stops() {
        crate::isolated_test::run(
            "services::tests::a_single_answer_is_asked_again_and_cancel_still_stops",
            || {
                let mut asking = Asking::new();
                let names = ["a", "b", "c"];
                let paths: Vec<_> = names.iter().map(|name| asking.file(name)).collect();
                let job = asking.copy(paths.clone());
                let (asked, report) = asking.run(job, false, |_| ConflictChoice::Skip);
                assert_eq!(asked.len(), names.len());
                assert!(!report.cancelled);

                let job = asking.copy(paths);
                let (id, OpEvent::Conflict { .. }) = asking.next() else {
                    panic!("nothing was asked");
                };
                assert_eq!(id, job);
                asking.ui.services.cancel_operation(job);
                let (_, OpEvent::Done { report }) = asking.next() else {
                    panic!("a cancelled job asked again");
                };
                assert!(report.cancelled);
                assert!(names.iter().all(|name| asking.holds(name) == "old"));
            },
        );
    }

    #[test]
    fn replacing_all_in_one_job_leaves_the_next_job_to_ask() {
        crate::isolated_test::run(
            "services::tests::replacing_all_in_one_job_leaves_the_next_job_to_ask",
            || {
                let mut asking = Asking::new();
                let first = asking.copy(vec![asking.file("a"), asking.file("b")]);
                let second = asking.copy(vec![asking.file("c"), asking.file("d")]);
                let (asked, _) = asking.run(first, true, |_| ConflictChoice::Replace);
                assert_eq!(asked.len(), 1);
                let (asked, _) = asking.run(second, false, |_| ConflictChoice::Skip);
                assert_eq!(asked.len(), 2);
                assert_eq!(
                    (asking.holds("a"), asking.holds("b")),
                    ("new".into(), "new".into())
                );
                assert_eq!(
                    (asking.holds("c"), asking.holds("d")),
                    ("old".into(), "old".into())
                );
            },
        );
    }

    #[test]
    fn an_answer_for_all_holds_after_the_job_changes_windows() {
        crate::isolated_test::run(
            "services::tests::an_answer_for_all_holds_after_the_job_changes_windows",
            || {
                let mut asking = Asking::new();
                let job = asking.copy(vec![asking.file("a"), asking.file("b")]);
                let (id, OpEvent::Conflict { conflict, reply }) = asking.next() else {
                    panic!("nothing was asked");
                };
                let other = crate::state::Ui::new(None, None);
                let (from, to) = (asking.window, other.id);
                asking.ui.services.hand_over(
                    from,
                    to,
                    Vec::new(),
                    vec![(id, conflict, reply, false)],
                );
                asking.window = to;
                let (asked, report) = asking.run(job, true, |_| ConflictChoice::Replace);
                assert_eq!(asked.len(), 1);
                assert!(report.ok(), "{:?}", report.failed);
                assert_eq!(asking.holds("b"), "new");
            },
        );
    }

    #[test]
    fn a_standing_answer_gives_way_to_cancel_and_quit() {
        let control = OpControl::new(1, None, Arc::default());
        assert_eq!(control.standing(false), None);
        control.remember(ConflictChoice::Replace);
        assert_eq!(control.standing(false), Some(ConflictChoice::Replace));
        assert_eq!(control.standing(true), None);
        control.cancel();
        assert_eq!(control.standing(false), Some(ConflictChoice::Skip));

        let control = OpControl::new(1, None, Arc::default());
        control.remember(ConflictChoice::Merge);
        assert_eq!(control.standing(false), None);
        control.suspended.store(true, Ordering::Release);
        assert_eq!(control.standing(true), Some(ConflictChoice::Skip));
        assert!(!control.cancel.load(Ordering::Acquire));
    }

    #[test]
    fn a_queued_job_is_cancelled_while_the_one_ahead_waits() {
        crate::isolated_test::run(
            "services::tests::a_queued_job_is_cancelled_while_the_one_ahead_waits",
            || {
                let dir = tempfile::tempdir().unwrap();
                let (from, to) = (dir.path().join("from"), dir.path().join("to"));
                std::fs::create_dir_all(&from).unwrap();
                std::fs::create_dir_all(&to).unwrap();
                for name in ["a", "b"] {
                    std::fs::write(from.join(name), name).unwrap();
                }
                std::fs::write(to.join("a"), "kept").unwrap();
                let ui = crate::state::Ui::new(None, None);
                let services = ui.services.clone();
                let copy = |name: &str| Operation::Copy {
                    paths: vec![from.join(name)],
                    dest: to.clone(),
                };
                let mut seen = Vec::new();
                let mut until = |done: &dyn Fn(u64, &OpEvent) -> bool| {
                    crate::patience::wait("the job", || {
                        seen.extend(services.drain(ui.id).into_iter().filter_map(
                            |event| match event {
                                Event::Op { id, event } => Some((id, event)),
                                _ => None,
                            },
                        ));
                        seen.iter().any(|(id, event)| done(*id, event))
                    });
                };
                let ahead = services.submit_operation(ui.id, copy("a"));
                until(&|id, event| id == ahead && matches!(event, OpEvent::Conflict { .. }));
                let queued = services.submit_operation(ui.id, copy("b"));
                services.cancel_operation(queued);
                until(&|id, event| {
                    id == queued && matches!(event, OpEvent::Done { report } if report.cancelled)
                });
                services.cancel_operation(ahead);
                until(&|id, event| id == ahead && matches!(event, OpEvent::Done { .. }));
                crate::patience::wait("the queue", || !services.working());
                assert!(!to.join("b").exists());
                assert_eq!(std::fs::read(to.join("a")).unwrap(), b"kept");
                seen.extend(
                    services
                        .drain(ui.id)
                        .into_iter()
                        .filter_map(|event| match event {
                            Event::Op { id, event } => Some((id, event)),
                            _ => None,
                        }),
                );
                let ends = seen
                    .iter()
                    .filter(|(id, event)| *id == queued && matches!(event, OpEvent::Done { .. }));
                assert_eq!(ends.count(), 1);
            },
        );
    }

    #[test]
    fn a_busy_queue_keeps_every_active_job() {
        let mut jobs: Vec<_> = (0..16)
            .map(|id| JobView {
                id,
                running: true,
                ..Default::default()
            })
            .collect();
        jobs[3].running = false;
        crate::actions::trim_jobs(&mut jobs);
        assert_eq!(jobs.len(), 15);
        assert!(jobs.iter().all(|job| job.running));
    }

    #[test]
    fn a_panicking_job_reports_instead_of_unwinding() {
        let failed: Result<u32, String> = guarded(|| panic!("decoder blew up"));
        assert_eq!(failed.unwrap_err(), PANIC_MESSAGE);
        assert_eq!(guarded(|| 7).unwrap(), 7);
    }

    #[test]
    fn chooser_closed_before_it_opens_never_claims_a_window() {
        let links = ChooserLinks::default();
        assert_eq!(links.close(4), None);
        assert!(!links.claim(4, 40));
        assert!(!links.is_open());
        assert!(links.claim(5, 50));
        assert!(links.is_open());
    }

    #[test]
    fn rapid_discard_bursts_drop_every_value() {
        struct Counted(Arc<std::sync::atomic::AtomicUsize>);
        impl Drop for Counted {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for _ in 0..2_000 {
            discard(Counted(count.clone()));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while count.load(Ordering::SeqCst) < 2_000 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(count.load(Ordering::SeqCst), 2_000);
    }

    #[test]
    fn registry_reuses_unchanged_selections_and_refreshes_changed_ones() {
        let registry = Registry::new();
        let selection = crate::selection::Selection::from_iter([PathBuf::from("/one")]);
        let tab = tally_core::agent::TabDef {
            panes: vec![tally_core::agent::PaneDef {
                location: "/".into(),
                ..Default::default()
            }],
            active_pane: 0,
            split: None,
        };
        let info = WindowInfo {
            id: 9,
            title: String::new(),
            definition: WindowDef {
                tabs: vec![tab],
                ..Default::default()
            },
            active_location: String::new(),
            active_pane: String::new(),
            focused: false,
        };
        let revision = selection.revision();
        assert!(registry.show(info.clone(), &[vec![(revision, &selection)]]));
        assert!(!registry.show(info.clone(), &[vec![(revision, &selection)]]));
        assert_eq!(
            registry.get(9).unwrap().definition.tabs[0].panes[0].selection,
            vec!["/one"]
        );
        let changed = crate::selection::Selection::from_iter([PathBuf::from("/two")]);
        assert!(!registry.show(info, &[vec![(changed.revision(), &changed)]]));
        assert_eq!(
            registry.get(9).unwrap().definition.tabs[0].panes[0].selection,
            vec!["/two"]
        );
    }

    #[test]
    fn chooser_close_reaches_its_window_until_released() {
        let links = ChooserLinks::default();
        assert!(links.claim(6, 60));
        assert_eq!(links.close(6), Some(60));
        assert!(links.is_open());
        links.release(6);
        assert!(!links.is_open());
        assert_eq!(links.close(6), None);
        assert!(!links.claim(6, 60));
    }

    #[test]
    fn interactive_jobs_jump_ahead_of_queued_thumbs_in_fifo_order() {
        let queue = JobQueue::new();
        let settings = Thumbnails::default();
        for i in 0..500usize {
            assert!(queue.enqueue_thumb(
                1,
                Some(10),
                PathBuf::from(format!("/tmp/t_{i:04}.jpg")),
                false,
                &settings,
                (0, None),
            ));
        }
        for i in 0..3usize {
            queue.enqueue_interactive(
                Busy::on(1),
                Job::Media {
                    window: 1,
                    path: PathBuf::from(format!("/tmp/m_{i}.jpg")),
                },
            );
        }
        let mut got_media = Vec::new();
        for _ in 0..3 {
            match queue.pop().unwrap().1 {
                Job::Media { path, .. } => got_media.push(path),
                _ => panic!("expected interactive job ahead of thumbnails"),
            }
        }
        assert_eq!(
            got_media,
            vec![
                PathBuf::from("/tmp/m_0.jpg"),
                PathBuf::from("/tmp/m_1.jpg"),
                PathBuf::from("/tmp/m_2.jpg"),
            ]
        );
        assert_eq!(queue.queued_thumbs(), 500);
        queue.shutdown();
    }

    #[test]
    fn newest_thumbnail_jumps_ahead_of_older_queued_thumbnails() {
        let queue = JobQueue::new();
        let settings = Thumbnails::default();
        for i in 0..500usize {
            assert!(queue.enqueue_thumb(
                1,
                Some(10),
                PathBuf::from(format!("/tmp/old_{i:04}.jpg")),
                false,
                &settings,
                (0, None),
            ));
        }
        let newest = PathBuf::from("/tmp/newest.jpg");
        assert!(queue.enqueue_thumb(1, Some(10), newest.clone(), false, &settings, (0, None)));
        match queue.pop().unwrap().1 {
            Job::Thumb(job) => assert_eq!(job.key.path, newest),
            _ => panic!("expected newest thumbnail"),
        }
        match queue.pop().unwrap().1 {
            Job::Thumb(job) => assert_eq!(job.key.path, PathBuf::from("/tmp/old_0499.jpg")),
            _ => panic!("expected lifo order for thumbnails"),
        }
        queue.shutdown();
    }

    #[test]
    fn cancelling_pane_drops_its_thumbs_clears_pending_and_preserves_other_pane() {
        let queue = JobQueue::new();
        let settings = Thumbnails::default();
        let shared = PathBuf::from("/tmp/shared.jpg");
        let a_only = PathBuf::from("/tmp/a_only.jpg");
        let b_only = PathBuf::from("/tmp/b_only.jpg");
        let glance = PathBuf::from("/tmp/glance.jpg");

        assert!(queue.enqueue_thumb(1, Some(100), a_only.clone(), false, &settings, (0, None)));
        assert!(queue.enqueue_thumb(1, Some(200), b_only.clone(), false, &settings, (0, None)));
        assert!(queue.enqueue_thumb(1, Some(100), shared.clone(), false, &settings, (0, None)));
        assert!(!queue.enqueue_thumb(1, Some(200), shared.clone(), false, &settings, (0, None)));
        assert!(queue.enqueue_thumb(1, Some(100), glance.clone(), true, &settings, (0, None)));
        assert!(!queue.enqueue_thumb(1, None, glance.clone(), true, &settings, (0, None)));

        assert_eq!(queue.cancel_pane(100), 1);
        assert!(!queue.has_pending(1, &a_only, false));
        assert!(queue.has_pending(1, &b_only, false));
        assert!(queue.has_pending(1, &shared, false));
        assert!(queue.has_pending(1, &glance, true));
        assert!(queue.enqueue_thumb(1, Some(100), a_only.clone(), false, &settings, (0, None)));
        assert!(queue.has_pending(1, &a_only, false));

        assert_eq!(queue.cancel_pane(200), 2);
        assert!(!queue.has_pending(1, &b_only, false));
        assert!(!queue.has_pending(1, &shared, false));
        assert!(queue.has_pending(1, &glance, true));
        assert!(queue.has_pending(1, &a_only, false));

        assert_eq!(queue.cancel_window(1), 2);
        assert_eq!(queue.pending_for_window(1), 0);
        assert_eq!(queue.queued_thumbs(), 0);
        queue.shutdown();
    }

    #[test]
    fn cancelling_in_flight_thumb_does_not_clobber_requeued_request() {
        let queue = JobQueue::new();
        let settings = Thumbnails::default();
        let path = PathBuf::from("/tmp/revisit.jpg");

        assert!(queue.enqueue_thumb(1, Some(10), path.clone(), false, &settings, (0, None)));
        let Job::Thumb(first) = queue.pop().unwrap().1 else {
            panic!("expected thumb");
        };
        assert_eq!(queue.cancel_pane(10), 0);
        assert!(!queue.has_pending(1, &path, false));

        assert!(queue.enqueue_thumb(1, Some(10), path.clone(), false, &settings, (0, None)));
        assert!(queue.has_pending(1, &path, false));
        queue.finish_thumb(&first.key, first.token);
        assert!(queue.has_pending(1, &path, false));

        let Job::Thumb(second) = queue.pop().unwrap().1 else {
            panic!("expected thumb");
        };
        queue.finish_thumb(&second.key, second.token);
        assert!(!queue.has_pending(1, &path, false));
        queue.shutdown();
    }

    #[test]
    fn shutdown_wakes_all_sleeping_workers_without_deadlock() {
        let queue = Arc::new(JobQueue::new());
        let mut handles = Vec::new();
        for _ in 0..6 {
            let q = queue.clone();
            handles.push(std::thread::spawn(move || while q.pop().is_some() {}));
        }
        std::thread::sleep(Duration::from_millis(20));
        queue.shutdown();
        let settings = Thumbnails::default();
        assert!(!queue.enqueue_thumb(
            1,
            Some(1),
            PathBuf::from("/tmp/after_shutdown.jpg"),
            false,
            &settings,
            (0, None),
        ));
        for handle in handles {
            handle.join().unwrap();
        }
    }

    #[test]
    fn folder_size_matches_counts_bytes_links_hidden_and_limits() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("tree");
        std::fs::create_dir_all(root.join("nested/deep")).unwrap();
        std::fs::write(root.join("one.txt"), [b'a'; 10]).unwrap();
        std::fs::write(root.join(".hidden"), [b'h'; 4]).unwrap();
        std::fs::write(root.join("nested/two"), [b'b'; 7]).unwrap();
        std::fs::write(root.join("nested/deep/three"), [b'c'; 3]).unwrap();
        std::os::unix::fs::symlink(root.join("one.txt"), root.join("file-link")).unwrap();
        std::os::unix::fs::symlink(root.join("nested"), root.join("dir-link")).unwrap();
        let cancel = AtomicBool::new(false);

        assert_eq!(folder_size(&root, 0, &cancel), Measured::whole(24, 8));
        assert_eq!(folder_size(&root, 9, &cancel), Measured::whole(24, 8));
        let at_limit = folder_size(&root, 8, &cancel);
        assert_eq!(at_limit.items, Some(8));
        assert_eq!(at_limit.size, Some(24));
        assert!(at_limit.partial);
        let below_limit = folder_size(&root, 3, &cancel);
        assert_eq!(below_limit.items, Some(3));
        assert!(below_limit.size.unwrap() <= 24);
        assert!(below_limit.partial);

        cancel.store(true, Ordering::Release);
        assert_eq!(folder_size(&root, 0, &cancel), Measured::default());
        let fresh = AtomicBool::new(false);
        assert_eq!(
            folder_size(&root.join("missing"), 0, &fresh),
            Measured::default()
        );
        let empty = dir.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        assert_eq!(folder_size(&empty, 0, &fresh), Measured::whole(0, 0));
    }
}
