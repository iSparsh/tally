use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, percent_encode};
use ring::digest::{SHA256, digest};
use rustix::event::{PollFd, PollFlags, Timespec, poll};

use crate::nearby::clean_display_text;
use crate::xdg::which;

const MOUNTINFO_PATH: &str = "/proc/self/mountinfo";
const MOUNT_POLL_START: Duration = Duration::from_millis(1);
const MOUNT_POLL_MAX: Duration = Duration::from_millis(25);
const UNMOUNT_POLL_START: Duration = Duration::from_millis(1);
const UNMOUNT_POLL_MAX: Duration = Duration::from_millis(25);
const MOUNT_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_SLUG_LEN: usize = 48;
const TALLY_MOUNTS_SUBDIR: &str = "tally/mounts";
const WINDOWS_SHARE: &str = r"\\";
const PATH_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ServerProtocol {
    #[default]
    Sftp,
    Smb,
    WebDav,
    Ftp,
    Nfs,
}

impl ServerProtocol {
    pub const ALL: [Self; 5] = [Self::Sftp, Self::Smb, Self::WebDav, Self::Ftp, Self::Nfs];

    pub fn label(self) -> &'static str {
        match self {
            Self::Sftp => "SFTP",
            Self::Smb => "SMB",
            Self::WebDav => "WebDAV",
            Self::Ftp => "FTP",
            Self::Nfs => "NFS",
        }
    }

    pub fn default_port(self) -> u16 {
        match self {
            Self::Sftp => 22,
            Self::Smb => 445,
            Self::WebDav => 443,
            Self::Ftp => 21,
            Self::Nfs => 2049,
        }
    }

    pub fn path_label(self) -> &'static str {
        match self {
            Self::Smb => "Share / Folder",
            _ => "Folder",
        }
    }

    pub fn path_placeholder(self) -> &'static str {
        match self {
            Self::Sftp => "/home/user",
            Self::Smb => "share",
            Self::WebDav => "/remote.php/dav/files/user",
            Self::Ftp => "/",
            Self::Nfs => "/export/share",
        }
    }

    pub fn supports_tls_toggle(self) -> bool {
        matches!(self, Self::WebDav | Self::Ftp)
    }

    pub fn scheme(self, use_tls: bool) -> &'static str {
        match self {
            Self::Sftp => "sftp",
            Self::Smb => "smb",
            Self::WebDav => {
                if use_tls {
                    "davs"
                } else {
                    "dav"
                }
            }
            Self::Ftp => {
                if use_tls {
                    "ftps"
                } else {
                    "ftp"
                }
            }
            Self::Nfs => "nfs",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectSpec {
    pub protocol: ServerProtocol,
    pub host: String,
    pub port: Option<u16>,
    pub path: String,
    pub username: String,
    pub use_tls: bool,
    pub use_sshfs: bool,
    pub display_name: String,
    pub save_bookmark: bool,
}

impl Default for ConnectSpec {
    fn default() -> Self {
        Self {
            protocol: ServerProtocol::Sftp,
            host: String::new(),
            port: None,
            path: String::new(),
            username: String::new(),
            use_tls: true,
            use_sshfs: false,
            display_name: String::new(),
            save_bookmark: false,
        }
    }
}

impl ConnectSpec {
    pub fn parse_uri(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if !trimmed.contains("://")
            && !trimmed.contains('@')
            && !trimmed.contains('/')
            && !trimmed.contains([':', '\\'])
        {
            return None;
        }
        Self::parse_address_with_default(trimmed, ServerProtocol::Sftp, true)
    }

    pub fn parse_address_with_default(
        raw: &str,
        default_protocol: ServerProtocol,
        default_tls: bool,
    ) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(share) = trimmed.strip_prefix(WINDOWS_SHARE) {
            let address = format!("smb://{}", share.replace('\\', "/"));
            return Self::parse_address_with_default(&address, default_protocol, default_tls);
        }
        if let Some((scheme, rest)) = trimmed.split_once("://") {
            let (protocol, use_tls) = match scheme.to_ascii_lowercase().as_str() {
                "sftp" | "ssh" => (ServerProtocol::Sftp, true),
                "smb" | "cifs" => (ServerProtocol::Smb, false),
                "davs" | "webdavs" | "https" => (ServerProtocol::WebDav, true),
                "dav" | "webdav" | "http" => (ServerProtocol::WebDav, false),
                "ftps" | "ftpis" => (ServerProtocol::Ftp, true),
                "ftp" => (ServerProtocol::Ftp, false),
                "nfs" => (ServerProtocol::Nfs, false),
                _ => return None,
            };
            let (authority, path_part) = match rest.find('/') {
                Some(idx) => (&rest[..idx], &rest[idx..]),
                None => (rest, ""),
            };
            if authority.is_empty() {
                return None;
            }
            let (username, hostport) = match authority.rsplit_once('@') {
                Some((userinfo, hp)) => {
                    let user = userinfo.split(':').next().unwrap_or("");
                    (
                        percent_decode_str(user).decode_utf8_lossy().into_owned(),
                        hp,
                    )
                }
                None => (String::new(), authority),
            };
            let (host, port) = split_host_port(hostport)?;
            let decoded_path = percent_decode_str(path_part)
                .decode_utf8_lossy()
                .into_owned();
            let path = if protocol == ServerProtocol::Smb {
                decoded_path.trim_start_matches('/').to_string()
            } else {
                decoded_path
            };
            return Some(Self {
                protocol,
                host,
                port,
                path,
                username,
                use_tls,
                use_sshfs: false,
                display_name: String::new(),
                save_bookmark: false,
            });
        }

        let before_slash = trimmed.split('/').next().unwrap_or(trimmed);
        let (username, remainder) = match before_slash.rfind('@') {
            Some(at_idx) => {
                let userinfo = &trimmed[..at_idx];
                let user = userinfo.split(':').next().unwrap_or("");
                (user.to_string(), &trimmed[at_idx + 1..])
            }
            None => (String::new(), trimmed),
        };
        if remainder.is_empty() {
            return None;
        }

        let (host, port, raw_path) = split_host_port_path(remainder)?;
        let path = if default_protocol == ServerProtocol::Smb {
            raw_path.trim_start_matches('/').to_string()
        } else {
            raw_path
        };

        Some(Self {
            protocol: default_protocol,
            host,
            port,
            path,
            username,
            use_tls: default_tls,
            use_sshfs: false,
            display_name: String::new(),
            save_bookmark: false,
        })
    }

    pub fn normalized(&self) -> Self {
        let mut out = self.clone();
        let raw = out.host.trim().to_string();
        if raw.contains(['@', '/', ':', '\\'])
            && let Some(parsed) = Self::parse_address_with_default(&raw, out.protocol, out.use_tls)
        {
            out.protocol = parsed.protocol;
            out.use_tls = parsed.use_tls;
            out.host = parsed.host;
            if parsed.port.is_some() {
                out.port = parsed.port;
            }
            if !parsed.username.is_empty() {
                out.username = parsed.username;
            }
            if !parsed.path.is_empty() {
                out.path = parsed.path;
            }
        }
        out
    }

    pub fn to_uri(&self) -> Result<String, String> {
        let spec = self.normalized();
        let host = spec.host.trim();
        if host.is_empty() {
            return Err("Enter a server address.".into());
        }
        if !is_valid_host(host) {
            return Err("Server address contains invalid characters.".into());
        }
        let scheme = spec.protocol.scheme(spec.use_tls);
        let mut out = format!("{scheme}://");
        let user = spec.username.trim();
        if !user.is_empty() {
            if user.contains(['\r', '\n', '/', '@', ':']) {
                return Err("Username contains invalid characters.".into());
            }
            out.push_str(&percent_encode(user.as_bytes(), PATH_ENCODE_SET).to_string());
            out.push('@');
        }
        if host.contains(':') && !host.starts_with('[') {
            out.push('[');
            out.push_str(host);
            out.push(']');
        } else {
            out.push_str(host);
        }
        if let Some(port) = spec.port
            && port != 0
            && port != spec.protocol.default_port()
        {
            out.push(':');
            out.push_str(&port.to_string());
        }
        let raw_path = spec.path.trim();
        if raw_path.is_empty() {
            out.push('/');
        } else {
            if !raw_path.starts_with('/') {
                out.push('/');
            }
            out.push_str(&percent_encode(raw_path.as_bytes(), PATH_ENCODE_SET).to_string());
        }
        Ok(out)
    }

    pub fn effective_label(&self) -> String {
        let spec = self.normalized();
        let custom = clean_display_text(&spec.display_name);
        if !custom.is_empty() {
            return custom;
        }
        let host = clean_display_text(&spec.host);
        if spec.protocol == ServerProtocol::Smb {
            let share = spec.path.trim().trim_matches('/');
            if let Some(first) = share.split('/').next().filter(|s| !s.is_empty()) {
                return format!("{first} on {host}");
            }
        }
        if host.is_empty() {
            spec.protocol.label().to_string()
        } else {
            host
        }
    }

    pub fn sshfs_target(&self) -> Result<String, String> {
        let spec = self.normalized();
        let host = spec.host.trim();
        if host.is_empty() || !is_valid_host(host) {
            return Err("Enter a valid server address.".into());
        }
        let user = spec.username.trim();
        if !user.is_empty() && !is_valid_username(user) {
            return Err("Username contains invalid characters.".into());
        }
        let path = spec.path.trim();
        if path.chars().any(|c| c.is_control()) {
            return Err("Folder path contains invalid characters.".into());
        }
        let prefix = if user.is_empty() {
            host.to_string()
        } else {
            format!("{user}@{host}")
        };
        Ok(format!("{prefix}:{path}"))
    }
}

fn split_host_port_path(raw: &str) -> Option<(String, Option<u16>, String)> {
    if let Some(rest) = raw.strip_prefix('[') {
        let (addr, after) = rest.split_once(']')?;
        if !is_valid_host(addr) {
            return None;
        }
        if let Some(colon_rest) = after.strip_prefix(':') {
            if colon_rest.starts_with('/') || colon_rest.starts_with('~') {
                return Some((addr.to_string(), None, colon_rest.to_string()));
            }
            let (port_part, path_part) = match colon_rest.find('/') {
                Some(idx) => (&colon_rest[..idx], &colon_rest[idx..]),
                None => (colon_rest, ""),
            };
            if let Ok(port) = port_part.parse::<u16>() {
                return Some((addr.to_string(), Some(port), path_part.to_string()));
            }
            return Some((addr.to_string(), None, colon_rest.to_string()));
        }
        if after.is_empty() || after.starts_with('/') {
            return Some((addr.to_string(), None, after.to_string()));
        }
        return None;
    }

    let first_slash = raw.find('/');
    let before_slash = first_slash.map_or(raw, |idx| &raw[..idx]);
    if let Some((left, right)) = before_slash.split_once(':') {
        let is_bare_ipv6 = before_slash.matches(':').count() > 1 && first_slash.is_none();
        if !is_bare_ipv6 && !left.is_empty() {
            let after_colon = &raw[left.len() + 1..];
            if right.is_empty() || after_colon.starts_with('/') || after_colon.starts_with('~') {
                if !is_valid_host(left) {
                    return None;
                }
                return Some((left.to_string(), None, after_colon.to_string()));
            }
            if let Ok(port) = right.parse::<u16>() {
                if !is_valid_host(left) {
                    return None;
                }
                let path = first_slash.map_or("", |idx| &raw[idx..]);
                return Some((left.to_string(), Some(port), path.to_string()));
            }
            if !right.contains(':') && is_valid_host(left) {
                return Some((left.to_string(), None, after_colon.to_string()));
            }
        }
    }

    let (hostport, path) = match first_slash {
        Some(idx) => (&raw[..idx], &raw[idx..]),
        None => (raw, ""),
    };
    let (host, port) = split_host_port(hostport)?;
    Some((host, port, path.to_string()))
}

fn split_host_port(hostport: &str) -> Option<(String, Option<u16>)> {
    if let Some(rest) = hostport.strip_prefix('[') {
        let (addr, after) = rest.split_once(']')?;
        if !is_valid_host(addr) {
            return None;
        }
        let port = if let Some(p) = after.strip_prefix(':') {
            Some(p.parse::<u16>().ok()?)
        } else if after.is_empty() {
            None
        } else {
            return None;
        };
        return Some((addr.to_string(), port));
    }
    if let Some((host, port_str)) = hostport.rsplit_once(':')
        && !host.contains(':')
        && let Ok(port) = port_str.parse::<u16>()
    {
        if !is_valid_host(host) {
            return None;
        }
        return Some((host.to_string(), Some(port)));
    }
    if !is_valid_host(hostport) {
        return None;
    }
    Some((hostport.to_string(), None))
}

fn is_valid_host(host: &str) -> bool {
    !host.is_empty()
        && !host.starts_with('-')
        && !host.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '@' | '?' | '#')
        })
}

fn is_valid_username(user: &str) -> bool {
    !user.is_empty()
        && !user.starts_with('-')
        && !user
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '@' | ':'))
}

fn is_valid_remote_name(remote: &str) -> bool {
    !remote.is_empty()
        && !remote.starts_with('-')
        && !remote
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':'))
}

pub fn sshfs_available() -> bool {
    which("sshfs").is_some()
}

pub fn fusermount_available() -> bool {
    which("fusermount3").is_some() || which("fusermount").is_some()
}

pub fn default_mounts_root() -> PathBuf {
    if let Ok(runtime) = std::env::var("XDG_RUNTIME_DIR")
        && !runtime.trim().is_empty()
    {
        return PathBuf::from(runtime).join(TALLY_MOUNTS_SUBDIR);
    }
    let uid = rustix::process::getuid().as_raw();
    PathBuf::from(format!("/tmp/tally-mounts-{uid}"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManagedKind {
    Rclone { remote: String },
    Sshfs { target: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedMount {
    pub id: String,
    pub label: String,
    pub mountpoint: PathBuf,
    pub kind: ManagedKind,
}

type MountCheckFn = fn(&Path) -> bool;
type UnmountFn = fn(&Path) -> Result<(), String>;

#[derive(Debug)]
pub struct RunningMount {
    pub record: ManagedMount,
    child: Child,
}

pub struct ManagedMounts {
    base_dir: PathBuf,
    entries: Vec<ManagedMount>,
    children: HashMap<PathBuf, Child>,
    mount_check: MountCheckFn,
    unmount_fn: UnmountFn,
}

impl Default for ManagedMounts {
    fn default() -> Self {
        Self::new(default_mounts_root())
    }
}

impl ManagedMounts {
    pub fn new(base_dir: PathBuf) -> Self {
        Self {
            base_dir,
            entries: Vec::new(),
            children: HashMap::new(),
            mount_check: is_mountpoint_in_proc,
            unmount_fn: default_unmount_fuse,
        }
    }

    pub fn with_hooks(base_dir: PathBuf, mount_check: MountCheckFn, unmount_fn: UnmountFn) -> Self {
        Self {
            base_dir,
            entries: Vec::new(),
            children: HashMap::new(),
            mount_check,
            unmount_fn,
        }
    }

    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    pub fn mount_check(&self) -> MountCheckFn {
        self.mount_check
    }

    pub fn unmount_fn(&self) -> UnmountFn {
        self.unmount_fn
    }

    pub fn list(&self) -> Vec<ManagedMount> {
        self.entries.clone()
    }

    pub fn is_managed(&self, mountpoint: &Path) -> bool {
        self.entries.iter().any(|m| m.mountpoint == mountpoint)
    }

    pub fn mountpoint_for_rclone(&self, remote: &str) -> Option<PathBuf> {
        self.entries.iter().find_map(|m| match &m.kind {
            ManagedKind::Rclone { remote: r } if r == remote => Some(m.mountpoint.clone()),
            _ => None,
        })
    }

    pub fn mountpoint_for_sshfs(&self, target: &str) -> Option<PathBuf> {
        self.entries.iter().find_map(|m| match &m.kind {
            ManagedKind::Sshfs { target: t } if t == target => Some(m.mountpoint.clone()),
            _ => None,
        })
    }

    pub fn insert(&mut self, running: RunningMount) -> PathBuf {
        let mountpoint = running.record.mountpoint.clone();
        self.entries.retain(|m| m.mountpoint != mountpoint);
        self.entries.push(running.record);
        self.children.insert(mountpoint.clone(), running.child);
        mountpoint
    }

    pub fn take_running(&mut self, mountpoint: &Path) -> Option<RunningMount> {
        let idx = self
            .entries
            .iter()
            .position(|m| m.mountpoint == mountpoint)?;
        let record = self.entries.remove(idx);
        let child = self.children.remove(mountpoint)?;
        Some(RunningMount { record, child })
    }

    pub fn restore(&mut self, running: RunningMount) {
        self.insert(running);
    }

    pub fn mount_rclone(
        &mut self,
        remote: &str,
        label: &str,
        rclone_bin: &Path,
        config_path: Option<&Path>,
        cancel: &AtomicBool,
    ) -> Result<PathBuf, String> {
        if let Some(existing) = self.mountpoint_for_rclone(remote)
            && (self.mount_check)(&existing)
        {
            return Ok(existing);
        }
        let running = start_rclone_mount(
            &self.base_dir,
            remote,
            label,
            rclone_bin,
            config_path,
            self.mount_check,
            cancel,
        )?;
        Ok(self.insert(running))
    }

    pub fn unmount(&mut self, mountpoint: &Path) -> Result<(), String> {
        let Some(running) = self.take_running(mountpoint) else {
            return Err("Mount is not managed by Tally.".into());
        };
        match finish_unmount_running(mountpoint, running, self.unmount_fn) {
            Ok(()) => Ok(()),
            Err(failed) => {
                let (err, restored) = *failed;
                self.restore(restored);
                Err(err)
            }
        }
    }

    pub fn unmount_all(&mut self) {
        let targets: Vec<PathBuf> = self.entries.iter().map(|m| m.mountpoint.clone()).collect();
        for mountpoint in targets {
            let _ = self.unmount(&mountpoint);
        }
        for (_, mut child) in self.children.drain() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.entries.clear();
    }
}

impl Drop for ManagedMounts {
    fn drop(&mut self) {
        self.unmount_all();
    }
}

pub fn start_rclone_mount(
    base_dir: &Path,
    remote: &str,
    label: &str,
    rclone_bin: &Path,
    config_path: Option<&Path>,
    mount_check: MountCheckFn,
    cancel: &AtomicBool,
) -> Result<RunningMount, String> {
    if !is_valid_remote_name(remote) {
        return Err("Remote name contains invalid characters.".into());
    }
    let slug = slug_for_key("cloud", remote, remote);
    let mountpoint = prepare_mountpoint(base_dir, &slug)?;

    let mut cmd = crate::nearby::rclone::clean_command(rclone_bin);
    cmd.arg("mount")
        .arg("--vfs-cache-mode")
        .arg("writes")
        .arg("--dir-cache-time")
        .arg("5m")
        .arg("--vfs-cache-max-age")
        .arg("5m")
        .arg("--poll-interval")
        .arg("15s")
        .arg("--devname")
        .arg(format!("{remote}:"));
    if let Some(cfg) = config_path {
        cmd.arg("--config").arg(cfg);
    }
    cmd.arg("--")
        .arg(format!("{remote}:"))
        .arg(&mountpoint)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Could not start rclone mount: {e}"))?;
    let last_stderr = child.stderr.take().map(spawn_stderr_drain);
    wait_for_mount(
        child,
        last_stderr,
        mountpoint.clone(),
        ManagedMount {
            id: format!("rclone:{remote}"),
            label: clean_display_text(label),
            mountpoint,
            kind: ManagedKind::Rclone {
                remote: remote.to_string(),
            },
        },
        mount_check,
        cancel,
    )
}

pub fn start_sshfs_mount(
    base_dir: &Path,
    spec: &ConnectSpec,
    sshfs_bin: &Path,
    mount_check: MountCheckFn,
    cancel: &AtomicBool,
) -> Result<RunningMount, String> {
    let target = spec.sshfs_target()?;
    let slug = slug_for_key("sshfs", &spec.effective_label(), &target);
    let mountpoint = prepare_mountpoint(base_dir, &slug)?;

    let mut cmd = Command::new(sshfs_bin);
    cmd.arg("-f")
        .arg("-o")
        .arg("reconnect,ServerAliveInterval=15,ServerAliveCountMax=3,BatchMode=yes");
    if let Some(port) = spec.port
        && port != 0
        && port != ServerProtocol::Sftp.default_port()
    {
        cmd.arg("-p").arg(port.to_string());
    }
    cmd.arg("--")
        .arg(&target)
        .arg(&mountpoint)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Could not start sshfs: {e}"))?;
    let last_stderr = child.stderr.take().map(spawn_stderr_drain);
    wait_for_mount(
        child,
        last_stderr,
        mountpoint.clone(),
        ManagedMount {
            id: format!("sshfs:{target}"),
            label: spec.effective_label(),
            mountpoint,
            kind: ManagedKind::Sshfs { target },
        },
        mount_check,
        cancel,
    )
}

pub fn finish_unmount_running(
    mountpoint: &Path,
    running: RunningMount,
    unmount_fn: UnmountFn,
) -> Result<(), Box<(String, RunningMount)>> {
    let RunningMount { record, mut child } = running;
    match unmount_fn(mountpoint) {
        Ok(()) => {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut backoff = UNMOUNT_POLL_START;
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        std::thread::sleep(backoff.min(remaining));
                        backoff = (backoff * 2).min(UNMOUNT_POLL_MAX);
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
            let _ = fs::remove_dir(mountpoint);
            Ok(())
        }
        Err(err) => Err(Box::new((err, RunningMount { record, child }))),
    }
}

fn prepare_mountpoint(base_dir: &Path, slug: &str) -> Result<PathBuf, String> {
    fs::create_dir_all(base_dir).map_err(|e| format!("Could not create mount folder: {e}"))?;
    let mountpoint = base_dir.join(slug);
    fs::create_dir_all(&mountpoint).map_err(|e| format!("Could not create mountpoint: {e}"))?;
    Ok(mountpoint)
}

fn spawn_stderr_drain(stderr: ChildStderr) -> Arc<Mutex<String>> {
    let last_line = Arc::new(Mutex::new(String::new()));
    let slot = last_line.clone();
    let _ = std::thread::Builder::new()
        .name("tally-mount-stderr".into())
        .spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let cleaned = clean_display_text(&line);
                        if !cleaned.is_empty()
                            && let Ok(mut guard) = slot.lock()
                        {
                            *guard = cleaned;
                        }
                    }
                }
            }
        });
    last_line
}

fn wait_for_mount(
    mut child: Child,
    last_stderr: Option<Arc<Mutex<String>>>,
    mountpoint: PathBuf,
    record: ManagedMount,
    mount_check: MountCheckFn,
    cancel: &AtomicBool,
) -> Result<RunningMount, String> {
    let mut mount_file = fs::File::open(MOUNTINFO_PATH).ok();
    let deadline = Instant::now() + MOUNT_TIMEOUT;
    let mut backoff = MOUNT_POLL_START;
    while Instant::now() < deadline {
        if cancel.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = fs::remove_dir(&mountpoint);
            return Err("Mount cancelled.".into());
        }
        if mount_check(&mountpoint) {
            return Ok(RunningMount { record, child });
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                std::thread::sleep(Duration::from_millis(20));
                let stderr = last_stderr
                    .as_ref()
                    .and_then(|s| s.lock().ok().map(|g| g.clone()))
                    .unwrap_or_default();
                let _ = fs::remove_dir(&mountpoint);
                return Err(if stderr.is_empty() {
                    format!("Mount exited with status {status}.")
                } else {
                    stderr
                });
            }
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let wait = backoff.min(remaining);
                if wait.is_zero() {
                    break;
                }
                let mut reset_backoff = false;
                let mut waited = false;
                if let Some(file) = mount_file.as_ref() {
                    let mut watched = [PollFd::new(file, PollFlags::PRI)];
                    match poll(&mut watched, Timespec::try_from(wait).ok().as_ref()) {
                        Ok(_) => {
                            let revents = watched[0].revents();
                            if revents.contains(PollFlags::NVAL) {
                                mount_file = None;
                            } else {
                                waited = true;
                                if revents.intersects(PollFlags::PRI | PollFlags::ERR) {
                                    reset_backoff = true;
                                }
                            }
                        }
                        Err(rustix::io::Errno::INTR) => {
                            waited = true;
                        }
                        Err(_) => {
                            mount_file = None;
                        }
                    }
                }
                if !waited {
                    std::thread::sleep(wait);
                }
                backoff = if reset_backoff {
                    MOUNT_POLL_START
                } else {
                    (backoff * 2).min(MOUNT_POLL_MAX)
                };
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_dir(&mountpoint);
                return Err(format!("Mount process failed: {e}"));
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    let _ = fs::remove_dir(&mountpoint);
    Err("Timed out waiting for mount to become ready.".into())
}

fn default_unmount_fuse(path: &Path) -> Result<(), String> {
    crate::mounts::unmount_fuse(path).map_err(|e| e.to_string())
}

fn is_mountpoint_in_proc(mountpoint: &Path) -> bool {
    crate::mounts::has_network_mount_fresh(mountpoint)
}

pub fn slug_for_key(prefix: &str, raw: &str, unique_key: &str) -> String {
    let base = slug_for(prefix, raw);
    let digest = digest(&SHA256, unique_key.as_bytes());
    let digest = digest.as_ref();
    format!(
        "{base}-{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    )
}

pub fn slug_for(prefix: &str, raw: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !slug.is_empty() {
            slug.push('-');
            last_dash = true;
        }
        if slug.len() >= MAX_SLUG_LEN {
            break;
        }
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        format!("{prefix}-drive")
    } else {
        format!("{prefix}-{trimmed}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scripts::write_exec;

    #[test]
    fn browser_and_windows_addresses_are_understood() {
        for (typed, uri) in [
            ("https://cloud.local/dav", "davs://cloud.local/dav"),
            ("http://cloud.local:8080/dav", "dav://cloud.local:8080/dav"),
            (r"\\nas.local\share\Papers", "smb://nas.local/share/Papers"),
        ] {
            let spec = ConnectSpec {
                host: typed.into(),
                ..ConnectSpec::parse_uri("sftp://any").unwrap()
            };
            assert_eq!(spec.to_uri().unwrap(), uri, "{typed}");
            assert_eq!(
                ConnectSpec::parse_uri(typed).unwrap().to_uri().unwrap(),
                uri
            );
        }
    }

    #[test]
    fn connect_spec_parses_and_builds_uris_without_leaking_passwords() {
        let parsed = ConnectSpec::parse_uri("sftp://alice:secret@box.local:2222/srv/data").unwrap();
        assert_eq!(parsed.protocol, ServerProtocol::Sftp);
        assert_eq!(parsed.username, "alice");
        assert_eq!(parsed.host, "box.local");
        assert_eq!(parsed.port, Some(2222));
        assert_eq!(parsed.path, "/srv/data");
        assert_eq!(
            parsed.to_uri().unwrap(),
            "sftp://alice@box.local:2222/srv/data"
        );

        let scp = ConnectSpec::parse_uri("bob@nas.ts.net:/media/photos").unwrap();
        assert_eq!(scp.protocol, ServerProtocol::Sftp);
        assert_eq!(scp.username, "bob");
        assert_eq!(scp.host, "nas.ts.net");
        assert_eq!(scp.path, "/media/photos");

        let smb = ConnectSpec::parse_uri("smb://files.local/Shared%20Docs").unwrap();
        assert_eq!(smb.protocol, ServerProtocol::Smb);
        assert_eq!(smb.host, "files.local");
        assert_eq!(smb.path, "Shared Docs");
        assert_eq!(smb.effective_label(), "Shared Docs on files.local");
        assert_eq!(smb.to_uri().unwrap(), "smb://files.local/Shared%20Docs");

        let ftp_with_pw = ConnectSpec::parse_uri("ftp://bob:hunter2@nowhere.local").unwrap();
        assert_eq!(ftp_with_pw.protocol, ServerProtocol::Ftp);
        assert_eq!(ftp_with_pw.username, "bob");
        assert_eq!(ftp_with_pw.host, "nowhere.local");
        assert_eq!(ftp_with_pw.path, "");
        assert_eq!(ftp_with_pw.to_uri().unwrap(), "ftp://bob@nowhere.local/");
        assert!(!ftp_with_pw.effective_label().contains("hunter2"));

        let smb_slash = ConnectSpec {
            protocol: ServerProtocol::Smb,
            host: "nowhere.local/share".into(),
            ..Default::default()
        };
        assert_eq!(smb_slash.to_uri().unwrap(), "smb://nowhere.local/share");
        assert_eq!(smb_slash.effective_label(), "share on nowhere.local");

        let sftp_slash = ConnectSpec {
            protocol: ServerProtocol::Sftp,
            host: "nowhere.local/home/me".into(),
            ..Default::default()
        };
        assert_eq!(sftp_slash.to_uri().unwrap(), "sftp://nowhere.local/home/me");

        let nfs_colon = ConnectSpec {
            protocol: ServerProtocol::Nfs,
            host: "nowhere.local:/export".into(),
            ..Default::default()
        };
        assert_eq!(nfs_colon.to_uri().unwrap(), "nfs://nowhere.local/export");
    }

    #[test]
    fn managed_mounts_tracks_rclone_and_sshfs_and_cleans_up_only_owned_mounts() {
        fn ready_when_marker_exists(path: &Path) -> bool {
            path.join(".mounted").exists()
        }
        fn fake_unmount(path: &Path) -> Result<(), String> {
            let _ = fs::remove_file(path.join(".mounted"));
            Ok(())
        }

        let dir = tempfile::tempdir().unwrap();
        let mounts_root = dir.path().join("mounts");
        let fake_rclone = dir.path().join("fake-rclone");
        write_exec(
            &fake_rclone,
            "#!/bin/sh\nfor mp; do :; done\nmkdir -p \"$mp\"\ntouch \"$mp/.mounted\"\nwhile [ -f \"$mp/.mounted\" ]; do sleep 0.05; done\n",
        );

        let fake_fail = dir.path().join("fake-fail");
        write_exec(&fake_fail, "#!/bin/sh\necho 'auth expired' >&2\nexit 1\n");

        let mut mgr =
            ManagedMounts::with_hooks(mounts_root.clone(), ready_when_marker_exists, fake_unmount);
        let cancel = AtomicBool::new(false);

        let err = mgr
            .mount_rclone("gdrive", "Google Drive", &fake_fail, None, &cancel)
            .unwrap_err();
        assert!(err.contains("auth expired"), "{err}");
        assert!(mgr.list().is_empty());

        let mp = mgr
            .mount_rclone("gdrive", "Google Drive", &fake_rclone, None, &cancel)
            .unwrap();
        assert!(mp.starts_with(&mounts_root));
        assert!(mgr.is_managed(&mp));
        assert_eq!(mgr.mountpoint_for_rclone("gdrive"), Some(mp.clone()));

        let external = dir.path().join("external");
        fs::create_dir(&external).unwrap();
        assert!(mgr.unmount(&external).is_err());

        mgr.unmount_all();
        assert!(mgr.list().is_empty());
        assert!(!mp.exists());
        assert!(external.exists());
    }

    #[test]
    fn rclone_mount_drains_large_stderr_without_blocking_and_respects_cancel() {
        fn ready_when_marker_exists(path: &Path) -> bool {
            path.join(".mounted").exists()
        }
        static CANCELLED: AtomicBool = AtomicBool::new(false);
        fn never_ready(_path: &Path) -> bool {
            CANCELLED.store(true, Ordering::Release);
            false
        }
        fn fake_unmount(path: &Path) -> Result<(), String> {
            let _ = fs::remove_file(path.join(".mounted"));
            Ok(())
        }

        let dir = tempfile::tempdir().unwrap();
        let mounts_root = dir.path().join("mounts");
        let noisy = dir.path().join("noisy-rclone");
        write_exec(
            &noisy,
            "#!/bin/sh\n\
             for mp; do :; done\n\
             mkdir -p \"$mp\"\n\
             touch \"$mp/.mounted\"\n\
             i=0\n\
             while [ $i -lt 2048 ]; do\n\
               printf '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\\n' >&2\n\
               i=$((i + 1))\n\
             done\n\
             touch \"$mp/.drained\"\n\
             while [ -f \"$mp/.mounted\" ]; do sleep 0.05; done\n",
        );

        let cancel = AtomicBool::new(false);
        let running = start_rclone_mount(
            &mounts_root,
            "noisy",
            "Noisy",
            &noisy,
            None,
            ready_when_marker_exists,
            &cancel,
        )
        .unwrap();
        let mp = running.record.mountpoint.clone();
        while !mp.join(".drained").exists() {
            std::thread::yield_now();
        }
        finish_unmount_running(&mp, running, fake_unmount).unwrap();

        let slow = dir.path().join("slow-rclone");
        write_exec(&slow, "#!/bin/sh\nexec sleep infinity\n");
        let err = start_rclone_mount(
            &mounts_root,
            "slow",
            "Slow",
            &slow,
            None,
            never_ready,
            &CANCELLED,
        )
        .err()
        .unwrap();
        assert!(err.contains("cancelled"), "{err}");
    }

    #[test]
    fn rejects_option_injection_disambiguates_slugs_and_keeps_child_on_failed_unmount() {
        let bad_host = ConnectSpec {
            protocol: ServerProtocol::Sftp,
            host: "-oProxyCommand=id".into(),
            ..Default::default()
        };
        assert!(bad_host.to_uri().is_err());
        assert!(bad_host.sshfs_target().is_err());

        let bad_user = ConnectSpec {
            protocol: ServerProtocol::Sftp,
            host: "box.local".into(),
            username: "-evil".into(),
            ..Default::default()
        };
        assert!(bad_user.sshfs_target().is_err());

        let bad_path = ConnectSpec {
            protocol: ServerProtocol::Sftp,
            host: "box.local".into(),
            path: "/ok\n-oEvil".into(),
            ..Default::default()
        };
        assert!(bad_path.sshfs_target().is_err());

        fn ready_when_marker_exists(path: &Path) -> bool {
            path.join(".mounted").exists()
        }
        fn busy_unmount(_path: &Path) -> Result<(), String> {
            Err("Device or resource busy".into())
        }

        let dir = tempfile::tempdir().unwrap();
        let mounts_root = dir.path().join("mounts");
        let fake_rclone = dir.path().join("fake-rclone");
        write_exec(
            &fake_rclone,
            "#!/bin/sh\nfor mp; do :; done\nmkdir -p \"$mp\"\ntouch \"$mp/.mounted\"\nwhile [ -f \"$mp/.mounted\" ]; do sleep 0.05; done\n",
        );

        let mut mgr =
            ManagedMounts::with_hooks(mounts_root, ready_when_marker_exists, busy_unmount);
        let cancel = AtomicBool::new(false);
        let mp1 = mgr
            .mount_rclone("my_drive", "my_drive", &fake_rclone, None, &cancel)
            .unwrap();
        let mp2 = mgr
            .mount_rclone("my-drive", "my-drive", &fake_rclone, None, &cancel)
            .unwrap();
        assert_ne!(mp1, mp2);
        assert_eq!(mgr.list().len(), 2);

        let err = mgr.unmount(&mp1).unwrap_err();
        assert!(err.contains("busy"), "{err}");
        assert!(mgr.is_managed(&mp1));
        assert!(mgr.children.contains_key(&mp1));
        assert!(
            mgr.children
                .get_mut(&mp1)
                .unwrap()
                .try_wait()
                .unwrap()
                .is_none()
        );
        drop(mgr);
    }

    #[test]
    fn wait_for_mount_handles_fast_failure_cancel_and_backoff_unmount() {
        fn ready_when_marker_exists(path: &Path) -> bool {
            path.join(".mounted").exists()
        }
        fn never_ready(_path: &Path) -> bool {
            false
        }
        fn fake_unmount(path: &Path) -> Result<(), String> {
            let _ = fs::remove_file(path.join(".mounted"));
            Ok(())
        }

        let dir = tempfile::tempdir().unwrap();
        let mounts_root = dir.path().join("mounts");
        let failing = dir.path().join("fail-5ms");
        write_exec(
            &failing,
            "#!/bin/sh\nsleep 0.005\necho 'permission denied' >&2\nexit 2\n",
        );
        let cancel = AtomicBool::new(false);
        let start = Instant::now();
        let err = start_rclone_mount(
            &mounts_root,
            "failfast",
            "FailFast",
            &failing,
            None,
            never_ready,
            &cancel,
        )
        .unwrap_err();
        let elapsed = start.elapsed();
        assert!(err.contains("permission denied"), "{err}");
        assert!(elapsed < Duration::from_millis(120), "{elapsed:?}");

        let slow = dir.path().join("slow");
        write_exec(&slow, "#!/bin/sh\nexec sleep 5\n");
        let cancel_slow = Arc::new(AtomicBool::new(false));
        let trigger = cancel_slow.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            trigger.store(true, Ordering::Release);
        });
        let err = start_rclone_mount(
            &mounts_root,
            "slowcancel",
            "SlowCancel",
            &slow,
            None,
            never_ready,
            &cancel_slow,
        )
        .unwrap_err();
        handle.join().unwrap();
        assert!(err.contains("cancelled"), "{err}");
        let expected_slug = slug_for_key("cloud", "slowcancel", "slowcancel");
        assert!(!mounts_root.join(expected_slug).exists());

        let exits_after_unmount = dir.path().join("exit-after-unmount");
        write_exec(
            &exits_after_unmount,
            "#!/bin/sh\nfor mp; do :; done\nmkdir -p \"$mp\"\ntouch \"$mp/.mounted\"\nwhile [ -f \"$mp/.mounted\" ]; do sleep 0.005; done\n",
        );
        let running = start_rclone_mount(
            &mounts_root,
            "backoff",
            "Backoff",
            &exits_after_unmount,
            None,
            ready_when_marker_exists,
            &cancel,
        )
        .unwrap();
        let mp = running.record.mountpoint.clone();
        let start = Instant::now();
        finish_unmount_running(&mp, running, fake_unmount).unwrap();
        assert!(start.elapsed() < Duration::from_millis(45));
        assert!(!mp.exists());
    }
}
