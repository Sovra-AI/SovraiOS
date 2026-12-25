//! Phone side of the Sovra Harness remote-control transport.
//!
//! Deliberately thin: one Iroh endpoint with the phone's persistent key, and one
//! JSON request/reply per bidirectional QUIC stream (EOF frames the message). Every
//! protocol decision (pairing, Hello, sequencing, revisions, recovery) lives in
//! TypeScript (`src/protocol`), where it is unit-tested against the desktop fixtures.
//!
//! Mirrors `SovraHarness/crates/sovra-mesh/src/remote.rs`.

use std::{
    future::Future,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    pin::Pin,
    str::FromStr,
    sync::Arc,
    time::Duration,
};

use iroh::{
    Endpoint, EndpointAddr, PublicKey, RelayUrl, SecretKey, TransportAddr, Watcher as _,
    dns::{BoxIter, DnsError, DnsResolver, Resolver, TxtRecordData},
    endpoint::{self, presets},
};
use serde::Deserialize;

uniffi::setup_scaffolding!();

/// ALPN of the desktop's dedicated phone endpoint (`sovra_core::remote_control::REMOTE_ALPN`).
pub const REMOTE_ALPN: &[u8] = b"sovra/remote-control/1";
pub const MAX_REQUEST_BYTES: usize = 256 * 1024;
pub const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
/// How long a request may go with nothing arriving: opening the stream, sending, and each
/// wait for more of the reply. The desktop answers small requests within its own 5 s
/// deadline; the phone waits slightly longer so the desktop's typed timeout reply wins
/// when both fire. A dead link therefore still fails in 8 s.
const STALL_TIMEOUT: Duration = Duration::from_secs(8);
/// The longest one request may take while its reply keeps arriving. A screen snapshot is
/// 40 KB to over 1 MB, and the desktop gives a reply 5 s plus 20 s per MiB to be delivered
/// (165 s for the largest, 8 MiB); a slow relay delivering steadily must not be cut off
/// before that.
const REQUEST_LIMIT: Duration = Duration::from_secs(180);
/// Most of a reply read at once; progress is counted per piece.
const REPLY_PIECE_BYTES: usize = 64 * 1024;
/// Relay fallback and hole punching can take a few seconds on cellular networks.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// QUIC keep-alive. Carrier NATs drop idle UDP mappings in tens of seconds; a ping well
/// inside that keeps a direct path open when a slow refresh (a large screenshot) leaves a gap.
const KEEP_ALIVE: Duration = Duration::from_secs(10);
/// QUIC idle timeout, matching the desktop's remote-control endpoint (60 s).
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Brief wait for a home relay before starting the dial timeout when no relay is connected yet.
const ONLINE_HEAD_START: Duration = Duration::from_millis(1500);
/// Upper bound on waiting for QUIC close acknowledgements when closing the endpoint.
const CLOSE_TIMEOUT: Duration = Duration::from_millis(1500);
/// After a failed try, how long to wait for a home relay before saying the network blocks it.
const RELAY_CHECK: Duration = Duration::from_secs(3);

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum TransportError {
    #[error("{message}")]
    InvalidAddress { message: String },
    #[error("{message}")]
    Unreachable { message: String },
    #[error("{message}")]
    Protocol { message: String },
    #[error("The request timed out.")]
    Timeout,
    #[error("The connection is closed.")]
    Closed,
}

fn unreachable(error: impl std::fmt::Display) -> TransportError {
    TransportError::Unreachable {
        message: error.to_string(),
    }
}

fn protocol(message: &str) -> TransportError {
    TransportError::Protocol {
        message: message.into(),
    }
}

/// How long iroh's own resolver may take when the OS resolver has no answer.
const DNS_FALLBACK_TIMEOUT: Duration = Duration::from_secs(3);

type DnsFuture<T> = Pin<Box<dyn Future<Output = Result<BoxIter<T>, DnsError>> + Send>>;

/// Host names (relays, `dns.iroh.link`) resolved by the phone's own OS resolver first.
///
/// iroh reads nameservers itself: SystemConfiguration on Apple (not readable from the
/// iOS sandbox) and JNI on Android (needs a context this module never installs), then
/// falls back to fixed public resolvers that many mobile, IPv6-only and corporate networks
/// block. The OS resolver (`getaddrinfo`) honours the network's DNS, DNS64/NAT64, VPNs and
/// Private DNS. Without it, only the LAN addresses in the pairing code work, so the phone
/// connects at home but not on mobile data. TXT records and OS failures still go to
/// iroh's resolver.
#[derive(Debug, Clone)]
struct OsFirstResolver {
    fallback: DnsResolver,
}

impl OsFirstResolver {
    fn new() -> Self {
        Self {
            fallback: DnsResolver::new(),
        }
    }

    async fn os_lookup(host: &str) -> Vec<IpAddr> {
        let host = host.trim_end_matches('.');
        match tokio::net::lookup_host((host, 0)).await {
            Ok(addrs) => addrs.map(|addr| addr.ip()).collect(),
            Err(_) => Vec::new(),
        }
    }
}

impl Resolver for OsFirstResolver {
    fn lookup_ipv4(&self, host: String) -> DnsFuture<Ipv4Addr> {
        let fallback = self.fallback.clone();
        Box::pin(async move {
            let found: Vec<Ipv4Addr> = Self::os_lookup(&host)
                .await
                .into_iter()
                .filter_map(|ip| match ip {
                    IpAddr::V4(ip) => Some(ip),
                    IpAddr::V6(ip) => ip.to_ipv4_mapped(),
                })
                .collect();
            if !found.is_empty() {
                return Ok(Box::new(found.into_iter()) as BoxIter<Ipv4Addr>);
            }
            let addrs: Vec<Ipv4Addr> = fallback
                .lookup_ipv4(host, DNS_FALLBACK_TIMEOUT)
                .await?
                .filter_map(|ip| match ip {
                    IpAddr::V4(ip) => Some(ip),
                    IpAddr::V6(_) => None,
                })
                .collect();
            Ok(Box::new(addrs.into_iter()) as BoxIter<Ipv4Addr>)
        })
    }

    fn lookup_ipv6(&self, host: String) -> DnsFuture<Ipv6Addr> {
        let fallback = self.fallback.clone();
        Box::pin(async move {
            let found: Vec<Ipv6Addr> = Self::os_lookup(&host)
                .await
                .into_iter()
                .filter_map(|ip| match ip {
                    // A mapped address is IPv4 in disguise; the IPv4 lookup reports it.
                    IpAddr::V6(ip) if ip.to_ipv4_mapped().is_none() => Some(ip),
                    _ => None,
                })
                .collect();
            if !found.is_empty() {
                return Ok(Box::new(found.into_iter()) as BoxIter<Ipv6Addr>);
            }
            let addrs: Vec<Ipv6Addr> = fallback
                .lookup_ipv6(host, DNS_FALLBACK_TIMEOUT)
                .await?
                .filter_map(|ip| match ip {
                    IpAddr::V6(ip) => Some(ip),
                    IpAddr::V4(_) => None,
                })
                .collect();
            Ok(Box::new(addrs.into_iter()) as BoxIter<Ipv6Addr>)
        })
    }

    fn lookup_txt(&self, host: String) -> DnsFuture<TxtRecordData> {
        let fallback = self.fallback.clone();
        Box::pin(async move {
            let records: Vec<TxtRecordData> = fallback
                .lookup_txt(host, DNS_FALLBACK_TIMEOUT)
                .await?
                .collect();
            Ok(Box::new(records.into_iter()) as BoxIter<TxtRecordData>)
        })
    }

    fn clear_cache(&self) {
        self.fallback.clear_cache();
    }

    fn reset(&self) -> Box<dyn Resolver> {
        // Network changed: the OS resolver follows on its own; rebuild iroh's.
        Box::new(Self::new())
    }
}

/// Developer mode log: the most recent lines of iroh's own log and this module's events,
/// kept in memory only and never written to disk. Holds endpoint IDs and network addresses,
/// never keys, pairing links or message contents.
mod devlog {
    use std::{
        collections::VecDeque,
        io,
        sync::{Mutex, OnceLock},
    };

    use tracing_subscriber::{
        Layer as _, filter::Targets, layer::SubscriberExt as _, util::SubscriberInitExt as _,
    };

    const MAX_LINES: usize = 600;

    static LINES: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
    static INSTALLED: OnceLock<()> = OnceLock::new();

    struct Ring;

    impl io::Write for Ring {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let text = String::from_utf8_lossy(bytes);
            let mut lines = LINES
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for line in text.lines().filter(|line| !line.trim().is_empty()) {
                if lines.len() == MAX_LINES {
                    lines.pop_front();
                }
                lines.push_back(line.to_string());
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Start capturing. Idempotent; a host that already set a global subscriber keeps it.
    pub fn install() {
        INSTALLED.get_or_init(|| {
            let filter = Targets::new()
                .with_target("sovra_remote_ffi", tracing::Level::DEBUG)
                .with_target("iroh_relay", tracing::Level::DEBUG)
                .with_target("iroh::socket", tracing::Level::DEBUG)
                .with_target("iroh::endpoint", tracing::Level::DEBUG)
                .with_target("iroh::address_lookup", tracing::Level::DEBUG)
                .with_target("iroh_dns", tracing::Level::DEBUG)
                .with_target("iroh", tracing::Level::INFO);
            let layer = tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_target(true)
                .with_writer(|| Ring)
                .with_filter(filter);
            let _ = tracing_subscriber::registry().with(layer).try_init();
        });
    }

    pub fn recent() -> Vec<String> {
        LINES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    pub fn clear() {
        LINES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }
}

/// Developer mode: start keeping iroh's log in memory (call before binding to see startup).
#[uniffi::export]
pub fn start_developer_log() {
    devlog::install();
}

/// Developer mode: the most recent log lines, oldest first.
#[uniffi::export]
pub fn developer_log() -> Vec<String> {
    devlog::recent()
}

/// Developer mode: forget the captured log.
#[uniffi::export]
pub fn clear_developer_log() {
    devlog::clear();
}

/// `sovra_core::group::PeerAddress`: desktop public key (64 hex) plus routing hints.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PeerAddress {
    device: String,
    relay: Option<String>,
    addrs: Vec<String>,
}

fn parse_hex32(text: &str) -> Result<[u8; 32], TransportError> {
    let invalid = || TransportError::InvalidAddress {
        message: "Expected 64 hexadecimal characters.".into(),
    };
    if text.len() != 64 || !text.is_ascii() {
        return Err(invalid());
    }
    let mut bytes = [0u8; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).map_err(|_| invalid())?;
    }
    Ok(bytes)
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn target(address_json: &str) -> Result<EndpointAddr, TransportError> {
    let address: PeerAddress =
        serde_json::from_str(address_json).map_err(|error| TransportError::InvalidAddress {
            message: error.to_string(),
        })?;
    let key = PublicKey::from_bytes(&parse_hex32(&address.device)?).map_err(|error| {
        TransportError::InvalidAddress {
            message: error.to_string(),
        }
    })?;
    let mut addrs = Vec::new();
    if let Some(relay) = &address.relay
        && let Ok(url) = RelayUrl::from_str(relay)
    {
        addrs.push(TransportAddr::Relay(url));
    }
    addrs.extend(
        address
            .addrs
            .iter()
            .filter_map(|text| text.parse().ok())
            .map(TransportAddr::Ip),
    );
    Ok(EndpointAddr::from_parts(key, addrs))
}

/// Adds every default relay to the dialling hints. The computer's home relay can change
/// after pairing (the nearest one at startup, another later), and on some mobile networks
/// the phone cannot look its current one up. The computer is always on one of these, so a
/// dial through all of them reaches it whichever it is on.
fn with_every_default_relay(target: EndpointAddr) -> EndpointAddr {
    let mut addrs: Vec<TransportAddr> = target.addrs.iter().cloned().collect();
    for url in iroh::defaults::prod::default_relay_map().urls::<Vec<RelayUrl>>() {
        let relay = TransportAddr::Relay(url);
        if !addrs.contains(&relay) {
            addrs.push(relay);
        }
    }
    EndpointAddr::from_parts(target.id, addrs)
}

/// A fresh phone identity from OS randomness, as 64 hex digits. Store it in the
/// platform secure store; it is the phone's long-term private key.
#[uniffi::export]
pub fn generate_phone_secret() -> String {
    to_hex(&SecretKey::generate().to_bytes())
}

/// The public device ID (64 hex) the desktop will see for this secret.
#[uniffi::export]
pub fn phone_device_id(secret_hex: String) -> Result<String, TransportError> {
    let secret = SecretKey::from_bytes(&parse_hex32(&secret_hex)?);
    Ok(to_hex(secret.public().as_bytes()))
}

/// Relays, address lookup at `dns.iroh.link`, and the phone's own DNS.
fn internet_builder() -> endpoint::Builder {
    Endpoint::builder(presets::N0).dns_resolver(DnsResolver::custom(OsFirstResolver::new()))
}

async fn bind_endpoint(
    secret_hex: String,
    builder: endpoint::Builder,
    relays: bool,
) -> Result<Arc<PhoneEndpoint>, TransportError> {
    let secret = SecretKey::from_bytes(&parse_hex32(&secret_hex)?);
    let endpoint = builder
        .secret_key(secret)
        // A pure client: it never accepts incoming protocols.
        .alpns(Vec::new())
        .transport_config(
            endpoint::QuicTransportConfig::builder()
                .keep_alive_interval(KEEP_ALIVE)
                .max_idle_timeout(Some(
                    iroh::endpoint::IdleTimeout::try_from(IDLE_TIMEOUT).map_err(unreachable)?,
                ))
                .build(),
        )
        .bind()
        .await
        .map_err(unreachable)?;
    Ok(Arc::new(PhoneEndpoint { endpoint, relays }))
}

/// The phone's Iroh endpoint. Bind once per foreground session; close on suspend.
#[derive(Debug, uniffi::Object)]
pub struct PhoneEndpoint {
    endpoint: Endpoint,
    /// False for `Same Wi-Fi only`, which has no relay to report on.
    relays: bool,
}

#[uniffi::export(async_runtime = "tokio")]
impl PhoneEndpoint {
    /// `local_only` disables relays and Internet address lookup (single-LAN testing).
    #[uniffi::constructor]
    pub async fn bind(secret_hex: String, local_only: bool) -> Result<Arc<Self>, TransportError> {
        let builder = if local_only {
            Endpoint::builder(presets::Minimal)
        } else {
            internet_builder()
        };
        bind_endpoint(secret_hex, builder, !local_only).await
    }

    /// No direct sockets at all: every byte goes through the desktop's encrypted relay over
    /// TCP 443. For checking the path a phone takes on a network that blocks UDP or the LAN.
    #[uniffi::constructor]
    pub async fn bind_relay_only(secret_hex: String) -> Result<Arc<Self>, TransportError> {
        bind_endpoint(secret_hex, internet_builder().clear_ip_transports(), true).await
    }

    pub fn device_id(&self) -> String {
        to_hex(self.endpoint.id().as_bytes())
    }

    /// Notify the endpoint that the phone's network changed (e.g. Wi-Fi to cellular or resume).
    pub async fn network_changed(&self) {
        tracing::info!("network changed; refreshing endpoint");
        self.endpoint.network_change().await;
    }

    /// True when a home relay is connected, or when relays are disabled (`local_only`).
    pub fn relay_connected(&self) -> bool {
        if !self.relays {
            return true;
        }
        self.endpoint
            .home_relay_status()
            .get()
            .into_iter()
            .any(|status| status.is_connected())
    }

    /// Dial the desktop, pinning its public key from the pairing ticket. The TLS
    /// handshake authenticates both keys before any request is sent.
    pub async fn connect(
        &self,
        address_json: String,
    ) -> Result<Arc<DesktopConnection>, TransportError> {
        let mut target = target(&address_json)?;
        if self.relays {
            target = with_every_default_relay(target);
            if !self.relay_connected() {
                tracing::info!(
                    ms = ONLINE_HEAD_START.as_millis() as u64,
                    "waiting briefly for a home relay before dialling"
                );
                let _ = tokio::time::timeout(ONLINE_HEAD_START, self.endpoint.online()).await;
            }
        }
        let expected = target.id;
        let started = std::time::Instant::now();
        tracing::info!(
            computer = %expected.fmt_short(),
            relays = target.relay_urls().count(),
            direct = target.ip_addrs().count(),
            "dialling the computer"
        );
        let attempt =
            tokio::time::timeout(CONNECT_TIMEOUT, self.endpoint.connect(target, REMOTE_ALPN)).await;
        let connection = match attempt {
            Ok(Ok(connection)) => {
                tracing::info!(ms = started.elapsed().as_millis() as u64, "connected");
                connection
            }
            failed => {
                let ms = started.elapsed().as_millis() as u64;
                match &failed {
                    Ok(Err(error)) => tracing::warn!(ms, %error, "dial failed"),
                    _ => tracing::warn!(ms, "dial timed out"),
                }
                // The phone may have moved (Wi-Fi to mobile data); let the next try use
                // the new network's addresses and relay.
                self.endpoint.network_change().await;
                if !self.relays {
                    return Err(match failed {
                        Ok(Err(error)) => unreachable(error),
                        _ => TransportError::Timeout,
                    });
                }
                return Err(self.explain_failure().await);
            }
        };
        if connection.alpn() != REMOTE_ALPN || connection.remote_id() != expected {
            connection.close(0u32.into(), b"unexpected peer");
            return Err(protocol(
                "The computer answered with the wrong identity or protocol.",
            ));
        }
        Ok(Arc::new(DesktopConnection { connection }))
    }

    pub async fn close(&self) {
        if tokio::time::timeout(CLOSE_TIMEOUT, self.endpoint.close())
            .await
            .is_err()
        {
            tracing::warn!(
                ms = CLOSE_TIMEOUT.as_millis() as u64,
                "endpoint close timed out"
            );
        }
    }

    /// What this endpoint knows about the network, as JSON, for Developer mode: home relay
    /// state and last error, this phone's direct addresses, and a DNS check of the relay
    /// host with both resolvers. Never includes keys.
    pub async fn diagnostics(&self) -> String {
        let relays: Vec<serde_json::Value> = self
            .endpoint
            .home_relay_status()
            .get()
            .into_iter()
            .map(|status| {
                serde_json::json!({
                    "url": status.url().to_string(),
                    "connected": status.is_connected(),
                    "error": status.last_error().map(ToString::to_string),
                })
            })
            .collect();
        let direct: Vec<String> = self
            .endpoint
            .addr()
            .ip_addrs()
            .map(ToString::to_string)
            .collect();
        let dns = if self.relays {
            Some(Self::dns_check("euc1-1.relay.n0.iroh.link").await)
        } else {
            None
        };
        serde_json::json!({
            "relaysEnabled": self.relays,
            "relays": relays,
            "direct": direct,
            "dns": dns,
        })
        .to_string()
    }
}

impl PhoneEndpoint {
    /// Resolves `host` with the phone's own resolver and with iroh's built-in one, for
    /// Developer mode: shows whether this network's DNS is the problem.
    async fn dns_check(host: &str) -> serde_json::Value {
        let started = std::time::Instant::now();
        let os = OsFirstResolver::os_lookup(host).await;
        let os_ms = started.elapsed().as_millis() as u64;
        let started = std::time::Instant::now();
        let builtin = DnsResolver::new()
            .lookup_ipv4_ipv6(host, DNS_FALLBACK_TIMEOUT)
            .await
            .map(|addrs| addrs.count());
        let builtin_ms = started.elapsed().as_millis() as u64;
        serde_json::json!({
            "host": host,
            "phone": { "addresses": os.len(), "ms": os_ms },
            "builtin": match builtin {
                Ok(count) => serde_json::json!({ "addresses": count, "ms": builtin_ms }),
                Err(error) => serde_json::json!({ "error": error.to_string(), "ms": builtin_ms }),
            },
        })
    }

    /// Says which half failed: this network reaching the relay, or the computer behind it.
    async fn explain_failure(&self) -> TransportError {
        let relay = tokio::time::timeout(RELAY_CHECK, self.endpoint.online())
            .await
            .is_ok();
        for status in self.endpoint.home_relay_status().get() {
            tracing::warn!(
                relay = %status.url(),
                connected = status.is_connected(),
                error = ?status.last_error().map(ToString::to_string),
                "relay state after a failed dial"
            );
        }
        TransportError::Unreachable {
            message: if relay {
                "The encrypted relay is reachable, but your computer did not answer through it."
                    .into()
            } else {
                "This phone cannot reach the encrypted relay on this network. A VPN, content \
                 filter or firewall may be blocking it."
                    .into()
            },
        }
    }
}

/// One authenticated connection to the desktop. The desktop closes it after 90 seconds
/// without a request (5 s on older desktops); both ends ping every 10 s meanwhile, so a
/// short pause keeps the session. After that, reconnect and send Hello again.
#[derive(Debug, uniffi::Object)]
pub struct DesktopConnection {
    connection: endpoint::Connection,
}

impl Drop for DesktopConnection {
    fn drop(&mut self) {
        self.connection.close(0u32.into(), b"remote control ended");
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl DesktopConnection {
    /// Desktop public key from the completed handshake.
    pub fn peer(&self) -> String {
        to_hex(self.connection.remote_id().as_bytes())
    }

    /// How traffic reaches the desktop right now: `"direct"` (same network or a punched
    /// hole), `"relay"` (encrypted, through an Iroh relay), or `"unknown"`.
    pub fn route(&self) -> String {
        let paths = self.connection.paths();
        let selected = paths.iter().find(|path| path.is_selected());
        match selected {
            Some(path) if path.is_ip() => "direct".into(),
            Some(path) if path.is_relay() => "relay".into(),
            _ => "unknown".into(),
        }
    }

    /// Round-trip time estimate in milliseconds for the currently selected path, if known.
    pub fn rtt_ms(&self) -> Option<u32> {
        let paths = self.connection.paths();
        let selected = paths.iter().find(|path| path.is_selected())?;
        Some(u32::try_from(selected.rtt().as_millis()).unwrap_or(u32::MAX))
    }

    /// True once the connection has closed for any reason (idle timeout, stop, revoke).
    pub fn is_closed(&self) -> bool {
        self.connection.close_reason().is_some()
    }

    /// Only the paired desktop's explicit application close signals revocation.
    pub fn was_revoked(&self) -> bool {
        matches!(
            self.connection.close_reason(),
            Some(endpoint::ConnectionError::ApplicationClosed(close))
                if close.error_code == 0x5356u32.into()
        )
    }

    /// Send one JSON `RemoteRequest`, return the JSON `RemoteResponse`.
    pub async fn request(&self, request_json: String) -> Result<String, TransportError> {
        self.request_with_wait(request_json, 8).await
    }

    /// Callers can allow an approved long-running action time to answer. The
    /// transport still treats its contents as opaque bytes and never replays it.
    pub async fn request_with_wait(
        &self,
        request_json: String,
        reply_wait_seconds: u32,
    ) -> Result<String, TransportError> {
        let reply_wait = bounded_reply_wait(reply_wait_seconds)?;
        if request_json.len() > MAX_REQUEST_BYTES {
            return Err(protocol("Remote message exceeds its size limit."));
        }
        tokio::time::timeout(REQUEST_LIMIT, async {
            let step = async {
                let (mut send, mut recv) = unstalled(self.connection.open_bi())
                    .await?
                    .map_err(unreachable)?;
                unstalled(send.write_all(request_json.as_bytes()))
                    .await?
                    .map_err(unreachable)?;
                send.finish().map_err(unreachable)?;
                read_reply(&mut recv, reply_wait, STALL_TIMEOUT, MAX_RESPONSE_BYTES).await
            };
            let bytes = tokio::select! {
                biased;
                result = step => result,
                _ = self.connection.closed() => return Err(TransportError::Closed),
            }
            .map_err(|error| {
                if self.connection.close_reason().is_some() {
                    TransportError::Closed
                } else {
                    error
                }
            })?;
            String::from_utf8(bytes).map_err(|_| protocol("Remote reply is not UTF-8."))
        })
        .await
        .map_err(|_| TransportError::Timeout)?
    }

    pub fn close(&self) {
        self.connection.close(0u32.into(), b"remote control ended");
    }
}

fn bounded_reply_wait(seconds: u32) -> Result<Duration, TransportError> {
    if !(8..=70).contains(&seconds) {
        return Err(protocol("Reply wait must be between 8 and 70 seconds."));
    }
    Ok(Duration::from_secs(u64::from(seconds)))
}

/// One step of a request that must make progress within [`STALL_TIMEOUT`].
async fn unstalled<T>(step: impl Future<Output = T>) -> Result<T, TransportError> {
    tokio::time::timeout(STALL_TIMEOUT, step)
        .await
        .map_err(|_| TransportError::Timeout)
}

/// Where a reply's bytes come from; the QUIC stream, or a script in tests.
trait ReplyPieces {
    /// The next piece, `None` once the reply is complete, or an error if it cannot be.
    async fn next_piece(&mut self) -> Result<Option<Vec<u8>>, ()>;
}

impl ReplyPieces for endpoint::RecvStream {
    async fn next_piece(&mut self) -> Result<Option<Vec<u8>>, ()> {
        match self.read_chunk(REPLY_PIECE_BYTES).await {
            Ok(piece) => Ok(piece.map(|bytes| bytes.to_vec())),
            Err(_) => Err(()),
        }
    }
}

/// Reads a whole reply. It waits up to `first_byte_wait` for the first chunk, then times
/// out only when nothing arrives for `chunk_stall` between subsequent chunks, so a large
/// reply over a slow link succeeds as long as it keeps coming while a stalled stream still
/// fails promptly.
async fn read_reply(
    pieces: &mut impl ReplyPieces,
    first_byte_wait: Duration,
    chunk_stall: Duration,
    limit: usize,
) -> Result<Vec<u8>, TransportError> {
    let mut reply = Vec::new();
    let mut first = true;
    loop {
        let wait = if first { first_byte_wait } else { chunk_stall };
        let piece = tokio::time::timeout(wait, pieces.next_piece())
            .await
            .map_err(|_| TransportError::Timeout)?
            .map_err(|()| protocol("Remote reply is incomplete or too large."))?;
        let Some(piece) = piece else { return Ok(reply) };
        first = false;
        if reply.len() + piece.len() > limit {
            return Err(protocol("Remote reply is incomplete or too large."));
        }
        reply.extend_from_slice(&piece);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_reply_wait_is_explicit_and_bounded() {
        assert_eq!(bounded_reply_wait(8).unwrap(), STALL_TIMEOUT);
        assert_eq!(bounded_reply_wait(70).unwrap(), Duration::from_secs(70));
        assert!(bounded_reply_wait(7).is_err());
        assert!(bounded_reply_wait(71).is_err());
        assert!(bounded_reply_wait(u32::MAX).is_err());
        assert_eq!(MAX_REQUEST_BYTES, 256 * 1024);
    }

    /// A reply arriving in pieces, each after a wait; then it ends, breaks, or never ends.
    struct Scripted {
        pieces: std::collections::VecDeque<(Duration, Vec<u8>)>,
        end: End,
    }

    enum End {
        Finished,
        Broken,
        Silent,
    }

    impl ReplyPieces for Scripted {
        async fn next_piece(&mut self) -> Result<Option<Vec<u8>>, ()> {
            match self.pieces.pop_front() {
                Some((wait, piece)) => {
                    tokio::time::sleep(wait).await;
                    Ok(Some(piece))
                }
                None => match self.end {
                    End::Finished => Ok(None),
                    End::Broken => Err(()),
                    End::Silent => std::future::pending().await,
                },
            }
        }
    }

    fn scripted(pieces: &[(u64, &str)], end: End) -> Scripted {
        Scripted {
            pieces: pieces
                .iter()
                .map(|(seconds, text)| (Duration::from_secs(*seconds), text.as_bytes().to_vec()))
                .collect(),
            end,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_reply_that_keeps_arriving_is_read_to_the_end() {
        // 28 s in all, far past the old flat 8 s, but never 8 s without progress.
        let mut slow = scripted(
            &[(7, "{\"a\":"), (7, "[1,"), (7, "2]"), (7, "}")],
            End::Finished,
        );
        let started = tokio::time::Instant::now();
        let reply = read_reply(&mut slow, STALL_TIMEOUT, STALL_TIMEOUT, MAX_RESPONSE_BYTES)
            .await
            .unwrap();
        assert_eq!(reply, b"{\"a\":[1,2]}");
        assert_eq!(started.elapsed(), Duration::from_secs(28));
    }

    #[tokio::test(start_paused = true)]
    async fn first_byte_wait_applies_only_before_the_first_chunk() {
        let first_wait = Duration::from_secs(30);
        // First chunk takes 20 s (> STALL_TIMEOUT, < first_wait); next takes 5 s (< STALL_TIMEOUT).
        let mut slow_start = scripted(&[(20, "{\"ok\":"), (5, "true}")], End::Finished);
        let started = tokio::time::Instant::now();
        let reply = read_reply(&mut slow_start, first_wait, STALL_TIMEOUT, MAX_RESPONSE_BYTES)
            .await
            .unwrap();
        assert_eq!(reply, b"{\"ok\":true}");
        assert_eq!(started.elapsed(), Duration::from_secs(25));

        // After the first chunk arrives at 20 s, silence times out after chunk_stall (8 s),
        // not first_byte_wait (30 s).
        let mut stalled_after_first = scripted(&[(20, "{")], End::Silent);
        let started = tokio::time::Instant::now();
        let failed = read_reply(
            &mut stalled_after_first,
            first_wait,
            STALL_TIMEOUT,
            MAX_RESPONSE_BYTES,
        )
        .await;
        assert!(matches!(failed, Err(TransportError::Timeout)), "{failed:?}");
        assert_eq!(started.elapsed(), Duration::from_secs(28));

        // When nothing arrives at all, the full first_byte_wait applies.
        let mut silent = scripted(&[], End::Silent);
        let started = tokio::time::Instant::now();
        let failed = read_reply(&mut silent, first_wait, STALL_TIMEOUT, MAX_RESPONSE_BYTES).await;
        assert!(matches!(failed, Err(TransportError::Timeout)), "{failed:?}");
        assert_eq!(started.elapsed(), first_wait);
    }

    #[tokio::test(start_paused = true)]
    async fn a_reply_that_stops_arriving_times_out_after_the_stall_limit() {
        let mut stalled = scripted(&[(1, "{")], End::Silent);
        let started = tokio::time::Instant::now();
        let failed = read_reply(
            &mut stalled,
            STALL_TIMEOUT,
            STALL_TIMEOUT,
            MAX_RESPONSE_BYTES,
        )
        .await;
        assert!(matches!(failed, Err(TransportError::Timeout)), "{failed:?}");
        assert_eq!(started.elapsed(), Duration::from_secs(9));

        // Nothing at all: the same 8 s as before, so a dead link is noticed as quickly.
        let mut dead = scripted(&[], End::Silent);
        let started = tokio::time::Instant::now();
        let failed = read_reply(&mut dead, STALL_TIMEOUT, STALL_TIMEOUT, MAX_RESPONSE_BYTES).await;
        assert!(matches!(failed, Err(TransportError::Timeout)), "{failed:?}");
        assert_eq!(started.elapsed(), STALL_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_broken_or_oversized_reply_is_a_protocol_error_not_a_timeout() {
        let mut broken = scripted(&[(0, "{")], End::Broken);
        let failed = read_reply(&mut broken, STALL_TIMEOUT, STALL_TIMEOUT, MAX_RESPONSE_BYTES).await;
        assert!(
            matches!(failed, Err(TransportError::Protocol { .. })),
            "{failed:?}"
        );

        let mut large = scripted(&[(0, "12345"), (0, "67890"), (0, "1")], End::Finished);
        let failed = read_reply(&mut large, STALL_TIMEOUT, STALL_TIMEOUT, 10).await;
        assert!(
            matches!(failed, Err(TransportError::Protocol { .. })),
            "{failed:?}"
        );
        let mut exact = scripted(&[(0, "12345"), (0, "67890")], End::Finished);
        assert_eq!(
            read_reply(&mut exact, STALL_TIMEOUT, STALL_TIMEOUT, 10)
                .await
                .unwrap()
                .len(),
            10
        );
    }

    #[test]
    fn hex_roundtrip_and_identity() {
        let secret = generate_phone_secret();
        assert_eq!(secret.len(), 64);
        let id = phone_device_id(secret.clone()).unwrap();
        assert_eq!(id.len(), 64);
        assert_ne!(id, secret);
        assert!(phone_device_id("zz".repeat(32)).is_err());
        assert!(phone_device_id("ab".into()).is_err());
    }

    #[test]
    fn address_parsing_is_strict() {
        let device = phone_device_id(generate_phone_secret()).unwrap();
        let ok = format!(
            r#"{{"device":"{device}","relay":"https://relay.example/","addrs":["127.0.0.1:1234","bad"]}}"#
        );
        let parsed = target(&ok).unwrap();
        assert_eq!(to_hex(parsed.id.as_bytes()), device);
        assert!(target(r#"{"device":"00","relay":null,"addrs":[]}"#).is_err());
        let spoof = format!(r#"{{"device":"{device}","relay":null,"addrs":[],"extra":1}}"#);
        assert!(target(&spoof).is_err());
    }

    #[test]
    fn dialling_adds_every_default_relay_once_and_keeps_the_codes_hints() {
        let device = phone_device_id(generate_phone_secret()).unwrap();
        let code = target(&format!(
            r#"{{"device":"{device}","relay":"https://euc1-1.relay.n0.iroh.link./","addrs":["192.168.0.2:4000"]}}"#
        ))
        .unwrap();
        let dialled = with_every_default_relay(code);
        let relays: Vec<_> = dialled.relay_urls().collect();
        assert_eq!(relays.len(), 4, "{relays:?}");
        assert_eq!(dialled.ip_addrs().count(), 1);
    }

    #[tokio::test]
    async fn os_resolver_answers_from_the_system_without_public_dns() {
        let resolver = OsFirstResolver::new();
        let v4: Vec<_> = resolver
            .lookup_ipv4("localhost".into())
            .await
            .unwrap()
            .collect();
        assert!(v4.contains(&Ipv4Addr::LOCALHOST), "{v4:?}");
        // A trailing root dot (iroh's relay URLs end in one) still resolves.
        let dotted: Vec<_> = resolver
            .lookup_ipv4("localhost.".into())
            .await
            .unwrap()
            .collect();
        assert!(dotted.contains(&Ipv4Addr::LOCALHOST), "{dotted:?}");
    }

    #[tokio::test]
    async fn only_explicit_revocation_marks_the_connection_unpaired() {
        let desktop = Endpoint::builder(presets::N0)
            .relay_mode(iroh::RelayMode::Disabled)
            .alpns(vec![REMOTE_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        let phone = Endpoint::builder(presets::N0)
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        for code in [0u32, 0x5356] {
            let (local, remote) = tokio::join!(phone.connect(desktop.addr(), REMOTE_ALPN), async {
                desktop.accept().await.unwrap().await.unwrap()
            });
            let connection = DesktopConnection {
                connection: local.unwrap(),
            };
            assert!(!connection.was_revoked());
            remote.close(code.into(), b"closed");
            tokio::time::timeout(Duration::from_secs(5), connection.connection.closed())
                .await
                .unwrap();
            assert_eq!(connection.was_revoked(), code != 0);
        }
        phone.close().await;
        desktop.close().await;
    }

    #[tokio::test]
    async fn request_fails_immediately_with_closed_when_peer_drops() {
        let desktop = Endpoint::builder(presets::N0)
            .relay_mode(iroh::RelayMode::Disabled)
            .alpns(vec![REMOTE_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        let phone = Endpoint::builder(presets::N0)
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        for code in [0u32, 0x5356] {
            let (local, remote) = tokio::join!(phone.connect(desktop.addr(), REMOTE_ALPN), async {
                desktop.accept().await.unwrap().await.unwrap()
            });
            let connection = DesktopConnection {
                connection: local.unwrap(),
            };
            let peer_task = tokio::spawn(async move {
                let (_send, mut recv) = remote.accept_bi().await.unwrap();
                let _ = recv.read_to_end(MAX_REQUEST_BYTES).await.unwrap();
                tokio::time::sleep(Duration::from_millis(100)).await;
                remote.close(code.into(), b"peer dropped");
            });
            let started = std::time::Instant::now();
            let failed = connection.request_with_wait("{}".into(), 30).await;
            assert!(matches!(failed, Err(TransportError::Closed)), "{failed:?}");
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "expected fast close, waited {:?}",
                started.elapsed()
            );
            assert_eq!(connection.was_revoked(), code != 0);
            peer_task.await.unwrap();

            // Subsequent calls on an already-closed connection also return Closed immediately.
            let already_closed = connection.request_with_wait("{}".into(), 8).await;
            assert!(
                matches!(already_closed, Err(TransportError::Closed)),
                "{already_closed:?}"
            );
        }
        phone.close().await;
        desktop.close().await;
    }

    #[tokio::test]
    async fn relay_connected_network_changed_and_rtt_ms_work_locally() {
        let local_phone = PhoneEndpoint::bind(generate_phone_secret(), true)
            .await
            .unwrap();
        assert!(local_phone.relay_connected());
        local_phone.network_changed().await;

        let no_relay_configured = bind_endpoint(
            generate_phone_secret(),
            Endpoint::builder(presets::Minimal),
            true,
        )
        .await
        .unwrap();
        assert!(!no_relay_configured.relay_connected());
        no_relay_configured.network_changed().await;
        no_relay_configured.close().await;

        let desktop = Endpoint::builder(presets::Minimal)
            .alpns(vec![REMOTE_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        let desktop_task = {
            let desktop = desktop.clone();
            tokio::spawn(async move {
                let connection = desktop.accept().await.unwrap().await.unwrap();
                let (mut send, mut recv) = connection.accept_bi().await.unwrap();
                let request = recv.read_to_end(MAX_REQUEST_BYTES).await.unwrap();
                send.write_all(&request).await.unwrap();
                send.finish().unwrap();
                connection.closed().await;
            })
        };
        let connection = DesktopConnection {
            connection: local_phone
                .endpoint
                .connect(desktop.addr(), REMOTE_ALPN)
                .await
                .unwrap(),
        };
        assert_eq!(connection.request("{}".into()).await.unwrap(), "{}");
        assert!(connection.rtt_ms().is_some(), "expected selected path RTT");
        connection.close();
        desktop_task.await.unwrap();
        local_phone.close().await;
        desktop.close().await;
    }

    /// The mobile-data case: no LAN path, only the desktop's key from the pairing code.
    #[tokio::test]
    #[ignore = "needs the Internet (n0 relays and dns.iroh.link); run explicitly"]
    async fn phone_reaches_desktop_by_key_alone_through_a_relay() {
        let desktop = Endpoint::builder(presets::N0)
            .alpns(vec![REMOTE_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        desktop.online().await;
        let accept = {
            let desktop = desktop.clone();
            tokio::spawn(async move {
                let connection = desktop.accept().await.unwrap().await.unwrap();
                let (mut send, mut recv) = connection.accept_bi().await.unwrap();
                let request = recv.read_to_end(MAX_REQUEST_BYTES).await.unwrap();
                send.write_all(&request).await.unwrap();
                send.finish().unwrap();
                connection.closed().await;
            })
        };
        let phone = PhoneEndpoint::bind_relay_only(generate_phone_secret())
            .await
            .unwrap();
        let key_only = format!(
            r#"{{"device":"{}","relay":null,"addrs":[]}}"#,
            to_hex(desktop.id().as_bytes())
        );
        let connection = phone.connect(key_only).await.unwrap();
        assert_eq!(
            connection.request(r#"{"echo":1}"#.into()).await.unwrap(),
            r#"{"echo":1}"#
        );
        assert_eq!(connection.route(), "relay");
        connection.close();
        phone.close().await;
        accept.abort();
        desktop.close().await;
    }

    /// A computer that is not online: the phone must blame the computer, not the network.
    #[tokio::test]
    #[ignore = "needs the Internet (n0 relays); run explicitly"]
    async fn an_absent_computer_is_not_reported_as_a_blocked_network() {
        start_developer_log();
        let phone = PhoneEndpoint::bind_relay_only(generate_phone_secret())
            .await
            .unwrap();
        let absent = phone_device_id(generate_phone_secret()).unwrap();
        let error = phone
            .connect(format!(
                r#"{{"device":"{absent}","relay":null,"addrs":[]}}"#
            ))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("your computer did not answer"),
            "{error}"
        );
        let log = developer_log();
        eprintln!("{}", log.join("\n"));
        assert!(
            log.iter()
                .any(|line| line.contains("dialling the computer"))
        );
        assert!(log.iter().any(|line| line.contains("relay")));
        phone.close().await;
    }

    #[tokio::test]
    #[ignore = "needs the Internet (n0 relays); run explicitly"]
    async fn diagnostics_report_the_relay_and_both_resolvers() {
        let phone = PhoneEndpoint::bind(generate_phone_secret(), false)
            .await
            .unwrap();
        phone.endpoint.online().await;
        let report: serde_json::Value = serde_json::from_str(&phone.diagnostics().await).unwrap();
        eprintln!("{report:#}");
        assert_eq!(report["relays"][0]["connected"], true);
        assert!(report["dns"]["phone"]["addresses"].as_u64().unwrap() > 0);
        phone.close().await;
    }

    /// The 4G failure: the pairing code names a relay the computer has since left, and the
    /// phone cannot look the computer up. Dialling through every default relay still works.
    #[tokio::test]
    #[ignore = "needs the Internet (n0 relays); run explicitly"]
    async fn every_default_relay_reaches_a_computer_that_moved_relay() {
        let desktop = Endpoint::builder(presets::N0)
            .alpns(vec![REMOTE_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        desktop.online().await;
        let home = desktop.addr().relay_urls().next().unwrap().clone();
        let accept = {
            let desktop = desktop.clone();
            tokio::spawn(async move {
                loop {
                    let Some(incoming) = desktop.accept().await else {
                        break;
                    };
                    if let Ok(connection) = incoming.await {
                        tokio::spawn(async move { connection.closed().await });
                    }
                }
            })
        };
        let stale = iroh::defaults::prod::default_relay_map()
            .urls::<Vec<RelayUrl>>()
            .into_iter()
            .find(|url| *url != home)
            .unwrap();
        let phone = Endpoint::builder(presets::N0)
            .clear_address_lookup()
            .clear_ip_transports()
            .bind()
            .await
            .unwrap();
        let only_stale =
            EndpointAddr::from_parts(desktop.id(), [TransportAddr::Relay(stale.clone())]);
        let control = tokio::time::timeout(
            Duration::from_secs(10),
            phone.connect(only_stale, REMOTE_ALPN),
        )
        .await;
        assert!(
            !matches!(control, Ok(Ok(_))),
            "the stale relay alone should not reach the computer"
        );
        let all = EndpointAddr::from_parts(
            desktop.id(),
            std::iter::once(TransportAddr::Relay(stale)).chain(
                iroh::defaults::prod::default_relay_map()
                    .urls::<Vec<RelayUrl>>()
                    .into_iter()
                    .map(TransportAddr::Relay),
            ),
        );
        let fixed =
            tokio::time::timeout(Duration::from_secs(15), phone.connect(all, REMOTE_ALPN)).await;
        assert!(matches!(fixed, Ok(Ok(_))), "{fixed:?}");
        accept.abort();
        phone.close().await;
        desktop.close().await;
    }

    /// Sovra's own relay: the computer is pinned to it, the pairing code names it, and the
    /// phone reaches the computer through it with no direct path and no n0 relay involved.
    /// Set `SOVRA_TEST_RELAY` to the relay under test (local `iroh-relay` or the deployment).
    #[tokio::test]
    #[ignore = "needs a running relay at SOVRA_TEST_RELAY; run explicitly"]
    async fn phone_reaches_a_computer_pinned_to_sovras_own_relay() {
        let relay: RelayUrl = std::env::var("SOVRA_TEST_RELAY").unwrap().parse().unwrap();
        let desktop = Endpoint::builder(presets::N0)
            .relay_mode(iroh::RelayMode::Custom(iroh::RelayMap::from_iter([
                relay.clone()
            ])))
            .alpns(vec![REMOTE_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), desktop.online())
            .await
            .expect("the computer reaches Sovra's relay");
        assert_eq!(desktop.addr().relay_urls().next(), Some(&relay));
        let accept = {
            let desktop = desktop.clone();
            tokio::spawn(async move {
                let connection = desktop.accept().await.unwrap().await.unwrap();
                let (mut send, mut recv) = connection.accept_bi().await.unwrap();
                let request = recv.read_to_end(MAX_REQUEST_BYTES).await.unwrap();
                send.write_all(&request).await.unwrap();
                send.finish().unwrap();
                connection.closed().await;
            })
        };
        let phone = PhoneEndpoint::bind_relay_only(generate_phone_secret())
            .await
            .unwrap();
        let code = format!(
            r#"{{"device":"{}","relay":"{relay}","addrs":[]}}"#,
            to_hex(desktop.id().as_bytes())
        );
        let connection = phone.connect(code).await.unwrap();
        assert_eq!(
            connection.request(r#"{"echo":2}"#.into()).await.unwrap(),
            r#"{"echo":2}"#
        );
        assert_eq!(connection.route(), "relay");
        connection.close();
        phone.close().await;
        accept.abort();
        desktop.close().await;
    }
}
