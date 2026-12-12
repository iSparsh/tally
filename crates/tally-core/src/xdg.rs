use gio::prelude::*;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::location::{Location, uri_to_path};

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
}

impl UserDirs {
    pub fn load() -> UserDirs {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
        let mut dirs = UserDirs {
            home: home.clone(),
            ..UserDirs::default()
        };
        dirs.desktop = dirs::desktop_dir();
        dirs.documents = dirs::document_dir();
        dirs.downloads = dirs::download_dir();
        dirs.music = dirs::audio_dir();
        dirs.pictures = dirs::picture_dir();
        dirs.videos = dirs::video_dir();
        dirs.public = dirs::public_dir();
        dirs.templates = dirs::template_dir();
        dirs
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
        let Some(dir) = &self.templates else {
            return Vec::new();
        };
        let Ok(read) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        read.flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    || p.symlink_metadata()
                        .map(|m| m.file_type().is_symlink())
                        .unwrap_or(false)
            })
            .filter(|p| {
                !p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with('.'))
            })
            .collect()
    }
}

pub fn xdg_config_home() -> PathBuf {
    dirs::config_dir().expect("missing user configuration directory")
}

pub fn data_home() -> PathBuf {
    dirs::data_dir().expect("missing user data directory")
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
                .unwrap_or_else(|| uri.clone());
            out.push(Bookmark { uri, label });
        } else {
            out.push(Bookmark { uri, label });
        }
    }
    out
}

pub fn write_bookmarks(bookmarks: &[Bookmark]) -> Result<()> {
    write_bookmarks_to(&bookmarks_path(), bookmarks)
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
    if let Some(prefix) = pattern.strip_suffix('*') {
        return mime.starts_with(prefix);
    }
    gio::content_type_is_a(mime, pattern)
}

pub fn mime_icons(mime: &str) -> Vec<String> {
    themed_names(gio::content_type_get_icon(mime))
}

pub fn apps_for(mime: &str) -> Vec<AppEntry> {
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
    gio::AppInfo::default_for_type(mime, false)?
        .id()
        .map(|id| id.to_string())
}

pub fn filename_mime(path: &Path) -> Option<String> {
    let (mime, uncertain) = gio::content_type_guess(Some(path), None);
    (!uncertain).then(|| mime.to_string())
}

pub fn detect_mime(path: &Path) -> String {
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

pub fn terminal_command(program: &str, args: &[String]) -> Command {
    let mut command = Command::new(program);
    command.args(args);
    command
}

pub fn terminal() -> Option<Vec<String>> {
    if let Ok(command) = std::env::var("TALLY_TERMINAL")
        && let Some(parts) = shlex::split(&command)
        && !parts.is_empty()
    {
        return Some(parts);
    }
    if let Ok(command) = std::env::var("TERMINAL")
        && let Some(parts) = shlex::split(&command)
        && !parts.is_empty()
    {
        return Some(parts);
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
        shlex::split(configured).context("invalid terminal command")?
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

pub fn run_in_terminal(path: &Path, configured: &str) -> Result<()> {
    let mut parts = if configured.trim().is_empty() {
        terminal().context("no terminal found")?
    } else {
        shlex::split(configured).context("invalid terminal command")?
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
    if program.contains('/') {
        let path = PathBuf::from(program);
        return path.is_file().then_some(path);
    }
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join(program);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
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
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    fn terminal(dir: &Path, name: &str, record: &Path) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(
            &path,
            format!("#!/bin/sh\npwd -P > \"{}\"\n", record.display()),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn recorded(record: &Path) -> PathBuf {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(text) = std::fs::read_to_string(record) {
                return PathBuf::from(text.trim());
            }
            assert!(Instant::now() < deadline, "the launcher did not run");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn terminals_that_take_a_folder_ignore_the_launcher_directory() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        let record = dir.path().join("cwd");
        let program = terminal(dir.path(), "kitty", &record);
        open_terminal(&folder, program.to_str().unwrap()).unwrap();
        assert_eq!(recorded(&record), Path::new(NEUTRAL_DIR));
    }

    #[test]
    fn terminals_that_run_in_place_use_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        let record = dir.path().join("cwd");
        let program = terminal(dir.path(), "foot", &record);
        open_terminal(&folder, program.to_str().unwrap()).unwrap();
        assert_eq!(recorded(&record), folder.canonicalize().unwrap());
    }

    #[test]
    fn running_a_program_uses_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("cwd");
        let program = terminal(dir.path(), "program", &record);
        run_program(&program).unwrap();
        assert_eq!(recorded(&record), dir.path().canonicalize().unwrap());
    }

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
}
