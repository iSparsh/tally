use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::bundled::Bundled;
use super::manifest::{
    MANIFEST_FILE, Manifest, PluginSource, SettingValue, load_folder, load_script,
    sanitize_id_from_name,
};

const MAX_DISCOVERED: usize = 128;
const STORE_SCHEMA: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginStore {
    pub schema: u32,
    pub enabled: BTreeMap<String, bool>,
    pub settings: BTreeMap<String, BTreeMap<String, SettingValue>>,
    #[serde(skip)]
    pub broken: bool,
}

#[derive(Clone, Debug)]
pub struct LoadedPluginStore {
    pub store: PluginStore,
    pub error: Option<String>,
}

impl Default for PluginStore {
    fn default() -> Self {
        Self {
            schema: STORE_SCHEMA,
            enabled: BTreeMap::new(),
            settings: BTreeMap::new(),
            broken: false,
        }
    }
}

impl PluginStore {
    pub fn load() -> Self {
        Self::load_checked().store
    }

    pub fn load_checked() -> LoadedPluginStore {
        Self::load_checked_from(&super::state_path())
    }

    pub fn load_from(path: &Path) -> Self {
        Self::load_checked_from(path).store
    }

    pub fn load_checked_from(path: &Path) -> LoadedPluginStore {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return LoadedPluginStore {
                    store: Self::default(),
                    error: None,
                };
            }
            Err(error) => {
                return LoadedPluginStore {
                    store: Self {
                        broken: true,
                        ..Self::default()
                    },
                    error: Some(format!("Could not read plugins.toml: {error}")),
                };
            }
        };
        match toml::from_str::<Self>(&text) {
            Ok(store) => LoadedPluginStore { store, error: None },
            Err(error) => {
                let line = error
                    .span()
                    .and_then(|span| text.get(..span.start))
                    .map_or(1, |before| before.matches('\n').count() + 1);
                LoadedPluginStore {
                    store: Self {
                        broken: true,
                        ..Self::default()
                    },
                    error: Some(format!("plugins.toml line {line}: {}", error.message())),
                }
            }
        }
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&super::state_path())
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        if self.broken {
            bail!("refusing to overwrite broken plugins.toml");
        }
        let text = toml::to_string_pretty(self).context("serializing plugins.toml")?;
        crate::safe_fs::save(path, text.as_bytes())
            .with_context(|| format!("saving {}", path.display()))
    }

    pub fn is_enabled(&self, id: &str, default_on: bool) -> bool {
        if self.broken {
            return false;
        }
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
    let mut records: Vec<PluginRecord> = Bundled::ALL.map(|which| which.record(store)).into();
    records.extend(discover_in(
        &super::plugins_dir(),
        &super::scripts_dir(),
        store,
    ));
    records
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

pub fn trash_plugin_path(target: &Path) -> Result<crate::trash::TrashItem> {
    trash_plugin_path_in(target, &super::plugins_dir(), &super::scripts_dir(), None)
}

pub fn trash_plugin_path_in(
    target: &Path,
    plugins_dir: &Path,
    scripts_dir: &Path,
    trash_root: Option<&Path>,
) -> Result<crate::trash::TrashItem> {
    let Some(parent) = target.parent() else {
        bail!("plugin path has no parent folder");
    };
    let Some(name) = target.file_name() else {
        bail!("plugin path has no file name");
    };
    if name == "." || name == ".." {
        bail!("invalid plugin path");
    }
    let allowed = [plugins_dir, scripts_dir].iter().any(|root| {
        if parent == *root {
            return true;
        }
        match (fs::canonicalize(parent), fs::canonicalize(root)) {
            (Ok(p), Ok(r)) => p == r,
            _ => false,
        }
    });
    if !allowed {
        bail!(
            "{} is not inside the plugins or scripts folder",
            target.display()
        );
    }
    let _ = fs::symlink_metadata(target)
        .with_context(|| format!("missing plugin {}", target.display()))?;
    match trash_root {
        Some(root) => crate::trash::trash_one_at(target, root),
        None => crate::trash::trash_one(target),
    }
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
        Ok(mut manifest) => {
            let mut id = manifest.id.clone();
            if seen_ids.contains(&id) {
                let disambiguated = format!("script.{}", sanitize_id_from_name(&fallback_name));
                if !seen_ids.contains(&disambiguated) {
                    id = disambiguated;
                    manifest.id = id.clone();
                }
            }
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

        let trash_root = dir.path().join("trash");
        fs::create_dir_all(trash_root.join("files")).unwrap();
        fs::create_dir_all(trash_root.join("info")).unwrap();

        let photo_sh = scripts.join("photo.sh");
        let photo_py = scripts.join("photo.py");
        fs::write(&photo_sh, "#!/bin/sh\necho sh\n").unwrap();
        fs::write(&photo_py, "#!/bin/sh\necho py\n").unwrap();
        fs::set_permissions(&photo_sh, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&photo_py, fs::Permissions::from_mode(0o755)).unwrap();

        let store = PluginStore::default();
        let found = discover_in(&plugins, &scripts, &store);
        assert_eq!(found.len(), 5);
        let hello = found.iter().find(|r| r.id == "example.hello").unwrap();
        assert!(hello.usable());
        let bad = found.iter().find(|r| r.id == "example.broken").unwrap();
        assert!(bad.problem.is_some());
        assert!(!bad.usable());
        let script = found.iter().find(|r| r.id == "script.copy-hash").unwrap();
        assert!(script.usable());
        assert!(script.source.is_legacy_script());

        let sh_rec = found
            .iter()
            .find(|r| r.source.path() == photo_sh)
            .expect("photo.sh record");
        let py_rec = found
            .iter()
            .find(|r| r.source.path() == photo_py)
            .expect("photo.py record");
        assert_ne!(sh_rec.id, py_rec.id);
        assert!(sh_rec.usable());
        assert!(py_rec.usable());

        let trashed_sh =
            trash_plugin_path_in(sh_rec.source.path(), &plugins, &scripts, Some(&trash_root))
                .unwrap();
        assert!(!photo_sh.exists());
        assert!(photo_py.exists());
        assert!(trashed_sh.trashed_path.exists());

        let trashed_folder =
            trash_plugin_path_in(hello.source.path(), &plugins, &scripts, Some(&trash_root))
                .unwrap();
        assert!(!good.exists());
        assert!(trashed_folder.trashed_path.exists());

        let outside = dir.path().join("keep-me.txt");
        fs::write(&outside, "important").unwrap();
        assert!(trash_plugin_path_in(&outside, &plugins, &scripts, Some(&trash_root)).is_err());
        assert!(outside.exists());
    }

    #[test]
    fn broken_plugins_toml_disables_all_and_refuses_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("plugins.toml");
        let plugins = dir.path().join("plugins");
        let scripts = dir.path().join("scripts");
        fs::create_dir_all(&plugins).unwrap();
        fs::create_dir_all(&scripts).unwrap();

        let script = scripts.join("ok.sh");
        fs::write(&script, "#!/bin/sh\necho ok\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let original = "schema = 1\n[enabled\n";
        fs::write(&state, original).unwrap();

        let loaded = PluginStore::load_checked_from(&state);
        assert!(loaded.store.broken);
        assert!(loaded.error.is_some());
        assert!(!loaded.store.is_enabled("script.ok", true));

        let found = discover_in(&plugins, &scripts, &loaded.store);
        assert_eq!(found.len(), 1);
        assert!(!found[0].enabled);
        assert!(!found[0].usable());

        assert!(loaded.store.save_to(&state).is_err());
        assert_eq!(fs::read_to_string(&state).unwrap(), original);
    }
}
