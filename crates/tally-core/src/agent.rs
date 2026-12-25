use serde::{Deserialize, Serialize};

use crate::entry::{GroupKey, SortKey};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WindowDef {
    pub title: Option<String>,
    pub size: Option<[f32; 2]>,
    pub tabs: Vec<TabDef>,
    pub active_tab: usize,
    pub show_sidebar: Option<bool>,
    pub sidebar_width: Option<f32>,
    pub show_preview: Option<bool>,
    pub preview_width: Option<f32>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TabDef {
    pub panes: Vec<PaneDef>,
    pub active_pane: usize,
    pub split: Option<f32>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PaneDef {
    pub location: String,
    pub view: Option<String>,
    pub sort: Option<String>,
    pub descending: Option<bool>,
    pub group: Option<String>,
    pub show_hidden: Option<bool>,
    pub selection: Vec<String>,
    pub scroll: Option<f32>,
    pub miller_depth: Option<usize>,
}

impl WindowDef {
    pub fn single(location: impl Into<String>) -> WindowDef {
        WindowDef {
            tabs: vec![TabDef {
                panes: vec![PaneDef {
                    location: location.into(),
                    ..PaneDef::default()
                }],
                active_pane: 0,
                split: None,
            }],
            ..WindowDef::default()
        }
    }

    pub fn normalized(mut self) -> WindowDef {
        if self.tabs.is_empty() {
            self.tabs.push(TabDef {
                panes: vec![PaneDef {
                    location: "~".into(),
                    ..PaneDef::default()
                }],
                active_pane: 0,
                split: None,
            });
        }
        for tab in &mut self.tabs {
            tab.panes.truncate(2);
            if tab.panes.is_empty() {
                tab.panes.push(PaneDef {
                    location: "~".into(),
                    ..PaneDef::default()
                });
            }
            tab.active_pane = tab.active_pane.min(tab.panes.len() - 1);
            tab.split = tab.split.filter(|split| split.is_finite());
        }
        self.active_tab = self.active_tab.min(self.tabs.len() - 1);
        self.size = self
            .size
            .filter(|size| size.iter().all(|side| side.is_finite()));
        self.sidebar_width = self.sidebar_width.filter(|width| width.is_finite());
        self.preview_width = self.preview_width.filter(|width| width.is_finite());
        self
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WindowSummary {
    pub id: u64,
    pub title: String,
    pub tabs: usize,
    pub panes: usize,
    pub active_location: String,
    pub active_pane: String,
    pub focused: bool,
    pub definition: Option<WindowDef>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActionSpec {
    pub id: String,
    pub label: String,
    pub category: String,
    pub shortcut: Option<String>,
    pub args: Option<String>,
}

impl ActionSpec {}

pub fn parse_view(value: &str) -> Option<crate::config::ViewMode> {
    Some(match value.to_ascii_lowercase().as_str() {
        "grid" | "icons" => crate::config::ViewMode::Grid,
        "list" | "details" => crate::config::ViewMode::List,
        "miller" | "columns" | "column" => crate::config::ViewMode::Miller,
        _ => return None,
    })
}

pub fn parse_sort(value: &str) -> Option<SortKey> {
    SortKey::from_id(&value.to_ascii_lowercase())
}

pub fn parse_group(value: &str) -> Option<GroupKey> {
    Some(match value.to_ascii_lowercase().as_str() {
        "none" => GroupKey::None,
        "type" => GroupKey::Type,
        "modified" | "date" | "date_modified" => GroupKey::Modified,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_minimal_definition_normalizes_to_one_pane() {
        let def = WindowDef {
            tabs: vec![TabDef::default()],
            active_tab: 3,
            ..WindowDef::default()
        }
        .normalized();
        assert_eq!(def.tabs.len(), 1);
        assert_eq!(def.tabs[0].panes[0].location, "~");
        assert_eq!(def.active_tab, 0);
    }

    #[test]
    fn definition_round_trips_json() {
        let def = WindowDef::single("~/Downloads");
        let text = serde_json::to_string(&def).unwrap();
        let back: WindowDef = serde_json::from_str(&text).unwrap();
        assert_eq!(back.tabs[0].panes[0].location, "~/Downloads");
    }
}
