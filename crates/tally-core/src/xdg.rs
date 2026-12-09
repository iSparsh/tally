use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use crate::location::{Location, file_uri, uri_to_path};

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
        let path = xdg_config_home().join("user-dirs.dirs");
        if let Ok(text) = std::fs::read_to_string(path) {
            for line in text.lines() {
                let line = line.trim();
                let Some((key, value)) = line.split_once('=') else {
                    continue;
                };
                let value = value.trim().trim_matches('"');
                let value = value.replace("$HOME", &home.to_string_lossy());
                let p = PathBuf::from(value);
                match key {
                    "XDG_DESKTOP_DIR" => dirs.desktop = Some(p),
                    "XDG_DOCUMENTS_DIR" => dirs.documents = Some(p),
                    "XDG_DOWNLOAD_DIR" => dirs.downloads = Some(p),
                    "XDG_MUSIC_DIR" => dirs.music = Some(p),
                    "XDG_PICTURES_DIR" => dirs.pictures = Some(p),
                    "XDG_VIDEOS_DIR" => dirs.videos = Some(p),
                    "XDG_PUBLICSHARE_DIR" => dirs.public = Some(p),
                    "XDG_TEMPLATES_DIR" => dirs.templates = Some(p),
                    _ => {}
                }
            }
        }
        dirs.desktop = dirs.desktop.or_else(|| Some(home.join("Desktop")));
        dirs.documents = dirs.documents.or_else(|| Some(home.join("Documents")));
        dirs.downloads = dirs.downloads.or_else(|| Some(home.join("Downloads")));
        dirs.music = dirs.music.or_else(|| Some(home.join("Music")));
        dirs.pictures = dirs.pictures.or_else(|| Some(home.join("Pictures")));
        dirs.videos = dirs.videos.or_else(|| Some(home.join("Videos")));
        dirs.templates = dirs.templates.or_else(|| Some(home.join("Templates")));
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
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".config"))
}

pub fn data_home() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".local/share"))
}

pub fn data_dirs() -> Vec<PathBuf> {
    let dirs =
        std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    dirs.split(':')
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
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
    let tmp = path.with_extension("bookmarks.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[derive(Clone, Debug, Default)]
pub struct AppEntry {
    pub id: String,
    pub name: String,
    pub exec: String,
    pub icon: Option<String>,
    pub terminal: bool,
    pub mime_types: Vec<String>,
    pub comment: Option<String>,
    pub path: PathBuf,
}

impl AppEntry {
    pub fn handles(&self, mime: &str) -> bool {
        self.mime_types.iter().any(|m| m == mime || m == "*")
    }
}

pub fn desktop_entries() -> Vec<AppEntry> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut dirs = vec![data_home().join("applications")];
    dirs.extend(data_dirs().iter().map(|d| d.join("applications")));
    for dir in dirs {
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
                continue;
            }
            let Some(app) = parse_desktop_entry(&path) else {
                continue;
            };
            if app.name.is_empty() || app.exec.is_empty() || !seen.insert(app.id.clone()) {
                continue;
            }
            out.push(app);
        }
    }
    out.sort_by_key(|a| a.name.to_lowercase());
    out
}

fn parse_desktop_entry(path: &Path) -> Option<AppEntry> {
    parse_desktop_file(path, false)
}

pub fn desktop_entry(id: &str) -> Option<AppEntry> {
    let file = format!("{}.desktop", id.strip_suffix(".desktop").unwrap_or(id));
    let mut dirs = vec![data_home().join("applications")];
    dirs.extend(data_dirs().iter().map(|d| d.join("applications")));
    dirs.into_iter()
        .map(|dir| dir.join(&file))
        .find(|path| path.is_file())
        .and_then(|path| parse_desktop_file(&path, true))
}

fn parse_desktop_file(path: &Path, include_hidden: bool) -> Option<AppEntry> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut in_entry = false;
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            map.entry(k.trim().to_string())
                .or_insert_with(|| v.trim().to_string());
        }
    }
    if map.get("Type").is_none_or(|t| t != "Application") {
        return None;
    }
    if !include_hidden
        && (map.get("Hidden").is_some_and(|v| v == "true")
            || map.get("NoDisplay").is_some_and(|v| v == "true"))
    {
        return None;
    }
    let name = map.get("Name")?.clone();
    let exec = map.get("Exec")?.clone();
    let id = path.file_stem()?.to_string_lossy().into_owned();
    Some(AppEntry {
        id,
        name,
        exec,
        icon: map.get("Icon").cloned(),
        terminal: map.get("Terminal").is_some_and(|v| v == "true"),
        mime_types: map
            .get("MimeType")
            .map(|v| {
                v.split(';')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        comment: map.get("Comment").cloned(),
        path: path.to_path_buf(),
    })
}

pub fn apps_for(path: &Path, apps: &[AppEntry]) -> Vec<AppEntry> {
    let mime = detect_mime(path);
    let mut matching: Vec<AppEntry> = apps.iter().filter(|a| a.handles(&mime)).cloned().collect();
    if matching.is_empty() {
        matching = apps.to_vec();
    } else {
        let default = default_app(&mime);
        if let Some(default) = default
            && let Some(pos) = matching.iter().position(|a| a.id == default)
        {
            let app = matching.remove(pos);
            matching.insert(0, app);
        }
    }
    matching
}

pub fn default_app(mime: &str) -> Option<String> {
    let out = Command::new("gio").arg("mime").arg(mime).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        if let Some(rest) = line.split_once(':').map(|(_, rest)| rest.trim()) {
            let id = rest.trim();
            if !id.is_empty() && id.contains('.') {
                return Some(id.strip_suffix(".desktop").unwrap_or(id).to_string());
            }
        }
    }
    None
}

pub fn detect_mime(path: &Path) -> String {
    if path.is_dir() {
        return "inode/directory".into();
    }
    if let Ok(mut file) = std::fs::File::open(path) {
        use std::io::Read;
        let mut buf = [0u8; 4096];
        if let Ok(n) = file.read(&mut buf)
            && let Some(kind) = infer::get(&buf[..n])
        {
            return kind.mime_type().to_string();
        }
    }
    mime_guess::from_path(path)
        .first_or_octet_stream()
        .to_string()
}

pub fn open_default(path: &Path) -> Result<()> {
    if !path.is_dir() {
        let mime = detect_mime(path);
        let app = default_app(&mime)
            .and_then(|id| desktop_entry(&id))
            .or_else(|| desktop_entries().into_iter().find(|a| a.handles(&mime)));
        if let Some(app) = app {
            return launch_app(&app, &[path.to_path_buf()], path.parent());
        }
    }
    spawn_detached("xdg-open", path.as_os_str())
}

fn spawn_detached(program: &str, arg: &std::ffi::OsStr) -> Result<()> {
    Command::new(program)
        .arg(arg)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("opening with {program}"))?;
    Ok(())
}

pub fn open_uri(uri: &str) -> Result<()> {
    if let Some(path) = uri.strip_prefix("file://") {
        let path = percent_encoding::percent_decode_str(path).decode_utf8_lossy();
        return open_default(Path::new(path.as_ref()));
    }
    Command::new("gio")
        .arg("open")
        .arg(uri)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("opening location")?;
    Ok(())
}

pub fn launch_app(app: &AppEntry, paths: &[PathBuf], cwd: Option<&Path>) -> Result<()> {
    let args = expand_exec(&app.exec, paths)?;
    let Some((program, rest)) = args.split_first() else {
        bail!("application has no command")
    };
    let mut command = if app.terminal {
        let mut term = terminal().context("no terminal found")?;
        if term.is_empty() {
            bail!("no terminal found");
        }
        let term_program = term.remove(0);
        let mut c = Command::new(&term_program);
        c.args(&term);
        let name = Path::new(&term_program)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        match name {
            "gnome-terminal" | "kgx" | "ptyxis" => {
                c.arg("--");
            }
            "xfce4-terminal" => {
                c.arg("-x");
            }
            _ => {
                c.arg("-e");
            }
        }
        c.arg(program);
        c.args(rest);
        c
    } else {
        let mut c = Command::new(program);
        c.args(rest);
        c
    };
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("launching {}", app.name))?;
    Ok(())
}

pub fn expand_exec(exec: &str, paths: &[PathBuf]) -> Result<Vec<String>> {
    let tokens = shlex::split(exec).context("invalid Exec line")?;
    let mut out = Vec::new();
    for token in tokens {
        if token == "%f" || token == "%u" {
            if let Some(path) = paths.first() {
                out.push(field_value(path, token == "%u"));
            }
        } else if token == "%F" || token == "%U" {
            let uri = token == "%U";
            for path in paths {
                out.push(field_value(path, uri));
            }
        } else if token == "%i" {
            if let Some(name) = paths.first().and_then(|p| p.file_name()) {
                out.push("--icon".into());
                out.push(name.to_string_lossy().into_owned());
            }
        } else if token == "%c" {
            out.push(
                paths
                    .first()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            );
        } else if token == "%k" {
            out.push(String::new());
        } else if !token.starts_with('%') {
            out.push(token.replace("%%", "%"));
        }
    }
    Ok(out)
}

fn field_value(path: &Path, uri: bool) -> String {
    if uri {
        file_uri(path)
    } else {
        path.to_string_lossy().into_owned()
    }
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
            cmd.arg("--working-directory").arg(path);
        }
        "konsole" => {
            cmd.arg("--workdir").arg(path);
        }
        "xfce4-terminal" => {
            cmd.arg("--working-directory").arg(path);
        }
        "kitty" => {
            cmd.arg("--directory").arg(path);
        }
        "wezterm" => {
            cmd.arg("start").arg("--cwd").arg(path);
        }
        "foot" | "alacritty" | "ghostty" | "xterm" | "x-terminal-emulator" => {
            cmd.current_dir(path);
        }
        _ => {
            cmd.current_dir(path);
        }
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("launching {program}"))?;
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
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

pub fn run_program(path: &Path) -> Result<()> {
    let cwd = path.parent().unwrap_or_else(|| Path::new("/"));
    Command::new(path)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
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
    Command::new(&script.path)
        .args(paths)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("running {}", script.name))?;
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

pub fn bookmark_for(location: &Location) -> Bookmark {
    let uri = location.uri();
    Bookmark {
        uri,
        label: location.title(),
    }
}

pub fn env_program(env: &str) -> Option<OsString> {
    std::env::var_os(env)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_field_codes_expand() {
        let args = expand_exec(
            "app --open %F --title %c",
            &[PathBuf::from("/tmp/a b.txt"), PathBuf::from("/tmp/c.txt")],
        )
        .unwrap();
        assert_eq!(
            args,
            vec![
                "app",
                "--open",
                "/tmp/a b.txt",
                "/tmp/c.txt",
                "--title",
                "a b.txt"
            ]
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
