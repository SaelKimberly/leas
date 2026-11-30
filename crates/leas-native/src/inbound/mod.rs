//! SOCKS5 inbound: a local SOCKS5 server (RFC 1928/1929) that accepts
//! connections, routes them through the [`leas_route`] engine, and
//! forwards to direct / block / proxy outbounds.
//!
//! Composition mirrors xray/sing-box: `inbound → router → outbound`. The
//! router is the compiled [`Engine`]; each [`Decision::Route`] names an
//! outbound tag resolved against [`Socks5InboundConfig::outbounds`]. The
//! "proxy" outbound reuses [`crate::connect`] — see [`outbound`].
//!
//! Scope: TCP CONNECT plus UDP ASSOCIATE (when [`Socks5InboundConfig::udp`]
//! is enabled) — each datagram is routed through the engine with its own
//! destination, so a single association may reach direct, block, and proxy
//! outbounds. BIND is refused with `0x07 Command not supported`; a
//! `HijackDns` decision drops the datagram (the inbound has no built-in DNS
//! interceptor) and refuses TCP connections with `0x02`.

pub mod http;
pub mod mixed;
pub mod outbound;
pub mod socks5;

use std::fmt;
use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use compact_str::CompactString;
use leas_route::engine::decide_async;
use leas_route::ir::NetworkMask;
use leas_route::{ConnMeta, Decision, Engine, NetAddr, NetHost};
use smallvec::SmallVec;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};

use crate::BoxStream;
use crate::addr::{Host, TargetAddr};
use crate::error::{NativeError, timeouts};
use crate::mux_pool::{MuxPolicy, MuxPool};
use crate::telemetry::{
    Counted, Telemetry, TraceFailReason, TraceGuard, TraceKind, TraceSecurity, UNKNOWN_HOST,
};

pub use http::{HttpInbound, HttpInboundConfig};
pub use mixed::MixedInbound;
pub use outbound::{Outbound, OutboundKind, ProxyOutbound};
/// Default ceiling on concurrent accepted tunnels (spec 2026-11-23 T4).
///
/// One cap per session, shared by the mixed listener's two faces. It bounds
/// the resource a stalled peer can pin: without it a broken relay write holds
/// a socket, both relay buffers and a proxy sub-stream forever (issue 002).
pub const DEFAULT_MAX_CONNECTIONS: usize = 1024;

/// The accept-layer admission gate: a semaphore plus the reject count.
///
/// Cloned into every face of a listener that shares one socket, so the cap is
/// per session rather than per protocol.
#[derive(Clone, Debug)]
pub struct Admission {
    inner: Arc<AdmissionInner>,
}

#[derive(Debug)]
struct AdmissionInner {
    permits: Arc<Semaphore>,
    max: usize,
    rejected: std::sync::atomic::AtomicU64,
}

impl Admission {
    /// A gate admitting `max` concurrent connections (`0` = the default).
    #[must_use]
    pub fn new(max: usize) -> Self {
        let max = if max == 0 {
            DEFAULT_MAX_CONNECTIONS
        } else {
            max
        };
        Self {
            inner: Arc::new(AdmissionInner {
                permits: Arc::new(Semaphore::new(max)),
                max,
                rejected: std::sync::atomic::AtomicU64::new(0),
            }),
        }
    }

    /// Take one permit without queueing. `TryAcquireError` on a full gate: the
    /// caller refuses the connection instead of parking the accept loop.
    pub(crate) fn try_enter(&self) -> Option<OwnedSemaphorePermit> {
        if let Ok(permit) = Arc::clone(&self.inner.permits).try_acquire_owned() {
            return Some(permit);
        }
        let now = self
            .inner
            .rejected
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if now.is_multiple_of(1000) {
            tracing::warn!(
                max = self.inner.max,
                rejected = now + 1,
                "inbound admission gate full: refusing new connections"
            );
        }
        None
    }
}

impl Default for Admission {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_CONNECTIONS)
    }
}

/// Inbound tag reported to the router when [`HttpInboundConfig`] doesn't
/// override it.
pub const DEFAULT_HTTP_INBOUND_TAG: &str = "http-in";
/// Inbound tag reported to the router when [`Socks5InboundConfig`] doesn't
/// override it.
pub const DEFAULT_INBOUND_TAG: &str = "socks-in";

/// The `BND.ADDR`/`BND.PORT` echoed in replies: this inbound reports a
/// zero address (the client already knows its peer; RFC 1928 allows it).
const BIND_ZERO: TargetAddr = TargetAddr {
    host: Host::Ip(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
    port: 0,
};

/// Telemetry context threaded into an inbound by [`crate::server`] (the
/// connected-profile session). `None` on a config keeps the inbound
/// telemetry-free — existing consumers and tests are untouched.
#[derive(Clone)]
pub struct TraceCtx {
    /// Event sink.
    pub telemetry: Telemetry,
    /// Inbound leg kind stamped on every trace row.
    pub kind: TraceKind,
    /// Outbound protocol name (`"vless"`, …) — shared across every leg.
    pub protocol: Arc<str>,
    /// Outbound transport name (`"tcp"`, `"ws"`, …) — shared across legs.
    pub transport: Arc<str>,
    /// Outbound security layer.
    pub security: TraceSecurity,
}

impl TraceCtx {
    /// Report a leg refused before it could reach a relay.
    ///
    /// `outbound` is the tag the route chose when it named one (`block`,
    /// `proxy`, …); `None` for `Reject`/`HijackDns`, which name no outbound.
    pub fn failed(&self, dest: &str, reason: TraceFailReason, outbound: Option<&str>) {
        self.telemetry.failed(self.kind, dest, reason, outbound);
    }
}

/// Configuration for a [`Socks5Inbound`].
#[derive(Clone)]
pub struct Socks5InboundConfig {
    /// Address to bind (e.g. `127.0.0.1:1080`).
    pub listen: SocketAddr,
    /// RFC 1929 username/password; `None` = no-auth.
    pub auth: Option<(String, String)>,
    /// Inbound tag reported to the router (`ConnMeta.inbound_tag`).
    pub inbound_tag: Arc<str>,
    /// Compiled routing engine.
    pub engine: Arc<Engine>,
    /// Tagged outbounds the router may select.
    pub outbounds: Vec<Outbound>,
    /// Accept UDP ASSOCIATE (relayed per datagram through the router). Off
    /// keeps the `0x07 Command not supported` refusal.
    pub udp: bool,
    /// Per-connection telemetry (trace rows + byte counting); `None` off.
    pub trace: Option<TraceCtx>,
    /// When set, `serve` stops accepting and in-flight connections abort
    /// once the sender marks shutdown (`send(true)` or drop).
    pub shutdown: Option<watch::Receiver<bool>>,
    /// Mux carriers shared by this inbound's legs (spec 2026-11-17 §6). One
    /// pool per inbound: a profile switch drops the inbound and every carrier
    /// with it.
    pub mux_pool: Arc<MuxPool>,
    /// Mux policy for this inbound (default-on, caps, idle window).
    pub mux_policy: MuxPolicy,
    /// Accept-layer cap; a mixed listener shares this one gate with its HTTP
    /// face.
    pub admission: Admission,
}

impl Socks5InboundConfig {
    /// Builds a config with no auth, the default inbound tag, and UDP
    /// ASSOCIATE enabled (sing-box socks inbounds default UDP on).
    #[must_use]
    pub fn new(listen: SocketAddr, engine: Arc<Engine>, outbounds: Vec<Outbound>) -> Self {
        Self {
            listen,
            auth: None,
            inbound_tag: Arc::from(DEFAULT_INBOUND_TAG),
            engine,
            outbounds,
            udp: true,
            trace: None,
            shutdown: None,
            mux_pool: Arc::new(MuxPool::new()),
            mux_policy: MuxPolicy::default(),
            admission: Admission::default(),
        }
    }

    /// Sets the accept-layer admission gate (shared with a mixed listener's
    /// HTTP face).
    #[must_use]
    pub fn with_admission(mut self, admission: Admission) -> Self {
        self.admission = admission;
        self
    }

    /// Requires RFC 1929 username/password authentication.
    #[must_use]
    pub fn with_auth(mut self, username: impl Into<String>, password: impl Into<String>) -> Self {
        self.auth = Some((username.into(), password.into()));
        self
    }
}

impl fmt::Debug for Socks5InboundConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Socks5InboundConfig")
            .field("listen", &self.listen)
            .field("auth", &self.auth.as_ref().map(|_| "<redacted>"))
            .field("inbound_tag", &self.inbound_tag)
            .field("outbounds", &self.outbounds)
            .field("trace", &self.trace.is_some())
            .field("shutdown", &self.shutdown.is_some())
            .field("mux", &self.mux_policy)
            .finish_non_exhaustive()
    }
}

/// A bound SOCKS5 server.
pub struct Socks5Inbound {
    listener: TcpListener,
    config: Arc<Socks5InboundConfig>,
}

impl Socks5Inbound {
    /// Binds the listener; call [`Self::serve`] to accept connections.
    ///
    /// # Errors
    /// Returns [`NativeError::Io`] when the listen address cannot be bound.
    pub async fn bind(config: Socks5InboundConfig) -> Result<Self, NativeError> {
        let listener = TcpListener::bind(config.listen).await?;
        warn_if_open_relay(&listener, config.auth.is_some(), "socks5 inbound");
        Ok(Self {
            listener,
            config: Arc::new(config),
        })
    }

    /// The bound local address (useful when listening on port 0).
    ///
    /// # Errors
    /// Returns [`NativeError::Io`] when the kernel reports no local address.
    pub fn local_addr(&self) -> Result<SocketAddr, NativeError> {
        self.listener.local_addr().map_err(NativeError::Io)
    }

    /// Runs the accept loop forever, spawning one task per connection.
    ///
    /// Returns when a configured `shutdown` receiver fires. When `shutdown` is
    /// set, in-flight connection tasks abort with it (the future drop closes
    /// their sockets).
    ///
    /// A failed `accept` never ends the loop: see [`absorb_accept_error`].
    ///
    /// # Errors
    /// Never fails today — every `accept` error is absorbed and retried, so the
    /// loop ends only on shutdown. The fallible signature stays for a listener
    /// fault a future revision cannot absorb.
    pub async fn serve(self) -> Result<(), NativeError> {
        loop {
            let accept = self.listener.accept();
            let accepted = match &self.config.shutdown {
                Some(rx) => {
                    let mut rx = rx.clone();
                    tokio::select! {
                        biased;
                        _ = rx.changed() => return Ok(()),
                        accepted = accept => accepted,
                    }
                }
                None => accept.await,
            };
            let (conn, peer) = match accepted {
                Ok(pair) => pair,
                Err(error) => {
                    absorb_accept_error(&error, "socks5 inbound").await;
                    continue;
                }
            };
            // Disable Nagle: interactive traffic through a local proxy should
            // not sit in the output buffer for up to 200ms (Go cores enable
            // TCP_NODELAY by default).
            if let Err(error) = conn.set_nodelay(true) {
                tracing::debug!(%peer, %error, "socks5 inbound: set_nodelay failed");
            }
            let Some(permit) = self.config.admission.try_enter() else {
                // The gate is full: refuse the connection instead of parking
                // this loop (a stalled peer must not block new clients).
                drop(conn);
                continue;
            };
            let config = Arc::clone(&self.config);
            let shutdown = config.shutdown.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let handle = handle_conn(config, conn, peer);
                match shutdown {
                    Some(rx) => {
                        let mut rx = rx;
                        tokio::select! {
                            biased;
                            _ = rx.changed() => {}
                            result = handle => {
                                if let Err(error) = result {
                                    tracing::debug!(%peer, %error, "socks5 inbound: connection closed");
                                }
                            }
                        }
                    }
                    None => {
                        if let Err(error) = Box::pin(handle).await {
                            tracing::debug!(%peer, %error, "socks5 inbound: connection closed");
                        }
                    }
                }
            });
        }
    }
}

/// Breather after an `accept` failure that is not the failed connection's own
/// fault: descriptor or buffer exhaustion clears when live connections close,
/// and spinning on it would burn a core for nothing.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(500);

/// Absorb an `accept` failure and keep the listener alive.
///
/// A dead accept loop is worse than a slow one: the TUI still reports
/// Connected while nothing is listening. A fault belonging to the connection
/// that failed (a client that vanished mid-handshake) retries immediately;
/// anything else — `EMFILE`, `ENOBUFS`, a transient kernel refusal — waits out
/// [`ACCEPT_BACKOFF`] first, because those clear only as live work drains.
async fn absorb_accept_error(error: &std::io::Error, who: &str) {
    use std::io::ErrorKind;

    if matches!(
        error.kind(),
        ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionRefused
            | ErrorKind::ConnectionReset
            | ErrorKind::Interrupted
            | ErrorKind::WouldBlock
    ) {
        tracing::debug!(%error, "{who}: accept failed for one connection; continuing");
        return;
    }
    tracing::warn!(%error, "{who}: accept failed; retrying after {ACCEPT_BACKOFF:?}");
    tokio::time::sleep(ACCEPT_BACKOFF).await;
}

/// Warn once, at bind time, when an inbound is reachable beyond this host
/// without credentials.
///
/// An inbound on a non-loopback address with no authentication is an open
/// relay: every host that can route to it proxies through this profile, and
/// the TUI's "listening" line does not say so.
fn warn_if_open_relay(listener: &TcpListener, has_auth: bool, who: &str) {
    if has_auth {
        return;
    }
    let Ok(addr) = listener.local_addr() else {
        return;
    };
    if addr.ip().is_loopback() {
        return;
    }
    tracing::warn!(
        %addr,
        "{who}: listening on a non-loopback address with no authentication — \
         every host that can reach it can proxy through this profile"
    );
}

/// One connection: negotiate, then dispatch by command.
pub(super) async fn handle_conn(
    config: Arc<Socks5InboundConfig>,
    mut conn: TcpStream,
    peer: SocketAddr,
) -> Result<(), NativeError> {
    // Method negotiation (greeting + optional RFC 1929 auth).
    let negotiated = tokio::time::timeout(
        timeouts::PROTOCOL,
        socks5::negotiate(&mut conn, config.auth.as_ref()),
    )
    .await;
    match negotiated {
        Err(_) => {
            if let Some(trace) = &config.trace {
                trace.failed(UNKNOWN_HOST, TraceFailReason::Auth, None);
            }
            return Err(NativeError::Timeout {
                step: "socks5 negotiate",
                limit: timeouts::PROTOCOL,
            });
        }
        Ok(Err(error)) => {
            if let Some(trace) = &config.trace {
                trace.failed(UNKNOWN_HOST, TraceFailReason::Auth, None);
            }
            return Err(error.into());
        }
        Ok(Ok(())) => {}
    }

    // Request.
    let request =
        match tokio::time::timeout(timeouts::PROTOCOL, socks5::read_request(&mut conn)).await {
            Err(_) => {
                if let Some(trace) = &config.trace {
                    trace.failed(UNKNOWN_HOST, TraceFailReason::Malformed, None);
                }
                return Err(NativeError::Timeout {
                    step: "socks5 request",
                    limit: timeouts::PROTOCOL,
                });
            }
            Ok(Err(error)) => {
                if let Some(trace) = &config.trace {
                    trace.failed(UNKNOWN_HOST, TraceFailReason::Malformed, None);
                }
                return Err(error.into());
            }
            Ok(Ok(request)) => request,
        };

    match request.cmd {
        socks5::Command::Connect => Box::pin(handle_connect(&config, conn, peer, request)).await,
        // UDP ASSOCIATE only when the gate is on.
        socks5::Command::UdpAssociate if config.udp => run_udp_associate(config, conn, peer).await,
        // BIND is never supported; UDP ASSOCIATE with the gate off.
        socks5::Command::Bind | socks5::Command::UdpAssociate => {
            socks5::write_reply(
                &mut conn,
                socks5::ReplyCode::CommandNotSupported,
                &BIND_ZERO,
            )
            .await?;
            Ok(())
        }
    }
}

/// Handle a TCP CONNECT: route the destination, dial the outbound, relay.
async fn handle_connect(
    config: &Socks5InboundConfig,
    mut conn: TcpStream,
    peer: SocketAddr,
    request: socks5::Socks5Request,
) -> Result<(), NativeError> {
    // Route the destination.
    let dest = dest_str(&request.target);
    let fail = |reason: TraceFailReason, outbound: Option<&str>| {
        if let Some(trace) = &config.trace {
            trace.failed(&dest, reason, outbound);
        }
    };
    let mut meta = ConnMeta {
        target: target_to_net(&request.target),
        network: NetworkMask::TCP,
        inbound_tag: Some(config.inbound_tag.clone()),
        source: Some(peer),
        source_resolved_ips: Vec::new(),
        payload_prefix: None,
        sniffed: None,
        sni_host: None,
        resolved_host_ips: Vec::new(),
    };
    let decision = decide_async(&config.engine, &mut meta).await;

    match decision {
        Decision::Route { tag, override_addr } => {
            let Some(outbound) = config.outbounds.iter().find(|o| o.tag.as_str() == &*tag) else {
                tracing::warn!(%tag, "socks5 inbound: routing decision named an unknown outbound");
                fail(TraceFailReason::NoOutbound, None);
                socks5::write_reply(&mut conn, socks5::ReplyCode::GeneralFailure, &BIND_ZERO)
                    .await?;
                return Ok(());
            };
            match &outbound.kind {
                OutboundKind::Block => {
                    fail(TraceFailReason::Blocked, Some(&outbound.tag));
                    socks5::write_reply(
                        &mut conn,
                        socks5::ReplyCode::ConnectionNotAllowed,
                        &BIND_ZERO,
                    )
                    .await?;
                    Ok(())
                }
                kind => {
                    let target = override_addr
                        .map(|a| net_to_target(&a))
                        .unwrap_or(request.target);
                    let upstream =
                        match outbound::dial(kind, &target, &config.mux_pool, &config.mux_policy)
                            .await
                        {
                            Ok(stream) => stream,
                            Err(error) => {
                                tracing::warn!(
                                    %tag,
                                    ?target,
                                    %error,
                                    "socks5 inbound: outbound dial failed"
                                );
                                fail(TraceFailReason::Dial, Some(&outbound.tag));
                                socks5::write_reply(&mut conn, reply_for(&error), &BIND_ZERO)
                                    .await?;
                                return Ok(());
                            }
                        };
                    socks5::write_reply(&mut conn, socks5::ReplyCode::Succeeded, &BIND_ZERO)
                        .await?;
                    match &config.trace {
                        Some(trace) => {
                            traced_relay(trace, conn, upstream, &target, &[], &outbound.tag).await
                        }
                        None => Box::pin(outbound::relay(conn, upstream)).await,
                    }
                }
            }
        }
        Decision::Reject { .. } => {
            fail(TraceFailReason::Rejected, None);
            socks5::write_reply(
                &mut conn,
                socks5::ReplyCode::ConnectionNotAllowed,
                &BIND_ZERO,
            )
            .await?;
            Ok(())
        }
        Decision::HijackDns => {
            // The inbound has no built-in DNS interceptor; refuse explicitly
            // (explicit absence beats silent fallthrough).
            tracing::warn!("socks5 inbound: HijackDns decision is not implemented; rejecting");
            fail(TraceFailReason::HijackDns, None);
            socks5::write_reply(
                &mut conn,
                socks5::ReplyCode::ConnectionNotAllowed,
                &BIND_ZERO,
            )
            .await?;
            Ok(())
        }
    }
}

/// Relay a routed TCP leg with telemetry: per-connection up/down counters,
/// one trace open/close pair, and the shared poller traffic deltas.
///
/// The upstream is wrapped TWICE: the inner [`Counted`] feeds this leg's own
/// atomics (the totals the close row reports), the outer one feeds the shared
/// telemetry counters, so the 3 s delta poller sees bytes AS THEY FLOW instead
/// of one lump when the leg ends.
///
/// `prefix` is client payload that arrived together with the inbound's request
/// head (an HTTP `CONNECT` client that pipelines its first TLS record): it goes
/// upstream first, through the wrappers, so it is counted like every other
/// client byte instead of vanishing with the parser's buffer.
///
/// The close row belongs to a [`TraceGuard`], so it fires even when this future
/// is dropped mid-leg by the inbound's shutdown arm.
async fn traced_relay(
    trace: &TraceCtx,
    conn: TcpStream,
    upstream: BoxStream,
    target: &TargetAddr,
    prefix: &[u8],
    outbound: &str,
) -> Result<(), NativeError> {
    let dest = dest_str(target);
    let peer = conn
        .peer_addr()
        .map_or_else(|_| "unknown".into(), |a| a.to_string());
    tracing::info!("accepted {:?} {peer} -> {dest}", trace.kind);
    let conn_id = trace.telemetry.opened(
        trace.kind,
        dest.as_str(),
        trace.protocol.clone(),
        trace.transport.clone(),
        trace.security,
    );
    let (up, down) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    let mut guard: TraceGuard =
        trace
            .telemetry
            .guard(conn_id, Arc::clone(&up), Arc::clone(&down), Some(outbound));
    let mut counted = trace.telemetry.counted(Counted::new(upstream, up, down));
    if !prefix.is_empty()
        && let Err(error) = counted.write_all(prefix).await
    {
        let error = NativeError::Io(error);
        tracing::debug!(%error, "{peer} -> {dest}: replaying the pipelined head payload failed");
        guard.finish(Some(error.to_string()));
        return Err(error);
    }
    let result = Box::pin(outbound::relay(conn, Box::new(counted))).await;
    let (up, down) = guard.bytes();
    let elapsed_ms = guard.elapsed_ms();
    if let Some(error) = result.as_ref().err() {
        tracing::info!("closed {peer} -> {dest} error={error} up={up} down={down} {elapsed_ms}ms");
    } else {
        tracing::info!("closed {peer} -> {dest} up={up} down={down} {elapsed_ms}ms");
    }
    guard.finish(result.as_ref().err().map(ToString::to_string));
    result
}

/// Host key for telemetry: no port, no brackets. `CompactString` keeps an
/// IPv4 literal or a short name inline (no heap per datagram).
fn host_key(host: &Host) -> CompactString {
    match host {
        Host::Ip(ip) => ip_key(*ip),
        Host::Domain(domain) => CompactString::new(domain),
    }
}

/// The same key for an address seen on the wire (a reply's source).
fn ip_key(ip: IpAddr) -> CompactString {
    let mut out = CompactString::new("");
    let _ = write!(out, "{ip}");
    out
}

/// `host:port` display form for trace rows (IPv6 literals bracketed).
#[must_use]
fn dest_str(target: &TargetAddr) -> String {
    match &target.host {
        Host::Ip(IpAddr::V6(ip)) => format!("[{ip}]:{}", target.port),
        Host::Ip(ip) => format!("{ip}:{}", target.port),
        Host::Domain(domain) => format!("{domain}:{}", target.port),
    }
}

/// How long an association may wait for its FIRST client datagram before the
/// relay gives up and releases its sockets. Once a datagram has arrived the
/// controlling TCP connection is the only lifetime authority (RFC 1928 §7).
const UDP_PIN_DEADLINE: Duration = Duration::from_secs(60);

/// Minimum spacing between retries of a failed per-association resource: the
/// proxy tunnel and the upstream socket binds. Without it a permanently
/// unavailable resource — a dead proxy, or `[::]:0` on a host with IPv6
/// disabled — is retried once per datagram, each costing a syscall and a
/// persisted debug event.
const RETRY_BACKOFF: Duration = Duration::from_secs(1);

/// Queue depth per proxy leg. UDP has no delivery guarantee: a full queue
/// drops the datagram rather than stalling the relay loop.
const PROXY_QUEUE_DEPTH: usize = 256;
/// Cap on queued (unsent) proxy-leg payload bytes per association: 256 queue
/// slots of 64 KiB datagrams could otherwise pin 16 MB behind a slow tunnel.
/// The gate below drops (not queues) past this — same drop-newest policy as
/// the existing `Full` arm, since tokio mpsc cannot drop-oldest.
const PROXY_QUEUE_BYTES: usize = 1_000_000;

/// Handle a UDP ASSOCIATE: reply with the bound client-facing UDP port, then
/// relay datagrams until the controlling TCP connection closes (RFC 1928 §7).
async fn run_udp_associate(
    config: Arc<Socks5InboundConfig>,
    mut conn: TcpStream,
    peer: SocketAddr,
) -> Result<(), NativeError> {
    // Bind the client-facing socket on the concrete address the client
    // reached (the accepted connection's local address), so replies are
    // routable back even when the listener is on a wildcard address. The
    // v4-mapped form of a dual-stack accept is unmapped first: an AF_INET
    // client cannot send to `::ffff:a.b.c.d`, and `BND.ADDR` must name an
    // address it can reach.
    let listen_ip = unmap_v6(conn.local_addr().map_err(NativeError::Io)?).ip();
    let client_udp = UdpSocket::bind(SocketAddr::new(listen_ip, 0)).await?;
    let bind_port = client_udp.local_addr().map_err(NativeError::Io)?.port();
    let bind = TargetAddr::new(Host::Ip(listen_ip), bind_port);
    socks5::write_reply(&mut conn, socks5::ReplyCode::Succeeded, &bind).await?;
    tracing::debug!(%peer, bind_port, "socks5 inbound: udp associate established");

    // AWAIT the relay: the accept-layer permit is held by this connection's
    // task, and a spawned relay would outlive it — releasing the permit while
    // the association still holds its control socket, its UDP sockets and its
    // buffers, which is exactly what the cap exists to bound (admission
    // review, 2026-11-23). The relay observes `config.shutdown` itself, so a
    // profile switch still ends the association.
    if let Err(error) = run_udp_relay(config, conn, client_udp, peer).await {
        tracing::debug!(%error, "socks5 inbound: udp relay closed");
    }
    Ok(())
}

/// Relay datagrams for one UDP ASSOCIATE until the controlling TCP connection
/// closes.
///
/// The control connection is watched from the first poll: a client that
/// associates and then disconnects without sending a datagram must not park
/// this task (and its two sockets) forever. An association that never
/// receives a datagram also expires after [`UDP_PIN_DEADLINE`].
///
/// The inbound's `shutdown` signal ends the association too: the relay is
/// awaited by the connection's own task (so the admission permit covers it),
/// but the signal arrives asynchronously, so without an arm of its own a live
/// association would keep forwarding datagrams through the PREVIOUS profile's
/// tunnel after a disconnect.
async fn run_udp_relay(
    config: Arc<Socks5InboundConfig>,
    conn: TcpStream,
    client_udp: UdpSocket,
    peer: SocketAddr,
) -> Result<(), NativeError> {
    // The write half stays alive so the control connection stays open; the
    // client signals the end by closing its side (read half → EOF).
    let (mut control, _control_w) = tokio::io::split(conn);

    // Cloned before `config` moves into the relay state below.
    let mut shutdown = config.shutdown.clone();

    let mut relay = UdpRelay {
        config,
        peer,
        source: None,
        client_udp: Arc::new(client_udp),
        out_v4: None,
        out_v6: None,
        out4_buf: Vec::new(),
        out6_buf: Vec::new(),
        dns_cache: Arc::new(DnsCache::default()),
        reply_buf: Vec::new(),
        proxy: None,
        proxy_retry_at: None,
        bind_retry_at: None,
        hijack_warned: false,
        seen: SmallVec::new(),
        row: None,
        route_cache: std::collections::HashMap::new(),
    };

    // Eager: a datagram needs a buffer to land in, so this 64 KiB is paid by
    // every association that gets this far. Only the UPSTREAM buffers below
    // are deferred (they wait for their socket).
    let mut client_buf = vec![0u8; 64 * 1024];
    let mut control_byte = [0u8; 1];
    let pin_deadline = tokio::time::sleep(UDP_PIN_DEADLINE);
    tokio::pin!(pin_deadline);

    loop {
        tokio::select! {
            // The session ended (disconnect, profile switch): the association
            // dies with it. Returning drops `relay`, which closes both sockets
            // and aborts the proxy leg — and the leg's reply task with it.
            () = shutdown_signal(shutdown.as_mut()) => {
                tracing::debug!(%peer, "socks5 inbound: udp association ending on shutdown");
                return Ok(());
            }
            // The controlling TCP connection closed or errored: the
            // association ends (a received byte is protocol garbage too).
            result = control.read(&mut control_byte) => {
                match result {
                    Ok(0) => tracing::trace!("socks5 inbound: udp control EOF"),
                    Ok(_) => tracing::debug!("socks5 inbound: udp control garbage, closing"),
                    Err(error) => tracing::debug!(%error, "socks5 inbound: udp control error"),
                }
                return Ok(());
            }
            // No client datagram ever arrived: release the association.
            () = &mut pin_deadline, if relay.source.is_none() => {
                tracing::debug!(
                    %peer,
                    "socks5 inbound: udp association expired before its first datagram"
                );
                return Ok(());
            }
            // A client datagram to forward.
            result = relay.client_udp.recv_from(&mut client_buf) => {
                let (len, from) = match result {
                    Ok(pair) => pair,
                    Err(error) => {
                        tracing::debug!(%error, "socks5 inbound: udp client recv error");
                        return Ok(());
                    }
                };
                if !relay.accept_source(from) {
                    continue;
                }
                relay.forward_client(&client_buf[..len]).await;
            }
            // A direct-outbound reply (IPv4 upstream).
            result = recv_from_opt(relay.out_v4.as_deref(), &mut relay.out4_buf),
                if relay.out_v4.is_some() =>
            {
                if !relay.reply_to_client(result, true).await {
                    return Ok(());
                }
            }
            // A direct-outbound reply (IPv6 upstream).
            result = recv_from_opt(relay.out_v6.as_deref(), &mut relay.out6_buf),
                if relay.out_v6.is_some() =>
            {
                if !relay.reply_to_client(result, false).await {
                    return Ok(());
                }
            }
        }
    }
}

/// `recv_from` on an optional socket. The `None` arm never resolves, so the
/// branch is inert until its `if` guard sees a socket — no dead match arm and
/// no immediately-ready branch that could spin the relay loop.
async fn recv_from_opt(
    sock: Option<&UdpSocket>,
    buf: &mut [u8],
) -> std::io::Result<(usize, SocketAddr)> {
    match sock {
        Some(sock) => sock.recv_from(buf).await,
        None => std::future::pending().await,
    }
}

/// Resolve when the inbound's shutdown signal fires (or its sender is dropped);
/// never resolve when the inbound has no shutdown wired.
///
/// `watch::Receiver::changed` is cancel-safe, so this may sit in a `select!`
/// arm inside a loop without missing a signal.
async fn shutdown_signal(rx: Option<&mut watch::Receiver<bool>>) {
    match rx {
        // `Err` means every sender is gone, which is a shutdown too.
        Some(rx) => {
            let _ = rx.changed().await;
        }
        None => std::future::pending().await,
    }
}

/// A datagram queued for the proxy leg. The destination is unresolved: the
/// leg owns resolution so the relay loop never waits on DNS.
struct ProxyDatagram {
    dest: TargetAddr,
    payload: bytes::Bytes,
}

/// A spawned task aborted when this handle drops.
///
/// Dropping a bare [`tokio::task::JoinHandle`] only DETACHES its task, so a
/// cancelled association would leave its reply reader parked on a dead tunnel
/// forever, holding the tunnel half and the client socket. Every
/// per-association task therefore travels in this wrapper.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The proxy side of an association: a task owning the datagram tunnel, fed
/// over a queue.
///
/// The tunnel is NEVER read from the relay's `select!`: a stream carrier's
/// frame read spans several awaits, so a cancelled read would lose bytes and
/// desynchronise the tunnel. The leg splits the tunnel
/// ([`crate::PacketTunnel::split`]) and gives the reader its own task, where
/// its future is never cancelled.
struct ProxyLeg {
    /// Routing tag this leg serves; a datagram routed to another proxy tag is
    /// dropped (one association carries one tunnel).
    tag: String,
    queue: mpsc::Sender<ProxyDatagram>,
    /// Unsent payload bytes currently queued (sender + leg both hold this):
    /// the send gate refuses past [`PROXY_QUEUE_BYTES`], the leg releases on
    /// `recv`. Plain counter (not a semaphore): the leg never blocks the
    /// relay, it just stops receiving when slow.
    queued_bytes: Arc<AtomicUsize>,
    /// The leg task, aborted when the leg drops: an association that ends —
    /// control EOF, shutdown, relay error — must take its tunnel down instead
    /// of leaving it forwarding to the previous profile.
    _task: AbortOnDrop,
}

/// One association's datagram totals, shared with the tasks that move its
/// bytes (the proxy leg's two halves, the direct resolver task).
#[derive(Clone)]
struct UdpBytes {
    up: Arc<AtomicU64>,
    down: Arc<AtomicU64>,
}

impl UdpBytes {
    fn new() -> Self {
        Self {
            up: Arc::new(AtomicU64::new(0)),
            down: Arc::new(AtomicU64::new(0)),
        }
    }

    fn sent(&self, bytes: usize) {
        self.up
            .fetch_add(u64::try_from(bytes).unwrap_or(u64::MAX), Ordering::Relaxed);
    }

    fn received(&self, bytes: usize) {
        self.down
            .fetch_add(u64::try_from(bytes).unwrap_or(u64::MAX), Ordering::Relaxed);
    }
}

/// The association's activity row (spec D4): `Opened` on the first forwarded
/// datagram, `Closed` with the association's totals on every exit path.
///
/// The close goes through [`Telemetry::closed_precounted`] — the per-datagram
/// `udp_sent`/`udp_received` calls are the host accounting, so folding this
/// close again would double it.
struct UdpRow {
    telemetry: Telemetry,
    conn_id: u64,
    bytes: UdpBytes,
    started: Instant,
}

impl Drop for UdpRow {
    fn drop(&mut self) {
        self.telemetry.closed_precounted(
            self.conn_id,
            self.bytes.up.load(Ordering::Relaxed),
            self.bytes.down.load(Ordering::Relaxed),
            u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            None,
        );
    }
}

/// Per-association UDP relay state.
struct UdpRelay {
    config: Arc<Socks5InboundConfig>,
    /// Peer of the controlling TCP connection: the only host allowed to drive
    /// this association.
    peer: SocketAddr,
    /// Pinned client datagram source, set by the first accepted datagram.
    source: Option<SocketAddr>,
    /// Client-facing socket. Shared with the proxy leg, which writes replies
    /// straight to the client.
    client_udp: Arc<UdpSocket>,
    /// Direct-outbound sockets, one per address family, created on demand.
    out_v4: Option<Arc<UdpSocket>>,
    out_v6: Option<Arc<UdpSocket>>,
    /// Receive buffers, allocated when their socket is (issue 003: an
    /// association that never forwards a datagram used to pin 192 KiB).
    out4_buf: Vec<u8>,
    out6_buf: Vec<u8>,
    /// Domain → address cache for the association lifetime, shared with the
    /// spawned resolve-and-send tasks.
    dns_cache: Arc<DnsCache>,
    /// Reply framing buffer, reused for every downlink datagram.
    reply_buf: Vec<u8>,
    /// The proxy leg, opened on the first proxy-routed datagram.
    proxy: Option<ProxyLeg>,
    /// Earliest instant a new proxy leg may be opened after a failure.
    proxy_retry_at: Option<Instant>,
    /// Earliest instant a failed upstream socket bind may be retried.
    bind_retry_at: Option<Instant>,
    hijack_warned: bool,
    /// Hosts this association already counted in `conns` (inline, no hashing).
    seen: SmallVec<[CompactString; 4]>,
    /// The association's activity row, opened on the first forwarded datagram.
    row: Option<UdpRow>,
    /// Recent routing decisions by `(host, port)`: a UDP flow sends one
    /// datagram per packet, and every datagram used to run the full router
    /// (two DNS caches + a payload copy) for the same answer (issue 016).
    /// Bounded, short TTL: a settings save builds a new engine, and a stale
    /// decision must age out instead of pinning the old policy.
    route_cache: std::collections::HashMap<(CompactString, u16), (Decision, Instant)>,
}

/// How long one association may reuse a routing decision.
const UDP_ROUTE_TTL: Duration = Duration::from_secs(30);
/// Most decisions one association keeps; past this the map is cleared (a
/// datagram flow that talks to 64 destinations has no hot 5-tuple anyway).
const UDP_ROUTE_CACHE_MAX: usize = 64;

impl UdpRelay {
    /// Open the association's activity row on its first forwarded datagram:
    /// the destination is what the row names, and an association that never
    /// forwards one writes no row.
    fn open_row(&mut self, dest: &TargetAddr) {
        if self.row.is_some() {
            return;
        }
        let Some(trace) = &self.config.trace else {
            return;
        };
        let conn_id = trace.telemetry.opened(
            TraceKind::UdpAssoc,
            dest_str(dest),
            trace.protocol.clone(),
            trace.transport.clone(),
            trace.security,
        );
        let bytes = UdpBytes::new();
        self.row = Some(UdpRow {
            telemetry: trace.telemetry.clone(),
            conn_id,
            bytes,
            started: Instant::now(),
        });
    }

    /// The counters a spawned task needs, if the row exists.
    fn row_bytes(&self) -> Option<UdpBytes> {
        self.row.as_ref().map(|row| row.bytes.clone())
    }

    /// Report one datagram this association could not deliver.
    fn drop_datagram(&self, host: Option<&str>, bytes: usize) {
        if let Some(trace) = &self.config.trace {
            trace
                .telemetry
                .udp_dropped(host, u64::try_from(bytes).unwrap_or(u64::MAX));
        }
    }

    /// Count this host once per association — the Sniffer `conns` column.
    fn note_conn(&mut self, host: &str, outbound: &str) {
        // The list exists to count each host ONCE; its length was unbounded and
        // every datagram scanned it linearly, so a QUIC flow could grow it
        // without limit (issue 027). Past the cap, a new host is not counted
        // individually — the counter is telemetry, the association's memory is
        // not.
        const MAX_SEEN_CONNS: usize = 64;
        if self.seen.iter().any(|seen| seen == host) {
            return;
        }
        if self.seen.len() >= MAX_SEEN_CONNS {
            return;
        }
        self.seen.push(CompactString::new(host));
        if let Some(trace) = &self.config.trace {
            trace.telemetry.udp_conn(host, outbound);
        }
    }

    /// Decide whether a datagram source may drive this association.
    ///
    /// The first datagram from the control connection's peer address pins the
    /// association (RFC 1928 §7 permits limiting it). Datagrams from any
    /// other host are dropped: without this check any local process — or any
    /// LAN host, for a non-loopback listener — could race the real client,
    /// have its traffic proxied under the client's routing identity, and
    /// silently take the association over.
    fn accept_source(&mut self, from: SocketAddr) -> bool {
        match self.source {
            Some(pinned) if pinned == from => true,
            Some(_) => {
                tracing::debug!(%from, "socks5 inbound: udp datagram from an unpinned source");
                false
            }
            None => {
                if from.ip() != self.peer.ip() {
                    tracing::debug!(
                        %from,
                        peer = %self.peer,
                        "socks5 inbound: udp datagram from a host other than the control peer"
                    );
                    return false;
                }
                tracing::debug!(%from, "socks5 inbound: udp association pinned");
                self.source = Some(from);
                true
            }
        }
    }

    /// Wrap an upstream reply and send it to the pinned client. Returns
    /// `false` when the association must end.
    async fn reply_to_client(
        &mut self,
        result: std::io::Result<(usize, SocketAddr)>,
        ipv4: bool,
    ) -> bool {
        let (len, src) = match result {
            Ok(pair) => pair,
            Err(error) => {
                tracing::debug!(%error, "socks5 inbound: udp upstream recv error");
                return false;
            }
        };
        let Some(source) = self.source else {
            // An upstream socket exists only after a client datagram, which
            // pins the source.
            return false;
        };
        let buf = if ipv4 {
            &self.out4_buf[..len]
        } else {
            &self.out6_buf[..len]
        };
        write_reply(&mut self.reply_buf, src, buf);
        match self.client_udp.send_to(&self.reply_buf, source).await {
            Ok(_) => {
                if let Some(row) = &self.row {
                    row.bytes.received(len);
                }
                if let Some(trace) = &self.config.trace {
                    trace
                        .telemetry
                        .udp_received(&ip_key(src.ip()), u64::try_from(len).unwrap_or(u64::MAX));
                }
                // Grow-only buffer would pin the association's high-water mark
                // forever; drop oversized capacity back once drained.
                if self.reply_buf.capacity() > 16384 {
                    self.reply_buf.shrink_to(2048);
                }
                true
            }
            Err(error) => {
                tracing::debug!(%error, "socks5 inbound: udp reply to client failed");
                false
            }
        }
    }

    /// Forward one client datagram (SOCKS UDP header included) to whichever
    /// outbound its destination routes to.
    ///
    /// Every per-datagram failure drops just that datagram: one unroutable
    /// destination must not tear down the flows multiplexed beside it.
    async fn forward_client(&mut self, datagram: &[u8]) {
        let (frag, target, payload) = match socks5::parse_udp_request(datagram) {
            Ok(parsed) => parsed,
            Err(error) => {
                tracing::debug!(%error, "socks5 inbound: malformed udp datagram dropped");
                self.drop_datagram(None, datagram.len());
                return;
            }
        };
        if frag != 0 {
            tracing::trace!(frag, "socks5 inbound: dropping fragmented datagram");
            self.drop_datagram(None, datagram.len());
            return;
        }

        // Route this datagram's destination. The sniffer needs the WHOLE
        // payload: a QUIC Initial is padded to ≥1200 bytes and the QUIC arm
        // rejects a truncated packet, so a prefix could never decrypt one.
        // The copy is skipped entirely when no rule sniffs; when it is made,
        // the downstream consumer shares it (refcount) instead of copying a
        // second time for its own ownership.
        let owned_payload = self
            .config
            .engine
            .needs_sniff()
            .then(|| bytes::Bytes::copy_from_slice(payload));
        let mut meta = ConnMeta {
            target: target_to_net(&target),
            network: NetworkMask::UDP,
            inbound_tag: Some(self.config.inbound_tag.clone()),
            source: self.source,
            source_resolved_ips: Vec::new(),
            payload_prefix: owned_payload.clone(),
            sniffed: None,
            sni_host: None,
            resolved_host_ips: Vec::new(),
        };
        let requested = host_key(&target.host);
        let cache_key = (CompactString::new(&requested), target.port);
        let decision = match self.route_cache.get(&cache_key) {
            Some((decision, at)) if at.elapsed() < UDP_ROUTE_TTL => decision.clone(),
            _ => {
                let decision = decide_async(&self.config.engine, &mut meta).await;
                if self.route_cache.len() >= UDP_ROUTE_CACHE_MAX {
                    self.route_cache.clear();
                }
                self.route_cache
                    .insert(cache_key, (decision.clone(), Instant::now()));
                decision
            }
        };
        let (tag, override_addr) = match decision {
            Decision::Route { tag, override_addr } => (tag, override_addr),
            Decision::Reject { .. } => {
                tracing::debug!("socks5 inbound: udp datagram rejected");
                self.drop_datagram(Some(&requested), payload.len());
                return;
            }
            Decision::HijackDns => {
                if !self.hijack_warned {
                    self.hijack_warned = true;
                    tracing::warn!(
                        "socks5 inbound: udp HijackDns decision drops datagram \
                         (no built-in DNS interceptor)"
                    );
                }
                self.drop_datagram(Some(&requested), payload.len());
                return;
            }
        };

        // Clone the config handle so the outbound lookup does not borrow
        // `self` across the `&mut self` forwarding calls — no per-datagram
        // clone of the proxy config.
        let config = Arc::clone(&self.config);
        let Some(outbound) = config.outbounds.iter().find(|o| o.tag.as_str() == &*tag) else {
            tracing::debug!(%tag, "socks5 inbound: udp decision named an unknown outbound");
            self.drop_datagram(Some(&requested), payload.len());
            return;
        };
        let dest = override_addr.map(|a| net_to_target(&a)).unwrap_or(target);
        let host = host_key(&dest.host);
        // The association's activity row names its first forwarded
        // destination; later ones are the Sniffer's per-host rows.
        self.open_row(&dest);

        match &outbound.kind {
            OutboundKind::Block => self.drop_datagram(Some(&host), payload.len()),
            OutboundKind::Direct => {
                self.note_conn(&host, &outbound.tag);
                self.forward_direct(dest, payload, owned_payload.as_ref(), &host)
                    .await;
            }
            OutboundKind::Proxy(proxy) => {
                self.note_conn(&host, &outbound.tag);
                self.forward_proxy(&tag, proxy, dest, payload, owned_payload.as_ref(), &host);
            }
        }
    }

    /// Send a datagram straight to its destination.
    ///
    /// An IP destination is sent inline. A domain destination is resolved in a
    /// spawned task — a cache miss costs a full DNS lookup, which must not
    /// stall the other flows on this association — and that task receives BOTH
    /// family sockets, so an `AAAA`-only name is reachable (guessing the
    /// family before the lookup would drop every v6 answer).
    async fn forward_direct(
        &mut self,
        dest: TargetAddr,
        payload: &[u8],
        owned_payload: Option<&bytes::Bytes>,
        host: &str,
    ) {
        self.ensure_direct_sockets().await;
        match dest.host {
            Host::Ip(ip) => {
                let addr = SocketAddr::new(ip, dest.port);
                let Some(socket) = self.socket_for(addr) else {
                    tracing::debug!(%addr, "socks5 inbound: no upstream socket for family");
                    self.drop_datagram(Some(host), payload.len());
                    return;
                };
                match socket.send_to(payload, addr).await {
                    Ok(_) => self.sent(host, payload.len()),
                    Err(error) => {
                        tracing::debug!(%error, %addr, "socks5 inbound: direct udp send dropped");
                        self.drop_datagram(Some(host), payload.len());
                    }
                }
            }
            Host::Domain(domain) => {
                // Cache hit: send inline. Spawning first (as this used to)
                // meant a task and a payload copy for EVERY domain datagram,
                // including the ones whose address was already known.
                if let Some(addr) = cached_domain(&self.dns_cache, &domain, dest.port) {
                    let Some(socket) = self.socket_for(addr) else {
                        tracing::debug!(%addr, "socks5 inbound: no upstream socket for family");
                        // Drop the unusable family from the cache, or every
                        // datagram for this host fails on it for the whole TTL.
                        invalidate_addr(&self.dns_cache, &domain, dest.port, addr);
                        self.drop_datagram(Some(host), payload.len());
                        return;
                    };
                    match socket.send_to(payload, addr).await {
                        Ok(_) => self.sent(host, payload.len()),
                        Err(error) => {
                            tracing::debug!(
                                %error,
                                %addr,
                                "socks5 inbound: direct udp send dropped"
                            );
                            invalidate_addr(&self.dns_cache, &domain, dest.port, addr);
                            self.drop_datagram(Some(host), payload.len());
                        }
                    }
                    return;
                }
                // Miss: a full DNS lookup must not stall the other flows on
                // this association, so it runs in a task that receives BOTH
                // family sockets (guessing the family before the lookup would
                // drop every `AAAA`-only answer).
                let cache = Arc::clone(&self.dns_cache);
                let payload = owned_payload.map_or_else(
                    || bytes::Bytes::copy_from_slice(payload),
                    bytes::Bytes::clone,
                );
                let len = payload.len();
                let port = dest.port;
                let v4 = self.out_v4.clone();
                let v6 = self.out_v6.clone();
                let trace = self.config.trace.clone();
                let row = self.row_bytes();
                let host = CompactString::new(host);
                tokio::spawn(async move {
                    let Some(addr) = resolve_domain(&cache, &domain, port).await else {
                        tracing::debug!(%domain, "socks5 inbound: direct udp dest unresolvable");
                        if let Some(trace) = &trace {
                            trace
                                .telemetry
                                .udp_dropped(Some(&host), u64::try_from(len).unwrap_or(u64::MAX));
                        }
                        return;
                    };
                    let socket = if addr.is_ipv4() { v4 } else { v6 };
                    let Some(socket) = socket else {
                        tracing::debug!(%addr, "socks5 inbound: no upstream socket for family");
                        invalidate_addr(&cache, &domain, port, addr);
                        if let Some(trace) = &trace {
                            trace
                                .telemetry
                                .udp_dropped(Some(&host), u64::try_from(len).unwrap_or(u64::MAX));
                        }
                        return;
                    };
                    match socket.send_to(&payload, addr).await {
                        Ok(_) => {
                            if let Some(row) = &row {
                                row.sent(len);
                            }
                            if let Some(trace) = &trace {
                                trace
                                    .telemetry
                                    .udp_sent(&host, u64::try_from(len).unwrap_or(u64::MAX));
                            }
                        }
                        Err(error) => {
                            tracing::debug!(
                                %error,
                                %addr,
                                "socks5 inbound: direct udp send dropped"
                            );
                            if let Some(trace) = &trace {
                                trace.telemetry.udp_dropped(
                                    Some(&host),
                                    u64::try_from(len).unwrap_or(u64::MAX),
                                );
                            }
                        }
                    }
                });
            }
        }
    }

    /// Account one datagram accepted onto the wire.
    fn sent(&self, host: &str, bytes: usize) {
        if let Some(row) = &self.row {
            row.bytes.sent(bytes);
        }
        if let Some(trace) = &self.config.trace {
            trace
                .telemetry
                .udp_sent(host, u64::try_from(bytes).unwrap_or(u64::MAX));
        }
    }

    /// Bind the upstream sockets for BOTH families, on the first direct
    /// datagram (a proxy-only association binds neither).
    ///
    /// A family whose bind fails stays `None`, which drops that family's
    /// datagrams but never the association — a host with IPv6 disabled cannot
    /// bind `[::]:0`. That failure is REMEMBERED for [`RETRY_BACKOFF`]:
    /// retrying per datagram would cost a doomed syscall and a persisted
    /// debug event on every packet an IPv4-only host sends.
    async fn ensure_direct_sockets(&mut self) {
        if self.out_v4.is_some() && self.out_v6.is_some() {
            return;
        }
        if self.bind_retry_at.is_some_and(|at| Instant::now() < at) {
            return;
        }
        let mut failed = false;
        for (slot, bind) in [
            (&mut self.out_v4, "0.0.0.0:0"),
            (&mut self.out_v6, "[::]:0"),
        ] {
            if slot.is_some() {
                continue;
            }
            match UdpSocket::bind(bind).await {
                Ok(socket) => *slot = Some(Arc::new(socket)),
                Err(error) => {
                    failed = true;
                    tracing::debug!(%error, bind, "socks5 inbound: upstream udp bind failed");
                }
            }
        }
        // The receive buffers follow their sockets: an association that never
        // forwards a datagram allocates none of them.
        if self.out_v4.is_some() && self.out4_buf.is_empty() {
            self.out4_buf.resize(64 * 1024, 0);
        }
        if self.out_v6.is_some() && self.out6_buf.is_empty() {
            self.out6_buf.resize(64 * 1024, 0);
        }
        // A transient failure (fd pressure) still recovers on the next
        // datagram after the backoff; a permanent one costs one attempt per
        // second, not one per packet.
        self.bind_retry_at = failed.then(|| Instant::now() + RETRY_BACKOFF);
    }

    /// The upstream socket matching `addr`'s family.
    fn socket_for(&self, addr: SocketAddr) -> Option<Arc<UdpSocket>> {
        if addr.is_ipv4() {
            self.out_v4.clone()
        } else {
            self.out_v6.clone()
        }
    }

    /// Queue a datagram for the proxy leg, opening the leg on first use.
    ///
    /// The destination stays a [`TargetAddr`]: resolution happens inside the
    /// leg, so a cache miss cannot stall the relay loop (and thus control-EOF
    /// detection). The tunnel keeps the ORIGINAL target, so a domain stays a
    /// domain and the proxy resolves it.
    fn forward_proxy(
        &mut self,
        tag: &str,
        proxy: &ProxyOutbound,
        dest: TargetAddr,
        payload: &[u8],
        owned_payload: Option<&bytes::Bytes>,
        host: &str,
    ) {
        if let Some(leg) = &self.proxy
            && leg.tag != tag
        {
            tracing::debug!(
                %tag,
                leg = %leg.tag,
                "socks5 inbound: one udp association carries one proxy tunnel; dropping"
            );
            self.drop_datagram(Some(host), payload.len());
            return;
        }
        if self.proxy.is_none() {
            if self.proxy_retry_at.is_some_and(|at| Instant::now() < at) {
                self.drop_datagram(Some(host), payload.len());
                return;
            }
            let Some(source) = self.source else {
                self.drop_datagram(Some(host), payload.len());
                return;
            };
            let (queue, rx) = mpsc::channel(PROXY_QUEUE_DEPTH);
            let queued_bytes = Arc::new(AtomicUsize::new(0));
            let task = AbortOnDrop(tokio::spawn(run_proxy_leg(
                proxy.clone(),
                dest.clone(),
                Arc::clone(&self.client_udp),
                source,
                Arc::clone(&self.dns_cache),
                Arc::clone(&queued_bytes),
                self.config.trace.clone(),
                self.row_bytes(),
                Arc::clone(&self.config.mux_pool),
                self.config.mux_policy.clone(),
                rx,
            )));
            self.proxy = Some(ProxyLeg {
                tag: tag.to_owned(),
                queue,
                queued_bytes,
                _task: task,
            });
        }
        let leg = self.proxy.as_ref().expect("leg set above");
        // Byte gate ahead of the slot gate: 256 slots of 64 KiB datagrams
        // could pin 16 MB behind a slow tunnel. Over the cap the datagram is
        // dropped (same drop-newest policy as the `Full` arm — tokio mpsc
        // cannot drop-oldest).
        let len = payload.len();
        if leg.queued_bytes.load(std::sync::atomic::Ordering::Relaxed) + len > PROXY_QUEUE_BYTES {
            tracing::debug!("socks5 inbound: proxy udp byte cap reached; dropping datagram");
            self.drop_datagram(Some(host), len);
            return;
        }
        leg.queued_bytes
            .fetch_add(len, std::sync::atomic::Ordering::Relaxed);
        let datagram = ProxyDatagram {
            dest,
            payload: owned_payload.map_or_else(
                || bytes::Bytes::copy_from_slice(payload),
                bytes::Bytes::clone,
            ),
        };
        match leg.queue.try_send(datagram) {
            // `up` counts a datagram accepted into the leg, matching spec §6.
            // A later carrier refusal is also counted as dropped, so a lost
            // datagram can appear in both slices — the drop slice is a failure
            // signal, not a conservation equation.
            Ok(()) => self.sent(host, len),
            Err(mpsc::error::TrySendError::Full(dropped)) => {
                leg.queued_bytes
                    .fetch_sub(dropped.payload.len(), std::sync::atomic::Ordering::Relaxed);
                tracing::debug!("socks5 inbound: proxy udp queue full; dropping datagram");
                self.drop_datagram(Some(host), len);
            }
            Err(mpsc::error::TrySendError::Closed(dropped)) => {
                leg.queued_bytes
                    .fetch_sub(dropped.payload.len(), std::sync::atomic::Ordering::Relaxed);
                tracing::debug!("socks5 inbound: proxy udp queue full; dropping datagram");
                self.drop_datagram(Some(host), len);
                // The leg ended (tunnel open failed, or the tunnel closed).
                // Clear it so a later datagram re-opens, bounded by the
                // backoff — a transient proxy failure must not blackhole the
                // rest of the association.
                tracing::debug!("socks5 inbound: proxy udp leg closed; will re-open");
                self.proxy = None;
                self.proxy_retry_at = Some(Instant::now() + RETRY_BACKOFF);
            }
        }
    }
}

/// Run one association's proxy leg: open the datagram tunnel, split it, read
/// replies in a dedicated task, and write queued datagrams.
///
/// Returning drops the queue receiver, which is how the relay learns the leg
/// is gone and that the next datagram may re-open it.
async fn run_proxy_leg(
    proxy: ProxyOutbound,
    session_target: TargetAddr,
    client_udp: Arc<UdpSocket>,
    source: SocketAddr,
    dns_cache: Arc<DnsCache>,
    queued_bytes: Arc<AtomicUsize>,
    trace: Option<TraceCtx>,
    row: Option<UdpBytes>,
    mux_pool: Arc<crate::mux_pool::MuxPool>,
    mux_policy: crate::mux_pool::MuxPolicy,
    mut queue: mpsc::Receiver<ProxyDatagram>,
) {
    let mut params = outbound::proxy_udp_params(&proxy, &session_target);
    // A VLESS row with effective mux rides a pooled carrier (A12): XUDP on the
    // mux.cool wire, a UDP stream on an sbox wire. The lease holds the carrier
    // for this association's lifetime. A plugin row's mux is TCP-only.
    let pooled = crate::mux_pool::effective_udp_mux(&params, &mux_policy);
    // Only the pooled carrier needs the target's address before its tunnel
    // exists (it names the destination on the wire). Every other carrier is
    // resolved after the tunnel opens, through its own resolver when it has
    // one — a `WireGuard` association must never ask the host for the name.
    let session_addr = if pooled {
        resolve_cached(&dns_cache, &session_target).await
    } else {
        None
    };
    // The mux tunnel only carries XUDP; the raw tunnel only Raw. One mode,
    // chosen by the same predicate that chose the carrier (`connect_mux`
    // refuses a mismatched mode rather than silently dropping it).
    if pooled {
        params.udp = Some(crate::protocol::vless::PacketMode::XUdp);
    }
    let (tunnel, _lease) = if pooled {
        match mux_pool
            .open_udp(&params, &session_target, session_addr, &mux_policy)
            .await
        {
            Ok((tunnel, lease)) => (tunnel, Some(lease)),
            Err(error) => {
                tracing::debug!(%error, "socks5 inbound: pooled udp tunnel open failed");
                return;
            }
        }
    } else {
        match crate::connect_udp(&params).await {
            Ok(tunnel) => (tunnel, None),
            Err(error) => {
                tracing::debug!(%error, "socks5 inbound: proxy udp tunnel open failed");
                return;
            }
        }
    };
    let (mut reader, mut writer) = match tunnel.split() {
        Ok(halves) => halves,
        Err(error) => {
            tracing::debug!(%error, "socks5 inbound: proxy udp tunnel cannot be split");
            return;
        }
    };
    // Resolved once, for reply headers from a carrier that reports no
    // per-packet address (and for the sbox UDP destination check). The
    // carrier's own resolver wins: a WireGuard association resolves through
    // the tunnel, never through the host.
    let carrier_resolver = writer.resolver();
    let session_addr = if carrier_resolver.is_some() {
        // Tunnel-only: an unresolvable target drops the association rather
        // than leaking the name to the host resolver.
        resolve_via_resolver(carrier_resolver, &dns_cache, &session_target).await
    } else {
        match session_addr {
            Some(addr) => Some(addr),
            None => resolve_cached(&dns_cache, &session_target).await,
        }
    };

    // The reader owns its half, so its multi-await frame read is never
    // cancelled — the desync this split exists to prevent. The handle rides an
    // `AbortOnDrop`: the reader parks in `recv()` and would NOT wake when the
    // relay drops the queue, so a detached handle leaks a task plus a tunnel
    // per proxy association — including when THIS task is itself aborted.
    let reply_trace = trace.clone();
    let reply_row = row.clone();
    let _replies = AbortOnDrop(tokio::spawn(async move {
        // One framing buffer for the leg, like the direct path's.
        let mut packet = Vec::new();
        loop {
            match reader.recv().await {
                Ok(Some((dest, payload))) => {
                    // A carrier without per-packet addresses reports `None`:
                    // the datagram came from the session destination.
                    let Some(src) = dest.or(session_addr) else {
                        tracing::debug!(
                            "socks5 inbound: proxy reply has no address and the session \
                             destination did not resolve; dropping"
                        );
                        if let Some(trace) = &reply_trace {
                            trace.telemetry.udp_dropped(
                                None,
                                u64::try_from(payload.len()).unwrap_or(u64::MAX),
                            );
                        }
                        continue;
                    };
                    write_reply(&mut packet, src, &payload);
                    if let Err(error) = client_udp.send_to(&packet, source).await {
                        tracing::debug!(%error, "socks5 inbound: proxy reply to client failed");
                        return;
                    }
                    if let Some(trace) = &reply_trace {
                        trace.telemetry.udp_received(
                            &ip_key(src.ip()),
                            u64::try_from(payload.len()).unwrap_or(u64::MAX),
                        );
                    }
                    if let Some(row) = &reply_row {
                        row.received(payload.len());
                    }
                }
                Ok(None) => {
                    tracing::debug!("socks5 inbound: proxy udp tunnel closed");
                    return;
                }
                Err(error) => {
                    tracing::debug!(%error, "socks5 inbound: proxy udp tunnel read failed");
                    return;
                }
            }
        }
    }));

    while let Some(datagram) = queue.recv().await {
        // Release this datagram's budget first: the bytes are now owned by
        // this task, not the queue.
        queued_bytes.fetch_sub(datagram.payload.len(), std::sync::atomic::Ordering::Relaxed);
        let len = u64::try_from(datagram.payload.len()).unwrap_or(u64::MAX);
        let host = host_key(&datagram.dest.host);
        // The session destination needs no address on the wire — and no DNS:
        // comparing targets short-circuits the common single-destination case.
        // Every carrier accepts `None`; only a DIFFERENT destination needs an
        // explicit address, and the carriers without per-packet addresses
        // refuse those rather than mis-route them.
        let per_packet = if datagram.dest == session_target {
            None
        } else {
            let Some(addr) =
                resolve_via_resolver(writer.resolver(), &dns_cache, &datagram.dest).await
            else {
                tracing::debug!(?datagram.dest, "socks5 inbound: proxy udp dest unresolvable");
                if let Some(trace) = &trace {
                    trace.telemetry.udp_dropped(Some(&host), len);
                }
                continue;
            };
            Some(addr)
        };
        // XUDP names its destination on the first frame; the relay's `None`
        // shortcut (same destination as the session) is not accepted there.
        let per_packet = per_packet.or_else(|| {
            writer
                .requires_destination()
                .then_some(session_addr)
                .flatten()
        });
        match writer.send(per_packet, &datagram.payload).await {
            Ok(()) => {
                // The association row's uplink plus the Sniffer's per-host
                // `up`: this leg used to account replies and drops only.
                if let Some(row) = &row {
                    row.sent(datagram.payload.len());
                }
                if let Some(trace) = &trace {
                    trace.telemetry.udp_sent(&host, len);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {
                tracing::debug!(
                    %error,
                    "socks5 inbound: proxy carrier refuses this per-packet destination; dropping"
                );
                if let Some(trace) = &trace {
                    trace.telemetry.udp_dropped(Some(&host), len);
                }
            }
            Err(error) => {
                tracing::debug!(%error, "socks5 inbound: proxy udp send failed");
                if let Some(trace) = &trace {
                    trace.telemetry.udp_dropped(Some(&host), len);
                }
                break;
            }
        }
    }
}

/// The association's domain → address cache.
///
/// A short `Vec` rather than a `HashMap`: a probe borrows the domain instead
/// of allocating a `String` key for every datagram, and the cap bounds an
/// association that keeps naming new hosts (the map grew without limit).
/// How long one association trusts a cached answer: the same 300 s the
/// engine's `ResolvedCache` uses. The association used to pin its FIRST
/// answer for its whole life, so a rotated record was never picked up
/// (issue 028).
const DNS_CACHE_TTL: Duration = Duration::from_secs(300);

/// `(domain, port, answers, stored_at)`; the answers keep the resolver's
/// order, so a family the host cannot reach costs one send before the next.
type DnsCache = parking_lot::Mutex<Vec<(Box<str>, u16, Vec<SocketAddr>, Instant)>>;

/// Cache entries kept per association; the oldest is dropped when full.
const DNS_CACHE_MAX: usize = 64;

/// Resolve a destination, preferring the carrier's own resolver.
///
/// A `WireGuard` association answers through its tunnel resolver; every other
/// carrier sends the name to the proxy, so this falls back to the association
/// cache exactly as before.
async fn resolve_via_resolver(
    resolver: Option<std::sync::Arc<leas_dns::DnsResolver>>,
    cache: &DnsCache,
    target: &TargetAddr,
) -> Option<SocketAddr> {
    if let Host::Domain(domain) = &target.host
        && let Some(dns) = resolver
    {
        // A SOCKS5 UDP client may name a destination on every datagram: cache
        // the tunnel answer like a local one, or each datagram costs a full
        // resolution through the tunnel.
        if let Some(cached) = cached_domain(cache, domain, target.port) {
            return Some(cached);
        }
        // The carrier has its own resolver: take its answer, never a host
        // lookup. `leas-dns` returns the tunnel's error while it is alive and
        // applies the permitted local fallback only when it is not.
        let addrs: Vec<SocketAddr> = dns
            .lookup_ip_scoped(domain, true)
            .await
            .ok()?
            .0
            .iter()
            .map(|ip| SocketAddr::new(*ip, target.port))
            .collect();
        let first = *addrs.first()?;
        {
            let mut entries = cache.lock();
            if entries.len() >= DNS_CACHE_MAX {
                entries.remove(0);
            }
            entries.push((
                Box::from(domain.as_str()),
                target.port,
                addrs,
                Instant::now(),
            ));
        }
        return Some(first);
    }
    resolve_cached(cache, target).await
}

/// Resolve a datagram destination. `None` = unresolvable.
async fn resolve_cached(cache: &DnsCache, target: &TargetAddr) -> Option<SocketAddr> {
    match &target.host {
        Host::Ip(ip) => Some(SocketAddr::new(*ip, target.port)),
        Host::Domain(domain) => resolve_domain(cache, domain, target.port).await,
    }
}

/// Look up `domain` in the association cache without allocating. An entry
/// past [`DNS_CACHE_TTL`] is dropped, not returned.
fn cached_domain(cache: &DnsCache, domain: &str, port: u16) -> Option<SocketAddr> {
    let mut entries = cache.lock();
    let idx = entries
        .iter()
        .position(|(d, p, _, _)| *p == port && &**d == domain)?;
    if entries[idx].3.elapsed() >= DNS_CACHE_TTL {
        entries.remove(idx);
        return None;
    }
    entries[idx].2.first().copied()
}

/// Drop `addr` from a cached answer after a send failed on it; an entry with
/// no answers left disappears, so the next datagram re-resolves.
fn invalidate_addr(cache: &DnsCache, domain: &str, port: u16, addr: SocketAddr) {
    let mut entries = cache.lock();
    let Some(idx) = entries
        .iter()
        .position(|(d, p, _, _)| *p == port && &**d == domain)
    else {
        return;
    };
    entries[idx].2.retain(|a| *a != addr);
    if entries[idx].2.is_empty() {
        entries.remove(idx);
    }
}

/// Resolve a domain, caching every answer with a TTL (issue 028).
async fn resolve_domain(cache: &DnsCache, domain: &str, port: u16) -> Option<SocketAddr> {
    if let Some(cached) = cached_domain(cache, domain, port) {
        return Some(cached);
    }
    let addrs: Vec<SocketAddr> =
        tokio::time::timeout(timeouts::DIAL, tokio::net::lookup_host((domain, port)))
            .await
            .ok()?
            .ok()?
            .collect();
    let first = *addrs.first()?;
    {
        let mut entries = cache.lock();
        if entries.len() >= DNS_CACHE_MAX {
            entries.remove(0);
        }
        entries.push((Box::from(domain), port, addrs, Instant::now()));
    }
    Some(first)
}

/// Reverse an IPv4-mapped IPv6 address to plain IPv4 (clients do not expect
/// v6-mapped addresses when they reach v4 peers).
#[must_use]
const fn unmap_v6(src: SocketAddr) -> SocketAddr {
    match src {
        SocketAddr::V6(v6) => match v6.ip().to_ipv4_mapped() {
            Some(v4) => SocketAddr::new(IpAddr::V4(v4), src.port()),
            None => src,
        },
        SocketAddr::V4(_) => src,
    }
}

/// Frame one reply datagram into `out`: a SOCKS UDP header naming `src`, then
/// `payload`. The buffer is cleared first, so callers may reuse it.
fn write_reply(out: &mut Vec<u8>, src: SocketAddr, payload: &[u8]) {
    let src = unmap_v6(src);
    let addr = TargetAddr::new(Host::Ip(src.ip()), src.port());
    out.clear();
    socks5::write_udp_header(out, &addr);
    out.extend_from_slice(payload);
}

/// Map an outbound dial error to a SOCKS5 reply code (RFC 1928 §6).
///
/// Only causes the client can act on are reported as such: `0x02` means "not
/// allowed by ruleset", so a local policy refusal maps there while a network
/// fault does not.
#[must_use]
fn reply_for(error: &NativeError) -> socks5::ReplyCode {
    match error {
        NativeError::Dial(_) | NativeError::Timeout { .. } => socks5::ReplyCode::HostUnreachable,
        NativeError::NotImplemented { .. } => socks5::ReplyCode::CommandNotSupported,
        NativeError::Io(e) => match e.kind() {
            std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::ConnectionReset => {
                socks5::ReplyCode::ConnectionRefused
            }
            // EACCES/EPERM from a local firewall IS a policy refusal.
            std::io::ErrorKind::PermissionDenied => socks5::ReplyCode::ConnectionNotAllowed,
            std::io::ErrorKind::NetworkUnreachable => socks5::ReplyCode::NetworkUnreachable,
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::HostUnreachable => {
                socks5::ReplyCode::HostUnreachable
            }
            // `AddrNotAvailable`/`NotConnected` are local socket problems, not
            // routing verdicts: neither 0x02 nor 0x03 would be truthful.
            _ => socks5::ReplyCode::GeneralFailure,
        },
        NativeError::Config(_)
        | NativeError::Tls(_)
        | NativeError::CertNotValidForName(_)
        | NativeError::CertPinMismatch(_)
        | NativeError::CertExpired(_)
        | NativeError::CleartextPeer(_)
        | NativeError::Reality(_)
        | NativeError::Transport(_)
        | NativeError::TransportRejected { .. }
        | NativeError::Protocol { .. }
        | NativeError::TunnelClosed { .. }
        | NativeError::AuthRejected { .. } => socks5::ReplyCode::GeneralFailure,
    }
}

/// Convert a native wire target into the router's [`NetAddr`].
#[must_use]
pub(crate) fn target_to_net(target: &TargetAddr) -> NetAddr {
    NetAddr {
        host: match &target.host {
            Host::Ip(ip) => NetHost::Ip(*ip),
            Host::Domain(domain) => NetHost::Domain(domain.clone()),
        },
        port: target.port,
    }
}

/// Convert a router rewrite ([`NetAddr`]) back into a native wire target.
///
/// Borrows the (possibly `Arc`-shared) decision address; the single
/// `Domain` copy here is per-connection dial setup, never the hot path.
#[must_use]
pub(crate) fn net_to_target(addr: &NetAddr) -> TargetAddr {
    TargetAddr {
        host: match &addr.host {
            NetHost::Ip(ip) => Host::Ip(*ip),
            NetHost::Domain(domain) => Host::Domain(domain.clone()),
        },
        port: addr.port,
    }
}

impl From<socks5::Socks5Error> for NativeError {
    fn from(error: socks5::Socks5Error) -> Self {
        match error {
            socks5::Socks5Error::Io(io) => Self::Io(io),
            other => Self::Config(format!("socks5: {other}")),
        }
    }
}

#[cfg(test)]
mod tests;
