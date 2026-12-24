use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::manifest::{
    MANIFEST_FILE, Manifest, PluginSource, SettingValue, load_folder, load_script,
    sanitize_id_from_name, valid_id,
};

const MAX_DISCOVERED: usize = 128;
const STORE_SCHEMA: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginStore {
    pub schema: u32,
    pub enabled: BTreeMap<String, bool>,
    pub settings: BTreeMap<String, BTreeMap<String, SettingValue>>,
}

impl Default for PluginStore {
    fn default() -> Self {
        Self {
            schema: STORE_SCHEMA,
            enabled: BTreeMap::new(),
            settings: BTreeMap::new(),
        }
    }
}

impl PluginStore {
    pub fn load() -> Self {
        Self::load_from(&super::state_path())
    }

    pub fn load_from(path: &Path) -> Self {
        let Ok(text) = fs::read_to_string(path) else {
            return Self::default();
        };
        toml::from_str(&text).unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&super::state_path())
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self).context("serializing plugins.toml")?;
        crate::safe_fs::save(path, text.as_bytes())
            .with_context(|| format!("saving {}", path.display()))
    }

    pub fn is_enabled(&self, id: &str, default_on: bool) -> bool {
        self.enabled.get(id).copied().unwrap_or(default_on)
    }

    pub fn set_enabled(&mut self, id: &str, enabled: bool) {
        self.enabled.insert(id.to_owned(), enabled);
    }

    pub fn set_setting(&mut self, plugin_id: &str, key: &str, value: SettingValue) {
        self.settings
            .entry(plugin_id.to_owned())
            .or_default()
            .insert(key.to_owned(), value);
    }

    pub fn remove_plugin(&mut self, id: &str) {
        self.enabled.remove(id);
        self.settings.remove(id);
    }
}

#[derive(Clone, Debug)]
pub struct PluginRecord {
    pub id: String,
    pub name: String,
    pub source: PluginSource,
    pub executable: Option<PathBuf>,
    pub manifest: Option<Manifest>,
    pub enabled: bool,
    pub problem: Option<String>,
}

impl PluginRecord {
    pub fn usable(&self) -> bool {
        self.enabled && self.problem.is_none() && self.manifest.is_some()
    }

    pub fn settings_for(&self, store: &PluginStore) -> BTreeMap<String, SettingValue> {
        self.manifest
            .as_ref()
            .map(|m| m.clamped_settings(store.settings.get(&self.id)))
            .unwrap_or_default()
    }
}

pub fn discover(store: &PluginStore) -> Vec<PluginRecord> {
    discover_in(&super::plugins_dir(), &super::scripts_dir(), store)
}

pub fn discover_in(
    plugins_dir: &Path,
    scripts_dir: &Path,
    store: &PluginStore,
) -> Vec<PluginRecord> {
    let mut records = Vec::new();
    let mut seen_ids = HashSet::new();
    scan_plugins_dir(plugins_dir, store, &mut seen_ids, &mut records);
    scan_scripts_dir(scripts_dir, store, &mut seen_ids, &mut records);
    records.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    records.truncate(MAX_DISCOVERED);
    records
}

pub fn remove_plugin(id: &str, store: &mut PluginStore) -> Result<()> {
    remove_plugin_in(id, &super::plugins_dir(), &super::scripts_dir(), store)
}

pub fn remove_plugin_in(
    id: &str,
    plugins_dir: &Path,
    scripts_dir: &Path,
    store: &mut PluginStore,
) -> Result<()> {
    let mut removed = false;
    if valid_id(id) && !id.contains(['/', '\\']) {
        let candidate = plugins_dir.join(id);
        if let Ok(meta) = fs::symlink_metadata(&candidate) {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                fs::remove_file(&candidate)?;
            } else {
                crate::safe_fs::remove_whole(&candidate)?;
            }
            removed = true;
        }
    }
    if !removed && let Some(stem) = id.strip_prefix("script.") {
        for dir in [plugins_dir, scripts_dir] {
            if let Ok(entries) = fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let matches_stem = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .is_some_and(|s| sanitize_id_from_name(s) == stem);
                    if matches_stem
                        && let Ok(meta) = fs::symlink_metadata(&path)
                        && !meta.is_dir()
                    {
                        fs::remove_file(&path)?;
                        removed = true;
                        break;
                    }
                }
            }
            if removed {
                break;
            }
        }
    }
    if !removed && let Ok(entries) = fs::read_dir(plugins_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir()
                && let Ok((manifest, _)) = load_folder(&path)
                && manifest.id == id
            {
                let meta = fs::symlink_metadata(&path)?;
                if meta.file_type().is_symlink() {
                    fs::remove_file(&path)?;
                } else {
                    crate::safe_fs::remove_whole(&path)?;
                }
                removed = true;
                break;
            }
        }
    }
    if !removed {
        bail!("plugin `{id}` is not installed");
    }
    store.remove_plugin(id);
    Ok(())
}

fn scan_plugins_dir(
    dir: &Path,
    store: &PluginStore,
    seen_ids: &mut HashSet<String>,
    out: &mut Vec<PluginRecord>,
) {
    let Ok(read) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = read
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| !name.starts_with('.'))
        })
        .collect();
    paths.sort();

    for path in paths.into_iter().take(MAX_DISCOVERED * 2) {
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            if !path.join(MANIFEST_FILE).exists() {
                continue;
            }
            let fallback_name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "plugin".into());
            let fallback_id = sanitize_id_from_name(&fallback_name);
            match load_folder(&path) {
                Ok((manifest, executable)) => {
                    let id = manifest.id.clone();
                    let name = manifest.name.clone();
                    let duplicate = !seen_ids.insert(id.clone());
                    let enabled = store.is_enabled(&id, true);
                    out.push(PluginRecord {
                        id,
                        name,
                        source: PluginSource::Folder(path),
                        executable: Some(executable),
                        manifest: Some(manifest),
                        enabled,
                        problem: duplicate.then(|| {
                            "Another plugin already uses this ID. Remove or rename one of them."
                                .to_owned()
                        }),
                    });
                }
                Err(error) => {
                    let enabled = store.is_enabled(&fallback_id, false);
                    out.push(PluginRecord {
                        id: fallback_id,
                        name: fallback_name,
                        source: PluginSource::Folder(path),
                        executable: None,
                        manifest: None,
                        enabled,
                        problem: Some(format!("{error:#}")),
                    });
                }
            }
        } else if meta.is_file() && is_candidate_script(&path, &meta) {
            push_script_record(path, false, store, seen_ids, out);
        }
    }
}

fn scan_scripts_dir(
    dir: &Path,
    store: &PluginStore,
    seen_ids: &mut HashSet<String>,
    out: &mut Vec<PluginRecord>,
) {
    let Ok(read) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = read
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| !name.starts_with('.') && !name.ends_with(".desktop"))
        })
        .collect();
    paths.sort();

    for path in paths.into_iter().take(MAX_DISCOVERED) {
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.is_file() && meta.permissions().mode() & 0o111 != 0 {
            push_script_record(path, true, store, seen_ids, out);
        }
    }
}

fn is_candidate_script(path: &Path, meta: &fs::Metadata) -> bool {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if name.ends_with(".desktop") || name.ends_with(".toml") || name.ends_with(".json") {
        return false;
    }
    meta.permissions().mode() & 0o111 != 0
}

fn push_script_record(
    path: PathBuf,
    legacy: bool,
    store: &PluginStore,
    seen_ids: &mut HashSet<String>,
    out: &mut Vec<PluginRecord>,
) {
    let fallback_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "script".into());
    match load_script(&path) {
        Ok(manifest) => {
            let id = manifest.id.clone();
            let name = manifest.name.clone();
            let duplicate = !seen_ids.insert(id.clone());
            let enabled = store.is_enabled(&id, true);
            out.push(PluginRecord {
                id,
                name,
                source: PluginSource::Script {
                    path: path.clone(),
                    legacy,
                },
                executable: Some(path),
                manifest: Some(manifest),
                enabled,
                problem: duplicate
                    .then(|| "Another script or plugin already uses this ID.".to_owned()),
            });
        }
        Err(error) => {
            let id = format!("script.{}", sanitize_id_from_name(&fallback_name));
            out.push(PluginRecord {
                id,
                name: fallback_name,
                source: PluginSource::Script { path, legacy },
                executable: None,
                manifest: None,
                enabled: false,
                problem: Some(format!("{error:#}")),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_and_removes_folder_plugins_scripts_and_invalid_manifests() {
        let dir = tempfile::tempdir().unwrap();
        let plugins = dir.path().join("plugins");
        let scripts = dir.path().join("scripts");
        fs::create_dir_all(&plugins).unwrap();
        fs::create_dir_all(&scripts).unwrap();

        let good = plugins.join("example.hello");
        fs::create_dir_all(&good).unwrap();
        fs::write(
            good.join("plugin.toml"),
            "name = \"Hello\"\nrun = \"run.sh\"\n[[actions]]\nid = \"hi\"\nlabel = \"Say Hi\"\n",
        )
        .unwrap();
        let run = good.join("run.sh");
        fs::write(&run, "#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(&run, fs::Permissions::from_mode(0o755)).unwrap();

        let broken = plugins.join("example.broken");
        fs::create_dir_all(&broken).unwrap();
        fs::write(
            broken.join("plugin.toml"),
            "schema = 99\nname = \"Bad\"\nrun = \"x\"\n",
        )
        .unwrap();

        let legacy = scripts.join("copy-hash.sh");
        fs::write(&legacy, "#!/bin/sh\n# tally.name = Copy Hash\necho ok\n").unwrap();
        fs::set_permissions(&legacy, fs::Permissions::from_mode(0o755)).unwrap();

        let mut store = PluginStore::default();
        let found = discover_in(&plugins, &scripts, &store);
        assert_eq!(found.len(), 3);
        let hello = found.iter().find(|r| r.id == "example.hello").unwrap();
        assert!(hello.usable());
        let bad = found.iter().find(|r| r.id == "example.broken").unwrap();
        assert!(bad.problem.is_some());
        assert!(!bad.usable());
        let script = found.iter().find(|r| r.id == "script.copy-hash").unwrap();
        assert!(script.usable());
        assert!(script.source.is_legacy_script());

        remove_plugin_in("example.hello", &plugins, &scripts, &mut store).unwrap();
        assert!(!good.exists());
        remove_plugin_in("script.copy-hash", &plugins, &scripts, &mut store).unwrap();
        assert!(!legacy.exists());
    }
}
