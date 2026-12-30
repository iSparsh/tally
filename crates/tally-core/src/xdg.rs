use gio::prelude::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, PoisonError, RwLock};

use anyhow::{Context, Result, bail};

use crate::location::{Location, uri_to_path};

const USER_DIRS_FILE: &str = "user-dirs.dirs";
const TEMPLATES_SHOWN: usize = 6;
const NO_HOME: &str = "/nonexistent";
const SETTLED_MIMES: [&str; 3] = ["application/ogg", "image/png", "text/markdown"];
const MIME_SNIFF_BYTES: usize = 4096;
const NEUTRAL_DIR: &str = "/";
const MIME_CACHE_LIMIT: usize = 1024;
const SPECIAL_STACK_BYTES: usize = 64;
const MIME_GLOBS_FILE: &str = "mime/globs2";

type FastHashMap<K, V> = HashMap<K, V, foldhash::fast::RandomState>;
type MimeCache = FastHashMap<Box<str>, Option<Box<str>>>;

fn push_unique(list: &mut Vec<Box<str>>, value: &str) -> bool {
    if list.iter().any(|existing| existing.as_ref() == value) {
        return false;
    }
    list.push(value.into());
    true
}

struct SpecialGlobs {
    enabled: bool,
    exact: Vec<Box<str>>,
    exact_max_len: usize,
    prefixes: Vec<Box<str>>,
    suffixes: Vec<Box<str>>,
    excluded_exts: Vec<Box<str>>,
    compound_exts: Vec<Box<str>>,
}

impl SpecialGlobs {
    fn load() -> Self {
        let mut enabled = false;
        let mut exact = Vec::new();
        let mut exact_max_len = 0;
        let mut prefixes = Vec::new();
        let mut suffixes = Vec::new();
        let mut excluded_exts = Vec::new();
        let mut compound_exts = Vec::new();
        let mut dirs = Vec::with_capacity(5);
        dirs.push(data_home());
        dirs.extend(data_dirs());
        for dir in dirs {
            let Ok(text) = std::fs::read_to_string(dir.join(MIME_GLOBS_FILE)) else {
                continue;
            };
            enabled = true;
            for line in text.lines() {
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let Some(glob) = line.split(':').nth(2) else {
                    continue;
                };
                if glob.is_empty() {
                    continue;
                }
                let lower = glob.to_ascii_lowercase();
                if let Some(after) = lower.strip_prefix("*.") {
                    if let Some((first, second)) = after.split_once('.')
                        && !first.is_empty()
                        && !second.is_empty()
                        && !second.contains('.')
                        && !after.contains(['*', '?', '['])
                    {
                        push_unique(&mut compound_exts, after);
                    }
                    continue;
                }
                if let Some(prefix) = lower.strip_suffix('*')
                    && !prefix.is_empty()
                    && !prefix.contains(['*', '?', '['])
                {
                    push_unique(&mut prefixes, prefix);
                    continue;
                }
                if let Some(suffix) = lower.strip_prefix('*')
                    && !suffix.is_empty()
                    && !suffix.contains(['*', '?', '['])
                {
                    push_unique(&mut suffixes, suffix);
                    continue;
                }
                if !lower.contains(['*', '?', '[']) {
                    if lower.contains('.') && push_unique(&mut exact, &lower) {
                        exact_max_len = exact_max_len.max(lower.len());
                    }
                    continue;
                }
                if let Some((_, ext)) = lower.rsplit_once('.')
                    && !ext.is_empty()
                    && !ext.contains(['*', '?', '['])
                {
                    push_unique(&mut excluded_exts, ext);
                }
            }
        }
        Self {
            enabled,
            exact,
            exact_max_len,
            prefixes,
            suffixes,
            excluded_exts,
            compound_exts,
        }
    }

    fn is_compound_ext(&self, ext: &str) -> bool {
        let bytes = ext.as_bytes();
        self.compound_exts
            .iter()
            .any(|known| bytes.eq_ignore_ascii_case(known.as_bytes()))
    }

    fn is_special(&self, name: &str, ext: &str) -> bool {
        let name_bytes = name.as_bytes();
        let ext_bytes = ext.as_bytes();
        if self
            .excluded_exts
            .iter()
            .any(|blocked| ext_bytes.eq_ignore_ascii_case(blocked.as_bytes()))
        {
            return true;
        }
        if self.prefixes.iter().any(|prefix| {
            let pb = prefix.as_bytes();
            name_bytes.len() >= pb.len() && name_bytes[..pb.len()].eq_ignore_ascii_case(pb)
        }) {
            return true;
        }
        if self.suffixes.iter().any(|suffix| {
            let sb = suffix.as_bytes();
            name_bytes.len() >= sb.len()
                && name_bytes[name_bytes.len() - sb.len()..].eq_ignore_ascii_case(sb)
        }) {
            return true;
        }
        if name_bytes.len() <= self.exact_max_len {
            if name_bytes.len() <= SPECIAL_STACK_BYTES {
                let mut lower = [0u8; SPECIAL_STACK_BYTES];
                for (dst, &src) in lower[..name_bytes.len()].iter_mut().zip(name_bytes) {
                    *dst = src.to_ascii_lowercase();
                }
                let lowered = &lower[..name_bytes.len()];
                return self.exact.iter().any(|item| item.as_bytes() == lowered);
            }
            return self
                .exact
                .iter()
                .any(|item| name_bytes.eq_ignore_ascii_case(item.as_bytes()));
        }
        false
    }
}

static SPECIAL_GLOBS: LazyLock<SpecialGlobs> = LazyLock::new(SpecialGlobs::load);
static FILENAME_MIMES: LazyLock<RwLock<MimeCache>> = LazyLock::new(RwLock::default);
static FILENAME_MIMES_FULL: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Debug, Default)]
pub struct UserDirs {
    pub home: PathBuf,
    pub desktop: Option<PathBuf>,
    pub documents: Option<PathBuf>,
    pub downloads: Option<PathBuf>,
    pub music: Option<PathBuf>,
    pub pictures: Option<PathBuf>,
    pub videos: Option<PathBuf>,
    pub public: Option<PathBuf>,
    pub templates: Option<PathBuf>,
    pub projects: Option<PathBuf>,
}

impl UserDirs {
    pub fn load() -> UserDirs {
        let home = home_dir().unwrap_or_else(|| PathBuf::from("/"));
        let listed =
            std::fs::read_to_string(xdg_config_home().join(USER_DIRS_FILE)).unwrap_or_default();
        let folder = |key| listed_dir(&listed, key, &home);
        UserDirs {
            desktop: folder("XDG_DESKTOP_DIR"),
            documents: folder("XDG_DOCUMENTS_DIR"),
            downloads: folder("XDG_DOWNLOAD_DIR"),
            music: folder("XDG_MUSIC_DIR"),
            pictures: folder("XDG_PICTURES_DIR"),
            videos: folder("XDG_VIDEOS_DIR"),
            public: folder("XDG_PUBLICSHARE_DIR"),
            templates: folder("XDG_TEMPLATES_DIR"),
            projects: folder("XDG_PROJECTS_DIR"),
            home,
        }
    }

    pub fn places(&self) -> Vec<(String, PathBuf)> {
        let mut out = Vec::new();
        for (label, dir) in [
            ("Home", &Some(self.home.clone())),
            ("Desktop", &self.desktop),
            ("Documents", &self.documents),
            ("Downloads", &self.downloads),
            ("Music", &self.music),
            ("Pictures", &self.pictures),
            ("Videos", &self.videos),
            ("Projects", &self.projects),
            ("Public", &self.public),
        ] {
            if let Some(p) = dir
                && p.exists()
            {
                out.push((label.to_string(), p.clone()));
            }
        }
        out
    }

    pub fn templates(&self) -> Vec<PathBuf> {
        let Some(dir) = self.templates.as_ref().filter(|dir| **dir != self.home) else {
            return Vec::new();
        };
        let Ok(read) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut found: Vec<PathBuf> = read
            .flatten()
            .filter(|entry| !entry.file_name().as_encoded_bytes().starts_with(b"."))
            .map(|entry| entry.path())
            .filter(|path| path.is_file())
            .collect();
        found.sort_by_cached_key(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().to_lowercase())
        });
        found.truncate(TEMPLATES_SHOWN);
        found
    }
}

fn listed_dir(listed: &str, key: &str, home: &Path) -> Option<PathBuf> {
    let value = listed.lines().rev().find_map(|line| {
        let value = line.trim().strip_prefix(key)?.trim_start();
        value
            .strip_prefix('=')?
            .trim()
            .strip_prefix('"')?
            .strip_suffix('"')
    })?;
    let folder = match value.strip_prefix("$HOME") {
        Some(within) => home.join(unescaped(within.trim_start_matches('/'))),
        None => unescaped(value),
    };
    (folder.is_absolute() && folder != home).then_some(folder)
}

fn unescaped(value: &str) -> PathBuf {
    let mut letters = value.chars();
    let mut out = String::with_capacity(value.len());
    while let Some(letter) = letters.next() {
        out.extend(match letter {
            '\\' => letters.next(),
            letter => Some(letter),
        });
    }
    out.into()
}

pub fn home_dir() -> Option<PathBuf> {
    std::env::home_dir().filter(|home| !home.as_os_str().is_empty())
}

fn base_dir(variable: &str, within: &str) -> PathBuf {
    std::env::var_os(variable)
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| Some(home_dir()?.join(within)))
        .unwrap_or_else(|| PathBuf::from(NO_HOME))
}

pub fn xdg_config_home() -> PathBuf {
    base_dir("XDG_CONFIG_HOME", ".config")
}

pub fn data_home() -> PathBuf {
    base_dir("XDG_DATA_HOME", ".local/share")
}

pub fn state_home() -> PathBuf {
    base_dir("XDG_STATE_HOME", ".local/state")
}

pub fn cache_home() -> PathBuf {
    base_dir("XDG_CACHE_HOME", ".cache")
}

pub fn runtime_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
}

pub(crate) fn command_words(command: &str) -> Option<Vec<String>> {
    if command.contains('\0') {
        return None;
    }
    gio::glib::shell_parse_argv(command)
        .ok()?
        .into_iter()
        .map(|word| word.into_string().ok())
        .collect()
}

pub fn data_dirs() -> Vec<PathBuf> {
    gio::glib::system_data_dirs()
        .into_iter()
        .filter(|p| p.is_absolute())
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bookmark {
    pub uri: String,
    pub label: String,
}

pub fn bookmarks_path() -> PathBuf {
    xdg_config_home().join("gtk-3.0/bookmarks")
}

pub fn read_bookmarks() -> Vec<Bookmark> {
    read_bookmarks_from(&bookmarks_path())
}

pub fn read_bookmarks_from(path: &Path) -> Vec<Bookmark> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (uri, label) = match line.split_once(' ') {
            Some((uri, label)) => (uri.to_string(), label.trim().to_string()),
            None => (line.to_string(), String::new()),
        };
        if uri.is_empty() || uri.starts_with("trash://") {
            continue;
        }
        if label.is_empty() {
            let label = uri_to_path(&uri)
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_else(|| crate::remote::prompt_location(&uri));
            out.push(Bookmark { uri, label });
        } else {
            out.push(Bookmark { uri, label });
        }
    }
    out
}

pub fn edit_bookmarks<T>(edit: impl FnOnce(&mut Vec<Bookmark>) -> T) -> Result<(Vec<Bookmark>, T)> {
    static EDITING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _editing = EDITING.lock().unwrap_or_else(|held| held.into_inner());
    let before = read_bookmarks();
    let mut bookmarks = before.clone();
    let out = edit(&mut bookmarks);
    if bookmarks != before {
        write_bookmarks_to(&bookmarks_path(), &bookmarks)?;
    }
    Ok((bookmarks, out))
}

pub fn follow_path(
    path: &Path,
    pairs: &[(PathBuf, PathBuf)],
    mut label: Option<&mut String>,
) -> PathBuf {
    let mut path = path.to_owned();
    for (from, to) in pairs {
        if path == *from {
            let named = from.file_name().map(|name| name.to_string_lossy());
            if let Some(label) = label.as_deref_mut()
                && named.as_deref() == Some(label.as_str())
                && let Some(name) = to.file_name()
            {
                *label = name.to_string_lossy().into_owned();
            }
            path.clone_from(to);
        } else if let Ok(rest) = path.strip_prefix(from) {
            path = to.join(rest);
        }
    }
    path
}

pub fn follow_moves(bookmarks: &mut [Bookmark], pairs: &[(PathBuf, PathBuf)]) {
    for bookmark in bookmarks {
        let Some(pinned) = uri_to_path(&bookmark.uri) else {
            continue;
        };
        let path = follow_path(&pinned, pairs, Some(&mut bookmark.label));
        if path != pinned {
            bookmark.uri = crate::location::file_uri(&path);
        }
    }
}

pub fn write_bookmarks_to(path: &Path, bookmarks: &[Bookmark]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut text = String::new();
    for b in bookmarks {
        if b.label.is_empty() {
            text.push_str(&b.uri);
        } else {
            text.push_str(&b.uri);
            text.push(' ');
            text.push_str(&b.label);
        }
        text.push('\n');
    }
    crate::safe_fs::write_atomic(path, |f| {
        use std::io::Write;
        Ok(f.write_all(text.as_bytes())?)
    })
}

#[derive(Clone, Debug)]
pub struct AppEntry {
    pub id: String,
    pub name: String,
    pub icon: Option<String>,
    pub comment: Option<String>,
}

fn themed_names(icon: gio::Icon) -> Vec<String> {
    icon.downcast::<gio::ThemedIcon>()
        .map(|i| i.names().iter().map(ToString::to_string).collect())
        .unwrap_or_default()
}

pub fn matches_mime(mime: &str, pattern: &str) -> bool {
    if mime.contains('\0') || pattern.contains('\0') {
        return false;
    }
    if mime == pattern {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix('*') {
        return mime.starts_with(prefix);
    }
    gio::content_type_is_a(mime, pattern)
}

static MIME_ICONS: LazyLock<RwLock<HashMap<String, Arc<[String]>>>> =
    LazyLock::new(RwLock::default);

pub fn known_mime_icons(mime: &str) -> Option<Arc<[String]>> {
    MIME_ICONS
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .get(mime)
        .cloned()
}

pub fn mime_icons(mime: &str) -> Arc<[String]> {
    if mime.contains('\0') {
        return Arc::from([]);
    }
    known_mime_icons(mime).unwrap_or_else(|| {
        let icons: Arc<[String]> = themed_names(gio::content_type_get_icon(mime)).into();
        MIME_ICONS
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(mime.to_owned(), icons.clone());
        icons
    })
}

pub fn apps_for(mime: &str) -> Vec<AppEntry> {
    if mime.contains('\0') {
        return Vec::new();
    }
    let mut apps: Vec<_> = gio::AppInfo::all_for_type(mime)
        .into_iter()
        .filter(|a| a.should_show())
        .filter_map(|a| {
            Some(AppEntry {
                id: a.id()?.to_string(),
                name: a.display_name().to_string(),
                icon: a.icon().and_then(|i| themed_names(i).into_iter().next()),
                comment: a.description().map(|c| c.to_string()),
            })
        })
        .collect();
    let default = default_app(mime);
    apps.sort_by_cached_key(|a| (Some(&a.id) != default.as_ref(), a.name.to_lowercase()));
    apps
}

pub fn default_app(mime: &str) -> Option<String> {
    if mime.contains('\0') {
        return None;
    }
    gio::AppInfo::default_for_type(mime, false)?
        .id()
        .map(|id| id.to_string())
}

fn guess_filename_mime(path: &Path) -> Option<String> {
    let (mime, uncertain) = gio::content_type_guess(Some(path), None);
    let settled = !uncertain
        || (mime != "application/octet-stream"
            && SETTLED_MIMES
                .iter()
                .any(|known| gio::content_type_is_a(&mime, known)));
    settled.then(|| mime.to_string())
}

fn cacheable_extension(path: &Path) -> Option<&str> {
    use std::os::unix::ffi::OsStrExt;
    let special = &*SPECIAL_GLOBS;
    if !special.enabled {
        return None;
    }
    if path.as_os_str().as_bytes().ends_with(b"/") {
        return None;
    }
    let name = path.file_name()?.to_str()?;
    if name.starts_with('.') {
        return None;
    }
    let (stem, ext) = name.rsplit_once('.')?;
    if stem.is_empty() || ext.is_empty() {
        return None;
    }
    let key = if let Some((outer, mid)) = stem.rsplit_once('.') {
        if outer.is_empty() || mid.is_empty() || outer.contains('.') {
            return None;
        }
        let compound = &name[outer.len() + 1..];
        if !special.is_compound_ext(compound) {
            return None;
        }
        compound
    } else {
        ext
    };
    if special.is_special(name, key) {
        return None;
    }
    Some(key)
}

pub(crate) fn with_filename_mime<R>(path: &Path, f: impl FnOnce(Option<&str>) -> R) -> R {
    use std::os::unix::ffi::OsStrExt;
    if path.as_os_str().as_bytes().contains(&0) {
        return f(None);
    }
    let Some(ext) = cacheable_extension(path) else {
        let guessed = guess_filename_mime(path);
        return f(guessed.as_deref());
    };
    {
        let cache = FILENAME_MIMES
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(cached) = cache.get(ext) {
            return f(cached.as_deref());
        }
    }
    let guessed = guess_filename_mime(path);
    if !FILENAME_MIMES_FULL.load(Ordering::Relaxed) {
        let mut cache = FILENAME_MIMES
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if cache.len() < MIME_CACHE_LIMIT {
            let value = guessed.as_deref().map(Box::from);
            cache.entry(Box::from(ext)).or_insert(value);
            if cache.len() >= MIME_CACHE_LIMIT {
                FILENAME_MIMES_FULL.store(true, Ordering::Relaxed);
            }
        } else {
            FILENAME_MIMES_FULL.store(true, Ordering::Relaxed);
        }
    }
    f(guessed.as_deref())
}

pub fn filename_mime(path: &Path) -> Option<String> {
    with_filename_mime(path, |mime| mime.map(str::to_owned))
}

pub fn detect_mime(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    if path.as_os_str().as_bytes().contains(&0) {
        return "application/octet-stream".into();
    }
    if path.is_dir() {
        return "inode/directory".into();
    }
    let data = crate::safe_fs::read_prefix(path, MIME_SNIFF_BYTES).ok();
    gio::content_type_guess(Some(path), data.as_deref())
        .0
        .to_string()
}

pub fn open_default(path: &Path) -> Result<()> {
    open_uri(&gio::File::for_path(path).uri())
}

pub fn open_uri(uri: &str) -> Result<()> {
    gio::AppInfo::launch_default_for_uri(uri, gio::AppLaunchContext::NONE)?;
    Ok(())
}

pub fn launch_app(app: &AppEntry, paths: &[PathBuf]) -> Result<()> {
    let info = gio::AppInfo::all()
        .into_iter()
        .find(|a| a.id().as_deref() == Some(&app.id))
        .context("application is no longer installed")?;
    let files: Vec<_> = paths
        .iter()
        .map(|p| crate::operations::gio_file(p))
        .collect();
    info.launch(&files, gio::AppLaunchContext::NONE)?;
    Ok(())
}

pub fn terminal() -> Option<Vec<String>> {
    let chosen = ["TALLY_TERMINAL", "TERMINAL"]
        .iter()
        .find_map(|name| command_words(&std::env::var(name).ok()?));
    if chosen.is_some() {
        return chosen;
    }
    for candidate in [
        "xdg-terminal-exec",
        "x-terminal-emulator",
        "foot",
        "kitty",
        "alacritty",
        "wezterm",
        "ghostty",
        "gnome-terminal",
        "konsole",
        "xfce4-terminal",
        "xterm",
    ] {
        if which(candidate).is_some() {
            return Some(vec![candidate.to_string()]);
        }
    }
    None
}

pub fn open_terminal(path: &Path, configured: &str) -> Result<()> {
    let mut parts = if configured.trim().is_empty() {
        terminal().context("no terminal found")?
    } else {
        command_words(configured).context("invalid terminal command")?
    };
    if parts.is_empty() {
        bail!("terminal command is empty");
    }
    let program = parts.remove(0);
    let mut cmd = Command::new(&program);
    cmd.args(&parts);
    let name = Path::new(&program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    match name {
        "gnome-terminal" | "kgx" | "ptyxis" => {
            cmd.current_dir(NEUTRAL_DIR)
                .arg("--working-directory")
                .arg(path);
        }
        "konsole" => {
            cmd.current_dir(NEUTRAL_DIR).arg("--workdir").arg(path);
        }
        "xfce4-terminal" => {
            cmd.current_dir(NEUTRAL_DIR)
                .arg("--working-directory")
                .arg(path);
        }
        "kitty" => {
            cmd.current_dir(NEUTRAL_DIR).arg("--directory").arg(path);
        }
        "wezterm" => {
            cmd.current_dir(NEUTRAL_DIR)
                .arg("start")
                .arg("--cwd")
                .arg(path);
        }
        "foot" | "alacritty" | "ghostty" | "xterm" | "x-terminal-emulator" => {
            cmd.current_dir(path);
        }
        _ => {
            cmd.current_dir(path);
        }
    }
    crate::process::spawn_detached(&mut cmd).with_context(|| format!("launching {program}"))?;
    Ok(())
}

pub fn run_in_terminal(path: &Path, args: &[String], configured: &str) -> Result<()> {
    let mut parts = if configured.trim().is_empty() {
        terminal().context("no terminal found")?
    } else {
        command_words(configured).context("invalid terminal command")?
    };
    if parts.is_empty() {
        bail!("terminal command is empty");
    }
    let program = parts.remove(0);
    let mut cmd = Command::new(&program);
    cmd.args(&parts);
    cmd.current_dir(path.parent().unwrap_or_else(|| Path::new(NEUTRAL_DIR)));
    let name = Path::new(&program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    match name {
        "gnome-terminal" | "kgx" | "ptyxis" => {
            cmd.arg("--").arg(path);
        }
        "xfce4-terminal" => {
            cmd.arg("-x").arg(path);
        }
        _ => {
            cmd.arg("-e").arg(path);
        }
    }
    cmd.args(args);
    crate::process::spawn_detached(&mut cmd)?;
    Ok(())
}

pub fn run_program(path: &Path) -> Result<()> {
    let cwd = path.parent().unwrap_or_else(|| Path::new(NEUTRAL_DIR));
    let mut cmd = Command::new(path);
    cmd.current_dir(cwd);
    crate::process::spawn_detached(&mut cmd)
        .with_context(|| format!("running {}", path.display()))?;
    Ok(())
}

pub fn which(program: &str) -> Option<PathBuf> {
    if program.contains('\0') {
        return None;
    }
    gio::glib::find_program_in_path(program)
}

#[derive(Clone, Debug)]
pub struct Script {
    pub name: String,
    pub path: PathBuf,
}

pub fn scripts_dir() -> PathBuf {
    data_home().join("tally/scripts")
}

pub fn scripts() -> Vec<Script> {
    let dir = scripts_dir();
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in read.flatten().take(1024) {
        let path = entry.path();
        let Ok(meta) = path.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name.starts_with('.') || name.ends_with(".desktop") {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o111 == 0 {
                continue;
            }
        }
        out.push(Script { name, path });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out.truncate(64);
    out
}

pub fn run_script(script: &Script, paths: &[PathBuf], cwd: &Path) -> Result<()> {
    let mut cmd = Command::new(&script.path);
    cmd.args(paths).current_dir(cwd);
    crate::process::spawn_detached(&mut cmd).with_context(|| format!("running {}", script.name))?;
    Ok(())
}

pub fn location_for_bookmark(bookmark: &Bookmark) -> Location {
    if let Some(path) = uri_to_path(&bookmark.uri) {
        Location::local(path)
    } else {
        Location::Remote {
            uri: bookmark.uri.clone(),
            label: bookmark.label.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn identifies_content_without_a_file_extension() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("document");
        std::fs::write(&path, b"%PDF-1.7\n").unwrap();
        assert_eq!(detect_mime(&path), "application/pdf");
        assert!(
            mime_icons("application/pdf")
                .iter()
                .any(|name| name == "application-pdf")
        );
    }

    #[test]
    fn pins_stay_on_their_folders_through_moves_and_undo() {
        use crate::operations::OpContext;
        use crate::task::{HistoryDirection, Task};
        let dir = tempfile::tempdir().unwrap();
        let (work, other) = (dir.path().join("work"), dir.path().join("other"));
        let inner = work.join("photos/2026");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::create_dir(&other).unwrap();
        let pin = |path: &Path| Bookmark {
            uri: crate::location::file_uri(path),
            label: path.file_name().unwrap().to_string_lossy().into_owned(),
        };
        let first = vec![pin(&work.join("photos")), pin(&inner), pin(&other)];
        let mut pins = first.clone();
        let moves = [
            Task::Rename {
                path: work.join("photos"),
                name: "pictures".into(),
            },
            Task::Move {
                paths: vec![work.join("pictures")],
                dest: other.clone(),
            },
        ];
        let mut undo = Vec::new();
        for operation in moves {
            let report = operation.perform(&OpContext::default());
            assert!(report.ok(), "{:?}", report.failed);
            follow_moves(&mut pins, operation.relocated(&report));
            undo.push(operation.undoable(&report).unwrap());
        }
        assert_eq!(pins[0], pin(&other.join("pictures")));
        assert_eq!(pins[1], pin(&other.join("pictures/2026")));
        while let Some(action) = undo.pop() {
            let operation = Task::History {
                action,
                direction: HistoryDirection::Undo,
            };
            let report = operation.perform(&OpContext::default());
            assert!(report.ok(), "{:?}", report.failed);
            follow_moves(&mut pins, operation.relocated(&report));
        }
        assert_eq!(pins, first);
    }

    #[test]
    fn bookmarks_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bookmarks");
        let items = vec![Bookmark {
            uri: "file:///tmp/x".into(),
            label: "X".into(),
        }];
        write_bookmarks_to(&path, &items).unwrap();
        assert_eq!(read_bookmarks_from(&path), items);
    }

    #[test]
    fn filename_mime_matches_gio_on_matrix() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let names = [
            "foo.png",
            "foo.PNG",
            "foo.Png",
            "foo.jpg",
            "foo.pdf",
            "foo.txt",
            "foo.TXT",
            "foo.md",
            "foo.Md",
            "foo.rs",
            "foo.c",
            "foo.h",
            "foo.ogg",
            "foo.json",
            "foo.toml",
            "foo.xml",
            "foo.db",
            "foo.zip",
            "foo.mp3",
            "foo.mp4",
            "foo.unknownext99999",
            "archive.tar.gz",
            "archive.tar.bz2",
            "archive.tar.xz",
            "archive.tar.zst",
            "types.d.ts",
            "a.b.png",
            "file.eps.gz",
            "foo.svg.gz",
            "model.xmi.tar.bz2",
            "libfoo.so.1",
            "Makefile",
            "Makefile.am",
            "Makefile.in",
            "README",
            "README.md",
            "README.foo",
            "README.tar.gz",
            "Dockerfile",
            "Dockerfile.dev",
            "CMakeLists.txt",
            "cmakelists.txt",
            "pom.xml",
            "settings.xml",
            "meson.build",
            "thumbs.db",
            "ehthumbs.db",
            "Cargo.toml",
            "perf.data",
            "todo.txt",
            "Uapi16Manifest.gz",
            "001.vdr",
            "noext",
            "foo.",
            "foo.txt~",
            "foo.txt%",
            "foo.txt,v",
            ".gitignore",
            ".env",
            ".hidden.png",
            ".tar.gz",
            ".",
            "/tmp/foo.png/",
            "/tmp/dir/",
            "foo\0.png",
        ];
        for name in names {
            let path = Path::new(name);
            let expected = if name.contains('\0') {
                None
            } else {
                guess_filename_mime(path)
            };
            assert_eq!(filename_mime(path), expected, "{name:?}");
            assert_eq!(filename_mime(path), expected, "repeat {name:?}");
        }
        for raw in [b"photo-\xff.png".as_slice(), b"photo.\xff".as_slice()] {
            let path = Path::new(OsStr::from_bytes(raw));
            assert_eq!(filename_mime(path), guess_filename_mime(path));
        }
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        let link = dir.path().join("alias.png");
        std::fs::write(&target, b"hello").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(filename_mime(&link), guess_filename_mime(&link));
    }

    #[test]
    fn filename_mime_unique_extensions_stay_bounded() {
        for i in 0..(MIME_CACHE_LIMIT * 2) {
            let path = PathBuf::from(format!("u_{i}.zzuniq{i:05}"));
            assert_eq!(filename_mime(&path), guess_filename_mime(&path));
        }
        let len = FILENAME_MIMES
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        assert!(len <= MIME_CACHE_LIMIT);
        assert!(FILENAME_MIMES_FULL.load(Ordering::Relaxed));
        for name in ["foo.png", "bar.rs", "x.tar.gz", "CMakeLists.txt"] {
            let path = Path::new(name);
            assert_eq!(filename_mime(path), guess_filename_mime(path));
        }
    }

    #[test]
    fn filename_mime_concurrent_threads_match_reference() {
        let samples: Vec<PathBuf> = (0..128)
            .map(|i| match i % 8 {
                0 => PathBuf::from(format!("a_{i}.png")),
                1 => PathBuf::from(format!("a_{i}.tar.gz")),
                2 => PathBuf::from(format!("a_{i}.PNG")),
                3 => PathBuf::from("CMakeLists.txt"),
                4 => PathBuf::from("README.foo"),
                5 => PathBuf::from(".hidden.png"),
                6 => PathBuf::from(format!("a_{i}.uext{i:03}")),
                _ => PathBuf::from(format!("a_{i}.rs")),
            })
            .collect();
        let expected: Vec<Option<String>> =
            samples.iter().map(|p| guess_filename_mime(p)).collect();
        std::thread::scope(|scope| {
            for t in 0..8 {
                let samples = &samples;
                let expected = &expected;
                scope.spawn(move || {
                    for round in 0..4 {
                        for idx in 0..samples.len() {
                            let i = (idx + t * 17 + round * 31) % samples.len();
                            assert_eq!(filename_mime(&samples[i]), expected[i]);
                        }
                    }
                });
            }
        });
    }

    #[test]
    fn matches_mime_handles_exact_glob_inheritance_and_nul() {
        assert!(matches_mime("image/png", "image/png"));
        assert!(matches_mime("", ""));
        assert!(matches_mime("image/png", "image/*"));
        assert!(!matches_mime("text/plain", "image/*"));
        assert!(!matches_mime("image/png", "*/*"));
        assert_eq!(
            matches_mime("text/markdown", "text/plain"),
            gio::content_type_is_a("text/markdown", "text/plain")
        );
        assert!(!matches_mime("application/x-tar", "application/pdf"));
        assert!(!matches_mime("image/png\0", "image/png"));
        assert!(!matches_mime("image/png", "image/\0png"));
    }

    #[test]
    fn unlabelled_remote_bookmarks_never_show_a_password() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bookmarks");
        std::fs::write(&path, "sftp://me:s3cret@host/srv\n").unwrap();
        let bookmarks = read_bookmarks_from(&path);
        assert_eq!(bookmarks[0].label, "sftp://me@host/srv");
        assert_eq!(bookmarks[0].uri, "sftp://me:s3cret@host/srv");
    }
}
