use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use crossbeam_channel::Sender;
use rune::{Image, Player, TextEdit};
use rune_kit::{FileNode, ImageZoom, TreeModel};
use tally_core::agent::WindowDef;
use tally_core::archive::{ArchiveFormat, Compression};
use tally_core::config::{ChooserStart, Config, ViewMode};
use tally_core::entry::{Entry, GroupKey, Sort};
use tally_core::listing::Listing;
use tally_core::location::{ArchiveLocation, Location};
use tally_core::mounts::Drive;
use tally_core::operations::{Conflict, ConflictChoice};
use tally_core::state::FolderView;
use tally_core::thumbnails::MediaInfo;

use crate::services::{JobView, PortalRequest, PortalResponse, Services, WindowInfo};

const FALLBACK_NAME_MAX: usize = 255;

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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OperationsAnchor {
    #[default]
    Toolbar,
    Sidebar,
}

#[derive(Clone, Debug)]
pub enum Row {
    Group(String),
    Entry(usize),
}

pub const MILLER_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(100);

#[derive(Clone, Debug)]
pub struct MillerColumn {
    pub id: u64,
    pub location: Location,
    pub entries: Vec<Entry>,
    pub selection: Option<PathBuf>,
    pub width: f32,
    pub loading: bool,
}

#[derive(Clone, Debug)]
pub struct SearchView {
    pub results: Vec<Entry>,
    pub scanned: usize,
    pub done: bool,
    pub generation: u64,
    pub loading: bool,
}

#[derive(Clone, Debug)]
pub enum InlineKind {
    Rename(PathBuf),
    NewFolder,
    NewFile,
}

#[derive(Clone, Debug)]
pub struct InlineEdit {
    pub pane: u64,
    pub kind: InlineKind,
    pub edit: TextEdit,
}

pub struct Pane {
    pub id: u64,
    pub location: Location,
    pub history: Vec<Location>,
    pub history_index: usize,
    pub entries: Vec<Entry>,
    pub order: Vec<usize>,
    pub rows: Vec<Row>,
    pub loading: bool,
    pub error: Option<String>,
    pub generation: u64,
    pub view: ViewMode,
    pub sort: Sort,
    pub group: GroupKey,
    pub show_hidden: bool,
    pub selection: BTreeSet<PathBuf>,
    pub cursor: Option<PathBuf>,
    pub anchor: Option<PathBuf>,
    pub scroll_key: String,
    pub filter: Option<String>,
    pub search: Option<SearchView>,
    pub search_backup: Option<Vec<Entry>>,
    pub miller: Vec<MillerColumn>,
    pub thumbnails: HashMap<PathBuf, Option<Image>>,
    pub folder_sizes: HashMap<PathBuf, (Option<u64>, Option<u64>)>,
    pub sizes_requested: HashSet<PathBuf>,
    pub pending_selection: Vec<PathBuf>,
    pub archive_password: Option<String>,
    pub miller_scroll_end: bool,
    pub miller_active: usize,
    pub miller_pending: Option<(PathBuf, Instant)>,
}

pub fn location_exists(location: &Location) -> bool {
    match location {
        Location::Local(path) => path.is_dir(),
        Location::Archive(archive) => archive.source.is_file(),
        _ => true,
    }
}

impl Pane {
    pub fn new(id: u64, location: Location, config: &Config) -> Pane {
        let mut pane = Pane {
            id,
            location: location.clone(),
            history: vec![location],
            history_index: 0,
            entries: Vec::new(),
            order: Vec::new(),
            rows: Vec::new(),
            loading: true,
            error: None,
            generation: 1,
            view: config.views.view_mode,
            sort: config.sort(),
            group: config.views.group_by,
            show_hidden: config.views.show_hidden,
            selection: BTreeSet::new(),
            cursor: None,
            anchor: None,
            scroll_key: format!("pane-{id}-scroll"),
            filter: None,
            search: None,
            search_backup: None,
            miller: Vec::new(),
            thumbnails: HashMap::new(),
            folder_sizes: HashMap::new(),
            sizes_requested: HashSet::new(),
            pending_selection: Vec::new(),
            archive_password: None,
            miller_scroll_end: false,
            miller_active: 0,
            miller_pending: None,
        };
        pane.rebuild_rows();
        pane
    }

    pub fn detached(&self, id: u64) -> Pane {
        Pane {
            id,
            location: self.location.clone(),
            history: self.history.clone(),
            history_index: self.history_index,
            entries: Default::default(),
            order: Default::default(),
            rows: Default::default(),
            loading: true,
            error: None,
            generation: self.generation + 1,
            view: self.view,
            sort: self.sort,
            group: self.group,
            show_hidden: self.show_hidden,
            selection: self.selection.clone(),
            cursor: self.cursor.clone(),
            anchor: self.anchor.clone(),
            scroll_key: format!("pane-{id}-scroll"),
            filter: self.filter.clone(),
            search: Default::default(),
            search_backup: Default::default(),
            miller: Default::default(),
            thumbnails: HashMap::new(),
            folder_sizes: Default::default(),
            sizes_requested: Default::default(),
            pending_selection: Vec::new(),
            archive_password: self.archive_password.clone(),
            miller_scroll_end: self.miller_scroll_end,
            miller_active: self.miller_active,
            miller_pending: None,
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
            entries: self
                .order
                .iter()
                .filter_map(|i| self.entries.get(*i))
                .cloned()
                .collect(),
            selection,
            width: config.views.miller_column_width,
            loading: self.loading,
        }
    }

    pub fn reset_miller(&mut self, config: &Config) -> Vec<(u64, Location)> {
        let old = std::mem::take(&mut self.miller);
        let mut locations: Vec<Location> = Vec::new();
        if config.views.miller_show_parents && self.location.is_native() {
            let outside_home = self
                .location
                .native_path()
                .is_some_and(|p| !p.starts_with(dirs::home_dir().unwrap_or_default()));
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
            let id = crate::services::NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let kept = old.iter().find(|c| &c.location == location);
            self.miller.push(MillerColumn {
                id,
                location: location.clone(),
                entries: kept.map(|c| c.entries.clone()).unwrap_or_default(),
                selection: locations[index + 1].native_path().map(Path::to_path_buf),
                width: config.views.miller_column_width,
                loading: kept.is_none(),
            });
            requests.push((id, location.clone()));
        }
        self.miller_active = last;
        self.miller_pending = None;
        self.miller_scroll_end = true;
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
            .map(|e| e.path.clone())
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
        let id = crate::services::NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.miller.push(MillerColumn {
            id,
            location: location.clone(),
            entries: Vec::new(),
            selection: None,
            width: config.views.miller_column_width,
            loading: true,
        });
        self.miller_scroll_end = true;
        Some((id, location))
    }

    fn miller_focus_column(&mut self, position: usize) {
        let Some(column) = self.miller.get(position) else {
            return;
        };
        self.miller_active = position;
        self.location = column.location.clone();
        self.entries = column.entries.clone();
        self.loading = column.loading;
        self.history_replace_current();
        self.error = None;
        self.selection.clear();
        self.cursor = None;
        self.anchor = None;
        self.rebuild_rows();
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
        let first = self.visible_entries().next().map(|e| e.path.clone());
        if let Some(first) = first {
            self.select_only(first);
        }
        self.miller_scroll_end = true;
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
            .filter(|p| self.entries.iter().any(|e| &e.path == p))
            .or_else(|| self.visible_entries().next().map(|e| e.path.clone()));
        if let Some(path) = target {
            self.select_only(path);
        }
        true
    }

    pub fn miller_listed(&mut self, id: u64, mut entries: Vec<Entry>) {
        tally_core::entry::sort_entries(&mut entries, self.sort);
        let Some(position) = self.miller.iter().position(|c| c.id == id) else {
            return;
        };
        let column = &mut self.miller[position];
        column.entries = entries.clone();
        column.loading = false;
        if position != self.miller_active || column.location != self.location {
            return;
        }
        self.entries = entries;
        self.loading = false;
        self.rebuild_rows();
        if self.cursor.is_none() {
            let first = self.visible_entries().next().map(|e| e.path.clone());
            if let Some(first) = first {
                self.select_only(first);
            }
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
            let same_archive = matches!(
                (&self.location, &target),
                (Location::Archive(a), Location::Archive(b)) if a.source == b.source
            );
            if !same_archive {
                self.archive_password = None;
            }
            self.location = target;
            self.selection.clear();
            self.cursor = None;
            self.anchor = None;
            self.pending_selection.clear();
            self.clear_search_state();
            self.filter = None;
            return true;
        }
    }

    pub fn apply_listing(&mut self, listing: Listing, config: &Config) {
        if listing.location != self.location {
            let id = self.id;
            if let Some(column) = self
                .miller
                .iter_mut()
                .find(|c| c.id == id && c.location == listing.location)
            {
                let mut entries = listing.entries;
                tally_core::entry::sort_entries(&mut entries, self.sort);
                column.entries = entries;
                column.loading = false;
            }
            return;
        }
        self.loading = false;
        self.error = listing.error.clone();
        let mut entries = listing.entries;
        if !self.thumbnails.is_empty() || !self.folder_sizes.is_empty() {
            let stamp = |e: &Entry| (e.dev, e.inode, e.size, e.modified);
            let previous: HashMap<_, _> = self
                .entries
                .iter()
                .filter(|e| {
                    self.thumbnails.contains_key(&e.path) || self.folder_sizes.contains_key(&e.path)
                })
                .map(|e| (&e.path, stamp(e)))
                .collect();
            let mut images = std::mem::take(&mut self.thumbnails);
            let mut sizes = std::mem::take(&mut self.folder_sizes);
            for entry in &mut entries {
                if previous.get(&entry.path) != Some(&stamp(entry)) {
                    continue;
                }
                if let Some(Some(image)) = images.remove(&entry.path) {
                    self.thumbnails.insert(entry.path.clone(), Some(image));
                }
                if let Some(counts) = sizes.remove(&entry.path) {
                    (entry.folder_size, entry.folder_items) = counts;
                    self.folder_sizes.insert(entry.path.clone(), counts);
                }
            }
        }
        self.entries = entries;
        self.retain_listing_selection();
        if !self.pending_selection.is_empty() {
            self.selection = self
                .pending_selection
                .iter()
                .filter(|p| self.entries.iter().any(|e| &e.path == *p))
                .cloned()
                .collect();
            self.cursor = self
                .pending_selection
                .first()
                .filter(|p| self.entries.iter().any(|e| &e.path == *p))
                .cloned();
            self.anchor = self.cursor.clone();
            self.pending_selection.clear();
        }
        self.rebuild_rows();
        if self.cursor.is_none() {
            let first = self.visible_entries().next().map(|e| e.path.clone());
            self.cursor = first;
        }
        if self.selection.is_empty()
            && let Some(cursor) = self.cursor.clone()
        {
            self.selection.insert(cursor);
        }
        if self.view == ViewMode::Miller {
            let column = self.current_column(config, self.cursor.clone());
            match self.miller.get_mut(self.miller_active) {
                Some(slot) if slot.location == self.location => {
                    slot.entries = column.entries;
                    slot.loading = false;
                    slot.selection = column.selection;
                }
                _ => {
                    self.miller = vec![column];
                    self.miller_active = 0;
                }
            }
        }
        self.request_sizes(config);
    }

    pub fn rebuild_rows(&mut self) {
        if self.search.is_some() {
            self.order = (0..self.entries.len()).collect();
            self.rows = self.order.iter().copied().map(Row::Entry).collect();
            return;
        }
        let mut indices: Vec<usize> = (0..self.entries.len()).collect();
        if let Some(filter) = &self.filter {
            let needle = filter.to_lowercase();
            indices.retain(|&i| self.entries[i].name.to_lowercase().contains(&needle));
        }
        let sort = self.sort;
        indices
            .sort_by(|&a, &b| tally_core::entry::compare(&self.entries[a], &self.entries[b], sort));
        self.order = indices.clone();
        self.rows.clear();
        if self.group == GroupKey::None {
            self.rows.extend(indices.into_iter().map(Row::Entry));
        } else {
            let ordered: Vec<Entry> = indices.iter().map(|&i| self.entries[i].clone()).collect();
            let groups =
                tally_core::entry::group_entries(&ordered, self.group, chrono::Local::now());
            for group in groups {
                if group.indices.is_empty() {
                    continue;
                }
                self.rows.push(Row::Group(group.label));
                for i in group.indices {
                    self.rows.push(Row::Entry(indices[i]));
                }
            }
        }
    }

    pub fn visible_entries(&self) -> impl Iterator<Item = &Entry> {
        self.rows.iter().filter_map(|row| match row {
            Row::Entry(i) => self.entries.get(*i),
            Row::Group(_) => None,
        })
    }

    pub fn scroll_key_for(&self) -> String {
        format!("{}-{}", self.scroll_key, self.generation)
    }

    pub fn entry(&self, path: &PathBuf) -> Option<&Entry> {
        self.entries.iter().find(|e| &e.path == path)
    }

    pub fn selected_entries(&self) -> Vec<&Entry> {
        self.entries
            .iter()
            .filter(|e| self.selection.contains(&e.path))
            .collect()
    }

    pub fn cursor_entry(&self) -> Option<&Entry> {
        self.cursor.as_ref().and_then(|p| self.entry(p))
    }

    pub fn select_only(&mut self, path: PathBuf) {
        self.selection.clear();
        self.selection.insert(path.clone());
        self.cursor = Some(path.clone());
        self.anchor = Some(path);
    }

    pub fn toggle_select(&mut self, path: PathBuf) {
        if self.selection.contains(&path) {
            self.selection.remove(&path);
        } else {
            self.selection.insert(path.clone());
        }
        self.cursor = Some(path.clone());
        self.anchor = Some(path);
    }

    pub fn select_range_to(&mut self, path: PathBuf) {
        let Some(anchor) = self.anchor.as_ref().or(self.cursor.as_ref()) else {
            self.select_only(path);
            return;
        };
        let position = |target: &PathBuf| {
            self.rows
                .iter()
                .position(|row| matches!(row, Row::Entry(i) if &self.entries[*i].path == target))
        };
        let Some(a) = position(anchor) else {
            self.select_only(path);
            return;
        };
        let Some(b) = position(&path) else {
            return;
        };
        for row in &self.rows[a.min(b)..=a.max(b)] {
            if let Row::Entry(i) = row
                && let Some(entry) = self.entries.get(*i)
            {
                self.selection.insert(entry.path.clone());
            }
        }
        self.cursor = Some(path);
    }

    pub fn move_cursor(&mut self, delta: isize, how: CursorMove) {
        let current = self
            .cursor
            .as_ref()
            .and_then(|path| self.visible_entries().position(|entry| &entry.path == path))
            .unwrap_or(0);
        let next = current.saturating_add_signed(delta);
        let Some(path) = self
            .visible_entries()
            .take(next.saturating_add(1))
            .last()
            .map(|entry| entry.path.clone())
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
        self.selection = self.visible_entries().map(|e| e.path.clone()).collect();
        if self.cursor.is_none() {
            let first = self.visible_entries().next().map(|e| e.path.clone());
            self.cursor = first;
        }
        if self.selection.is_empty()
            && let Some(cursor) = self.cursor.clone()
        {
            self.selection.insert(cursor);
        }
    }

    pub fn invert_selection(&mut self) {
        let all: Vec<PathBuf> = self.visible_entries().map(|e| e.path.clone()).collect();
        self.selection = all
            .into_iter()
            .filter(|p| !self.selection.contains(p))
            .collect();
        if self.selection.is_empty() {
            self.cursor = None;
            self.anchor = None;
        } else if self
            .cursor
            .as_ref()
            .is_none_or(|c| !self.selection.contains(c))
        {
            self.cursor = self.selection.iter().next().cloned();
            self.anchor = self.cursor.clone();
        }
    }

    fn retain_listing_selection(&mut self) {
        let paths = (self.selection.len() > 1).then(|| {
            self.entries
                .iter()
                .map(|entry| &entry.path)
                .collect::<HashSet<_>>()
        });
        let present = |path: &PathBuf| match &paths {
            Some(paths) => paths.contains(path),
            None => self.entries.iter().any(|entry| &entry.path == path),
        };
        self.selection.retain(present);
        if self.cursor.as_ref().is_some_and(|p| !present(p)) {
            self.cursor = None;
        }
        if self.anchor.as_ref().is_some_and(|p| !present(p)) {
            self.anchor = self.cursor.clone();
        }
    }

    pub fn clear_search_state(&mut self) {
        self.search = None;
        if let Some(entries) = self.search_backup.take() {
            self.entries = entries;
            self.retain_listing_selection();
        }
        self.rebuild_rows();
    }

    pub fn clear_selection(&mut self) {
        self.selection.clear();
        self.cursor = None;
        self.anchor = None;
    }

    pub fn request_sizes(&mut self, config: &Config) {
        if !config.views.calculate_folder_sizes {
            return;
        }
        for entry in &self.entries {
            if entry.is_dir_like() && !self.sizes_requested.contains(&entry.path) {
                self.sizes_requested.insert(entry.path.clone());
            }
        }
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

fn split_pane(source: &Pane, id: u64, config: &Config) -> Pane {
    let mut pane = Pane::new(id, source.location.clone(), config);
    pane.view = source.view;
    pane.sort = source.sort;
    pane.group = source.group;
    pane.show_hidden = source.show_hidden;
    pane.archive_password = source.archive_password.clone();
    pane.selection.clear();
    pane
}

pub struct Tab {
    pub panes: Vec<Pane>,
    pub active: usize,
    pub split_ratio: f32,
}

impl Tab {
    pub fn new(pane: Pane) -> Tab {
        Tab {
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

pub enum Dialog {
    ReplaceSave(Vec<PathBuf>),
    BatchRename {
        find: TextEdit,
        replace: TextEdit,
        regex: bool,
        keep_ext: bool,
    },
    ConfirmDelete {
        targets: Vec<tally_core::operations::DeleteTarget>,
        in_trash: bool,
    },
    EmptyTrash {
        targets: Vec<tally_core::operations::DeleteTarget>,
        size: u64,
    },
    Properties {
        entry: Entry,
        info: Option<MediaInfo>,
    },
    Conflict {
        conflict: Conflict,
        apply_to_all: bool,
    },
    Password {
        action: PendingArchive,
        edit: TextEdit,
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
    Scripts {
        paths: Vec<PathBuf>,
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
}

pub enum PendingArchive {
    Extract {
        archive: PathBuf,
        members: Option<Vec<String>>,
        dest: PathBuf,
    },
    Browse {
        pane: u64,
        source: PathBuf,
    },
}

pub struct Glance {
    pub entry: Entry,
    pub index: usize,
    pub zoom: ImageZoom,
    pub content: GlanceContent,
    pub player: Option<Player>,
}

pub enum GlanceContent {
    Loading,
    Image { image: Image },
    Text(String),
    Video,
    Error(String),
}

pub struct ToastState {
    pub title: String,
    pub detail: Option<String>,
    pub error: Option<crate::diagnostics::ErrorReport>,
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
                .any(|g| g.is_match(std::path::Path::new(&entry.raw_name)))
            || entry.mime.as_deref().is_some_and(|m| {
                self.types
                    .iter()
                    .any(|t| tally_core::xdg::matches_mime(m, t))
            })
    }
}

pub struct ChooserState {
    pub filter: ChooserFilter,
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
        .unwrap_or(FALLBACK_NAME_MAX)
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
    Ok(if path.symlink_metadata().is_ok() {
        SaveTarget::Replace(path)
    } else {
        SaveTarget::New(path)
    })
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
    pub fn save_step(&mut self, dir: &Path, confirmed: Option<&[PathBuf]>) -> SaveStep {
        if !self.request.files.is_empty() {
            return save_files_step(dir, &self.request.files, confirmed);
        }
        match save_target(dir, &self.name.text) {
            Err(error) => {
                self.name_error = Some(error);
                self.name.focused = true;
                SaveStep::Stay
            }
            Ok(SaveTarget::New(path)) => SaveStep::Accept(vec![path]),
            Ok(SaveTarget::Replace(path)) => {
                let paths = vec![path];
                if confirmed == Some(paths.as_slice()) {
                    SaveStep::Accept(paths)
                } else {
                    SaveStep::Confirm(paths)
                }
            }
        }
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

pub struct Ui {
    pub changes: Option<crate::watch::Changes>,
    pub thumbnail_settings: tally_core::config::Thumbnails,
    pub id: u64,
    pub services: Arc<Services>,
    pub tabs: Vec<Tab>,
    pub active_tab: usize,
    pub focus: FocusArea,
    pub sidebar_open: bool,
    pub collapsed_sections: std::collections::HashSet<&'static str>,
    pub sidebar_width: f32,
    pub scale_seen: f32,
    pub preview_open: bool,
    pub preview_width: f32,
    pub location_edit: Option<TextEdit>,
    pub location_suggestions: Vec<String>,
    pub location_suggestion: Option<String>,
    pub location_suggest_query: Option<String>,
    pub search_edit: TextEdit,
    pub search_open: bool,
    pub search_scope: tally_core::config::TypingMode,
    pub palette: Option<crate::palette::PaletteState>,
    pub glance: Option<Glance>,
    pub dialog: Option<Dialog>,
    pub context_menu: Option<crate::menus::ContextMenuState>,
    pub tab_drops: crate::tabs::TabDrops,
    pub menus: crate::menus::Menus,
    pub settings: Option<crate::settings::SettingsState>,
    pub operations_open: bool,
    pub operations_anchor: OperationsAnchor,
    pub cancelling_jobs: HashSet<u64>,
    pub jobs: Vec<JobView>,
    pub conflicts: Vec<(u64, Conflict, Sender<ConflictChoice>, bool)>,
    pub conflict_default: Option<ConflictChoice>,
    pub overlay_was_open: bool,
    pub toasts: rune_kit::ToastStack<ToastState>,
    pub toast_clock: Instant,
    pub toast_hovered: bool,
    pub toast_focused: bool,
    pub chooser: Option<ChooserState>,
    pub chooser_request: Option<u64>,
    pub icon_size: Option<f32>,
    pub trash_hovered: bool,
    pub spring: Option<(SpringTarget, Instant)>,
    pub dragging: HashSet<PathBuf>,
    pub marquee: Option<crate::marquee::Marquee>,
    pub status_note: Option<StatusNote>,
    pub chooser_mode: bool,
    pub window_def: WindowDef,
    pub title_override: Option<String>,
    pub pending_select: Option<PathBuf>,
    pub inline_edit: Option<InlineEdit>,
    pub inline_scratch: TextEdit,
    pub drives: Vec<Drive>,
    pub remote_mounts: Vec<(String, String)>,
    pub drive_busy: HashSet<PathBuf>,
    pub remote_busy: HashSet<String>,
    pub bookmarks: Vec<tally_core::xdg::Bookmark>,
    pub user_dirs: tally_core::xdg::UserDirs,
    pub folder_tree: Option<TreeModel<FileNode<()>>>,
    pub open_with_apps: Vec<tally_core::xdg::AppEntry>,
    pub open_with_default: Option<String>,
    pub open_with_filter: TextEdit,
    pub open_with_selected: usize,
    pub window_size: [f32; 2],
    pub last_frame_size: [f32; 2],
    pub typeahead: String,
    pub typeahead_at: Option<Instant>,
    pub closed_tabs: Vec<Location>,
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
            || self.glance.is_some()
            || self.dialog.is_some()
            || self.settings.is_some()
    }

    pub fn new(initial: Option<Location>, chooser: Option<ChooserState>) -> Ui {
        let services = Services::global();
        let config = services.config();
        let id = services.registry.next_id();
        let (location, pending_selection) = match initial {
            Some(Location::Local(path)) if path.is_file() => {
                if tally_core::archive::format_for(&path).is_some() {
                    if services.config().general.browse_archives {
                        (
                            Location::Archive(ArchiveLocation {
                                source: path,
                                inner: Vec::new(),
                            }),
                            None,
                        )
                    } else {
                        (
                            Location::local(
                                path.parent()
                                    .unwrap_or_else(|| std::path::Path::new("/"))
                                    .to_path_buf(),
                            ),
                            Some(path),
                        )
                    }
                } else {
                    (
                        Location::local(
                            path.parent()
                                .unwrap_or_else(|| std::path::Path::new("/"))
                                .to_path_buf(),
                        ),
                        Some(path),
                    )
                }
            }
            Some(other) => (other, None),
            None => (Location::home(), None),
        };
        let mut pane = Pane::new(id * 16 + 1, location, &config);
        if chooser.is_some() {
            pane.view = config.chooser.view_mode;
            pane.sort.key = config.chooser.sort_by;
            pane.sort.descending = config.chooser.sort_descending;
            pane.show_hidden = config.chooser.show_hidden;
        }
        if let Some(path) = pending_selection {
            pane.pending_selection.push(path);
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
            id,
            services,
            tabs,
            active_tab: 0,
            focus: FocusArea::View,
            collapsed_sections: Default::default(),
            tab_drops: Default::default(),
            sidebar_open: !chooser_mode
                && config.appearance.show_sidebar
                && config.appearance.window_width >= crate::view::NARROW_WIDTH,
            sidebar_width: config.appearance.sidebar_width,
            scale_seen: 1.0,
            preview_open: !chooser_mode && config.appearance.show_preview,
            preview_width: config.appearance.preview_width,
            location_edit: None,
            location_suggestions: Vec::new(),
            location_suggestion: None,
            location_suggest_query: None,
            search_edit: TextEdit::new(""),
            search_open: false,
            search_scope: config.general.typing,
            palette: None,
            glance: None,
            dialog: None,
            context_menu: None,
            menus: crate::menus::Menus::default(),
            settings: None,
            operations_open: false,
            operations_anchor: OperationsAnchor::Toolbar,
            cancelling_jobs: HashSet::new(),
            jobs: Vec::new(),
            conflicts: Vec::new(),
            conflict_default: None,
            overlay_was_open: false,
            toasts: Default::default(),
            toast_clock: Instant::now(),
            toast_hovered: false,
            toast_focused: false,
            chooser,
            chooser_request,
            icon_size: None,
            trash_hovered: false,
            spring: None,
            dragging: HashSet::new(),
            marquee: None,
            status_note: None,
            chooser_mode,
            window_def: WindowDef::default(),
            title_override: None,
            pending_select: None,
            inline_edit: None,
            inline_scratch: TextEdit::default(),
            drives: Vec::new(),
            remote_mounts: Vec::new(),
            drive_busy: HashSet::new(),
            remote_busy: HashSet::new(),
            bookmarks: Vec::new(),
            user_dirs: tally_core::xdg::UserDirs::load(),
            folder_tree: None,
            open_with_apps: Vec::new(),
            open_with_default: None,
            open_with_filter: TextEdit::new(""),
            open_with_selected: 0,
            window_size: [
                config.appearance.window_width,
                config.appearance.window_height,
            ],
            last_frame_size: [0.0, 0.0],
            typeahead: String::new(),
            typeahead_at: None,
            closed_tabs: Vec::new(),
        };
        if !crate::view::preview_fits(&ui) {
            ui.preview_open = false;
        }
        ui.update_window_info();
        ui
    }

    pub fn new_chooser(request: PortalRequest, reply: Sender<PortalResponse>) -> Ui {
        let services = Services::global();
        let config = services.config();
        let last = services.state.lock().last_chooser_folder.clone();
        let start = chooser_start(&request, &config, last.as_deref());
        let mut request = request;
        let filter = normalize_chooser(&mut request);
        let mut name = TextEdit::new(request.current_name.clone().unwrap_or_default());
        name.focused = true;
        Ui::new(
            Some(start),
            Some(ChooserState {
                filter,
                open_select: None,
                request,
                reply,
                name,
                name_error: None,
            }),
        )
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
        let saved = if config.views.remember_folder_views {
            let uri = self.find_pane(pane_id).map(|p| p.location.uri());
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
        }
        self.request_listing(pane_id, config);
    }

    fn request_listing(&mut self, pane_id: u64, config: &Config) {
        let Some(pane) = self.find_pane_mut(pane_id) else {
            return;
        };
        pane.loading = true;
        pane.error = None;
        pane.generation += 1;
        let generation = pane.generation;
        let location = pane.location.clone();
        let show_hidden = pane.show_hidden;
        let show_backups = config.views.show_backups;
        let follow = config.advanced.follow_symlinks;
        let archive_password = self
            .find_pane(pane_id)
            .and_then(|p| p.archive_password.clone());
        self.services.start_listing(
            self.id,
            pane_id,
            generation,
            location,
            show_hidden,
            show_backups,
            follow,
            archive_password,
        );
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
        let requests = pane.reset_miller(config);
        for (id, location) in requests {
            self.services.start_listing(
                window,
                id,
                1,
                location,
                show_hidden,
                config.views.show_backups,
                config.advanced.follow_symlinks,
                None,
            );
        }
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
        let config = self.services.config();
        let (location, select) = match &location {
            Location::Local(path) if path.is_file() => {
                if tally_core::archive::format_for(path).is_some() && config.general.browse_archives
                {
                    (
                        Location::Archive(ArchiveLocation {
                            source: path.clone(),
                            inner: Vec::new(),
                        }),
                        None,
                    )
                } else {
                    (
                        Location::local(
                            path.parent()
                                .unwrap_or_else(|| std::path::Path::new("/"))
                                .to_path_buf(),
                        ),
                        Some(path.clone()),
                    )
                }
            }
            _ => (location, None),
        };
        if let Some(select) = select {
            self.pending_select = Some(select);
        }
        self.inline_edit = None;
        self.search_open = false;
        self.search_edit.replace_text("");
        self.search_edit.focused = false;
        self.focus = FocusArea::View;
        let pane = self.pane_mut();
        pane.history_push(location.clone());
        let keep_password = matches!(
            (&pane.location, &location),
            (Location::Archive(a), Location::Archive(b)) if a.source == b.source
        );
        if !keep_password {
            pane.archive_password = None;
        }
        pane.location = location.clone();
        pane.search = None;
        pane.search_backup = None;
        pane.thumbnails.clear();
        pane.entries.clear();
        pane.rows.clear();
        pane.order.clear();
        pane.selection.clear();
        pane.cursor = None;
        pane.anchor = None;
        pane.filter = None;
        pane.loading = true;
        let config_limit = config.advanced.recent_locations;
        if self.chooser_request.is_none() {
            self.services
                .state
                .lock()
                .remember_location(&location, config_limit);
            self.services.save_state();
            if self.window_size[0] < crate::view::NARROW_WIDTH {
                self.sidebar_open = false;
            }
        }
        let pane_id = self.pane().id;
        self.services.cancel_search(pane_id);
        self.start_pane_listing(pane_id, &config);
        self.update_window_info();
    }

    pub fn go_back(&mut self) {
        self.history_go(false);
    }

    pub fn go_forward(&mut self) {
        self.history_go(true);
    }

    fn history_go(&mut self, forward: bool) {
        self.inline_edit = None;
        if !self.pane_mut().history_step(forward, location_exists) {
            return;
        }
        self.search_open = false;
        self.search_edit = rune::TextEdit::new("");
        self.reload_current();
        self.update_window_info();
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
        for pane in &removed.panes {
            self.services.cancel_search(pane.id);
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
            let dropped: Vec<u64> = tab.panes.iter().map(|pane| pane.id).collect();
            tab.panes = vec![kept];
            tab.active = 0;
            for id in dropped {
                self.services.cancel_search(id);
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
        self.services.cancel_search(removed.id);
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

    pub fn overlay_open(&self) -> bool {
        self.dialog.is_some()
            || !self.conflicts.is_empty()
            || self.glance.is_some()
            || self.palette.is_some()
            || self.settings.is_some()
            || self.context_menu.is_some()
            || self.operations_open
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

    pub fn update_window_info(&mut self) {
        if self.chooser_request.is_some() {
            return;
        }
        let mut def = WindowDef {
            tabs: Vec::new(),
            active_tab: self.active_tab,
            show_sidebar: Some(self.sidebar_open),
            sidebar_width: Some(self.sidebar_width),
            show_preview: Some(self.preview_open),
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
                    selection: pane
                        .selection
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect(),
                    scroll: None,
                    miller_depth: None,
                });
            }
            def.tabs.push(tab_def);
        }
        self.window_def = def.clone();
        let title = self
            .title_override
            .clone()
            .unwrap_or_else(|| format!("{} - Tally", self.pane().location.title()));
        self.services.registry.upsert(WindowInfo {
            id: self.id,
            title,
            definition: def,
            active_location: self.pane().location.uri(),
            active_pane: self.pane().location.title(),
            focused: self.services.registry.focused() == Some(self.id),
        });
    }

    pub fn apply_def(&mut self, def: WindowDef) {
        let def = def.normalized();
        let config = self.services.config();
        let mut tabs = Vec::new();
        for tab_def in &def.tabs {
            let mut panes = Vec::new();
            for pane_def in &tab_def.panes {
                let mut location = Location::from_input(&pane_def.location, None);
                let mut pending = Vec::new();
                if let Location::Local(path) = &location
                    && path.is_file()
                {
                    if tally_core::archive::format_for(path).is_some()
                        && config.general.browse_archives
                    {
                        location = Location::Archive(ArchiveLocation {
                            source: path.clone(),
                            inner: Vec::new(),
                        });
                    } else {
                        pending.push(path.clone());
                        location = Location::local(
                            path.parent()
                                .unwrap_or_else(|| std::path::Path::new("/"))
                                .to_path_buf(),
                        );
                    }
                }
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
                pending.extend(pane_def.selection.iter().map(PathBuf::from));
                pane.pending_selection = pending;
                panes.push(pane);
            }
            if panes.is_empty() {
                continue;
            }
            let mut tab = Tab {
                panes,
                active: tab_def.active_pane,
                split_ratio: tab_def.split.unwrap_or(0.5),
            };
            tab.active = tab.active.min(tab.panes.len() - 1);
            tabs.push(tab);
        }
        if tabs.is_empty() {
            return;
        }
        self.tabs = tabs;
        self.active_tab = def.active_tab.min(self.tabs.len() - 1);
        if let Some(title) = def.title.clone() {
            self.title_override = Some(title);
        }
        if let Some(open) = def.show_sidebar {
            self.sidebar_open = open;
        }
        if let Some(width) = def.sidebar_width {
            self.sidebar_width = width;
        }
        if let Some(open) = def.show_preview {
            self.preview_open = open;
        }
        if let Some(width) = def.preview_width {
            self.preview_width = width;
        }
        self.start_listing();
        self.update_window_info();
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
                let mut entries = list(&column.location, ListOptions::default()).entries;
                tally_core::entry::sort_entries(&mut entries, self.pane.sort);
                column.entries = entries;
                column.loading = false;
            }
            let listing = list(&self.pane.location, ListOptions::default());
            self.pane.apply_listing(listing, &self.config);
            if self.pane.cursor.is_none() {
                let first = self.pane.visible_entries().next().map(|e| e.path.clone());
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
            let moved = self.pane.history_step(forward, location_exists);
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
                    let mut entries = list(&column.location, ListOptions::default()).entries;
                    tally_core::entry::sort_entries(&mut entries, self.pane.sort);
                    column.entries = entries;
                    column.loading = false;
                }
            }
            if self.pane.miller_active < self.pane.miller.len() && self.pane.cursor.is_none() {
                self.pane.entries = self.pane.miller[self.pane.miller_active].entries.clone();
                self.pane.rebuild_rows();
                let first = self.pane.visible_entries().next().map(|e| e.path.clone());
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
        h.pane.folder_sizes.insert(path.clone(), (Some(1), Some(3)));
        h.reload();
        assert_eq!(
            h.pane
                .entries
                .iter()
                .find(|e| e.path == path)
                .unwrap()
                .folder_items,
            Some(3)
        );
        std::fs::rename(&path, h.root.join("old")).unwrap();
        std::fs::create_dir(&path).unwrap();
        h.reload();
        assert!(!h.pane.folder_sizes.contains_key(&path));
    }

    #[test]
    fn back_and_forward_walk_one_entry_per_press() {
        let mut h = Harness::new();
        let stops = ["a", "a/b", "f", "h", "a/e"];
        let mut visited = vec![h.pane.location.clone()];
        for stop in stops {
            h.navigate(h.path(stop));
            visited.push(h.pane.location.clone());
        }
        for expected in visited.iter().rev().skip(1) {
            assert!(h.step(false));
            assert_eq!(&h.pane.location, expected);
        }
        for _ in 0..STEPS {
            assert!(!h.step(false));
            assert_eq!(h.pane.history_index, 0);
            assert_eq!(h.pane.location, visited[0]);
        }
        for expected in visited.iter().skip(1) {
            assert!(h.step(true));
            assert_eq!(&h.pane.location, expected);
        }
        for _ in 0..STEPS {
            assert!(!h.step(true));
            assert_eq!(h.pane.history_index, visited.len() - 1);
        }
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
    fn deleted_folders_are_pruned_from_history() {
        let mut h = Harness::new();
        for stop in ["a", "a/b", "f", "h"] {
            h.navigate(h.path(stop));
        }
        std::fs::remove_dir_all(h.root.join("a/b")).unwrap();
        std::fs::remove_dir_all(h.root.join("f")).unwrap();
        assert!(h.step(false));
        assert_eq!(h.pane.location, h.path("a"));
        assert!(!h.pane.history.contains(&h.path("f")));
        assert!(!h.pane.history.contains(&h.path("a/b")));
        assert!(h.step(false));
        assert_eq!(h.pane.location, Location::local(h.root.clone()));
        assert!(!h.step(false));
        assert!(h.step(true));
        assert_eq!(h.pane.location, h.path("a"));
        assert!(h.step(true));
        assert_eq!(h.pane.location, h.path("h"));
        assert!(!h.step(true));
    }

    #[test]
    fn all_missing_history_leaves_location_untouched() {
        let mut h = Harness::new();
        h.navigate(h.path("h"));
        h.navigate(h.path("f"));
        std::fs::remove_dir_all(h.root.join("h")).unwrap();
        h.pane.history[0] = Location::local(h.root.join("gone"));
        assert!(!h.step(false));
        assert_eq!(h.pane.location, h.path("f"));
        assert_eq!(h.pane.history.len(), 1);
        assert_eq!(h.pane.history_index, 0);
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
                            .map(|e| e.path.clone());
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
    fn listing_for_a_location_left_behind_does_not_replace_entries() {
        let mut h = Harness::new();
        h.navigate(h.path("a/b"));
        let previous = h.pane.location.clone();
        assert!(h.left());
        let before: Vec<_> = h.pane.entries.iter().map(|e| e.path.clone()).collect();
        let stale = list(&previous, ListOptions::default());
        h.pane.apply_listing(stale, &h.config);
        let after: Vec<_> = h.pane.entries.iter().map(|e| e.path.clone()).collect();
        assert_eq!(before, after);
        assert_eq!(h.pane.location, h.path("a"));
        h.check();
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
            filter: ChooserFilter::default(),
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
        pane.entries = vec![Entry::from_path(selected.clone(), true)];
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
            assert!(pane.order.is_empty());
            assert!(pane.rows.is_empty());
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
mod browser_pbt_tests;
