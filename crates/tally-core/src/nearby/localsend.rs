use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, ClientConnection, DigitallySignedStruct, Error as TlsError,
    ServerConfig, ServerConnection, SignatureScheme, StreamOwned,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use socket2::{Domain, Protocol as SockProtocol, Socket, Type};

use crate::nearby::{
    TransferProgress, clean_display_text, http, sanitize_relative_path, unique_wire_name,
    write_stream_atomically,
};

pub const DEFAULT_PORT: u16 = 53317;
pub const MULTICAST_ADDR: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 167);
pub const PROTOCOL_VERSION: &str = "2.0";
pub const DEFAULT_RECEIVE_DURATION: Duration = Duration::from_secs(600);
pub const DEFAULT_SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
pub const DISCOVER_WINDOW: Duration = Duration::from_secs(2);
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HEADER_TIMEOUT: Duration = Duration::from_secs(5);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(60);
const ANNOUNCE_INTERVAL: Duration = Duration::from_secs(5);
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
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
            .map_err(|e| LocalSendError::Message(format!("Could not generate certificate: {e}")))?;
        let cert_der = certified.cert.der().to_vec();
        let key_der = certified.signing_key.serialize_der();
        let fingerprint = sha256_upper_hex(&cert_der);
        let provider = Arc::new(crypto_provider());
        let server_config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| LocalSendError::Message(format!("TLS config failed: {e}")))?
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(cert_der)],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der)),
            )
            .map_err(|e| LocalSendError::Message(format!("TLS certificate failed: {e}")))?;
        Ok(Self {
            fingerprint,
            server_config: Arc::new(server_config),
        })
    }
}

fn sha256_upper_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02X}");
    }
    out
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
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(SockProtocol::UDP))
        .map_err(|e| LocalSendError::Message(format!("Could not create UDP socket: {e}")))?;
    let _ = socket.set_reuse_address(true);
    let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port);
    socket
        .bind(&bind_addr.into())
        .or_else(|_| {
            let fallback = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
            socket.bind(&fallback.into())
        })
        .map_err(|e| LocalSendError::Message(format!("Could not bind UDP port: {e}")))?;
    let udp: UdpSocket = socket.into();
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
    http::write_request_bytes(
        &mut transport,
        "POST",
        &target,
        &host,
        Some("application/json"),
        &req_bytes,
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
    .unwrap_or_default();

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

    let mut done_bytes = 0u64;
    let mut done_items = 0u64;

    for item in items {
        let Some(token) = prepared.files.get(&item.id) else {
            done_items = done_items.saturating_add(1);
            continue;
        };
        if cancel.load(Ordering::Acquire) {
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
        let mut file = File::open(&item.source).map_err(|e| {
            LocalSendError::Message(format!("Could not open {}: {e}", item.relative_name))
        })?;
        let upload_target = format!(
            "/api/localsend/v2/upload?sessionId={}&fileId={}&token={}",
            http::encode_query_value(&prepared.session_id),
            http::encode_query_value(&item.id),
            http::encode_query_value(token),
        );
        let mut upload_stream = connect_peer(peer, TRANSFER_TIMEOUT)?;
        let base_bytes = done_bytes;
        let write_res = http::write_request_stream(
            &mut upload_stream,
            &http::StreamRequest {
                method: "POST",
                target: &upload_target,
                host: &host,
                content_type: "application/octet-stream",
                content_length: item.size,
            },
            &mut file,
            cancel,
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
            send_cancel(peer, &prepared.session_id);
            if cancel.load(Ordering::Acquire) || err.kind() == io::ErrorKind::Interrupted {
                return Err(LocalSendError::Cancelled);
            }
            return Err(LocalSendError::Message(format!(
                "Could not upload {}: {err}",
                item.relative_name
            )));
        }
        let mut upload_reader = BufReader::new(upload_stream);
        let upload_head = http::read_response_head(&mut upload_reader).map_err(|e| {
            if cancel.load(Ordering::Acquire) {
                LocalSendError::Cancelled
            } else {
                LocalSendError::Message(format!(
                    "Upload of {} did not finish: {e}",
                    item.relative_name
                ))
            }
        })?;
        if !(200..300).contains(&upload_head.status) {
            return Err(LocalSendError::Message(format!(
                "{} rejected {} (status {}).",
                peer.alias, item.relative_name, upload_head.status
            )));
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

impl ReceiverConfig {
    pub fn lan_default(alias: String, dest_dir: PathBuf, pin: Option<String>) -> Self {
        Self {
            alias,
            dest_dir,
            pin,
            bind_addr: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            port: DEFAULT_PORT,
            protocol: Protocol::Https,
            multicast: true,
            duration: DEFAULT_RECEIVE_DURATION,
            session_idle_timeout: DEFAULT_SESSION_IDLE_TIMEOUT,
        }
    }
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
    active_connections: AtomicUsize,
    session_idle_timeout: Duration,
    session: Mutex<Option<ActiveSession>>,
    pin_failures: Mutex<HashMap<IpAddr, u32>>,
    events: Sender<ReceiverEvent>,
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
            accept_shared.stop.store(true, Ordering::Release);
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
        self.shared.stop.store(true, Ordering::Release);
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

fn expire_stale_session(shared: &ReceiverShared) {
    let expired = {
        let Ok(mut guard) = shared.session.lock() else {
            return;
        };
        if let Some(session) = guard.as_ref()
            && !session.pending_approval
            && session.last_activity.elapsed() >= shared.session_idle_timeout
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
        expire_stale_session(&shared);
        let now = Instant::now();
        if now >= expires_at {
            let idle = shared
                .session
                .lock()
                .map(|guard| guard.is_none())
                .unwrap_or(true);
            if idle {
                return StopReason::Expired;
            }
        }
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
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                return StopReason::Error(format!("Receiver stopped: {e}"));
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

    while !shared.stop.load(Ordering::Acquire) && Instant::now() < expires_at {
        if last_announce.elapsed() >= ANNOUNCE_INTERVAL {
            let _ = udp.send_to(&payload, dest);
            last_announce = Instant::now();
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
        std::thread::sleep(Duration::from_millis(50));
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
    let Ok(Some(req)) = http::read_request_head(&mut reader) else {
        return;
    };
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/localsend/v2/info") | ("POST", "/api/localsend/v2/register") => {
            let _ = http::read_body_bytes(&mut reader, req.content_length, req.chunked, 64 * 1024);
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
            if let Ok(bytes) = serde_json::to_vec(&info) {
                let _ = http::write_json_response(reader.get_mut(), 200, &bytes);
            }
        }
        ("POST", "/api/localsend/v2/prepare-upload") => {
            handle_prepare_upload(&mut reader, &req, ip, &shared);
        }
        ("POST", "/api/localsend/v2/upload") => {
            handle_upload(&mut reader, &req, &shared);
        }
        ("POST", "/api/localsend/v2/cancel") => {
            let _ = http::read_body_bytes(&mut reader, req.content_length, req.chunked, 4096);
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
            let _ = http::write_empty_response(reader.get_mut(), 200);
        }
        _ => {
            let _ = http::write_empty_response(reader.get_mut(), 404);
        }
    }
}

fn handle_prepare_upload(
    reader: &mut BufReader<ServerTransport>,
    req: &http::RequestHead,
    ip: IpAddr,
    shared: &Arc<ReceiverShared>,
) {
    let Ok(body) = http::read_body_bytes(reader, req.content_length, req.chunked, MAX_JSON_BYTES)
    else {
        let _ = http::write_empty_response(reader.get_mut(), 400);
        return;
    };
    if let Some(expected_pin) = &shared.pin {
        let blocked = shared
            .pin_failures
            .lock()
            .map(|guard| guard.get(&ip).copied().unwrap_or(0) >= MAX_PIN_ATTEMPTS)
            .unwrap_or(false);
        if blocked {
            let _ = http::write_empty_response(reader.get_mut(), 429);
            return;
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
            return;
        }
        if let Ok(mut guard) = shared.pin_failures.lock() {
            guard.remove(&ip);
        }
    }
    let Ok(prepare) = serde_json::from_slice::<PrepareUploadRequest>(&body) else {
        let _ = http::write_empty_response(reader.get_mut(), 400);
        return;
    };
    if prepare.files.is_empty() || prepare.files.len() > MAX_OFFER_FILES {
        let _ = http::write_empty_response(reader.get_mut(), 400);
        return;
    }

    let mut offer_files = Vec::with_capacity(prepare.files.len());
    let mut expected_map = HashMap::with_capacity(prepare.files.len());
    let mut response_tokens = BTreeMap::new();
    let mut total_bytes = 0u64;

    for (key, meta) in prepare.files {
        let Some(relative_path) = sanitize_relative_path(&meta.file_name) else {
            let _ = http::write_empty_response(reader.get_mut(), 400);
            return;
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

    expire_stale_session(shared);
    {
        let Ok(mut guard) = shared.session.lock() else {
            let _ = http::write_empty_response(reader.get_mut(), 500);
            return;
        };
        if guard.is_some() {
            let _ = http::write_empty_response(reader.get_mut(), 409);
            return;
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
        return;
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
        }
        OfferDecision::Accept { dest_dir, cancel } => {
            let still_active = {
                let Ok(mut guard) = shared.session.lock() else {
                    let _ = http::write_empty_response(reader.get_mut(), 500);
                    return;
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
                return;
            }
            let response = PrepareUploadResponse {
                session_id,
                files: response_tokens,
            };
            if let Ok(bytes) = serde_json::to_vec(&response) {
                let _ = http::write_json_response(reader.get_mut(), 200, &bytes);
            }
        }
    }
}

fn handle_upload(
    reader: &mut BufReader<ServerTransport>,
    req: &http::RequestHead,
    shared: &Arc<ReceiverShared>,
) {
    let (Some(session_id), Some(file_id), Some(token)) = (
        req.query.get("sessionId"),
        req.query.get("fileId"),
        req.query.get("token"),
    ) else {
        let _ = http::write_empty_response(reader.get_mut(), 400);
        return;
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
            return;
        };
        let Some(session) = guard
            .as_mut()
            .filter(|s| s.session_id == *session_id && !s.pending_approval)
        else {
            let _ = http::write_empty_response(reader.get_mut(), 403);
            return;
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
            return;
        }
        let Some(file) = session.files.get_mut(file_id) else {
            let _ = http::write_empty_response(reader.get_mut(), 403);
            return;
        };
        if file.received || file.in_progress || file.token != *token {
            let _ = http::write_empty_response(reader.get_mut(), 403);
            return;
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
        return;
    }

    let mut body_reader = http::BodyReader::new(reader, req.content_length, req.chunked);
    let saved = write_stream_atomically(
        &dest_dir,
        &relative_path,
        &mut body_reader,
        Some(expected_size),
        &session_cancel,
        |written| {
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
            return;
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
        return;
    }

    let finished = {
        let Ok(mut guard) = shared.session.lock() else {
            let _ = http::write_empty_response(reader.get_mut(), 500);
            return;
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

    let _ = http::write_empty_response(reader.get_mut(), 200);
    if let Some((sender_alias, saved_files)) = finished {
        let _ = shared.events.send(ReceiverEvent::Completed {
            session_id: session_id.clone(),
            sender_alias,
            saved_files,
        });
    }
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
        let mut hasher = Sha256::new();
        hasher.update(seed.as_bytes());
        hasher.update(seq.to_le_bytes());
        hasher.update(nanos.to_le_bytes());
        hasher.update(std::process::id().to_le_bytes());
        let digest = hasher.finalize();
        bytes.copy_from_slice(&digest[..16]);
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
            duration: Duration::from_secs(30),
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

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(ReceiverEvent::Failed { .. }) =
                rx.events().recv_timeout(Duration::from_millis(50))
            {
                break;
            }
        }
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
        let held_until = Instant::now() + Duration::from_secs(5);
        let send_res = send_files(&peer, "Sender", &[src], None, &send_cancel, |_| {
            while !rx_cancel.load(Ordering::Acquire) && Instant::now() < held_until {
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        let saw_cancelled = approver.join().unwrap();
        assert!(send_res.is_err());
        assert!(saw_cancelled);
        assert_eq!(std::fs::read_dir(&dst).unwrap().count(), 0);
        rx.stop();
    }

    #[test]
    fn stale_accepted_session_expires_and_duplicate_concurrent_upload_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("dst");
        std::fs::create_dir_all(&dst).unwrap();

        let mut rx = LocalSendReceiver::start(ReceiverConfig {
            alias: "Timeout Receiver".into(),
            dest_dir: dst.clone(),
            pin: None,
            bind_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            protocol: Protocol::Http,
            multicast: false,
            duration: Duration::from_millis(350),
            session_idle_timeout: Duration::from_millis(120),
        })
        .unwrap();
        let host = format!("127.0.0.1:{}", rx.port);
        let events = rx.events().clone();
        let approve_dest = dst.clone();
        let watcher = std::thread::spawn(move || {
            let mut saw_failed = false;
            let mut saw_expired = false;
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
                    ReceiverEvent::Failed { cancelled, .. } => {
                        if !cancelled {
                            saw_failed = true;
                        }
                    }
                    ReceiverEvent::Stopped { reason } => {
                        saw_expired = reason == StopReason::Expired;
                        break;
                    }
                    _ => {}
                }
            }
            (saw_failed, saw_expired)
        });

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
        let mut s = TcpStream::connect(&host).unwrap();
        http::write_request_bytes(
            &mut s,
            "POST",
            "/api/localsend/v2/prepare-upload",
            &host,
            Some("application/json"),
            &serde_json::to_vec(&prepare).unwrap(),
        )
        .unwrap();
        let head = http::read_response_head(&mut BufReader::new(s)).unwrap();
        assert_eq!(head.status, 200);

        let (saw_failed, saw_expired) = watcher.join().unwrap();
        assert!(saw_failed);
        assert!(saw_expired);
        rx.stop();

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
        std::thread::sleep(Duration::from_millis(40));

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
}
