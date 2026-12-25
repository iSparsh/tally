use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::de::IntoDeserializer;
use serde::{Deserialize, Serialize};

use crate::entry::{GroupKey, SortKey};

pub const SCHEMA_VERSION: u32 = 1;
const BESIDE_LOCATION: &str = "operations";
pub const GRID_ICON_SIZES: [f32; 5] = [48.0, 64.0, 96.0, 168.0, 256.0];
pub const GRID_ICON_DEFAULT: f32 = 96.0;
pub const LIST_ICON_SIZES: [f32; 5] = [16.0, 24.0, 32.0, 48.0, 64.0];
pub const LIST_ICON_COMPACT: f32 = 24.0;
pub const LIST_ICON_COMFORTABLE: f32 = 32.0;
pub const MILLER_ICON_COMPACT: f32 = 16.0;
pub const MILLER_ICON_COMFORTABLE: f32 = 24.0;
pub const INTERFACE_SCALES: [f32; 8] = [0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0];
pub const INTERFACE_SCALE_LIMITS: (f32, f32) = (0.5, 3.0);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub schema_version: u32,
    pub general: General,
    pub appearance: Appearance,
    pub views: Views,
    pub columns: Columns,
    pub thumbnails: Thumbnails,
    pub chooser: Chooser,
    pub integrations: Integrations,
    pub keybinds: BTreeMap<String, Vec<String>>,
    pub advanced: Advanced,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            general: General::default(),
            appearance: Appearance::default(),
            views: Views::default(),
            columns: Columns::default(),
            thumbnails: Thumbnails::default(),
            chooser: Chooser::default(),
            integrations: Integrations::default(),
            keybinds: BTreeMap::new(),
            advanced: Advanced::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Integration {
    Tailscale,
    LocalSend,
    Servers,
    GoogleDrive,
    OneDrive,
    OtherDrives,
}

impl Integration {
    pub const ALL: [Self; 6] = [
        Self::Tailscale,
        Self::LocalSend,
        Self::Servers,
        Self::GoogleDrive,
        Self::OneDrive,
        Self::OtherDrives,
    ];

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
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TailnetProtocol {
    #[default]
    Auto,
    Sftp,
    Smb,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Integrations {
    pub tailscale: bool,
    pub tailnet_in_sidebar: bool,
    pub tailnet_offline: bool,
    pub tailnet_protocol: TailnetProtocol,
    pub tailnet_user: String,
    pub localsend: bool,
    pub receive_minutes: u32,
    pub receive_without_asking: bool,
    pub receive_pin: bool,
    pub receive_folder: Option<PathBuf>,
    pub servers: bool,
    pub google_drive: bool,
    pub onedrive: bool,
    pub other_drives: bool,
}

impl Default for Integrations {
    fn default() -> Self {
        Self {
            tailscale: true,
            tailnet_in_sidebar: true,
            tailnet_offline: false,
            tailnet_protocol: TailnetProtocol::Auto,
            tailnet_user: String::new(),
            localsend: true,
            receive_minutes: 10,
            receive_without_asking: false,
            receive_pin: false,
            receive_folder: None,
            servers: true,
            google_drive: false,
            onedrive: false,
            other_drives: false,
        }
    }
}

impl Integrations {
    pub fn on(&self, which: Integration) -> bool {
        match which {
            Integration::Tailscale => self.tailscale,
            Integration::LocalSend => self.localsend,
            Integration::Servers => self.servers,
            Integration::GoogleDrive => self.google_drive,
            Integration::OneDrive => self.onedrive,
            Integration::OtherDrives => self.other_drives,
        }
    }

    pub fn set(&mut self, which: Integration, on: bool) {
        *match which {
            Integration::Tailscale => &mut self.tailscale,
            Integration::LocalSend => &mut self.localsend,
            Integration::Servers => &mut self.servers,
            Integration::GoogleDrive => &mut self.google_drive,
            Integration::OneDrive => &mut self.onedrive,
            Integration::OtherDrives => &mut self.other_drives,
        } = on;
    }

    pub fn any_drives(&self) -> bool {
        self.google_drive || self.onedrive || self.other_drives
    }

    pub fn receive_for(&self) -> Option<std::time::Duration> {
        (self.receive_minutes > 0)
            .then(|| std::time::Duration::from_secs(u64::from(self.receive_minutes) * 60))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct General {
    pub activation: ActivationMode,
    pub typing: TypingMode,
    pub vim_keys: bool,
    pub drop_action: DropAction,
    pub browse_archives: bool,
    pub confirm_permanent_deletion: bool,
    pub confirm_drive_removal: bool,
    pub switch_to_new_tab: bool,
    pub single_window: bool,
    pub restore_last_window: bool,
    pub remember_recent: bool,
    pub terminal_command: String,
    pub always_show_full_path: bool,
    pub single_click_location_edit: bool,
    pub show_folder_in_title: bool,
    pub palette_search: PaletteSearch,
}

impl Default for General {
    fn default() -> Self {
        Self {
            activation: ActivationMode::DoubleClick,
            typing: TypingMode::Search,
            vim_keys: false,
            drop_action: DropAction::Auto,
            browse_archives: true,
            confirm_permanent_deletion: true,
            confirm_drive_removal: true,
            switch_to_new_tab: true,
            single_window: false,
            restore_last_window: false,
            remember_recent: true,
            terminal_command: String::new(),
            always_show_full_path: false,
            single_click_location_edit: false,
            show_folder_in_title: true,
            palette_search: PaletteSearch::Home,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaletteSearch {
    Folder,
    Home,
    Computer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivationMode {
    SingleClick,
    DoubleClick,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TypingMode {
    Search,
    Filter,
    TypeAhead,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DropAction {
    Auto,
    Menu,
    Copy,
    Move,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Appearance {
    pub color_scheme: ColorScheme,
    pub background_opacity: f32,
    pub corner_radius_scale: f32,
    pub reduce_animations: bool,
    #[serde(alias = "zoom")]
    pub interface_scale: f32,
    pub follow_system_text_size: bool,
    pub always_show_tab_bar: bool,
    pub center_tabs: bool,
    pub always_show_status_bar: bool,
    pub compact_menus: bool,
    pub context_menu_icons: bool,
    pub show_close_buttons: bool,
    pub show_window_close: bool,
    pub show_sidebar: bool,
    pub sidebar_width: f32,
    pub window_width: f32,
    pub window_height: f32,
    pub sidebar_tree: bool,
    pub collapsed_sections: BTreeSet<String>,
    pub show_drives: bool,
    pub show_network: bool,
    pub show_recent: bool,
    pub show_preview: bool,
    pub preview_width: f32,
    #[serde(deserialize_with = "movable_items")]
    pub toolbar_order: Vec<ToolbarItem>,
    pub show_sidebar_button: bool,
    pub show_parent_button: bool,
    pub show_new_folder_button: bool,
    pub show_sort_button: bool,
    pub show_view_switch: bool,
    pub icon_theme: IconTheme,
    pub accent: Option<String>,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            color_scheme: ColorScheme::Auto,
            background_opacity: 1.0,
            corner_radius_scale: 1.0,
            reduce_animations: false,
            interface_scale: 1.0,
            follow_system_text_size: true,
            always_show_tab_bar: true,
            center_tabs: false,
            always_show_status_bar: true,
            compact_menus: true,
            context_menu_icons: true,
            show_close_buttons: true,
            show_window_close: true,
            show_sidebar: true,
            sidebar_width: 200.0,
            window_width: 1180.0,
            window_height: 760.0,
            sidebar_tree: false,
            collapsed_sections: BTreeSet::new(),
            show_drives: true,
            show_network: true,
            show_recent: true,
            show_preview: true,
            preview_width: 272.0,
            toolbar_order: ToolbarItem::default_order(),
            show_sidebar_button: true,
            show_parent_button: true,
            show_new_folder_button: true,
            show_sort_button: true,
            show_view_switch: true,
            icon_theme: IconTheme::System,
            accent: None,
        }
    }
}

impl Appearance {
    pub fn effective_scale(&self, system_text_scale: f32) -> f32 {
        let (min, max) = INTERFACE_SCALE_LIMITS;
        let own = if self.interface_scale.is_finite() && self.interface_scale > 0.0 {
            self.interface_scale
        } else {
            1.0
        };
        let system = if self.follow_system_text_size
            && system_text_scale.is_finite()
            && system_text_scale > 0.0
        {
            system_text_scale
        } else {
            1.0
        };
        (own * system).clamp(min, max)
    }

    pub fn step_interface_scale(&self, direction: i32) -> f32 {
        let current = self.interface_scale;
        let next = match direction.signum() {
            1 => INTERFACE_SCALES
                .iter()
                .copied()
                .find(|s| *s > current + 0.001),
            -1 => INTERFACE_SCALES
                .iter()
                .rev()
                .copied()
                .find(|s| *s < current - 0.001),
            _ => Some(1.0),
        };
        next.unwrap_or(current)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColorScheme {
    Auto,
    Dark,
    Light,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IconTheme {
    Tally,
    System,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolbarItem {
    Sidebar,
    Back,
    Forward,
    Parent,
    Location,
    Search,
    NewFolder,
    EmptyTrash,
    Sort,
    View,
    Menu,
    Preview,
}

fn movable_items<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Vec<ToolbarItem>, D::Error> {
    Vec::<String>::deserialize(from)?
        .into_iter()
        .filter(|name| name != BESIDE_LOCATION)
        .map(|name| ToolbarItem::deserialize(name.into_deserializer()))
        .collect()
}

impl ToolbarItem {
    pub fn default_order() -> Vec<ToolbarItem> {
        vec![
            ToolbarItem::Sidebar,
            ToolbarItem::Back,
            ToolbarItem::Forward,
            ToolbarItem::Parent,
            ToolbarItem::Location,
            ToolbarItem::Search,
            ToolbarItem::NewFolder,
            ToolbarItem::Sort,
            ToolbarItem::View,
            ToolbarItem::Menu,
            ToolbarItem::Preview,
        ]
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Views {
    pub view_mode: ViewMode,
    pub remember_folder_views: bool,
    pub grid_icon_size: f32,
    pub list_icon_size: f32,
    pub miller_icon_size: f32,
    pub density: Density,
    pub filename_truncation: FilenameTruncation,
    pub date_format: DateFormat,
    pub time_format: TimeFormat,
    pub show_size_caption: bool,
    pub show_type_caption: bool,
    pub show_modified_caption: bool,
    pub show_emblems: bool,
    pub show_hidden: bool,
    pub show_backups: bool,
    pub sort_by: SortKey,
    pub group_by: GroupKey,
    pub sort_descending: bool,
    pub directories_first: bool,
    pub hidden_last: bool,
    pub miller_column_width: f32,
    pub miller_show_parents: bool,
    pub calculate_folder_sizes: bool,
    pub folder_size_limit: u64,
}

impl Default for Views {
    fn default() -> Self {
        Self {
            view_mode: ViewMode::List,
            remember_folder_views: true,
            grid_icon_size: GRID_ICON_DEFAULT,
            list_icon_size: 0.0,
            miller_icon_size: 0.0,
            density: Density::Compact,
            filename_truncation: FilenameTruncation::Middle,
            date_format: DateFormat::Friendly,
            time_format: TimeFormat::H24,
            show_size_caption: false,
            show_type_caption: false,
            show_modified_caption: false,
            show_emblems: true,
            show_hidden: false,
            show_backups: true,
            sort_by: SortKey::Name,
            group_by: GroupKey::None,
            sort_descending: false,
            directories_first: true,
            hidden_last: false,
            miller_column_width: 240.0,
            miller_show_parents: true,
            calculate_folder_sizes: true,
            folder_size_limit: 1_000_000,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewMode {
    Grid,
    List,
    Miller,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Density {
    Compact,
    Comfortable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilenameTruncation {
    Middle,
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DateFormat {
    Iso,
    Friendly,
    Relative,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeFormat {
    #[serde(rename = "24h")]
    H24,
    #[serde(rename = "12h")]
    H12,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Columns {
    pub order: Vec<SortKey>,
    pub show_type: bool,
    pub show_size: bool,
    pub show_modified: bool,
    pub show_accessed: bool,
    pub show_created: bool,
    pub show_owner: bool,
    pub show_group: bool,
    pub show_permissions: bool,
    pub show_location: bool,
    pub show_items: bool,
    pub name_width: f32,
    pub type_width: f32,
    pub size_width: f32,
    pub modified_width: f32,
    pub accessed_width: f32,
    pub created_width: f32,
    pub owner_width: f32,
    pub group_width: f32,
    pub permissions_width: f32,
    pub location_width: f32,
    pub items_width: f32,
}

impl Default for Columns {
    fn default() -> Self {
        Self {
            order: vec![
                SortKey::Name,
                SortKey::Type,
                SortKey::Size,
                SortKey::Modified,
                SortKey::Accessed,
                SortKey::Created,
                SortKey::Owner,
                SortKey::Group,
                SortKey::Permissions,
                SortKey::Location,
                SortKey::Items,
            ],
            show_type: true,
            show_size: true,
            show_modified: true,
            show_accessed: false,
            show_created: false,
            show_owner: false,
            show_group: false,
            show_permissions: false,
            show_location: false,
            show_items: false,
            name_width: 0.0,
            type_width: 140.0,
            size_width: 112.0,
            modified_width: 132.0,
            accessed_width: 156.0,
            created_width: 156.0,
            owner_width: 128.0,
            group_width: 128.0,
            permissions_width: 112.0,
            location_width: 260.0,
            items_width: 96.0,
        }
    }
}

impl Columns {
    pub fn visible(&self, key: SortKey) -> bool {
        match key {
            SortKey::Name => true,
            SortKey::Type => self.show_type,
            SortKey::Size => self.show_size,
            SortKey::Modified => self.show_modified,
            SortKey::Accessed => self.show_accessed,
            SortKey::Created => self.show_created,
            SortKey::Owner => self.show_owner,
            SortKey::Group => self.show_group,
            SortKey::Permissions => self.show_permissions,
            SortKey::Location => self.show_location,
            SortKey::Items => self.show_items,
        }
    }

    pub fn width(&self, key: SortKey) -> f32 {
        match key {
            SortKey::Name => self.name_width,
            SortKey::Type => self.type_width,
            SortKey::Size => self.size_width,
            SortKey::Modified => self.modified_width,
            SortKey::Accessed => self.accessed_width,
            SortKey::Created => self.created_width,
            SortKey::Owner => self.owner_width,
            SortKey::Group => self.group_width,
            SortKey::Permissions => self.permissions_width,
            SortKey::Location => self.location_width,
            SortKey::Items => self.items_width,
        }
    }

    pub fn set_visible(&mut self, key: SortKey, on: bool) {
        match key {
            SortKey::Name => {}
            SortKey::Type => self.show_type = on,
            SortKey::Size => self.show_size = on,
            SortKey::Modified => self.show_modified = on,
            SortKey::Accessed => self.show_accessed = on,
            SortKey::Created => self.show_created = on,
            SortKey::Owner => self.show_owner = on,
            SortKey::Group => self.show_group = on,
            SortKey::Permissions => self.show_permissions = on,
            SortKey::Location => self.show_location = on,
            SortKey::Items => self.show_items = on,
        }
    }

    pub fn set_width(&mut self, key: SortKey, width: f32) {
        match key {
            SortKey::Name => self.name_width = width,
            SortKey::Type => self.type_width = width,
            SortKey::Size => self.size_width = width,
            SortKey::Modified => self.modified_width = width,
            SortKey::Accessed => self.accessed_width = width,
            SortKey::Created => self.created_width = width,
            SortKey::Owner => self.owner_width = width,
            SortKey::Group => self.group_width = width,
            SortKey::Permissions => self.permissions_width = width,
            SortKey::Location => self.location_width = width,
            SortKey::Items => self.items_width = width,
        }
    }

    pub fn visible_columns(&self) -> Vec<SortKey> {
        self.order
            .iter()
            .copied()
            .filter(|k| self.visible(*k))
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Thumbnails {
    pub policy: ThumbnailPolicy,
    pub max_file_mib: u64,
    pub show_video: bool,
    pub show_pdf: bool,
}

impl Default for Thumbnails {
    fn default() -> Self {
        Self {
            policy: ThumbnailPolicy::Local,
            max_file_mib: 64,
            show_video: true,
            show_pdf: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThumbnailPolicy {
    Never,
    Local,
    All,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Chooser {
    pub start_folder: ChooserStart,
    pub view_mode: ViewMode,
    pub show_preview: bool,
    pub sort_by: SortKey,
    pub sort_descending: bool,
    pub directories_first: bool,
    pub hidden_last: bool,
    pub show_hidden: bool,
    pub grid_icon_size: f32,
    pub list_icon_size: f32,
}

impl Default for Chooser {
    fn default() -> Self {
        Self {
            start_folder: ChooserStart::Home,
            view_mode: ViewMode::List,
            show_preview: false,
            sort_by: SortKey::Name,
            sort_descending: false,
            directories_first: true,
            hidden_last: false,
            show_hidden: false,
            grid_icon_size: GRID_ICON_DEFAULT,
            list_icon_size: 0.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChooserStart {
    Home,
    Last,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Advanced {
    pub log_level: String,
    pub ipc: bool,
    pub listing_workers: usize,
    pub follow_symlinks: bool,
    pub recent_locations: usize,
}

impl Default for Advanced {
    fn default() -> Self {
        Self {
            log_level: "info".into(),
            ipc: true,
            listing_workers: 0,
            follow_symlinks: true,
            recent_locations: 10,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Loaded {
    pub config: Config,
    pub warnings: Vec<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Diagnostic {
    pub severity: DiagnosticSeverity,
    pub path: String,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiagnosticSeverity {
    Warning,
    Error,
}

impl Config {
    pub fn path() -> PathBuf {
        config_dir().join("config.toml")
    }

    pub fn load() -> Loaded {
        Self::load_from(&Self::path())
    }

    pub fn load_from(path: &Path) -> Loaded {
        let mut loaded = Loaded::default();
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return loaded,
            Err(e) => {
                loaded.error = Some(format!("{}: {e}", path.display()));
                return loaded;
            }
        };
        match Self::parse(&text) {
            Ok((config, warnings)) => {
                loaded.config = config;
                loaded.warnings = warnings;
            }
            Err(e) => loaded.error = Some(format!("{e:#}")),
        }
        loaded
    }

    pub fn parse(text: &str) -> Result<(Config, Vec<String>)> {
        let mut unknown = Vec::new();
        let config: Config = serde_ignored::deserialize(toml::Deserializer::new(text), |path| {
            unknown.push(path.to_string())
        })
        .map_err(|error| {
            let line = error
                .span()
                .and_then(|span| text.get(..span.start))
                .map_or(1, |before| before.matches('\n').count() + 1);
            anyhow::anyhow!("line {line}: {}", error.message())
        })?;
        let mut warnings: Vec<String> = unknown
            .into_iter()
            .map(|p| format!("unknown setting `{p}`"))
            .collect();
        if config.schema_version != SCHEMA_VERSION {
            warnings.push(format!(
                "schema_version {} is not supported (expected {SCHEMA_VERSION}); defaults are used where it matters",
                config.schema_version
            ));
        }
        if !(0.0..=1.0).contains(&config.appearance.background_opacity) {
            warnings.push("appearance.background_opacity must be between 0 and 1".into());
        }
        let (min, max) = INTERFACE_SCALE_LIMITS;
        if !(min..=max).contains(&config.appearance.interface_scale) {
            warnings.push(format!(
                "appearance.interface_scale must be between {min} and {max}"
            ));
        }
        Ok((config, warnings))
    }

    pub fn validate(path: &Path) -> Vec<Diagnostic> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) => {
                return vec![Diagnostic {
                    severity: DiagnosticSeverity::Error,
                    path: path.display().to_string(),
                    message: e.to_string(),
                }];
            }
        };
        match Self::parse(&text) {
            Ok((_, warnings)) => warnings
                .into_iter()
                .map(|message| Diagnostic {
                    severity: DiagnosticSeverity::Warning,
                    path: path.display().to_string(),
                    message,
                })
                .collect(),
            Err(e) => vec![Diagnostic {
                severity: DiagnosticSeverity::Error,
                path: path.display().to_string(),
                message: e.to_string(),
            }],
        }
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&Self::path())
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self).context("serializing configuration")?;
        crate::safe_fs::save(path, text.as_bytes())
            .with_context(|| format!("saving {}", path.display()))
    }

    pub fn sort(&self) -> crate::entry::Sort {
        crate::entry::Sort {
            key: self.views.sort_by,
            descending: self.views.sort_descending,
            directories_first: self.views.directories_first,
            hidden_last: self.views.hidden_last,
        }
    }

    pub fn list_icon_size(&self) -> f32 {
        if self.views.list_icon_size > 0.0 {
            self.views.list_icon_size
        } else if self.views.density == Density::Compact {
            LIST_ICON_COMPACT
        } else {
            LIST_ICON_COMFORTABLE
        }
    }

    pub fn miller_icon_size(&self) -> f32 {
        if self.views.miller_icon_size > 0.0 {
            self.views.miller_icon_size
        } else if self.views.density == Density::Compact {
            MILLER_ICON_COMPACT
        } else {
            MILLER_ICON_COMFORTABLE
        }
    }
}

pub fn set_aside(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".old");
    name.into()
}

pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("TALLY_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("~/.config"))
        .join("tally")
}

pub fn state_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("TALLY_STATE_DIR") {
        return PathBuf::from(dir);
    }
    dirs::state_dir()
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".local/state"))
        .join("tally")
}

pub fn cache_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("TALLY_CACHE_DIR") {
        return PathBuf::from(dir);
    }
    dirs::cache_dir()
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".cache"))
        .join("tally")
}

pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("TALLY_DATA_DIR") {
        return PathBuf::from(dir);
    }
    dirs::data_dir()
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".local/share"))
        .join("tally")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_partial_config_and_reports_unknown_keys() {
        let text = r#"
[general]
activation = "single_click"
mystery = 1

[views]
sort_by = "size"
group_by = "type"
"#;
        let (config, warnings) = Config::parse(text).unwrap();
        assert_eq!(config.general.activation, ActivationMode::SingleClick);
        assert_eq!(config.views.sort_by, SortKey::Size);
        assert!(
            warnings.iter().any(|w| w.contains("general.mystery")),
            "{warnings:?}"
        );
    }

    #[test]
    fn older_settings_with_a_movable_operations_button_still_load() {
        let text = r#"
[appearance]
operations_button = "busy"
toolbar_order = ["back", "location", "operations", "menu"]
"#;
        let (config, _) = Config::parse(text).unwrap();
        assert_eq!(
            config.appearance.toolbar_order,
            [ToolbarItem::Back, ToolbarItem::Location, ToolbarItem::Menu]
        );
        assert!(Config::parse("[appearance]\ntoolbar_order = [\"nope\"]").is_err());
    }

    #[test]
    fn saves_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut config = Config::default();
        config.views.grid_icon_size = 128.0;
        config.save_to(&path).unwrap();
        let loaded = Config::load_from(&path);
        assert!(loaded.error.is_none());
        assert_eq!(loaded.config.views.grid_icon_size, 128.0);
    }
}
