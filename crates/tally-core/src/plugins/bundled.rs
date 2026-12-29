use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use super::manifest::{Manifest, PluginSource, SettingValue, parse_bundled};
use super::store::{PluginRecord, PluginStore};
use crate::nearby::tailscale::valid_login;

pub const SIDEBAR: &str = "sidebar";
pub const OFFLINE: &str = "offline";
pub const PROTOCOL: &str = "protocol";
pub const USER: &str = "user";
pub const MINUTES: &str = "minutes";
pub const ACCEPT: &str = "accept";
pub const PIN: &str = "pin";
pub const FOLDER: &str = "folder";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Bundled {
    Tailscale,
    LocalSend,
    Servers,
    GoogleDrive,
    OneDrive,
    OtherDrives,
}

impl Bundled {
    pub const ALL: [Self; 6] = [
        Self::Tailscale,
        Self::LocalSend,
        Self::Servers,
        Self::GoogleDrive,
        Self::OneDrive,
        Self::OtherDrives,
    ];

    fn text(self) -> &'static str {
        match self {
            Self::Tailscale => include_str!("bundled/tailscale.toml"),
            Self::LocalSend => include_str!("bundled/localsend.toml"),
            Self::Servers => include_str!("bundled/servers.toml"),
            Self::GoogleDrive => include_str!("bundled/google-drive.toml"),
            Self::OneDrive => include_str!("bundled/onedrive.toml"),
            Self::OtherDrives => include_str!("bundled/other-drives.toml"),
        }
    }

    #[allow(clippy::expect_used)]
    pub fn manifest(self) -> &'static Manifest {
        static PARSED: OnceLock<[Manifest; Bundled::ALL.len()]> = OnceLock::new();
        &PARSED.get_or_init(|| {
            Self::ALL
                .map(|which| parse_bundled(which.text()).expect("bundled plugin manifest is valid"))
        })[self as usize]
    }

    pub fn id(self) -> &'static str {
        &self.manifest().id
    }

    pub fn name(self) -> &'static str {
        &self.manifest().name
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|which| which.id() == id)
    }

    pub fn for_backend(backend: &str) -> Self {
        match backend {
            "drive" => Self::GoogleDrive,
            "onedrive" => Self::OneDrive,
            _ => Self::OtherDrives,
        }
    }

    pub fn is_drive(self) -> bool {
        matches!(self, Self::GoogleDrive | Self::OneDrive | Self::OtherDrives)
    }

    pub fn is_enabled(self, store: &PluginStore) -> bool {
        store.is_enabled(self.id(), !self.is_drive())
    }

    pub fn record(self, store: &PluginStore) -> PluginRecord {
        PluginRecord {
            id: self.id().to_owned(),
            name: self.name().to_owned(),
            source: PluginSource::Bundled(self),
            executable: None,
            manifest: Some(self.manifest().clone()),
            enabled: self.is_enabled(store),
            problem: None,
        }
    }

    fn value(self, store: &PluginStore, key: &str) -> Option<SettingValue> {
        let stored = store.settings.get(self.id()).and_then(|map| map.get(key));
        self.manifest()
            .settings
            .iter()
            .find(|def| def.key == key)
            .map(|def| def.clamp(stored))
    }

    fn flag(self, store: &PluginStore, key: &str) -> bool {
        self.value(store, key) == Some(SettingValue::Bool(true))
    }

    fn words(self, store: &PluginStore, key: &str) -> String {
        match self.value(store, key) {
            Some(SettingValue::String(value)) => value.trim().to_owned(),
            _ => String::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TailnetProtocol {
    #[default]
    Auto,
    Sftp,
    Smb,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct BundledSettings {
    pub on: [bool; Bundled::ALL.len()],
    pub tailnet_in_sidebar: bool,
    pub tailnet_offline: bool,
    pub tailnet_protocol: TailnetProtocol,
    pub tailnet_user: String,
    pub receive_for: Option<Duration>,
    pub receive_without_asking: bool,
    pub receive_pin: bool,
    pub receive_folder: Option<PathBuf>,
}

impl BundledSettings {
    pub fn read(store: &PluginStore) -> Self {
        let tailscale = Bundled::Tailscale;
        let localsend = Bundled::LocalSend;
        let user = tailscale.words(store, USER);
        let minutes: u64 = localsend.words(store, MINUTES).parse().unwrap_or_default();
        Self {
            on: Bundled::ALL.map(|which| which.is_enabled(store)),
            tailnet_in_sidebar: tailscale.flag(store, SIDEBAR),
            tailnet_offline: tailscale.flag(store, OFFLINE),
            tailnet_protocol: match tailscale.words(store, PROTOCOL).as_str() {
                "sftp" => TailnetProtocol::Sftp,
                "smb" => TailnetProtocol::Smb,
                _ => TailnetProtocol::Auto,
            },
            tailnet_user: if valid_login(&user) {
                user
            } else {
                String::new()
            },
            receive_for: (minutes > 0).then(|| Duration::from_secs(minutes * 60)),
            receive_without_asking: localsend.flag(store, ACCEPT),
            receive_pin: localsend.flag(store, PIN),
            receive_folder: home_path(&localsend.words(store, FOLDER)),
        }
    }

    pub fn is_on(&self, which: Bundled) -> bool {
        self.on[which as usize]
    }

    pub fn drives(&self) -> impl Iterator<Item = Bundled> {
        Bundled::ALL
            .into_iter()
            .filter(|which| which.is_drive() && self.is_on(*which))
    }
}

pub fn home_path(typed: &str) -> Option<PathBuf> {
    let path = match typed.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            crate::xdg::home_dir()?.join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(typed),
    };
    path.is_absolute().then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_plugins_load_and_keep_unusable_settings_out() {
        let mut store = PluginStore::default();
        let fresh = BundledSettings::read(&store);
        assert_eq!(
            fresh.drives().count(),
            0,
            "online drives wait to be turned on"
        );
        assert!(fresh.is_on(Bundled::Tailscale) && fresh.is_on(Bundled::LocalSend));
        assert_eq!(fresh.receive_for, Some(Duration::from_secs(600)));

        let text = |value: &str| SettingValue::String(value.to_owned());
        store.set_enabled(Bundled::OneDrive.id(), true);
        store.set_setting(Bundled::Tailscale.id(), USER, text("-oProxyCommand=x"));
        store.set_setting(Bundled::LocalSend.id(), MINUTES, text("0"));
        store.set_setting(Bundled::LocalSend.id(), FOLDER, text("../elsewhere"));
        let kept = BundledSettings::read(&store);
        assert_eq!(kept.drives().collect::<Vec<_>>(), [Bundled::OneDrive]);
        assert_eq!(kept.tailnet_user, "");
        assert_eq!(kept.receive_for, None);
        assert_eq!(kept.receive_folder, None);

        store.broken = true;
        assert_eq!(BundledSettings::read(&store).on, [false; 6]);
    }
}
