use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{self, BufReader};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::nearby::{
    TransferProgress, clean_display_text, current_username, find_program, http, sanitize_flat_name,
    unique_wire_name, write_stream_atomically,
};
use crate::plugins::TailnetProtocol;

const DEFAULT_SOCKETS: [&str; 2] = [
    "/run/tailscale/tailscaled.sock",
    "/var/run/tailscale/tailscaled.sock",
];
const ENV_SOCKET: &str = "TALLY_TAILSCALE_SOCK";
const LOCALAPI_HOST: &str = "local-tailscaled.sock";
const FILE_SHARING_CAP: &str = "https://tailscale.com/cap/file-sharing";
const MULLVAD_SUFFIX: &str = ".mullvad.ts.net";
const STATUS_TIMEOUT: Duration = Duration::from_secs(5);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_JSON_BYTES: usize = 8 * 1024 * 1024;
const MAX_PEERS: usize = 512;
const MAX_REPLY_BYTES: usize = 64 * 1024;
const SIGN_IN_WAIT: Duration = Duration::from_secs(15);
const SIGN_IN_POLL: Duration = Duration::from_millis(300);
const DAEMON_WAIT: Duration = Duration::from_secs(5);
const SERVICE: &str = "tailscaled";
const START_COMMAND: &str = "sudo systemctl enable --now tailscaled";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TailscalePeer {
    pub id: String,
    pub label: String,
    pub host: String,
    pub ipv4: String,
    pub ipv6: String,
    pub os: String,
    pub online: bool,
    pub is_mobile: bool,
    pub is_own_device: bool,
    pub can_taildrop: bool,
    pub no_file_sharing_reason: String,
}

impl TailscalePeer {
    pub fn browse_uri(&self, protocol: TailnetProtocol, user: &str) -> Option<String> {
        if self.is_mobile || self.host.is_empty() {
            return None;
        }
        let smb = match protocol {
            TailnetProtocol::Auto => self.os.eq_ignore_ascii_case("windows"),
            TailnetProtocol::Sftp => false,
            TailnetProtocol::Smb => true,
        };
        Some(if smb {
            format!("smb://{}/", self.host)
        } else if valid_login(user) {
            format!("sftp://{user}@{}/", self.host)
        } else {
            format!("sftp://{}/", self.host)
        })
    }

    pub fn address(&self) -> &str {
        if self.ipv4.is_empty() {
            &self.ipv6
        } else {
            &self.ipv4
        }
    }
}

pub fn valid_login(user: &str) -> bool {
    !user.is_empty()
        && !user.starts_with('-')
        && user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-+=".contains(&b))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitingFile {
    pub name: String,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TailscaleState {
    NotInstalled,
    DaemonStopped,
    SignedOut,
    Disconnected,
    NeedsPermission {
        command: String,
    },
    Ready {
        taildrop_enabled: bool,
        peers: Vec<TailscalePeer>,
    },
    Error(String),
}

impl TailscaleState {
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TailscaleError {
    NotInstalled,
    DaemonStopped,
    NeedsPermission { command: String },
    Cancelled,
    Message(String),
}

impl std::fmt::Display for TailscaleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInstalled => f.write_str("Tailscale is not installed."),
            Self::DaemonStopped => f.write_str("Tailscale is not running."),
            Self::NeedsPermission { command } => {
                write!(f, "Tailscale needs operator permission. Run: {command}")
            }
            Self::Cancelled => f.write_str("Transfer cancelled."),
            Self::Message(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for TailscaleError {}

#[derive(Clone, Debug)]
pub struct TailscaleClient {
    socket: Option<PathBuf>,
    binary_present: Option<bool>,
}

impl Default for TailscaleClient {
    fn default() -> Self {
        let socket = std::env::var_os(ENV_SOCKET)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                DEFAULT_SOCKETS
                    .iter()
                    .map(PathBuf::from)
                    .find(|p| p.exists())
            });
        Self {
            socket,
            binary_present: None,
        }
    }
}

impl TailscaleClient {
    pub fn with_socket(path: impl Into<PathBuf>) -> Self {
        Self {
            socket: Some(path.into()),
            binary_present: Some(true),
        }
    }

    pub fn operator_command() -> String {
        format!("sudo tailscale set --operator={}", current_username())
    }

    fn is_installed(&self) -> bool {
        self.binary_present
            .unwrap_or_else(|| find_program("tailscale").is_some())
    }

    fn connect(&self, timeout: Duration) -> Result<UnixStream, TailscaleError> {
        let Some(socket) = &self.socket else {
            return Err(if self.is_installed() {
                TailscaleError::DaemonStopped
            } else {
                TailscaleError::NotInstalled
            });
        };
        let stream = UnixStream::connect(socket).map_err(|err| match err.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
                if self.is_installed() {
                    TailscaleError::DaemonStopped
                } else {
                    TailscaleError::NotInstalled
                }
            }
            io::ErrorKind::PermissionDenied => TailscaleError::NeedsPermission {
                command: Self::operator_command(),
            },
            _ => TailscaleError::Message(format!("Could not reach Tailscale: {err}")),
        })?;
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        Ok(stream)
    }

    fn call(&self, method: &str, target: &str, body: &[u8]) -> Result<(), TailscaleError> {
        let failed =
            |e: io::Error| TailscaleError::Message(format!("Could not reach Tailscale: {e}"));
        let mut stream = self.connect(STATUS_TIMEOUT)?;
        let kind = (!body.is_empty()).then_some("application/json");
        http::write_request_bytes(&mut stream, method, target, LOCALAPI_HOST, kind, body)
            .map_err(failed)?;
        let mut reader = BufReader::new(stream);
        let head = http::read_response_head(&mut reader).map_err(failed)?;
        let reply = http::read_body_bytes(
            &mut reader,
            head.content_length,
            head.chunked,
            MAX_REPLY_BYTES,
        )
        .unwrap_or_default();
        if (200..300).contains(&head.status) {
            return Ok(());
        }
        let detail = extract_error(&reply);
        if matches!(head.status, 401 | 403) || is_permission_text(&detail) {
            return Err(TailscaleError::NeedsPermission {
                command: Self::operator_command(),
            });
        }
        Err(TailscaleError::Message(if detail.is_empty() {
            format!("Tailscale returned status {}.", head.status)
        } else {
            detail
        }))
    }

    pub fn set_connected(&self, on: bool) -> Result<(), TailscaleError> {
        let body = serde_json::json!({ "WantRunning": on, "WantRunningSet": true }).to_string();
        self.call("PATCH", "/localapi/v0/prefs", body.as_bytes())
    }

    pub fn sign_in(&self) -> Result<Option<String>, TailscaleError> {
        self.call("POST", "/localapi/v0/login-interactive", &[])?;
        let deadline = Instant::now() + SIGN_IN_WAIT;
        while Instant::now() < deadline {
            let raw = self.raw_status()?;
            if let Some(url) = raw
                .auth_url
                .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
            {
                return Ok(Some(url));
            }
            if raw.backend_state.as_deref() == Some("Running") {
                return Ok(None);
            }
            std::thread::sleep(SIGN_IN_POLL);
        }
        Err(TailscaleError::Message(
            "Tailscale did not give a sign-in page.".into(),
        ))
    }

    pub fn start_service(&self) -> Result<(), TailscaleError> {
        let refused = || TailscaleError::NeedsPermission {
            command: START_COMMAND.into(),
        };
        let started = std::process::Command::new("systemctl")
            .args(["start", SERVICE])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map_err(|_| refused())?;
        if !started.success() {
            return Err(refused());
        }
        let deadline = Instant::now() + DAEMON_WAIT;
        while Self::default().status() == TailscaleState::DaemonStopped {
            if Instant::now() >= deadline {
                return Err(TailscaleError::DaemonStopped);
            }
            std::thread::sleep(SIGN_IN_POLL);
        }
        Ok(())
    }

    fn raw_status(&self) -> Result<RawStatus, TailscaleError> {
        let failed =
            |e: io::Error| TailscaleError::Message(format!("Could not reach Tailscale: {e}"));
        let mut stream = self.connect(STATUS_TIMEOUT)?;
        http::write_request_bytes(
            &mut stream,
            "GET",
            "/localapi/v0/status",
            LOCALAPI_HOST,
            None,
            &[],
        )
        .map_err(failed)?;
        let mut reader = BufReader::new(stream);
        let head = http::read_response_head(&mut reader).map_err(failed)?;
        let body = http::read_body_bytes(
            &mut reader,
            head.content_length,
            head.chunked,
            MAX_JSON_BYTES,
        )
        .map_err(failed)?;
        serde_json::from_slice(&body)
            .map_err(|_| TailscaleError::Message("Could not read Tailscale status.".into()))
    }

    pub fn status(&self) -> TailscaleState {
        let mut stream = match self.connect(STATUS_TIMEOUT) {
            Ok(s) => s,
            Err(TailscaleError::NotInstalled) => return TailscaleState::NotInstalled,
            Err(TailscaleError::DaemonStopped) => return TailscaleState::DaemonStopped,
            Err(TailscaleError::NeedsPermission { command }) => {
                return TailscaleState::NeedsPermission { command };
            }
            Err(TailscaleError::Cancelled) => return TailscaleState::Error("Cancelled.".into()),
            Err(TailscaleError::Message(msg)) => return TailscaleState::Error(msg),
        };
        if let Err(err) = http::write_request_bytes(
            &mut stream,
            "GET",
            "/localapi/v0/status",
            LOCALAPI_HOST,
            None,
            &[],
        ) {
            return TailscaleState::Error(format!("Could not ask Tailscale for status: {err}"));
        }
        let mut reader = BufReader::new(stream);
        let head = match http::read_response_head(&mut reader) {
            Ok(head) => head,
            Err(err) => {
                return TailscaleState::Error(format!("Could not read Tailscale status: {err}"));
            }
        };
        let body = http::read_body_bytes(
            &mut reader,
            head.content_length,
            head.chunked,
            MAX_JSON_BYTES,
        )
        .unwrap_or_default();
        if head.status == 401 || head.status == 403 {
            return TailscaleState::NeedsPermission {
                command: Self::operator_command(),
            };
        }
        if head.status != 200 {
            let detail = extract_error(&body);
            return TailscaleState::Error(if detail.is_empty() {
                format!("Tailscale returned status {}.", head.status)
            } else {
                detail
            });
        }
        parse_status_json(&body)
    }

    pub fn waiting_files(&self) -> Result<Vec<WaitingFile>, TailscaleError> {
        let mut stream = self.connect(STATUS_TIMEOUT)?;
        http::write_request_bytes(
            &mut stream,
            "GET",
            "/localapi/v0/files/",
            LOCALAPI_HOST,
            None,
            &[],
        )
        .map_err(|e| TailscaleError::Message(format!("Could not check Taildrop inbox: {e}")))?;
        let mut reader = BufReader::new(stream);
        let head = http::read_response_head(&mut reader)
            .map_err(|e| TailscaleError::Message(format!("Could not read Taildrop inbox: {e}")))?;
        let body = http::read_body_bytes(
            &mut reader,
            head.content_length,
            head.chunked,
            MAX_JSON_BYTES,
        )
        .map_err(|e| TailscaleError::Message(format!("Could not read Taildrop inbox: {e}")))?;
        if head.status == 401 || head.status == 403 {
            return Err(TailscaleError::NeedsPermission {
                command: Self::operator_command(),
            });
        }
        if head.status != 200 {
            let detail = extract_error(&body);
            if is_permission_text(&detail) {
                return Err(TailscaleError::NeedsPermission {
                    command: Self::operator_command(),
                });
            }
            return Err(TailscaleError::Message(if detail.is_empty() {
                format!("Could not read Taildrop inbox (status {}).", head.status)
            } else {
                detail
            }));
        }
        let raw: Option<Vec<RawWaitingFile>> = serde_json::from_slice(&body)
            .map_err(|e| TailscaleError::Message(format!("Invalid Taildrop inbox reply: {e}")))?;
        let mut out = Vec::new();
        for item in raw.unwrap_or_default() {
            let name = item.name.or(item.filename).unwrap_or_default();
            if !name.is_empty() && !item.partial.unwrap_or(false) {
                out.push(WaitingFile {
                    name,
                    size: item.size.unwrap_or(0).max(0) as u64,
                });
            }
        }
        Ok(out)
    }

    pub fn send_files(
        &self,
        peer_id: &str,
        paths: &[PathBuf],
        cancel: &AtomicBool,
        mut on_progress: impl FnMut(&TransferProgress),
    ) -> Result<u64, TailscaleError> {
        if paths.is_empty() {
            return Err(TailscaleError::Message("Nothing selected to send.".into()));
        }
        let mut items: Vec<(PathBuf, String, u64)> = Vec::with_capacity(paths.len());
        let mut used_names = HashSet::with_capacity(paths.len());
        let mut total_bytes = 0u64;
        for path in paths {
            let meta = std::fs::metadata(path).map_err(|e| {
                TailscaleError::Message(format!("Could not read {}: {e}", path.display()))
            })?;
            if meta.is_dir() {
                return Err(TailscaleError::Message(
                    "Taildrop sends files, not folders. Compress the folder first or use LocalSend."
                        .into(),
                ));
            }
            if !meta.is_file() {
                return Err(TailscaleError::Message(format!(
                    "{} is not a regular file.",
                    path.display()
                )));
            }
            let raw_name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|n| !n.is_empty())
                .ok_or_else(|| {
                    TailscaleError::Message(format!("{} has no file name.", path.display()))
                })?;
            let name = unique_wire_name(&mut used_names, &raw_name);
            total_bytes = total_bytes.saturating_add(meta.len());
            items.push((path.clone(), name, meta.len()));
        }
        let total_items = items.len() as u64;
        let mut done_bytes = 0u64;
        let mut done_items = 0u64;
        let encoded_peer = http::encode_path_segment(peer_id);

        for (path, name, size) in items {
            if cancel.load(Ordering::Acquire) {
                return Err(TailscaleError::Cancelled);
            }
            on_progress(&TransferProgress {
                done_bytes,
                total_bytes,
                done_items,
                total_items,
                current: name.clone(),
                phase: "Sending".into(),
            });
            let mut file = File::open(&path).map_err(|e| {
                TailscaleError::Message(format!("Could not open {}: {e}", path.display()))
            })?;
            let mut stream = self.connect(TRANSFER_TIMEOUT)?;
            let encoded_name = http::encode_path_segment(&name);
            let target = format!("/localapi/v0/file-put/{encoded_peer}/{encoded_name}");
            let base_bytes = done_bytes;
            let write_result = http::write_request_stream(
                &mut stream,
                &http::StreamRequest {
                    method: "PUT",
                    target: &target,
                    host: LOCALAPI_HOST,
                    content_type: "application/octet-stream",
                    content_length: size,
                },
                &mut file,
                cancel,
                |sent| {
                    on_progress(&TransferProgress {
                        done_bytes: base_bytes.saturating_add(sent),
                        total_bytes,
                        done_items,
                        total_items,
                        current: name.clone(),
                        phase: "Sending".into(),
                    });
                },
            );
            if let Err(err) = write_result {
                if cancel.load(Ordering::Acquire) || err.kind() == io::ErrorKind::Interrupted {
                    return Err(TailscaleError::Cancelled);
                }
                return Err(TailscaleError::Message(format!(
                    "Could not send {name}: {err}"
                )));
            }
            let mut reader = BufReader::new(stream);
            let head = http::read_response_head(&mut reader).map_err(|e| {
                if cancel.load(Ordering::Acquire) {
                    TailscaleError::Cancelled
                } else {
                    TailscaleError::Message(format!("Could not finish sending {name}: {e}"))
                }
            })?;
            let body =
                http::read_body_bytes(&mut reader, head.content_length, head.chunked, 64 * 1024)
                    .unwrap_or_default();
            if head.status == 401 || head.status == 403 {
                return Err(TailscaleError::NeedsPermission {
                    command: Self::operator_command(),
                });
            }
            if !(200..300).contains(&head.status) {
                let detail = extract_error(&body);
                if is_permission_text(&detail) {
                    return Err(TailscaleError::NeedsPermission {
                        command: Self::operator_command(),
                    });
                }
                return Err(TailscaleError::Message(if detail.is_empty() {
                    format!("Could not send {name} (status {}).", head.status)
                } else {
                    detail
                }));
            }
            done_bytes = done_bytes.saturating_add(size);
            done_items = done_items.saturating_add(1);
            on_progress(&TransferProgress {
                done_bytes,
                total_bytes,
                done_items,
                total_items,
                current: name,
                phase: "Sending".into(),
            });
        }
        Ok(done_bytes)
    }

    pub fn save_waiting_file(
        &self,
        name: &str,
        expected_size: Option<u64>,
        dest_dir: &Path,
        cancel: &AtomicBool,
        mut on_progress: impl FnMut(&TransferProgress),
    ) -> Result<PathBuf, TailscaleError> {
        let safe_name = sanitize_flat_name(name).ok_or_else(|| {
            TailscaleError::Message("Waiting file has an invalid file name.".into())
        })?;
        let mut stream = self.connect(TRANSFER_TIMEOUT)?;
        let encoded = http::encode_path_segment(name);
        let target = format!("/localapi/v0/files/{encoded}");
        http::write_request_bytes(&mut stream, "GET", &target, LOCALAPI_HOST, None, &[])
            .map_err(|e| TailscaleError::Message(format!("Could not download {safe_name}: {e}")))?;
        let mut reader = BufReader::new(stream);
        let head = http::read_response_head(&mut reader).map_err(|e| {
            TailscaleError::Message(format!("Could not read {safe_name} from Taildrop: {e}"))
        })?;
        if head.status == 401 || head.status == 403 {
            return Err(TailscaleError::NeedsPermission {
                command: Self::operator_command(),
            });
        }
        if head.status != 200 {
            let body =
                http::read_body_bytes(&mut reader, head.content_length, head.chunked, 64 * 1024)
                    .unwrap_or_default();
            let detail = extract_error(&body);
            if is_permission_text(&detail) {
                return Err(TailscaleError::NeedsPermission {
                    command: Self::operator_command(),
                });
            }
            return Err(TailscaleError::Message(if detail.is_empty() {
                format!("Could not save {safe_name} (status {}).", head.status)
            } else {
                detail
            }));
        }
        let total_bytes = head.content_length.or(expected_size).unwrap_or(0);
        let max_bytes = head.content_length.or(expected_size);
        let mut body_reader = http::BodyReader::new(&mut reader, head.content_length, head.chunked);
        let (saved_path, _) = write_stream_atomically(
            dest_dir,
            Path::new(&safe_name),
            &mut body_reader,
            max_bytes,
            cancel,
            |written| {
                on_progress(&TransferProgress {
                    done_bytes: written,
                    total_bytes,
                    done_items: 0,
                    total_items: 1,
                    current: safe_name.clone(),
                    phase: "Saving".into(),
                });
            },
        )
        .map_err(|e| {
            if cancel.load(Ordering::Acquire) || e.kind() == io::ErrorKind::Interrupted {
                TailscaleError::Cancelled
            } else {
                TailscaleError::Message(format!("Could not save {safe_name}: {e}"))
            }
        })?;
        let _ = self.discard_waiting_file(name);
        Ok(saved_path)
    }

    pub fn discard_waiting_file(&self, name: &str) -> Result<(), TailscaleError> {
        let mut stream = self.connect(STATUS_TIMEOUT)?;
        let encoded = http::encode_path_segment(name);
        let target = format!("/localapi/v0/files/{encoded}");
        http::write_request_bytes(&mut stream, "DELETE", &target, LOCALAPI_HOST, None, &[])
            .map_err(|e| TailscaleError::Message(format!("Could not remove {name}: {e}")))?;
        let mut reader = BufReader::new(stream);
        let head = http::read_response_head(&mut reader)
            .map_err(|e| TailscaleError::Message(format!("Could not remove {name}: {e}")))?;
        if head.status == 401 || head.status == 403 {
            return Err(TailscaleError::NeedsPermission {
                command: Self::operator_command(),
            });
        }
        if !(200..300).contains(&head.status) && head.status != 404 {
            let body =
                http::read_body_bytes(&mut reader, head.content_length, head.chunked, 64 * 1024)
                    .unwrap_or_default();
            let detail = extract_error(&body);
            return Err(TailscaleError::Message(if detail.is_empty() {
                format!("Could not discard {name} (status {}).", head.status)
            } else {
                detail
            }));
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct RawStatus {
    #[serde(rename = "AuthURL")]
    auth_url: Option<String>,
    #[serde(rename = "BackendState")]
    backend_state: Option<String>,
    #[serde(rename = "Self")]
    own: Option<RawSelf>,
    #[serde(rename = "CurrentTailnet")]
    tailnet: Option<RawTailnet>,
    #[serde(rename = "Peer")]
    peers: Option<BTreeMap<String, RawPeer>>,
}

#[derive(Deserialize)]
struct RawTailnet {
    #[serde(rename = "MagicDNSEnabled")]
    magic_dns_enabled: Option<bool>,
}

#[derive(Deserialize)]
struct RawSelf {
    #[serde(rename = "UserID")]
    user_id: Option<serde_json::Value>,
    #[serde(rename = "Capabilities")]
    capabilities: Option<Vec<String>>,
    #[serde(rename = "CapMap")]
    cap_map: Option<serde_json::Map<String, serde_json::Value>>,
}

#[derive(Deserialize)]
struct RawPeer {
    #[serde(rename = "ID")]
    id: Option<String>,
    #[serde(rename = "HostName")]
    host_name: Option<String>,
    #[serde(rename = "DNSName")]
    dns_name: Option<String>,
    #[serde(rename = "OS")]
    os: Option<String>,
    #[serde(rename = "UserID")]
    user_id: Option<serde_json::Value>,
    #[serde(rename = "TaildropTarget")]
    taildrop_target: Option<i64>,
    #[serde(rename = "NoFileSharingReason")]
    no_file_sharing_reason: Option<String>,
    #[serde(rename = "TailscaleIPs")]
    tailscale_ips: Option<Vec<String>>,
    #[serde(rename = "Online")]
    online: Option<bool>,
    #[serde(rename = "Expired")]
    expired: Option<bool>,
    #[serde(rename = "ShareeNode")]
    sharee: Option<bool>,
}

#[derive(Deserialize)]
struct RawWaitingFile {
    #[serde(rename = "Name")]
    name: Option<String>,
    #[serde(rename = "Filename")]
    filename: Option<String>,
    #[serde(rename = "Size")]
    size: Option<i64>,
    #[serde(rename = "Partial")]
    partial: Option<bool>,
}

pub fn parse_status_json(bytes: &[u8]) -> TailscaleState {
    let raw: RawStatus = match serde_json::from_slice(bytes) {
        Ok(raw) => raw,
        Err(_) => return TailscaleState::Error("Could not read Tailscale status.".into()),
    };
    match raw.backend_state.as_deref() {
        Some("NeedsLogin") | Some("NoState") => return TailscaleState::SignedOut,
        Some("Running") => {}
        _ => return TailscaleState::Disconnected,
    }
    let own = raw.own;
    let own_user = own
        .as_ref()
        .and_then(|s| s.user_id.as_ref())
        .map(json_id)
        .unwrap_or_default();
    let taildrop_enabled = own.as_ref().is_some_and(|s| {
        s.cap_map
            .as_ref()
            .is_some_and(|m| m.contains_key(FILE_SHARING_CAP))
            || s.capabilities
                .as_ref()
                .is_some_and(|caps| caps.iter().any(|c| c == FILE_SHARING_CAP))
    });
    let magic_dns = raw
        .tailnet
        .and_then(|t| t.magic_dns_enabled)
        .unwrap_or(true);

    let mut peers = Vec::new();
    for (map_key, peer) in raw.peers.unwrap_or_default() {
        if peers.len() >= MAX_PEERS {
            break;
        }
        if peer.expired.unwrap_or(false) || peer.sharee.unwrap_or(false) {
            continue;
        }
        let dns = peer
            .dns_name
            .unwrap_or_default()
            .trim_end_matches('.')
            .to_string();
        let host_name = clean_display_text(&peer.host_name.unwrap_or_default());
        if dns.to_ascii_lowercase().ends_with(MULLVAD_SUFFIX)
            || host_name.to_ascii_lowercase().ends_with(MULLVAD_SUFFIX)
        {
            continue;
        }
        let ips = peer.tailscale_ips.unwrap_or_default();
        let ipv4 = ips
            .iter()
            .find(|ip| ip.starts_with("100.") || ip.parse::<std::net::Ipv4Addr>().is_ok())
            .cloned()
            .unwrap_or_default();
        let ipv6 = ips
            .iter()
            .find(|ip| ip.parse::<std::net::Ipv6Addr>().is_ok())
            .cloned()
            .unwrap_or_default();
        let host = if magic_dns && !dns.is_empty() {
            dns.clone()
        } else if !ipv4.is_empty() {
            ipv4.clone()
        } else if !ipv6.is_empty() {
            ipv6.clone()
        } else {
            host_name.clone()
        };
        if host.is_empty() {
            continue;
        }
        let short_dns = dns.split('.').next().unwrap_or("").to_string();
        let label = if !host_name.is_empty() && !host_name.eq_ignore_ascii_case("localhost") {
            host_name
        } else if !short_dns.is_empty() {
            clean_display_text(&short_dns)
        } else {
            host.clone()
        };
        let os = clean_display_text(&peer.os.unwrap_or_default());
        let is_mobile = ["ios", "android", "tvos"]
            .iter()
            .any(|m| os.eq_ignore_ascii_case(m));
        let peer_user = peer.user_id.as_ref().map(json_id).unwrap_or_default();
        let is_own_device = !own_user.is_empty() && peer_user == own_user;
        let target_flag = peer.taildrop_target.unwrap_or(0);
        let eligible = match target_flag {
            1 => true,
            0 => is_own_device,
            _ => false,
        };
        let refusal = clean_display_text(&peer.no_file_sharing_reason.unwrap_or_default());
        let online = peer.online.unwrap_or(false);
        let can_taildrop = taildrop_enabled && online && eligible && refusal.is_empty();
        let id = peer
            .id
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| map_key.clone());
        peers.push(TailscalePeer {
            id,
            label,
            host,
            ipv4,
            ipv6,
            os,
            online,
            is_mobile,
            is_own_device,
            can_taildrop,
            no_file_sharing_reason: refusal,
        });
    }
    disambiguate_labels(&mut peers);
    peers.sort_by_cached_key(|p| {
        (
            !p.online,
            !p.can_taildrop,
            p.label.to_ascii_lowercase(),
            p.label.clone(),
            p.id.clone(),
        )
    });
    TailscaleState::Ready {
        taildrop_enabled,
        peers,
    }
}

fn disambiguate_labels(peers: &mut [TailscalePeer]) {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for peer in peers.iter() {
        *counts.entry(peer.label.to_ascii_lowercase()).or_default() += 1;
    }
    for peer in peers.iter_mut() {
        if counts
            .get(&peer.label.to_ascii_lowercase())
            .is_some_and(|&n| n > 1)
        {
            let short = peer.host.split('.').next().unwrap_or(&peer.host);
            if !short.is_empty() && !short.eq_ignore_ascii_case(&peer.label) {
                peer.label = format!("{} ({short})", peer.label);
            } else if !peer.ipv4.is_empty() {
                peer.label = format!("{} ({})", peer.label, peer.ipv4);
            }
        }
    }
}

fn json_id(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn extract_error(body: &[u8]) -> String {
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(body)
        && let Some(msg) = value
            .get("error")
            .or_else(|| value.get("message"))
            .and_then(serde_json::Value::as_str)
    {
        return clean_display_text(msg);
    }
    clean_display_text(&String::from_utf8_lossy(body))
}

fn is_permission_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("access denied")
        || lower.contains("permission denied")
        || lower.contains("requires root")
        || lower.contains("operator")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::net::UnixListener;
    use std::sync::{Arc, Mutex};

    type UploadedFiles = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

    struct FakeTailscaled {
        socket: PathBuf,
        stop: Arc<AtomicBool>,
        uploaded: UploadedFiles,
        inbox: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
        status_body: Arc<Mutex<(u16, String)>>,
        deny_files: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeTailscaled {
        fn start(dir: &Path, status_json: &str) -> Self {
            let socket = dir.join("tailscaled.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            listener.set_nonblocking(true).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let uploaded = Arc::new(Mutex::new(Vec::new()));
            let inbox = Arc::new(Mutex::new(BTreeMap::<String, Vec<u8>>::new()));
            let status_body = Arc::new(Mutex::new((200u16, status_json.to_string())));
            let deny_files = Arc::new(AtomicBool::new(false));

            let s_stop = stop.clone();
            let s_up = uploaded.clone();
            let s_in = inbox.clone();
            let s_status = status_body.clone();
            let s_deny = deny_files.clone();

            let handle = std::thread::spawn(move || {
                while !s_stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            let mut writer = stream;
                            let Ok(Some(req)) = http::read_request_head(&mut reader) else {
                                continue;
                            };
                            if req.method == "GET" && req.path == "/localapi/v0/status" {
                                let (code, text) = s_status.lock().unwrap().clone();
                                let _ =
                                    http::write_json_response(&mut writer, code, text.as_bytes());
                            } else if req.method == "PUT"
                                && let Some(rest) = req.path.strip_prefix("/localapi/v0/file-put/")
                            {
                                let body = http::read_body_bytes(
                                    &mut reader,
                                    req.content_length,
                                    req.chunked,
                                    4 * 1024 * 1024,
                                )
                                .unwrap_or_default();
                                if s_deny.load(Ordering::Acquire) {
                                    let _ = http::write_json_response(
                                        &mut writer,
                                        403,
                                        br#"{"error":"Access denied: file access requires root or operator"}"#,
                                    );
                                } else {
                                    s_up.lock().unwrap().push((rest.to_string(), body));
                                    let _ = http::write_empty_response(&mut writer, 200);
                                }
                            } else if req.method == "GET" && req.path == "/localapi/v0/files/" {
                                if s_deny.load(Ordering::Acquire) {
                                    let _ = http::write_json_response(
                                        &mut writer,
                                        403,
                                        br#"{"error":"Access denied: operator required"}"#,
                                    );
                                } else {
                                    let list: Vec<serde_json::Value> = s_in
                                        .lock()
                                        .unwrap()
                                        .iter()
                                        .map(|(name, bytes)| {
                                            serde_json::json!({
                                                "Name": name,
                                                "Size": bytes.len() as i64
                                            })
                                        })
                                        .collect();
                                    let list = (!list.is_empty()).then_some(list);
                                    let json = serde_json::to_vec(&list).unwrap();
                                    let _ = http::write_json_response(&mut writer, 200, &json);
                                }
                            } else if req.method == "GET"
                                && let Some(name) = req.path.strip_prefix("/localapi/v0/files/")
                            {
                                let found = s_in.lock().unwrap().get(name).cloned();
                                match found {
                                    Some(bytes) => {
                                        let _ = write!(
                                            writer,
                                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                            bytes.len()
                                        );
                                        let _ = writer.write_all(&bytes);
                                        let _ = writer.flush();
                                    }
                                    None => {
                                        let _ = http::write_empty_response(&mut writer, 404);
                                    }
                                }
                            } else if req.method == "DELETE"
                                && let Some(name) = req.path.strip_prefix("/localapi/v0/files/")
                            {
                                s_in.lock().unwrap().remove(name);
                                let _ = http::write_empty_response(&mut writer, 200);
                            } else {
                                let _ = http::write_empty_response(&mut writer, 404);
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                socket,
                stop,
                uploaded,
                inbox,
                status_body,
                deny_files,
                handle: Some(handle),
            }
        }
    }

    impl Drop for FakeTailscaled {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    #[test]
    fn tailscale_status_send_and_inbox_work_against_fake_localapi() {
        let dir = tempfile::tempdir().unwrap();
        let status_json = r#"{
            "BackendState": "Running",
            "CurrentTailnet": {"MagicDNSEnabled": true},
            "Self": {"UserID": 42, "CapMap": {"https://tailscale.com/cap/file-sharing": []}},
            "Peer": {
                "k1": {"ID": "n-phone", "HostName": "Pixel 9", "DNSName": "pixel-9.tail.ts.net.", "OS": "android", "UserID": 42, "TaildropTarget": 1, "TailscaleIPs": ["100.64.0.10"], "Online": true},
                "k2": {"ID": "n-asleep", "HostName": "iPad", "DNSName": "ipad.tail.ts.net.", "OS": "iOS", "UserID": 42, "TaildropTarget": 1, "TailscaleIPs": ["100.64.0.11"], "Online": false},
                "k3": {"ID": "n-nas", "HostName": "NAS", "DNSName": "nas.tail.ts.net.", "OS": "linux", "UserID": 42, "TaildropTarget": 1, "TailscaleIPs": ["100.64.0.12"], "Online": true},
                "k4": {"ID": "n-relay", "HostName": "us-nyc", "DNSName": "us-nyc.mullvad.ts.net.", "OS": "linux", "UserID": 42, "TaildropTarget": 1, "TailscaleIPs": ["100.64.0.13"], "Online": true}
            }
        }"#;
        let fake = FakeTailscaled::start(dir.path(), status_json);
        let client = TailscaleClient::with_socket(&fake.socket);

        let TailscaleState::Ready {
            taildrop_enabled,
            peers,
        } = client.status()
        else {
            panic!("expected Ready");
        };
        assert!(taildrop_enabled);
        assert_eq!(peers.len(), 3);
        assert_eq!(peers[0].label, "NAS");
        assert_eq!(peers[1].label, "Pixel 9");
        assert!(peers[1].can_taildrop && peers[1].is_mobile);
        assert_eq!(peers[2].label, "iPad");
        assert!(!peers[2].online && !peers[2].can_taildrop);

        let src = dir.path().join("photo.jpg");
        std::fs::write(&src, b"jpeg-payload-bytes").unwrap();
        let cancel = AtomicBool::new(false);
        let mut last_done = 0u64;
        let sent = client
            .send_files("n-phone", &[src], &cancel, |p| last_done = p.done_bytes)
            .unwrap();
        assert_eq!(sent, 18);
        assert_eq!(last_done, 18);
        let uploaded = fake.uploaded.lock().unwrap();
        assert_eq!(uploaded.len(), 1);
        assert_eq!(uploaded[0].0, "n-phone/photo.jpg");
        assert_eq!(uploaded[0].1, b"jpeg-payload-bytes");
        drop(uploaded);

        fake.inbox
            .lock()
            .unwrap()
            .insert("receipt.pdf".into(), b"%PDF-1.7 test".to_vec());
        let waiting = client.waiting_files().unwrap();
        assert_eq!(
            waiting,
            vec![WaitingFile {
                name: "receipt.pdf".into(),
                size: 13
            }]
        );

        let downloads = dir.path().join("downloads");
        std::fs::create_dir(&downloads).unwrap();
        let saved = client
            .save_waiting_file("receipt.pdf", Some(13), &downloads, &cancel, |_| {})
            .unwrap();
        assert_eq!(saved, downloads.join("receipt.pdf"));
        assert_eq!(std::fs::read(&saved).unwrap(), b"%PDF-1.7 test");
        assert!(client.waiting_files().unwrap().is_empty());

        fake.deny_files.store(true, Ordering::Release);
        assert!(matches!(
            client.waiting_files(),
            Err(TailscaleError::NeedsPermission { .. })
        ));
        *fake.status_body.lock().unwrap() = (200, r#"{"BackendState":"NeedsLogin"}"#.into());
        assert_eq!(client.status(), TailscaleState::SignedOut);
    }

    #[test]
    fn tailscale_send_rejects_folder_on_worker_thread() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("album");
        std::fs::create_dir(&folder).unwrap();
        let fake = FakeTailscaled::start(dir.path(), r#"{"BackendState":"Running"}"#);
        let client = TailscaleClient::with_socket(&fake.socket);
        let cancel = AtomicBool::new(false);
        let err = client
            .send_files("n-phone", &[folder], &cancel, |_| {})
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("Taildrop sends files, not folders")
        );
    }

    #[test]
    fn tailscale_send_handles_non_utf8_paths_without_wire_name_collision() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let dir = tempfile::tempdir().unwrap();
        let f1 = dir.path().join(OsString::from_vec(b"pic\xff.bin".to_vec()));
        let f2 = dir.path().join(OsString::from_vec(b"pic\xfe.bin".to_vec()));
        std::fs::write(&f1, b"first-bytes").unwrap();
        std::fs::write(&f2, b"second-bytes").unwrap();

        let fake = FakeTailscaled::start(dir.path(), r#"{"BackendState":"Running"}"#);
        let client = TailscaleClient::with_socket(&fake.socket);
        let cancel = AtomicBool::new(false);
        client
            .send_files("n-phone", &[f1, f2], &cancel, |_| {})
            .unwrap();

        let uploaded = fake.uploaded.lock().unwrap();
        assert_eq!(uploaded.len(), 2);
        assert_ne!(uploaded[0].0, uploaded[1].0);
        assert_eq!(uploaded[0].1, b"first-bytes");
        assert_eq!(uploaded[1].1, b"second-bytes");
    }

    #[test]
    fn connecting_and_signing_in_go_through_the_local_service() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("tailscaled.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let heard = asked.clone();
        let server = std::thread::spawn(move || {
            for (status, reply) in [
                (200, "{}"),
                (403, r#"{"error":"access denied"}"#),
                (204, ""),
                (200, r#"{"BackendState":"NeedsLogin","AuthURL":""}"#),
                (
                    200,
                    r#"{"BackendState":"NeedsLogin","AuthURL":"https://login.example/a/1"}"#,
                ),
            ] {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut writer = stream;
                let head = http::read_request_head(&mut reader).unwrap().unwrap();
                let body =
                    http::read_body_bytes(&mut reader, head.content_length, false, 4096).unwrap();
                heard.lock().unwrap().push((
                    head.method,
                    head.path,
                    String::from_utf8(body).unwrap(),
                ));
                http::write_json_response(&mut writer, status, reply.as_bytes()).unwrap();
            }
        });
        let client = TailscaleClient::with_socket(&socket);
        client.set_connected(false).unwrap();
        assert!(matches!(
            client.set_connected(true),
            Err(TailscaleError::NeedsPermission { .. })
        ));
        assert_eq!(
            client.sign_in().unwrap().as_deref(),
            Some("https://login.example/a/1")
        );
        server.join().unwrap();
        let asked = asked.lock().unwrap();
        assert_eq!(
            (asked[0].0.as_str(), asked[0].1.as_str()),
            ("PATCH", "/localapi/v0/prefs")
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&asked[0].2).unwrap(),
            serde_json::json!({ "WantRunning": false, "WantRunningSet": true })
        );
        assert_eq!(asked[2].1, "/localapi/v0/login-interactive");
    }
}
