use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config;
use crate::entry::{GroupKey, SortKey};
use crate::location::Location;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub schema_version: u32,
    pub sidebar_order: Vec<String>,
    pub sidebar_hidden: Vec<String>,
    pub sidebar_separators: BTreeMap<String, String>,
    pub recent_locations: Vec<String>,
    pub recent_commands: Vec<String>,
    pub last_chooser_folder: Option<String>,
    pub folder_views: BTreeMap<String, FolderView>,
    pub column_widths: BTreeMap<String, f32>,
    pub last_window: Option<SavedWindow>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            schema_version: 1,
            sidebar_order: Vec::new(),
            sidebar_hidden: Vec::new(),
            sidebar_separators: BTreeMap::new(),
            recent_locations: Vec::new(),
            recent_commands: Vec::new(),
            last_chooser_folder: None,
            folder_views: BTreeMap::new(),
            column_widths: BTreeMap::new(),
            last_window: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct FolderView {
    pub view_mode: String,
    pub sort_by: SortKey,
    pub descending: bool,
    pub group_by: GroupKey,
    pub show_hidden: bool,
    pub miller_width: f32,
}

impl Default for FolderView {
    fn default() -> Self {
        Self {
            view_mode: "list".into(),
            sort_by: SortKey::Name,
            descending: false,
            group_by: GroupKey::None,
            show_hidden: false,
            miller_width: 0.0,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedWindow {
    pub tabs: Vec<SavedTab>,
    pub active_tab: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedTab {
    pub panes: Vec<String>,
    pub active_pane: usize,
    pub split: Option<f32>,
}

impl State {
    pub fn path() -> PathBuf {
        config::state_dir().join("state.toml")
    }

    pub fn load() -> State {
        Self::load_from(&Self::path())
    }

    pub fn load_from(path: &Path) -> State {
        let Ok(text) = std::fs::read_to_string(path) else {
            return State::default();
        };
        toml::from_str(&text).unwrap_or_default()
    }

    pub fn save(&self) {
        let _ = self.save_to(&Self::path());
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = toml::to_string_pretty(self).context("serializing state")?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn remember_location(&mut self, location: &Location, limit: usize) {
        let uri = location.uri();
        self.recent_locations.retain(|l| l != &uri);
        self.recent_locations.insert(0, uri);
        self.recent_locations.truncate(limit.max(1));
    }

    pub fn remember_command(&mut self, id: &str, limit: usize) {
        self.recent_commands.retain(|c| c != id);
        self.recent_commands.insert(0, id.to_string());
        self.recent_commands.truncate(limit.max(1));
    }

    pub fn recent_decoded(&self, limit: usize) -> Vec<Location> {
        self.recent_locations
            .iter()
            .take(limit)
            .filter_map(|s| Location::from_input(s, None).into())
            .collect()
    }

    pub fn folder_view(&self, location: &Location) -> Option<&FolderView> {
        self.folder_views.get(&location.uri())
    }

    pub fn set_folder_view(&mut self, location: &Location, view: FolderView) {
        if self.folder_views.len() > 4096 {
            if let Some(key) = self.folder_views.keys().next().cloned() {
                self.folder_views.remove(&key);
            }
        }
        self.folder_views.insert(location.uri(), view);
    }

    pub fn remove_folder_view(&mut self, location: &Location) {
        self.folder_views.remove(&location.uri());
    }

    pub fn is_sidebar_hidden(&self, id: &str) -> bool {
        self.sidebar_hidden.iter().any(|s| s == id)
    }

    pub fn set_sidebar_hidden(&mut self, id: &str, hidden: bool) {
        self.sidebar_hidden.retain(|s| s != id);
        if hidden {
            self.sidebar_hidden.push(id.to_string());
        }
    }

    pub fn order_key(&self, default: usize, id: &str) -> usize {
        self.sidebar_order
            .iter()
            .position(|s| s == id)
            .unwrap_or(default)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.toml");
        let mut state = State::default();
        state.remember_location(&Location::home(), 10);
        state.set_folder_view(
            &Location::home(),
            FolderView {
                show_hidden: true,
                ..FolderView::default()
            },
        );
        state.save_to(&path).unwrap();
        let loaded = State::load_from(&path);
        assert_eq!(loaded.recent_locations.len(), 1);
        assert!(loaded.folder_view(&Location::home()).unwrap().show_hidden);
    }
}
