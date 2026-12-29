use std::fs;
use std::io::{BufRead, BufReader};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::process::{Pid, PidfdFlags, pidfd_open};
use serde::Deserialize;

use crate::nearby::{TransferProgress, clean_display_text};
use crate::xdg::which;

const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_DROPBOX_JSON_BYTES: u64 = 64 * 1024;
const POLL_MIN: Duration = Duration::from_millis(1);
const POLL_MAX: Duration = Duration::from_millis(10);

const REMOVE_RCLONE: &str = "RCLONE_";
const SIGN_IN_WAIT: Duration = Duration::from_secs(300);
const FUSE_RCLONE: &str = "fuse.rclone";
const SHARED_SETTINGS: [&str; 2] = ["RCLONE_CONFIG", "RCLONE_CACHE_DIR"];

fn next_poll(current: Duration) -> Duration {
    (current * 2).min(POLL_MAX)
}

fn to_timespec(duration: Duration) -> Timespec {
    Timespec {
        tv_sec: duration.as_secs() as i64,
        tv_nsec: duration.subsec_nanos() as i64,
    }
}

fn open_pidfd(child: &Child) -> Option<OwnedFd> {
    pidfd_open(Pid::from_child(child), PidfdFlags::empty()).ok()
}

fn wait_child_step(pidfd: Option<&OwnedFd>, delay: &mut Duration) {
    if let Some(fd) = pidfd {
        let ts = to_timespec(POLL_MAX);
        let mut fds = [PollFd::new(fd, PollFlags::IN)];
        if !matches!(poll(&mut fds, Some(&ts)), Err(Errno::INTR)) {
            return;
        }
        return;
    }
    std::thread::sleep(*delay);
    *delay = next_poll(*delay);
}

pub(crate) fn clean_command(binary: &Path) -> Command {
    let mut command = Command::new(binary);
    for (key, _) in std::env::vars_os() {
        if key
            .to_str()
            .is_some_and(|k| k.starts_with(REMOVE_RCLONE) && !SHARED_SETTINGS.contains(&k))
        {
            command.env_remove(key);
        }
    }
    command
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloudRemote {
    pub name: String,
    pub backend: String,
    pub provider_label: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DropboxFolder {
    pub label: String,
    pub path: PathBuf,
}

pub fn default_config_path() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("RCLONE_CONFIG")
        && !explicit.trim().is_empty()
    {
        return Some(PathBuf::from(explicit));
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return Some(PathBuf::from(xdg).join("rclone/rclone.conf"));
    }
    crate::xdg::home_dir().map(|h| h.join(".config/rclone/rclone.conf"))
}

pub fn discover_remotes() -> Vec<CloudRemote> {
    let Some(path) = default_config_path() else {
        return Vec::new();
    };
    discover_remotes_at(&path)
}

pub fn discover_remotes_at(path: &Path) -> Vec<CloudRemote> {
    let Ok(meta) = fs::metadata(path) else {
        return Vec::new();
    };
    if !meta.is_file() || meta.len() > MAX_CONFIG_BYTES {
        return Vec::new();
    }
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    parse_rclone_conf(&text)
}

pub fn parse_rclone_conf(text: &str) -> Vec<CloudRemote> {
    let mut remotes = Vec::new();
    let mut current_name: Option<String> = None;
    let mut current_backend: Option<String> = None;

    let flush =
        |name: &mut Option<String>, backend: &mut Option<String>, out: &mut Vec<CloudRemote>| {
            if let Some(remote_name) = name.take() {
                let kind = backend.take().unwrap_or_default();
                if !remote_name.is_empty() && !kind.is_empty() {
                    out.push(CloudRemote {
                        name: remote_name,
                        provider_label: backend_label(&kind).to_string(),
                        backend: kind,
                    });
                }
            } else {
                backend.take();
            }
        };

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(section) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            flush(&mut current_name, &mut current_backend, &mut remotes);
            let cleaned = clean_display_text(section);
            if !cleaned.is_empty()
                && !cleaned.starts_with('-')
                && !cleaned.contains(['/', '\\', ':'])
            {
                current_name = Some(cleaned);
            }
            continue;
        }
        if current_name.is_some()
            && let Some((key, value)) = line.split_once('=')
            && key.trim().eq_ignore_ascii_case("type")
        {
            let kind = clean_display_text(value).to_ascii_lowercase();
            if !kind.is_empty() {
                current_backend = Some(kind);
            }
        }
    }
    flush(&mut current_name, &mut current_backend, &mut remotes);
    remotes.sort_by_key(|a| a.name.to_lowercase());
    remotes
}

pub fn backend_label(backend: &str) -> &'static str {
    match backend.to_ascii_lowercase().as_str() {
        "drive" => "Google Drive",
        "onedrive" => "OneDrive",
        "dropbox" => "Dropbox",
        "protondrive" => "Proton Drive",
        "box" => "Box",
        "s3" => "Amazon S3",
        "b2" => "Backblaze B2",
        "gcs" => "Google Cloud Storage",
        "mega" => "MEGA",
        "pcloud" => "pCloud",
        "nextcloud" => "Nextcloud",
        "webdav" => "WebDAV",
        "sftp" => "SFTP",
        "smb" => "SMB",
        "ftp" => "FTP",
        "iclouddrive" => "iCloud Drive",
        "crypt" => "Encrypted Drive",
        _ => "Cloud Drive",
    }
}

#[derive(Deserialize)]
struct DropboxInfoFile {
    personal: Option<DropboxAccount>,
    business: Option<DropboxAccount>,
}

#[derive(Deserialize)]
struct DropboxAccount {
    path: Option<String>,
}

pub fn discover_dropbox_folders() -> Vec<DropboxFolder> {
    let Some(home) = crate::xdg::home_dir() else {
        return Vec::new();
    };
    discover_dropbox_folders_at(&home.join(".dropbox/info.json"))
}

pub fn discover_dropbox_folders_at(info_path: &Path) -> Vec<DropboxFolder> {
    let Ok(meta) = fs::symlink_metadata(info_path) else {
        return Vec::new();
    };
    if !meta.is_file() || meta.len() > MAX_DROPBOX_JSON_BYTES {
        return Vec::new();
    }
    let Ok(bytes) = fs::read(info_path) else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_slice::<DropboxInfoFile>(&bytes) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (label, account) in [
        ("Dropbox", parsed.personal),
        ("Dropbox (Work)", parsed.business),
    ] {
        if let Some(raw_path) = account.and_then(|a| a.path) {
            let path = PathBuf::from(raw_path);
            if path.is_dir() && !out.iter().any(|d: &DropboxFolder| d.path == path) {
                out.push(DropboxFolder {
                    label: label.to_string(),
                    path,
                });
            }
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct RemoteName {
    pub path: String,
    pub name: String,
    pub size: i64,
    #[serde(default)]
    pub mod_time: String,
    pub is_dir: bool,
}

impl RemoteName {
    pub fn modified(&self) -> Option<std::time::SystemTime> {
        chrono::DateTime::parse_from_rfc3339(&self.mod_time)
            .ok()
            .map(Into::into)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountedDrive {
    pub address: String,
}

pub fn drive_holding(folder: &Path) -> Option<MountedDrive> {
    let mounts = crate::mounts::MountSnapshot::read().ok()?.network_mounts();
    let known: Vec<String> = discover_remotes().into_iter().map(|r| r.name).collect();
    mounted_drive_in(&mounts, &known, folder)
}

fn mounted_drive_in(
    mounts: &[crate::mounts::NetworkMount],
    known: &[String],
    folder: &Path,
) -> Option<MountedDrive> {
    let mount = mounts
        .iter()
        .filter(|mount| folder.starts_with(&mount.mountpoint))
        .max_by_key(|mount| mount.mountpoint.as_os_str().len())
        .filter(|mount| mount.fstype == FUSE_RCLONE)?;
    let (name, inner) = mount.source.split_once(':')?;
    if !known.iter().any(|remote| remote == name) {
        return None;
    }
    let below = folder.strip_prefix(&mount.mountpoint).ok()?.to_str()?;
    let inner = inner.trim_end_matches('/');
    let address = match (inner, below) {
        ("", _) => format!("{name}:{below}"),
        (_, "") => format!("{name}:{inner}"),
        _ => format!("{name}:{inner}/{below}"),
    };
    Some(MountedDrive { address })
}

#[derive(Clone, Debug)]
pub struct RcloneClient {
    pub binary: Option<PathBuf>,
    pub config_path: Option<PathBuf>,
}

impl Default for RcloneClient {
    fn default() -> Self {
        Self {
            binary: which("rclone"),
            config_path: default_config_path(),
        }
    }
}

impl RcloneClient {
    pub fn is_installed(&self) -> bool {
        self.binary.as_ref().is_some_and(|p| p.is_file())
    }

    fn command(&self) -> Result<Command, String> {
        let binary = self
            .binary
            .as_ref()
            .ok_or_else(|| "rclone is not installed.".to_string())?;
        let mut command = clean_command(binary);
        if let Some(config) = &self.config_path {
            command.arg("--config").arg(config);
        }
        command.stdin(Stdio::null());
        Ok(command)
    }

    pub fn sign_in(&self, backend: &str, cancel: &AtomicBool) -> Result<String, String> {
        let taken = self
            .config_path
            .as_deref()
            .map(discover_remotes_at)
            .unwrap_or_default();
        let base = backend_label(backend);
        let name = (1..)
            .map(|n| {
                if n == 1 {
                    base.to_string()
                } else {
                    format!("{base} {n}")
                }
            })
            .find(|name| !taken.iter().any(|remote| &remote.name == name))
            .unwrap_or_else(|| base.to_string());
        let mut child = self
            .command()?
            .args(["config", "create", &name, backend])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Could not start rclone: {e}"))?;
        let errors = child.stderr.take().map(drain_rclone_stderr);
        let pidfd = open_pidfd(&child);
        let mut delay = POLL_MIN;
        let deadline = Instant::now() + SIGN_IN_WAIT;
        let failure = loop {
            if cancel.load(Ordering::Acquire) {
                break "Sign-in cancelled.".to_string();
            }
            if Instant::now() >= deadline {
                break "Sign-in took too long.".to_string();
            }
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(name),
                Ok(Some(_)) => {
                    break errors
                        .and_then(|(handle, last)| {
                            let _ = handle.join();
                            last.lock().ok().map(|line| line.clone())
                        })
                        .filter(|line| !line.is_empty())
                        .unwrap_or_else(|| format!("Could not sign in to {base}."));
                }
                Ok(None) => wait_child_step(pidfd.as_ref(), &mut delay),
                Err(e) => break format!("rclone failed: {e}"),
            }
        };
        let _ = child.kill();
        let _ = child.wait();
        if let Ok(mut forget) = self.command() {
            let _ = forget
                .args(["config", "delete", &name])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        Err(failure)
    }

    pub fn list_names(
        &self,
        drive: &MountedDrive,
        cancel: &AtomicBool,
        mut each: impl FnMut(RemoteName) -> bool,
    ) -> Result<(), String> {
        let mut child = self
            .command()?
            .env("RCLONE_ONEDRIVE_DELTA", "true")
            .args([
                "lsjson",
                "--recursive",
                "--fast-list",
                "--no-mimetype",
                "--",
            ])
            .arg(&drive.address)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Could not start rclone: {e}"))?;
        let errors = child.stderr.take().map(drain_rclone_stderr);
        let Some(out) = child.stdout.take() else {
            return Err("Could not read from rclone.".into());
        };
        let done = (Mutex::new(false), Condvar::new());
        let child = Mutex::new(child);
        let kill = || {
            if let Ok(mut child) = child.lock() {
                let _ = child.kill();
            }
        };
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let (lock, wake) = &done;
                let mut delay = POLL_MIN;
                let mut guard = match lock.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                while !*guard {
                    if cancel.load(Ordering::Acquire) {
                        kill();
                        return;
                    }
                    let (next_guard, _) = match wake.wait_timeout(guard, delay) {
                        Ok(res) => res,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    guard = next_guard;
                    delay = next_poll(delay);
                }
            });
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                let line = line.trim_end_matches(',');
                if let Ok(found) = serde_json::from_str::<RemoteName>(line)
                    && !each(found)
                {
                    kill();
                    break;
                }
            }
            let (lock, wake) = &done;
            let mut guard = match lock.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            *guard = true;
            wake.notify_all();
        });
        let ended = child
            .into_inner()
            .map_err(|_| "rclone stopped.".to_string())
            .and_then(|mut child| child.wait().map_err(|e| format!("rclone failed: {e}")))?;
        let was_stopped = std::os::unix::process::ExitStatusExt::signal(&ended).is_some();
        if ended.success() || was_stopped || cancel.load(Ordering::Acquire) {
            return Ok(());
        }
        Err(errors
            .and_then(|(handle, last)| {
                let _ = handle.join();
                last.lock().ok().map(|line| line.clone())
            })
            .filter(|line| !line.is_empty())
            .unwrap_or_else(|| "Could not search this drive.".into()))
    }

    pub fn send_files(
        &self,
        remote: &str,
        paths: &[PathBuf],
        cancel: &AtomicBool,
        mut on_progress: impl FnMut(&TransferProgress),
    ) -> Result<u64, String> {
        let bin = self.binary.as_ref().ok_or_else(|| {
            "rclone is not installed. Install rclone to use online drives.".to_string()
        })?;
        if paths.is_empty() {
            return Err("Select at least one file or folder to upload.".into());
        }
        if remote.is_empty()
            || remote.starts_with('-')
            || remote
                .chars()
                .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':'))
        {
            return Err("Remote name contains invalid characters.".into());
        }
        let total_items = paths.len() as u64;
        let mut total_bytes = 0u64;
        for path in paths {
            if let Ok(meta) = fs::metadata(path)
                && meta.is_file()
            {
                total_bytes = total_bytes.saturating_add(meta.len());
            }
        }
        let mut done_items = 0u64;
        let mut done_bytes = 0u64;

        for path in paths {
            if cancel.load(Ordering::Acquire) {
                return Err("Upload cancelled.".into());
            }
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "item".into());
            let is_dir = path.is_dir();
            let file_size = fs::metadata(path)
                .ok()
                .filter(|m| m.is_file())
                .map_or(0, |m| m.len());

            on_progress(&TransferProgress {
                done_bytes,
                total_bytes,
                done_items,
                total_items,
                current: name.clone(),
                phase: "Uploading".into(),
            });

            let mut cmd = clean_command(bin);
            if is_dir {
                cmd.arg("copy");
            } else {
                cmd.arg("copyto");
            }
            if let Some(cfg) = &self.config_path {
                cmd.arg("--config").arg(cfg);
            }
            cmd.arg("--")
                .arg(path)
                .arg(format!("{remote}:{name}"))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped());

            let mut child = cmd
                .spawn()
                .map_err(|e| format!("Could not start rclone: {e}"))?;
            let stderr_slot = child.stderr.take().map(drain_rclone_stderr);
            let pidfd = open_pidfd(&child);
            let mut delay = POLL_MIN;
            loop {
                if cancel.load(Ordering::Acquire) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("Upload cancelled.".into());
                }
                match child.try_wait() {
                    Ok(Some(status)) => {
                        if !status.success() {
                            let detail = stderr_slot
                                .and_then(|(handle, last)| {
                                    let _ = handle.join();
                                    last.lock().ok().map(|g| g.clone())
                                })
                                .unwrap_or_default();
                            return Err(if detail.is_empty() {
                                format!("Could not upload {name} to {remote}.")
                            } else {
                                detail
                            });
                        }
                        if let Some((handle, _)) = stderr_slot {
                            let _ = handle.join();
                        }
                        break;
                    }
                    Ok(None) => wait_child_step(pidfd.as_ref(), &mut delay),
                    Err(e) => return Err(format!("rclone failed: {e}")),
                }
            }
            done_items = done_items.saturating_add(1);
            done_bytes = done_bytes.saturating_add(file_size);
            on_progress(&TransferProgress {
                done_bytes,
                total_bytes,
                done_items,
                total_items,
                current: name,
                phase: "Uploading".into(),
            });
        }

        on_progress(&TransferProgress {
            done_bytes,
            total_bytes,
            done_items,
            total_items,
            current: String::new(),
            phase: "Uploaded".into(),
        });
        Ok(done_items)
    }
}

fn drain_rclone_stderr(stderr: ChildStderr) -> (std::thread::JoinHandle<()>, Arc<Mutex<String>>) {
    let last_line = Arc::new(Mutex::new(String::new()));
    let slot = last_line.clone();
    let handle = std::thread::spawn(move || {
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
    (handle, last_line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scripts::write_exec;

    #[test]
    fn parses_rclone_conf_without_spawning_and_reads_dropbox_info() {
        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("rclone.conf");
        fs::write(
            &conf,
            "# user remotes\n\
             [work-drive]\n\
             type = drive\n\
             token = secret-never-exposed\n\n\
             [OneDrive]\n\
             type = onedrive\n\n\
             [incomplete]\n\
             scope = full\n",
        )
        .unwrap();

        let remotes = discover_remotes_at(&conf);
        assert_eq!(remotes.len(), 2);
        assert_eq!(remotes[0].name, "OneDrive");
        assert_eq!(remotes[0].provider_label, "OneDrive");
        assert_eq!(remotes[1].name, "work-drive");
        assert_eq!(remotes[1].provider_label, "Google Drive");

        let dropbox_dir = dir.path().join("Dropbox");
        fs::create_dir(&dropbox_dir).unwrap();
        let info = dir.path().join("info.json");
        fs::write(
            &info,
            serde_json::json!({
                "personal": { "path": dropbox_dir.to_string_lossy() },
                "business": { "path": dir.path().join("missing").to_string_lossy() }
            })
            .to_string(),
        )
        .unwrap();

        let folders = discover_dropbox_folders_at(&info);
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].label, "Dropbox");
        assert_eq!(folders[0].path, dropbox_dir);
    }

    #[test]
    fn rclone_send_reports_missing_binary_and_runs_fake_upload() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("report.pdf");
        fs::write(&file, b"pdf-bytes").unwrap();
        let cancel = AtomicBool::new(false);

        let missing = RcloneClient {
            binary: None,
            config_path: None,
        };
        let err = missing
            .send_files("gdrive", std::slice::from_ref(&file), &cancel, |_| {})
            .unwrap_err();
        assert!(err.contains("rclone is not installed"));

        let log = dir.path().join("rclone.log");
        let fake_bin = dir.path().join("fake-rclone");
        write_exec(
            &fake_bin,
            &format!("#!/bin/sh\necho \"$@\" >> \"{}\"\n", log.display()),
        );

        let client = RcloneClient {
            binary: Some(fake_bin),
            config_path: Some(dir.path().join("rclone.conf")),
        };
        let count = client
            .send_files("gdrive", std::slice::from_ref(&file), &cancel, |_| {})
            .unwrap();
        assert_eq!(count, 1);
        let logged = fs::read_to_string(&log).unwrap();
        assert!(logged.contains("copyto"), "{logged}");
        assert!(logged.contains("gdrive:report.pdf"), "{logged}");
    }

    #[test]
    fn rclone_send_drains_large_stderr_and_reports_partial_progress() {
        let dir = tempfile::tempdir().unwrap();
        let f1 = dir.path().join("ok.txt");
        let f2 = dir.path().join("fail.txt");
        fs::write(&f1, b"one").unwrap();
        fs::write(&f2, b"two").unwrap();
        let fake_bin = dir.path().join("fake-rclone-partial");
        write_exec(
            &fake_bin,
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *fail.txt*)\n\
                 echo 'remote quota exceeded' >&2\n\
                 exit 1\n\
                 ;;\n\
               *)\n\
                 i=0\n\
                 while [ \"$i\" -lt 2048 ]; do\n\
                   printf '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde\\n' >&2\n\
                   i=$((i + 1))\n\
                 done\n\
                 exit 0\n\
                 ;;\n\
             esac\n",
        );

        let client = RcloneClient {
            binary: Some(fake_bin),
            config_path: None,
        };
        let cancel = AtomicBool::new(false);
        let mut last_done = 0u64;
        let err = client
            .send_files("gdrive", &[f1, f2], &cancel, |p| last_done = p.done_items)
            .unwrap_err();
        assert!(err.contains("remote quota exceeded"), "{err}");
        assert_eq!(last_done, 1);
    }

    fn fake_rclone(dir: &Path, script: &str) -> RcloneClient {
        let binary = dir.join("rclone");
        write_exec(&binary, &format!("#!/bin/sh\n{script}"));
        RcloneClient {
            binary: Some(binary),
            config_path: Some(dir.join("rclone.conf")),
        }
    }

    #[test]
    fn a_folder_inside_a_mounted_drive_is_asked_for_by_its_remote_address() {
        let mount = |mountpoint: &str, fstype: &str, source: &str| crate::mounts::NetworkMount {
            label: String::new(),
            mountpoint: mountpoint.into(),
            fstype: fstype.into(),
            source: source.into(),
            is_fuse: true,
        };
        let mounts = [
            mount("/m/work", FUSE_RCLONE, "work:"),
            mount("/m/part", FUSE_RCLONE, "work:Team/Shared"),
            mount("/m/box", "fuse.sshfs", "me@box:/"),
            mount("/m/gone", FUSE_RCLONE, "gone:"),
        ];
        let known = ["work".to_string()];
        let at = |folder: &str| {
            mounted_drive_in(&mounts, &known, Path::new(folder)).map(|drive| drive.address)
        };
        assert_eq!(at("/m/work").as_deref(), Some("work:"));
        assert_eq!(at("/m/work/a/b").as_deref(), Some("work:a/b"));
        assert_eq!(at("/m/part").as_deref(), Some("work:Team/Shared"));
        assert_eq!(at("/m/part/x").as_deref(), Some("work:Team/Shared/x"));
        assert_eq!(at("/m/box/x"), None);
        assert_eq!(at("/m/gone/x"), None);
        assert_eq!(at("/home/me"), None);
    }

    #[test]
    fn a_failed_sign_in_leaves_no_half_made_drive() {
        let dir = tempfile::tempdir().unwrap();
        let client = fake_rclone(
            dir.path(),
            "echo \"$@\" >> \"${0%/*}/calls\"\n\
             [ \"$4\" = create ] && { echo 'access denied' >&2; exit 1; }\nexit 0\n",
        );
        fs::write(
            dir.path().join("rclone.conf"),
            "[Google Drive]\ntype = drive\n",
        )
        .unwrap();
        let error = client
            .sign_in("drive", &AtomicBool::new(false))
            .unwrap_err();
        assert_eq!(error, "access denied");
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        assert!(calls.contains("config create Google Drive 2 drive"));
        assert!(calls.contains("config delete Google Drive 2"));
    }

    #[test]
    fn a_cancelled_listing_stops_a_drive_that_never_answers() {
        let dir = tempfile::tempdir().unwrap();
        let client = fake_rclone(
            dir.path(),
            "echo '{\"Path\":\"a\",\"Name\":\"a\",\"Size\":1,\"IsDir\":false},'\nexec sleep infinity\n",
        );
        let cancel = AtomicBool::new(false);
        let drive = MountedDrive {
            address: "work:".into(),
        };
        client
            .list_names(&drive, &cancel, |_| {
                cancel.store(true, Ordering::Release);
                true
            })
            .unwrap();
        assert!(cancel.load(Ordering::Acquire));
    }

    #[test]
    fn fast_exit_and_fast_cancel_avoid_long_poll_stalls() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = Vec::new();
        for i in 0..10 {
            let p = dir.path().join(format!("fast_{i}.txt"));
            fs::write(&p, b"ok").unwrap();
            paths.push(p);
        }
        let fast_client = fake_rclone(dir.path(), "exit 0\n");
        let cancel = AtomicBool::new(false);
        let send_started = Instant::now();
        let count = fast_client
            .send_files("gdrive", &paths, &cancel, |_| {})
            .unwrap();
        let send_elapsed = send_started.elapsed();
        assert_eq!(count, 10);
        assert!(
            send_elapsed < Duration::from_millis(400),
            "10 fast uploads took {send_elapsed:?}"
        );

        let hang_dir = tempfile::tempdir().unwrap();
        let hang_client = fake_rclone(
            hang_dir.path(),
            "echo '{\"Path\":\"a\",\"Name\":\"a\",\"Size\":1,\"IsDir\":false},'\nexec sleep 60\n",
        );
        let drive = MountedDrive {
            address: "work:".into(),
        };
        let list_cancel = AtomicBool::new(false);
        let mut triggered_at = None;
        hang_client
            .list_names(&drive, &list_cancel, |_| {
                triggered_at = Some(Instant::now());
                list_cancel.store(true, Ordering::Release);
                true
            })
            .unwrap();
        let cancel_elapsed = triggered_at.unwrap().elapsed();
        assert!(
            cancel_elapsed < Duration::from_millis(20),
            "list_names cancel took {cancel_elapsed:?}"
        );
    }
}
