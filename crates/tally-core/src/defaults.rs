use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use gio::glib::{self, KeyFile, KeyFileFlags};

use crate::{bus, safe_fs, xdg};

const DESKTOP_ID: &str = "dev.tally.Tally.desktop";
const PROGRAM: &str = "tally";
const ENTRY_GROUP: &str = "Desktop Entry";

const FOLDERS: &str = "inode/directory";
const APPS_FILE: &str = "mimeapps.list";
const APPS_GROUP: &str = "Default Applications";
const APPS_SETTLE: Duration = Duration::from_secs(2);
const APPS_POLL: Duration = Duration::from_millis(20);

const SERVICE_FILE: &str = "dbus-1/services/org.freedesktop.FileManager1.service";
const SERVICE_ASIDE: &str = "before-tally";
const SERVICE_GROUP: &str = "D-BUS Service";
pub const SHOW_FILES_FLAG: &str = "--show-files";
const SERVICE_NAME: &str = "org.freedesktop.FileManager1";

const PICKER: &str = "org.freedesktop.impl.portal.FileChooser";
const PICKER_BACKEND: &str = "tally";
const PICKER_NONE: &str = "none";
const PORTAL_DIR: &str = "xdg-desktop-portal";
const PORTAL_FILE: &str = "portals.conf";
const PORTAL_GROUP: &str = "preferred";
const PORTAL_DEFAULT: &str = "default";
const PORTAL_UNIT: &str = "xdg-desktop-portal.service";
const PORTAL_NAME: &str = "org.freedesktop.portal.Desktop";
const PORTAL_SYSTEM_CONFIG: &str = "/etc";
const PORTAL_SYSTEM_DATA: &str = "/usr/share";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Folders,
    Picker,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Standing {
    pub can_open_folders: bool,
    pub opens_folders: bool,
    pub can_pick_files: bool,
    pub picks_files: bool,
}

pub struct Defaults {
    config: PathBuf,
    data: PathBuf,
    shared_config: Vec<PathBuf>,
    shared_data: Vec<PathBuf>,
    portal_config: PathBuf,
    portal_data: PathBuf,
    desktops: Vec<String>,
}

impl Defaults {
    pub fn here() -> Defaults {
        Defaults {
            config: xdg::xdg_config_home(),
            data: xdg::data_home(),
            shared_config: glib::system_config_dirs(),
            shared_data: xdg::data_dirs(),
            portal_config: PORTAL_SYSTEM_CONFIG.into(),
            portal_data: PORTAL_SYSTEM_DATA.into(),
            desktops: std::env::var("XDG_CURRENT_DESKTOP")
                .unwrap_or_default()
                .split(':')
                .filter(|name| !name.is_empty() && !name.contains('/'))
                .map(str::to_lowercase)
                .collect(),
        }
    }

    pub fn standing(&self) -> Standing {
        Standing {
            can_open_folders: self.program().is_some(),
            opens_folders: opens_folders(),
            can_pick_files: self.data_dirs().chain([&self.portal_data]).any(|dir| {
                dir.join(PORTAL_DIR)
                    .join(format!("portals/{PICKER_BACKEND}.portal"))
                    .is_file()
            }),
            picks_files: self.picks_files(),
        }
    }

    pub fn answers_for_files(&self) -> bool {
        opens_folders()
            || self
                .data_dirs()
                .any(|dir| self.is_our_service(&dir.join(SERVICE_FILE)))
    }

    pub fn drop_stale_service(&self) -> Result<()> {
        if !opens_folders() && self.is_our_service(&self.data.join(SERVICE_FILE)) {
            self.release_service()?;
            reload_bus()?;
        }
        Ok(())
    }

    pub fn set(&self, role: Role, on: bool) -> Result<()> {
        match role {
            Role::Folders => {
                if !on {
                    self.release_service()?;
                }
                self.route_folders(on)?;
                if !folders_settle(on) {
                    if on {
                        self.route_folders(false)?;
                        bail!("Another setting still opens folders in a different app");
                    }
                    bail!("No other file manager is set up");
                }
                if on {
                    self.claim_service()?;
                }
                reload_bus().context("Show in folder changes after you sign in again")
            }
            Role::Picker => {
                self.route_picker(on)?;
                restart_portal().context("Other apps follow after you sign in again")
            }
        }
    }

    fn data_dirs(&self) -> impl Iterator<Item = &PathBuf> {
        std::iter::once(&self.data).chain(&self.shared_data)
    }

    fn data_file(&self, name: &str) -> Option<PathBuf> {
        self.data_dirs()
            .map(|dir| dir.join(name))
            .find(|path| path.is_file())
    }

    fn program(&self) -> Option<PathBuf> {
        let entry = self.data_file(&format!("applications/{DESKTOP_ID}"))?;
        let keys = read_keys(&entry).ok()?;
        let program = match keys.string(ENTRY_GROUP, "TryExec") {
            Ok(program) => program.to_string(),
            Err(_) => xdg::command_words(&keys.string(ENTRY_GROUP, "Exec").ok()?)?
                .into_iter()
                .next()?,
        };
        xdg::which(&program)
    }

    fn is_our_service(&self, path: &Path) -> bool {
        let command = read_keys(path)
            .ok()
            .and_then(|keys| keys.value(SERVICE_GROUP, "Exec").ok())
            .and_then(|command| xdg::command_words(&command));
        let Some(program) = command.and_then(|words| words.into_iter().next()) else {
            return false;
        };
        let program = Path::new(&program);
        program.file_name() == Some(PROGRAM.as_ref()) || self.program().as_deref() == Some(program)
    }

    fn claim_service(&self) -> Result<()> {
        let program = self.program().context("Tally is not installed")?;
        let path = self.data.join(SERVICE_FILE);
        if path.is_file() && !self.is_our_service(&path) {
            std::fs::rename(&path, path.with_extension(SERVICE_ASIDE))?;
        }
        let keys = KeyFile::new();
        let command = glib::shell_quote(program);
        let command = command.to_str().context("Tally's path is not text")?;
        keys.set_value(SERVICE_GROUP, "Name", SERVICE_NAME);
        keys.set_value(
            SERVICE_GROUP,
            "Exec",
            &format!("{command} {SHOW_FILES_FLAG}"),
        );
        safe_fs::save(&path, keys.to_data().as_bytes())
    }

    fn release_service(&self) -> Result<()> {
        let path = self.data.join(SERVICE_FILE);
        if self.is_our_service(&path) {
            std::fs::remove_file(&path)?;
        }
        let aside = path.with_extension(SERVICE_ASIDE);
        if aside.is_file() && !path.exists() {
            std::fs::rename(aside, path)?;
        }
        Ok(())
    }

    fn route_folders(&self, on: bool) -> Result<()> {
        let mut paths: Vec<PathBuf> = self
            .desktops
            .iter()
            .map(|desktop| self.config.join(format!("{desktop}-{APPS_FILE}")))
            .filter(|path| {
                read_keys(path).is_ok_and(|keys| !list(&keys, APPS_GROUP, FOLDERS).is_empty())
            })
            .collect();
        let shared = self.config.join(APPS_FILE);
        if paths.is_empty() || !on {
            paths.push(shared);
        }
        for path in paths {
            if !on && !path.exists() {
                continue;
            }
            let keys = read_keys(&path)?;
            let mut apps = list(&keys, APPS_GROUP, FOLDERS);
            let before = apps.clone();
            apps.retain(|app| app != DESKTOP_ID);
            if on {
                apps.insert(0, DESKTOP_ID.into());
            }
            if apps != before {
                set_list(&keys, APPS_GROUP, FOLDERS, &apps);
                safe_fs::save(&path, keys.to_data().as_bytes())?;
            }
        }
        Ok(())
    }

    fn portal_names(&self) -> Vec<String> {
        self.desktops
            .iter()
            .map(|desktop| format!("{desktop}-{PORTAL_FILE}"))
            .chain([PORTAL_FILE.into()])
            .collect()
    }

    fn portal_files(&self, dirs: &[&PathBuf]) -> Vec<PathBuf> {
        let names = self.portal_names();
        dirs.iter()
            .filter_map(|dir| {
                names
                    .iter()
                    .map(|name| dir.join(PORTAL_DIR).join(name))
                    .find(|path| path.is_file())
            })
            .collect()
    }

    fn shared_portal_files(&self) -> Vec<PathBuf> {
        let dirs: Vec<&PathBuf> = self
            .shared_config
            .iter()
            .chain([&self.portal_config, &self.data])
            .chain(&self.shared_data)
            .chain([&self.portal_data])
            .collect();
        self.portal_files(&dirs)
    }

    fn picks_files(&self) -> bool {
        let mut files = self.portal_files(&[&self.config]);
        files.extend(self.shared_portal_files());
        files
            .iter()
            .filter_map(|path| read_keys(path).ok())
            .map(|keys| pickers(&keys))
            .find(|found| !found.is_empty())
            .is_some_and(|found| found[0] == PICKER_BACKEND)
    }

    fn route_picker(&self, on: bool) -> Result<()> {
        let own = self.portal_files(&[&self.config]).into_iter().next();
        let shared = self.shared_portal_files();
        if !on {
            return match own {
                Some(path) => release_picker(&path, shared.first().map(PathBuf::as_path)),
                None => Ok(()),
            };
        }
        let path = own.clone().unwrap_or_else(|| {
            self.config
                .join(PORTAL_DIR)
                .join(self.portal_names().swap_remove(0))
        });
        let keys = match own.as_ref().or(shared.first()) {
            Some(base) => read_keys(base)?,
            None => KeyFile::new(),
        };
        let mut found = pickers(&keys);
        if found.is_empty() {
            found = shared
                .iter()
                .filter_map(|path| read_keys(path).ok())
                .map(|keys| pickers(&keys))
                .find(|found| !found.is_empty())
                .unwrap_or_default();
        }
        found.retain(|name| name != PICKER_BACKEND && name != PICKER_NONE);
        found.insert(0, PICKER_BACKEND.into());
        set_list(&keys, PORTAL_GROUP, PICKER, &found);
        safe_fs::save(&path, keys.to_data().as_bytes())
    }
}

fn release_picker(path: &Path, shared: Option<&Path>) -> Result<()> {
    let keys = read_keys(path)?;
    let mut found = list(&keys, PORTAL_GROUP, PICKER);
    let before = found.len();
    found.retain(|name| name != PICKER_BACKEND);
    if found.len() == before {
        return Ok(());
    }
    if found == list(&keys, PORTAL_GROUP, PORTAL_DEFAULT) {
        found.clear();
    }
    set_list(&keys, PORTAL_GROUP, PICKER, &found);
    let left = keys.to_data();
    let copied = shared
        .and_then(|shared| read_keys(shared).ok())
        .is_some_and(|shared| shared.to_data() == left);
    let empty = keys.keys(PORTAL_GROUP).map_or(true, |keys| keys.is_empty());
    if (copied || empty) && safe_fs::is_plain_file(path) {
        return Ok(std::fs::remove_file(path)?);
    }
    safe_fs::save(path, left.as_bytes())
}

fn pickers(keys: &KeyFile) -> Vec<String> {
    let chosen = list(keys, PORTAL_GROUP, PICKER);
    if chosen.is_empty() {
        list(keys, PORTAL_GROUP, PORTAL_DEFAULT)
    } else {
        chosen
    }
}

fn opens_folders() -> bool {
    xdg::default_app(FOLDERS).as_deref() == Some(DESKTOP_ID)
}

fn folders_settle(on: bool) -> bool {
    let until = Instant::now() + APPS_SETTLE;
    while opens_folders() != on {
        if Instant::now() > until {
            return false;
        }
        std::thread::sleep(APPS_POLL);
    }
    true
}

fn read_keys(path: &Path) -> Result<KeyFile> {
    let keys = KeyFile::new();
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(keys),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    if !text.trim().is_empty() {
        keys.load_from_data(
            &text,
            KeyFileFlags::KEEP_COMMENTS | KeyFileFlags::KEEP_TRANSLATIONS,
        )
        .with_context(|| format!("reading {}", path.display()))?;
    }
    Ok(keys)
}

fn list(keys: &KeyFile, group: &str, key: &str) -> Vec<String> {
    keys.value(group, key)
        .map(|value| {
            value
                .split(';')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn set_list(keys: &KeyFile, group: &str, key: &str, items: &[String]) {
    if items.is_empty() {
        let _ = keys.remove_key(group, key);
    } else {
        keys.set_value(group, key, &items.join(";"));
    }
}

fn reload_bus() -> Result<()> {
    bus::reload(&bus::session()?)
}

fn restart_portal() -> Result<()> {
    if bus::session().is_ok_and(|bus| !bus::is_owned(&bus, PORTAL_NAME).unwrap_or(true)) {
        return Ok(());
    }
    let done = Command::new("systemctl")
        .args(["--user", "try-restart", PORTAL_UNIT])
        .output()?;
    ensure!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr).trim()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const APPS: &str = "[Default Applications]\nimage/png=viewer.desktop\ninode/directory=other.desktop\n\n[Added Associations]\ninode/directory=editor.desktop;\n";
    const SYSTEM: &str = "[preferred]\ndefault=hyprland;gtk\n";
    const CHOSEN: &str = "# mine\n[preferred]\ndefault=hyprland;gtk\norg.freedesktop.impl.portal.FileChooser=other;gtk;\n";
    const OTHER_SERVICE: &str =
        "[D-BUS Service]\nName=org.freedesktop.FileManager1\nExec=/usr/bin/other --service\n";

    fn write(path: PathBuf, text: &str) -> PathBuf {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    fn fixture(root: &Path) -> Defaults {
        let defaults = Defaults {
            config: root.join("config"),
            data: root.join("data"),
            shared_config: vec![root.join("etc")],
            shared_data: vec![root.join("usr")],
            portal_config: root.join("sysconf"),
            portal_data: root.join("datadir"),
            desktops: vec!["hyprland".into()],
        };
        let program = write(root.join("my apps/tally"), "");
        safe_fs::make_writable(&program).unwrap();
        std::fs::set_permissions(
            &program,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        write(
            root.join("usr/applications").join(DESKTOP_ID),
            &format!(
                "[Desktop Entry]\nTryExec={}\n",
                program.display().to_string().replace(' ', "\\s")
            ),
        );
        defaults
    }

    fn picker_order(defaults: &Defaults) -> Vec<String> {
        let path = defaults.portal_files(&[&defaults.config]).remove(0);
        list(&read_keys(&path).unwrap(), PORTAL_GROUP, PICKER)
    }

    #[test]
    fn opening_folders_goes_to_tally_first_and_back_to_the_earlier_app() {
        let root = tempfile::tempdir().unwrap();
        let defaults = fixture(root.path());
        let shared = write(defaults.config.join(APPS_FILE), APPS);
        defaults.route_folders(true).unwrap();
        let keys = read_keys(&shared).unwrap();
        assert_eq!(
            list(&keys, APPS_GROUP, FOLDERS),
            [DESKTOP_ID, "other.desktop"]
        );
        defaults.route_folders(false).unwrap();
        assert_eq!(std::fs::read_to_string(&shared).unwrap(), APPS);

        let own = write(
            defaults.config.join("hyprland-mimeapps.list"),
            "[Default Applications]\ninode/directory=desktop.desktop\n",
        );
        defaults.route_folders(true).unwrap();
        assert_eq!(std::fs::read_to_string(&shared).unwrap(), APPS);
        assert_eq!(
            list(&read_keys(&own).unwrap(), APPS_GROUP, FOLDERS),
            [DESKTOP_ID, "desktop.desktop"]
        );
    }

    #[test]
    fn the_file_picker_keeps_the_earlier_ones_behind_it_and_gives_them_back() {
        let root = tempfile::tempdir().unwrap();
        let defaults = fixture(root.path());
        write(
            root.path()
                .join("usr/xdg-desktop-portal/hyprland-portals.conf"),
            SYSTEM,
        );
        assert!(!defaults.picks_files());
        let bare = Defaults {
            shared_data: Vec::new(),
            ..fixture(root.path())
        };
        bare.route_picker(true).unwrap();
        assert_eq!(picker_order(&bare), ["tally"]);
        bare.route_picker(false).unwrap();
        assert!(bare.portal_files(&[&bare.config]).is_empty());
        defaults.route_picker(true).unwrap();
        assert!(defaults.picks_files());
        assert_eq!(picker_order(&defaults), ["tally", "hyprland", "gtk"]);
        defaults.route_picker(false).unwrap();
        assert!(defaults.portal_files(&[&defaults.config]).is_empty());

        let own = write(
            defaults
                .config
                .join("xdg-desktop-portal/hyprland-portals.conf"),
            CHOSEN,
        );
        defaults.route_picker(true).unwrap();
        defaults.route_picker(true).unwrap();
        assert_eq!(picker_order(&defaults), ["tally", "other", "gtk"]);
        defaults.route_picker(false).unwrap();
        assert!(!defaults.picks_files());
        assert_eq!(picker_order(&defaults), ["other", "gtk"]);
        assert!(std::fs::read_to_string(own).unwrap().starts_with("# mine"));
    }

    #[test]
    fn a_renamed_program_without_a_try_exec_line_is_still_ours() {
        let root = tempfile::tempdir().unwrap();
        let defaults = fixture(root.path());
        let renamed = root.path().join("tally-files");
        std::fs::rename(root.path().join("my apps/tally"), &renamed).unwrap();
        write(
            root.path().join("usr/applications").join(DESKTOP_ID),
            &format!("[Desktop Entry]\nExec=\"{}\" %U\n", renamed.display()),
        );
        assert_eq!(defaults.program(), Some(renamed));
        defaults.claim_service().unwrap();
        let path = defaults.data.join(SERVICE_FILE);
        assert!(defaults.is_our_service(&path));
        defaults.release_service().unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn a_file_picker_set_for_the_whole_computer_is_kept_as_the_fallback() {
        let root = tempfile::tempdir().unwrap();
        let defaults = fixture(root.path());
        write(
            root.path().join("datadir/xdg-desktop-portal/portals.conf"),
            SYSTEM,
        );
        write(
            root.path().join("sysconf/xdg-desktop-portal/portals.conf"),
            "[preferred]\ndefault=kde\n",
        );
        defaults.route_picker(true).unwrap();
        assert_eq!(picker_order(&defaults), ["tally", "kde"]);
    }

    #[test]
    fn showing_files_returns_to_the_handler_it_replaced() {
        let root = tempfile::tempdir().unwrap();
        let defaults = fixture(root.path());
        let path = write(defaults.data.join(SERVICE_FILE), OTHER_SERVICE);
        assert!(!defaults.is_our_service(&path));
        defaults.claim_service().unwrap();
        assert!(defaults.is_our_service(&path));
        defaults.claim_service().unwrap();
        defaults.release_service().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), OTHER_SERVICE);
        std::fs::remove_file(&path).unwrap();
        defaults.claim_service().unwrap();
        defaults.release_service().unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn a_settings_file_that_cannot_be_read_is_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let defaults = fixture(root.path());
        let broken = "not a settings file\n";
        let path = write(defaults.config.join(APPS_FILE), broken);
        assert!(defaults.route_folders(true).is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), broken);
    }
}
