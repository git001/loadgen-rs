use std::future::Future;
use std::net::{SocketAddr, ToSocketAddrs};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use tokio::net::{TcpSocket, TcpStream};
use tokio_rustls::TlsConnector;

use crate::bad::{
    BadAction, BadKind, BadOutcome, BodyMode, DropMode, DropPoint, SlowReadMode, SlowSendMode,
};

use super::{
    BODY_LONG_EXTRA, ConnectOptions, Exchange, IpVersion, RequestConfig, RequestError,
    RequestResult, Retry, SLOW_READ_STREAM_WINDOW, TlsInfo, fault_not_built,
    maybe_enable_tcp_quickack, set_linger_zero, tls_info_from_rustls_conn,
};

trait IoStream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T> IoStream for T where T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
type BoxIo = Box<dyn IoStream>;

/// HTTP/2 connection using direct h2 crate (no hyper).
#[derive(Debug, Clone)]
pub struct H2Connection {
    sender: h2::client::SendRequest<bytes::Bytes>,
    remote_addr: SocketAddr,
    request_template: Option<http::Request<()>>,
    request_body: Option<bytes::Bytes>,
    end_of_stream: bool,
    bytes_out_estimate: Option<u64>,
    tls_info: TlsInfo,
    /// Flow-control capacity released at once: below the stream window,
    /// else a small window (`ConnectOptions`) is never opened again.
    release_batch: usize,
    /// Drops the connection for `--bad-drop` (shared by all its lanes).
    drop_handle: Arc<H2DropHandle>,
}

/// The task that drives an HTTP/2 connection, to drop it (`--bad-drop`).
#[derive(Debug)]
struct H2DropHandle {
    task: tokio::task::AbortHandle,
    /// The socket, for `SO_LINGER` 0 before a reset.
    raw_fd: std::os::fd::RawFd,
    dropped: AtomicBool,
}

impl H2DropHandle {
    /// Drops the connection: the task that owns the socket ends, which
    /// closes it (FIN), or resets it (RST) with `SO_LINGER` 0 set before.
    fn drop_connection(&self, mode: DropMode) {
        if mode == DropMode::Reset && !self.task.is_finished() {
            // the task owns the socket and still runs: the fd is valid
            let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(self.raw_fd) };
            set_linger_zero(&fd);
        }
        self.dropped.store(true, Ordering::Relaxed);
        self.task.abort();
    }
}

const H2_STREAM_WINDOW: u32 = 1 << 30;
const H2_CONN_WINDOW: u32 = 1 << 30;
const H2_MAX_FRAME: u32 = 1_048_576;
const H2_RELEASE_BATCH_BYTES: usize = 512 * 1024;

impl H2Connection {
    pub fn tls_info(&self) -> &TlsInfo {
        &self.tls_info
    }

    pub fn remote_addr(&self) -> SocketAddr {
        self.remote_addr
    }

    pub fn prepare_request_template(&mut self, config: &RequestConfig) {
        if self.request_template.is_none() {
            let mut request = http::Request::new(());
            *request.method_mut() = config.method.clone();
            *request.uri_mut() = config.url.clone();
            *request.version_mut() = http::Version::HTTP_2;
            request.headers_mut().extend(config.headers.iter().cloned());
            self.request_template = Some(request);
        }
        if self.bytes_out_estimate.is_none() {
            self.bytes_out_estimate = Some(estimate_h2_request_size(config));
        }
        if self.request_body.is_none()
            && let Some(body) = &config.body
        {
            self.request_body = Some(body.clone());
        }
        self.end_of_stream = self.request_body.is_none();
    }

    /// Sends a request and reads its response. With a fault
    /// (`--bad-<name>`), its hooks act at fixed points of the same path (so
    /// that each h2 call has one call site and stays inlined): `cancel`
    /// resets the stream with `RST_STREAM(CANCEL)` at the cancel point, the
    /// connection carries on; `slow-read` sends no WINDOW_UPDATE meanwhile
    /// (on a connection with a small stream window, see `ConnectOptions`),
    /// `pause` for a while, `stall` until the server ends the stream.
    pub async fn send_request(
        &mut self,
        config: &RequestConfig,
        fault: Option<BadAction>,
    ) -> Result<Exchange, RequestError> {
        self.prepare_request_template(config);
        let start = Instant::now();
        let bytes_out = self
            .bytes_out_estimate
            .expect("h2 bytes_out estimate should be prepared");
        let request_template = self
            .request_template
            .as_ref()
            .expect("h2 request template should be prepared");
        let request_body = self.request_body.as_ref();
        let end_of_stream = self.end_of_stream;

        let fut = async {
            let request = request_template.clone();

            let (response_fut, mut send_stream) = self
                .sender
                .send_request(request, end_of_stream)
                .map_err(classify_h2_open_error)?;

            if let Some(body) = request_body {
                send_stream
                    .send_data(body.clone(), true)
                    .map_err(classify_h2_stream_error)?;
            }

            let response = response_fut.await.map_err(classify_h2_stream_error)?;
            let ttfb = start.elapsed();
            let status = response.status().as_u16();

            // fault hooks; all None/false on the normal path
            let mut cancel_after = None;
            let mut slow_read = false;
            let mut stall = false;
            if let Some(fault) = fault {
                match fault.kind {
                    BadKind::Cancel => {
                        cancel_after = Some(fault.cancel_after(content_length(&response)));
                    }
                    BadKind::SlowRead => {
                        let (pause, mode) = fault.slow_read();
                        slow_read = true;
                        stall = mode == SlowReadMode::Stall;
                        if !stall {
                            // h2 buffers up to the stream window meanwhile;
                            // a boxed dyn future keeps the timer's states
                            // and code out of this future
                            let sleep: Pin<Box<dyn Future<Output = ()>>> =
                                Box::pin(tokio::time::sleep(pause));
                            sleep.await;
                        }
                    }
                    kind => return Err(fault_not_built(kind)),
                }
            }

            let mut recv = response.into_body();
            if cancel_after == Some(0) && !recv.is_end_stream() {
                send_stream.send_reset(h2::Reason::CANCEL);
                return Ok(Exchange::Fault(BadOutcome::Done));
            }
            let mut bytes_in = 0u64;

            // Release flow-control capacity in batches to reduce the overhead
            // of too-frequent WINDOW_UPDATE signaling on high-throughput runs.
            let mut pending_release = 0usize;
            while let Some(chunk) = recv.data().await {
                let chunk = match chunk {
                    Ok(chunk) => chunk,
                    Err(e) if slow_read => return Ok(ended_by_server(e)),
                    Err(e) => return Err(classify_h2_stream_error(e)),
                };
                let len = chunk.len();
                bytes_in += len as u64;
                if let Some(after) = cancel_after
                    && bytes_in >= after
                    && !recv.is_end_stream()
                {
                    send_stream.send_reset(h2::Reason::CANCEL);
                    return Ok(Exchange::Fault(BadOutcome::Done));
                }
                if stall {
                    // taken from h2's buffer, but the window stays shut
                    continue;
                }
                pending_release = pending_release.saturating_add(len);
                if pending_release >= self.release_batch {
                    match recv.flow_control().release_capacity(pending_release) {
                        Ok(()) => {}
                        Err(e) if slow_read => return Ok(ended_by_server(e)),
                        Err(e) => return Err(classify_h2_stream_error(e)),
                    }
                    pending_release = 0;
                }
            }

            if pending_release > 0 {
                recv.flow_control()
                    .release_capacity(pending_release)
                    .map_err(classify_h2_stream_error)?;
            }
            if fault.is_some() {
                // the whole response came: before the cancel point, or
                // after a slow read
                return Ok(Exchange::Fault(BadOutcome::Completed));
            }

            let latency = start.elapsed();
            Ok::<Exchange, RequestError>(Exchange::Response(RequestResult {
                status,
                latency_us: latency.as_micros() as u64,
                ttfb_us: ttfb.as_micros() as u64,
                bytes_in,
                bytes_out,
            }))
        };

        tokio::time::timeout(config.request_timeout, fut)
            .await
            .map_err(|_| RequestError::timeout("Request timed out"))?
    }
}

impl H2Connection {
    /// `--bad-body`: a request with a wrong body (its own function, called
    /// through a boxed dyn future, see `Connection::send_request`); the
    /// connection carries on:
    ///
    /// - `short`: `content-length` one byte more than the body, which is
    ///   sent without END_STREAM; the server should give up after its
    ///   deadline (408 or `RST_STREAM`).
    /// - `long`: `BODY_LONG_EXTRA` more bytes than `content-length`
    ///   (malformed, RFC 9113 8.1.1): 400 or `RST_STREAM(PROTOCOL_ERROR)`.
    /// - `abort`: half the body, then `RST_STREAM(CANCEL)`.
    /// - `early-end`: half the body with END_STREAM (malformed): as `long`.
    pub async fn send_body_fault(
        &mut self,
        config: &RequestConfig,
        mode: BodyMode,
    ) -> Result<BadOutcome, RequestError> {
        self.prepare_request_template(config);
        let body = self.request_body.clone().unwrap_or_default();
        let len = body.len() as u64;
        let (announced, data, end_stream) = match mode {
            BodyMode::Short => (len + 1, body, false),
            BodyMode::Long => {
                let mut data = Vec::with_capacity(body.len() + BODY_LONG_EXTRA.len());
                data.extend_from_slice(&body);
                data.extend_from_slice(BODY_LONG_EXTRA);
                (len, bytes::Bytes::from(data), true)
            }
            BodyMode::Abort => (len, body.slice(..body.len() / 2), false),
            BodyMode::EarlyEnd => (len, body.slice(..body.len() / 2), true),
        };
        let mut request = self
            .request_template
            .clone()
            .expect("h2 request template should be prepared");
        request.headers_mut().insert(
            http::header::CONTENT_LENGTH,
            http::HeaderValue::from(announced),
        );

        let fut = async {
            let (response_fut, mut send_stream) = self
                .sender
                .send_request(request, false)
                .map_err(classify_h2_open_error)?;
            if let Err(e) = send_stream.send_data(data, end_stream) {
                tracing::debug!("wrong body ended by the server: {e}");
                return Ok(BadOutcome::EndedByServer);
            }
            if mode == BodyMode::Abort {
                send_stream.send_reset(h2::Reason::CANCEL);
                return Ok(BadOutcome::Done);
            }
            match response_fut.await {
                Ok(response) => Ok(BadOutcome::Answered(response.status().as_u16())),
                Err(e) => {
                    tracing::debug!("wrong body ended by the server: {e}");
                    Ok(BadOutcome::EndedByServer)
                }
            }
        };

        tokio::time::timeout(config.request_timeout, fut)
            .await
            .map_err(|_| RequestError::timeout("Request timed out"))?
    }
}

impl H2Connection {
    /// `--bad-slow-send` (body only: h2 sends HEADERS at once): the body
    /// goes out in DATA frames of `--bad-slow-send-piece` bytes with a gap
    /// between them; `stall` sends only the first half, without END_STREAM.
    /// Then the response head decides (see `BadOutcome::Answered`); a
    /// server that resets the stream ends it. The connection carries on.
    pub async fn send_slow_send(
        &mut self,
        config: &RequestConfig,
        action: BadAction,
    ) -> Result<BadOutcome, RequestError> {
        self.prepare_request_template(config);
        let slow = action.slow_send();
        let body = self.request_body.clone().unwrap_or_default();
        let request = self
            .request_template
            .clone()
            .expect("h2 request template should be prepared");

        let fut = async {
            let (response_fut, mut send_stream) = self
                .sender
                .send_request(request, false)
                .map_err(classify_h2_open_error)?;
            let to_send = slow.bytes_to_send(body.len());
            let drip = slow.mode == SlowSendMode::Drip;
            let mut offset = 0;
            loop {
                let end = (offset + slow.piece.max(1)).min(to_send);
                let last = end == to_send;
                if let Err(e) = send_stream.send_data(body.slice(offset..end), last && drip) {
                    tracing::debug!("slow send ended by the server: {e}");
                    return Ok(BadOutcome::EndedByServer);
                }
                offset = end;
                if last {
                    break;
                }
                tokio::time::sleep(slow.gap).await;
            }
            let response = match response_fut.await {
                Ok(response) => response,
                Err(e) => {
                    tracing::debug!("slow send ended by the server: {e}");
                    return Ok(BadOutcome::EndedByServer);
                }
            };
            let status = response.status().as_u16();
            // read the body, so the stream ends normally (no reset)
            let mut recv = response.into_body();
            while let Some(chunk) = recv.data().await {
                match chunk {
                    Ok(chunk) => {
                        if recv.flow_control().release_capacity(chunk.len()).is_err() {
                            break;
                        }
                    }
                    Err(..) => break,
                }
            }
            Ok(BadOutcome::Answered(status))
        };

        tokio::time::timeout(config.request_timeout, fut)
            .await
            .map_err(|_| RequestError::timeout("Request timed out"))?
    }
}

impl H2Connection {
    /// Whether `--bad-drop` dropped this connection (shared by its lanes).
    pub fn dropped_by_fault(&self) -> bool {
        self.drop_handle.dropped.load(Ordering::Relaxed)
    }

    /// The connection failed before this drop: the server ended it, or
    /// another fault dropped it already (an error then, counted by the
    /// runner as `collateral`).
    fn ended_before_drop(&self, e: h2::Error) -> Result<BadOutcome, RequestError> {
        if self.dropped_by_fault() {
            return Err(classify_h2_error(e));
        }
        tracing::debug!("drop ended by the server: {e}");
        Ok(BadOutcome::EndedByServer)
    }

    /// `--bad-drop` (its own function, called through a boxed dyn future,
    /// see `Connection::send_request`): drops the whole connection at
    /// `point` (before the request, after it, or after the response head);
    /// its other streams fail with it (`collateral`). `after_head` waits
    /// 1 ms for the connection task to write the request first.
    pub async fn send_drop(
        &mut self,
        config: &RequestConfig,
        point: DropPoint,
        mode: DropMode,
    ) -> Result<BadOutcome, RequestError> {
        self.prepare_request_template(config);
        let request = self
            .request_template
            .clone()
            .expect("h2 request template should be prepared");
        let body = self.request_body.clone();
        let end_of_stream = self.end_of_stream;

        let fut = async {
            if matches!(point, DropPoint::AfterHead | DropPoint::InResponse) {
                let (response_fut, mut send_stream) = self
                    .sender
                    .send_request(request, end_of_stream)
                    .map_err(classify_h2_open_error)?;
                if let Some(body) = body
                    && let Err(e) = send_stream.send_data(body, true)
                {
                    return self.ended_before_drop(e);
                }
                if point == DropPoint::AfterHead {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                } else if let Err(e) = response_fut.await {
                    return self.ended_before_drop(e);
                }
            }
            Ok(BadOutcome::Dropped(point))
        };

        let result = tokio::time::timeout(config.request_timeout, fut)
            .await
            .map_err(|_| RequestError::timeout("Request timed out"));
        self.drop_handle.drop_connection(mode);
        result?
    }
}

/// The `content-length` of a response, if valid.
fn content_length<T>(response: &http::Response<T>) -> Option<u64> {
    response
        .headers()
        .get(http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
}

/// A slow read the server ended (reset, GOAWAY, closed connection).
fn ended_by_server(e: h2::Error) -> Exchange {
    tracing::debug!("slow read ended by the server: {e}");
    Exchange::Fault(BadOutcome::EndedByServer)
}

/// Factory for creating HTTP/2 connections.
pub struct H2Factory {
    tls_config: Arc<rustls::ClientConfig>,
    server_addrs: Vec<SocketAddr>,
    server_name: String,
    connect_timeout: Duration,
    tcp_quickack: bool,
    use_tls: bool,
}

impl H2Factory {
    pub fn from_url(
        url: &http::Uri,
        tls_config: Arc<rustls::ClientConfig>,
        connect_timeout: Duration,
        tcp_quickack: bool,
        ip_version: Option<IpVersion>,
    ) -> Result<Self, RequestError> {
        let host = url
            .host()
            .ok_or_else(|| RequestError::connect("URL has no host"))?;
        let scheme = url.scheme_str().unwrap_or("https");
        let port = url
            .port_u16()
            .unwrap_or(if scheme.eq_ignore_ascii_case("https") {
                443
            } else {
                80
            });

        let mut addrs = format!("{host}:{port}")
            .to_socket_addrs()
            .map_err(|e| RequestError::connect(format!("DNS resolution failed: {e}")))?
            .collect::<Vec<_>>();
        if let Some(version) = ip_version {
            addrs.retain(|addr| {
                matches!(
                    (version, addr),
                    (IpVersion::V4, SocketAddr::V4(_)) | (IpVersion::V6, SocketAddr::V6(_))
                )
            });
        }
        if addrs.is_empty() {
            let detail = match ip_version {
                Some(IpVersion::V4) => "DNS resolution returned no IPv4 addresses",
                Some(IpVersion::V6) => "DNS resolution returned no IPv6 addresses",
                None => "DNS resolution returned no addresses",
            };
            return Err(RequestError::connect(detail));
        }

        Ok(Self {
            tls_config,
            server_addrs: addrs,
            server_name: host.to_string(),
            connect_timeout,
            tcp_quickack,
            use_tls: scheme.eq_ignore_ascii_case("https"),
        })
    }

    pub fn uses_tls(&self) -> bool {
        self.use_tls
    }

    /// `--bad-drop` at `in_handshake`: a plain TCP connection, with what a
    /// TLS client needs for its ClientHello.
    pub async fn connect_tcp_for_drop(
        &self,
        _options: ConnectOptions,
    ) -> Result<(TcpStream, Arc<rustls::ClientConfig>, String), RequestError> {
        let (tcp, _) = connect_tcp_with_fallback(&self.server_addrs, self.connect_timeout).await?;
        Ok((tcp, self.tls_config.clone(), self.server_name.clone()))
    }

    pub async fn connect(&self, options: ConnectOptions) -> Result<H2Connection, RequestError> {
        let (tcp, remote_addr) =
            connect_tcp_with_fallback(&self.server_addrs, self.connect_timeout).await?;
        if let Err(e) = tcp.set_nodelay(true) {
            // without TCP_NODELAY, Nagle delays small writes: latencies skew
            tracing::warn!("Failed to set TCP_NODELAY: {e}");
        }
        maybe_enable_tcp_quickack(&tcp, self.tcp_quickack);

        let raw_fd = std::os::fd::AsRawFd::as_raw_fd(&tcp);
        let (io, tls_info): (BoxIo, TlsInfo) = if self.use_tls {
            let connector = TlsConnector::from(self.tls_config.clone());
            let server_name = ServerName::try_from(self.server_name.clone())
                .map_err(|e| RequestError::tls(format!("Invalid TLS server name: {e}")))?;
            let tls_stream =
                tokio::time::timeout(self.connect_timeout, connector.connect(server_name, tcp))
                    .await
                    .map_err(|_| RequestError::timeout("TLS handshake timed out"))?
                    .map_err(|e| RequestError::tls(format!("TLS handshake failed: {e}")))?;
            let info = tls_info_from_rustls_conn(tls_stream.get_ref().1);
            (Box::new(tls_stream), info)
        } else {
            (Box::new(tcp), TlsInfo::default())
        };

        let stream_window = if options.small_receive_buffers {
            SLOW_READ_STREAM_WINDOW
        } else {
            H2_STREAM_WINDOW
        };
        let mut builder = h2::client::Builder::new();
        builder
            .initial_window_size(stream_window)
            .initial_connection_window_size(H2_CONN_WINDOW)
            .max_frame_size(H2_MAX_FRAME)
            .initial_max_send_streams(1_000)
            .max_concurrent_streams(1_000);

        let (sender, connection) =
            tokio::time::timeout(self.connect_timeout, builder.handshake(io))
                .await
                .map_err(|_| RequestError::timeout("H2 handshake timed out"))?
                .map_err(classify_h2_error)?;

        let task = tokio::spawn(async move {
            if let Err(e) = connection.await {
                tracing::debug!("H2 connection driver closed: {e}");
            }
        });
        let drop_handle = Arc::new(H2DropHandle {
            task: task.abort_handle(),
            raw_fd,
            dropped: AtomicBool::new(false),
        });

        Ok(H2Connection {
            sender,
            remote_addr,
            request_template: None,
            request_body: None,
            end_of_stream: true,
            bytes_out_estimate: None,
            tls_info,
            release_batch: H2_RELEASE_BATCH_BYTES.min(stream_window as usize / 2),
            drop_handle,
        })
    }
}

async fn connect_tcp_with_fallback(
    server_addrs: &[SocketAddr],
    connect_timeout: Duration,
) -> Result<(TcpStream, SocketAddr), RequestError> {
    let mut last_error: Option<RequestError> = None;

    for &server_addr in server_addrs {
        let socket = match server_addr {
            SocketAddr::V4(_) => TcpSocket::new_v4(),
            SocketAddr::V6(_) => TcpSocket::new_v6(),
        }
        .map_err(classify_io_error)?;

        let local_bind_addr = match server_addr {
            SocketAddr::V4(_) => SocketAddr::from(([0, 0, 0, 0], 0)),
            SocketAddr::V6(_) => SocketAddr::from(([0u16; 8], 0)),
        };

        if let Err(e) = socket.bind(local_bind_addr) {
            last_error = Some(classify_io_error(e));
            continue;
        }

        match tokio::time::timeout(connect_timeout, socket.connect(server_addr)).await {
            Ok(Ok(tcp)) => return Ok((tcp, server_addr)),
            Ok(Err(e)) => last_error = Some(classify_io_error(e)),
            Err(_) => {
                last_error = Some(RequestError::timeout(format!(
                    "TCP connect to {server_addr} timed out"
                )))
            }
        }
    }

    Err(last_error.unwrap_or_else(|| RequestError::connect("No resolved addresses to connect")))
}

fn estimate_h2_request_size(config: &RequestConfig) -> u64 {
    let mut size = 9u64; // HEADERS frame overhead
    size += config.method.as_str().len() as u64;
    size += config
        .url
        .path_and_query()
        .map_or(1, |pq| pq.as_str().len()) as u64;
    for (name, value) in &config.headers {
        size += (name.as_str().len() + value.as_bytes().len() + 2) as u64;
    }
    if let Some(ref body) = config.body {
        size += 9 + body.len() as u64; // DATA frame overhead + body
    }
    size
}

/// The stream could not be opened (e.g. the connection got a GOAWAY or is
/// closed): no frame of the request was sent, so the server did not process
/// it. Again on a new connection.
fn classify_h2_open_error(e: h2::Error) -> RequestError {
    let mut err = classify_h2_error(e);
    err.retry = Retry::NewConnection;
    err
}

/// An error of a stream: one the server did not process may be sent again
/// (RFC 9113 8.7); any other is classified by its text.
fn classify_h2_stream_error(e: h2::Error) -> RequestError {
    match retry_for_h2_error(e.is_go_away(), e.is_reset(), e.is_remote(), e.reason()) {
        Retry::No => classify_h2_error(e),
        retry => RequestError::unprocessed(e.to_string(), retry),
    }
}

/// Whether a stream error means the server did not process the request.
///
/// - A graceful GOAWAY (`NO_ERROR`) from the server: the h2 crate gives its
///   error only to the streams above the last one the GOAWAY names; those
///   below it complete. Again on a new connection.
/// - A GOAWAY with an error code: the h2 crate then gives the same error to
///   every open stream, processed ones included, so it cannot tell them
///   apart: not sent again.
/// - `RST_STREAM` with `REFUSED_STREAM` from the server: again, on a new
///   connection, as the server often refuses streams of a connection it is
///   closing (above the last one of its GOAWAY).
fn retry_for_h2_error(
    go_away: bool,
    reset: bool,
    remote: bool,
    reason: Option<h2::Reason>,
) -> Retry {
    match (go_away, reset, remote, reason) {
        (true, _, true, Some(h2::Reason::NO_ERROR)) => Retry::NewConnection,
        (_, true, true, Some(h2::Reason::REFUSED_STREAM)) => Retry::NewConnection,
        _ => Retry::No,
    }
}

fn classify_h2_error<E: std::fmt::Display>(e: E) -> RequestError {
    let msg = e.to_string();
    let lower = msg.to_lowercase();
    if lower.contains("tls") || lower.contains("certificate") {
        RequestError::tls(msg)
    } else if lower.contains("timeout") {
        RequestError::timeout(msg)
    } else if lower.contains("connect")
        || lower.contains("refused")
        || lower.contains("dns")
        || lower.contains("resolve")
    {
        RequestError::connect(msg)
    } else {
        RequestError::http(msg)
    }
}

fn classify_io_error(e: std::io::Error) -> RequestError {
    match e.kind() {
        std::io::ErrorKind::ConnectionRefused
        | std::io::ErrorKind::ConnectionAborted
        | std::io::ErrorKind::ConnectionReset
        | std::io::ErrorKind::NotConnected
        | std::io::ErrorKind::AddrNotAvailable
        | std::io::ErrorKind::HostUnreachable
        | std::io::ErrorKind::NetworkUnreachable => RequestError::connect(e.to_string()),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => {
            RequestError::timeout(e.to_string())
        }
        _ => RequestError::http(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use h2::Reason;

    #[test]
    fn only_unprocessed_stream_errors_are_retried() {
        // graceful GOAWAY: streams above last_stream_id
        assert_eq!(
            retry_for_h2_error(true, false, true, Some(Reason::NO_ERROR)),
            Retry::NewConnection
        );
        // GOAWAY with an error code reaches processed streams too
        for reason in [
            Reason::INTERNAL_ERROR,
            Reason::PROTOCOL_ERROR,
            Reason::CANCEL,
        ] {
            assert_eq!(
                retry_for_h2_error(true, false, true, Some(reason)),
                Retry::No
            );
        }
        // our own GOAWAY
        assert_eq!(
            retry_for_h2_error(true, false, false, Some(Reason::NO_ERROR)),
            Retry::No
        );
        // REFUSED_STREAM from the server
        assert_eq!(
            retry_for_h2_error(false, true, true, Some(Reason::REFUSED_STREAM)),
            Retry::NewConnection
        );
        // other resets, local resets
        assert_eq!(
            retry_for_h2_error(false, true, true, Some(Reason::CANCEL)),
            Retry::No
        );
        assert_eq!(
            retry_for_h2_error(false, true, false, Some(Reason::REFUSED_STREAM)),
            Retry::No
        );
        assert_eq!(retry_for_h2_error(false, false, false, None), Retry::No);
    }
}
