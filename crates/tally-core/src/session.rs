use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::agent::WindowDef;
use crate::journal::boot_id;
use crate::remote::prompt_location;

const FILE: &str = "session.json";
const LOGIN: &str = "XDG_SESSION_ID";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Session {
    pub windows: Vec<WindowDef>,
    login: String,
    finished: bool,
}

impl Session {
    pub fn path() -> PathBuf {
        crate::config::state_dir().join(FILE)
    }

    pub fn running(windows: Vec<WindowDef>) -> Self {
        Self {
            windows: windows.into_iter().map(without_passwords).collect(),
            login: login(),
            finished: false,
        }
    }

    pub fn finished(windows: Vec<WindowDef>) -> Self {
        Self {
            finished: true,
            ..Self::running(windows)
        }
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        crate::safe_fs::save(path, &serde_json::to_vec(self)?)
    }

    pub fn take_from(path: &Path) -> Option<Self> {
        let text = std::fs::read(path).ok()?;
        let _ = std::fs::remove_file(path);
        serde_json::from_slice(&text).ok()
    }

    pub fn crashed(&self) -> bool {
        !self.finished && self.login == login()
    }
}

fn login() -> String {
    let session = std::env::var(LOGIN).unwrap_or_default();
    format!("{} {session}", boot_id())
}

fn without_passwords(mut window: WindowDef) -> WindowDef {
    for pane in window.tabs.iter_mut().flat_map(|tab| &mut tab.panes) {
        pane.location = prompt_location(&pane.location);
    }
    window
}
