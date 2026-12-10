pub mod h1_raw;
pub mod h2;
pub mod h3;

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::time::Duration;

use bytes::Bytes;
use rustls::ClientConnection;
use tokio::net::TcpStream;

use crate::bad::{BadAction, BadKind, BadOutcome, DropMode, DropPoint};
use crate::metrics::ErrorClass;
use tokio::io::AsyncWriteExt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpVersion {
    V4,
    V6,
}

/// Result of a single HTTP request.
#[derive(Debug)]
pub struct RequestResult {
    /// HTTP status code (0 if connection/TLS error).
    pub status: u16,
    /// End-to-end latency in microseconds.
    pub latency_us: u64,
    /// Time to first byte in microseconds.
    pub ttfb_us: u64,
    /// Response body bytes received.
    pub bytes_in: u64,
    /// Request bytes sent (approx).
    pub bytes_out: u64,
}

/// What a request gave: a response, or (with a fault) how the fault ended.
#[derive(Debug)]
pub enum Exchange {
    Response(RequestResult),
    Fault(BadOutcome),
}

/// A fault the driver has no hook for; such options fail at start, so this
/// is a guard only.
pub fn fault_not_built(kind: BadKind) -> RequestError {
    RequestError::http(format!("fault {kind:?} is not built for this protocol"))
}

/// Error from a benchmark request with classification.
#[derive(Debug)]
pub struct RequestError {
    pub class: ErrorClass,
    pub message: String,
    /// Whether the request may be sent again (RFC 9113 8.7).
    pub retry: Retry,
}

/// Whether a failed request was never processed by the server, so that it
/// may be sent again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Retry {
    /// The request may have been processed: it is not sent again.
    #[default]
    No,
    /// Not processed: again on a new connection. HTTP/2: the stream could
    /// not be opened, the server refused it (`REFUSED_STREAM`), or it was
    /// above the last one a graceful `GOAWAY` names. HTTP/1.1: an idempotent
    /// request on a connection that waited idle (kept alive, or made ahead)
    /// and failed before any byte of the response.
    NewConnection,
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.class, self.message)
    }
}

impl std::error::Error for RequestError {}

impl RequestError {
    pub fn connect(msg: impl Into<String>) -> Self {
        Self {
            class: ErrorClass::Connect,
            message: msg.into(),
            retry: Retry::No,
        }
    }

    pub fn tls(msg: impl Into<String>) -> Self {
        Self {
            class: ErrorClass::Tls,
            message: msg.into(),
            retry: Retry::No,
        }
    }

    pub fn timeout(msg: impl Into<String>) -> Self {
        Self {
            class: ErrorClass::Timeout,
            message: msg.into(),
            retry: Retry::No,
        }
    }

    pub fn http(msg: impl Into<String>) -> Self {
        Self {
            class: ErrorClass::Http,
            message: msg.into(),
            retry: Retry::No,
        }
    }

    /// A request the server did not process, which may be sent again as
    /// `retry` says; counted as an HTTP error if it is not.
    pub fn unprocessed(msg: impl Into<String>, retry: Retry) -> Self {
        Self {
            class: ErrorClass::Http,
            message: msg.into(),
            retry,
        }
    }
}

/// Options of one connection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ConnectOptions {
    /// Small receive buffers, for clients of `--bad-slow-read`, so that the
    /// server notices when they stop reading: HTTP/1.1 `SO_RCVBUF`
    /// (`SLOW_READ_TCP_RCVBUF`), HTTP/2 and HTTP/3 stream windows
    /// (`SLOW_READ_STREAM_WINDOW`) instead of 1 GiB.
    pub small_receive_buffers: bool,
}

/// `SO_RCVBUF` of an HTTP/1.1 connection with small receive buffers.
pub const SLOW_READ_TCP_RCVBUF: u32 = 4 * 1024;
/// Stream receive window of an HTTP/2 or HTTP/3 connection with small
/// receive buffers.
pub const SLOW_READ_STREAM_WINDOW: u32 = 64 * 1024;

/// `--bad-body-mode long` on HTTP/2 and HTTP/3: bytes sent beyond the
/// announced `content-length`.
pub const BODY_LONG_EXTRA: &[u8] = b"BAD-BODY-EXCESS!";
/// `--bad-body-mode long` on HTTP/1.1, where bytes after the body are the
/// next request: a line a server can only reject (400) or close on.
pub const BODY_LONG_H1_EXCESS: &[u8] = b"BAD-BODY-EXCESS\r\n\r\n";

/// Error class of an I/O error from a TCP connect, a TLS stream or a raw
/// socket read/write (H1 and H2 drivers). TLS errors from tokio-rustls come as
/// `io::Error` of kind `InvalidData`; they are recognised by text.
#[cold]
pub(crate) fn classify_io_error(e: std::io::Error) -> RequestError {
    use std::io::ErrorKind;
    match e.kind() {
        ErrorKind::ConnectionRefused
        | ErrorKind::ConnectionAborted
        | ErrorKind::ConnectionReset
        | ErrorKind::NotConnected
        | ErrorKind::AddrInUse
        | ErrorKind::AddrNotAvailable
        | ErrorKind::HostUnreachable
        | ErrorKind::NetworkUnreachable
        | ErrorKind::NetworkDown => RequestError::connect(e.to_string()),
        ErrorKind::TimedOut | ErrorKind::WouldBlock => RequestError::timeout(e.to_string()),
        // the server closed or broke the stream mid-exchange
        ErrorKind::UnexpectedEof
        | ErrorKind::BrokenPipe
        | ErrorKind::WriteZero
        | ErrorKind::Interrupted => RequestError::http(e.to_string()),
        // tokio-rustls wraps rustls errors (alerts, certificates) as InvalidData
        ErrorKind::InvalidData | ErrorKind::InvalidInput | ErrorKind::Other => {
            tls_or_http_by_text(e)
        }
        // ErrorKind is #[non_exhaustive]: the compiler demands an arm for
        // kinds not listed above (file system, memory, future kinds). None of
        // them comes from a socket in practice; same text check as above.
        unlisted => {
            tracing::debug!("I/O error of unlisted kind {unlisted:?}: {e}");
            tls_or_http_by_text(e)
        }
    }
}

#[cold]
fn tls_or_http_by_text(e: std::io::Error) -> RequestError {
    let msg = e.to_string().to_lowercase();
    if msg.contains("tls") || msg.contains("certificate") || msg.contains("ssl") {
        RequestError::tls(e.to_string())
    } else {
        RequestError::http(e.to_string())
    }
}

/// `--bad-drop-mode reset`: closing the socket then sends RST, not FIN.
pub fn set_linger_zero(tcp: &TcpStream) {
    linger_zero(socket2::SockRef::from(tcp));
}

/// A socket as a plain number (fd on Unix, SOCKET on Windows), kept by
/// the HTTP/2 drop handle, whose connection task owns the stream.
#[cfg(unix)]
pub type RawSocket = std::os::fd::RawFd;
#[cfg(windows)]
pub type RawSocket = std::os::windows::io::RawSocket;

pub fn raw_socket(tcp: &TcpStream) -> RawSocket {
    #[cfg(unix)]
    {
        std::os::fd::AsRawFd::as_raw_fd(tcp)
    }
    #[cfg(windows)]
    {
        std::os::windows::io::AsRawSocket::as_raw_socket(tcp)
    }
}

/// `set_linger_zero` for a socket known by its number.
///
/// # Safety
/// `raw` must be an open socket for the duration of the call.
pub unsafe fn set_linger_zero_raw(raw: RawSocket) {
    #[cfg(unix)]
    let socket = unsafe { std::os::fd::BorrowedFd::borrow_raw(raw) };
    #[cfg(windows)]
    let socket = unsafe { std::os::windows::io::BorrowedSocket::borrow_raw(raw) };
    linger_zero(socket2::SockRef::from(&socket));
}

fn linger_zero(socket: socket2::SockRef<'_>) {
    if let Err(e) = socket.set_linger(Some(Duration::ZERO)) {
        tracing::debug!("Failed to set SO_LINGER 0: {e}");
    }
}

/// Configuration passed to each driver/connection.
#[derive(Debug, Clone)]
pub struct RequestConfig {
    pub url: http::Uri,
    pub method: http::Method,
    pub headers: Vec<(http::HeaderName, http::HeaderValue)>,
    pub body: Option<Bytes>,
    pub request_timeout: Duration,
    pub tail_friendly: bool,
    /// How often a request the server did not process is sent again; 0
    /// counts it as failed, as h2load does.
    pub retry_refused: u32,
}

#[derive(Debug, Clone, Default)]
pub struct TlsInfo {
    pub protocol: Option<String>,
    pub cipher: Option<String>,
}

impl TlsInfo {
    pub fn is_empty(&self) -> bool {
        self.protocol.is_none() && self.cipher.is_none()
    }
}

pub fn tls_info_from_rustls_conn(conn: &ClientConnection) -> TlsInfo {
    let protocol = conn.protocol_version().map(format_rustls_protocol);
    let cipher = conn
        .negotiated_cipher_suite()
        .map(|suite| format_rustls_cipher(suite.suite()));
    TlsInfo { protocol, cipher }
}

#[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
pub fn maybe_enable_tcp_quickack(stream: &TcpStream, enabled: bool) {
    if !enabled {
        return;
    }

    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;

        let fd = stream.as_raw_fd();
        let optval: libc::c_int = 1;
        let rc = unsafe {
            libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_QUICKACK,
                (&optval as *const libc::c_int).cast::<libc::c_void>(),
                std::mem::size_of_val(&optval) as libc::socklen_t,
            )
        };
        if rc != 0 {
            tracing::debug!(
                "Failed to set TCP_QUICKACK on socket: {}",
                std::io::Error::last_os_error()
            );
        }
    }
}

fn format_rustls_protocol(version: rustls::ProtocolVersion) -> String {
    match version {
        rustls::ProtocolVersion::TLSv1_3 => "TLSv1.3".to_string(),
        rustls::ProtocolVersion::TLSv1_2 => "TLSv1.2".to_string(),
        _ => format!("{version:?}"),
    }
}

fn format_rustls_cipher(cipher: rustls::CipherSuite) -> String {
    let raw = format!("{cipher:?}");
    if let Some(suffix) = raw.strip_prefix("TLS13_") {
        format!("TLS_{suffix}")
    } else {
        raw
    }
}

/// Enum-based connection dispatch (avoids async dyn trait boxing).
#[derive(Debug)]
pub enum Connection {
    H1Raw(h1_raw::H1RawConnection),
    H2(h2::H2Connection),
    H3(h3::H3Connection),
}

impl Connection {
    pub fn prepare_request_template(&mut self, config: &RequestConfig) {
        match self {
            Connection::H1Raw(c) => c.prepare_request_template(config),
            Connection::H2(c) => c.prepare_request_template(config),
            Connection::H3(c) => c.prepare_request_template(config),
        }
    }

    pub fn clone_stream_handle(&self) -> Option<Self> {
        match self {
            Connection::H2(c) => Some(Connection::H2(c.clone())),
            Connection::H3(c) => c.clone_stream_handle().map(Connection::H3),
            // H1: one request per connection, no streams to share
            Connection::H1Raw(_) => None,
        }
    }

    pub fn tls_info(&self) -> Option<&TlsInfo> {
        let info = match self {
            Connection::H1Raw(c) => c.tls_info(),
            Connection::H2(c) => c.tls_info(),
            Connection::H3(c) => c.tls_info(),
        };
        if info.is_empty() { None } else { Some(info) }
    }

    pub fn remote_addr(&self) -> SocketAddr {
        match self {
            Connection::H1Raw(c) => c.remote_addr(),
            Connection::H2(c) => c.remote_addr(),
            Connection::H3(c) => c.remote_addr(),
        }
    }

    /// The connection was made ahead (before the run starts) and waits idle
    /// for its first request: HTTP/1.1 may then retry a request the server
    /// did not answer, as on a kept-alive connection.
    pub fn mark_idle(&mut self) {
        if let Connection::H1Raw(c) = self {
            c.mark_idle();
        }
    }

    /// Whether the server closed the connection after the last response, so
    /// that the next request needs a new one (HTTP/1.1 `Connection: close`).
    pub fn is_closed(&self) -> bool {
        match self {
            Connection::H1Raw(c) => c.is_closed(),
            Connection::H2(c) => c.dropped_by_fault(),
            Connection::H3(c) => c.dropped_by_fault(),
        }
    }

    /// Whether a fault (`--bad-drop`) dropped this (shared) connection:
    /// the other requests on it fail with it (counted as `collateral`).
    pub fn dropped_by_fault(&self) -> bool {
        match self {
            Connection::H1Raw(_) => false,
            Connection::H2(c) => c.dropped_by_fault(),
            Connection::H3(c) => c.dropped_by_fault(),
        }
    }

    /// Sends a request; with a fault (`--bad-<name>`) as that says. One
    /// path for both, so that each call in it has one call site and stays
    /// inlined (separate fault functions cost 2-4 % rps).
    pub async fn send_request(
        &mut self,
        config: &RequestConfig,
        fault: Option<BadAction>,
    ) -> Result<Exchange, RequestError> {
        // a request sent wrongly (body) or slowly goes its own way (boxed
        // dyn future), so that the normal request futures keep their size
        if let Some(fault) = fault
            && matches!(
                fault.kind,
                BadKind::Body(..) | BadKind::SlowSend | BadKind::Drop(..)
            )
        {
            let send_future: Pin<Box<dyn Future<Output = _> + '_>> = match (self, fault.kind) {
                (Connection::H1Raw(c), BadKind::Body(mode)) => {
                    Box::pin(c.send_body_fault(config, mode))
                }
                (Connection::H1Raw(c), BadKind::Drop(mode)) => {
                    Box::pin(c.send_drop(config, fault.drop_point(), mode))
                }
                (Connection::H1Raw(c), _) => Box::pin(c.send_slow_send(config, fault)),
                (Connection::H2(c), BadKind::Body(mode)) => {
                    Box::pin(c.send_body_fault(config, mode))
                }
                (Connection::H2(c), BadKind::Drop(mode)) => {
                    Box::pin(c.send_drop(config, fault.drop_point(), mode))
                }
                (Connection::H2(c), _) => Box::pin(c.send_slow_send(config, fault)),
                (Connection::H3(c), _) => Box::pin(c.send_fault(config, fault)),
            };
            return send_future.await.map(Exchange::Fault);
        }
        match self {
            Connection::H1Raw(c) => c.send_request(config, fault).await,
            Connection::H2(c) => c.send_request(config, fault).await,
            // HTTP/3: a fault goes its own way (boxed dyn future), so that
            // this future keeps the size of the normal request
            Connection::H3(c) => match fault {
                None => c.send_request(config).await.map(Exchange::Response),
                Some(fault) => {
                    let fault_future: Pin<Box<dyn Future<Output = _> + '_>> =
                        Box::pin(c.send_fault(config, fault));
                    fault_future.await.map(Exchange::Fault)
                }
            },
        }
    }
}

/// Factory that creates connections for a given protocol.
pub enum ConnectionFactory {
    H1Raw(h1_raw::H1RawFactory),
    H2(h2::H2Factory),
    H3(h3::H3Factory),
}

impl ConnectionFactory {
    pub fn supports_multiplexed_lanes(&self) -> bool {
        match self {
            ConnectionFactory::H1Raw(_) => false,
            ConnectionFactory::H2(_) => true,
            ConnectionFactory::H3(f) => f.supports_multiplexed_lanes(),
        }
    }

    /// `--bad-drop`: the points at which a request can drop its
    /// connection. HTTP/2 and HTTP/3 send the head in one frame (no
    /// `in_head`); `in_handshake` only for TLS over TCP (quinn cannot stop
    /// within a QUIC handshake).
    pub fn drop_points(&self) -> &'static [DropPoint] {
        use DropPoint::*;
        match self {
            ConnectionFactory::H1Raw(f) if f.uses_tls() => {
                &[BeforeHead, InHead, AfterHead, InResponse, InHandshake]
            }
            ConnectionFactory::H1Raw(_) => &[BeforeHead, InHead, AfterHead, InResponse],
            ConnectionFactory::H2(f) if f.uses_tls() => {
                &[BeforeHead, AfterHead, InResponse, InHandshake]
            }
            ConnectionFactory::H2(_) | ConnectionFactory::H3(_) => {
                &[BeforeHead, AfterHead, InResponse]
            }
        }
    }

    /// `--bad-drop` at `in_handshake`: a new TCP connection that sends half
    /// a TLS ClientHello, then is closed (FIN) or reset (RST). The lane's
    /// own connection is not touched.
    pub async fn drop_in_handshake(
        &self,
        mode: DropMode,
        options: ConnectOptions,
    ) -> Result<BadOutcome, RequestError> {
        let (tcp, tls_config, server_name) = match self {
            ConnectionFactory::H1Raw(f) => f.connect_tcp_for_drop(options).await?,
            ConnectionFactory::H2(f) => f.connect_tcp_for_drop(options).await?,
            ConnectionFactory::H3(_) => {
                return Err(fault_not_built(BadKind::Drop(mode)));
            }
        };
        let name = rustls::pki_types::ServerName::try_from(server_name)
            .map_err(|e| RequestError::tls(format!("Invalid TLS server name: {e}")))?;
        let mut client = rustls::ClientConnection::new(tls_config, name)
            .map_err(|e| RequestError::tls(format!("TLS client failed: {e}")))?;
        let mut hello = Vec::new();
        while client.wants_write() {
            client
                .write_tls(&mut hello)
                .map_err(|e| RequestError::tls(format!("TLS ClientHello failed: {e}")))?;
        }
        let mut tcp = tcp;
        if let Err(e) = tcp.write_all(&hello[..hello.len() / 2]).await {
            tracing::debug!("drop in handshake ended by the server: {e}");
            return Ok(BadOutcome::EndedByServer);
        }
        if mode == DropMode::Reset {
            set_linger_zero(&tcp);
        }
        drop(tcp);
        Ok(BadOutcome::Dropped(DropPoint::InHandshake))
    }

    pub async fn create_connection(
        &self,
        options: ConnectOptions,
    ) -> Result<Connection, RequestError> {
        match self {
            ConnectionFactory::H1Raw(f) => f.connect(options).await.map(Connection::H1Raw),
            ConnectionFactory::H2(f) => f.connect(options).await.map(Connection::H2),
            ConnectionFactory::H3(f) => f.connect(options).await.map(Connection::H3),
        }
    }
}

#[cfg(test)]
mod classify_tests {
    use super::classify_io_error;
    use crate::metrics::ErrorClass;
    use std::io::{Error, ErrorKind};

    #[test]
    fn io_errors_are_classified() {
        let class = |kind, msg: &str| match classify_io_error(Error::new(kind, msg)).class {
            ErrorClass::Connect => "connect",
            ErrorClass::Tls => "tls",
            ErrorClass::Timeout => "timeout",
            ErrorClass::Http => "http",
        };
        for kind in [
            ErrorKind::ConnectionRefused,
            ErrorKind::ConnectionAborted,
            ErrorKind::ConnectionReset,
            ErrorKind::NotConnected,
            ErrorKind::AddrNotAvailable,
            ErrorKind::HostUnreachable,
            ErrorKind::NetworkUnreachable,
        ] {
            assert_eq!(class(kind, "x"), "connect", "{kind:?}");
        }
        assert_eq!(class(ErrorKind::AddrInUse, "x"), "connect");
        assert_eq!(class(ErrorKind::NetworkDown, "x"), "connect");
        assert_eq!(class(ErrorKind::BrokenPipe, "x"), "http");
        assert_eq!(class(ErrorKind::Other, "tls handshake eof"), "tls");
        assert_eq!(class(ErrorKind::NotFound, "x"), "http");
        assert_eq!(class(ErrorKind::TimedOut, "x"), "timeout");
        assert_eq!(class(ErrorKind::WouldBlock, "x"), "timeout");
        assert_eq!(
            class(
                ErrorKind::InvalidData,
                "received fatal alert: HandshakeFailure (TLS)"
            ),
            "tls"
        );
        assert_eq!(
            class(
                ErrorKind::InvalidData,
                "invalid peer certificate: UnknownIssuer"
            ),
            "tls"
        );
        assert_eq!(class(ErrorKind::UnexpectedEof, "early eof"), "http");
    }
}
