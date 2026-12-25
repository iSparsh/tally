pub mod bundled;
pub mod manifest;
pub mod protocol;
pub mod runtime;
pub mod store;

use std::path::PathBuf;

pub use bundled::{Bundled, BundledSettings, TailnetProtocol};
pub use manifest::{
    ActionDef, ChoiceOption, InputDef, MANIFEST_FILE, Manifest, MenuSurface, OutputMode,
    PluginSource, PreviewDef, PreviewOutput, SelectionContext, SendDef, SettingDef, SettingKind,
    SettingValue, UnderRule, access_descriptions, read_icon_svg, validate_path,
};
pub use protocol::{Outcome, PreviewContent, ProgressUpdate, Request, SendTarget};
pub use runtime::{CancelHandle, PluginError, ScriptResult, call, run_preview, run_script};
pub use store::{
    LoadedPluginStore, PluginRecord, PluginStore, discover, discover_in, trash_plugin_path,
    trash_plugin_path_in,
};

pub fn plugins_dir() -> PathBuf {
    crate::config::config_dir().join("plugins")
}

pub fn state_path() -> PathBuf {
    crate::config::config_dir().join("plugins.toml")
}

pub fn scripts_dir() -> PathBuf {
    crate::xdg::scripts_dir()
}

pub fn split_action_id(full_id: &str) -> Option<(&str, &str)> {
    let (plugin_id, action_id) = full_id.split_once(':')?;
    if plugin_id.is_empty() || action_id.is_empty() || action_id.contains(':') {
        return None;
    }
    Some((plugin_id, action_id))
}

pub fn full_action_id(plugin_id: &str, action_id: &str) -> String {
    format!("{plugin_id}:{action_id}")
}
