use gio::prelude::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, LazyLock, PoisonError, RwLock};

use anyhow::{Context, Result, bail};

use crate::location::{Location, uri_to_path};

const USER_DIRS_FILE: &str = "user-dirs.dirs";
const TEMPLATES_SHOWN: usize = 6;
const NO_HOME: &str = "/nonexistent";
const SETTLED_MIMES: [&str; 3] = ["application/ogg", "image/png", "text/markdown"];
const MIME_SNIFF_BYTES: usize = 4096;
const NEUTRAL_DIR: &str = "/";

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

pub fn filename_mime(path: &Path) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;
    if path.as_os_str().as_bytes().contains(&0) {
        return None;
    }
    let (mime, uncertain) = gio::content_type_guess(Some(path), None);
    let settled = !uncertain
        || SETTLED_MIMES
            .iter()
            .any(|known| gio::content_type_is_a(&mime, known));
    settled.then(|| mime.to_string())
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
    fn unlabelled_remote_bookmarks_never_show_a_password() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bookmarks");
        std::fs::write(&path, "sftp://me:s3cret@host/srv\n").unwrap();
        let bookmarks = read_bookmarks_from(&path);
        assert_eq!(bookmarks[0].label, "sftp://me@host/srv");
        assert_eq!(bookmarks[0].uri, "sftp://me:s3cret@host/srv");
    }
}
