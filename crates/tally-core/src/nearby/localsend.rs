use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use ring::digest::{self, SHA256};
use rustix::event::{EventfdFlags, PollFd, PollFlags, Timespec, eventfd, poll};
use rustix::io::Errno;
use rustix::net::{AddressFamily, SocketFlags, SocketType, bind, socket_with, sockopt};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, ClientConnection, DigitallySignedStruct, Error as TlsError,
    ServerConfig, ServerConnection, SignatureScheme, StreamOwned,
};
use serde::{Deserialize, Serialize};

use crate::nearby::{
    TransferProgress, certificate, clean_display_text, http, sanitize_relative_path,
    unique_wire_name, write_stream_atomically,
};

pub const DEFAULT_PORT: u16 = 53317;
pub const MULTICAST_ADDR: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 167);
pub const PROTOCOL_VERSION: &str = "2.0";
pub const DEFAULT_SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
pub const DISCOVER_WINDOW: Duration = Duration::from_secs(2);
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HEADER_TIMEOUT: Duration = Duration::from_secs(5);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(60);
const ANNOUNCE_INTERVAL: Duration = Duration::from_secs(5);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
const IDLE_POLL_SLICE: Duration = Duration::from_secs(1);
const MAX_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_OFFER_FILES: usize = 1000;
const MAX_PEERS: usize = 128;
const MAX_ACTIVE_CONNECTIONS: usize = 16;
const MAX_PIN_ATTEMPTS: u32 = 5;
const MAX_TRACKED_PIN_IPS: usize = 256;
const PIN_MODULUS: u16 = 10_000;
const PIN_UNBIASED_LIMIT: u16 = 60_000;
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn fill_random_bytes(mut out: &mut [u8]) -> Result<(), LocalSendError> {
    use rustix::rand::{GetRandomFlags, getrandom};
    while !out.is_empty() {
        match getrandom(&mut *out, GetRandomFlags::empty()) {
            Ok(0) => {
                return Err(LocalSendError::Message(
                    "System random generator returned no bytes.".into(),
                ));
            }
            Ok(n) => {
                out = &mut out[n..];
            }
            Err(err) if err == rustix::io::Errno::INTR => continue,
            Err(err) => {
                return Err(LocalSendError::Message(format!(
                    "Could not read random bytes: {err}"
                )));
            }
        }
    }
    Ok(())
}

pub fn generate_pin() -> Result<String, LocalSendError> {
    let mut bytes = [0u8; 2];
    loop {
        fill_random_bytes(&mut bytes)?;
        let value = u16::from_le_bytes(bytes);
        if value < PIN_UNBIASED_LIMIT {
            return Ok(format!("{:04}", value % PIN_MODULUS));
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    Https,
    Http,
}

#[allow(deprecated)]
fn crypto_provider() -> CryptoProvider {
    rustls::crypto::ring::default_provider()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalSendPeer {
    pub alias: String,
    pub device_model: String,
    pub device_type: String,
    pub fingerprint: String,
    pub address: IpAddr,
    pub port: u16,
    pub protocol: Protocol,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeviceAnnouncement {
    alias: String,
    version: String,
    #[serde(default)]
    device_model: Option<String>,
    #[serde(default)]
    device_type: Option<String>,
    fingerprint: String,
    port: u16,
    protocol: Protocol,
    #[serde(default)]
    download: bool,
    #[serde(default)]
    announce: Option<bool>,
    #[serde(default)]
    announcement: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileMeta {
    id: String,
    file_name: String,
    size: u64,
    file_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PrepareUploadRequest {
    info: DeviceAnnouncement,
    files: BTreeMap<String, FileMeta>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PrepareUploadResponse {
    session_id: String,
    files: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalSendError {
    PinRequired,
    Declined,
    Busy,
    TooManyRequests,
    NoNetwork,
    Cancelled,
    PortInUse(u16),
    CertificateMismatch,
    Message(String),
}

impl std::fmt::Display for LocalSendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PinRequired => f.write_str("This device requires a PIN."),
            Self::Declined => f.write_str("The other device declined the transfer."),
            Self::Busy => f.write_str("The other device is busy with another transfer."),
            Self::TooManyRequests => f.write_str("Too many requests. Wait a moment and try again."),
            Self::NoNetwork => {
                f.write_str("No network connection. Connect to Wi-Fi or Ethernet to receive files.")
            }
            Self::Cancelled => f.write_str("Transfer cancelled."),
            Self::PortInUse(port) => write!(
                f,
                "Port {port} is already in use. Close the other LocalSend app and try again."
            ),
            Self::CertificateMismatch => {
                f.write_str("The device's certificate did not match its announced fingerprint.")
            }
            Self::Message(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for LocalSendError {}

#[derive(Clone)]
pub struct Identity {
    pub fingerprint: String,
    server_config: Arc<ServerConfig>,
}

impl Identity {
    pub fn generate() -> Result<Self, LocalSendError> {
        let made = certificate::self_signed()
            .map_err(|_| LocalSendError::Message("Could not generate a certificate".into()))?;
        let fingerprint = sha256_upper_hex(&made.certificate);
        let provider = Arc::new(crypto_provider());
        let server_config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| LocalSendError::Message(format!("TLS config failed: {e}")))?
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(made.certificate)],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(made.key)),
            )
            .map_err(|e| LocalSendError::Message(format!("TLS certificate failed: {e}")))?;
        Ok(Self {
            fingerprint,
            server_config: Arc::new(server_config),
        })
    }
}

fn sha256_upper_hex(bytes: &[u8]) -> String {
    digest::digest(&SHA256, bytes)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect()
}

#[derive(Debug)]
struct PinnedFingerprintVerifier {
    expected_fingerprint: Option<String>,
    observed_fingerprint: Mutex<Option<String>>,
}

impl ServerCertVerifier for PinnedFingerprintVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let actual = sha256_upper_hex(end_entity.as_ref());
        if let Ok(mut slot) = self.observed_fingerprint.lock() {
            *slot = Some(actual.clone());
        }
        if let Some(expected) = &self.expected_fingerprint
            && !actual.eq_ignore_ascii_case(expected)
        {
            return Err(TlsError::InvalidCertificate(CertificateError::BadSignature));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &crypto_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &crypto_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        crypto_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

enum Transport {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Transport {
    fn set_timeouts(&self, timeout: Duration) {
        let sock = match self {
            Self::Plain(s) => s,
            Self::Tls(tls) => &tls.sock,
        };
        let _ = sock.set_read_timeout(Some(timeout));
        let _ = sock.set_write_timeout(Some(timeout));
    }
}

impl Read for Transport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Transport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}

enum ServerTransport {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ServerConnection, TcpStream>>),
}

impl ServerTransport {
    fn set_timeouts(&self, timeout: Duration) {
        let sock = match self {
            Self::Plain(s) => s,
            Self::Tls(tls) => &tls.sock,
        };
        let _ = sock.set_read_timeout(Some(timeout));
        let _ = sock.set_write_timeout(Some(timeout));
    }
}

impl Read for ServerTransport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for ServerTransport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}

fn connect_peer(peer: &LocalSendPeer, timeout: Duration) -> Result<Transport, LocalSendError> {
    connect_peer_with_cert(peer, timeout).map(|(transport, _)| transport)
}

fn connect_peer_with_cert(
    peer: &LocalSendPeer,
    timeout: Duration,
) -> Result<(Transport, Option<String>), LocalSendError> {
    let addr = SocketAddr::new(peer.address, peer.port);
    let stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
        .map_err(|e| LocalSendError::Message(format!("Could not reach {}: {e}", peer.alias)))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let _ = stream.set_nodelay(true);
    match peer.protocol {
        Protocol::Http => Ok((Transport::Plain(stream), None)),
        Protocol::Https => {
            let expected = (!peer.fingerprint.is_empty()).then(|| peer.fingerprint.clone());
            let verifier = Arc::new(PinnedFingerprintVerifier {
                expected_fingerprint: expected,
                observed_fingerprint: Mutex::new(None),
            });
            let config = ClientConfig::builder_with_provider(Arc::new(crypto_provider()))
                .with_safe_default_protocol_versions()
                .map_err(|e| LocalSendError::Message(format!("TLS error: {e}")))?
                .dangerous()
                .with_custom_certificate_verifier(verifier.clone())
                .with_no_client_auth();
            let server_name = ServerName::IpAddress(peer.address.into());
            let conn = ClientConnection::new(Arc::new(config), server_name)
                .map_err(|e| LocalSendError::Message(format!("TLS handshake error: {e}")))?;
            let mut tls = StreamOwned::new(conn, stream);
            tls.conn.complete_io(&mut tls.sock).map_err(|e| {
                if e.to_string().to_ascii_lowercase().contains("certificate")
                    || e.to_string().to_ascii_lowercase().contains("signature")
                {
                    LocalSendError::CertificateMismatch
                } else {
                    LocalSendError::Message(format!(
                        "Could not connect securely to {}: {e}",
                        peer.alias
                    ))
                }
            })?;
            let observed = verifier
                .observed_fingerprint
                .lock()
                .ok()
                .and_then(|g| g.clone());
            Ok((Transport::Tls(Box::new(tls)), observed))
        }
    }
}

pub fn probe_peer(
    address: IpAddr,
    port: u16,
    protocol: Protocol,
    expected_fingerprint: Option<String>,
) -> Result<LocalSendPeer, LocalSendError> {
    let probe = LocalSendPeer {
        alias: address.to_string(),
        device_model: String::new(),
        device_type: String::new(),
        fingerprint: expected_fingerprint.unwrap_or_default(),
        address,
        port,
        protocol,
    };
    let (mut transport, observed_cert_fp) = connect_peer_with_cert(&probe, CONNECT_TIMEOUT)?;
    let host = SocketAddr::new(address, port).to_string();
    http::write_request_bytes(
        &mut transport,
        "GET",
        "/api/localsend/v2/info",
        &host,
        None,
        &[],
    )
    .map_err(|e| LocalSendError::Message(format!("Could not query device: {e}")))?;
    let mut reader = BufReader::new(transport);
    let head = http::read_response_head(&mut reader)
        .map_err(|e| LocalSendError::Message(format!("Could not read device info: {e}")))?;
    if head.status != 200 {
        return Err(LocalSendError::Message(format!(
            "Device returned status {}.",
            head.status
        )));
    }
    let body = http::read_body_bytes(&mut reader, head.content_length, head.chunked, 64 * 1024)
        .map_err(|e| LocalSendError::Message(format!("Could not read device info: {e}")))?;
    let info: DeviceAnnouncement = serde_json::from_slice(&body)
        .map_err(|e| LocalSendError::Message(format!("Invalid device info: {e}")))?;
    let fingerprint = observed_cert_fp.unwrap_or_else(|| clean_display_text(&info.fingerprint));
    Ok(LocalSendPeer {
        alias: clean_display_text(&info.alias),
        device_model: clean_display_text(info.device_model.as_deref().unwrap_or("")),
        device_type: clean_display_text(info.device_type.as_deref().unwrap_or("")),
        fingerprint,
        address,
        port,
        protocol,
    })
}

pub fn discover_on_lan(
    alias: &str,
    cancel: &AtomicBool,
) -> Result<Vec<LocalSendPeer>, LocalSendError> {
    discover_with(
        DiscoverConfig {
            alias: alias.to_string(),
            multicast_addr: MULTICAST_ADDR,
            multicast_port: DEFAULT_PORT,
            window: DISCOVER_WINDOW,
            allow_loopback: false,
        },
        cancel,
    )
}

#[derive(Clone, Debug)]
pub struct DiscoverConfig {
    pub alias: String,
    pub multicast_addr: Ipv4Addr,
    pub multicast_port: u16,
    pub window: Duration,
    pub allow_loopback: bool,
}

pub fn discover_with(
    config: DiscoverConfig,
    cancel: &AtomicBool,
) -> Result<Vec<LocalSendPeer>, LocalSendError> {
    let identity = Identity::generate()?;
    let callback = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0))
        .map_err(|e| LocalSendError::Message(format!("Could not open discovery port: {e}")))?;
    callback
        .set_nonblocking(true)
        .map_err(|e| LocalSendError::Message(format!("Discovery setup failed: {e}")))?;
    let callback_port = callback
        .local_addr()
        .map_err(|e| LocalSendError::Message(format!("Discovery port error: {e}")))?
        .port();

    let udp = bind_multicast_udp(config.multicast_addr, config.multicast_port)?;
    let announcement = DeviceAnnouncement {
        alias: clean_display_text(&config.alias),
        version: PROTOCOL_VERSION.into(),
        device_model: Some("Linux".into()),
        device_type: Some("desktop".into()),
        fingerprint: identity.fingerprint.clone(),
        port: callback_port,
        protocol: Protocol::Https,
        download: false,
        announce: Some(true),
        announcement: Some(true),
    };
    let payload = serde_json::to_vec(&announcement)
        .map_err(|e| LocalSendError::Message(format!("Announcement error: {e}")))?;
    let dest = SocketAddr::new(IpAddr::V4(config.multicast_addr), config.multicast_port);
    let _ = udp.send_to(&payload, dest);

    let mut peers: HashMap<String, LocalSendPeer> = HashMap::new();
    let deadline = Instant::now() + config.window;
    let mut second_sent = false;
    let mut buf = [0u8; 4096];

    while Instant::now() < deadline && !cancel.load(Ordering::Acquire) {
        if !second_sent && deadline.saturating_duration_since(Instant::now()) < config.window / 2 {
            let _ = udp.send_to(&payload, dest);
            second_sent = true;
        }
        while let Ok((n, from)) = udp.recv_from(&mut buf) {
            if let Ok(msg) = serde_json::from_slice::<DeviceAnnouncement>(&buf[..n]) {
                record_peer(
                    &mut peers,
                    msg,
                    from.ip(),
                    &identity.fingerprint,
                    config.allow_loopback,
                );
            }
        }
        while let Ok((stream, from)) = callback.accept() {
            if let Some(msg) = handle_register_callback(stream, &identity, &announcement) {
                record_peer(
                    &mut peers,
                    msg,
                    from.ip(),
                    &identity.fingerprint,
                    config.allow_loopback,
                );
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    let mut out: Vec<LocalSendPeer> = peers.into_values().collect();
    out.sort_by_cached_key(|p| {
        (
            p.alias.to_ascii_lowercase(),
            p.alias.clone(),
            p.address.to_string(),
        )
    });
    Ok(out)
}

fn record_peer(
    peers: &mut HashMap<String, LocalSendPeer>,
    msg: DeviceAnnouncement,
    ip: IpAddr,
    own_fingerprint: &str,
    allow_loopback: bool,
) {
    if peers.len() >= MAX_PEERS {
        return;
    }
    if msg.fingerprint.is_empty() || msg.fingerprint == own_fingerprint {
        return;
    }
    if ip.is_unspecified() || (!allow_loopback && ip.is_loopback()) {
        return;
    }
    let alias = clean_display_text(&msg.alias);
    if alias.is_empty() {
        return;
    }
    let port = if msg.port == 0 {
        DEFAULT_PORT
    } else {
        msg.port
    };
    let key = format!("{}:{}", msg.fingerprint, ip);
    peers.insert(
        key,
        LocalSendPeer {
            alias,
            device_model: clean_display_text(msg.device_model.as_deref().unwrap_or("")),
            device_type: clean_display_text(msg.device_type.as_deref().unwrap_or("")),
            fingerprint: clean_display_text(&msg.fingerprint),
            address: ip,
            port,
            protocol: msg.protocol,
        },
    );
}

fn handle_register_callback(
    stream: TcpStream,
    identity: &Identity,
    own: &DeviceAnnouncement,
) -> Option<DeviceAnnouncement> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let conn = ServerConnection::new(identity.server_config.clone()).ok()?;
    let tls = StreamOwned::new(conn, stream);
    let mut reader = BufReader::new(ServerTransport::Tls(Box::new(tls)));
    let req = http::read_request_head(&mut reader).ok()??;
    let body =
        http::read_body_bytes(&mut reader, req.content_length, req.chunked, 64 * 1024).ok()?;
    let reply = serde_json::to_vec(own).ok()?;
    let _ = http::write_json_response(reader.get_mut(), 200, &reply);
    serde_json::from_slice(&body).ok()
}

fn bind_multicast_udp(addr: Ipv4Addr, port: u16) -> Result<UdpSocket, LocalSendError> {
    let socket = socket_with(
        AddressFamily::INET,
        SocketType::DGRAM,
        SocketFlags::CLOEXEC,
        None,
    )
    .map_err(|e| LocalSendError::Message(format!("Could not create UDP socket: {e}")))?;
    let _ = sockopt::set_socket_reuseaddr(&socket, true);
    bind(&socket, &SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port))
        .or_else(|_| bind(&socket, &SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)))
        .map_err(|e| LocalSendError::Message(format!("Could not bind UDP port: {e}")))?;
    let udp = UdpSocket::from(socket);
    let _ = udp.join_multicast_v4(&addr, &Ipv4Addr::UNSPECIFIED);
    let _ = udp.set_multicast_loop_v4(true);
    let _ = udp.set_nonblocking(true);
    Ok(udp)
}

struct SendItem {
    id: String,
    source: PathBuf,
    relative_name: String,
    size: u64,
    mime: String,
}

fn collect_send_items(paths: &[PathBuf]) -> Result<Vec<SendItem>, LocalSendError> {
    if paths.is_empty() {
        return Err(LocalSendError::Message("Nothing selected to send.".into()));
    }
    let mut out = Vec::new();
    let mut used_names = HashSet::new();
    for path in paths {
        let meta = std::fs::metadata(path).map_err(|e| {
            LocalSendError::Message(format!("Could not read {}: {e}", path.display()))
        })?;
        let base_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .ok_or_else(|| {
                LocalSendError::Message(format!("{} has no file name.", path.display()))
            })?;
        if meta.is_file() {
            let wire = unique_wire_name(&mut used_names, &base_name);
            out.push(make_send_item(path.clone(), wire, meta.len()));
        } else if meta.is_dir() {
            for entry in walkdir::WalkDir::new(path).follow_links(false) {
                let entry = entry
                    .map_err(|e| LocalSendError::Message(format!("Could not scan folder: {e}")))?;
                if !entry.file_type().is_file() {
                    continue;
                }
                let rel = entry
                    .path()
                    .strip_prefix(path)
                    .map_err(|e| LocalSendError::Message(format!("Invalid path: {e}")))?;
                let mut rel_name = base_name.clone();
                for comp in rel.components() {
                    rel_name.push('/');
                    rel_name.push_str(&comp.as_os_str().to_string_lossy());
                }
                let wire = unique_wire_name(&mut used_names, &rel_name);
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                out.push(make_send_item(entry.into_path(), wire, size));
            }
        }
    }
    if out.is_empty() {
        return Err(LocalSendError::Message(
            "Selected folders contain no files to send.".into(),
        ));
    }
    Ok(out)
}

fn make_send_item(source: PathBuf, relative_name: String, size: u64) -> SendItem {
    let id = format!("f{}", NEXT_ID.fetch_add(1, Ordering::Relaxed));
    let mime = guess_mime(&source).to_string();
    SendItem {
        id,
        source,
        relative_name,
        size,
        mime,
    }
}

fn guess_mime(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("pdf") => "application/pdf",
        Some("txt" | "md") => "text/plain",
        Some("json") => "application/json",
        Some("mp4") => "video/mp4",
        Some("mp3") => "audio/mpeg",
        Some("zip") => "application/zip",
        _ => "application/octet-stream",
    }
}

pub fn send_files(
    peer: &LocalSendPeer,
    sender_alias: &str,
    paths: &[PathBuf],
    pin: Option<&str>,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(&TransferProgress),
) -> Result<u64, LocalSendError> {
    let items = collect_send_items(paths)?;
    let total_bytes: u64 = items.iter().map(|i| i.size).sum();
    let total_items = items.len() as u64;
    let identity = Identity::generate()?;

    let mut files = BTreeMap::new();
    for item in &items {
        files.insert(
            item.id.clone(),
            FileMeta {
                id: item.id.clone(),
                file_name: item.relative_name.clone(),
                size: item.size,
                file_type: item.mime.clone(),
                sha256: None,
            },
        );
    }

    on_progress(&TransferProgress {
        done_bytes: 0,
        total_bytes,
        done_items: 0,
        total_items,
        current: format!("Waiting for {} to accept…", peer.alias),
        phase: "Waiting".into(),
    });

    let prepare = PrepareUploadRequest {
        info: DeviceAnnouncement {
            alias: clean_display_text(sender_alias),
            version: PROTOCOL_VERSION.into(),
            device_model: Some("Linux".into()),
            device_type: Some("desktop".into()),
            fingerprint: identity.fingerprint,
            port: DEFAULT_PORT,
            protocol: Protocol::Https,
            download: false,
            announce: None,
            announcement: None,
        },
        files,
    };
    let req_bytes = serde_json::to_vec(&prepare)
        .map_err(|e| LocalSendError::Message(format!("Could not prepare transfer: {e}")))?;

    let mut target = "/api/localsend/v2/prepare-upload".to_string();
    if let Some(pin) = pin.filter(|p| !p.is_empty()) {
        target.push_str("?pin=");
        target.push_str(&http::encode_query_value(pin));
    }
    let host = SocketAddr::new(peer.address, peer.port).to_string();
    let mut transport = connect_peer(peer, APPROVAL_TIMEOUT)?;
    http::write_request_bytes_with_connection(
        &mut transport,
        "POST",
        &target,
        &host,
        Some("application/json"),
        &req_bytes,
        true,
    )
    .map_err(|e| LocalSendError::Message(format!("Could not contact {}: {e}", peer.alias)))?;

    let mut reader = BufReader::new(transport);
    let head = http::read_response_head(&mut reader).map_err(|e| {
        if cancel.load(Ordering::Acquire) {
            LocalSendError::Cancelled
        } else {
            LocalSendError::Message(format!("{} did not answer: {e}", peer.alias))
        }
    })?;
    let body = http::read_body_bytes(
        &mut reader,
        head.content_length,
        head.chunked,
        MAX_JSON_BYTES,
    )
    .map_err(|e| {
        if cancel.load(Ordering::Acquire) {
            LocalSendError::Cancelled
        } else {
            LocalSendError::Message(format!("Could not read response from {}: {e}", peer.alias))
        }
    })?;

    match head.status {
        200 => {}
        204 => return Ok(0),
        401 => return Err(LocalSendError::PinRequired),
        403 => return Err(LocalSendError::Declined),
        409 => return Err(LocalSendError::Busy),
        429 => return Err(LocalSendError::TooManyRequests),
        other => {
            return Err(LocalSendError::Message(format!(
                "{} refused the transfer (status {other}).",
                peer.alias
            )));
        }
    }

    let prepared: PrepareUploadResponse = serde_json::from_slice(&body).map_err(|e| {
        LocalSendError::Message(format!("Invalid response from {}: {e}", peer.alias))
    })?;

    let mut conn =
        (head.keep_alive && head.content_length.is_some() && !head.chunked).then_some(reader);

    let mut done_bytes = 0u64;
    let mut done_items = 0u64;
    let last_index = items.len().saturating_sub(1);

    for (index, item) in items.into_iter().enumerate() {
        let Some(token) = prepared.files.get(&item.id) else {
            done_items = done_items.saturating_add(1);
            continue;
        };
        if cancel.load(Ordering::Acquire) {
            drop(conn);
            send_cancel(peer, &prepared.session_id);
            return Err(LocalSendError::Cancelled);
        }
        on_progress(&TransferProgress {
            done_bytes,
            total_bytes,
            done_items,
            total_items,
            current: item.relative_name.clone(),
            phase: "Sending".into(),
        });
        let upload_target = format!(
            "/api/localsend/v2/upload?sessionId={}&fileId={}&token={}",
            http::encode_query_value(&prepared.session_id),
            http::encode_query_value(&item.id),
            http::encode_query_value(token),
        );
        let want_keep_alive = index < last_index;
        let base_bytes = done_bytes;
        let mut attempt = 0u8;
        let (mut upload_reader, upload_head) = loop {
            let reused = conn.is_some();
            let mut reader = match conn.take() {
                Some(existing) => {
                    existing.get_ref().set_timeouts(TRANSFER_TIMEOUT);
                    existing
                }
                None => BufReader::new(connect_peer(peer, TRANSFER_TIMEOUT)?),
            };
            let mut file = File::open(&item.source).map_err(|e| {
                LocalSendError::Message(format!("Could not open {}: {e}", item.relative_name))
            })?;
            let write_res = http::write_request_stream_detailed(
                reader.get_mut(),
                &http::StreamRequest {
                    method: "POST",
                    target: &upload_target,
                    host: &host,
                    content_type: "application/octet-stream",
                    content_length: item.size,
                },
                &mut file,
                cancel,
                want_keep_alive,
                |sent| {
                    on_progress(&TransferProgress {
                        done_bytes: base_bytes.saturating_add(sent),
                        total_bytes,
                        done_items,
                        total_items,
                        current: item.relative_name.clone(),
                        phase: "Sending".into(),
                    });
                },
            );
            if let Err(err) = write_res {
                match err {
                    http::StreamWriteError::Transport(io_err)
                        if reused
                            && attempt == 0
                            && !cancel.load(Ordering::Acquire)
                            && is_dropped_connection(&io_err) =>
                    {
                        attempt = 1;
                        continue;
                    }
                    http::StreamWriteError::Cancelled => {
                        send_cancel(peer, &prepared.session_id);
                        return Err(LocalSendError::Cancelled);
                    }
                    http::StreamWriteError::Source(io_err)
                    | http::StreamWriteError::Transport(io_err) => {
                        send_cancel(peer, &prepared.session_id);
                        if cancel.load(Ordering::Acquire) {
                            return Err(LocalSendError::Cancelled);
                        }
                        return Err(LocalSendError::Message(format!(
                            "Could not upload {}: {io_err}",
                            item.relative_name
                        )));
                    }
                }
            }
            match http::read_response_head_detailed(&mut reader) {
                Ok(head) => break (reader, head),
                Err(head_err) => {
                    if reused
                        && attempt == 0
                        && head_err.before_response
                        && !cancel.load(Ordering::Acquire)
                        && is_dropped_connection(&head_err.err)
                    {
                        attempt = 1;
                        continue;
                    }
                    if cancel.load(Ordering::Acquire) {
                        return Err(LocalSendError::Cancelled);
                    }
                    return Err(LocalSendError::Message(format!(
                        "Upload of {} did not finish: {}",
                        item.relative_name, head_err.err
                    )));
                }
            }
        };
        if !(200..300).contains(&upload_head.status) {
            return Err(LocalSendError::Message(format!(
                "{} rejected {} (status {}).",
                peer.alias, item.relative_name, upload_head.status
            )));
        }
        let known_length = upload_head.content_length.is_some() && !upload_head.chunked;
        let drained = known_length
            && (upload_head.content_length == Some(0)
                || http::read_body_bytes(
                    &mut upload_reader,
                    upload_head.content_length,
                    false,
                    MAX_JSON_BYTES,
                )
                .is_ok());
        if want_keep_alive && upload_head.keep_alive && drained {
            conn = Some(upload_reader);
        }
        done_bytes = done_bytes.saturating_add(item.size);
        done_items = done_items.saturating_add(1);
        on_progress(&TransferProgress {
            done_bytes,
            total_bytes,
            done_items,
            total_items,
            current: item.relative_name,
            phase: "Sending".into(),
        });
    }

    Ok(done_bytes)
}

fn is_dropped_connection(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::UnexpectedEof
    )
}

fn send_cancel(peer: &LocalSendPeer, session_id: &str) {
    let Ok(mut stream) = connect_peer(peer, Duration::from_secs(3)) else {
        return;
    };
    let host = SocketAddr::new(peer.address, peer.port).to_string();
    let target = format!(
        "/api/localsend/v2/cancel?sessionId={}",
        http::encode_query_value(session_id)
    );
    let _ = http::write_request_bytes(&mut stream, "POST", &target, &host, None, &[]);
}

#[derive(Clone, Debug)]
pub struct ReceiverConfig {
    pub alias: String,
    pub dest_dir: PathBuf,
    pub pin: Option<String>,
    pub bind_addr: IpAddr,
    pub port: u16,
    pub protocol: Protocol,
    pub multicast: bool,
    pub duration: Duration,
    pub session_idle_timeout: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IncomingFileMeta {
    pub id: String,
    pub relative_path: PathBuf,
    pub display_name: String,
    pub size: u64,
}

#[derive(Clone, Debug)]
pub enum OfferDecision {
    Accept {
        dest_dir: PathBuf,
        cancel: Arc<AtomicBool>,
    },
    Decline,
}

#[derive(Debug)]
pub struct IncomingOffer {
    pub session_id: String,
    pub sender_alias: String,
    pub sender_model: String,
    pub sender_ip: IpAddr,
    pub files: Vec<IncomingFileMeta>,
    pub total_bytes: u64,
    pub default_dest: PathBuf,
    pub decision: Sender<OfferDecision>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StopReason {
    Manual,
    Expired,
    Error(String),
}

#[derive(Debug)]
pub enum ReceiverEvent {
    Offer(IncomingOffer),
    Progress {
        session_id: String,
        progress: TransferProgress,
    },
    Completed {
        session_id: String,
        sender_alias: String,
        saved_files: Vec<PathBuf>,
    },
    Failed {
        session_id: String,
        reason: String,
        cancelled: bool,
    },
    Stopped {
        reason: StopReason,
    },
}

struct ExpectedFile {
    relative_path: PathBuf,
    display_name: String,
    size: u64,
    token: String,
    in_progress: bool,
    received: bool,
}

struct ActiveSession {
    session_id: String,
    sender_alias: String,
    dest_dir: PathBuf,
    cancel: Arc<AtomicBool>,
    pending_approval: bool,
    last_activity: Instant,
    total_bytes: u64,
    done_bytes: u64,
    total_items: u64,
    done_items: u64,
    files: HashMap<String, ExpectedFile>,
    saved_files: Vec<PathBuf>,
}

struct ReceiverShared {
    alias: String,
    dest_dir: PathBuf,
    pin: Option<String>,
    protocol: Protocol,
    port: u16,
    identity: Identity,
    stop: AtomicBool,
    stop_fd: OwnedFd,
    active_connections: AtomicUsize,
    session_idle_timeout: Duration,
    session: Mutex<Option<ActiveSession>>,
    pin_failures: Mutex<HashMap<IpAddr, u32>>,
    events: Sender<ReceiverEvent>,
}

impl ReceiverShared {
    fn signal_stop(&self) {
        self.stop.store(true, Ordering::Release);
        let _ = rustix::io::write(&self.stop_fd, &1u64.to_ne_bytes());
    }
}

fn to_timespec(duration: Duration) -> Timespec {
    Timespec {
        tv_sec: duration.as_secs() as i64,
        tv_nsec: duration.subsec_nanos() as i64,
    }
}

struct ConnectionGuard {
    shared: Arc<ReceiverShared>,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.shared
            .active_connections
            .fetch_sub(1, Ordering::AcqRel);
    }
}

pub struct LocalSendReceiver {
    shared: Arc<ReceiverShared>,
    pub port: u16,
    pub fingerprint: String,
    pub protocol: Protocol,
    pub expires_at: Instant,
    events: Receiver<ReceiverEvent>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

pub fn has_non_loopback_network() -> bool {
    let ipv4 = std::fs::read_to_string("/proc/net/route").unwrap_or_default();
    let ipv6 = std::fs::read_to_string("/proc/net/ipv6_route").unwrap_or_default();
    route_table_has_lan(&ipv4, &ipv6)
}

fn route_table_has_lan(ipv4_routes: &str, ipv6_routes: &str) -> bool {
    for line in ipv4_routes.lines().skip(1) {
        let mut fields = line.split_whitespace();
        let Some(iface) = fields.next() else {
            continue;
        };
        if iface == "lo" {
            continue;
        }
        let Some(flags_hex) = fields.nth(2) else {
            continue;
        };
        if let Ok(flags) = u32::from_str_radix(flags_hex, 16)
            && (flags & 1) != 0
        {
            return true;
        }
    }
    for line in ipv6_routes.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() >= 10 {
            let iface = fields[9];
            let dest = fields[0];
            if iface != "lo"
                && !dest.starts_with("fe80")
                && !dest.starts_with("ff")
                && let Ok(flags) = u32::from_str_radix(fields[8], 16)
                && (flags & 1) != 0
            {
                return true;
            }
        }
    }
    false
}

impl LocalSendReceiver {
    pub fn start(config: ReceiverConfig) -> Result<Self, LocalSendError> {
        if config.multicast && config.bind_addr.is_unspecified() && !has_non_loopback_network() {
            return Err(LocalSendError::NoNetwork);
        }
        let identity = Identity::generate()?;
        let listener =
            TcpListener::bind(SocketAddr::new(config.bind_addr, config.port)).map_err(|err| {
                if err.kind() == io::ErrorKind::AddrInUse {
                    LocalSendError::PortInUse(config.port)
                } else {
                    LocalSendError::Message(format!("Could not start receiver: {err}"))
                }
            })?;
        let port = listener
            .local_addr()
            .map_err(|e| LocalSendError::Message(format!("Receiver address error: {e}")))?
            .port();
        listener
            .set_nonblocking(true)
            .map_err(|e| LocalSendError::Message(format!("Receiver setup error: {e}")))?;

        let stop_fd = eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)
            .map_err(|e| LocalSendError::Message(format!("Receiver setup error: {e}")))?;

        let (tx, rx) = unbounded();
        let fingerprint = identity.fingerprint.clone();
        let expires_at = Instant::now() + config.duration;
        let shared = Arc::new(ReceiverShared {
            alias: clean_display_text(&config.alias),
            dest_dir: config.dest_dir,
            pin: config.pin.filter(|p| !p.is_empty()),
            protocol: config.protocol,
            port,
            identity,
            stop: AtomicBool::new(false),
            stop_fd,
            active_connections: AtomicUsize::new(0),
            session_idle_timeout: config.session_idle_timeout,
            session: Mutex::new(None),
            pin_failures: Mutex::new(HashMap::new()),
            events: tx,
        });

        let mut threads = Vec::new();
        let accept_shared = shared.clone();
        threads.push(std::thread::spawn(move || {
            let reason = run_accept_loop(listener, accept_shared.clone(), expires_at);
            accept_shared.signal_stop();
            let _ = accept_shared.events.send(ReceiverEvent::Stopped { reason });
        }));

        if config.multicast {
            let udp_shared = shared.clone();
            threads.push(std::thread::spawn(move || {
                run_multicast_loop(udp_shared, MULTICAST_ADDR, DEFAULT_PORT, expires_at);
            }));
        }

        Ok(Self {
            shared,
            port,
            fingerprint,
            protocol: config.protocol,
            expires_at,
            events: rx,
            threads,
        })
    }

    pub fn events(&self) -> &Receiver<ReceiverEvent> {
        &self.events
    }

    pub fn remaining(&self) -> Duration {
        self.expires_at.saturating_duration_since(Instant::now())
    }

    pub fn stop(&mut self) {
        self.shared.signal_stop();
        if let Ok(guard) = self.shared.session.lock()
            && let Some(session) = guard.as_ref()
        {
            session.cancel.store(true, Ordering::Release);
        }
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}

impl Drop for LocalSendReceiver {
    fn drop(&mut self) {
        self.stop();
    }
}

fn expire_stale_session(shared: &ReceiverShared, now: Instant) {
    let expired = {
        let Ok(mut guard) = shared.session.lock() else {
            return;
        };
        if let Some(session) = guard.as_ref()
            && !session.pending_approval
            && now.saturating_duration_since(session.last_activity) >= shared.session_idle_timeout
        {
            guard.take()
        } else {
            None
        }
    };
    if let Some(session) = expired {
        session.cancel.store(true, Ordering::Release);
        let _ = shared.events.send(ReceiverEvent::Failed {
            session_id: session.session_id,
            reason: "Transfer timed out while waiting for sender.".into(),
            cancelled: false,
        });
    }
}

fn run_accept_loop(
    listener: TcpListener,
    shared: Arc<ReceiverShared>,
    expires_at: Instant,
) -> StopReason {
    while !shared.stop.load(Ordering::Acquire) {
        let now = Instant::now();
        expire_stale_session(&shared, now);
        let has_session = shared
            .session
            .lock()
            .map(|guard| guard.is_some())
            .unwrap_or(false);
        if now >= expires_at && !has_session {
            return StopReason::Expired;
        }
        let timeout = if has_session {
            IDLE_POLL_SLICE
        } else {
            expires_at.saturating_duration_since(now)
        };
        let ts = to_timespec(timeout);
        let mut fds = [
            PollFd::new(&listener, PollFlags::IN),
            PollFd::new(&shared.stop_fd, PollFlags::IN),
        ];
        match poll(&mut fds, Some(&ts)) {
            Ok(0) => continue,
            Ok(_) => {
                if !fds[1].revents().is_empty() || shared.stop.load(Ordering::Acquire) {
                    return StopReason::Manual;
                }
                if fds[0]
                    .revents()
                    .intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL)
                {
                    return StopReason::Error("Receiver socket closed.".into());
                }
            }
            Err(Errno::INTR) => continue,
            Err(e) => {
                return StopReason::Error(format!("Receiver stopped: {e}"));
            }
        }
        loop {
            match listener.accept() {
                Ok((stream, from)) => {
                    let slot_acquired = shared
                        .active_connections
                        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                            (n < MAX_ACTIVE_CONNECTIONS).then_some(n + 1)
                        })
                        .is_ok();
                    if !slot_acquired {
                        drop(stream);
                        continue;
                    }
                    let worker = shared.clone();
                    std::thread::spawn(move || {
                        let _guard = ConnectionGuard {
                            shared: worker.clone(),
                        };
                        handle_receiver_connection(stream, from.ip(), worker);
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    return StopReason::Error(format!("Receiver stopped: {e}"));
                }
            }
        }
    }
    StopReason::Manual
}

fn run_multicast_loop(shared: Arc<ReceiverShared>, addr: Ipv4Addr, port: u16, expires_at: Instant) {
    let Ok(udp) = bind_multicast_udp(addr, port) else {
        return;
    };
    let announce = DeviceAnnouncement {
        alias: shared.alias.clone(),
        version: PROTOCOL_VERSION.into(),
        device_model: Some("Linux".into()),
        device_type: Some("desktop".into()),
        fingerprint: shared.identity.fingerprint.clone(),
        port: shared.port,
        protocol: shared.protocol,
        download: false,
        announce: Some(true),
        announcement: Some(true),
    };
    let Ok(payload) = serde_json::to_vec(&announce) else {
        return;
    };
    let dest = SocketAddr::new(IpAddr::V4(addr), port);
    let mut last_announce = Instant::now()
        .checked_sub(ANNOUNCE_INTERVAL)
        .unwrap_or_else(Instant::now);
    let mut buf = [0u8; 4096];

    while !shared.stop.load(Ordering::Acquire) {
        let now = Instant::now();
        if now >= expires_at {
            break;
        }
        if now.saturating_duration_since(last_announce) >= ANNOUNCE_INTERVAL {
            let _ = udp.send_to(&payload, dest);
            last_announce = now;
        }
        while let Ok((n, from)) = udp.recv_from(&mut buf) {
            if let Ok(msg) = serde_json::from_slice::<DeviceAnnouncement>(&buf[..n])
                && msg.fingerprint != shared.identity.fingerprint
                && (msg.announce.unwrap_or(false) || msg.announcement.unwrap_or(false))
            {
                let mut reply = announce.clone();
                reply.announce = Some(false);
                reply.announcement = Some(false);
                if let Ok(reply_bytes) = serde_json::to_vec(&reply) {
                    let _ = udp.send_to(&reply_bytes, dest);
                }
                let peer = LocalSendPeer {
                    alias: clean_display_text(&msg.alias),
                    device_model: String::new(),
                    device_type: String::new(),
                    fingerprint: clean_display_text(&msg.fingerprint),
                    address: from.ip(),
                    port: if msg.port == 0 {
                        DEFAULT_PORT
                    } else {
                        msg.port
                    },
                    protocol: msg.protocol,
                };
                if !from.ip().is_loopback() && !from.ip().is_unspecified() {
                    let _ = register_with_peer(&peer, &announce);
                }
            }
        }
        let now = Instant::now();
        if now >= expires_at {
            break;
        }
        let next_announce =
            ANNOUNCE_INTERVAL.saturating_sub(now.saturating_duration_since(last_announce));
        let remaining = expires_at.saturating_duration_since(now);
        let ts = to_timespec(next_announce.min(remaining));
        let mut fds = [
            PollFd::new(&udp, PollFlags::IN),
            PollFd::new(&shared.stop_fd, PollFlags::IN),
        ];
        match poll(&mut fds, Some(&ts)) {
            Ok(0) => continue,
            Ok(_) => {
                if !fds[1].revents().is_empty() || shared.stop.load(Ordering::Acquire) {
                    break;
                }
            }
            Err(Errno::INTR) => continue,
            Err(_) => break,
        }
    }
}

fn register_with_peer(
    peer: &LocalSendPeer,
    info: &DeviceAnnouncement,
) -> Result<(), LocalSendError> {
    let mut stream = connect_peer(peer, Duration::from_secs(2))?;
    let host = SocketAddr::new(peer.address, peer.port).to_string();
    let body = serde_json::to_vec(info)
        .map_err(|e| LocalSendError::Message(format!("Register encode error: {e}")))?;
    http::write_request_bytes(
        &mut stream,
        "POST",
        "/api/localsend/v2/register",
        &host,
        Some("application/json"),
        &body,
    )
    .map_err(|e| LocalSendError::Message(format!("Register error: {e}")))
}

fn handle_receiver_connection(stream: TcpStream, ip: IpAddr, shared: Arc<ReceiverShared>) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(HEADER_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HEADER_TIMEOUT));
    let _ = stream.set_nodelay(true);
    let transport = match shared.protocol {
        Protocol::Http => ServerTransport::Plain(stream),
        Protocol::Https => {
            let Ok(conn) = ServerConnection::new(shared.identity.server_config.clone()) else {
                return;
            };
            ServerTransport::Tls(Box::new(StreamOwned::new(conn, stream)))
        }
    };
    let mut reader = BufReader::new(transport);
    loop {
        if shared.stop.load(Ordering::Acquire) {
            break;
        }
        reader.get_ref().set_timeouts(HEADER_TIMEOUT);
        let Ok(Some(req)) = http::read_request_head(&mut reader) else {
            break;
        };
        let keep_alive = match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/api/localsend/v2/info") | ("POST", "/api/localsend/v2/register") => {
                let drained =
                    http::read_body_bytes(&mut reader, req.content_length, req.chunked, 64 * 1024)
                        .is_ok();
                let info = DeviceAnnouncement {
                    alias: shared.alias.clone(),
                    version: PROTOCOL_VERSION.into(),
                    device_model: Some("Linux".into()),
                    device_type: Some("desktop".into()),
                    fingerprint: shared.identity.fingerprint.clone(),
                    port: shared.port,
                    protocol: shared.protocol,
                    download: false,
                    announce: None,
                    announcement: None,
                };
                let can_keep = drained && req.keep_alive;
                let wrote = serde_json::to_vec(&info).ok().is_some_and(|bytes| {
                    http::write_json_response_with_connection(
                        reader.get_mut(),
                        200,
                        &bytes,
                        can_keep,
                    )
                    .is_ok()
                });
                can_keep && wrote
            }
            ("POST", "/api/localsend/v2/prepare-upload") => {
                handle_prepare_upload(&mut reader, &req, ip, &shared)
            }
            ("POST", "/api/localsend/v2/upload") => handle_upload(&mut reader, &req, &shared),
            ("POST", "/api/localsend/v2/cancel") => {
                let drained =
                    http::read_body_bytes(&mut reader, req.content_length, req.chunked, 4096)
                        .is_ok();
                if let Some(session_id) = req.query.get("sessionId")
                    && let Ok(mut guard) = shared.session.lock()
                    && guard.as_ref().is_some_and(|s| s.session_id == *session_id)
                {
                    if let Some(session) = guard.take() {
                        session.cancel.store(true, Ordering::Release);
                    }
                    let _ = shared.events.send(ReceiverEvent::Failed {
                        session_id: session_id.clone(),
                        reason: "The sender cancelled the transfer.".into(),
                        cancelled: true,
                    });
                }
                let can_keep = drained && req.keep_alive;
                let wrote =
                    http::write_empty_response_with_connection(reader.get_mut(), 200, can_keep)
                        .is_ok();
                can_keep && wrote
            }
            _ => {
                let _ = http::write_empty_response(reader.get_mut(), 404);
                false
            }
        };
        if !keep_alive {
            break;
        }
    }
}

fn handle_prepare_upload(
    reader: &mut BufReader<ServerTransport>,
    req: &http::RequestHead,
    ip: IpAddr,
    shared: &Arc<ReceiverShared>,
) -> bool {
    let Ok(body) = http::read_body_bytes(reader, req.content_length, req.chunked, MAX_JSON_BYTES)
    else {
        let _ = http::write_empty_response(reader.get_mut(), 400);
        return false;
    };
    if let Some(expected_pin) = &shared.pin {
        let blocked = shared
            .pin_failures
            .lock()
            .map(|guard| guard.get(&ip).copied().unwrap_or(0) >= MAX_PIN_ATTEMPTS)
            .unwrap_or(false);
        if blocked {
            let _ = http::write_empty_response(reader.get_mut(), 429);
            return false;
        }
        let got_pin = req.query.get("pin").map(String::as_str).unwrap_or("");
        if !constant_time_eq(got_pin.as_bytes(), expected_pin.as_bytes()) {
            if let Ok(mut guard) = shared.pin_failures.lock() {
                if guard.len() >= MAX_TRACKED_PIN_IPS && !guard.contains_key(&ip) {
                    guard.clear();
                }
                let count = guard.entry(ip).or_insert(0);
                *count = count.saturating_add(1);
            }
            let _ = http::write_empty_response(reader.get_mut(), 401);
            return false;
        }
        if let Ok(mut guard) = shared.pin_failures.lock() {
            guard.remove(&ip);
        }
    }
    let Ok(prepare) = serde_json::from_slice::<PrepareUploadRequest>(&body) else {
        let _ = http::write_empty_response(reader.get_mut(), 400);
        return false;
    };
    if prepare.files.is_empty() || prepare.files.len() > MAX_OFFER_FILES {
        let _ = http::write_empty_response(reader.get_mut(), 400);
        return false;
    }

    let mut offer_files = Vec::with_capacity(prepare.files.len());
    let mut expected_map = HashMap::with_capacity(prepare.files.len());
    let mut response_tokens = BTreeMap::new();
    let mut total_bytes = 0u64;

    for (key, meta) in prepare.files {
        let Some(relative_path) = sanitize_relative_path(&meta.file_name) else {
            let _ = http::write_empty_response(reader.get_mut(), 400);
            return false;
        };
        let display_name = relative_path.to_string_lossy().into_owned();
        let file_id = if meta.id.is_empty() { key } else { meta.id };
        let token = random_token(&file_id);
        total_bytes = total_bytes.saturating_add(meta.size);
        response_tokens.insert(file_id.clone(), token.clone());
        offer_files.push(IncomingFileMeta {
            id: file_id.clone(),
            relative_path: relative_path.clone(),
            display_name: display_name.clone(),
            size: meta.size,
        });
        expected_map.insert(
            file_id,
            ExpectedFile {
                relative_path,
                display_name,
                size: meta.size,
                token,
                in_progress: false,
                received: false,
            },
        );
    }

    let sender_alias = {
        let cleaned = clean_display_text(&prepare.info.alias);
        if cleaned.is_empty() {
            ip.to_string()
        } else {
            cleaned
        }
    };
    let sender_model = clean_display_text(prepare.info.device_model.as_deref().unwrap_or(""));
    let session_id = random_token(&sender_alias);
    let total_items = expected_map.len() as u64;

    expire_stale_session(shared, Instant::now());
    {
        let Ok(mut guard) = shared.session.lock() else {
            let _ = http::write_empty_response(reader.get_mut(), 500);
            return false;
        };
        if guard.is_some() {
            let _ = http::write_empty_response(reader.get_mut(), 409);
            return false;
        }
        *guard = Some(ActiveSession {
            session_id: session_id.clone(),
            sender_alias: sender_alias.clone(),
            dest_dir: shared.dest_dir.clone(),
            cancel: Arc::new(AtomicBool::new(false)),
            pending_approval: true,
            last_activity: Instant::now(),
            total_bytes,
            done_bytes: 0,
            total_items,
            done_items: 0,
            files: expected_map,
            saved_files: Vec::new(),
        });
    }

    let (decision_tx, decision_rx) = bounded(1);
    let offer = IncomingOffer {
        session_id: session_id.clone(),
        sender_alias,
        sender_model,
        sender_ip: ip,
        files: offer_files,
        total_bytes,
        default_dest: shared.dest_dir.clone(),
        decision: decision_tx,
    };
    if shared.events.send(ReceiverEvent::Offer(offer)).is_err() {
        clear_session(shared, &session_id);
        let _ = http::write_empty_response(reader.get_mut(), 403);
        return false;
    }

    let deadline = Instant::now() + APPROVAL_TIMEOUT;
    let decision = loop {
        if shared.stop.load(Ordering::Acquire) || Instant::now() >= deadline {
            break OfferDecision::Decline;
        }
        match decision_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(d) => break d,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break OfferDecision::Decline,
        }
    };

    match decision {
        OfferDecision::Decline => {
            clear_session(shared, &session_id);
            let _ = http::write_empty_response(reader.get_mut(), 403);
            false
        }
        OfferDecision::Accept { dest_dir, cancel } => {
            let still_active = {
                let Ok(mut guard) = shared.session.lock() else {
                    let _ = http::write_empty_response(reader.get_mut(), 500);
                    return false;
                };
                if let Some(session) = guard.as_mut().filter(|s| s.session_id == session_id) {
                    session.dest_dir = dest_dir;
                    session.cancel = cancel;
                    session.pending_approval = false;
                    session.last_activity = Instant::now();
                    true
                } else {
                    false
                }
            };
            if !still_active {
                let _ = http::write_empty_response(reader.get_mut(), 403);
                return false;
            }
            let response = PrepareUploadResponse {
                session_id,
                files: response_tokens,
            };
            let wrote = serde_json::to_vec(&response).ok().is_some_and(|bytes| {
                http::write_json_response_with_connection(
                    reader.get_mut(),
                    200,
                    &bytes,
                    req.keep_alive,
                )
                .is_ok()
            });
            req.keep_alive && wrote
        }
    }
}

fn handle_upload(
    reader: &mut BufReader<ServerTransport>,
    req: &http::RequestHead,
    shared: &Arc<ReceiverShared>,
) -> bool {
    let (Some(session_id), Some(file_id), Some(token)) = (
        req.query.get("sessionId"),
        req.query.get("fileId"),
        req.query.get("token"),
    ) else {
        let _ = http::write_empty_response(reader.get_mut(), 400);
        return false;
    };

    let (
        dest_dir,
        session_cancel,
        relative_path,
        display_name,
        expected_size,
        total_bytes,
        base_bytes,
        done_items,
        total_items,
    ) = {
        let Ok(mut guard) = shared.session.lock() else {
            let _ = http::write_empty_response(reader.get_mut(), 500);
            return false;
        };
        let Some(session) = guard
            .as_mut()
            .filter(|s| s.session_id == *session_id && !s.pending_approval)
        else {
            let _ = http::write_empty_response(reader.get_mut(), 403);
            return false;
        };
        if session.cancel.load(Ordering::Acquire) {
            drop(guard);
            clear_session(shared, session_id);
            let _ = shared.events.send(ReceiverEvent::Failed {
                session_id: session_id.clone(),
                reason: "Transfer cancelled.".into(),
                cancelled: true,
            });
            let _ = http::write_empty_response(reader.get_mut(), 403);
            return false;
        }
        let Some(file) = session.files.get_mut(file_id) else {
            let _ = http::write_empty_response(reader.get_mut(), 403);
            return false;
        };
        if file.received || file.in_progress || file.token != *token {
            let _ = http::write_empty_response(reader.get_mut(), 403);
            return false;
        }
        file.in_progress = true;
        session.last_activity = Instant::now();
        (
            session.dest_dir.clone(),
            session.cancel.clone(),
            file.relative_path.clone(),
            file.display_name.clone(),
            file.size,
            session.total_bytes,
            session.done_bytes,
            session.done_items,
            session.total_items,
        )
    };

    reader.get_ref().set_timeouts(TRANSFER_TIMEOUT);

    if let Some(declared) = req.content_length
        && declared != expected_size
    {
        clear_session(shared, session_id);
        let _ = shared.events.send(ReceiverEvent::Failed {
            session_id: session_id.clone(),
            reason: format!("{display_name} did not match its declared size."),
            cancelled: false,
        });
        let _ = http::write_empty_response(reader.get_mut(), 422);
        return false;
    }

    let mut body_reader = http::BodyReader::new(reader, req.content_length, req.chunked);
    let mut last_progress: Option<Instant> = None;
    let saved = write_stream_atomically(
        &dest_dir,
        &relative_path,
        &mut body_reader,
        Some(expected_size),
        &session_cancel,
        |written| {
            let now = Instant::now();
            let final_byte = written >= expected_size;
            let due = last_progress
                .is_none_or(|prev| now.saturating_duration_since(prev) >= PROGRESS_INTERVAL);
            if final_byte || due {
                last_progress = Some(now);
                let _ = shared.events.send(ReceiverEvent::Progress {
                    session_id: session_id.clone(),
                    progress: TransferProgress {
                        done_bytes: base_bytes.saturating_add(written),
                        total_bytes,
                        done_items,
                        total_items,
                        current: display_name.clone(),
                        phase: "Receiving".into(),
                    },
                });
            }
        },
    );

    let (saved_path, written) = match saved {
        Ok(ok) => ok,
        Err(err) => {
            clear_session(shared, session_id);
            let was_cancelled =
                session_cancel.load(Ordering::Acquire) || shared.stop.load(Ordering::Acquire);
            let _ = shared.events.send(ReceiverEvent::Failed {
                session_id: session_id.clone(),
                reason: if was_cancelled {
                    "Transfer cancelled.".into()
                } else {
                    format!("Could not receive {display_name}: {err}")
                },
                cancelled: was_cancelled,
            });
            let status = if was_cancelled {
                403
            } else if err.kind() == io::ErrorKind::InvalidData {
                422
            } else {
                500
            };
            let _ = http::write_empty_response(reader.get_mut(), status);
            return false;
        }
    };

    if written != expected_size {
        let _ = std::fs::remove_file(&saved_path);
        clear_session(shared, session_id);
        let _ = shared.events.send(ReceiverEvent::Failed {
            session_id: session_id.clone(),
            reason: format!("{display_name} ended before all bytes arrived."),
            cancelled: false,
        });
        let _ = http::write_empty_response(reader.get_mut(), 422);
        return false;
    }

    let finished = {
        let Ok(mut guard) = shared.session.lock() else {
            let _ = http::write_empty_response(reader.get_mut(), 500);
            return false;
        };
        if let Some(session) = guard.as_mut().filter(|s| s.session_id == *session_id) {
            if let Some(file) = session.files.get_mut(file_id) {
                file.in_progress = false;
                file.received = true;
            }
            session.last_activity = Instant::now();
            session.done_bytes = session.done_bytes.saturating_add(written);
            session.done_items = session.done_items.saturating_add(1);
            session.saved_files.push(saved_path);
            let all_done = session.files.values().all(|f| f.received);
            if all_done {
                let done = guard.take();
                done.map(|s| (s.sender_alias, s.saved_files))
            } else {
                None
            }
        } else {
            None
        }
    };

    let framed = req.content_length.is_some() || req.chunked;
    let can_keep = req.keep_alive && framed && finished.is_none();
    let wrote = http::write_empty_response_with_connection(reader.get_mut(), 200, can_keep).is_ok();
    if let Some((sender_alias, saved_files)) = finished {
        let _ = shared.events.send(ReceiverEvent::Completed {
            session_id: session_id.clone(),
            sender_alias,
            saved_files,
        });
    }
    can_keep && wrote
}

fn clear_session(shared: &ReceiverShared, session_id: &str) {
    if let Ok(mut guard) = shared.session.lock()
        && guard.as_ref().is_some_and(|s| s.session_id == *session_id)
    {
        *guard = None;
    }
}

fn random_token(seed: &str) -> String {
    let mut bytes = [0u8; 16];
    if fill_random_bytes(&mut bytes).is_err() {
        let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let mut hasher = digest::Context::new(&SHA256);
        hasher.update(seed.as_bytes());
        hasher.update(&seq.to_le_bytes());
        hasher.update(&nanos.to_le_bytes());
        hasher.update(&std::process::id().to_le_bytes());
        let digest = hasher.finish();
        bytes.copy_from_slice(&digest.as_ref()[..16]);
    }
    let mut out = String::with_capacity(32);
    for byte in &bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loopback_receiver(dest: &Path, pin: Option<&str>, protocol: Protocol) -> LocalSendReceiver {
        LocalSendReceiver::start(ReceiverConfig {
            alias: "Test Receiver".into(),
            dest_dir: dest.to_path_buf(),
            pin: pin.map(str::to_string),
            bind_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            protocol,
            multicast: false,
            duration: Duration::from_secs(600),
            session_idle_timeout: DEFAULT_SESSION_IDLE_TIMEOUT,
        })
        .unwrap()
    }

    fn peer_for(rx: &LocalSendReceiver) -> LocalSendPeer {
        LocalSendPeer {
            alias: "Test Receiver".into(),
            device_model: "Linux".into(),
            device_type: "desktop".into(),
            fingerprint: rx.fingerprint.clone(),
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: rx.port,
            protocol: rx.protocol,
        }
    }

    #[test]
    fn https_send_and_receive_with_approval_and_folder_paths() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src");
        let dst_dir = dir.path().join("dst");
        std::fs::create_dir_all(src_dir.join("Album/Sub")).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();
        let f1 = src_dir.join("note.txt");
        let f2 = src_dir.join("Album/Sub/pic.bin");
        std::fs::write(&f1, b"hello localsend").unwrap();
        std::fs::write(&f2, vec![7u8; 4096]).unwrap();

        let mut rx = loopback_receiver(&dst_dir, None, Protocol::Https);
        let peer = peer_for(&rx);
        let probed = probe_peer(
            peer.address,
            peer.port,
            Protocol::Https,
            Some(peer.fingerprint.clone()),
        )
        .unwrap();
        assert_eq!(probed.alias, "Test Receiver");

        let events = rx.events().clone();
        let approve_dest = dst_dir.clone();
        let approver = std::thread::spawn(move || {
            let mut completed = None;
            for event in events {
                match event {
                    ReceiverEvent::Offer(offer) => {
                        assert_eq!(offer.sender_alias, "My Laptop");
                        assert_eq!(offer.files.len(), 2);
                        offer
                            .decision
                            .send(OfferDecision::Accept {
                                dest_dir: approve_dest.clone(),
                                cancel: Arc::new(AtomicBool::new(false)),
                            })
                            .unwrap();
                    }
                    ReceiverEvent::Completed { saved_files, .. } => {
                        completed = Some(saved_files);
                        break;
                    }
                    _ => {}
                }
            }
            completed
        });

        let cancel = AtomicBool::new(false);
        let sent = send_files(
            &peer,
            "My Laptop",
            &[f1, src_dir.join("Album")],
            None,
            &cancel,
            |_| {},
        )
        .unwrap();
        assert_eq!(sent, 15 + 4096);
        let saved = approver.join().unwrap().unwrap();
        assert_eq!(saved.len(), 2);
        assert_eq!(
            std::fs::read(dst_dir.join("note.txt")).unwrap(),
            b"hello localsend"
        );
        assert_eq!(
            std::fs::read(dst_dir.join("Album/Sub/pic.bin")).unwrap(),
            vec![7u8; 4096]
        );
        rx.stop();
    }

    #[test]
    fn tls_fingerprint_mismatch_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.txt");
        std::fs::write(&src, b"secret").unwrap();
        let mut rx = loopback_receiver(dir.path(), None, Protocol::Https);
        let mut peer = peer_for(&rx);
        peer.fingerprint = "0".repeat(64);
        let cancel = AtomicBool::new(false);
        let err = send_files(&peer, "Laptop", &[src], None, &cancel, |_| {}).unwrap_err();
        assert_eq!(err, LocalSendError::CertificateMismatch);
        rx.stop();
    }

    #[test]
    fn decline_pin_and_second_sender_conflict_are_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("dst");
        std::fs::create_dir(&dst).unwrap();
        let src = dir.path().join("doc.txt");
        std::fs::write(&src, b"payload").unwrap();

        let mut rx = loopback_receiver(&dst, Some("4242"), Protocol::Https);
        let peer = peer_for(&rx);
        let cancel = AtomicBool::new(false);

        let err = send_files(
            &peer,
            "Sender",
            std::slice::from_ref(&src),
            Some("0000"),
            &cancel,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err, LocalSendError::PinRequired);

        let events = rx.events().clone();
        let peer_busy = peer.clone();
        let src_busy = src.clone();
        let handle = std::thread::spawn(move || {
            let offer = loop {
                if let ReceiverEvent::Offer(offer) = events.recv().unwrap() {
                    break offer;
                }
            };
            let second_cancel = AtomicBool::new(false);
            let second_err = send_files(
                &peer_busy,
                "Second",
                &[src_busy],
                Some("4242"),
                &second_cancel,
                |_| {},
            )
            .unwrap_err();
            assert_eq!(second_err, LocalSendError::Busy);
            offer.decision.send(OfferDecision::Decline).unwrap();
        });

        let first_err =
            send_files(&peer, "First", &[src], Some("4242"), &cancel, |_| {}).unwrap_err();
        assert_eq!(first_err, LocalSendError::Declined);
        handle.join().unwrap();
        assert_eq!(std::fs::read_dir(&dst).unwrap().count(), 0);
        rx.stop();
    }

    #[test]
    fn hostile_names_wrong_sizes_and_cut_connections_leave_no_files() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("dst");
        std::fs::create_dir(&dst).unwrap();
        let mut rx = loopback_receiver(&dst, None, Protocol::Http);
        let host = format!("127.0.0.1:{}", rx.port);

        let bad_prepare = serde_json::json!({
            "info": {
                "alias": "Attacker",
                "version": "2.0",
                "fingerprint": "abc",
                "port": 53317,
                "protocol": "http"
            },
            "files": {
                "f1": {
                    "id": "f1",
                    "fileName": "../../etc/evil.txt",
                    "size": 5,
                    "fileType": "text/plain"
                }
            }
        });
        let mut s = TcpStream::connect(&host).unwrap();
        http::write_request_bytes(
            &mut s,
            "POST",
            "/api/localsend/v2/prepare-upload",
            &host,
            Some("application/json"),
            &serde_json::to_vec(&bad_prepare).unwrap(),
        )
        .unwrap();
        let head = http::read_response_head(&mut BufReader::new(s)).unwrap();
        assert_eq!(head.status, 400);

        let events = rx.events().clone();
        let dst_accept = dst.clone();
        let approver = std::thread::spawn(move || {
            for event in events {
                if let ReceiverEvent::Offer(offer) = event {
                    offer
                        .decision
                        .send(OfferDecision::Accept {
                            dest_dir: dst_accept.clone(),
                            cancel: Arc::new(AtomicBool::new(false)),
                        })
                        .unwrap();
                    break;
                }
            }
        });

        let good_prepare = serde_json::json!({
            "info": {
                "alias": "CutSender",
                "version": "2.0",
                "fingerprint": "def",
                "port": 53317,
                "protocol": "http"
            },
            "files": {
                "f1": {
                    "id": "f1",
                    "fileName": "partial.bin",
                    "size": 100,
                    "fileType": "application/octet-stream"
                }
            }
        });
        let mut s = TcpStream::connect(&host).unwrap();
        http::write_request_bytes(
            &mut s,
            "POST",
            "/api/localsend/v2/prepare-upload",
            &host,
            Some("application/json"),
            &serde_json::to_vec(&good_prepare).unwrap(),
        )
        .unwrap();
        let mut reader = BufReader::new(s);
        let head = http::read_response_head(&mut reader).unwrap();
        assert_eq!(head.status, 200);
        let body =
            http::read_body_bytes(&mut reader, head.content_length, head.chunked, 4096).unwrap();
        let prepared: PrepareUploadResponse = serde_json::from_slice(&body).unwrap();
        approver.join().unwrap();

        let mut cut = TcpStream::connect(&host).unwrap();
        let upload_path = format!(
            "/api/localsend/v2/upload?sessionId={}&fileId=f1&token={}",
            prepared.session_id, prepared.files["f1"]
        );
        write!(
            cut,
            "POST {upload_path} HTTP/1.1\r\nHost: {host}\r\nContent-Length: 100\r\nConnection: close\r\n\r\nshort"
        )
        .unwrap();
        cut.flush().unwrap();
        drop(cut);

        while !matches!(rx.events().recv().unwrap(), ReceiverEvent::Failed { .. }) {}
        assert_eq!(std::fs::read_dir(&dst).unwrap().count(), 0);

        let events2 = rx.events().clone();
        let dst_accept2 = dst.clone();
        let approver2 = std::thread::spawn(move || {
            for event in events2 {
                if let ReceiverEvent::Offer(offer) = event {
                    offer
                        .decision
                        .send(OfferDecision::Accept {
                            dest_dir: dst_accept2.clone(),
                            cancel: Arc::new(AtomicBool::new(false)),
                        })
                        .unwrap();
                    break;
                }
            }
        });
        let wrong_size_prepare = serde_json::json!({
            "info": {
                "alias": "OversizeSender",
                "version": "2.0",
                "fingerprint": "ghi",
                "port": 53317,
                "protocol": "http"
            },
            "files": {
                "f1": {
                    "id": "f1",
                    "fileName": "tiny.bin",
                    "size": 5,
                    "fileType": "application/octet-stream"
                }
            }
        });
        let mut s2 = TcpStream::connect(&host).unwrap();
        http::write_request_bytes(
            &mut s2,
            "POST",
            "/api/localsend/v2/prepare-upload",
            &host,
            Some("application/json"),
            &serde_json::to_vec(&wrong_size_prepare).unwrap(),
        )
        .unwrap();
        let mut reader2 = BufReader::new(s2);
        let head2 = http::read_response_head(&mut reader2).unwrap();
        assert_eq!(head2.status, 200);
        let body2 =
            http::read_body_bytes(&mut reader2, head2.content_length, head2.chunked, 4096).unwrap();
        let prepared2: PrepareUploadResponse = serde_json::from_slice(&body2).unwrap();
        approver2.join().unwrap();

        let mut oversize = TcpStream::connect(&host).unwrap();
        let upload_path2 = format!(
            "/api/localsend/v2/upload?sessionId={}&fileId=f1&token={}",
            prepared2.session_id, prepared2.files["f1"]
        );
        write!(
            oversize,
            "POST {upload_path2} HTTP/1.1\r\nHost: {host}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n14\r\n01234567890123456789\r\n0\r\n\r\n"
        )
        .unwrap();
        oversize.flush().unwrap();
        let over_head = http::read_response_head(&mut BufReader::new(oversize)).unwrap();
        assert_eq!(over_head.status, 422);
        assert_eq!(std::fs::read_dir(&dst).unwrap().count(), 0);
        rx.stop();
    }

    #[test]
    fn wrong_pin_attempts_are_rate_limited_with_429_and_pins_use_os_randomness() {
        let mut pins = std::collections::HashSet::new();
        for _ in 0..32 {
            let pin = generate_pin().unwrap();
            assert_eq!(pin.len(), 4);
            assert!(pin.bytes().all(|b| b.is_ascii_digit()));
            pins.insert(pin);
        }
        assert!(pins.len() > 1);

        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("dst");
        std::fs::create_dir(&dst).unwrap();
        let src = dir.path().join("note.txt");
        std::fs::write(&src, b"secret").unwrap();

        let mut rx = loopback_receiver(&dst, Some("7391"), Protocol::Https);
        let peer = peer_for(&rx);
        let cancel = AtomicBool::new(false);

        for _ in 0..MAX_PIN_ATTEMPTS {
            let err = send_files(
                &peer,
                "Guesser",
                std::slice::from_ref(&src),
                Some("0000"),
                &cancel,
                |_| {},
            )
            .unwrap_err();
            assert_eq!(err, LocalSendError::PinRequired);
        }

        let blocked = send_files(
            &peer,
            "Guesser",
            std::slice::from_ref(&src),
            Some("7391"),
            &cancel,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(blocked, LocalSendError::TooManyRequests);
        rx.stop();
    }

    #[test]
    fn localsend_handles_non_utf8_paths_without_wire_name_collision() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();

        let f1 = src.join(OsString::from_vec(b"clip\xff.bin".to_vec()));
        let f2 = src.join(OsString::from_vec(b"clip\xfe.bin".to_vec()));
        std::fs::write(&f1, b"alpha-data").unwrap();
        std::fs::write(&f2, b"beta-data").unwrap();

        let mut rx = loopback_receiver(&dst, None, Protocol::Https);
        let peer = peer_for(&rx);
        let events = rx.events().clone();
        let approve_dest = dst.clone();
        let approver = std::thread::spawn(move || {
            let mut saved = None;
            for ev in events {
                match ev {
                    ReceiverEvent::Offer(offer) => {
                        assert_eq!(offer.files.len(), 2);
                        assert_ne!(offer.files[0].display_name, offer.files[1].display_name);
                        offer
                            .decision
                            .send(OfferDecision::Accept {
                                dest_dir: approve_dest.clone(),
                                cancel: Arc::new(AtomicBool::new(false)),
                            })
                            .unwrap();
                    }
                    ReceiverEvent::Completed { saved_files, .. } => {
                        saved = Some(saved_files);
                        break;
                    }
                    _ => {}
                }
            }
            saved
        });

        let cancel = AtomicBool::new(false);
        send_files(&peer, "Laptop", &[f1, f2], None, &cancel, |_| {}).unwrap();
        let saved = approver.join().unwrap().unwrap();
        assert_eq!(saved.len(), 2);
        let mut contents: Vec<Vec<u8>> = saved.iter().map(|p| std::fs::read(p).unwrap()).collect();
        contents.sort();
        assert_eq!(
            contents,
            vec![b"alpha-data".to_vec(), b"beta-data".to_vec()]
        );
        rx.stop();
    }

    #[test]
    fn cancelling_accepted_receive_aborts_upload_and_leaves_no_files() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("big.bin");
        let dst = dir.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(&src, vec![0xABu8; 8 * 1024 * 1024]).unwrap();

        let mut rx = loopback_receiver(&dst, None, Protocol::Https);
        let peer = peer_for(&rx);
        let rx_cancel = Arc::new(AtomicBool::new(false));
        let cancel_on_progress = rx_cancel.clone();
        let events = rx.events().clone();
        let approve_dest = dst.clone();
        let approver = std::thread::spawn(move || {
            let mut saw_cancelled = false;
            for ev in events {
                match ev {
                    ReceiverEvent::Offer(offer) => {
                        offer
                            .decision
                            .send(OfferDecision::Accept {
                                dest_dir: approve_dest.clone(),
                                cancel: cancel_on_progress.clone(),
                            })
                            .unwrap();
                    }
                    ReceiverEvent::Progress { .. } => {
                        cancel_on_progress.store(true, Ordering::Release);
                    }
                    ReceiverEvent::Failed { cancelled, .. } => {
                        saw_cancelled = cancelled;
                        break;
                    }
                    ReceiverEvent::Completed { .. } => break,
                    _ => {}
                }
            }
            saw_cancelled
        });

        let send_cancel = AtomicBool::new(false);
        let send_res = send_files(&peer, "Sender", &[src], None, &send_cancel, |progress| {
            while progress.done_bytes > 0 && !rx_cancel.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
        });
        let saw_cancelled = approver.join().unwrap();
        assert!(send_res.is_err());
        assert!(saw_cancelled);
        assert_eq!(std::fs::read_dir(&dst).unwrap().count(), 0);
        rx.stop();
    }

    #[test]
    fn only_an_accepted_sender_gone_quiet_too_long_is_let_go() {
        let dir = tempfile::tempdir().unwrap();
        let mut rx = loopback_receiver(dir.path(), None, Protocol::Http);
        let begun = Instant::now();
        let cancel = Arc::new(AtomicBool::new(false));
        *rx.shared.session.lock().unwrap() = Some(ActiveSession {
            session_id: "quiet".into(),
            sender_alias: "Ghost".into(),
            dest_dir: dir.path().into(),
            cancel: cancel.clone(),
            pending_approval: true,
            last_activity: begun,
            total_bytes: 10,
            done_bytes: 0,
            total_items: 1,
            done_items: 0,
            files: HashMap::new(),
            saved_files: Vec::new(),
        });
        let waiting = || rx.shared.session.lock().unwrap().is_some();
        let limit = begun + DEFAULT_SESSION_IDLE_TIMEOUT;
        expire_stale_session(&rx.shared, limit);
        assert!(waiting());
        rx.shared
            .session
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .pending_approval = false;
        expire_stale_session(&rx.shared, limit - Duration::from_millis(1));
        assert!(waiting() && !cancel.load(Ordering::Acquire));
        expire_stale_session(&rx.shared, limit);
        assert!(!waiting() && cancel.load(Ordering::Acquire));
        assert!(matches!(
            rx.events().recv().unwrap(),
            ReceiverEvent::Failed {
                cancelled: false,
                ..
            }
        ));
        rx.stop();
    }

    #[test]
    fn a_file_being_received_cannot_be_sent_twice() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();

        let prepare = serde_json::json!({
            "info": {
                "alias": "Ghost",
                "version": "2.0",
                "fingerprint": "ghost",
                "port": 53317,
                "protocol": "http"
            },
            "files": {
                "f1": {
                    "id": "f1",
                    "fileName": "never-sent.txt",
                    "size": 10,
                    "fileType": "text/plain"
                }
            }
        });
        let mut rx2 = loopback_receiver(&dst, None, Protocol::Http);
        let host2 = format!("127.0.0.1:{}", rx2.port);
        let events2 = rx2.events().clone();
        let dst2 = dst.clone();
        let approver2 = std::thread::spawn(move || {
            for ev in events2 {
                if let ReceiverEvent::Offer(offer) = ev {
                    offer
                        .decision
                        .send(OfferDecision::Accept {
                            dest_dir: dst2.clone(),
                            cancel: Arc::new(AtomicBool::new(false)),
                        })
                        .unwrap();
                    break;
                }
            }
        });
        let mut s2 = TcpStream::connect(&host2).unwrap();
        http::write_request_bytes(
            &mut s2,
            "POST",
            "/api/localsend/v2/prepare-upload",
            &host2,
            Some("application/json"),
            &serde_json::to_vec(&prepare).unwrap(),
        )
        .unwrap();
        let mut reader2 = BufReader::new(s2);
        let head2 = http::read_response_head(&mut reader2).unwrap();
        assert_eq!(head2.status, 200);
        let body2 =
            http::read_body_bytes(&mut reader2, head2.content_length, head2.chunked, 4096).unwrap();
        let prepared2: PrepareUploadResponse = serde_json::from_slice(&body2).unwrap();
        approver2.join().unwrap();

        let upload_path = format!(
            "/api/localsend/v2/upload?sessionId={}&fileId=f1&token={}",
            prepared2.session_id, prepared2.files["f1"]
        );
        let mut first = TcpStream::connect(&host2).unwrap();
        write!(
            first,
            "POST {upload_path} HTTP/1.1\r\nHost: {host2}\r\nContent-Length: 10\r\nConnection: close\r\n\r\n12345"
        )
        .unwrap();
        first.flush().unwrap();
        let begun = || {
            let session = rx2.shared.session.lock().unwrap();
            session.as_ref().unwrap().files["f1"].in_progress
        };
        while !begun() {
            std::thread::yield_now();
        }

        let mut dup = TcpStream::connect(&host2).unwrap();
        write!(
            dup,
            "POST {upload_path} HTTP/1.1\r\nHost: {host2}\r\nContent-Length: 10\r\nConnection: close\r\n\r\n1234567890"
        )
        .unwrap();
        dup.flush().unwrap();
        let dup_head = http::read_response_head(&mut BufReader::new(dup)).unwrap();
        assert_eq!(dup_head.status, 403);

        first.write_all(b"67890").unwrap();
        first.flush().unwrap();
        let first_head = http::read_response_head(&mut BufReader::new(first)).unwrap();
        assert_eq!(first_head.status, 200);
        assert_eq!(std::fs::read_dir(&dst).unwrap().count(), 1);
        rx2.stop();
    }

    #[test]
    fn route_table_detects_loopback_only_vs_lan() {
        let lo_only_v4 = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n\
                          lo\t0000007F\t00000000\t0001\t0\t0\t0\t000000FF\t0\t0\t0\n";
        let lo_only_v6 = "00000000000000000000000000000001 80 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000000 00000000 00000001 lo\n";
        assert!(!route_table_has_lan(lo_only_v4, lo_only_v6));
        assert!(!route_table_has_lan("", ""));

        let with_wifi_v4 = "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n\
                            wlan0\t0001A8C0\t00000000\t0001\t0\t0\t600\t00FFFFFF\t0\t0\t0\n";
        assert!(route_table_has_lan(with_wifi_v4, lo_only_v6));
    }

    type ReceivedFiles = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

    struct CustomHttpPeer {
        port: u16,
        connections: Arc<AtomicUsize>,
        received: ReceivedFiles,
        handle: std::thread::JoinHandle<()>,
    }

    fn run_custom_http_peer(force_close_header: bool) -> CustomHttpPeer {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let connections = Arc::new(AtomicUsize::new(0));
        let received = Arc::new(Mutex::new(Vec::new()));
        let conn_count = connections.clone();
        let received_out = received.clone();
        let handle = std::thread::spawn(move || {
            let mut uploaded_count = 0usize;
            let mut file_names = HashMap::<String, String>::new();
            while let Ok((stream, _)) = listener.accept() {
                conn_count.fetch_add(1, Ordering::Relaxed);
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                let mut reader = BufReader::new(stream);
                while let Ok(Some(req)) = http::read_request_head(&mut reader) {
                    if req.path == "/api/localsend/v2/prepare-upload" {
                        let body = http::read_body_bytes(
                            &mut reader,
                            req.content_length,
                            req.chunked,
                            MAX_JSON_BYTES,
                        )
                        .unwrap();
                        let prepare: PrepareUploadRequest = serde_json::from_slice(&body).unwrap();
                        let mut tokens = BTreeMap::new();
                        for (id, meta) in prepare.files {
                            file_names.insert(id.clone(), meta.file_name);
                            tokens.insert(id.clone(), format!("tok-{id}"));
                        }
                        let resp = serde_json::to_vec(&PrepareUploadResponse {
                            session_id: "sess-1".into(),
                            files: tokens,
                        })
                        .unwrap();
                        let keep = !force_close_header && req.keep_alive;
                        http::write_json_response_with_connection(
                            reader.get_mut(),
                            200,
                            &resp,
                            keep,
                        )
                        .unwrap();
                        if !keep {
                            break;
                        }
                    } else if req.path == "/api/localsend/v2/upload" {
                        let body = http::read_body_bytes(
                            &mut reader,
                            req.content_length,
                            req.chunked,
                            MAX_JSON_BYTES,
                        )
                        .unwrap();
                        let file_id = req.query.get("fileId").cloned().unwrap_or_default();
                        let name = file_names.get(&file_id).cloned().unwrap_or(file_id);
                        received_out.lock().unwrap().push((name, body));
                        uploaded_count += 1;
                        let keep = !force_close_header && req.keep_alive;
                        let _ =
                            http::write_empty_response_with_connection(reader.get_mut(), 200, keep);
                        if !keep {
                            break;
                        }
                    } else if req.path == "/api/localsend/v2/cancel" {
                        let _ = http::read_body_bytes(
                            &mut reader,
                            req.content_length,
                            req.chunked,
                            4096,
                        );
                        let _ = http::write_empty_response(reader.get_mut(), 200);
                        break;
                    } else {
                        let _ = http::write_empty_response(reader.get_mut(), 404);
                        break;
                    }
                    if uploaded_count >= file_names.len() && !file_names.is_empty() {
                        break;
                    }
                }
                if uploaded_count >= file_names.len() && !file_names.is_empty() {
                    break;
                }
            }
        });
        CustomHttpPeer {
            port,
            connections,
            received,
            handle,
        }
    }

    #[test]
    fn send_files_reconnects_when_peer_replies_connection_close() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = Vec::new();
        for i in 0..4 {
            let p = dir.path().join(format!("item_{i}.txt"));
            std::fs::write(&p, format!("payload-{i}")).unwrap();
            paths.push(p);
        }
        let server = run_custom_http_peer(true);
        let peer = LocalSendPeer {
            alias: "Legacy Peer".into(),
            device_model: "Phone".into(),
            device_type: "mobile".into(),
            fingerprint: String::new(),
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: server.port,
            protocol: Protocol::Http,
        };
        let cancel = AtomicBool::new(false);
        let sent = send_files(&peer, "Sender", &paths, None, &cancel, |_| {}).unwrap();
        server.handle.join().unwrap();
        assert_eq!(sent, 4 * 9);
        assert_eq!(server.connections.load(Ordering::Relaxed), 5);
        assert_eq!(server.received.lock().unwrap().len(), 4);
    }

    #[test]
    fn send_files_recovers_when_peer_drops_idle_keep_alive_connection_mid_batch() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let received = Arc::new(Mutex::new(Vec::<String>::new()));
        let received_out = received.clone();
        let server = std::thread::spawn(move || {
            let mut file_names = HashMap::<String, String>::new();
            let mut conn_idx = 0usize;
            while let Ok((stream, _)) = listener.accept() {
                conn_idx += 1;
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                let mut reader = BufReader::new(stream);
                while let Ok(Some(req)) = http::read_request_head(&mut reader) {
                    if req.path == "/api/localsend/v2/prepare-upload" {
                        let body = http::read_body_bytes(
                            &mut reader,
                            req.content_length,
                            req.chunked,
                            MAX_JSON_BYTES,
                        )
                        .unwrap();
                        let prepare: PrepareUploadRequest = serde_json::from_slice(&body).unwrap();
                        let mut tokens = BTreeMap::new();
                        for (id, meta) in prepare.files {
                            file_names.insert(id.clone(), meta.file_name);
                            tokens.insert(id.clone(), format!("tok-{id}"));
                        }
                        let resp = serde_json::to_vec(&PrepareUploadResponse {
                            session_id: "sess-drop".into(),
                            files: tokens,
                        })
                        .unwrap();
                        http::write_json_response_with_connection(
                            reader.get_mut(),
                            200,
                            &resp,
                            true,
                        )
                        .unwrap();
                    } else if req.path == "/api/localsend/v2/upload" {
                        if conn_idx == 1 && received_out.lock().unwrap().len() == 1 {
                            drop(reader);
                            break;
                        }
                        let _ = http::read_body_bytes(
                            &mut reader,
                            req.content_length,
                            req.chunked,
                            MAX_JSON_BYTES,
                        )
                        .unwrap();
                        let file_id = req.query.get("fileId").cloned().unwrap_or_default();
                        let name = file_names.get(&file_id).cloned().unwrap_or(file_id);
                        received_out.lock().unwrap().push(name);
                        let keep = req.keep_alive && received_out.lock().unwrap().len() < 3;
                        let _ =
                            http::write_empty_response_with_connection(reader.get_mut(), 200, keep);
                        if !keep {
                            break;
                        }
                    } else {
                        let _ = http::write_empty_response(reader.get_mut(), 404);
                        break;
                    }
                }
                if received_out.lock().unwrap().len() >= 3 {
                    break;
                }
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let mut paths = Vec::new();
        for i in 0..3 {
            let p = dir.path().join(format!("mid_{i}.txt"));
            std::fs::write(&p, b"hello").unwrap();
            paths.push(p);
        }
        let peer = LocalSendPeer {
            alias: "Flaky Peer".into(),
            device_model: "Phone".into(),
            device_type: "mobile".into(),
            fingerprint: String::new(),
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port,
            protocol: Protocol::Http,
        };
        let cancel = AtomicBool::new(false);
        let sent = send_files(&peer, "Sender", &paths, None, &cancel, |_| {}).unwrap();
        server.join().unwrap();
        assert_eq!(sent, 15);
        assert_eq!(received.lock().unwrap().len(), 3);
    }

    #[test]
    fn send_files_reuses_single_connection_when_peer_supports_keep_alive() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = Vec::new();
        for i in 0..5 {
            let p = dir.path().join(format!("ka_{i}.txt"));
            std::fs::write(&p, format!("chunk-{i}")).unwrap();
            paths.push(p);
        }
        let server = run_custom_http_peer(false);
        let peer = LocalSendPeer {
            alias: "KeepAlive Peer".into(),
            device_model: "Linux".into(),
            device_type: "desktop".into(),
            fingerprint: String::new(),
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: server.port,
            protocol: Protocol::Http,
        };
        let cancel = AtomicBool::new(false);
        let sent = send_files(&peer, "Sender", &paths, None, &cancel, |_| {}).unwrap();
        server.handle.join().unwrap();
        assert_eq!(sent, 5 * 7);
        assert_eq!(server.connections.load(Ordering::Relaxed), 1);
        assert_eq!(server.received.lock().unwrap().len(), 5);
    }

    #[test]
    fn receiver_stop_wakes_immediately_and_progress_events_are_throttled() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("large.bin");
        let dst = dir.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        let size = 4 * 1024 * 1024usize;
        std::fs::write(&src, vec![0x5Au8; size]).unwrap();

        let mut rx = loopback_receiver(&dst, None, Protocol::Https);
        let peer = peer_for(&rx);
        let events = rx.events().clone();
        let approve_dest = dst.clone();
        let watcher = std::thread::spawn(move || {
            let mut count = 0usize;
            let mut saw_final = false;
            for ev in events {
                match ev {
                    ReceiverEvent::Offer(offer) => {
                        offer
                            .decision
                            .send(OfferDecision::Accept {
                                dest_dir: approve_dest.clone(),
                                cancel: Arc::new(AtomicBool::new(false)),
                            })
                            .unwrap();
                    }
                    ReceiverEvent::Progress { progress, .. } => {
                        count += 1;
                        if progress.done_bytes == size as u64 {
                            saw_final = true;
                        }
                    }
                    ReceiverEvent::Completed { .. } => break,
                    _ => {}
                }
            }
            (count, saw_final)
        });

        let cancel = AtomicBool::new(false);
        send_files(&peer, "Sender", &[src], None, &cancel, |_| {}).unwrap();
        let (count, saw_final) = watcher.join().unwrap();
        assert!(saw_final);
        assert!(
            count <= 20,
            "expected throttled progress events, got {count}"
        );

        let stop_started = Instant::now();
        rx.stop();
        assert!(
            stop_started.elapsed() < Duration::from_millis(50),
            "stop took {:?}",
            stop_started.elapsed()
        );
    }

    #[test]
    fn connect_peer_times_out_when_peer_stalls_response() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stall_done = Arc::new(AtomicBool::new(false));
        let flag = stall_done.clone();
        let server = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                while !flag.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                drop(stream);
            }
        });
        let peer = LocalSendPeer {
            alias: "Slow Peer".into(),
            device_model: "Linux".into(),
            device_type: "desktop".into(),
            fingerprint: String::new(),
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port,
            protocol: Protocol::Http,
        };
        let mut transport = connect_peer(&peer, Duration::from_millis(40)).unwrap();
        http::write_request_bytes(
            &mut transport,
            "GET",
            "/api/localsend/v2/info",
            &format!("127.0.0.1:{port}"),
            None,
            &[],
        )
        .unwrap();
        let started = Instant::now();
        let err = http::read_response_head(&mut BufReader::new(transport)).unwrap_err();
        let elapsed = started.elapsed();
        stall_done.store(true, Ordering::Release);
        server.join().unwrap();
        assert!(matches!(
            err.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ));
        assert!(elapsed < Duration::from_millis(500));
    }

    #[test]
    fn send_files_handles_http_1_0_and_mixed_connection_close_headers() {
        for (label, response_line, conn_hdr) in [
            ("http10", "HTTP/1.0 200 OK", ""),
            (
                "mixed_close",
                "HTTP/1.1 200 OK",
                "Connection: close, keep-alive\r\n",
            ),
            (
                "dup_close",
                "HTTP/1.1 200 OK",
                "Connection: Keep-Alive\r\nConnection: ClOsE\r\n",
            ),
        ] {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let conns = Arc::new(AtomicUsize::new(0));
            let received = Arc::new(Mutex::new(Vec::<(String, Vec<u8>)>::new()));
            let conns_t = conns.clone();
            let rec_t = received.clone();
            let response_line = response_line.to_string();
            let conn_hdr = conn_hdr.to_string();
            let server = std::thread::spawn(move || {
                let mut names = HashMap::<String, String>::new();
                while let Ok((stream, _)) = listener.accept() {
                    conns_t.fetch_add(1, Ordering::Relaxed);
                    let _ = stream.set_nodelay(true);
                    let mut reader = BufReader::new(stream);
                    let Ok(Some(req)) = http::read_request_head(&mut reader) else {
                        break;
                    };
                    if req.path == "/api/localsend/v2/prepare-upload" {
                        let body = http::read_body_bytes(
                            &mut reader,
                            req.content_length,
                            req.chunked,
                            MAX_JSON_BYTES,
                        )
                        .unwrap();
                        let prepare: PrepareUploadRequest = serde_json::from_slice(&body).unwrap();
                        let mut tokens = BTreeMap::new();
                        for (id, meta) in prepare.files {
                            names.insert(id.clone(), meta.file_name);
                            tokens.insert(id.clone(), format!("tok-{id}"));
                        }
                        let resp = serde_json::to_vec(&PrepareUploadResponse {
                            session_id: "sess-compat".into(),
                            files: tokens,
                        })
                        .unwrap();
                        write!(
                            reader.get_mut(),
                            "{response_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{conn_hdr}\r\n",
                            resp.len()
                        )
                        .unwrap();
                        reader.get_mut().write_all(&resp).unwrap();
                        reader.get_mut().flush().unwrap();
                    } else if req.path == "/api/localsend/v2/upload" {
                        let body = http::read_body_bytes(
                            &mut reader,
                            req.content_length,
                            req.chunked,
                            MAX_JSON_BYTES,
                        )
                        .unwrap();
                        let file_id = req.query.get("fileId").cloned().unwrap_or_default();
                        let name = names.get(&file_id).cloned().unwrap_or(file_id);
                        rec_t.lock().unwrap().push((name, body));
                        write!(
                            reader.get_mut(),
                            "{response_line}\r\nContent-Length: 0\r\n{conn_hdr}\r\n"
                        )
                        .unwrap();
                        reader.get_mut().flush().unwrap();
                        if rec_t.lock().unwrap().len() >= names.len() {
                            break;
                        }
                    }
                }
            });

            let dir = tempfile::tempdir().unwrap();
            let mut paths = Vec::new();
            for i in 0..3 {
                let p = dir.path().join(format!("{label}_{i}.bin"));
                std::fs::write(&p, format!("data-{label}-{i}")).unwrap();
                paths.push(p);
            }
            let peer = LocalSendPeer {
                alias: label.into(),
                device_model: "Legacy".into(),
                device_type: "mobile".into(),
                fingerprint: String::new(),
                address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port,
                protocol: Protocol::Http,
            };
            let cancel = AtomicBool::new(false);
            send_files(&peer, "Sender", &paths, None, &cancel, |_| {}).unwrap();
            server.join().unwrap();
            assert_eq!(conns.load(Ordering::Relaxed), 4, "{label}");
            assert_eq!(received.lock().unwrap().len(), 3, "{label}");
        }
    }

    #[test]
    fn send_files_recovers_from_tls_close_notify_mid_batch_from_byte_zero() {
        let identity = Identity::generate().unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let cfg = identity.server_config.clone();
        let received = Arc::new(Mutex::new(Vec::<(String, Vec<u8>)>::new()));
        let rec_t = received.clone();
        let conns = Arc::new(AtomicUsize::new(0));
        let conns_t = conns.clone();
        let server = std::thread::spawn(move || {
            let mut names = HashMap::<String, String>::new();
            let mut closed_once = false;
            while let Ok((stream, _)) = listener.accept() {
                conns_t.fetch_add(1, Ordering::Relaxed);
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                let conn = ServerConnection::new(cfg.clone()).unwrap();
                let mut reader = BufReader::new(ServerTransport::Tls(Box::new(StreamOwned::new(
                    conn, stream,
                ))));
                while let Ok(Some(req)) = http::read_request_head(&mut reader) {
                    if req.path == "/api/localsend/v2/prepare-upload" {
                        let body = http::read_body_bytes(
                            &mut reader,
                            req.content_length,
                            req.chunked,
                            MAX_JSON_BYTES,
                        )
                        .unwrap();
                        let prepare: PrepareUploadRequest = serde_json::from_slice(&body).unwrap();
                        let mut tokens = BTreeMap::new();
                        for (id, meta) in prepare.files {
                            names.insert(id.clone(), meta.file_name);
                            tokens.insert(id.clone(), format!("tok-{id}"));
                        }
                        let resp = serde_json::to_vec(&PrepareUploadResponse {
                            session_id: "sess-tls-eof".into(),
                            files: tokens,
                        })
                        .unwrap();
                        http::write_json_response_with_connection(
                            reader.get_mut(),
                            200,
                            &resp,
                            true,
                        )
                        .unwrap();
                    } else if req.path == "/api/localsend/v2/upload" {
                        if !closed_once && rec_t.lock().unwrap().len() == 1 {
                            closed_once = true;
                            if let ServerTransport::Tls(tls) = reader.get_mut() {
                                tls.conn.send_close_notify();
                                let _ = tls.conn.complete_io(&mut tls.sock);
                            }
                            break;
                        }
                        let body = http::read_body_bytes(
                            &mut reader,
                            req.content_length,
                            req.chunked,
                            MAX_JSON_BYTES,
                        )
                        .unwrap();
                        let file_id = req.query.get("fileId").cloned().unwrap_or_default();
                        let name = names.get(&file_id).cloned().unwrap_or(file_id);
                        rec_t.lock().unwrap().push((name, body));
                        let keep = rec_t.lock().unwrap().len() < 3;
                        http::write_empty_response_with_connection(reader.get_mut(), 200, keep)
                            .unwrap();
                        if !keep {
                            break;
                        }
                    }
                }
                if rec_t.lock().unwrap().len() >= 3 {
                    break;
                }
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let mut expected = Vec::new();
        let mut paths = Vec::new();
        for i in 0..3 {
            let p = dir.path().join(format!("tls_{i}.bin"));
            let data = vec![(0x10 + i) as u8; 16 * 1024];
            std::fs::write(&p, &data).unwrap();
            expected.push((format!("tls_{i}.bin"), data));
            paths.push(p);
        }
        let peer = LocalSendPeer {
            alias: "TLS Peer".into(),
            device_model: "Linux".into(),
            device_type: "desktop".into(),
            fingerprint: identity.fingerprint,
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port,
            protocol: Protocol::Https,
        };
        let cancel = AtomicBool::new(false);
        let sent = send_files(&peer, "Sender", &paths, None, &cancel, |_| {}).unwrap();
        server.join().unwrap();
        assert_eq!(sent, 3 * 16 * 1024);
        assert_eq!(conns.load(Ordering::Relaxed), 2);
        let mut got = received.lock().unwrap().clone();
        got.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(got, expected);
    }

    #[test]
    fn send_files_does_not_retry_non_200_or_partial_head_or_fresh_drop() {
        {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let upload_hits = Arc::new(AtomicUsize::new(0));
            let hits_t = upload_hits.clone();
            let server = std::thread::spawn(move || {
                if let Ok((stream, _)) = listener.accept() {
                    let mut reader = BufReader::new(stream);
                    while let Ok(Some(req)) = http::read_request_head(&mut reader) {
                        if req.path == "/api/localsend/v2/prepare-upload" {
                            let body = http::read_body_bytes(
                                &mut reader,
                                req.content_length,
                                req.chunked,
                                MAX_JSON_BYTES,
                            )
                            .unwrap();
                            let prepare: PrepareUploadRequest =
                                serde_json::from_slice(&body).unwrap();
                            let tokens = prepare
                                .files
                                .into_keys()
                                .map(|id| (id.clone(), format!("tok-{id}")))
                                .collect();
                            let resp = serde_json::to_vec(&PrepareUploadResponse {
                                session_id: "sess-err".into(),
                                files: tokens,
                            })
                            .unwrap();
                            http::write_json_response_with_connection(
                                reader.get_mut(),
                                200,
                                &resp,
                                true,
                            )
                            .unwrap();
                        } else if req.path == "/api/localsend/v2/upload" {
                            hits_t.fetch_add(1, Ordering::Relaxed);
                            let _ = http::read_body_bytes(
                                &mut reader,
                                req.content_length,
                                req.chunked,
                                MAX_JSON_BYTES,
                            )
                            .unwrap();
                            let body = vec![b'x'; 2048];
                            write!(
                                reader.get_mut(),
                                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                                body.len()
                            )
                            .unwrap();
                            let _ = reader.get_mut().write_all(&body[..128]);
                            let _ = reader.get_mut().flush();
                            break;
                        }
                    }
                }
            });
            let dir = tempfile::tempdir().unwrap();
            let f1 = dir.path().join("a.txt");
            let f2 = dir.path().join("b.txt");
            std::fs::write(&f1, b"one").unwrap();
            std::fs::write(&f2, b"two").unwrap();
            let peer = LocalSendPeer {
                alias: "Err Peer".into(),
                device_model: "Linux".into(),
                device_type: "desktop".into(),
                fingerprint: String::new(),
                address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port,
                protocol: Protocol::Http,
            };
            let err = send_files(
                &peer,
                "Sender",
                &[f1, f2],
                None,
                &AtomicBool::new(false),
                |_| {},
            )
            .unwrap_err();
            server.join().unwrap();
            assert!(err.to_string().contains("500"), "{err}");
            assert_eq!(upload_hits.load(Ordering::Relaxed), 1);
        }

        {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let upload_hits = Arc::new(AtomicUsize::new(0));
            let hits_t = upload_hits.clone();
            let server = std::thread::spawn(move || {
                if let Ok((stream, _)) = listener.accept() {
                    let mut reader = BufReader::new(stream);
                    while let Ok(Some(req)) = http::read_request_head(&mut reader) {
                        if req.path == "/api/localsend/v2/prepare-upload" {
                            let body = http::read_body_bytes(
                                &mut reader,
                                req.content_length,
                                req.chunked,
                                MAX_JSON_BYTES,
                            )
                            .unwrap();
                            let prepare: PrepareUploadRequest =
                                serde_json::from_slice(&body).unwrap();
                            let tokens = prepare
                                .files
                                .into_keys()
                                .map(|id| (id.clone(), format!("tok-{id}")))
                                .collect();
                            let resp = serde_json::to_vec(&PrepareUploadResponse {
                                session_id: "sess-partial".into(),
                                files: tokens,
                            })
                            .unwrap();
                            http::write_json_response_with_connection(
                                reader.get_mut(),
                                200,
                                &resp,
                                true,
                            )
                            .unwrap();
                        } else if req.path == "/api/localsend/v2/upload" {
                            hits_t.fetch_add(1, Ordering::Relaxed);
                            let _ = http::read_body_bytes(
                                &mut reader,
                                req.content_length,
                                req.chunked,
                                MAX_JSON_BYTES,
                            )
                            .unwrap();
                            let _ = reader.get_mut().write_all(b"HTTP/1.1 200");
                            let _ = reader.get_mut().flush();
                            break;
                        }
                    }
                }
            });
            let dir = tempfile::tempdir().unwrap();
            let f1 = dir.path().join("only.txt");
            std::fs::write(&f1, b"one").unwrap();
            let peer = LocalSendPeer {
                alias: "Partial Peer".into(),
                device_model: "Linux".into(),
                device_type: "desktop".into(),
                fingerprint: String::new(),
                address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port,
                protocol: Protocol::Http,
            };
            assert!(
                send_files(
                    &peer,
                    "Sender",
                    &[f1],
                    None,
                    &AtomicBool::new(false),
                    |_| {}
                )
                .is_err()
            );
            server.join().unwrap();
            assert_eq!(upload_hits.load(Ordering::Relaxed), 1);
        }

        {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let upload_hits = Arc::new(AtomicUsize::new(0));
            let hits_t = upload_hits.clone();
            let server = std::thread::spawn(move || {
                while let Ok((stream, _)) = listener.accept() {
                    let mut reader = BufReader::new(stream);
                    let Ok(Some(req)) = http::read_request_head(&mut reader) else {
                        break;
                    };
                    if req.path == "/api/localsend/v2/prepare-upload" {
                        let body = http::read_body_bytes(
                            &mut reader,
                            req.content_length,
                            req.chunked,
                            MAX_JSON_BYTES,
                        )
                        .unwrap();
                        let prepare: PrepareUploadRequest = serde_json::from_slice(&body).unwrap();
                        let tokens = prepare
                            .files
                            .into_keys()
                            .map(|id| (id.clone(), format!("tok-{id}")))
                            .collect();
                        let resp = serde_json::to_vec(&PrepareUploadResponse {
                            session_id: "sess-fresh-drop".into(),
                            files: tokens,
                        })
                        .unwrap();
                        http::write_json_response_with_connection(
                            reader.get_mut(),
                            200,
                            &resp,
                            false,
                        )
                        .unwrap();
                    } else if req.path == "/api/localsend/v2/upload" {
                        hits_t.fetch_add(1, Ordering::Relaxed);
                        break;
                    }
                }
            });
            let dir = tempfile::tempdir().unwrap();
            let f1 = dir.path().join("fresh.txt");
            std::fs::write(&f1, b"one").unwrap();
            let peer = LocalSendPeer {
                alias: "Fresh Drop Peer".into(),
                device_model: "Linux".into(),
                device_type: "desktop".into(),
                fingerprint: String::new(),
                address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port,
                protocol: Protocol::Http,
            };
            assert!(
                send_files(
                    &peer,
                    "Sender",
                    &[f1],
                    None,
                    &AtomicBool::new(false),
                    |_| {}
                )
                .is_err()
            );
            server.join().unwrap();
            assert_eq!(upload_hits.load(Ordering::Relaxed), 1);
        }
    }

    #[test]
    fn send_files_never_reuses_chunked_or_unknown_length_or_truncated_body() {
        for mode in ["chunked", "unknown_length", "truncated"] {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let conns = Arc::new(AtomicUsize::new(0));
            let conns_t = conns.clone();
            let server = std::thread::spawn(move || {
                let mut uploaded = 0usize;
                while let Ok((stream, _)) = listener.accept() {
                    conns_t.fetch_add(1, Ordering::Relaxed);
                    let mut reader = BufReader::new(stream);
                    while let Ok(Some(req)) = http::read_request_head(&mut reader) {
                        if req.path == "/api/localsend/v2/prepare-upload" {
                            let body = http::read_body_bytes(
                                &mut reader,
                                req.content_length,
                                req.chunked,
                                MAX_JSON_BYTES,
                            )
                            .unwrap();
                            let prepare: PrepareUploadRequest =
                                serde_json::from_slice(&body).unwrap();
                            let tokens = prepare
                                .files
                                .into_keys()
                                .map(|id| (id.clone(), format!("tok-{id}")))
                                .collect();
                            let resp = serde_json::to_vec(&PrepareUploadResponse {
                                session_id: "sess-frame".into(),
                                files: tokens,
                            })
                            .unwrap();
                            http::write_json_response_with_connection(
                                reader.get_mut(),
                                200,
                                &resp,
                                false,
                            )
                            .unwrap();
                            break;
                        } else if req.path == "/api/localsend/v2/upload" {
                            let _ = http::read_body_bytes(
                                &mut reader,
                                req.content_length,
                                req.chunked,
                                MAX_JSON_BYTES,
                            )
                            .unwrap();
                            uploaded += 1;
                            match mode {
                                "chunked" => {
                                    write!(
                                        reader.get_mut(),
                                        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n0\r\n\r\n"
                                    )
                                    .unwrap();
                                }
                                "unknown_length" => {
                                    write!(
                                        reader.get_mut(),
                                        "HTTP/1.1 200 OK\r\nConnection: keep-alive\r\n\r\n"
                                    )
                                    .unwrap();
                                }
                                _ => {
                                    write!(
                                        reader.get_mut(),
                                        "HTTP/1.1 200 OK\r\nContent-Length: 50\r\nConnection: keep-alive\r\n\r\nshort"
                                    )
                                    .unwrap();
                                }
                            }
                            let _ = reader.get_mut().flush();
                            break;
                        }
                    }
                    if uploaded >= 2 {
                        break;
                    }
                }
            });

            let dir = tempfile::tempdir().unwrap();
            let f1 = dir.path().join("f1.txt");
            let f2 = dir.path().join("f2.txt");
            std::fs::write(&f1, b"alpha").unwrap();
            std::fs::write(&f2, b"beta").unwrap();
            let peer = LocalSendPeer {
                alias: mode.into(),
                device_model: "Linux".into(),
                device_type: "desktop".into(),
                fingerprint: String::new(),
                address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port,
                protocol: Protocol::Http,
            };
            let sent = send_files(
                &peer,
                "Sender",
                &[f1, f2],
                None,
                &AtomicBool::new(false),
                |_| {},
            )
            .unwrap();
            server.join().unwrap();
            assert_eq!(sent, 9, "{mode}");
            assert_eq!(conns.load(Ordering::Relaxed), 3, "{mode}");
        }
    }

    #[test]
    fn send_files_slow_drip_cancels_cleanly_without_retry() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let conns = Arc::new(AtomicUsize::new(0));
        let conns_t = conns.clone();
        let server = std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                conns_t.fetch_add(1, Ordering::Relaxed);
                let mut reader = BufReader::new(stream);
                if let Ok(Some(req)) = http::read_request_head(&mut reader)
                    && req.path == "/api/localsend/v2/prepare-upload"
                {
                    let body = http::read_body_bytes(
                        &mut reader,
                        req.content_length,
                        req.chunked,
                        MAX_JSON_BYTES,
                    )
                    .unwrap();
                    let prepare: PrepareUploadRequest = serde_json::from_slice(&body).unwrap();
                    let tokens = prepare
                        .files
                        .into_keys()
                        .map(|id| (id.clone(), format!("tok-{id}")))
                        .collect();
                    let resp = serde_json::to_vec(&PrepareUploadResponse {
                        session_id: "sess-drip".into(),
                        files: tokens,
                    })
                    .unwrap();
                    http::write_json_response_with_connection(reader.get_mut(), 200, &resp, true)
                        .unwrap();
                    let mut buf = [0u8; 4096];
                    for _ in 0..8 {
                        if reader.read(&mut buf).unwrap_or(0) == 0 {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("drip.bin");
        std::fs::write(&src, vec![0x33u8; 256 * 1024]).unwrap();
        let peer = LocalSendPeer {
            alias: "Drip Peer".into(),
            device_model: "Linux".into(),
            device_type: "desktop".into(),
            fingerprint: String::new(),
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port,
            protocol: Protocol::Http,
        };
        let cancel = AtomicBool::new(false);
        let err = send_files(&peer, "Sender", &[src], None, &cancel, |p| {
            if p.done_bytes > 0 {
                cancel.store(true, Ordering::Release);
            }
        })
        .unwrap_err();
        server.join().unwrap();
        assert_eq!(err, LocalSendError::Cancelled);
        assert_eq!(conns.load(Ordering::Relaxed), 1);
    }
}
