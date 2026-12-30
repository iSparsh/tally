use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::archive::{ArchiveFormat, Compression};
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
    pub recent_visits: BTreeMap<String, u64>,
    pub recent_commands: Vec<String>,
    pub last_chooser_folder: Option<String>,
    pub folder_views: BTreeMap<String, FolderView>,
    pub column_widths: BTreeMap<String, f32>,
    pub compression: Option<(ArchiveFormat, Compression)>,
    pub appearance: Option<SavedAppearance>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedAppearance {
    pub dark: Option<bool>,
    pub reduced_motion: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            schema_version: 1,
            sidebar_order: Vec::new(),
            sidebar_hidden: Vec::new(),
            sidebar_separators: BTreeMap::new(),
            recent_locations: Vec::new(),
            recent_visits: BTreeMap::new(),
            recent_commands: Vec::new(),
            last_chooser_folder: None,
            folder_views: BTreeMap::new(),
            column_widths: BTreeMap::new(),
            compression: None,
            appearance: None,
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
        match toml::from_str::<State>(&text) {
            Ok(state) => state.without_passwords(),
            Err(_) => {
                let _ = std::fs::rename(path, config::set_aside(path));
                State::default()
            }
        }
    }

    fn without_passwords(mut self) -> Self {
        let clean = |uri: &str| crate::remote::prompt_location(uri);
        let mut seen = std::collections::HashSet::new();
        self.recent_locations = self
            .recent_locations
            .iter()
            .map(|uri| clean(uri))
            .filter(|uri| seen.insert(uri.clone()))
            .collect();
        for (uri, at) in std::mem::take(&mut self.recent_visits) {
            let latest = self.recent_visits.entry(clean(&uri)).or_default();
            *latest = at.max(*latest);
        }
        self.folder_views = std::mem::take(&mut self.folder_views)
            .into_iter()
            .map(|(uri, view)| (clean(&uri), view))
            .collect();
        self.last_chooser_folder = self.last_chooser_folder.as_deref().map(clean);
        self
    }

    pub fn save(&self) {
        let _ = self.save_to(&Self::path());
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        let text = toml::to_string_pretty(&self.clone().without_passwords())
            .context("serializing state")?;
        crate::safe_fs::save(path, text.as_bytes())
    }

    pub fn remember_location(&mut self, location: &Location, limit: usize) {
        let uri = location.uri();
        self.recent_locations.retain(|l| l != &uri);
        self.recent_locations.insert(0, uri.clone());
        self.recent_locations.truncate(limit.max(1));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        self.recent_visits.insert(uri, now);
        let kept = &self.recent_locations;
        self.recent_visits.retain(|uri, _| kept.contains(uri));
    }

    pub fn follow_moves(&mut self, pairs: &[(PathBuf, PathBuf)]) -> bool {
        let mut changed = false;
        for uri in &mut self.recent_locations {
            let Some(path) = crate::location::uri_to_path(uri) else {
                continue;
            };
            let next = crate::xdg::follow_path(&path, pairs, None);
            if next != path {
                let next = crate::location::file_uri(&next);
                if let Some(at) = self.recent_visits.remove(uri) {
                    self.recent_visits.insert(next.clone(), at);
                }
                *uri = next;
                changed = true;
            }
        }
        if changed {
            let mut seen = std::collections::HashSet::new();
            self.recent_locations.retain(|uri| seen.insert(uri.clone()));
        }
        changed
    }

    pub fn forget_folders(&mut self, paths: &[PathBuf]) {
        self.recent_locations.retain(|uri| {
            !matches!(Location::from_input(uri, None), Location::Local(path) if paths.contains(&path))
        });
        let kept = &self.recent_locations;
        self.recent_visits.retain(|uri, _| kept.contains(uri));
    }

    pub fn forget_all_folders(&mut self) {
        self.recent_locations.clear();
        self.recent_visits.clear();
    }

    pub fn recent_folders(&self) -> Vec<(PathBuf, std::time::SystemTime)> {
        self.recent_locations
            .iter()
            .filter_map(|uri| {
                let Location::Local(path) = Location::from_input(uri, None) else {
                    return None;
                };
                let secs = self.recent_visits.get(uri).copied().unwrap_or(0);
                let visited = std::time::UNIX_EPOCH
                    .checked_add(std::time::Duration::from_secs(secs))
                    .unwrap_or(std::time::UNIX_EPOCH);
                Some((path, visited))
            })
            .collect()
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
        if self.folder_views.len() > 4096
            && let Some(key) = self.folder_views.keys().next().cloned()
        {
            self.folder_views.remove(&key);
        }
        self.folder_views.insert(location.uri(), view);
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
        state.appearance = Some(SavedAppearance {
            dark: Some(true),
            reduced_motion: true,
        });
        state.save_to(&path).unwrap();
        let loaded = State::load_from(&path);
        assert_eq!(loaded.recent_locations.len(), 1);
        assert!(loaded.folder_view(&Location::home()).unwrap().show_hidden);
        assert_eq!(loaded.appearance, state.appearance);
    }

    #[test]
    fn saved_passwords_are_dropped_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.toml");
        let mut state = State {
            recent_locations: vec![
                "sftp://me:CANARY@host/a@b".into(),
                "sftp://me@host/a@b".into(),
                "sftp://u:CANARY/w@host".into(),
                "file:///tmp/a@b".into(),
            ],
            last_chooser_folder: Some("smb://me:CANARY@nas/share".into()),
            ..State::default()
        };
        state
            .recent_visits
            .insert("sftp://me:CANARY@host/a@b".into(), 1);
        state
            .folder_views
            .insert("sftp://u:CANARY/w@host".into(), FolderView::default());
        state.recent_visits.insert("sftp://me@host/a@b".into(), 0);
        state.save_to(&path).unwrap();
        assert!(!std::fs::read_to_string(&path).unwrap().contains("CANARY"));
        std::fs::write(&path, toml::to_string(&state).unwrap()).unwrap();
        let loaded = State::load_from(&path);
        assert_eq!(loaded.recent_visits["sftp://me@host/a@b"], 1);
        loaded.save_to(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("CANARY"), "{text}");
        assert_eq!(
            loaded.recent_locations,
            ["sftp://me@host/a@b", "sftp://", "file:///tmp/a@b"]
        );
        assert_eq!(
            loaded.last_chooser_folder.as_deref(),
            Some("smb://me@nas/share")
        );
    }

    #[test]
    fn recent_folders_handles_extreme_timestamps() {
        let mut state = State {
            recent_locations: vec!["file:///tmp/a".into()],
            ..State::default()
        };
        state.recent_visits.insert("file:///tmp/a".into(), u64::MAX);
        let folders = state.recent_folders();
        assert_eq!(folders.len(), 1);
    }
}
