use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{ChildStderr, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;

use crate::nearby::{TransferProgress, clean_display_text, find_program};

const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_DROPBOX_JSON_BYTES: u64 = 64 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(80);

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
    dirs::home_dir().map(|h| h.join(".config/rclone/rclone.conf"))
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
    let Some(home) = dirs::home_dir() else {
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

#[derive(Clone, Debug)]
pub struct RcloneClient {
    pub binary: Option<PathBuf>,
    pub config_path: Option<PathBuf>,
}

impl Default for RcloneClient {
    fn default() -> Self {
        Self {
            binary: find_program("rclone"),
            config_path: default_config_path(),
        }
    }
}

impl RcloneClient {
    pub fn is_installed(&self) -> bool {
        self.binary.as_ref().is_some_and(|p| p.is_file())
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

            let mut cmd = Command::new(bin);
            for (key, _) in std::env::vars_os() {
                if key
                    .to_str()
                    .is_some_and(|k| k.starts_with("RCLONE_") && k != "RCLONE_CONFIG")
                {
                    cmd.env_remove(key);
                }
            }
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
                    Ok(None) => std::thread::sleep(POLL_INTERVAL),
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
    use std::os::unix::fs::PermissionsExt;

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
        fs::write(
            &fake_bin,
            format!("#!/bin/sh\necho \"$@\" >> \"{}\"\n", log.display()),
        )
        .unwrap();
        fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o755)).unwrap();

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
        fs::write(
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
        )
        .unwrap();
        fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o755)).unwrap();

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
}
