use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::bundled::Bundled;

pub const MANIFEST_FILE: &str = "plugin.toml";
pub const SCHEMA_VERSION: u32 = 1;
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;
pub const MAX_ICON_FILE_BYTES: usize = 64 * 1024;
pub const MAX_SCRIPT_HEADER_BYTES: usize = 8 * 1024;
pub const MAX_SCRIPT_HEADER_LINES: usize = 32;
pub const MAX_ID_BYTES: usize = 64;
pub const MAX_NAME_CHARS: usize = 120;
pub const MAX_DESCRIPTION_CHARS: usize = 256;
pub const MAX_VERSION_CHARS: usize = 64;
pub const MAX_LABEL_CHARS: usize = 80;
pub const MAX_SUBMIT_CHARS: usize = 24;
pub const MAX_PLACEHOLDER_CHARS: usize = 256;
pub const MAX_STRING_VALUE_CHARS: usize = 4096;
pub const MAX_INPUT_CHARS: usize = 4096;
pub const MAX_ACTIONS: usize = 64;
pub const MAX_MIMES: usize = 64;
pub const MAX_MIME_BYTES: usize = 256;
pub const MAX_SETTINGS: usize = 64;
pub const MAX_CHOICES: usize = 16;
pub const MIN_TIMEOUT_SECS: u64 = 1;
pub const RESERVED_ID_PREFIX: &str = "tally.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PluginSource {
    Bundled(Bundled),
    Folder(PathBuf),
    Script { path: PathBuf, legacy: bool },
}

impl PluginSource {
    pub fn root(&self) -> &Path {
        match self {
            Self::Bundled(which) => Path::new(which.id()),
            Self::Folder(dir) => dir,
            Self::Script { path, .. } => path.parent().unwrap_or_else(|| Path::new("/")),
        }
    }

    pub fn path(&self) -> &Path {
        match self {
            Self::Bundled(which) => Path::new(which.id()),
            Self::Folder(dir) => dir,
            Self::Script { path, .. } => path,
        }
    }

    pub fn bundled(&self) -> Option<Bundled> {
        match self {
            Self::Bundled(which) => Some(*which),
            _ => None,
        }
    }

    pub fn is_script(&self) -> bool {
        matches!(self, Self::Script { .. })
    }

    pub fn is_legacy_script(&self) -> bool {
        matches!(self, Self::Script { legacy: true, .. })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MenuSurface {
    File,
    Background,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputMode {
    #[default]
    Silent,
    Toast,
    Copy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PreviewOutput {
    Text,
    Png,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UnderRule {
    Path(String),
    Setting { setting: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputDef {
    pub key: String,
    pub title: String,
    pub label: String,
    pub submit: String,
    pub placeholder: String,
    pub max_chars: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionDef {
    pub id: String,
    pub label: String,
    pub description: String,
    pub icon: Option<String>,
    pub menus: Vec<MenuSurface>,
    pub min_items: usize,
    pub max_items: usize,
    pub folders: bool,
    pub mime: Vec<String>,
    pub under: Vec<UnderRule>,
    pub input: Option<InputDef>,
    pub output: OutputMode,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendDef {
    pub label: String,
    pub icon: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewDef {
    pub mime: Vec<String>,
    pub extensions: Vec<String>,
    pub output: PreviewOutput,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChoiceOption {
    pub value: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SettingKind {
    Bool {
        default: bool,
    },
    Int {
        min: i64,
        max: i64,
        step: i64,
        default: i64,
        unit: String,
    },
    String {
        default: String,
        placeholder: String,
    },
    Choice {
        options: Vec<ChoiceOption>,
        default: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingDef {
    pub key: String,
    pub label: String,
    pub hint: String,
    pub kind: SettingKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SettingValue {
    Bool(bool),
    Int(i64),
    String(String),
}

impl SettingValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Self::Bool(v) => serde_json::Value::Bool(*v),
            Self::Int(v) => serde_json::Value::Number((*v).into()),
            Self::String(v) => serde_json::Value::String(v.clone()),
        }
    }
}

impl SettingDef {
    pub fn default_value(&self) -> SettingValue {
        match &self.kind {
            SettingKind::Bool { default } => SettingValue::Bool(*default),
            SettingKind::Int { default, .. } => SettingValue::Int(*default),
            SettingKind::String { default, .. } => SettingValue::String(default.clone()),
            SettingKind::Choice { default, .. } => SettingValue::String(default.clone()),
        }
    }

    pub fn clamp(&self, value: Option<&SettingValue>) -> SettingValue {
        match (&self.kind, value) {
            (SettingKind::Bool { .. }, Some(SettingValue::Bool(v))) => SettingValue::Bool(*v),
            (SettingKind::Int { min, max, step, .. }, Some(SettingValue::Int(v))) => {
                SettingValue::Int(clamp_int(*v, *min, *max, *step))
            }
            (SettingKind::String { .. }, Some(SettingValue::String(v)))
                if !v.contains('\0') && v.chars().count() <= MAX_STRING_VALUE_CHARS =>
            {
                SettingValue::String(v.clone())
            }
            (SettingKind::Choice { options, .. }, Some(SettingValue::String(v)))
                if options.iter().any(|opt| opt.value == *v) =>
            {
                SettingValue::String(v.clone())
            }
            _ => self.default_value(),
        }
    }
}

pub fn clamp_int(value: i64, min: i64, max: i64, step: i64) -> i64 {
    if value <= min {
        return min;
    }
    if value >= max {
        return max;
    }
    let step = step.max(1);
    let offset = value.saturating_sub(min);
    let remainder = offset % step;
    let rounded = if remainder.saturating_mul(2) >= step {
        value.saturating_add(step - remainder)
    } else {
        value.saturating_sub(remainder)
    };
    rounded.clamp(min, max)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub author: String,
    pub description: String,
    pub license: String,
    pub run: PathBuf,
    pub icon: Option<String>,
    pub icon_file: Option<PathBuf>,
    pub timeout_secs: Option<u64>,
    pub access: Vec<String>,
    pub settings: Vec<SettingDef>,
    pub actions: Vec<ActionDef>,
    pub send: Option<SendDef>,
    pub preview: Option<PreviewDef>,
}

impl Manifest {
    pub fn clamped_settings(
        &self,
        stored: Option<&BTreeMap<String, SettingValue>>,
    ) -> BTreeMap<String, SettingValue> {
        let mut out = BTreeMap::new();
        for def in &self.settings {
            let value = stored.and_then(|map| map.get(&def.key));
            out.insert(def.key.clone(), def.clamp(value));
        }
        out
    }

    pub fn settings_json(
        &self,
        stored: Option<&BTreeMap<String, SettingValue>>,
    ) -> serde_json::Map<String, serde_json::Value> {
        self.clamped_settings(stored)
            .into_iter()
            .map(|(k, v)| (k, v.to_json()))
            .collect()
    }

    pub fn action_by_id(&self, action_id: &str) -> Option<&ActionDef> {
        self.actions.iter().find(|action| action.id == action_id)
    }

    pub fn preview_matches(&self, path: &Path, mime: Option<&str>) -> bool {
        let Some(preview) = &self.preview else {
            return false;
        };
        if let Some(ext) = path.extension().and_then(|e| e.to_str())
            && preview
                .extensions
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(ext))
        {
            return true;
        }
        if let Some(mime) = mime
            && preview
                .mime
                .iter()
                .any(|pattern| crate::xdg::matches_mime(mime, pattern))
        {
            return true;
        }
        false
    }
}

#[derive(Clone, Debug)]
pub struct SelectionContext<'a> {
    pub surface: MenuSurface,
    pub folder: Option<&'a Path>,
    pub paths: &'a [PathBuf],
    pub has_folder: bool,
    pub mimes: &'a [Option<String>],
}

impl ActionDef {
    pub fn matches(
        &self,
        ctx: &SelectionContext<'_>,
        settings: &BTreeMap<String, SettingValue>,
    ) -> bool {
        if !self.menus.contains(&ctx.surface) {
            return false;
        }
        let count = match ctx.surface {
            MenuSurface::File => ctx.paths.len(),
            MenuSurface::Background => 0,
        };
        if count < self.min_items || count > self.max_items {
            return false;
        }
        if ctx.surface == MenuSurface::File && !self.folders && ctx.has_folder {
            return false;
        }
        if !self.mime.is_empty() {
            if ctx.surface != MenuSurface::File || ctx.mimes.is_empty() {
                return false;
            }
            let mut last_ok: Option<&str> = None;
            if !ctx.mimes.iter().all(|item_mime| {
                item_mime.as_deref().is_some_and(|mime| {
                    if last_ok == Some(mime) {
                        return true;
                    }
                    let ok = self
                        .mime
                        .iter()
                        .any(|pattern| crate::xdg::matches_mime(mime, pattern));
                    if ok {
                        last_ok = Some(mime);
                    }
                    ok
                })
            }) {
                return false;
            }
        }
        if !self.under.is_empty() {
            let roots = resolve_under_roots(&self.under, settings);
            if roots.is_empty() {
                return false;
            }
            match ctx.surface {
                MenuSurface::File => {
                    if ctx.paths.is_empty() {
                        return false;
                    }
                    let shared_folder_ok = ctx
                        .folder
                        .filter(|folder| {
                            crate::location::is_normalized(folder) && path_under_any(folder, &roots)
                        })
                        .is_some_and(|folder| {
                            ctx.paths.iter().all(|path| {
                                is_direct_normal_child(path, folder)
                                    && !crate::remote::is_gvfs_normalized(path)
                            })
                        });
                    if !shared_folder_ok
                        && !ctx.paths.iter().all(|path| path_under_any(path, &roots))
                    {
                        return false;
                    }
                }
                MenuSurface::Background => {
                    let Some(folder) = ctx.folder else {
                        return false;
                    };
                    if !path_under_any(folder, &roots) {
                        return false;
                    }
                }
            }
        }
        true
    }
}

fn is_direct_normal_child(path: &Path, folder: &Path) -> bool {
    let folder_bytes = folder.as_os_str().as_bytes();
    let path_bytes = path.as_os_str().as_bytes();
    let rest = if folder_bytes == b"/" {
        path_bytes.strip_prefix(b"/")
    } else {
        path_bytes
            .strip_prefix(folder_bytes)
            .and_then(|after| after.strip_prefix(b"/"))
    };
    rest.is_some_and(|name| {
        !name.is_empty() && name != b"." && name != b".." && !name.contains(&b'/')
    })
}

fn resolve_under_roots(
    rules: &[UnderRule],
    settings: &BTreeMap<String, SettingValue>,
) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for rule in rules {
        let raw = match rule {
            UnderRule::Path(text) => Some(text.as_str()),
            UnderRule::Setting { setting } => settings.get(setting).and_then(SettingValue::as_str),
        };
        if let Some(raw) = raw
            && let Some(expanded) = expand_absolute_root(raw)
        {
            roots.push(expanded);
        }
    }
    roots
}

fn expand_absolute_root(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let path = if trimmed == "~" {
        crate::xdg::home_dir()?
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        crate::xdg::home_dir()?.join(rest)
    } else {
        let p = PathBuf::from(trimmed);
        if !p.is_absolute() {
            return None;
        }
        p
    };
    Some(crate::location::normalize(path))
}

fn path_under_any(path: &Path, roots: &[PathBuf]) -> bool {
    if !path.is_absolute() || crate::remote::is_gvfs(path) {
        return false;
    }
    let normalized = if crate::location::is_normalized(path) {
        std::borrow::Cow::Borrowed(path)
    } else {
        std::borrow::Cow::Owned(crate::location::normalize(path.to_path_buf()))
    };
    roots.iter().any(|root| normalized.starts_with(root))
}

pub fn valid_id(id: &str) -> bool {
    if id.is_empty() || id.len() > MAX_ID_BYTES || id.starts_with(RESERVED_ID_PREFIX) {
        return false;
    }
    let bytes = id.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return false;
    }
    if id.starts_with('.') || id.ends_with('.') || id.contains("..") {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(*b, b'.' | b'_' | b'-'))
}

pub fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_ID_BYTES
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub fn has_forbidden_chars(text: &str) -> bool {
    text.chars().any(|c| c.is_control() || is_bidi_control(c))
}

pub fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

pub fn sanitize_line(text: &str, max_chars: usize) -> String {
    text.chars()
        .filter(|&c| !c.is_control() && !is_bidi_control(c))
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_owned()
}

pub fn sanitize_multiline(text: &str, max_lines: usize, max_bytes: usize) -> String {
    let mut out = String::new();
    for (index, line) in text.lines().take(max_lines).enumerate() {
        if index > 0 {
            if out.len() + 1 > max_bytes {
                break;
            }
            out.push('\n');
        }
        for c in line.chars() {
            if c == '\t' || (!c.is_control() && !is_bidi_control(c)) {
                let len = c.len_utf8();
                if out.len() + len > max_bytes {
                    return out;
                }
                out.push(c);
            }
        }
    }
    out
}

pub fn check_relative_path(raw: &str) -> Result<PathBuf> {
    if raw.is_empty() || raw.contains('\0') {
        bail!("path cannot be empty");
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        bail!("path must be relative to the plugin folder");
    }
    for component in path.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("path cannot escape the plugin folder");
            }
        }
    }
    Ok(path.to_path_buf())
}

pub fn resolve_inside_folder(folder: &Path, relative: &Path, executable: bool) -> Result<PathBuf> {
    let canonical_root = std::fs::canonicalize(folder)
        .with_context(|| format!("reading plugin folder {}", folder.display()))?;
    let candidate = folder.join(relative);
    let mut walk = folder.to_path_buf();
    for component in relative.components() {
        if let Component::Normal(part) = component {
            walk.push(part);
            let meta = std::fs::symlink_metadata(&walk)
                .with_context(|| format!("missing file {}", relative.display()))?;
            if meta.file_type().is_symlink() {
                bail!("{} cannot traverse a symbolic link", relative.display());
            }
        }
    }
    let canonical_target = std::fs::canonicalize(&candidate)
        .with_context(|| format!("missing file {}", relative.display()))?;
    if !canonical_target.starts_with(&canonical_root) {
        bail!("{} resolves outside the plugin folder", relative.display());
    }
    let meta = std::fs::metadata(&canonical_target)?;
    if !meta.is_file() {
        bail!("{} must be a regular file", relative.display());
    }
    if executable && meta.permissions().mode() & 0o111 == 0 {
        bail!("{} is not executable (run chmod +x)", relative.display());
    }
    Ok(canonical_target)
}

pub fn read_regular_capped(path: &Path, limit: usize) -> Result<String> {
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_file() {
        bail!("{} must be a regular file", path.display());
    }
    if meta.len() > limit as u64 {
        bail!("{} is larger than {} bytes", path.display(), limit);
    }
    let mut file = File::open(path)?;
    let mut buf = Vec::with_capacity((meta.len() as usize).min(limit));
    file.by_ref()
        .take((limit + 1) as u64)
        .read_to_end(&mut buf)?;
    if buf.len() > limit {
        bail!("{} is larger than {} bytes", path.display(), limit);
    }
    String::from_utf8(buf).with_context(|| format!("{} is not valid UTF-8", path.display()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    #[serde(default = "default_schema")]
    schema: u32,
    id: Option<String>,
    name: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    author: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    license: String,
    run: Option<String>,
    icon: Option<String>,
    icon_file: Option<String>,
    timeout_secs: Option<u64>,
    #[serde(default)]
    access: Vec<String>,
    #[serde(default)]
    settings: Vec<RawSetting>,
    #[serde(default)]
    actions: Vec<RawAction>,
    send: Option<RawSend>,
    preview: Option<RawPreview>,
}

fn default_schema() -> u32 {
    SCHEMA_VERSION
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAction {
    id: String,
    label: String,
    #[serde(default)]
    description: String,
    icon: Option<String>,
    #[serde(default)]
    menus: Vec<MenuSurface>,
    min_items: Option<usize>,
    max_items: Option<usize>,
    #[serde(default = "default_true")]
    folders: bool,
    #[serde(default)]
    mime: Vec<String>,
    #[serde(default)]
    under: Vec<UnderRule>,
    input: Option<RawInput>,
    #[serde(default)]
    output: OutputMode,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawInput {
    key: String,
    title: String,
    label: String,
    submit: String,
    #[serde(default)]
    placeholder: String,
    max_chars: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSend {
    label: String,
    icon: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPreview {
    #[serde(default)]
    mime: Vec<String>,
    #[serde(default)]
    extensions: Vec<String>,
    output: PreviewOutput,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSetting {
    key: String,
    label: String,
    #[serde(default)]
    hint: String,
    #[serde(rename = "type")]
    kind: String,
    default: Option<toml::Value>,
    min: Option<i64>,
    max: Option<i64>,
    step: Option<i64>,
    #[serde(default)]
    unit: String,
    #[serde(default)]
    placeholder: String,
    #[serde(default)]
    options: Vec<RawChoiceOption>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawChoiceOption {
    value: String,
    label: String,
}

fn clean_text(value: &str, field: &str, max_chars: usize, required: bool) -> Result<String> {
    let trimmed = value.trim_end_matches(['\r', '\n']);
    if has_forbidden_chars(trimmed) {
        bail!("{field} contains unsupported control characters");
    }
    if required && trimmed.trim().is_empty() {
        bail!("{field} cannot be empty");
    }
    if trimmed.chars().count() > max_chars {
        bail!("{field} exceeds {max_chars} characters");
    }
    Ok(trimmed.to_owned())
}

pub fn parse_manifest_toml(text: &str, fallback_id: Option<&str>) -> Result<Manifest> {
    parse(text, fallback_id, false)
}

pub(super) fn parse_bundled(text: &str) -> Result<Manifest> {
    parse(text, None, true)
}

fn parse(text: &str, fallback_id: Option<&str>, bundled: bool) -> Result<Manifest> {
    let raw: RawManifest = toml::from_str(text).map_err(|error| {
        let line = error
            .span()
            .and_then(|span| text.get(..span.start))
            .map_or(1, |before| before.matches('\n').count() + 1);
        anyhow::anyhow!("plugin.toml line {line}: {}", error.message())
    })?;
    if raw.schema != SCHEMA_VERSION {
        bail!(
            "unsupported plugin schema {} (expected {SCHEMA_VERSION})",
            raw.schema
        );
    }
    let id = match raw.id {
        Some(id) => id.trim().to_owned(),
        None => fallback_id
            .map(sanitize_id_from_name)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| anyhow::anyhow!("missing plugin id"))?,
    };
    if !bundled && !valid_id(&id) {
        bail!(
            "invalid plugin id `{id}` (use lowercase letters, digits, '.', '_' or '-', and do not start with `tally.`)"
        );
    }
    let name = clean_text(&raw.name, "name", MAX_NAME_CHARS, true)?;
    let version = clean_text(&raw.version, "version", MAX_VERSION_CHARS, false)?;
    let author = clean_text(&raw.author, "author", MAX_NAME_CHARS, false)?;
    let description = clean_text(
        &raw.description,
        "description",
        MAX_DESCRIPTION_CHARS,
        false,
    )?;
    let license = clean_text(&raw.license, "license", MAX_VERSION_CHARS, false)?;
    let run = match raw.run {
        Some(run) => check_relative_path(run.trim()).context("invalid `run` path")?,
        None if bundled => PathBuf::new(),
        None => bail!("missing `run`"),
    };
    let icon = raw
        .icon
        .map(|s| clean_text(&s, "icon", MAX_ID_BYTES, false))
        .transpose()?
        .filter(|s| !s.is_empty());
    let icon_file = raw
        .icon_file
        .map(|s| check_relative_path(s.trim()).context("invalid `icon_file` path"))
        .transpose()?;

    if raw.settings.len() > MAX_SETTINGS {
        bail!("too many settings (max {MAX_SETTINGS})");
    }
    let mut settings = Vec::with_capacity(raw.settings.len());
    let mut setting_keys = HashSet::new();
    for item in raw.settings {
        let def = validate_setting(item)?;
        if !setting_keys.insert(def.key.clone()) {
            bail!("duplicate setting key `{}`", def.key);
        }
        settings.push(def);
    }

    if raw.actions.len() > MAX_ACTIONS {
        bail!("too many actions (max {MAX_ACTIONS})");
    }
    let mut actions = Vec::with_capacity(raw.actions.len());
    let mut action_ids = HashSet::new();
    for item in raw.actions {
        let def = validate_action(item, &settings)?;
        if !action_ids.insert(def.id.clone()) {
            bail!("duplicate action id `{}`", def.id);
        }
        actions.push(def);
    }

    let send = raw
        .send
        .map(|s| -> Result<SendDef> {
            Ok(SendDef {
                label: clean_text(&s.label, "send.label", MAX_LABEL_CHARS, true)?,
                icon: s
                    .icon
                    .map(|v| clean_text(&v, "send.icon", MAX_ID_BYTES, false))
                    .transpose()?
                    .filter(|v| !v.is_empty()),
            })
        })
        .transpose()?;

    let preview = raw
        .preview
        .map(|p| -> Result<PreviewDef> {
            if p.mime.is_empty() && p.extensions.is_empty() {
                bail!("preview must declare at least one mime pattern or extension");
            }
            if p.mime.len() > MAX_MIMES || p.extensions.len() > MAX_MIMES {
                bail!("preview declares too many mime patterns or extensions");
            }
            let mime = validate_mimes(p.mime)?;
            let mut extensions = Vec::with_capacity(p.extensions.len());
            for ext in p.extensions {
                let cleaned =
                    clean_text(ext.trim_start_matches('.'), "preview.extensions", 32, true)?;
                if cleaned.contains('/') || cleaned.contains('.') {
                    bail!("invalid preview extension `{cleaned}`");
                }
                extensions.push(cleaned);
            }
            Ok(PreviewDef {
                mime,
                extensions,
                output: p.output,
            })
        })
        .transpose()?;

    if !bundled && actions.is_empty() && send.is_none() && preview.is_none() {
        bail!("plugin must declare at least one action, send provider, or previewer");
    }

    let timeout_secs = raw.timeout_secs.map(|secs| secs.max(MIN_TIMEOUT_SECS));

    let mut access = Vec::with_capacity(raw.access.len());
    for scope in raw.access {
        let cleaned = clean_text(&scope, "access", MAX_LABEL_CHARS, false)?;
        if !cleaned.is_empty() {
            access.push(cleaned);
        }
    }

    Ok(Manifest {
        id,
        name,
        version,
        author,
        description,
        license,
        run,
        icon,
        icon_file,
        timeout_secs,
        access,
        settings,
        actions,
        send,
        preview,
    })
}

fn validate_mimes(mimes: Vec<String>) -> Result<Vec<String>> {
    if mimes.len() > MAX_MIMES {
        bail!("too many mime patterns (max {MAX_MIMES})");
    }
    let mut out = Vec::with_capacity(mimes.len());
    for pattern in mimes {
        let trimmed = pattern.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_MIME_BYTES || has_forbidden_chars(trimmed) {
            bail!("invalid mime pattern `{trimmed}`");
        }
        out.push(trimmed.to_owned());
    }
    Ok(out)
}

fn validate_action(raw: RawAction, settings: &[SettingDef]) -> Result<ActionDef> {
    let id = raw.id.trim().to_owned();
    if !valid_key(&id) || id.contains(':') {
        bail!("invalid action id `{id}`");
    }
    let label = clean_text(&raw.label, "actions.label", MAX_LABEL_CHARS, true)?;
    let description = clean_text(
        &raw.description,
        "actions.description",
        MAX_DESCRIPTION_CHARS,
        false,
    )?;
    let icon = raw
        .icon
        .map(|s| clean_text(&s, "actions.icon", MAX_ID_BYTES, false))
        .transpose()?
        .filter(|s| !s.is_empty());
    let menus = if raw.menus.is_empty() {
        vec![MenuSurface::File]
    } else {
        raw.menus
    };
    let min_items = raw
        .min_items
        .unwrap_or(if menus.contains(&MenuSurface::File) {
            1
        } else {
            0
        });
    let max_items = raw.max_items.unwrap_or(usize::MAX);
    if max_items < min_items {
        bail!("action `{id}` has invalid min_items/max_items bounds");
    }
    let mime = validate_mimes(raw.mime)?;
    for rule in &raw.under {
        match rule {
            UnderRule::Path(path) => {
                if expand_absolute_root(path).is_none() {
                    bail!("action `{id}` under path `{path}` must be absolute or start with ~/");
                }
            }
            UnderRule::Setting { setting } => {
                let found = settings.iter().find(|s| s.key == *setting);
                match found.map(|s| &s.kind) {
                    Some(SettingKind::String { .. } | SettingKind::Choice { .. }) => {}
                    _ => {
                        bail!("action `{id}` references unknown or non-string setting `{setting}`")
                    }
                }
            }
        }
    }
    let input = raw
        .input
        .map(|input| -> Result<InputDef> {
            let key = input.key.trim().to_owned();
            if !valid_key(&key) {
                bail!("invalid input key `{key}`");
            }
            let title = clean_text(&input.title, "input.title", MAX_LABEL_CHARS, true)?;
            let label = clean_text(&input.label, "input.label", MAX_LABEL_CHARS, true)?;
            let submit = clean_text(&input.submit, "input.submit", MAX_SUBMIT_CHARS, true)?;
            let placeholder = clean_text(
                &input.placeholder,
                "input.placeholder",
                MAX_PLACEHOLDER_CHARS,
                false,
            )?;
            let max_chars = input.max_chars.unwrap_or(MAX_INPUT_CHARS);
            if !(1..=MAX_INPUT_CHARS).contains(&max_chars) {
                bail!("input.max_chars must be between 1 and {MAX_INPUT_CHARS}");
            }
            Ok(InputDef {
                key,
                title,
                label,
                submit,
                placeholder,
                max_chars,
            })
        })
        .transpose()?;
    Ok(ActionDef {
        id,
        label,
        description,
        icon,
        menus,
        min_items,
        max_items,
        folders: raw.folders,
        mime,
        under: raw.under,
        input,
        output: raw.output,
    })
}

fn validate_setting(raw: RawSetting) -> Result<SettingDef> {
    let key = raw.key.trim().to_owned();
    if !valid_key(&key) {
        bail!("invalid setting key `{key}`");
    }
    let label = clean_text(&raw.label, "settings.label", MAX_LABEL_CHARS, true)?;
    let hint = clean_text(&raw.hint, "settings.hint", MAX_DESCRIPTION_CHARS, false)?;
    let kind = match raw.kind.trim().to_ascii_lowercase().as_str() {
        "bool" | "boolean" => {
            let default = match raw.default {
                Some(toml::Value::Boolean(v)) => v,
                None => false,
                Some(_) => bail!("setting `{key}` default must be a boolean"),
            };
            SettingKind::Bool { default }
        }
        "int" | "integer" => {
            let min = raw
                .min
                .ok_or_else(|| anyhow::anyhow!("setting `{key}` requires `min`"))?;
            let max = raw
                .max
                .ok_or_else(|| anyhow::anyhow!("setting `{key}` requires `max`"))?;
            if min > max {
                bail!("setting `{key}` has min > max");
            }
            let step = raw.step.unwrap_or(1);
            if step < 1 {
                bail!("setting `{key}` step must be at least 1");
            }
            let default = match raw.default {
                Some(toml::Value::Integer(v)) => v,
                None => min,
                Some(_) => bail!("setting `{key}` default must be an integer"),
            };
            if default < min || default > max {
                bail!("setting `{key}` default must be between {min} and {max}");
            }
            let unit = clean_text(&raw.unit, "settings.unit", 16, false)?;
            SettingKind::Int {
                min,
                max,
                step,
                default,
                unit,
            }
        }
        "string" | "text" => {
            let default = match raw.default {
                Some(toml::Value::String(s)) => {
                    clean_text(&s, "settings.default", MAX_STRING_VALUE_CHARS, false)?
                }
                None => String::new(),
                Some(_) => bail!("setting `{key}` default must be a string"),
            };
            let placeholder = clean_text(
                &raw.placeholder,
                "settings.placeholder",
                MAX_PLACEHOLDER_CHARS,
                false,
            )?;
            SettingKind::String {
                default,
                placeholder,
            }
        }
        "choice" | "select" => {
            if raw.options.is_empty() || raw.options.len() > MAX_CHOICES {
                bail!("setting `{key}` must have 1 to {MAX_CHOICES} options");
            }
            let mut options = Vec::with_capacity(raw.options.len());
            for opt in raw.options {
                let value = clean_text(&opt.value, "options.value", MAX_LABEL_CHARS, true)?;
                let opt_label = clean_text(&opt.label, "options.label", MAX_LABEL_CHARS, true)?;
                options.push(ChoiceOption {
                    value,
                    label: opt_label,
                });
            }
            let default = match raw.default {
                Some(toml::Value::String(s)) => s,
                None => options[0].value.clone(),
                Some(_) => bail!("setting `{key}` default must be a string"),
            };
            if !options.iter().any(|opt| opt.value == default) {
                bail!("setting `{key}` default `{default}` does not match any option");
            }
            SettingKind::Choice { options, default }
        }
        other => bail!("unsupported setting type `{other}`"),
    };
    Ok(SettingDef {
        key,
        label,
        hint,
        kind,
    })
}

pub fn load_folder(folder: &Path) -> Result<(Manifest, PathBuf)> {
    let manifest_path = folder.join(MANIFEST_FILE);
    let text = read_regular_capped(&manifest_path, MAX_MANIFEST_BYTES)
        .with_context(|| format!("reading {}", manifest_path.display()))?;
    let fallback = folder.file_name().and_then(|n| n.to_str());
    let manifest = parse_manifest_toml(&text, fallback)?;
    let executable = resolve_inside_folder(folder, &manifest.run, true)?;
    if let Some(icon_file) = &manifest.icon_file {
        let resolved = resolve_inside_folder(folder, icon_file, false)?;
        let meta = std::fs::metadata(&resolved)?;
        if meta.len() > MAX_ICON_FILE_BYTES as u64 {
            bail!(
                "icon_file {} exceeds {MAX_ICON_FILE_BYTES} bytes",
                icon_file.display()
            );
        }
    }
    Ok((manifest, executable))
}

pub fn load_script(path: &Path) -> Result<Manifest> {
    let meta =
        std::fs::metadata(path).with_context(|| format!("reading script {}", path.display()))?;
    if !meta.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    if meta.permissions().mode() & 0o111 == 0 {
        bail!("{} is not executable (run chmod +x)", path.display());
    }
    let bytes = crate::safe_fs::read_prefix(path, MAX_SCRIPT_HEADER_BYTES)?;
    let header_text = String::from_utf8_lossy(&bytes);
    let raw_filename = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "script".into());
    let stem = path
        .file_stem()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| raw_filename.clone());
    let id = format!("script.{}", sanitize_id_from_name(&stem));
    let mut name = humanize_script_name(&stem);
    let mut description = String::new();
    let mut icon = Some("file-code".to_owned());
    let mut menus = vec![MenuSurface::File, MenuSurface::Background];
    let mut min_items = 0usize;
    let mut max_items = usize::MAX;
    let mut folders = true;
    let mut mime = Vec::new();
    let mut under = Vec::new();
    let mut output = OutputMode::Silent;
    let mut input_label: Option<String> = None;
    let mut timeout_secs: Option<u64> = None;

    for line in header_text.lines().take(MAX_SCRIPT_HEADER_LINES) {
        let Some((key, value)) = parse_script_header(line) else {
            continue;
        };
        match key {
            "name" | "title" => {
                let cleaned = sanitize_line(value, MAX_NAME_CHARS);
                if !cleaned.is_empty() {
                    name = cleaned;
                }
            }
            "description" | "desc" => {
                description = sanitize_line(value, MAX_DESCRIPTION_CHARS);
            }
            "icon" => {
                let cleaned = sanitize_line(value, MAX_ID_BYTES);
                if !cleaned.is_empty() {
                    icon = Some(cleaned);
                }
            }
            "menus" => {
                let mut parsed = Vec::new();
                for token in value.split(',') {
                    match token.trim().to_ascii_lowercase().as_str() {
                        "file" => parsed.push(MenuSurface::File),
                        "background" | "folder" => parsed.push(MenuSurface::Background),
                        _ => {}
                    }
                }
                if !parsed.is_empty() {
                    menus = parsed;
                    if !menus.contains(&MenuSurface::Background) && min_items == 0 {
                        min_items = 1;
                    }
                }
            }
            "min" | "min_items" => {
                if let Ok(n) = value.trim().parse::<usize>() {
                    min_items = n;
                }
            }
            "max" | "max_items" => {
                if let Ok(n) = value.trim().parse::<usize>() {
                    max_items = n;
                }
            }
            "folders" => {
                if let Ok(b) = value.trim().parse::<bool>() {
                    folders = b;
                }
            }
            "mime" => {
                mime = value
                    .split(',')
                    .map(|s| sanitize_line(s, MAX_MIME_BYTES))
                    .filter(|s| !s.is_empty())
                    .take(MAX_MIMES)
                    .collect();
            }
            "under" => {
                under = value
                    .split(',')
                    .filter_map(|s| {
                        expand_absolute_root(s).map(|p| UnderRule::Path(p.display().to_string()))
                    })
                    .collect();
            }
            "output" => {
                output = match value.trim().to_ascii_lowercase().as_str() {
                    "toast" | "notify" => OutputMode::Toast,
                    "copy" | "clipboard" => OutputMode::Copy,
                    _ => OutputMode::Silent,
                };
            }
            "input" => {
                let cleaned = sanitize_line(value, MAX_LABEL_CHARS);
                if !cleaned.is_empty() {
                    input_label = Some(cleaned);
                }
            }
            "timeout" => {
                if let Ok(secs) = value.trim().parse::<u64>() {
                    timeout_secs = Some(secs.max(MIN_TIMEOUT_SECS));
                }
            }
            _ => {}
        }
    }
    if max_items < min_items {
        max_items = min_items;
    }
    let input = input_label.map(|label| InputDef {
        key: "input".to_owned(),
        title: name.clone(),
        label,
        submit: "Run".to_owned(),
        placeholder: String::new(),
        max_chars: MAX_INPUT_CHARS,
    });
    let action = ActionDef {
        id: "run".to_owned(),
        label: name.clone(),
        description: description.clone(),
        icon: icon.clone(),
        menus,
        min_items,
        max_items,
        folders,
        mime,
        under,
        input,
        output,
    };
    Ok(Manifest {
        id,
        name,
        version: String::new(),
        author: String::new(),
        description,
        license: String::new(),
        run: path.to_path_buf(),
        icon,
        icon_file: None,
        timeout_secs,
        access: vec!["selection".to_owned(), "folder".to_owned()],
        settings: Vec::new(),
        actions: vec![action],
        send: None,
        preview: None,
    })
}

pub fn validate_path(path: &Path) -> Result<Manifest> {
    let meta = std::fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
    if meta.is_dir() {
        let (manifest, _) = load_folder(path)?;
        Ok(manifest)
    } else if meta.is_file() {
        load_script(path)
    } else {
        bail!("{} is neither a folder nor a regular file", path.display());
    }
}

fn parse_script_header(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim();
    let rest = trimmed
        .strip_prefix('#')
        .or_else(|| trimmed.strip_prefix("//"))
        .or_else(|| trimmed.strip_prefix("--"))?
        .trim();
    let after = rest
        .strip_prefix("tally.")
        .or_else(|| rest.strip_prefix("@tally."))?;
    let (key, value) = after.split_once('=').or_else(|| after.split_once(':'))?;
    Some((key.trim(), value.trim()))
}

pub fn sanitize_id_from_name(name: &str) -> String {
    let mut out = String::new();
    let mut last_sep = false;
    for c in name.chars() {
        let lower = c.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            out.push(lower);
            last_sep = false;
        } else if matches!(lower, '.' | '_' | '-' | ' ') && !out.is_empty() && !last_sep {
            out.push(if lower == ' ' { '-' } else { lower });
            last_sep = true;
        }
        if out.len() >= MAX_ID_BYTES - 8 {
            break;
        }
    }
    let trimmed = out.trim_matches(['.', '-', '_']).to_owned();
    if trimmed.is_empty() {
        "custom".to_owned()
    } else if trimmed.starts_with(RESERVED_ID_PREFIX) {
        format!("user.{trimmed}")
    } else {
        trimmed
    }
}

fn humanize_script_name(stem: &str) -> String {
    let words: Vec<String> = stem
        .split(['-', '_'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => {
                    let mut word = first.to_uppercase().to_string();
                    word.push_str(chars.as_str());
                    word
                }
                None => String::new(),
            }
        })
        .collect();
    let label = if words.is_empty() {
        stem.to_owned()
    } else {
        words.join(" ")
    };
    sanitize_line(&label, MAX_NAME_CHARS)
}

pub fn access_descriptions(access: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut programs = Vec::new();
    for entry in access {
        if let Some(program) = entry.strip_prefix("exec:") {
            let cleaned = sanitize_line(program, 64);
            if !cleaned.is_empty() && !programs.contains(&cleaned) {
                programs.push(cleaned);
            }
            continue;
        }
        let line = match entry.as_str() {
            "selection" => "Reads selected files and folders.".to_owned(),
            "write:selection" => "Modifies selected files and folders.".to_owned(),
            "folder" => "Reads the current folder.".to_owned(),
            "network" => "Uses the network.".to_owned(),
            "notify" => "Shows notifications.".to_owned(),
            other => format!("Declares access to {}.", sanitize_line(other, 64)),
        };
        if !out.contains(&line) {
            out.push(line);
        }
    }
    if !programs.is_empty() {
        out.push(format!("Runs {}.", programs.join(", ")));
    }
    out
}

pub fn read_icon_svg(folder: &Path, icon_file: &Path) -> Result<String> {
    let resolved = resolve_inside_folder(folder, icon_file, false)?;
    read_regular_capped(&resolved, MAX_ICON_FILE_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimal_toml_manifest_and_defaults_id_from_folder() {
        let toml = r#"
name = "Checksums"
run = "run.py"

[[actions]]
id = "sha256"
label = "Verify Checksum"
folders = false
input = { key = "checksum", title = "Verify", label = "SHA-256", submit = "Verify" }
"#;
        let manifest = parse_manifest_toml(toml, Some("example.checksums")).unwrap();
        assert_eq!(manifest.id, "example.checksums");
        assert_eq!(manifest.actions.len(), 1);
        assert_eq!(manifest.actions[0].min_items, 1);
        assert!(!manifest.actions[0].folders);
        assert_eq!(manifest.actions[0].input.as_ref().unwrap().key, "checksum");
    }

    #[test]
    fn rejects_reserved_id_and_path_escape() {
        let reserved = "id = \"tally.core\"\nname = \"Bad\"\nrun = \"run.sh\"\n[[actions]]\nid = \"a\"\nlabel = \"A\"\n";
        assert!(parse_manifest_toml(reserved, None).is_err());

        let escape =
            "name = \"Bad\"\nrun = \"../escape.sh\"\n[[actions]]\nid = \"a\"\nlabel = \"A\"\n";
        assert!(parse_manifest_toml(escape, Some("bad")).is_err());
    }

    #[test]
    fn clamps_integer_step_and_endpoints_and_settings() {
        assert_eq!(clamp_int(13, 2, 60, 5), 12);
        assert_eq!(clamp_int(15, 2, 60, 5), 17);
        assert_eq!(clamp_int(60, 2, 60, 5), 60);
        assert_eq!(clamp_int(1, 2, 60, 5), 2);
        assert_eq!(clamp_int(100, 2, 60, 5), 60);

        let def = SettingDef {
            key: "timeout".into(),
            label: "Timeout".into(),
            hint: String::new(),
            kind: SettingKind::Int {
                min: 2,
                max: 60,
                step: 5,
                default: 12,
                unit: "s".into(),
            },
        };
        assert_eq!(
            def.clamp(Some(&SettingValue::Int(13))),
            SettingValue::Int(12)
        );
        assert_eq!(
            def.clamp(Some(&SettingValue::String("bad".into()))),
            SettingValue::Int(12)
        );
    }

    #[test]
    fn parses_script_headers_without_executing() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("convert-webp.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\n# tally.name = Convert to WebP\n# tally.description = Shrink images\n# tally.mime = image/png, image/jpeg\n# tally.folders = false\n# tally.output = toast\n# tally.input = Quality\nexit 99\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let manifest = load_script(&script).unwrap();
        assert_eq!(manifest.id, "script.convert-webp");
        assert_eq!(manifest.name, "Convert to WebP");
        assert_eq!(manifest.actions[0].mime, ["image/png", "image/jpeg"]);
        assert!(!manifest.actions[0].folders);
        assert_eq!(manifest.actions[0].output, OutputMode::Toast);
        assert_eq!(manifest.actions[0].input.as_ref().unwrap().label, "Quality");
        assert_eq!(manifest.timeout_secs, None);

        let timed = dir.path().join("long-convert.sh");
        std::fs::write(&timed, "#!/bin/sh\n# tally.timeout = 600\n").unwrap();
        std::fs::set_permissions(&timed, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(load_script(&timed).unwrap().timeout_secs, Some(600));
    }

    #[test]
    fn action_when_matching_enforces_folders_mime_and_under() {
        let dir = tempfile::tempdir().unwrap();
        let synced = dir.path().join("Dropbox");
        let other = dir.path().join("Dropbox-old");
        let action = ActionDef {
            id: "sync".into(),
            label: "Copy Link".into(),
            description: String::new(),
            icon: None,
            menus: vec![MenuSurface::File],
            min_items: 1,
            max_items: 4,
            folders: false,
            mime: vec!["image/*".into()],
            under: vec![UnderRule::Setting {
                setting: "root".into(),
            }],
            input: None,
            output: OutputMode::Silent,
        };
        let mut settings = BTreeMap::new();
        settings.insert(
            "root".into(),
            SettingValue::String(synced.display().to_string()),
        );
        let ok_file = synced.join("a.png");
        let outside_file = other.join("a.png");
        let ctx_ok = SelectionContext {
            surface: MenuSurface::File,
            folder: Some(&synced),
            paths: &[ok_file],
            has_folder: false,
            mimes: &[Some("image/png".into())],
        };
        assert!(action.matches(&ctx_ok, &settings));

        let ctx_outside = SelectionContext {
            surface: MenuSurface::File,
            folder: Some(&other),
            paths: &[outside_file],
            has_folder: false,
            mimes: &[Some("image/png".into())],
        };
        assert!(!action.matches(&ctx_outside, &settings));

        let ctx_folder = SelectionContext {
            has_folder: true,
            ..ctx_ok
        };
        assert!(!action.matches(&ctx_folder, &settings));

        let mixed_paths = [synced.join("a.png"), other.join("b.png")];
        let ctx_multi_folder = SelectionContext {
            surface: MenuSurface::File,
            folder: Some(&synced),
            paths: &mixed_paths,
            has_folder: false,
            mimes: &[Some("image/png".into()), Some("image/png".into())],
        };
        assert!(!action.matches(&ctx_multi_folder, &settings));

        let escape_paths = [synced.join("..")];
        let ctx_escape = SelectionContext {
            surface: MenuSurface::File,
            folder: Some(&synced),
            paths: &escape_paths,
            has_folder: false,
            mimes: &[Some("image/png".into())],
        };
        assert!(!action.matches(&ctx_escape, &settings));

        let runtime = gio::glib::user_runtime_dir();
        let mut runtime_settings = BTreeMap::new();
        runtime_settings.insert(
            "root".into(),
            SettingValue::String(runtime.display().to_string()),
        );
        let gvfs_child = [runtime.join("gvfs")];
        let ctx_gvfs = SelectionContext {
            surface: MenuSurface::File,
            folder: Some(&runtime),
            paths: &gvfs_child,
            has_folder: false,
            mimes: &[Some("image/png".into())],
        };
        assert!(!action.matches(&ctx_gvfs, &runtime_settings));

        let mixed_mimes_paths = [
            synced.join("a.png"),
            synced.join("b.png"),
            synced.join("c.txt"),
        ];
        let ctx_mixed_mimes = SelectionContext {
            surface: MenuSurface::File,
            folder: Some(&synced),
            paths: &mixed_mimes_paths,
            has_folder: false,
            mimes: &[
                Some("image/png".into()),
                Some("image/png".into()),
                Some("text/plain".into()),
            ],
        };
        assert!(!action.matches(&ctx_mixed_mimes, &settings));
    }
}
