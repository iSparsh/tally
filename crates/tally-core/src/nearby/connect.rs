use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, percent_encode};

use crate::nearby::{clean_display_text, find_program};

const MOUNT_POLL_INTERVAL: Duration = Duration::from_millis(120);
const MOUNT_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_SLUG_LEN: usize = 48;
const TALLY_MOUNTS_SUBDIR: &str = "tally/mounts";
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
        if let Some((scheme, rest)) = trimmed.split_once("://") {
            let (protocol, use_tls) = match scheme.to_ascii_lowercase().as_str() {
                "sftp" | "ssh" => (ServerProtocol::Sftp, true),
                "smb" | "cifs" => (ServerProtocol::Smb, false),
                "davs" | "webdavs" => (ServerProtocol::WebDav, true),
                "dav" | "webdav" => (ServerProtocol::WebDav, false),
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

        if let Some((left, path_part)) = trimmed.split_once(':')
            && !left.contains('/')
            && !left.is_empty()
            && (path_part.is_empty()
                || path_part.starts_with('/')
                || path_part.starts_with('~')
                || !path_part.chars().all(|c| c.is_ascii_digit()))
        {
            let (username, host) = match left.rsplit_once('@') {
                Some((user, host)) => (user.to_string(), host.to_string()),
                None => (String::new(), left.to_string()),
            };
            if !is_valid_host(&host) {
                return None;
            }
            return Some(Self {
                protocol: ServerProtocol::Sftp,
                host,
                port: None,
                path: path_part.to_string(),
                username,
                use_tls: true,
                use_sshfs: false,
                display_name: String::new(),
                save_bookmark: false,
            });
        }

        None
    }

    pub fn to_uri(&self) -> Result<String, String> {
        let host = self.host.trim();
        if host.is_empty() {
            return Err("Enter a server address.".into());
        }
        if !is_valid_host(host) {
            return Err("Server address contains invalid characters.".into());
        }
        let scheme = self.protocol.scheme(self.use_tls);
        let mut out = format!("{scheme}://");
        let user = self.username.trim();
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
        if let Some(port) = self.port
            && port != 0
            && port != self.protocol.default_port()
        {
            out.push(':');
            out.push_str(&port.to_string());
        }
        let raw_path = self.path.trim();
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
        let custom = clean_display_text(&self.display_name);
        if !custom.is_empty() {
            return custom;
        }
        let host = clean_display_text(&self.host);
        if self.protocol == ServerProtocol::Smb {
            let share = self.path.trim().trim_matches('/');
            if let Some(first) = share.split('/').next().filter(|s| !s.is_empty()) {
                return format!("{first} on {host}");
            }
        }
        if host.is_empty() {
            self.protocol.label().to_string()
        } else {
            host
        }
    }

    pub fn sshfs_target(&self) -> Result<String, String> {
        let host = self.host.trim();
        if host.is_empty() || !is_valid_host(host) {
            return Err("Enter a valid server address.".into());
        }
        let user = self.username.trim();
        let path = self.path.trim();
        let prefix = if user.is_empty() {
            host.to_string()
        } else {
            format!("{user}@{host}")
        };
        Ok(format!("{prefix}:{path}"))
    }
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
        && !host.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '@' | '?' | '#')
        })
}

pub fn sshfs_available() -> bool {
    find_program("sshfs").is_some()
}

pub fn fusermount_available() -> bool {
    find_program("fusermount3").is_some() || find_program("fusermount").is_some()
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
        let slug = slug_for("cloud", remote);
        let mountpoint = self.prepare_mountpoint(&slug)?;

        let mut cmd = Command::new(rclone_bin);
        for (key, _) in std::env::vars_os() {
            if key
                .to_str()
                .is_some_and(|k| k.starts_with("RCLONE_") && k != "RCLONE_CONFIG")
            {
                cmd.env_remove(key);
            }
        }
        cmd.arg("mount")
            .arg(format!("{remote}:"))
            .arg(&mountpoint)
            .arg("--vfs-cache-mode")
            .arg("full")
            .arg("--dir-cache-time")
            .arg("30s")
            .arg("--poll-interval")
            .arg("15s")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if let Some(cfg) = config_path {
            cmd.arg("--config").arg(cfg);
        }

        let child = cmd
            .spawn()
            .map_err(|e| format!("Could not start rclone mount: {e}"))?;
        self.wait_for_mount(
            child,
            mountpoint.clone(),
            ManagedMount {
                id: format!("rclone:{remote}"),
                label: clean_display_text(label),
                mountpoint,
                kind: ManagedKind::Rclone {
                    remote: remote.to_string(),
                },
            },
            cancel,
        )
    }

    pub fn mount_sshfs(
        &mut self,
        spec: &ConnectSpec,
        sshfs_bin: &Path,
        cancel: &AtomicBool,
    ) -> Result<PathBuf, String> {
        let target = spec.sshfs_target()?;
        if let Some(existing) = self.entries.iter().find_map(|m| match &m.kind {
            ManagedKind::Sshfs { target: t } if *t == target => Some(m.mountpoint.clone()),
            _ => None,
        }) && (self.mount_check)(&existing)
        {
            return Ok(existing);
        }
        let slug = slug_for("sshfs", &spec.effective_label());
        let mountpoint = self.prepare_mountpoint(&slug)?;

        let mut cmd = Command::new(sshfs_bin);
        cmd.arg("-f")
            .arg("-o")
            .arg("reconnect,ServerAliveInterval=15,ServerAliveCountMax=3,BatchMode=yes")
            .arg(&target)
            .arg(&mountpoint)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if let Some(port) = spec.port
            && port != 0
            && port != ServerProtocol::Sftp.default_port()
        {
            cmd.arg("-p").arg(port.to_string());
        }

        let child = cmd
            .spawn()
            .map_err(|e| format!("Could not start sshfs: {e}"))?;
        self.wait_for_mount(
            child,
            mountpoint.clone(),
            ManagedMount {
                id: format!("sshfs:{target}"),
                label: spec.effective_label(),
                mountpoint,
                kind: ManagedKind::Sshfs { target },
            },
            cancel,
        )
    }

    pub fn unmount(&mut self, mountpoint: &Path) -> Result<(), String> {
        if !self.is_managed(mountpoint) {
            return Err("Mount is not managed by Tally.".into());
        }
        let unmount_result = (self.unmount_fn)(mountpoint);
        if let Some(mut child) = self.children.remove(mountpoint) {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
        if unmount_result.is_ok() {
            self.entries.retain(|m| m.mountpoint != mountpoint);
            let _ = fs::remove_dir(mountpoint);
        }
        unmount_result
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

    fn prepare_mountpoint(&self, slug: &str) -> Result<PathBuf, String> {
        fs::create_dir_all(&self.base_dir)
            .map_err(|e| format!("Could not create mount folder: {e}"))?;
        let mountpoint = self.base_dir.join(slug);
        fs::create_dir_all(&mountpoint).map_err(|e| format!("Could not create mountpoint: {e}"))?;
        Ok(mountpoint)
    }

    fn wait_for_mount(
        &mut self,
        mut child: Child,
        mountpoint: PathBuf,
        record: ManagedMount,
        cancel: &AtomicBool,
    ) -> Result<PathBuf, String> {
        let deadline = Instant::now() + MOUNT_TIMEOUT;
        while Instant::now() < deadline {
            if cancel.load(Ordering::Acquire) {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_dir(&mountpoint);
                return Err("Mount cancelled.".into());
            }
            if (self.mount_check)(&mountpoint) {
                self.entries.retain(|m| m.mountpoint != mountpoint);
                self.entries.push(record);
                self.children.insert(mountpoint.clone(), child);
                return Ok(mountpoint);
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    let stderr = read_child_stderr(&mut child);
                    let _ = fs::remove_dir(&mountpoint);
                    return Err(if stderr.is_empty() {
                        format!("Mount exited with status {status}.")
                    } else {
                        stderr
                    });
                }
                Ok(None) => std::thread::sleep(MOUNT_POLL_INTERVAL),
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
}

fn read_child_stderr(child: &mut Child) -> String {
    use std::io::Read;
    let Some(mut stderr) = child.stderr.take() else {
        return String::new();
    };
    let mut buf = String::new();
    let _ = stderr.read_to_string(&mut buf);
    clean_display_text(buf.lines().last().unwrap_or(""))
}

fn default_unmount_fuse(path: &Path) -> Result<(), String> {
    crate::mounts::unmount_fuse(path).map_err(|e| e.to_string())
}

fn is_mountpoint_in_proc(mountpoint: &Path) -> bool {
    let Ok(snapshot) = crate::mounts::MountSnapshot::read() else {
        return false;
    };
    snapshot
        .network_mounts()
        .iter()
        .any(|m| m.mountpoint == mountpoint)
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
    use std::os::unix::fs::PermissionsExt;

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
        fs::write(
            &fake_rclone,
            "#!/bin/sh\nmkdir -p \"$3\"\ntouch \"$3/.mounted\"\nwhile [ -f \"$3/.mounted\" ]; do sleep 0.05; done\n",
        )
        .unwrap();
        fs::set_permissions(&fake_rclone, fs::Permissions::from_mode(0o755)).unwrap();

        let fake_fail = dir.path().join("fake-fail");
        fs::write(&fake_fail, "#!/bin/sh\necho 'auth expired' >&2\nexit 1\n").unwrap();
        fs::set_permissions(&fake_fail, fs::Permissions::from_mode(0o755)).unwrap();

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
}
