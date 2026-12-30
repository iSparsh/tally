use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Instant;

use crossbeam_channel::Sender;
use rune::{Image, Player, TextEdit};
use rune_kit::{FileNode, ImageZoom, TreeModel};
use tally_core::agent::WindowDef;
use tally_core::archive::{ArchiveFormat, Compression};
pub use tally_core::arrange::Row;
use tally_core::arrange::{Arrange, Arrangement};
use tally_core::config::{ChooserStart, Config, TypingMode, ViewMode};
use tally_core::entry::{Entry, GroupKey, Measured, Sort, SortKey};
use tally_core::listing::{Entries, ListOptions, Listing};
use tally_core::location::Location;
use tally_core::mounts::Drive;
use tally_core::operations::Conflict;
use tally_core::state::FolderView;
use tally_core::thumbnails::MediaInfo;

use crate::selection::Selection;
use crate::services::{
    AppCommand, JobView, ListRequest, PortalRequest, PortalResponse, Reply, Services, WindowInfo,
    discard, next_id,
};
use crate::thumbs::Thumbs;

const IN_PLACE: usize = 1000;
const NEIGHBOUR_REACH: usize = 1000;

#[derive(Clone, Debug)]
pub struct StatusNote {
    pub text: String,
    pub created: Instant,
    pub reveal: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpringTarget {
    Folder(PathBuf, DropSite),
    Section(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorMove {
    Select,
    Extend,
    Focus,
}

impl CursorMove {
    pub fn from_mods(mods: rune::Mods) -> Self {
        if mods.shift {
            Self::Extend
        } else if mods.ctrl || mods.cmd {
            Self::Focus
        } else {
            Self::Select
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropSite {
    Pane(u64),
    Sidebar,
    PathBar,
    Tree,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusArea {
    View,
    Location,
    Search,
}

pub fn pane_focus_key(pane_id: u64) -> String {
    format!("pane-focus-{pane_id}")
}

pub const MILLER_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(100);

#[derive(Clone, Debug)]
pub struct MillerColumn {
    pub id: u64,
    pub location: Location,
    pub entries: Arc<Entries>,
    pub shown: Arc<Arrangement>,
    pub wanted: Option<Sender<u32>>,
    pub selection: Option<PathBuf>,
    pub width: f32,
    pub loading: bool,
    pub error: Option<String>,
    pub arrived: bool,
}

impl MillerColumn {
    pub fn selected_row(&self) -> Option<usize> {
        let selected = self.entries.position(self.selection.as_ref()?)?;
        let mut order = self.shown.order.iter();
        order.position(|row| *row == selected)
    }

    fn show(&mut self, entries: Arc<Entries>, shown: Arc<Arrangement>) {
        discard(std::mem::replace(&mut self.entries, entries));
        discard(std::mem::replace(&mut self.shown, shown));
    }
}

#[derive(Clone, Copy, Debug)]
struct Stepping {
    forward: bool,
}

#[derive(Clone, Debug)]
pub struct SearchView {
    pub scanned: usize,
    pub done: bool,
    pub generation: u64,
    pub loading: bool,
    pub interrupted: bool,
    pub sort: Option<(SortKey, bool)>,
    pub capped: bool,
    pub kept: Option<Kept>,
}

#[derive(Clone, Debug)]
pub struct Kept {
    selected: Vec<PathBuf>,
    cursor: Option<PathBuf>,
    nearby: Vec<PathBuf>,
    marked: (usize, Option<PathBuf>),
}

#[derive(Clone, Debug)]
pub enum InlineKind {
    Rename(PathBuf),
    NewFolder,
    NewFile,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InlineSpot {
    List,
    Preview { dev: u64, inode: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessField {
    Permissions,
    Owner,
    Group,
}

#[derive(Clone, Debug)]
pub struct AccessEdit {
    pub field: AccessField,
    pub target: tally_core::operations::DeleteTarget,
    pub seen: u32,
    pub mode: u32,
}

#[derive(Clone, Debug)]
pub struct InlineEdit {
    pub pane: u64,
    pub kind: InlineKind,
    pub spot: InlineSpot,
    pub edit: TextEdit,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub count: usize,
    pub folders: usize,
    pub unmeasured: usize,
    pub partial: bool,
    pub size: u64,
}

impl Totals {
    pub fn size_label(&self) -> String {
        crate::browser::size_label(self.size, self.partial)
    }
}

type TotalsKey = (u64, usize, bool, usize);

pub struct Pane {
    pub id: u64,
    pub single: bool,
    pub location: Location,
    pub history: Vec<Location>,
    pub history_index: usize,
    pub entries: Arc<Entries>,
    pub shown: Arc<Arrangement>,
    pub wanted: Option<Sender<u32>>,
    pub stale: bool,
    arranging: Option<u64>,
    settling: Option<u64>,
    stepping: Option<Stepping>,
    pub loading: bool,
    pub error: Option<String>,
    pub generation: u64,
    visit: u64,
    visited: Option<Location>,
    pub arriving: bool,
    pub view: ViewMode,
    pub sort: Sort,
    pub group: GroupKey,
    pub show_hidden: bool,
    pub selection: Selection,
    totals: parking_lot::Mutex<Option<(TotalsKey, Totals)>>,
    pub menu_matches: parking_lot::Mutex<crate::plugins::MenuMatches>,
    pub cursor: Option<PathBuf>,
    pub anchor: Option<PathBuf>,
    pub scroll_key: String,
    pub filter: Option<String>,
    pub search: Option<SearchView>,
    pub search_backup: Option<(Arc<Entries>, Arc<Arrangement>)>,
    pub miller: Vec<MillerColumn>,
    pub thumbnails: Thumbs,
    pub folder_sizes: HashMap<PathBuf, Measured>,
    pub pending_selection: Vec<PathBuf>,
    pub pending_properties: Option<PathBuf>,
    pub renamed: Vec<Renamed>,
    pub archive_password: Option<String>,
    pub query: String,
    pub auto_select: bool,
    pub miller_reveal: bool,
    pub miller_active: usize,
    pub miller_pending: Option<(PathBuf, Instant)>,
    pub grid_columns: AtomicUsize,
    pub miller_room: AtomicUsize,
    pub page_lines: AtomicUsize,
}

impl Pane {
    pub fn miller_width(&self, wanted: f32) -> f32 {
        let room = self.miller_room.load(std::sync::atomic::Ordering::Relaxed) as f32;
        wanted.min(room).max(crate::browser::MILLER_MIN_WIDTH)
    }

    pub fn new(id: u64, location: Location, config: &Config) -> Pane {
        let mut pane = Pane {
            id,
            single: false,
            location: location.clone(),
            history: vec![location],
            history_index: 0,
            entries: Default::default(),
            shown: Default::default(),
            wanted: None,
            stale: false,
            arranging: None,
            settling: None,
            stepping: None,
            loading: true,
            error: None,
            generation: 1,
            visit: 0,
            visited: None,
            arriving: false,
            view: config.views.view_mode,
            sort: config.sort(),
            group: config.views.group_by,
            show_hidden: config.views.show_hidden,
            selection: Selection::default(),
            totals: Default::default(),
            menu_matches: Default::default(),
            cursor: None,
            anchor: None,
            scroll_key: format!("pane-{id}-scroll"),
            filter: None,
            search: None,
            search_backup: None,
            miller: Vec::new(),
            thumbnails: Thumbs::default(),
            folder_sizes: HashMap::new(),
            pending_selection: Vec::new(),
            pending_properties: None,
            renamed: Vec::new(),
            archive_password: None,
            query: String::new(),
            auto_select: true,
            miller_reveal: false,
            miller_active: 0,
            miller_pending: None,
            grid_columns: AtomicUsize::new(0),
            miller_room: AtomicUsize::new(usize::MAX),
            page_lines: AtomicUsize::new(0),
        };
        pane.rebuild_rows();
        pane
    }

    pub fn detached(&self, id: u64) -> Pane {
        Pane {
            id,
            single: self.single,
            location: self.location.clone(),
            history: self.history.clone(),
            history_index: self.history_index,
            entries: Default::default(),
            shown: Default::default(),
            wanted: None,
            stale: false,
            arranging: None,
            settling: None,
            stepping: None,
            loading: true,
            error: None,
            generation: self.generation + 1,
            visit: 0,
            visited: None,
            arriving: self.arriving,
            view: self.view,
            sort: self.sort,
            group: self.group,
            show_hidden: self.show_hidden,
            selection: self.selection.clone(),
            totals: Default::default(),
            menu_matches: Default::default(),
            cursor: self.cursor.clone(),
            anchor: self.anchor.clone(),
            scroll_key: format!("pane-{id}-scroll"),
            filter: self.filter.clone(),
            search: Default::default(),
            search_backup: Default::default(),
            miller: Default::default(),
            thumbnails: Thumbs::default(),
            folder_sizes: Default::default(),
            pending_selection: Vec::new(),
            pending_properties: None,
            renamed: Vec::new(),
            archive_password: self.archive_password.clone(),
            query: if self.filter.is_some() {
                self.query.clone()
            } else {
                String::new()
            },
            auto_select: self.auto_select,
            miller_reveal: self.miller_reveal,
            miller_active: self.miller_active,
            miller_pending: None,
            grid_columns: AtomicUsize::new(0),
            miller_room: AtomicUsize::new(usize::MAX),
            page_lines: AtomicUsize::new(0),
        }
    }

    pub fn leave_unmounted(
        &mut self,
        mounts: &[PathBuf],
        roots: &[String],
        config: &Config,
    ) -> bool {
        let covered = |location: &Location| match location {
            Location::Local(path) => mounts.iter().any(|mount| path.starts_with(mount)),
            Location::Archive(archive) => {
                mounts.iter().any(|mount| archive.source.starts_with(mount))
            }
            Location::Remote { uri, .. } => roots
                .iter()
                .any(|root| tally_core::mounts::root_covers(root, uri)),
            _ => false,
        };
        if !covered(&self.location) {
            return false;
        }
        let mut home = Location::home();
        if let Location::Local(path) = &home
            && mounts.iter().any(|mount| path.starts_with(mount))
        {
            home = Location::local("/");
        }
        let mut next = Pane::new(self.id, home.clone(), config);
        next.generation = self.generation + 1;
        next.sort = self.sort;
        next.view = self.view;
        next.group = self.group;
        next.show_hidden = self.show_hidden;
        next.history = self
            .history
            .iter()
            .take(self.history_index)
            .filter(|location| !covered(location))
            .cloned()
            .collect();
        next.history.push(home);
        next.history.dedup();
        next.history_index = next.history.len() - 1;
        *self = next;
        true
    }

    pub fn current_column(&self, config: &Config, selection: Option<PathBuf>) -> MillerColumn {
        MillerColumn {
            id: self.id,
            location: self.location.clone(),
            entries: self.entries.clone(),
            shown: self.shown.clone(),
            wanted: self.wanted.clone(),
            selection,
            width: config.views.miller_column_width,
            loading: self.loading,
            error: self.error.clone(),
            arrived: false,
        }
    }

    pub fn show_lines(&self, height: f32, line: f32) {
        let lines = (height / line.max(1.0)).floor().max(0.0) as usize;
        self.page_lines
            .store(lines, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn layout(&self) -> ViewMode {
        if self.view == ViewMode::Miller && self.search.is_some() {
            ViewMode::List
        } else {
            self.view
        }
    }

    pub fn reset_miller(&mut self, config: &Config) -> Vec<(u64, Location)> {
        let old = std::mem::take(&mut self.miller);
        let mut locations: Vec<Location> = Vec::new();
        if config.views.miller_show_parents && self.location.is_native() {
            let outside_home = self
                .location
                .native_path()
                .is_some_and(|p| !p.starts_with(tally_core::xdg::home_dir().unwrap_or_default()));
            let skip = usize::from(outside_home);
            locations.extend(
                self.location
                    .breadcrumbs()
                    .into_iter()
                    .skip(skip)
                    .map(|(_, location)| location),
            );
        }
        if locations.last() != Some(&self.location) {
            locations.push(self.location.clone());
        }
        let last = locations.len() - 1;
        let mut requests = Vec::new();
        for (index, location) in locations.iter().enumerate() {
            if index == last {
                self.miller
                    .push(self.current_column(config, self.cursor.clone()));
                continue;
            }
            let id = next_id();
            let kept = old.iter().find(|c| &c.location == location);
            self.miller.push(MillerColumn {
                id,
                location: location.clone(),
                entries: kept.map(|c| c.entries.clone()).unwrap_or_default(),
                shown: kept.map(|c| c.shown.clone()).unwrap_or_default(),
                wanted: None,
                selection: locations[index + 1].native_path().map(Path::to_path_buf),
                width: config.views.miller_column_width,
                loading: kept.is_none(),
                error: kept.and_then(|c| c.error.clone()),
                arrived: false,
            });
            requests.push((id, location.clone()));
        }
        self.miller_active = last;
        self.miller_pending = None;
        let child = self.miller_wanted().map(Location::local);
        if let Some(kept) = child.and_then(|child| old.iter().find(|c| c.location == child)) {
            let id = next_id();
            self.miller.push(MillerColumn {
                id,
                location: kept.location.clone(),
                entries: kept.entries.clone(),
                shown: kept.shown.clone(),
                wanted: None,
                selection: None,
                width: kept.width,
                loading: kept.loading,
                error: kept.error.clone(),
                arrived: false,
            });
            requests.push((id, kept.location.clone()));
        }
        let places = |columns: &[MillerColumn]| -> Vec<Location> {
            columns.iter().map(|c| c.location.clone()).collect()
        };
        self.miller_reveal |= places(&old) != places(&self.miller);
        requests
    }

    pub fn miller_wanted(&self) -> Option<PathBuf> {
        if self.view != ViewMode::Miller
            || self.search.is_some()
            || self.selection.len() > 1
            || !self.location.is_native()
        {
            return None;
        }
        let cursor = self.cursor.as_ref()?;
        self.entry(cursor)
            .filter(|e| e.is_dir_like())
            .map(|e| e.path())
    }

    pub fn miller_child_path(&self) -> Option<PathBuf> {
        self.miller
            .get(self.miller_active + 1)
            .and_then(|c| c.location.native_path().map(Path::to_path_buf))
    }

    pub fn miller_set_child(
        &mut self,
        path: Option<PathBuf>,
        config: &Config,
    ) -> Option<(u64, Location)> {
        self.miller.truncate(self.miller_active + 1);
        self.miller_pending = None;
        let location = Location::local(path?);
        let id = next_id();
        self.miller.push(MillerColumn {
            id,
            location: location.clone(),
            entries: Default::default(),
            shown: Default::default(),
            wanted: None,
            selection: None,
            width: config.views.miller_column_width,
            loading: true,
            error: None,
            arrived: false,
        });
        self.miller_reveal = true;
        Some((id, location))
    }

    fn miller_focus_column(&mut self, position: usize) {
        let Some(column) = self.miller.get(position) else {
            return;
        };
        self.miller_active = position;
        self.location = column.location.clone();
        let (entries, shown) = (column.entries.clone(), column.shown.clone());
        self.wanted = column.wanted.clone();
        self.loading = column.loading;
        let column_error = column.error.clone();
        self.history_replace_current();
        self.error = column_error;
        self.replace_entries(entries, shown);
        self.clear_selection();
        if !self.shown.follows(&self.how()) {
            self.rebuild_rows();
        }
    }

    pub fn miller_select(&mut self, position: usize, path: PathBuf) {
        if position < self.miller.len() && position != self.miller_active {
            let keeps_child = self
                .miller
                .get(position + 1)
                .is_some_and(|c| c.location.native_path() == Some(path.as_path()));
            self.miller
                .truncate(position + 1 + usize::from(keeps_child));
            self.miller_focus_column(position);
        }
        if !self.is_shown(&path) {
            return;
        }
        if let Some(column) = self.miller.get_mut(position) {
            column.selection = Some(path.clone());
        }
        self.select_only(path);
    }

    pub fn miller_enter(&mut self) -> bool {
        let Some(cursor) = self.cursor.clone() else {
            return false;
        };
        let target = self.miller_active + 1;
        if self
            .miller
            .get(target)
            .is_none_or(|c| c.location.native_path() != Some(cursor.as_path()))
        {
            return false;
        }
        if let Some(column) = self.miller.get_mut(self.miller_active) {
            column.selection = Some(cursor);
        }
        self.miller_focus_column(target);
        let first = self.first_path();
        if let Some(first) = first {
            self.select_only(first);
        }
        self.miller_reveal = true;
        true
    }

    pub fn miller_leave(&mut self) -> bool {
        if self.miller_active == 0 || self.miller.is_empty() {
            return false;
        }
        let position = self.miller_active - 1;
        let remembered = self.miller.get(position).and_then(|c| c.selection.clone());
        self.miller.truncate(position + 2);
        self.miller_focus_column(position);
        let target = remembered
            .filter(|p| self.entries.position(p).is_some())
            .or_else(|| self.first_path());
        if let Some(path) = target {
            self.select_only(path);
        }
        true
    }

    pub fn miller_listed(&mut self, id: u64, listing: Listing, reply: Reply) {
        let how = Arrange {
            filter: None,
            sort: self.sort,
            group: GroupKey::None,
            ranked: false,
        };
        let Some(position) = self.miller.iter().position(|c| c.id == id) else {
            return;
        };
        let column = &mut self.miller[position];
        let entries = listing.entries;
        let shown = Arc::new(reply.shown.unwrap_or_else(|| how.apply(&entries)));
        column.show(entries.clone(), shown.clone());
        column.wanted = reply.wanted.clone();
        column.arrived = column.loading;
        column.loading = false;
        column.error = listing.error.clone();
        if position != self.miller_active || column.location != self.location {
            return;
        }
        self.wanted = reply.wanted;
        self.error = listing.error;
        self.replace_entries(entries, shown);
        self.loading = false;
        if !self.shown.follows(&self.how()) {
            self.rebuild_rows();
        }
        if self.cursor.is_none()
            && let Some(first) = self.first_path()
        {
            self.select_only(first);
        }
    }

    pub fn history_push(&mut self, location: Location) {
        if self.history.get(self.history_index) == Some(&location) {
            return;
        }
        self.history.truncate(self.history_index + 1);
        self.history.push(location);
        self.history_index = self.history.len() - 1;
    }

    pub fn history_replace_current(&mut self) {
        let index = self.history_index.min(self.history.len().saturating_sub(1));
        match self.history.get_mut(index) {
            Some(slot) => *slot = self.location.clone(),
            None => self.history.push(self.location.clone()),
        }
        self.history_index = index;
        if index > 0 && self.history[index - 1] == self.location {
            self.history.remove(index);
            self.history_index = index - 1;
        }
        let forward = self.history_index + 1;
        if self.history.get(forward) == Some(&self.location) {
            self.history.remove(forward);
        }
    }

    fn select_way_back(&mut self, left: &Location) {
        let (Some(here), Some(there)) = (self.location.on_disk(), left.on_disk()) else {
            return;
        };
        if let Ok(rest) = there.strip_prefix(&here)
            && let Some(first) = rest.components().next()
        {
            self.pending_selection = vec![here.join(first)];
        }
    }

    fn enter_location(&mut self, location: Location) {
        let keep_password = matches!(
            (&self.location, &location),
            (Location::Archive(a), Location::Archive(b)) if a.source == b.source
        );
        if !keep_password {
            self.archive_password = None;
        }
        self.location = location;
        self.search = None;
        self.stepping = None;
        discard(self.search_backup.take());
        self.thumbnails.clear();
        self.wanted = None;
        self.empty_entries();
        self.clear_selection();
        self.pending_selection.clear();
        self.pending_properties = None;
        self.renamed.clear();
        self.folder_sizes.clear();
        self.filter = None;
        self.query.clear();
        self.loading = true;
    }

    pub fn history_step(&mut self, forward: bool, exists: impl Fn(&Location) -> bool) -> bool {
        loop {
            let candidate = if forward {
                self.history_index + 1
            } else {
                match self.history_index.checked_sub(1) {
                    Some(index) => index,
                    None => return false,
                }
            };
            let Some(target) = self.history.get(candidate).cloned() else {
                return false;
            };
            if target == self.location || !exists(&target) {
                self.history.remove(candidate);
                if !forward {
                    self.history_index -= 1;
                }
                continue;
            }
            self.history_index = candidate;
            self.enter_location(target);
            return true;
        }
    }

    fn leads_back_to(&self, location: &Location) -> bool {
        self.stepping.as_ref().is_some_and(|Stepping { forward }| {
            let left = if *forward {
                self.history_index.checked_sub(1)
            } else {
                Some(self.history_index + 1)
            };
            left.and_then(|at| self.history.get(at)) == Some(location)
        })
    }

    fn drop_missing_stop(&mut self) -> Option<bool> {
        let Stepping { forward } = self.stepping.take()?;
        if self.history.len() < 2 {
            return None;
        }
        self.history.remove(self.history_index);
        if forward {
            self.history_index -= 1;
        }
        self.location = self.history[self.history_index].clone();
        Some(forward)
    }

    pub fn opening(&self) -> bool {
        self.loading && self.shown.rows.is_empty()
    }

    pub fn sorting(&self) -> Option<Sort> {
        let Some(search) = &self.search else {
            return Some(self.sort);
        };
        search.sort.map(|(key, descending)| Sort {
            key,
            descending,
            ..self.sort
        })
    }

    pub fn shows_location(&self) -> bool {
        self.search.is_some() || self.location.is_recent() || self.location.is_trash()
    }

    pub fn sorted_by(&self, key: SortKey) -> bool {
        self.sorting().is_some_and(|sort| sort.key == key)
    }

    pub fn how(&self) -> Arrange {
        let (filter, group) = match self.search {
            Some(_) => (None, GroupKey::None),
            None => (self.filter.clone(), self.group),
        };
        Arrange {
            filter,
            sort: self.sorting().unwrap_or(self.sort),
            group,
            ranked: self.sorting().is_none(),
        }
    }

    fn replace_entries(&mut self, entries: Arc<Entries>, shown: Arc<Arrangement>) {
        discard(std::mem::replace(&mut self.entries, entries));
        discard(std::mem::replace(&mut self.shown, shown));
        self.stale = false;
        self.arranging = None;
        self.settling = None;
    }

    pub fn empty_entries(&mut self) {
        self.replace_entries(Default::default(), Default::default());
    }

    pub fn shows_file(&self, path: &Path, stamp: (u64, Option<std::time::SystemTime>)) -> bool {
        let columns = self.miller.iter().map(|column| &column.entries);
        std::iter::once(&self.entries)
            .chain(columns)
            .filter_map(|entries| entries.find(path))
            .any(|entry| (entry.size, entry.modified) == stamp)
    }

    fn carry_known(&mut self, entries: &Entries) {
        let stamp = |e: &Entry| (e.dev, e.inode, e.size, e.modified);
        let previous = self.entries.clone();
        let same = |path: &Path| match (previous.find(path), entries.find(path)) {
            (Some(old), Some(new)) => stamp(old) == stamp(new),
            _ => false,
        };
        let (active, columns) = (self.miller_active, &self.miller);
        let beside = |path: &Path| {
            let mut others = columns.iter().enumerate().filter(|(at, _)| *at != active);
            others.any(|(_, column)| column.entries.find(path).is_some())
        };
        self.thumbnails
            .retain(|path, shown| shown && (same(path) || beside(path)));
        self.folder_sizes.retain(|path, _| same(path));
        for (path, found) in &self.folder_sizes {
            if let Some(entry) = entries.find(path) {
                entry.set_folder(*found);
            }
        }
    }

    pub fn apply_listing(&mut self, listing: Listing, reply: Reply, config: &Config) {
        if listing.location != self.location {
            let id = self.id;
            if self
                .miller
                .iter()
                .any(|c| c.id == id && c.location == listing.location)
            {
                self.miller_listed(id, listing, reply);
            }
            return;
        }
        let fresh = self.opening();
        let (followed, neighbour) = if fresh {
            (Vec::new(), None)
        } else {
            (
                self.follow_renamed(&listing.entries),
                self.neighbour(&listing.entries),
            )
        };
        self.loading = false;
        self.stepping = None;
        self.error = listing.error.clone();
        self.carry_known(&listing.entries);
        self.wanted = reply.wanted;
        match reply.shown {
            Some(shown) => self.replace_entries(listing.entries, Arc::new(shown)),
            None => {
                self.replace_entries(listing.entries, Default::default());
                self.rebuild_rows();
            }
        }
        if !self.shown.follows(&self.how()) {
            self.rebuild_rows();
        } else if self.sorts_by_size() && !self.folder_sizes.is_empty() {
            self.reorder();
        }
        self.retain_listing_selection();
        for path in &followed {
            self.selection.insert(path.clone());
        }
        if self.cursor.is_none() {
            self.cursor = followed.into_iter().next().or(neighbour);
            self.anchor = self.cursor.clone();
        }
        if !self.pending_selection.is_empty() {
            let mut wanted = Selection::on(&self.entries);
            let found: Vec<usize> = self
                .pending_selection
                .iter()
                .filter_map(|path| self.entries.position(path))
                .collect();
            found.iter().for_each(|i| wanted.mark(*i));
            self.selection = wanted;
            self.cursor = self
                .pending_selection
                .first()
                .filter(|p| self.entries.position(p).is_some())
                .cloned();
            self.anchor = self.cursor.clone();
            self.pending_selection.clear();
        }
        if self.auto_select && fresh {
            if self.cursor.is_none() {
                self.cursor = self.first_path();
            }
            if self.selection.is_empty()
                && let Some(cursor) = self.cursor.clone()
            {
                self.selection.insert(cursor);
            }
        }
        self.retain_shown();
        if self.view == ViewMode::Miller {
            let column = self.current_column(config, self.cursor.clone());
            match self.miller.get_mut(self.miller_active) {
                Some(slot) if slot.location == self.location => {
                    slot.loading = false;
                    slot.selection = column.selection;
                    slot.wanted = column.wanted;
                }
                _ => {
                    self.miller = vec![column];
                    self.miller_active = 0;
                }
            }
            self.sync_column();
        }
    }

    pub fn show_found(&mut self, entries: Arc<Entries>, shown: Arrangement) {
        self.replace_entries(entries, Arc::new(shown));
        if self.sorting().is_some() {
            self.rebuild_rows();
        }
        if self.mark_kept() {
            return self.retain_shown();
        }
        self.keep_a_cursor();
        self.retain_shown();
    }

    pub fn search_ended(&mut self) {
        let waiting = self.mark_kept();
        let nearby = self
            .search
            .as_mut()
            .and_then(|search| search.kept.take())
            .map(|kept| kept.nearby)
            .unwrap_or_default();
        if waiting && self.selection.is_empty() && self.cursor.is_none() {
            let near = nearby
                .into_iter()
                .find(|path| self.entries.position(path).is_some());
            if let Some(near) = near {
                self.select_only(near);
            }
            self.keep_a_cursor();
        }
    }

    pub fn keep_for_search(&mut self, moved: &[(PathBuf, PathBuf)]) -> Kept {
        let mut index: HashMap<&Path, (&Path, usize)> = HashMap::with_capacity(moved.len());
        for (at, (from, to)) in moved.iter().enumerate() {
            index.entry(from.as_path()).or_insert((to.as_path(), at));
        }
        let target = |path: &Path| {
            let mut best: Option<(usize, &Path, &Path)> = None;
            for candidate in path.ancestors() {
                if let Some(&(to, at)) = index.get(candidate)
                    && best.is_none_or(|(best_at, _, _)| at < best_at)
                {
                    best = Some((at, candidate, to));
                    if at == 0 {
                        break;
                    }
                }
            }
            let (_, from, to) = best?;
            let rest = path.strip_prefix(from).ok()?;
            Some(if rest.as_os_str().is_empty() {
                to.to_path_buf()
            } else {
                to.join(rest)
            })
        };
        let marked = self.marked();
        let earlier = self
            .search
            .as_mut()
            .and_then(|search| search.kept.take())
            .filter(|kept| kept.marked == marked);
        let (selected, cursor, nearby) = match earlier {
            Some(kept) => (kept.selected, kept.cursor, kept.nearby),
            None => (
                self.selection.iter().collect(),
                self.cursor.clone(),
                self.nearby().collect(),
            ),
        };
        Kept {
            selected: selected
                .into_iter()
                .map(|path| target(&path).unwrap_or(path))
                .collect(),
            cursor: cursor.map(|path| target(&path).unwrap_or(path)),
            nearby,
            marked: (0, None),
        }
    }

    fn marked(&self) -> (usize, Option<PathBuf>) {
        (self.selection.len(), self.cursor.clone())
    }

    fn mark_kept(&mut self) -> bool {
        let marked = self.marked();
        let Some(search) = &mut self.search else {
            return false;
        };
        let Some(mut kept) = search.kept.take_if(|kept| kept.marked == marked) else {
            search.kept = None;
            return false;
        };
        let mut wanted = Selection::on(&self.entries);
        for place in kept
            .selected
            .iter()
            .filter_map(|path| self.entries.position(path))
        {
            wanted.mark(place);
        }
        self.selection = wanted;
        self.cursor = kept
            .cursor
            .clone()
            .filter(|path| self.entries.position(path).is_some());
        self.anchor = self.cursor.clone();
        kept.marked = self.marked();
        if let Some(search) = &mut self.search {
            search.kept = Some(kept);
        }
        true
    }

    fn keep_a_cursor(&mut self) {
        if self
            .cursor
            .as_ref()
            .is_none_or(|cursor| self.entries.position(cursor).is_none())
        {
            match self.first_path() {
                Some(first) => self.select_only(first),
                None => self.clear_selection(),
            }
        }
    }

    fn sync_column(&mut self) {
        if self.view == ViewMode::Miller
            && let Some(slot) = self.miller.get_mut(self.miller_active)
            && slot.location == self.location
        {
            slot.show(self.entries.clone(), self.shown.clone());
        }
    }

    pub fn filling(&self) -> bool {
        self.wanted.is_some() && !(self.entries.detailed() && self.entries.typed())
    }

    fn can_arrange(&self) -> bool {
        !self.filling() || self.how().ready(&self.entries)
    }

    pub fn rebuild_rows(&mut self) {
        let uncovered = self.shown.covers() != self.entries.len();
        if uncovered || (self.entries.len() <= IN_PLACE && self.can_arrange()) {
            let shown = self.how().apply(&self.entries);
            self.show(shown);
        } else {
            self.stale = true;
            self.arranging = None;
        }
    }

    pub fn locked(&self) -> bool {
        self.location.is_archive()
            && self
                .error
                .as_ref()
                .is_some_and(|error| error.to_ascii_lowercase().contains("password"))
    }

    pub fn sorts_by_size(&self) -> bool {
        self.sorted_by(SortKey::Size) || self.sorted_by(SortKey::Items)
    }

    pub fn reorder_when_needed(&mut self) {
        if self.stale {
            self.reorder();
        }
    }

    pub fn reorder(&mut self) {
        if self.entries.len() <= IN_PLACE {
            self.rebuild_rows();
        } else {
            self.stale = true;
        }
    }

    fn show(&mut self, shown: Arrangement) {
        discard(std::mem::replace(&mut self.shown, Arc::new(shown)));
        self.stale = false;
        self.arranging = None;
        self.retain_shown();
        self.sync_column();
    }

    pub fn is_shown(&self, path: &Path) -> bool {
        self.entries
            .position(path)
            .is_some_and(|index| self.shown.row_of(index).is_some())
    }

    pub fn retain_shown(&mut self) {
        if self.selection.len() <= IN_PLACE {
            self.selection.rebase(&self.entries);
            self.selection.drop_missing();
        }
        if self.selection.based_on(&self.entries) {
            let hidden: Vec<usize> = self
                .selection
                .indices()
                .filter(|&index| self.shown.row_of(index).is_none())
                .collect();
            hidden
                .into_iter()
                .for_each(|index| self.selection.unmark(index));
        }
        if self
            .cursor
            .as_ref()
            .is_some_and(|path| !self.is_shown(path))
        {
            self.cursor = self
                .selection
                .indices()
                .min_by_key(|&index| self.shown.row_of(index))
                .map(|index| self.entries[index].path())
                .or_else(|| self.first_path());
            self.anchor = self.cursor.clone();
            if self.selection.is_empty()
                && let Some(cursor) = self.cursor.clone()
            {
                self.selection.insert(cursor);
            }
        } else if self
            .anchor
            .as_ref()
            .is_some_and(|path| !self.is_shown(path))
        {
            self.anchor = self.cursor.clone();
        }
    }

    #[cfg(test)]
    pub fn visible_entries(&self) -> impl Iterator<Item = &Entry> {
        self.shown.rows.iter().filter_map(|row| match row {
            Row::Entry(i) => self.entries.get(*i),
            Row::Group(_) => None,
        })
    }

    pub fn nth_visible(&self, nth: usize) -> Option<usize> {
        match self.shown.rows.get(self.shown.nth_entry_row(nth)?)? {
            Row::Entry(i) => Some(*i),
            Row::Group(_) => None,
        }
    }

    pub fn visible_place(&self, path: &Path) -> Option<usize> {
        let row = self.shown.row_of(self.entries.position(path)?)?;
        Some(row - self.shown.headers_before(row))
    }

    pub fn first_path(&self) -> Option<PathBuf> {
        let first = self.nth_visible(0)?;
        self.entries.get(first).map(|e| e.path())
    }

    pub fn scroll_key_for(&self) -> String {
        format!("{}-{}", self.scroll_key, self.visit)
    }

    pub fn entry(&self, path: &Path) -> Option<&Entry> {
        self.entries.find(path)
    }

    pub fn is_selected(&self, index: usize) -> bool {
        if self.selection.based_on(&self.entries) {
            self.selection.has(index)
        } else {
            self.entries
                .get(index)
                .is_some_and(|entry| self.selection.contains(entry.path()))
        }
    }

    pub fn selected_entries(&self) -> Vec<&Entry> {
        if self.selection.based_on(&self.entries) {
            self.selection
                .indices()
                .filter_map(|i| self.entries.get(i))
                .collect()
        } else {
            self.selection
                .iter()
                .filter_map(|path| self.entries.find(&path))
                .collect()
        }
    }

    pub fn selected_totals(&self) -> Totals {
        let key = (
            self.selection.revision(),
            Arc::as_ptr(&self.entries) as usize,
            self.filling(),
            self.folder_sizes.len(),
        );
        let mut known = self.totals.lock();
        if let Some((held, totals)) = *known
            && held == key
            && self.selection.len() > IN_PLACE
        {
            return totals;
        }
        let mut totals = Totals::default();
        for entry in self.selected_entries() {
            totals.count += 1;
            totals.folders += usize::from(entry.is_dir_like());
            totals.unmeasured += usize::from(self.unmeasured(entry));
            totals.partial |=
                entry.is_dir_like() && (entry.folder_size().is_none() || entry.folder().partial);
            totals.size += entry.measured_size();
        }
        *known = Some((key, totals));
        totals
    }

    fn unmeasured(&self, entry: &Entry) -> bool {
        if !entry.is_dir_like() || entry.folder_size().is_some() {
            return false;
        }
        let path = entry.path();
        path.is_absolute() && !self.folder_sizes.contains_key(&path)
    }

    pub fn cursor_entry(&self) -> Option<&Entry> {
        self.cursor.as_ref().and_then(|p| self.entry(p))
    }

    pub(crate) fn drop_selection(&mut self) {
        let previous = std::mem::replace(&mut self.selection, Selection::on(&self.entries));
        if previous.len() > IN_PLACE {
            discard(previous);
        }
    }

    pub fn select_only(&mut self, path: PathBuf) {
        self.drop_selection();
        self.selection.insert(path.clone());
        self.cursor = Some(path.clone());
        self.anchor = Some(path);
    }

    pub fn toggle_select(&mut self, path: PathBuf) {
        if self.single && !self.selection.contains(&path) {
            return self.select_only(path);
        }
        self.selection.rebase(&self.entries);
        if self.selection.contains(&path) {
            self.selection.remove(&path);
        } else {
            self.selection.insert(path.clone());
        }
        self.cursor = Some(path.clone());
        self.anchor = Some(path);
    }

    pub fn select_range_to(&mut self, path: PathBuf) {
        if self.single {
            return self.select_only(path);
        }
        let Some(anchor) = self.anchor.as_ref().or(self.cursor.as_ref()) else {
            self.select_only(path);
            return;
        };
        let row_of = |target: &Path| self.shown.row_of(self.entries.position(target)?);
        let Some(a) = row_of(anchor) else {
            self.select_only(path);
            return;
        };
        let Some(b) = row_of(&path) else {
            return;
        };
        self.selection.rebase(&self.entries);
        for row in &self.shown.rows[a.min(b)..=a.max(b)] {
            if let Row::Entry(i) = row {
                self.selection.mark(*i);
            }
        }
        self.cursor = Some(path);
    }

    pub fn move_cursor(&mut self, delta: isize, how: CursorMove) {
        let last = self.shown.order.len().saturating_sub(1);
        let current = self
            .cursor
            .as_ref()
            .and_then(|path| self.visible_place(path));
        let next = match current {
            Some(current) => current.saturating_add_signed(delta).min(last),
            None if delta >= isize::MAX / 4 => last,
            None => 0,
        };
        self.move_cursor_to(next, how);
    }

    pub fn move_cursor_to(&mut self, place: usize, how: CursorMove) {
        let last = self.shown.order.len().saturating_sub(1);
        let Some(path) = self
            .nth_visible(place.min(last))
            .map(|i| self.entries[i].path())
        else {
            return;
        };
        match how {
            CursorMove::Select => self.select_only(path),
            CursorMove::Extend => self.select_range_to(path),
            CursorMove::Focus => {
                self.cursor = Some(path);
            }
        }
    }

    pub fn toggle_cursor(&mut self) {
        if let Some(path) = self.cursor.clone() {
            self.toggle_select(path);
        }
    }

    pub fn shows_focus_ring(&self, path: &Path) -> bool {
        self.cursor.as_deref() == Some(path) && !self.selection.contains(path)
    }

    pub fn select_all(&mut self) {
        if self.single {
            return;
        }
        let mut every = Selection::on(&self.entries);
        for &i in &self.shown.order {
            every.mark(i);
        }
        self.selection = every;
        if self.cursor.is_none() {
            self.cursor = self.first_path();
        }
        if self.selection.is_empty()
            && let Some(cursor) = self.cursor.clone()
        {
            self.selection.insert(cursor);
        }
    }

    pub fn invert_selection(&mut self) {
        if self.single {
            return;
        }
        self.selection.rebase(&self.entries);
        let mut inverted = Selection::on(&self.entries);
        let mut first = None;
        for row in &self.shown.rows {
            if let Row::Entry(i) = row
                && !self.selection.has(*i)
            {
                first = first.or(Some(*i));
                inverted.mark(*i);
            }
        }
        self.selection = inverted;
        if self.selection.is_empty() {
            self.cursor = None;
            self.anchor = None;
        } else if self
            .cursor
            .as_ref()
            .is_none_or(|c| !self.selection.contains(c))
        {
            self.cursor = first.map(|i| self.entries[i].path());
            self.anchor = self.cursor.clone();
        }
    }

    fn follow_renamed(&mut self, entries: &Entries) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut waiting = std::mem::take(&mut self.renamed);
        waiting.retain_mut(|renamed| {
            if entries.find(&renamed.from).is_some() {
                return true;
            }
            renamed.lost |= self.selection.contains(&renamed.from);
            let wanted = renamed.lost
                && (self.selection.is_empty() || self.selection.contains(&renamed.from));
            if entries.find(&renamed.to).is_none() {
                return true;
            }
            if wanted {
                found.push(renamed.to.clone());
            }
            false
        });
        self.renamed = waiting;
        found
    }

    fn neighbour(&self, entries: &Entries) -> Option<PathBuf> {
        if entries.find(self.cursor.as_ref()?).is_some() {
            return None;
        }
        self.nearby().find(|path| entries.find(path).is_some())
    }

    fn nearby(&self) -> impl Iterator<Item = PathBuf> {
        let place = self
            .cursor
            .as_ref()
            .and_then(|cursor| self.visible_place(cursor));
        place
            .into_iter()
            .flat_map(|place| {
                let after = place + 1..(place + 1 + NEIGHBOUR_REACH).min(self.shown.order.len());
                let before = (place.saturating_sub(NEIGHBOUR_REACH)..place).rev();
                after.chain(before)
            })
            .filter_map(|place| self.entries.get(self.nth_visible(place)?))
            .map(Entry::path)
    }

    fn retain_listing_selection(&mut self) {
        if self.selection.len() <= IN_PLACE {
            self.selection.rebase(&self.entries);
            self.selection.drop_missing();
        }
        let present = |path: &PathBuf| self.entries.position(path).is_some();
        if self.cursor.as_ref().is_some_and(|p| !present(p)) {
            self.cursor = None;
        }
        if self.anchor.as_ref().is_some_and(|p| !present(p)) {
            self.anchor = self.cursor.clone();
        }
    }

    pub fn clear_search_state(&mut self) {
        self.search = None;
        if let Some((entries, shown)) = self.search_backup.take() {
            self.replace_entries(entries, shown);
            self.retain_listing_selection();
        }
        if !self.shown.follows(&self.how()) {
            self.rebuild_rows();
        }
        self.retain_shown();
    }

    pub fn clear_selection(&mut self) {
        self.drop_selection();
        self.cursor = None;
        self.anchor = None;
    }

    pub fn view_folder_state(&self, config: &Config) -> FolderView {
        FolderView {
            view_mode: match self.view {
                ViewMode::Grid => "grid".into(),
                ViewMode::List => "list".into(),
                ViewMode::Miller => "miller".into(),
            },
            sort_by: self.sort.key,
            descending: self.sort.descending,
            group_by: self.group,
            show_hidden: self.show_hidden,
            miller_width: config.views.miller_column_width,
        }
    }
}

fn list_options(
    config: &Config,
    show_hidden: bool,
    archive_password: Option<String>,
) -> ListOptions {
    ListOptions {
        show_hidden,
        show_backups: config.views.show_backups,
        follow_links: config.advanced.follow_symlinks,
        archive_password,
    }
}

fn split_pane(source: &Pane, id: u64, config: &Config) -> Pane {
    let mut pane = Pane::new(id, source.location.clone(), config);
    pane.view = source.view;
    pane.sort = source.sort;
    pane.group = source.group;
    pane.show_hidden = source.show_hidden;
    pane.archive_password = source.archive_password.clone();
    pane.clear_selection();
    pane
}

pub struct Tab {
    pub id: u64,
    pub panes: Vec<Pane>,
    pub active: usize,
    pub split_ratio: f32,
}

impl Tab {
    pub fn new(pane: Pane) -> Tab {
        Tab {
            id: crate::services::next_id(),
            panes: vec![pane],
            active: 0,
            split_ratio: 0.5,
        }
    }

    pub fn detached(&self, window: u64) -> Tab {
        let panes: Vec<Pane> = self
            .panes
            .iter()
            .enumerate()
            .map(|(index, pane)| pane.detached(window * 16 + index as u64 + 1))
            .collect();
        Tab {
            id: crate::services::next_id(),
            active: self.active.min(panes.len().saturating_sub(1)),
            panes,
            split_ratio: self.split_ratio,
        }
    }

    pub fn active_pane(&self) -> &Pane {
        &self.panes[self.active.min(self.panes.len() - 1)]
    }

    pub fn active_pane_mut(&mut self) -> &mut Pane {
        let index = self.active.min(self.panes.len() - 1);
        &mut self.panes[index]
    }

    pub fn title(&self) -> String {
        self.active_pane().location.title()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Leaving {
    Stopping { since: std::time::Instant },
    Background,
}

pub struct Renamed {
    pub from: PathBuf,
    pub to: PathBuf,
    pub lost: bool,
}

impl Renamed {
    pub fn new(from: PathBuf, to: PathBuf) -> Self {
        Self {
            from,
            to,
            lost: false,
        }
    }
}

#[derive(Clone, Debug)]
pub enum RenameProblem {
    Find(String),
    Replace(String),
}

pub enum Dialog {
    Quit,
    ReplaceSave(Vec<PathBuf>),
    BatchRename {
        find: TextEdit,
        replace: TextEdit,
        regex: bool,
        keep_ext: bool,
        problem: Option<RenameProblem>,
    },
    ConfirmDelete {
        targets: Vec<tally_core::operations::DeleteTarget>,
        in_trash: bool,
        no_trash: bool,
    },
    EmptyTrash {
        targets: Vec<tally_core::operations::DeleteTarget>,
        size: u64,
    },
    Properties {
        entry: Entry,
        info: Option<MediaInfo>,
        measured: bool,
    },
    SelectionProperties,
    RestoreItem(Box<Entry>),
    ClearRecent,
    Conflict {
        conflict: Conflict,
        apply_to_all: bool,
    },
    Password {
        action: PendingArchive,
        edit: TextEdit,
        wrong: bool,
    },
    RemoteAuth {
        id: u64,
        form: Box<crate::auth::Form>,
    },
    Compress {
        name: TextEdit,
        format: ArchiveFormat,
        compression: Compression,
        password: TextEdit,
        sources: Vec<PathBuf>,
        error: Option<String>,
    },
    ExtractTo {
        path: TextEdit,
        archive: PathBuf,
        members: Option<Vec<String>>,
    },
    Unlock {
        drive: Drive,
        edit: TextEdit,
        error: Option<String>,
    },
    Eject {
        drive: Drive,
    },
    EjectTrash {
        drive: Drive,
        count: usize,
        size: u64,
    },
    EjectWarning {
        drive: Drive,
        error: String,
    },
    OpenWith {
        paths: Vec<PathBuf>,
    },
    PluginInput {
        plugin_id: String,
        action_id: String,
        input: tally_core::plugins::InputDef,
        edit: TextEdit,
        paths: Vec<PathBuf>,
        folder: Option<PathBuf>,
        surface: tally_core::plugins::MenuSurface,
        error: Option<String>,
    },
    Drop {
        paths: Vec<PathBuf>,
        dest: PathBuf,
    },
    ErrorDetails {
        report: crate::diagnostics::ErrorReport,
        copy_state: rune_kit::CopyButtonState,
        copy_error: Option<String>,
    },
    LocalSendPin {
        peer: tally_core::nearby::localsend::LocalSendPeer,
        paths: Vec<PathBuf>,
        edit: TextEdit,
        wrong: bool,
    },
    IncomingTransfer {
        offer: Box<tally_core::nearby::localsend::IncomingOffer>,
        dest: TextEdit,
    },
    ConnectServer(Box<crate::nearby::ConnectForm>),
    SendFilesTo(Box<crate::nearby::SendFilesDialog>),
}

pub enum PendingArchive {
    Extract {
        archive: PathBuf,
        members: Option<Vec<String>>,
        named: Vec<(String, String)>,
        dest: PathBuf,
    },
    Browse {
        pane: u64,
        source: PathBuf,
    },
    Open {
        location: tally_core::location::ArchiveLocation,
        name: String,
    },
    Continue {
        record: PathBuf,
        archive: PathBuf,
    },
}

impl PendingArchive {
    pub fn archive(&self) -> &Path {
        match self {
            Self::Extract { archive, .. } | Self::Continue { archive, .. } => archive,
            Self::Browse { source, .. } => source,
            Self::Open { location, .. } => &location.source,
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Playhead {
    pub at: u64,
    pub playing: bool,
    pub loading: bool,
    pub failed: bool,
    pub late: bool,
}

pub struct Glance {
    pub entry: Entry,
    pub index: usize,
    pub zoom: ImageZoom,
    pub paper: crate::glance::Paper,
    pub content: GlanceContent,
    pub player: Option<Player>,
    pub playhead: Playhead,
    pub member: Option<PathBuf>,
    pub opened: std::time::Instant,
    pub settled: bool,
    pub ahead: crate::glance::Ahead,
}

impl Glance {
    pub fn new(entry: Entry, index: usize, ahead: crate::glance::Ahead) -> Self {
        Self {
            entry,
            index,
            zoom: ImageZoom::new(),
            paper: Default::default(),
            content: GlanceContent::Loading,
            player: None,
            playhead: Default::default(),
            member: None,
            opened: std::time::Instant::now(),
            settled: false,
            ahead,
        }
    }

    pub fn listed_path(&self) -> PathBuf {
        self.member.clone().unwrap_or_else(|| self.entry.path())
    }
}

pub enum GlanceContent {
    Loading,
    Image {
        image: Image,
    },
    Text {
        content: crate::glance::Document,
        cut: bool,
    },
    Table(crate::table::Table),
    Video,
    Error(String),
}

pub struct ToastState {
    pub title: String,
    pub detail: Option<String>,
    pub error: Option<crate::diagnostics::ErrorReport>,
    pub again: Option<(u64, tally_core::task::Retry)>,
}

#[derive(Default)]
pub struct ChooserFilter {
    globs: Vec<globset::GlobMatcher>,
    types: Vec<String>,
    directory: bool,
}

impl ChooserFilter {
    pub fn new(filter: Option<&crate::services::PortalFilter>, directory: bool) -> Self {
        let mut result = Self {
            directory,
            ..Default::default()
        };
        if let Some((_, patterns)) = filter {
            for (kind, pattern) in patterns {
                match kind {
                    0 => {
                        if let Ok(glob) = globset::GlobBuilder::new(pattern)
                            .backslash_escape(true)
                            .build()
                        {
                            result.globs.push(glob.compile_matcher())
                        }
                    }
                    1 => result.types.push(pattern.clone()),
                    _ => (),
                }
            }
        }
        result
    }

    pub fn allows(&self, entry: &Entry) -> bool {
        if entry.is_dir_like() {
            return true;
        }
        if self.directory {
            return false;
        }
        (self.globs.is_empty() && self.types.is_empty())
            || self
                .globs
                .iter()
                .any(|g| g.is_match(std::path::Path::new(entry.raw_name())))
            || (!self.types.is_empty()
                && entry.mime().is_some_and(|m| {
                    self.types
                        .iter()
                        .any(|t| tally_core::xdg::matches_mime(m, t))
                }))
    }
}

pub struct ChooserState {
    pub filter: Arc<ChooserFilter>,
    pub open_select: Option<usize>,
    pub request: PortalRequest,
    pub reply: Sender<PortalResponse>,
    pub name: TextEdit,
    pub name_error: Option<SaveNameError>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveNameError {
    Empty,
    Separator,
    Control,
    Reserved,
    TooLong,
    Folder,
    ReadOnlyFolder,
    ReadOnlyFile,
}

impl SaveNameError {
    pub fn message(self) -> &'static str {
        match self {
            SaveNameError::Empty => "Enter a file name",
            SaveNameError::Separator => "File names can’t contain “/”",
            SaveNameError::Control => "File names can’t contain hidden control characters",
            SaveNameError::Reserved => "“.” and “..” can’t be used as file names",
            SaveNameError::TooLong => "This name is too long for this folder",
            SaveNameError::Folder => "A folder already has this name",
            SaveNameError::ReadOnlyFolder => "You can’t save in this folder",
            SaveNameError::ReadOnlyFile => "You can’t replace this file",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveTarget {
    New(PathBuf),
    Replace(PathBuf),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveStep {
    Stay,
    Refuse(String, SaveNameError),
    Confirm(Vec<PathBuf>),
    Accept(Vec<PathBuf>),
}

#[derive(Debug)]
pub enum SavePlan {
    Step(SaveStep),
    Invalid(SaveNameError),
}

pub fn plan_save(
    dir: &Path,
    files: &[String],
    typed: &str,
    confirmed: Option<&[PathBuf]>,
) -> SavePlan {
    if !files.is_empty() {
        return SavePlan::Step(save_files_step(dir, files, confirmed));
    }
    match save_target(dir, typed) {
        Err(error) => SavePlan::Invalid(error),
        Ok(SaveTarget::New(path)) => SavePlan::Step(SaveStep::Accept(vec![path])),
        Ok(SaveTarget::Replace(path)) => {
            let paths = vec![path];
            SavePlan::Step(if confirmed == Some(paths.as_slice()) {
                SaveStep::Accept(paths)
            } else {
                SaveStep::Confirm(paths)
            })
        }
    }
}

fn save_files_step(dir: &Path, names: &[String], confirmed: Option<&[PathBuf]>) -> SaveStep {
    let mut paths = Vec::with_capacity(names.len());
    let mut existing = Vec::new();
    for name in names {
        match save_path(dir, name) {
            Ok(SaveTarget::New(path)) => paths.push(path),
            Ok(SaveTarget::Replace(path)) => {
                existing.push(path.clone());
                paths.push(path);
            }
            Err(error) => return SaveStep::Refuse(name.clone(), error),
        }
    }
    if existing.is_empty() || confirmed == Some(existing.as_slice()) {
        SaveStep::Accept(paths)
    } else {
        SaveStep::Confirm(existing)
    }
}

pub fn name_max(dir: &Path) -> usize {
    rustix::fs::statvfs(dir)
        .ok()
        .and_then(|s| usize::try_from(s.f_namemax).ok())
        .filter(|&n| n > 0)
        .unwrap_or(tally_core::operations::NAME_MAX_BYTES)
}

pub fn save_name_error(dir: &Path, name: &str) -> Option<SaveNameError> {
    if name.is_empty() {
        Some(SaveNameError::Empty)
    } else if name.contains('/') {
        Some(SaveNameError::Separator)
    } else if name.chars().any(char::is_control) {
        Some(SaveNameError::Control)
    } else if name == "." || name == ".." {
        Some(SaveNameError::Reserved)
    } else if name.len() > name_max(dir) {
        Some(SaveNameError::TooLong)
    } else {
        None
    }
}

pub fn save_target(dir: &Path, typed: &str) -> Result<SaveTarget, SaveNameError> {
    save_path(dir, typed.trim())
}

fn save_path(dir: &Path, name: &str) -> Result<SaveTarget, SaveNameError> {
    if let Some(error) = save_name_error(dir, name) {
        return Err(error);
    }
    let path = dir.join(name);
    if path.is_dir() {
        return Err(SaveNameError::Folder);
    }
    let access = rustix::fs::Access::WRITE_OK;
    let writable = |path: &Path| rustix::fs::access(path, access).is_ok();
    if path.symlink_metadata().is_err() {
        return if writable(dir) {
            Ok(SaveTarget::New(path))
        } else {
            Err(SaveNameError::ReadOnlyFolder)
        };
    }
    if writable(dir) || writable(&path) {
        Ok(SaveTarget::Replace(path))
    } else {
        Err(SaveNameError::ReadOnlyFile)
    }
}

pub fn mnemonic_label(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    let mut chars = label.chars();
    while let Some(c) = chars.next() {
        if c != '_' {
            out.push(c);
        } else if let Some(next) = chars.next() {
            out.push(next);
        }
    }
    out
}

impl ChooserState {
    pub fn follow(&mut self, plan: SavePlan) -> SaveStep {
        match plan {
            SavePlan::Step(step) => step,
            SavePlan::Invalid(error) => {
                self.name_error = Some(error);
                self.name.focused = true;
                SaveStep::Stay
            }
        }
    }

    #[cfg(test)]
    fn save_step(&mut self, dir: &Path, confirmed: Option<&[PathBuf]>) -> SaveStep {
        let plan = plan_save(dir, &self.request.files, &self.name.text, confirmed);
        self.follow(plan)
    }

    pub fn name_changed(&mut self) {
        self.name_error = None;
    }

    pub fn cancel_replace(&mut self) {
        self.name.focused = true;
    }
}

fn chooser_start(request: &PortalRequest, config: &Config, last: Option<&str>) -> Location {
    if let Some(folder) = request.current_folder.as_deref() {
        return Location::from_input(folder, None);
    }
    if config.chooser.start_folder == ChooserStart::Last
        && let Some(last) = last
    {
        return Location::from_input(last, None);
    }
    Location::home()
}

fn normalize_chooser(request: &mut PortalRequest) -> ChooserFilter {
    if request.current_filter.is_none() {
        request.current_filter = request.filters.first().cloned();
    }
    if let Some(filter) = &request.current_filter
        && !request.filters.contains(filter)
    {
        request.filters.insert(0, filter.clone());
    }
    for (_, _, options, selected) in &mut request.choices {
        if options.is_empty() {
            if selected != "true" {
                *selected = "false".into();
            }
        } else if !options.iter().any(|(id, _)| id == selected) {
            *selected = options[0].0.clone();
        }
    }
    ChooserFilter::new(request.current_filter.as_ref(), request.directory)
}

pub fn stem_selected(name: String, folder: bool) -> TextEdit {
    let stem = match name.rfind('.') {
        Some(dot) if dot > 0 && !folder => dot,
        _ => name.len(),
    };
    let mut edit = TextEdit::new(name);
    edit.anchor = 0;
    edit.focus = stem;
    edit
}

pub fn stray(edit: &mut TextEdit) -> &mut TextEdit {
    *edit = TextEdit::default();
    edit
}

#[derive(Clone, Copy)]
pub struct CursorSeat {
    pub pane: u64,
    pub entry: u64,
    pub row: usize,
    pub sort: Option<Sort>,
    pub group: GroupKey,
}

pub struct Ui {
    pub changes: Option<crate::watch::Changes>,
    pub thumbnail_settings: tally_core::config::Thumbnails,
    pub view_settings: tally_core::config::Views,
    pub id: u64,
    pub services: Arc<Services>,
    pub tabs: Vec<Tab>,
    pub active_tab: usize,
    pub focus: FocusArea,
    pub sidebar_open: bool,
    pub sidebar_width: f32,
    pub scale_seen: f32,
    pub preview_open: bool,
    pub preview_width: f32,
    pub location_edit: Option<TextEdit>,
    pub location_suggestions: Vec<String>,
    pub location_suggestion: Option<String>,
    pub location_highlight: Option<usize>,
    pub location_suggest_query: Option<String>,
    pub search_edit: TextEdit,
    pub search_pane: Option<u64>,
    pub search_open: bool,
    pub search_scope: TypingMode,
    pub palette: Option<crate::palette::PaletteState>,
    pub send_picker: Option<crate::nearby::SendPickerState>,
    pub moving: Option<PathSet>,
    pub nearby: crate::nearby::NearbyState,
    pub glance: Option<Glance>,
    pub dialog: Option<Dialog>,
    pub context_menu: Option<crate::menus::ContextMenuState>,
    pub field_menu: Option<rune::FieldMenuRequest>,
    pub tab_drops: crate::tabs::TabDrops,
    pub menus: crate::menus::Menus,
    pub settings: Option<crate::settings::SettingsState>,
    pub operations_open: bool,
    pub cancelling_jobs: HashSet<u64>,
    pub jobs: Vec<JobView>,
    pub jobs_shown: Vec<(bool, bool, u64)>,
    pub conflicts: Vec<crate::services::Question>,
    pub unfinished: Vec<tally_core::journal::Unfinished>,
    pub locked: std::collections::VecDeque<(PendingArchive, bool)>,
    pub untrashable: std::collections::VecDeque<Vec<tally_core::operations::DeleteTarget>>,
    pub arrivals: Vec<crate::arrivals::Arrival>,
    pub templates: Vec<PathBuf>,
    pub name_next: Option<PathBuf>,
    pub away: bool,
    pub closed: bool,
    pub tab_revealed: (usize, usize),
    pub sidebar_tucked: bool,
    pub preview_tucked: bool,
    pub leaving: Option<Leaving>,
    pub overlay_was_open: bool,
    pub ring_before: bool,
    pub focus_lost: bool,
    pub cursor_seat: Option<CursorSeat>,
    pub toasts: rune_kit::ToastStack<ToastState>,
    pub toast_clock: Instant,
    pub toast_hovered: bool,
    pub toast_focused: bool,
    pub chooser: Option<ChooserState>,
    pub chooser_request: Option<u64>,
    pub icon_size: Option<f32>,
    pub trash_hovered: bool,
    pub spring: Option<(SpringTarget, Instant)>,
    pub dragging: Selection,
    pub carried: Option<PathSet>,
    pub marquee: Option<crate::marquee::Marquee>,
    pub status_note: Option<StatusNote>,
    pub chooser_mode: bool,
    pub title_override: Option<String>,
    pub pending_select: Option<PathBuf>,
    pub inline_edit: Option<InlineEdit>,
    pub access_edit: Option<AccessEdit>,
    pub stray: TextEdit,
    pub stray_zoom: ImageZoom,
    pub stray_recorder: rune_kit::ShortcutRecorderState,
    pub drives: Vec<Drive>,
    pub remote_mounts: Vec<(String, String)>,
    pub network_mounts: Vec<tally_core::mounts::NetworkMount>,
    pub managed_mounts: Vec<tally_core::nearby::connect::ManagedMount>,
    pub cloud_remotes: Vec<tally_core::nearby::rclone::CloudRemote>,
    pub dropbox_folders: Vec<tally_core::nearby::rclone::DropboxFolder>,
    pub missing: tally_core::needs::Missing,
    pub waiting_for_files: bool,
    pub hosting: Option<Instant>,
    pub first_command: Option<AppCommand>,
    pub window_focused: std::cell::Cell<bool>,
    pub drive_busy: HashSet<PathBuf>,
    pub remote_busy: HashSet<String>,
    pub bookmarks: Vec<tally_core::xdg::Bookmark>,
    pub places: Arc<Vec<(String, PathBuf)>>,
    pub folder_tree: TreeModel<FileNode<()>>,
    pub folder_tree_ready: bool,
    pub folder_tree_run: u64,
    pub history_job: Option<u64>,
    pub history_steps: std::collections::VecDeque<crate::services::HistoryDirection>,
    pub open_with_apps: Vec<tally_core::xdg::AppEntry>,
    pub open_with_default: Option<String>,
    pub open_with_filter: TextEdit,
    pub open_with_height: f32,
    pub open_with_selected: usize,
    pub window_size: [f32; 2],
    pub last_frame_size: [f32; 2],
    pub typeahead: String,
    pub typeahead_at: Option<Instant>,
    pub vim: crate::keys::vim::State,
    pub closed_tabs: Vec<Location>,
}

pub struct PathSet {
    files: Vec<PathBuf>,
    members: HashSet<PathBuf>,
    parents: HashSet<PathBuf>,
    orphan: bool,
    remote: bool,
    seen: Cell<usize>,
}

impl PathSet {
    pub fn new(files: Vec<PathBuf>) -> PathSet {
        let mut members = HashSet::with_capacity(files.len());
        let mut parents = HashSet::new();
        let mut orphan = false;
        let mut remote = false;
        let mut last = None;
        for file in &files {
            members.insert(file.clone());
            match file.parent() {
                Some(parent) if last != Some(parent.as_os_str()) => {
                    last = Some(parent.as_os_str());
                    if !parents.contains(parent) {
                        parents.insert(parent.to_path_buf());
                    }
                }
                Some(_) => {}
                None => orphan = true,
            }
            remote |= tally_core::operations::is_remote(file);
        }
        PathSet {
            files,
            members,
            parents,
            orphan,
            remote,
            seen: Cell::new(0),
        }
    }

    pub fn files(&self) -> &[PathBuf] {
        &self.files
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.members.contains(path)
    }

    pub fn holds(&self, dest: &Path) -> bool {
        dest.ancestors().any(|folder| self.members.contains(folder))
            || self.members.contains(Path::new(""))
    }

    pub fn has_child_in(&self, dest: &Path) -> bool {
        self.parents.contains(dest)
    }

    pub fn all_in(&self, dest: &Path) -> bool {
        !self.orphan && self.parents.len() <= usize::from(self.parents.contains(dest))
    }

    pub fn parents(&self) -> impl Iterator<Item = Option<&Path>> {
        self.parents
            .iter()
            .map(|parent| Some(parent.as_path()))
            .chain(self.orphan.then_some(None))
    }

    pub fn has_remote(&self) -> bool {
        self.remote
    }

    fn is(&self, files: &[PathBuf]) -> bool {
        if files.len() != self.files.len()
            || files.first() != self.files.first()
            || files.last() != self.files.last()
        {
            return false;
        }
        let at = files.as_ptr().addr();
        if self.seen.get() == at {
            return true;
        }
        let same = files == self.files;
        if same {
            self.seen.set(at);
        }
        same
    }
}

fn remember_closed(closed: &mut Vec<Location>, tab: &Tab) {
    closed.push(tab.active_pane().location.clone());
    if closed.len() > 20 {
        closed.remove(0);
    }
}

impl Ui {
    pub fn modal_open(&self) -> bool {
        self.palette.is_some()
            || self.send_picker.is_some()
            || self.glance.is_some()
            || self.dialog.is_some()
            || self.settings.is_some()
    }

    pub fn moving_away(&self, path: &Path) -> bool {
        self.moving
            .as_ref()
            .is_some_and(|moving| moving.contains(path))
    }

    pub fn carried_as(&self, files: &[PathBuf]) -> Option<&PathSet> {
        self.carried.as_ref().filter(|carried| carried.is(files))
    }

    pub fn managed_mount_path(&self, remote: &str) -> Option<PathBuf> {
        self.managed_mounts.iter().find_map(|m| match &m.kind {
            tally_core::nearby::connect::ManagedKind::Rclone { remote: r } if r == remote => {
                Some(m.mountpoint.clone())
            }
            _ => None,
        })
    }

    pub fn is_managed_mount(&self, path: &Path) -> bool {
        self.managed_mounts.iter().any(|m| m.mountpoint == path)
    }

    pub fn new(initial: Option<Location>, chooser: Option<ChooserState>) -> Ui {
        let services = Services::global();
        let config = services.config();
        let id = services.registry.next_id();
        let location = initial.unwrap_or_else(Location::home);
        let mut pane = Pane::new(id * 16 + 1, location, &config);
        if let Some(chooser) = &chooser {
            pane.view = config.chooser.view_mode;
            pane.sort.key = config.chooser.sort_by;
            pane.sort.descending = config.chooser.sort_descending;
            pane.show_hidden = chooser
                .request
                .show_hidden
                .unwrap_or(config.chooser.show_hidden);
            pane.auto_select = false;
            pane.single = !chooser.request.multiple;
        }
        let mut ui = Ui::with_tabs(id, services, &config, chooser, vec![Tab::new(pane)]);
        ui.start_listing();
        ui
    }

    pub fn detached_tab(tab: &Tab) -> Ui {
        let services = Services::global();
        let config = services.config();
        let id = services.registry.next_id();
        let mut ui = Ui::with_tabs(id, services, &config, None, vec![tab.detached(id)]);
        ui.load_detached_panes(&config);
        ui
    }

    pub fn detached_pane(pane: &Pane) -> Ui {
        let services = Services::global();
        let config = services.config();
        let id = services.registry.next_id();
        let tab = Tab::new(pane.detached(id * 16 + 1));
        let mut ui = Ui::with_tabs(id, services, &config, None, vec![tab]);
        ui.load_detached_panes(&config);
        ui
    }

    fn load_detached_panes(&mut self, config: &Config) {
        for index in 0..self.tab().panes.len() {
            let id = self.tab().panes[index].id;
            self.request_listing(id, config);
        }
    }

    fn with_tabs(
        id: u64,
        services: Arc<Services>,
        config: &Config,
        chooser: Option<ChooserState>,
        tabs: Vec<Tab>,
    ) -> Ui {
        let chooser_request = chooser.as_ref().map(|c| c.request.id);
        let chooser_mode = chooser.is_some();
        let mut ui = Ui {
            changes: None,
            thumbnail_settings: config.thumbnails.clone(),
            view_settings: config.views.clone(),
            id,
            services,
            tabs,
            active_tab: 0,
            focus: FocusArea::View,
            tab_drops: Default::default(),
            sidebar_open: config.appearance.show_sidebar
                && config.appearance.window_width >= crate::view::NARROW_WIDTH,
            sidebar_width: config
                .appearance
                .sidebar_width
                .clamp(crate::view::SIDEBAR_MIN, crate::view::SIDEBAR_MAX),
            scale_seen: 1.0,
            preview_open: if chooser_mode {
                config.chooser.show_preview
            } else {
                config.appearance.show_preview
            },
            preview_width: config.appearance.preview_width.clamp(
                crate::view::PREVIEW_MIN_WIDTH,
                crate::view::PREVIEW_MAX_WIDTH,
            ),
            location_edit: None,
            location_suggestions: Vec::new(),
            location_suggestion: None,
            location_highlight: None,
            location_suggest_query: None,
            search_edit: TextEdit::new(""),
            search_pane: None,
            search_open: false,
            search_scope: config.general.typing,
            palette: None,
            send_picker: None,
            moving: None,
            nearby: crate::nearby::NearbyState::default(),
            glance: None,
            dialog: None,
            context_menu: None,
            field_menu: None,
            menus: crate::menus::Menus::default(),
            settings: None,
            operations_open: false,
            cancelling_jobs: HashSet::new(),
            jobs: Vec::new(),
            jobs_shown: Vec::new(),
            conflicts: Vec::new(),
            unfinished: Vec::new(),
            locked: Default::default(),
            untrashable: Default::default(),
            arrivals: Default::default(),
            templates: Default::default(),
            name_next: None,
            away: false,
            closed: false,
            tab_revealed: (0, 1),
            preview_tucked: false,
            sidebar_tucked: config.appearance.show_sidebar
                && config.appearance.window_width < crate::view::NARROW_WIDTH,
            leaving: None,
            overlay_was_open: false,
            ring_before: false,
            focus_lost: false,
            cursor_seat: None,
            toasts: Default::default(),
            toast_clock: Instant::now(),
            toast_hovered: false,
            toast_focused: false,
            chooser,
            chooser_request,
            icon_size: None,
            trash_hovered: false,
            spring: None,
            dragging: Selection::default(),
            carried: None,
            marquee: None,
            status_note: None,
            chooser_mode,
            title_override: None,
            pending_select: None,
            inline_edit: None,
            access_edit: None,
            stray: TextEdit::default(),
            stray_zoom: ImageZoom::new(),
            stray_recorder: rune_kit::ShortcutRecorderState::new(None),
            drives: Vec::new(),
            remote_mounts: Vec::new(),
            network_mounts: Vec::new(),
            managed_mounts: Vec::new(),
            cloud_remotes: Vec::new(),
            dropbox_folders: Vec::new(),
            missing: Default::default(),
            waiting_for_files: false,
            hosting: None,
            first_command: None,
            window_focused: std::cell::Cell::new(true),
            drive_busy: HashSet::new(),
            remote_busy: HashSet::new(),
            bookmarks: Vec::new(),
            places: Default::default(),
            folder_tree: rune_kit::FileTree::new().build(Vec::<(String, ())>::new()),
            folder_tree_ready: false,
            folder_tree_run: 0,
            history_job: None,
            history_steps: std::collections::VecDeque::new(),
            open_with_apps: Vec::new(),
            open_with_default: None,
            open_with_filter: TextEdit::new(""),
            open_with_height: 0.0,
            open_with_selected: 0,
            window_size: [
                config.appearance.window_width,
                config.appearance.window_height,
            ],
            last_frame_size: [0.0, 0.0],
            typeahead: String::new(),
            typeahead_at: None,
            vim: Default::default(),
            closed_tabs: Vec::new(),
        };
        ui.tuck_panels();
        ui.update_window_info();
        ui
    }

    pub fn new_host() -> Ui {
        let mut ui = Ui::new(None, None);
        ui.hosting = Some(Instant::now());
        ui.services.registry.remove(ui.id);
        ui
    }

    pub fn new_chooser(request: PortalRequest, reply: Sender<PortalResponse>) -> Ui {
        let services = Services::global();
        let config = services.config();
        let last = services.state.lock().last_chooser_folder.clone();
        let start = chooser_start(&request, &config, last.as_deref());
        let mut request = request;
        let filter = normalize_chooser(&mut request);
        let mut name = stem_selected(request.current_name.clone().unwrap_or_default(), false);
        name.focused = true;
        Ui::new(
            Some(start),
            Some(ChooserState {
                filter: Arc::new(filter),
                open_select: None,
                request,
                reply,
                name,
                name_error: None,
            }),
        )
    }

    pub fn nothing_to_choose(&self) -> Option<&'static str> {
        let request = &self.chooser.as_ref()?.request;
        if request.save {
            return None;
        }
        if request.directory {
            return Some("No folders here");
        }
        let (_, patterns) = request.current_filter.as_ref()?;
        let anything = patterns
            .iter()
            .any(|(_, pattern)| matches!(pattern.as_str(), "*" | "*/*"));
        (!anything).then_some("No files of this type here")
    }

    pub fn offers(&self, location: &Location) -> bool {
        let Some(chooser) = &self.chooser else {
            return true;
        };
        let request = &chooser.request;
        location.is_native() || (location.is_recent() && !request.save && !request.directory)
    }

    pub fn chooser_ready(&self) -> bool {
        let Some(chooser) = &self.chooser else {
            return false;
        };
        let request = &chooser.request;
        if request.save {
            !request.files.is_empty() || !chooser.name.text.trim().is_empty()
        } else {
            request.directory || !self.pane().selection.is_empty()
        }
    }

    pub fn remember_chooser_folder(&mut self) {
        let location = self.pane().location.clone();
        if !location.is_native() {
            return;
        }
        self.services.state.lock().last_chooser_folder = Some(location.display_path());
        self.services.save_state();
    }

    pub fn pane(&self) -> &Pane {
        self.tabs[self.active_tab].active_pane()
    }

    pub fn pane_mut(&mut self) -> &mut Pane {
        self.tabs[self.active_tab].active_pane_mut()
    }

    pub fn tab_index(&self, id: &str) -> Option<usize> {
        let id: u64 = id.parse().ok()?;
        self.tabs.iter().position(|tab| tab.id == id)
    }

    pub fn pane_place(&self, id: u64) -> Option<(usize, usize)> {
        self.tabs.iter().enumerate().find_map(|(index, tab)| {
            let pane = tab.panes.iter().position(|pane| pane.id == id)?;
            Some((index, pane))
        })
    }

    pub fn tab(&self) -> &Tab {
        &self.tabs[self.active_tab]
    }

    pub fn tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active_tab]
    }

    pub fn start_listing(&mut self) {
        let config = self.services.config();
        let id = self.id;
        if self
            .tabs
            .iter()
            .flat_map(|tab| tab.panes.iter())
            .any(|pane| pane.search.is_some())
        {
            self.search_open = false;
            self.search_edit.replace_text("");
            self.search_edit.focused = false;
            for tab in &mut self.tabs {
                for pane in &mut tab.panes {
                    if pane.search.is_some() {
                        self.services.cancel_search(pane.id);
                        pane.clear_search_state();
                        pane.query.clear();
                    }
                }
            }
        }
        let pane_ids: Vec<u64> = self
            .tabs
            .iter()
            .flat_map(|t| t.panes.iter().map(|p| p.id))
            .collect();
        for pane_id in pane_ids {
            self.start_pane_listing(pane_id, &config);
        }
        let _ = id;
    }

    pub fn start_pane_listing(&mut self, pane_id: u64, config: &Config) {
        self.refresh_pane_listing(pane_id, config, None);
    }

    pub fn refresh_pane_listing(
        &mut self,
        pane_id: u64,
        config: &Config,
        changed: Option<Vec<std::ffi::OsString>>,
    ) {
        let saved = if !self.chooser_mode && config.views.remember_folder_views {
            let uri = self
                .find_pane(pane_id)
                .filter(|pane| pane.visited.as_ref() != Some(&pane.location))
                .map(|pane| pane.location.uri());
            uri.and_then(|uri| self.services.state.lock().folder_views.get(&uri).cloned())
        } else {
            None
        };
        let Some(pane) = self.find_pane_mut(pane_id) else {
            return;
        };
        if let Some(view) = saved {
            pane.view = match view.view_mode.as_str() {
                "grid" => ViewMode::Grid,
                "miller" => ViewMode::Miller,
                _ => ViewMode::List,
            };
            pane.sort.key = view.sort_by;
            pane.sort.descending = view.descending;
            pane.group = view.group_by;
            pane.show_hidden = view.show_hidden;
        } else if pane.visited.as_ref() != Some(&pane.location)
            && pane.sort.key == SortKey::Location
            && !pane.shows_location()
        {
            pane.sort = config.sort();
        }
        self.request_listing_with(pane_id, config, changed);
    }

    fn chooser_filter(&self) -> Option<Arc<ChooserFilter>> {
        self.chooser.as_ref().map(|chooser| chooser.filter.clone())
    }

    fn request_listing(&mut self, pane_id: u64, config: &Config) {
        self.request_listing_with(pane_id, config, None);
    }

    fn request_listing_with(
        &mut self,
        pane_id: u64,
        config: &Config,
        changed: Option<Vec<std::ffi::OsString>>,
    ) {
        let (window, filter) = (self.id, self.chooser_filter());
        let Some(pane) = self.find_pane_mut(pane_id) else {
            return;
        };
        pane.loading = true;
        pane.error = None;
        pane.generation += 1;
        let moved = pane.visited.as_ref() != Some(&pane.location);
        if moved {
            pane.visited = Some(pane.location.clone());
            pane.visit += 1;
        }
        let patch = changed
            .filter(|names| {
                !moved
                    && matches!(pane.location, Location::Local(_))
                    && pane.search.is_none()
                    && !pane.entries.is_empty()
                    && pane.entries.detailed()
                    && pane.entries.typed()
                    && names.len() <= tally_core::listing::INCREMENTAL_LIMIT
            })
            .map(|names| crate::services::listings::ListingPatch {
                base: pane.entries.clone(),
                names,
            });
        let request = ListRequest {
            window,
            pane: pane_id,
            generation: pane.generation,
            location: pane.location.clone(),
            opts: list_options(config, pane.show_hidden, pane.archive_password.clone()),
            filter,
            how: pane.how(),
            whole: !pane.entries.is_empty(),
            patch,
        };
        if moved {
            self.services.leave(pane_id);
        }
        self.services.start_listing(request);
        self.start_miller(pane_id, config);
    }

    pub fn start_miller(&mut self, pane_id: u64, config: &Config) {
        let window = self.id;
        let Some(pane) = self.find_pane_mut(pane_id) else {
            return;
        };
        if pane.view != ViewMode::Miller {
            return;
        }
        let show_hidden = pane.show_hidden;
        let sort = pane.sort;
        for (id, location) in pane.reset_miller(config) {
            self.list_column(window, id, location, sort, show_hidden, config);
        }
    }

    pub fn list_column(
        &self,
        window: u64,
        id: u64,
        location: Location,
        sort: Sort,
        show_hidden: bool,
        config: &Config,
    ) {
        self.services.start_listing(ListRequest {
            window,
            pane: id,
            generation: 1,
            location,
            opts: list_options(config, show_hidden, None),
            filter: self.chooser_filter(),
            how: Arrange {
                filter: None,
                sort,
                group: GroupKey::None,
                ranked: false,
            },
            whole: false,
            patch: None,
        });
    }

    pub fn find_pane_mut(&mut self, pane_id: u64) -> Option<&mut Pane> {
        for tab in &mut self.tabs {
            if let Some(pane) = tab.panes.iter_mut().find(|p| p.id == pane_id) {
                return Some(pane);
            }
        }
        None
    }

    pub fn find_pane(&self, pane_id: u64) -> Option<&Pane> {
        for tab in &self.tabs {
            if let Some(pane) = tab.panes.iter().find(|p| p.id == pane_id) {
                return Some(pane);
            }
        }
        None
    }

    pub fn navigate(&mut self, location: Location) {
        if !self.offers(&location) {
            crate::actions::toast(self, crate::actions::NOT_OFFERED, None);
            return;
        }
        if let Some(chooser) = &mut self.chooser {
            chooser.name_changed();
        }
        let config = self.services.config();
        self.vim.leave_folder();
        self.inline_edit = None;
        self.search_open = false;
        self.search_edit.replace_text("");
        self.search_edit.focused = false;
        self.focus = FocusArea::View;
        let picking = self.chooser_mode;
        let pane = self.pane_mut();
        let left = pane.location.clone();
        pane.history_push(location.clone());
        pane.enter_location(location.clone());
        if !picking {
            pane.select_way_back(&left);
        }
        pane.arriving = true;
        if self.window_size[0] < crate::view::NARROW_WIDTH {
            self.sidebar_open = false;
        }
        let pane_id = self.pane().id;
        self.services.cancel_search(pane_id);
        if location.is_network() {
            crate::nearby::refresh(self, false);
        }
        self.start_pane_listing(pane_id, &config);
        self.update_window_info();
    }

    pub fn remember_arrival(&mut self, pane_id: u64) {
        let remembers = self.browses();
        let Some(pane) = self.find_pane_mut(pane_id) else {
            return;
        };
        if pane.error.is_some() || !std::mem::take(&mut pane.arriving) || !remembers {
            return;
        }
        let location = pane.location.clone();
        if let Location::Archive(archive) = &location
            && tally_core::archive::opened_from(&archive.source).is_some()
        {
            return;
        }
        let limit = self.services.config().advanced.recent_locations;
        self.services
            .state
            .lock()
            .remember_location(&location, limit);
        self.services.save_state();
    }

    pub fn go_back(&mut self) {
        self.history_go(false);
    }

    pub fn go_forward(&mut self) {
        self.history_go(true);
    }

    fn history_go(&mut self, forward: bool) {
        self.vim.leave_folder();
        self.inline_edit = None;
        let left = self.pane().location.clone();
        if !self.pane_mut().history_step(forward, |_| true) {
            return;
        }
        if !self.chooser_mode {
            self.pane_mut().select_way_back(&left);
        }
        self.pane_mut().stepping = Some(Stepping { forward });
        self.search_open = false;
        self.search_edit = rune::TextEdit::new("");
        self.reload_current();
        self.update_window_info();
    }

    pub fn skip_missing_stop(&mut self, pane_id: u64) -> bool {
        let Some(pane) = self.find_pane_mut(pane_id) else {
            return false;
        };
        let Some(forward) = pane.drop_missing_stop() else {
            return false;
        };
        if pane.history_step(forward, |_| true) {
            pane.stepping = Some(Stepping { forward });
        } else {
            pane.enter_location(pane.location.clone());
        }
        let config = self.services.config();
        self.start_pane_listing(pane_id, &config);
        true
    }

    pub fn redirect(&mut self, pane_id: u64, location: Location, select: Option<PathBuf>) {
        let config = self.services.config();
        let Some(pane) = self.find_pane_mut(pane_id) else {
            return;
        };
        if pane.leads_back_to(&location) {
            self.skip_missing_stop(pane_id);
            return;
        }
        let kept = std::mem::take(&mut pane.pending_selection);
        pane.enter_location(location);
        pane.history_replace_current();
        pane.pending_selection = select.into_iter().chain(kept).collect();
        self.start_pane_listing(pane_id, &config);
    }

    pub fn arrange_panes(&mut self) {
        let window = self.id;
        for pane in self.tabs.iter_mut().flat_map(|tab| &mut tab.panes) {
            let id = pane.id;
            if pane.stale && pane.arranging.is_none() && pane.can_arrange() {
                let token = next_id();
                pane.stale = false;
                pane.arranging = Some(token);
                let (how, entries) = (pane.how(), pane.entries.clone());
                self.services.offload(
                    window,
                    move || how.apply(&entries),
                    move |ui, _, shown| {
                        if let Some(pane) = ui.find_pane_mut(id)
                            && pane.arranging == Some(token)
                        {
                            let stale = pane.stale;
                            pane.show(shown);
                            pane.stale = stale;
                        }
                    },
                );
            }
            if !pane.loading && pane.settling.is_none() && !pane.selection.based_on(&pane.entries) {
                let token = next_id();
                pane.settling = Some(token);
                let (mut selection, entries) = (pane.selection.clone(), pane.entries.clone());
                let revision = selection.revision();
                self.services.offload(
                    window,
                    move || {
                        selection.rebase(&entries);
                        selection.drop_missing();
                        selection
                    },
                    move |ui, _, selection| {
                        if let Some(pane) = ui.find_pane_mut(id)
                            && pane.settling == Some(token)
                        {
                            pane.settling = None;
                            if pane.selection.revision() == revision {
                                discard(std::mem::replace(&mut pane.selection, selection));
                                pane.retain_shown();
                            }
                        }
                    },
                );
            }
        }
    }

    pub fn reload_current(&mut self) {
        let id = self.pane().id;
        self.services.cancel_search(id);
        if self.pane().search.is_some() {
            crate::actions::clear_search(self);
        }
        self.start_pane_listing(id, &self.services.config());
    }

    pub fn go_up(&mut self) {
        if let Some(parent) = self.pane().location.parent() {
            self.navigate(parent);
        }
    }

    pub fn add_tab(&mut self, location: Location) {
        self.add_tabs([location], true);
    }

    pub fn add_tabs(&mut self, locations: impl IntoIterator<Item = Location>, activate: bool) {
        if self.chooser_mode {
            return;
        }
        let config = self.services.config();
        let previous = self.tabs.len();
        for location in locations {
            let id = self.services.registry.next_id() * 16 + 1;
            let pane = Pane::new(id, location, &config);
            self.tabs.push(Tab::new(pane));
            self.start_pane_listing(id, &config);
        }
        if self.tabs.len() != previous {
            if activate {
                self.active_tab = self.tabs.len() - 1;
            }
            self.update_window_info();
        }
    }

    pub fn close_tab(&mut self, index: usize) {
        if self.tabs.len() <= 1 {
            return;
        }
        if let Some(tab) = self.tabs.get(index) {
            remember_closed(&mut self.closed_tabs, tab);
        }
        self.remove_tab(index);
    }

    pub fn remove_tab(&mut self, index: usize) {
        if self.tabs.len() <= 1 || index >= self.tabs.len() {
            return;
        }
        let removed = self.tabs.remove(index);
        self.tab_drops.forget_split();
        for pane in &removed.panes {
            self.services.leave_pane(pane);
        }
        if index < self.active_tab {
            self.active_tab -= 1;
        }
        self.active_tab = self.active_tab.min(self.tabs.len() - 1);
        self.update_window_info();
    }

    pub fn reopen_tab(&mut self) {
        let Some(location) = self.closed_tabs.pop() else {
            return;
        };
        self.add_tab(location);
    }

    pub fn toggle_split(&mut self) {
        if self.chooser_mode {
            return;
        }
        let config = self.services.config();
        let new_id = self.services.registry.next_id() * 16 + 2;
        let tab = self.tab_mut();
        if tab.panes.len() == 1 {
            let pane = split_pane(&tab.panes[0], new_id, &config);
            tab.panes.push(pane);
            tab.active = 1;
            self.request_listing(new_id, &config);
        } else {
            let active = tab.active.min(tab.panes.len() - 1);
            let kept = tab.panes.remove(active);
            let dropped = std::mem::replace(&mut tab.panes, vec![kept]);
            tab.active = 0;
            for pane in &dropped {
                self.services.leave_pane(pane);
            }
        }
        self.update_window_info();
    }

    pub fn close_pane(&mut self, tab: usize, pane: usize) {
        let Some(tab) = self.tabs.get_mut(tab) else {
            return;
        };
        if tab.panes.len() < 2 || pane >= tab.panes.len() {
            return;
        }
        let removed = tab.panes.remove(pane);
        tab.active = 0;
        self.services.leave_pane(&removed);
        self.update_window_info();
    }

    pub fn swap_panes(&mut self, tab: usize) {
        let Some(tab) = self.tabs.get_mut(tab) else {
            return;
        };
        if tab.panes.len() == 2 {
            tab.panes.swap(0, 1);
            tab.active = 1 - tab.active;
            tab.split_ratio = 1.0 - tab.split_ratio;
        }
        self.update_window_info();
    }

    pub fn search_reach(&self) -> TypingMode {
        match self.search_scope {
            TypingMode::Search if self.pane().location.native_path().is_none() => {
                TypingMode::Filter
            }
            scope => scope,
        }
    }

    pub fn overlay_open(&self) -> bool {
        self.dialog.is_some()
            || !self.conflicts.is_empty()
            || self.glance.is_some()
            || self.palette.is_some()
            || self.send_picker.is_some()
            || self.settings.is_some()
            || self.context_menu.is_some()
            || self.operations_open
            || self.access_edit.is_some()
    }

    pub fn drop_questions(&mut self, job: u64) {
        let asking = self.conflicts.first().is_some_and(|(id, ..)| *id == job);
        self.conflicts.retain(|(id, ..)| *id != job);
        if asking && matches!(self.dialog, Some(Dialog::Conflict { .. })) {
            self.dialog = None;
        }
    }

    pub fn surface_conflict(&mut self) {
        if self.dialog.is_none()
            && let Some((_, conflict, _, _)) = self.conflicts.first()
        {
            self.dialog = Some(Dialog::Conflict {
                conflict: conflict.clone(),
                apply_to_all: false,
            });
        }
    }

    pub fn focus_pane_id(&mut self, pane_id: u64) {
        let tab = self.tab_mut();
        if let Some(index) = tab.panes.iter().position(|p| p.id == pane_id)
            && index != tab.active
        {
            tab.active = index;
            self.update_window_info();
        }
    }

    pub fn focus_pane(&mut self, tab: usize, pane: usize) {
        if let Some(t) = self.tabs.get_mut(tab) {
            t.active = pane.min(t.panes.len().saturating_sub(1));
            self.active_tab = tab;
        }
        self.update_window_info();
    }

    pub fn move_pane_to_new_tab(&mut self, tab: usize, pane: usize, at: usize) {
        let Some(source) = self.tabs.get_mut(tab) else {
            return;
        };
        if source.panes.len() < 2 || pane >= source.panes.len() {
            return;
        }
        let moved = source.panes.remove(pane);
        source.active = 0;
        let at = at.min(self.tabs.len());
        self.tabs.insert(at, Tab::new(moved));
        self.active_tab = at;
        self.update_window_info();
    }

    pub fn take_pane(&mut self, tab: usize, pane: usize) -> Option<Pane> {
        let source = self.tabs.get_mut(tab)?;
        if source.panes.len() < 2 || pane >= source.panes.len() {
            return None;
        }
        let moved = source.panes.remove(pane);
        source.active = 0;
        self.update_window_info();
        Some(moved)
    }

    pub fn move_tab(&mut self, from: usize, to: usize) {
        if from >= self.tabs.len() || to >= self.tabs.len() || from == to {
            return;
        }
        let active = self.active_tab;
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        self.active_tab = if active == from {
            to
        } else if from < active && to >= active {
            active - 1
        } else if from > active && to <= active {
            active + 1
        } else {
            active
        };
        self.update_window_info();
    }

    pub fn merge_tab_into(&mut self, source: usize, target: usize, trailing: bool) {
        if source == target || source >= self.tabs.len() || target >= self.tabs.len() {
            return;
        }
        if self.tabs[target].panes.len() > 1 || self.tabs[source].panes.len() > 1 {
            return;
        }
        let moved = self.tabs.remove(source).panes.remove(0);
        let target = if source < target { target - 1 } else { target };
        self.split_with(target, moved, trailing);
    }

    pub fn move_pane_to_tab(&mut self, tab: usize, pane: usize, target: usize) {
        if tab == target || self.tabs.get(target).is_none_or(|t| t.panes.len() != 1) {
            return;
        }
        if let Some(moved) = self.take_pane(tab, pane) {
            self.split_with(target, moved, true);
        }
    }

    fn split_with(&mut self, target: usize, moved: Pane, trailing: bool) {
        let tab = &mut self.tabs[target];
        if trailing {
            tab.panes.push(moved);
            tab.active = 1;
        } else {
            tab.panes.insert(0, moved);
            tab.active = 0;
        }
        tab.split_ratio = 0.5;
        self.active_tab = target;
        self.update_window_info();
    }

    pub fn switch_pane(&mut self) {
        let tab = self.tab_mut();
        if tab.panes.len() > 1 {
            tab.active = (tab.active + 1) % tab.panes.len();
        }
        self.update_window_info();
    }

    pub fn browses(&self) -> bool {
        self.chooser_request.is_none() && self.hosting.is_none()
    }

    pub fn update_window_info(&mut self) {
        if self.closed {
            return;
        }
        if !self.browses() {
            return;
        }
        let mut def = WindowDef {
            tabs: Vec::new(),
            active_tab: self.active_tab,
            show_sidebar: Some(self.sidebar_open || self.sidebar_tucked),
            sidebar_width: Some(self.sidebar_width),
            show_preview: Some(self.preview_open || self.preview_tucked),
            preview_width: Some(self.preview_width),
            size: Some(self.window_size),
            title: self.title_override.clone(),
        };
        for tab in &self.tabs {
            let mut tab_def = tally_core::agent::TabDef {
                panes: Vec::new(),
                active_pane: tab.active,
                split: (tab.panes.len() > 1).then_some(tab.split_ratio),
            };
            for pane in &tab.panes {
                tab_def.panes.push(tally_core::agent::PaneDef {
                    location: pane.location.display_path(),
                    view: Some(
                        match pane.view {
                            ViewMode::Grid => "grid",
                            ViewMode::List => "list",
                            ViewMode::Miller => "miller",
                        }
                        .into(),
                    ),
                    sort: Some(pane.sort.key.id().into()),
                    descending: Some(pane.sort.descending),
                    group: Some(pane.group.id().into()),
                    show_hidden: Some(pane.show_hidden),
                    selection: Vec::new(),
                    scroll: None,
                    miller_depth: None,
                });
            }
            def.tabs.push(tab_def);
        }
        let title = self
            .title_override
            .clone()
            .unwrap_or_else(|| format!("{} - Tally", self.pane().location.title()));
        let picked: Vec<Vec<(u64, &Selection)>> = self
            .tabs
            .iter()
            .map(|tab| {
                tab.panes
                    .iter()
                    .map(|pane| (pane.selection.revision(), &pane.selection))
                    .collect()
            })
            .collect();
        let info = WindowInfo {
            id: self.id,
            title,
            definition: def,
            active_location: self.pane().location.uri(),
            active_pane: self.pane().location.title(),
            focused: self.services.registry.focused() == Some(self.id),
        };
        if self.services.registry.show(info, &picked) {
            self.services.windows_changed();
        }
    }

    pub fn apply_def(&mut self, def: WindowDef) {
        let def = def.normalized();
        let config = self.services.config();
        let mut tabs = Vec::new();
        for tab_def in &def.tabs {
            let mut panes = Vec::new();
            for pane_def in &tab_def.panes {
                let location = Location::from_input(&pane_def.location, None);
                let id = self.services.registry.next_id() * 16 + panes.len() as u64 + 1;
                let mut pane = Pane::new(id, location, &config);
                if let Some(view) = pane_def
                    .view
                    .as_deref()
                    .and_then(tally_core::agent::parse_view)
                {
                    pane.view = view;
                }
                if let Some(sort) = pane_def
                    .sort
                    .as_deref()
                    .and_then(tally_core::agent::parse_sort)
                {
                    pane.sort.key = sort;
                }
                if let Some(desc) = pane_def.descending {
                    pane.sort.descending = desc;
                }
                if let Some(group) = pane_def
                    .group
                    .as_deref()
                    .and_then(tally_core::agent::parse_group)
                {
                    pane.group = group;
                }
                if let Some(hidden) = pane_def.show_hidden {
                    pane.show_hidden = hidden;
                }
                pane.pending_selection = pane_def.selection.iter().map(PathBuf::from).collect();
                panes.push(pane);
            }
            if panes.is_empty() {
                continue;
            }
            let mut tab = Tab {
                id: crate::services::next_id(),
                panes,
                active: tab_def.active_pane,
                split_ratio: tab_def
                    .split
                    .unwrap_or(0.5)
                    .clamp(crate::view::SPLIT_MIN, crate::view::SPLIT_MAX),
            };
            tab.active = tab.active.min(tab.panes.len() - 1);
            tabs.push(tab);
        }
        if tabs.is_empty() {
            return;
        }
        for tab in &self.tabs {
            for pane in &tab.panes {
                self.services.leave_pane(pane);
            }
        }
        self.tabs = tabs;
        self.active_tab = def.active_tab.min(self.tabs.len() - 1);
        self.inline_edit = None;
        self.context_menu = None;
        self.marquee = None;
        self.spring = None;
        self.dragging.clear();
        self.pending_select = None;
        if let Some(title) = def.title.clone() {
            self.title_override = Some(title);
        }
        if let Some(open) = def.show_sidebar {
            self.sidebar_open = open;
        }
        if let Some(width) = def.sidebar_width {
            self.sidebar_width = width.clamp(crate::view::SIDEBAR_MIN, crate::view::SIDEBAR_MAX);
        }
        if let Some(open) = def.show_preview {
            self.preview_open = open;
        }
        if let Some(width) = def.preview_width {
            self.preview_width = width.clamp(
                crate::view::PREVIEW_MIN_WIDTH,
                crate::view::PREVIEW_MAX_WIDTH,
            );
        }
        self.tuck_panels();
        self.start_listing();
        self.update_window_info();
    }

    fn tuck_panels(&mut self) {
        if self.sidebar_open && self.window_size[0] < crate::view::NARROW_WIDTH {
            self.sidebar_tucked = std::mem::take(&mut self.sidebar_open);
        }
        if self.preview_open && !crate::view::preview_fits(self) {
            self.preview_tucked = std::mem::take(&mut self.preview_open);
        }
    }
}

#[cfg(test)]
mod history_tests {
    use super::*;
    use tally_core::listing::{ListOptions, list};

    const STEPS: usize = 400;

    struct Harness {
        pane: Pane,
        config: Config,
        root: PathBuf,
        _dir: tempfile::TempDir,
    }

    fn tree() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for sub in ["a/b/c", "a/b/d", "a/e", "f/g", "h"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        std::fs::write(root.join("a/file.txt"), "x").unwrap();
        (dir, root)
    }

    fn fill_column(column: &mut MillerColumn, sort: tally_core::entry::Sort) {
        let entries = list(&column.location, ListOptions::default()).entries;
        let how = Arrange {
            filter: None,
            sort,
            group: GroupKey::None,
            ranked: false,
        };
        let shown = Arc::new(how.apply(&entries));
        column.show(entries, shown);
        column.loading = false;
    }

    impl Harness {
        fn new() -> Harness {
            let (dir, root) = tree();
            let mut config = Config::default();
            config.views.miller_show_parents = true;
            let mut pane = Pane::new(7, Location::local(root.clone()), &config);
            pane.view = ViewMode::Miller;
            let mut harness = Harness {
                pane,
                config,
                root,
                _dir: dir,
            };
            harness.reload();
            harness
        }

        fn path(&self, rel: &str) -> Location {
            Location::local(self.root.join(rel))
        }

        fn fill(&mut self) {
            for column in &mut self.pane.miller {
                fill_column(column, self.pane.sort);
            }
            let listing = list(&self.pane.location, ListOptions::default());
            self.pane
                .apply_listing(listing, Default::default(), &self.config);
            if self.pane.cursor.is_none() {
                let first = self.pane.visible_entries().next().map(|e| e.path());
                if let Some(first) = first {
                    self.pane.select_only(first);
                }
            }
        }

        fn reload(&mut self) {
            self.pane.generation += 1;
            self.pane.reset_miller(&self.config);
            self.fill();
            self.check();
        }

        fn navigate(&mut self, location: Location) {
            self.pane.history_push(location.clone());
            self.pane.location = location;
            self.pane.selection.clear();
            self.pane.cursor = None;
            self.reload();
        }

        fn step(&mut self, forward: bool) -> bool {
            let moved = self
                .pane
                .history_step(forward, crate::services::listings::location_exists);
            if moved {
                self.reload();
            }
            self.check();
            moved
        }

        fn right(&mut self) -> bool {
            let wanted = self.pane.miller_wanted();
            if wanted.is_some() && wanted != self.pane.miller_child_path() {
                self.pane.miller_set_child(wanted, &self.config);
                self.fill_columns();
            }
            let entered = self.pane.miller_enter();
            self.fill_columns();
            self.check();
            entered
        }

        fn left(&mut self) -> bool {
            let moved = self.pane.miller_leave();
            self.fill_columns();
            self.check();
            moved
        }

        fn fill_columns(&mut self) {
            for column in &mut self.pane.miller {
                if column.loading {
                    fill_column(column, self.pane.sort);
                }
            }
            if self.pane.miller_active < self.pane.miller.len() && self.pane.cursor.is_none() {
                self.pane.entries = self.pane.miller[self.pane.miller_active].entries.clone();
                self.pane.rebuild_rows();
                let first = self.pane.visible_entries().next().map(|e| e.path());
                if let Some(first) = first {
                    self.pane.select_only(first);
                }
            }
        }

        fn check(&self) {
            let pane = &self.pane;
            assert!(!pane.history.is_empty());
            assert!(pane.history_index < pane.history.len());
            assert_eq!(pane.history[pane.history_index], pane.location);
            assert!(pane.history.windows(2).all(|w| w[0] != w[1]));
            assert!(!pane.miller.is_empty());
            assert!(pane.miller_active < pane.miller.len());
            assert!(pane.miller.len() <= pane.miller_active + 2);
            assert_eq!(pane.miller[pane.miller_active].location, pane.location);
            for pair in pane.miller.windows(2) {
                assert_eq!(pair[1].location.parent().as_ref(), Some(&pair[0].location));
            }
            for column in &pane.miller {
                assert!(column.location.native_path().unwrap().is_absolute());
            }
        }
    }

    #[test]
    fn listing_preserves_counts_only_for_the_same_directory() {
        let mut h = Harness::new();
        let path = h.root.join("a");
        h.pane
            .folder_sizes
            .insert(path.clone(), Measured::whole(1, 3));
        h.reload();
        assert_eq!(
            h.pane
                .entries
                .iter()
                .find(|e| e.path() == path)
                .unwrap()
                .folder_items(),
            Some(3)
        );
        std::fs::rename(&path, h.root.join("old")).unwrap();
        std::fs::create_dir(&path).unwrap();
        h.reload();
        assert!(!h.pane.folder_sizes.contains_key(&path));
    }

    #[test]
    fn a_refresh_keeps_folders_in_size_order() {
        let mut h = Harness::new();
        for name in ["few", "many", "none"] {
            std::fs::create_dir(h.root.join(name)).unwrap();
        }
        h.pane.view = ViewMode::List;
        h.pane.sort = Sort {
            key: SortKey::Items,
            descending: true,
            ..h.pane.sort
        };
        h.reload();
        for (name, items) in [("few", 4), ("many", 9), ("none", 0)] {
            let known = Measured::whole(items, items);
            h.pane.folder_sizes.insert(h.root.join(name), known);
        }
        let listing = list(&h.pane.location, ListOptions::default());
        let reply = Reply {
            shown: Some(h.pane.how().apply(&listing.entries)),
            ..Reply::default()
        };
        h.pane.apply_listing(listing, reply, &h.config);
        let shown: Vec<_> = h
            .pane
            .visible_entries()
            .filter(|entry| entry.folder_items().is_some())
            .map(|entry| entry.name.to_string())
            .collect();
        assert_eq!(shown, ["many", "few", "none"]);
    }

    #[test]
    fn miller_moves_keep_history_length_and_back_target() {
        let mut h = Harness::new();
        h.navigate(h.path("a"));
        let length = h.pane.history.len();
        let index = h.pane.history_index;
        for _ in 0..50 {
            h.right();
            h.left();
        }
        assert_eq!(h.pane.history.len(), length);
        assert_eq!(h.pane.history_index, index);
        h.pane
            .miller_select(h.pane.miller_active, h.root.join("a/b"));
        assert!(h.right());
        assert!(h.right());
        assert_eq!(h.pane.history.len(), length);
        assert!(h.step(false));
        assert_eq!(h.pane.location, Location::local(h.root.clone()));
        assert!(h.step(true));
        assert_eq!(h.pane.history[h.pane.history_index], h.pane.location);
    }

    #[test]
    fn moving_back_to_a_neighbour_does_not_leave_duplicates() {
        let mut h = Harness::new();
        h.navigate(h.path("a"));
        assert_eq!(h.pane.history.len(), 2);
        assert!(h.left());
        assert_eq!(h.pane.location, Location::local(h.root.clone()));
        assert_eq!(h.pane.history, vec![Location::local(h.root.clone())]);
        assert_eq!(h.pane.history_index, 0);
    }

    #[test]
    fn leaving_a_column_between_equal_visits_keeps_distinct_stops_on_both_sides() {
        let mut h = Harness::new();
        for stop in ["f", "a", "a/b", "a", "h"] {
            h.navigate(h.path(stop));
        }
        assert!(h.step(false));
        assert!(h.step(false));
        assert!(h.left());
        assert_eq!(h.pane.location, h.path("a"));
        assert_eq!(h.pane.history_index, 2);
        assert_eq!(h.pane.history.len(), 4);
        assert!(h.step(true));
        assert_eq!(h.pane.location, h.path("h"));
        assert!(h.step(false));
        assert!(h.step(false));
        assert_eq!(h.pane.location, h.path("f"));
    }

    #[test]
    fn mixed_navigation_keeps_every_invariant() {
        let mut h = Harness::new();
        let targets = ["a", "a/b", "a/b/c", "f", "f/g", "h", "a/e"];
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..STEPS {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            match seed % 6 {
                0 => {
                    let target = targets[(seed >> 8) as usize % targets.len()];
                    h.navigate(h.path(target));
                }
                1 => {
                    h.step(false);
                }
                2 => {
                    h.step(true);
                }
                3 => {
                    h.right();
                }
                4 => {
                    h.left();
                }
                _ => {
                    let count = h.pane.visible_entries().count();
                    if count > 0 {
                        let pick = h
                            .pane
                            .visible_entries()
                            .nth((seed >> 12) as usize % count)
                            .map(|e| e.path());
                        if let Some(pick) = pick {
                            h.pane.miller_select(h.pane.miller_active, pick);
                        }
                    }
                }
            }
            h.check();
        }
    }

    #[test]
    fn eager_child_is_never_requested_outside_native_folders() {
        let mut h = Harness::new();
        h.navigate(h.path("a"));
        assert!(h.pane.miller_wanted().is_some() || h.pane.cursor.is_some());
        h.pane.location = Location::Trash;
        assert_eq!(h.pane.miller_wanted(), None);
        h.pane.location = Location::Recent;
        assert_eq!(h.pane.miller_wanted(), None);
    }

    #[test]
    fn left_stops_at_the_filesystem_root() {
        let mut pane = Pane::new(9, Location::local("/"), &Config::default());
        pane.view = ViewMode::Miller;
        pane.reset_miller(&Config::default());
        assert_eq!(pane.miller.len(), 1);
        assert!(!pane.miller_leave());
        assert_eq!(pane.location, Location::local("/"));
        assert_eq!(pane.location.parent(), None);
    }
}

#[cfg(test)]
mod unmount_tests {
    use super::*;

    #[test]
    fn removal_preserves_return_visits_separated_by_a_surviving_folder() {
        let config = Config::default();
        let mut pane = Pane::new(1, Location::local("/v"), &config);
        for stop in ["/media/disk/a", "/v", "/v/c", "/v", "/media/disk/b"] {
            pane.location = Location::local(stop);
            pane.history_push(pane.location.clone());
        }
        assert!(pane.leave_unmounted(&[PathBuf::from("/media/disk")], &[], &config));
        for stop in ["/v", "/v/c", "/v"] {
            assert!(pane.history_step(false, |_| true));
            assert_eq!(pane.location, Location::local(stop));
        }
        assert_eq!(pane.history_index, 0);
        assert!(pane.history_step(true, |_| true));
        assert_eq!(pane.location, Location::local("/v/c"));
    }

    #[test]
    fn only_panes_inside_removed_mounts_reset() {
        let config = Config::default();
        let removed = [PathBuf::from("/media/disk")];
        for (path, reset) in [
            ("/media/disk", true),
            ("/media/disk/sub", true),
            ("/media/disk_2", false),
        ] {
            let mut pane = Pane::new(1, Location::local(path), &config);
            pane.select_only(PathBuf::from(path).join("item"));
            let generation = pane.generation;
            assert_eq!(pane.leave_unmounted(&removed, &[], &config), reset);
            assert_eq!(pane.selection.is_empty(), reset);
            assert_eq!(pane.generation > generation, reset);
        }
    }

    #[test]
    fn only_remote_panes_inside_a_vanished_device_reset() {
        let config = Config::default();
        let roots = ["mtp://[usb:001,004]".to_string()];
        for (uri, reset) in [
            ("mtp://[usb:001,004]/", true),
            ("mtp://[usb:001,004]/Internal storage/DCIM/", true),
            ("mtp://[usb:001,005]/", false),
            ("mtp://[usb:001,0041]/", false),
            ("smb://host/share/", false),
        ] {
            let location = Location::Remote {
                uri: uri.into(),
                label: "Phone".into(),
            };
            let mut pane = Pane::new(1, location, &config);
            pane.view = ViewMode::Grid;
            pane.show_hidden = true;
            let generation = pane.generation;
            assert_eq!(pane.leave_unmounted(&[], &roots, &config), reset);
            assert_eq!(pane.generation > generation, reset);
            if reset {
                assert_eq!(pane.location, Location::home());
                assert_eq!(pane.view, ViewMode::Grid);
                assert!(pane.show_hidden);
            }
        }
    }

    #[test]
    fn a_vanished_device_drops_its_history_but_keeps_other_stops() {
        let config = Config::default();
        let device = Location::Remote {
            uri: "mtp://[usb:001,004]/DCIM/".into(),
            label: "DCIM".into(),
        };
        let share = Location::Remote {
            uri: "sftp://host/projects/".into(),
            label: "projects".into(),
        };
        let mut pane = Pane::new(1, device.clone(), &config);
        pane.history = vec![share.clone(), device.clone()];
        pane.history_index = 1;
        assert!(pane.leave_unmounted(&[], &["mtp://[usb:001,004]/".into()], &config));
        assert_eq!(pane.history, vec![share, Location::home()]);
        assert_eq!(pane.history_index, 1);
    }
}

#[cfg(test)]
mod chooser_tests {
    use super::*;
    #[test]
    fn typed_filters_keep_navigation_and_match_alternatives() {
        let tmp = tempfile::tempdir().unwrap();
        let folder = Entry::from_path(tmp.path(), true);
        let entry = |name: &str| {
            let path = tmp.path().join(name);
            std::fs::write(&path, []).unwrap();
            Entry::from_path(path, true)
        };
        let filter = ChooserFilter::new(
            Some(&(
                "Documents".into(),
                vec![(0, "*.[mM][dD]".into()), (1, "application/pdf".into())],
            )),
            false,
        );
        assert!(filter.allows(&folder));
        assert!(filter.allows(&entry("a.MD")));
        assert!(filter.allows(&entry("b.pdf")));
        assert!(!filter.allows(&entry("c.png")));
        assert!(!ChooserFilter::new(None, true).allows(&entry("d.pdf")));
    }

    fn request(folder: Option<&str>) -> PortalRequest {
        serde_json::from_value(serde_json::json!({
            "id": 1,
            "save": false,
            "multiple": false,
            "directory": false,
            "title": "Open",
            "current_folder": folder,
            "current_name": null,
            "filters": []
        }))
        .unwrap()
    }

    #[test]
    fn start_folder_prefers_the_request_then_the_last_choice() {
        let mut config = Config::default();
        config.chooser.start_folder = ChooserStart::Last;
        assert_eq!(
            chooser_start(&request(Some("file:///tmp")), &config, Some("/home")),
            Location::local("/tmp")
        );
        assert_eq!(
            chooser_start(&request(None), &config, Some("/home")),
            Location::local("/home")
        );
        config.chooser.start_folder = ChooserStart::Home;
        assert_eq!(
            chooser_start(&request(None), &config, Some("/home")),
            Location::home()
        );
    }

    #[test]
    fn chooser_normalizes_filters_and_choices_in_place() {
        let mut request: PortalRequest = serde_json::from_value(serde_json::json!({
            "id": 2,
            "save": true,
            "multiple": false,
            "directory": false,
            "title": "Save",
            "filters": [["Text", [[0, "*.txt"]]]],
            "choices": [["encoding", "Encoding", [], "latin1"]]
        }))
        .unwrap();
        let filter = normalize_chooser(&mut request);
        assert_eq!(
            request.current_filter.as_ref().map(|f| f.0.as_str()),
            Some("Text")
        );
        assert_eq!(request.choices[0].3, "false");
        assert!(filter.allows(&Entry::from_path(PathBuf::from("/tmp/x.txt"), true)));
        assert!(!filter.allows(&Entry::from_path(PathBuf::from("/tmp/x.png"), true)));

        let mut explicit: PortalRequest = serde_json::from_value(serde_json::json!({
            "id": 3,
            "save": false,
            "multiple": false,
            "directory": false,
            "title": "Open",
            "filters": [["Images", [[1, "image/png"]]]],
            "current_filter": ["Documents", [[0, "*.md"]]]
        }))
        .unwrap();
        normalize_chooser(&mut explicit);
        assert_eq!(
            explicit.current_filter.as_ref().map(|f| f.0.as_str()),
            Some("Documents")
        );
        assert_eq!(explicit.filters[0].0, "Documents");
        assert_eq!(explicit.filters[1].0, "Images");
    }
}

#[cfg(test)]
mod save_tests {
    use super::*;

    fn chooser(name: &str) -> (ChooserState, crossbeam_channel::Receiver<PortalResponse>) {
        let request: PortalRequest = serde_json::from_value(serde_json::json!({
            "id": 5,
            "save": true,
            "multiple": false,
            "directory": false,
            "title": "Save",
            "filters": []
        }))
        .unwrap();
        let (reply, rx) = crossbeam_channel::bounded(1);
        let mut edit = TextEdit::new(name.to_owned());
        edit.focused = true;
        let state = ChooserState {
            filter: Default::default(),
            open_select: None,
            request,
            reply,
            name: edit,
            name_error: None,
        };
        (state, rx)
    }

    #[test]
    fn save_names_reject_empty_separators_reserved_and_overlong() {
        let dir = tempfile::tempdir().unwrap();
        let cases = [
            ("", SaveNameError::Empty),
            ("   ", SaveNameError::Empty),
            ("a/b", SaveNameError::Separator),
            ("/", SaveNameError::Separator),
            ("a\0b", SaveNameError::Control),
            (".", SaveNameError::Reserved),
            ("..", SaveNameError::Reserved),
            (" .. ", SaveNameError::Reserved),
        ];
        for (name, error) in cases {
            assert_eq!(save_target(dir.path(), name), Err(error), "{name:?}");
        }
        let longest = "a".repeat(name_max(dir.path()));
        assert_eq!(
            save_target(dir.path(), &longest),
            Ok(SaveTarget::New(dir.path().join(&longest)))
        );
        let over = format!("{longest}b");
        assert_eq!(save_target(dir.path(), &over), Err(SaveNameError::TooLong));
        let wide = "é".repeat(name_max(dir.path()) / 2 + 1);
        assert_eq!(save_target(dir.path(), &wide), Err(SaveNameError::TooLong));
    }

    #[test]
    fn save_names_distinguish_new_existing_and_folder_targets() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("taken.txt"), "x").unwrap();
        std::fs::create_dir(dir.path().join("folder")).unwrap();
        std::os::unix::fs::symlink("missing", dir.path().join("dangling")).unwrap();
        assert_eq!(
            save_target(dir.path(), " new.txt "),
            Ok(SaveTarget::New(dir.path().join("new.txt")))
        );
        assert_eq!(
            save_target(dir.path(), "taken.txt"),
            Ok(SaveTarget::Replace(dir.path().join("taken.txt")))
        );
        assert_eq!(
            save_target(dir.path(), "dangling"),
            Ok(SaveTarget::Replace(dir.path().join("dangling")))
        );
        assert_eq!(
            save_target(dir.path(), "folder"),
            Err(SaveNameError::Folder)
        );
    }

    #[test]
    fn invalid_save_marks_the_field_keeps_text_and_never_replies() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, rx) = chooser("bad/name");
        state.name.focused = false;
        assert_eq!(state.save_step(dir.path(), None), SaveStep::Stay);
        assert_eq!(state.name_error, Some(SaveNameError::Separator));
        assert_eq!(state.name.text, "bad/name");
        assert!(state.name.focused);
        assert!(rx.try_recv().is_err());
        state.name.replace_text("good");
        state.name_changed();
        assert_eq!(state.name_error, None);
    }

    #[test]
    fn existing_file_needs_consent_for_that_exact_path() {
        let dir = tempfile::tempdir().unwrap();
        let taken = dir.path().join("taken.txt");
        std::fs::write(&taken, "x").unwrap();
        let (mut state, rx) = chooser("taken.txt");
        assert_eq!(
            state.save_step(dir.path(), None),
            SaveStep::Confirm(vec![taken.clone()])
        );
        assert_eq!(
            state.save_step(dir.path(), Some(&[dir.path().join("other")])),
            SaveStep::Confirm(vec![taken.clone()])
        );
        assert_eq!(
            state.save_step(dir.path(), Some(std::slice::from_ref(&taken))),
            SaveStep::Accept(vec![taken.clone()])
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn save_files_validates_every_name_and_needs_consent_for_collisions() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("b.txt"), "x").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let (mut state, rx) = chooser("");
        state.request.files = vec!["a.txt".into(), "b.txt".into(), " c".into()];
        let paths: Vec<PathBuf> = ["a.txt", "b.txt", " c"]
            .iter()
            .map(|n| dir.path().join(n))
            .collect();
        let taken = vec![dir.path().join("b.txt")];
        assert_eq!(
            state.save_step(dir.path(), None),
            SaveStep::Confirm(taken.clone())
        );
        assert_eq!(
            state.save_step(dir.path(), Some(&paths[..1])),
            SaveStep::Confirm(taken.clone())
        );
        assert_eq!(
            state.save_step(dir.path(), Some(&taken)),
            SaveStep::Accept(paths)
        );
        state.request.files = vec!["ok".into(), "sub".into()];
        assert_eq!(
            state.save_step(dir.path(), None),
            SaveStep::Refuse("sub".into(), SaveNameError::Folder)
        );
        state.request.files = vec!["ok".into(), "x".repeat(name_max(dir.path()) + 1)];
        assert!(matches!(
            state.save_step(dir.path(), None),
            SaveStep::Refuse(_, SaveNameError::TooLong)
        ));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn mnemonic_labels_drop_markers_and_keep_doubled_underscores() {
        assert_eq!(mnemonic_label("_Save"), "Save");
        assert_eq!(mnemonic_label("Save _As"), "Save As");
        assert_eq!(mnemonic_label("my__file"), "my_file");
        assert_eq!(mnemonic_label("_Open __raw_"), "Open _raw");
        assert_eq!(mnemonic_label("Plain"), "Plain");
    }

    #[test]
    fn cancelling_replace_returns_to_the_field_with_text_intact() {
        let (mut state, _rx) = chooser("taken.txt");
        state.name.focused = false;
        state.cancel_replace();
        assert_eq!(state.name.text, "taken.txt");
        assert!(state.name.focused);
        assert_eq!(state.name_error, None);
    }
}

#[cfg(test)]
mod detach_tests {
    use super::*;
    use tally_core::entry::SortKey;

    fn root() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        (dir, root)
    }

    fn configured_pane(id: u64, root: &Path, name: &str, view: ViewMode, sort: SortKey) -> Pane {
        let folder = root.join(name);
        std::fs::create_dir_all(&folder).unwrap();
        let selected = folder.join("selected.txt");
        std::fs::write(&selected, "x").unwrap();
        let mut pane = Pane::new(id, Location::local(folder.clone()), &Config::default());
        pane.view = view;
        pane.sort.key = sort;
        pane.sort.descending = true;
        pane.group = GroupKey::Type;
        pane.show_hidden = true;
        pane.history = vec![
            Location::local(root.to_path_buf()),
            Location::local(folder.clone()),
        ];
        pane.history_index = 1;
        pane.entries = Arc::new(vec![Entry::from_path(selected.clone(), true)].into());
        pane.select_only(selected);
        pane.archive_password = Some("secret".into());
        pane
    }

    #[test]
    fn detaching_a_tab_keeps_each_pane_settings_layout_and_archive_access() {
        let (_dir, root) = root();
        let first = configured_pane(21, &root, "one", ViewMode::Grid, SortKey::Size);
        let second = configured_pane(22, &root, "two", ViewMode::Miller, SortKey::Modified);
        let source = Tab {
            id: crate::services::next_id(),
            panes: vec![first, second],
            active: 1,
            split_ratio: 0.62,
        };

        let moved = source.detached(9);

        assert_eq!(moved.panes.len(), 2);
        assert_eq!(moved.active, 1);
        assert_eq!(moved.split_ratio, 0.62);
        assert_eq!(moved.panes[0].id, 9 * 16 + 1);
        assert_eq!(moved.panes[1].id, 9 * 16 + 2);
        assert_eq!(source.panes[0].id, 21);
        assert_eq!(source.panes[1].id, 22);
        for ((pane, view), sort) in moved
            .panes
            .iter()
            .zip([ViewMode::Grid, ViewMode::Miller])
            .zip([SortKey::Size, SortKey::Modified])
        {
            assert_eq!(pane.view, view);
            assert_eq!(pane.sort.key, sort);
            assert!(pane.sort.descending);
            assert_eq!(pane.group, GroupKey::Type);
            assert!(pane.show_hidden);
            assert_eq!(pane.archive_password.as_deref(), Some("secret"));
            assert!(pane.loading);
            assert!(pane.entries.is_empty());
            assert!(pane.shown.order.is_empty());
            assert!(pane.shown.rows.is_empty());
            assert!(pane.miller.is_empty());
            assert!(pane.search.is_none());
            assert!(pane.folder_sizes.is_empty());
            assert!(pane.pending_selection.is_empty());
            assert!(pane.thumbnails.is_empty());
        }
        assert_eq!(moved.panes[0].location, source.panes[0].location);
        assert_eq!(moved.panes[0].history, source.panes[0].history);
        assert_eq!(moved.panes[0].history_index, 1);
        assert_eq!(moved.panes[0].selection, source.panes[0].selection);
        assert_eq!(moved.panes[0].cursor, source.panes[0].cursor);
        assert_eq!(moved.panes[0].scroll_key, "pane-145-scroll");
    }

    #[test]
    fn detaching_a_pane_leaves_the_source_untouched_and_keeps_its_access() {
        let (_dir, root) = root();
        let pane = configured_pane(31, &root, "solo", ViewMode::Miller, SortKey::Items);

        let moved = pane.detached(5 * 16 + 1);

        assert_eq!(moved.id, 81);
        assert_eq!(moved.view, ViewMode::Miller);
        assert_eq!(moved.sort.key, SortKey::Items);
        assert_eq!(moved.group, GroupKey::Type);
        assert!(moved.show_hidden);
        assert_eq!(moved.archive_password.as_deref(), Some("secret"));
        assert_eq!(pane.id, 31);
        assert_eq!(pane.scroll_key, "pane-31-scroll");
        assert_eq!(pane.archive_password.as_deref(), Some("secret"));
    }
}

#[cfg(test)]
mod tab_tests {
    use super::*;
    use tally_core::entry::SortKey;

    fn pane(id: u64, location: &str, view: ViewMode, sort: SortKey) -> Pane {
        let mut pane = Pane::new(id, Location::local(location), &Config::default());
        pane.view = view;
        pane.sort.key = sort;
        pane.sort.descending = true;
        pane.group = GroupKey::Type;
        pane.show_hidden = true;
        pane.archive_password = Some("secret".into());
        pane.select_only(PathBuf::from(location).join("selected.txt"));
        pane
    }

    #[test]
    fn a_split_pane_inherits_the_source_view_without_copying_its_selection() {
        let source = pane(21, "/one", ViewMode::Miller, SortKey::Size);

        let split = split_pane(&source, 22, &Config::default());

        assert_eq!(split.id, 22);
        assert_eq!(split.location, source.location);
        assert_eq!(split.view, ViewMode::Miller);
        assert_eq!(split.sort.key, SortKey::Size);
        assert!(split.sort.descending);
        assert_eq!(split.group, GroupKey::Type);
        assert!(split.show_hidden);
        assert_eq!(split.archive_password.as_deref(), Some("secret"));
        assert!(split.selection.is_empty());
        assert!(split.entries.is_empty());
        assert_eq!(source.selection.len(), 1);
        assert_eq!(source.id, 21);
    }

    #[test]
    fn closing_a_split_tab_remembers_the_focused_pane() {
        let tab = Tab {
            id: crate::services::next_id(),
            panes: vec![
                pane(1, "/first", ViewMode::List, SortKey::Name),
                pane(2, "/focused", ViewMode::Grid, SortKey::Modified),
            ],
            active: 1,
            split_ratio: 0.5,
        };
        let mut closed = Vec::new();

        remember_closed(&mut closed, &tab);

        assert_eq!(closed, vec![Location::local("/focused")]);
    }

    #[test]
    fn closed_tab_locations_stay_within_the_last_twenty() {
        let mut closed = Vec::new();
        for index in 0..25 {
            let tab = Tab::new(pane(
                index,
                &format!("/folder-{index}"),
                ViewMode::List,
                SortKey::Name,
            ));
            remember_closed(&mut closed, &tab);
        }

        assert_eq!(closed.len(), 20);
        assert_eq!(closed.first(), Some(&Location::local("/folder-5")));
        assert_eq!(closed.last(), Some(&Location::local("/folder-24")));
    }
}

#[cfg(test)]
mod search_keep_tests {
    use super::*;

    fn pane(paths: &[&str], cursor: Option<&str>) -> Pane {
        let mut pane = Pane::new(1, Location::local("/root"), &Config::default());
        pane.selection = Selection::from_iter(paths.iter().map(PathBuf::from));
        pane.cursor = cursor.map(PathBuf::from);
        pane
    }

    #[test]
    fn nested_directory_moves_rewrite_each_selected_descendant() {
        let mut pane = pane(
            &[
                "/root/other.txt",
                "/root/work/project",
                "/root/work/project/src/main.rs",
            ],
            Some("/root/work/project/src/main.rs"),
        );
        let moved = vec![
            (
                PathBuf::from("/root/work/project"),
                PathBuf::from("/archive/project"),
            ),
            (
                PathBuf::from("/root/other.txt"),
                PathBuf::from("/elsewhere/other.txt"),
            ),
            (
                PathBuf::from("/root/work/project/src/main.rs"),
                PathBuf::from("/wrong/place.rs"),
            ),
        ];
        let kept = pane.keep_for_search(&moved);
        assert_eq!(kept.selected.len(), 3);
        assert!(kept.selected.contains(&PathBuf::from("/archive/project")));
        assert!(
            kept.selected
                .contains(&PathBuf::from("/archive/project/src/main.rs"))
        );
        assert!(
            kept.selected
                .contains(&PathBuf::from("/elsewhere/other.txt"))
        );
        assert_eq!(
            kept.cursor,
            Some(PathBuf::from("/archive/project/src/main.rs"))
        );
    }

    #[test]
    fn earlier_moves_win_over_later_exact_and_duplicate_moves() {
        let mut pane = pane(&["/root/work/project/src/main.rs"], None);
        let parent_first = vec![
            (
                PathBuf::from("/root/work/project"),
                PathBuf::from("/archive/project"),
            ),
            (
                PathBuf::from("/root/work/project/src/main.rs"),
                PathBuf::from("/wrong/place.rs"),
            ),
        ];
        let kept = pane.keep_for_search(&parent_first);
        assert_eq!(
            kept.selected,
            vec![PathBuf::from("/archive/project/src/main.rs")]
        );
        let exact_first = vec![
            (
                PathBuf::from("/root/work/project/src/main.rs"),
                PathBuf::from("/exact/main.rs"),
            ),
            (
                PathBuf::from("/root/work/project"),
                PathBuf::from("/archive/project"),
            ),
        ];
        let kept = pane.keep_for_search(&exact_first);
        assert_eq!(kept.selected, vec![PathBuf::from("/exact/main.rs")]);
        let duplicates = vec![
            (PathBuf::from("/root/work/project"), PathBuf::from("/first")),
            (
                PathBuf::from("/root/work/project"),
                PathBuf::from("/second"),
            ),
        ];
        let kept = pane.keep_for_search(&duplicates);
        assert_eq!(kept.selected, vec![PathBuf::from("/first/src/main.rs")]);
    }

    #[test]
    fn non_matching_paths_and_prefix_siblings_are_left_unchanged() {
        let mut pane = pane(&["/root/work/project-copy/file.txt"], None);
        let moved = vec![(
            PathBuf::from("/root/work/project"),
            PathBuf::from("/archive/project"),
        )];
        let kept = pane.keep_for_search(&moved);
        assert_eq!(
            kept.selected,
            vec![PathBuf::from("/root/work/project-copy/file.txt")]
        );
    }
}

#[cfg(test)]
mod browser_pbt_tests;
