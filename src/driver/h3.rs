use std::net::{SocketAddr, ToSocketAddrs};
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Buf;

use crate::bad::{
    BadAction, BadKind, BadOutcome, BodyMode, DropMode, DropPoint, SlowReadMode, SlowSendMode,
};
use crate::metrics::ErrorClass;
use crate::tls;

use super::{
    BODY_LONG_EXTRA, ConnectOptions, IpVersion, RequestConfig, RequestError, RequestResult,
    SLOW_READ_STREAM_WINDOW, TlsInfo, fault_not_built,
};

/// UDP socket buffer size asked for QUIC (send and receive).
const UDP_BUFFER_BYTES: usize = 4 * 1024 * 1024;

static UDP_BUFFER_CAP_LOGGED: std::sync::Once = std::sync::Once::new();

/// Asks for `UDP_BUFFER_BYTES` socket buffers. The kernel caps them
/// silently (Linux: net.core.wmem_max / rmem_max, about 208 KiB by
/// default), which can limit HTTP/3 throughput: say so once.
fn set_udp_buffer_sizes(socket: &socket2::Socket) {
    if let Err(e) = socket.set_send_buffer_size(UDP_BUFFER_BYTES) {
        tracing::warn!("Failed to set UDP send buffer size: {e}");
    }
    if let Err(e) = socket.set_recv_buffer_size(UDP_BUFFER_BYTES) {
        tracing::warn!("Failed to set UDP receive buffer size: {e}");
    }
    // Linux reports twice the size it grants (bookkeeping overhead)
    let granted = |size: std::io::Result<usize>| size.map(|s| s / 2).unwrap_or(0);
    let send = granted(socket.send_buffer_size());
    let recv = granted(socket.recv_buffer_size());
    if send < UDP_BUFFER_BYTES || recv < UDP_BUFFER_BYTES {
        UDP_BUFFER_CAP_LOGGED.call_once(|| {
            tracing::warn!(
                "UDP buffers capped by the kernel: send={send} recv={recv} bytes, asked {UDP_BUFFER_BYTES}; \
                 HTTP/3 throughput may be limited (Linux: sysctl -w net.core.rmem_max={UDP_BUFFER_BYTES} \
                 net.core.wmem_max={UDP_BUFFER_BYTES})"
            );
        });
    }
}

#[derive(Debug, Clone)]
pub enum H3Connection {
    Quinn(H3QuinnConnection),
}

impl H3Connection {
    /// Whether `--bad-drop` dropped this connection (shared by its streams).
    pub fn dropped_by_fault(&self) -> bool {
        match self {
            H3Connection::Quinn(c) => c.drop_handle.dropped.load(Ordering::Relaxed),
        }
    }

    pub fn tls_info(&self) -> &TlsInfo {
        match self {
            H3Connection::Quinn(c) => c.tls_info(),
        }
    }

    pub fn remote_addr(&self) -> SocketAddr {
        match self {
            H3Connection::Quinn(c) => c.remote_addr(),
        }
    }

    pub fn prepare_request_template(&mut self, config: &RequestConfig) {
        match self {
            H3Connection::Quinn(c) => c.prepare_request_template(config),
        }
    }

    pub fn clone_stream_handle(&self) -> Option<Self> {
        match self {
            H3Connection::Quinn(c) => Some(H3Connection::Quinn(c.clone())),
        }
    }

    pub async fn send_request(
        &mut self,
        config: &RequestConfig,
    ) -> Result<RequestResult, RequestError> {
        match self {
            H3Connection::Quinn(c) => c.send_request(config).await,
        }
    }

    pub async fn send_fault(
        &mut self,
        config: &RequestConfig,
        fault: BadAction,
    ) -> Result<BadOutcome, RequestError> {
        match self {
            H3Connection::Quinn(c) => c.send_fault(config, fault).await,
        }
    }
}

/// Factory for creating HTTP/3 (quinn) connections.
pub enum H3Factory {
    Quinn(H3QuinnFactory),
}

impl H3Factory {
    pub fn from_url(
        url: &http::Uri,
        connect_timeout: Duration,
        insecure: bool,
        tls_ciphers: Option<&str>,
        tls_ca: Option<&Path>,
        ip_version: Option<IpVersion>,
    ) -> Result<Self, RequestError> {
        let quinn_config = tls::build_quinn_client_config(insecure, tls_ciphers, tls_ca)
            .map_err(|e| RequestError::tls(format!("QUIC TLS config failed: {e}")))?;
        let factory = H3QuinnFactory::from_url(url, quinn_config, connect_timeout, ip_version)?;
        Ok(Self::Quinn(factory))
    }

    pub fn supports_multiplexed_lanes(&self) -> bool {
        match self {
            H3Factory::Quinn(_) => true,
        }
    }

    pub async fn connect(&self, options: ConnectOptions) -> Result<H3Connection, RequestError> {
        match self {
            H3Factory::Quinn(f) => f.connect(options).await.map(H3Connection::Quinn),
        }
    }
}

/// HTTP/3 connection using quinn + h3.
#[derive(Clone)]
pub struct H3QuinnConnection {
    send_request: h3::client::SendRequest<h3_quinn::OpenStreams, bytes::Bytes>,
    remote_addr: SocketAddr,
    request_template: Option<http::Request<()>>,
    request_body: Option<bytes::Bytes>,
    bytes_out_estimate: Option<u64>,
    tls_info: TlsInfo,
    /// `--bad-drop`: one shared handle (a single Arc per stream clone).
    drop_handle: Arc<H3DropHandle>,
}

/// The QUIC connection and its endpoint, to drop it (`--bad-drop`), and
/// whether a fault did (shared by its streams).
struct H3DropHandle {
    quic: quinn::Connection,
    endpoint: quinn::Endpoint,
    dropped: AtomicBool,
}

impl std::fmt::Debug for H3QuinnConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("H3QuinnConnection")
            .field("remote_addr", &self.remote_addr)
            .field(
                "request_template_prepared",
                &self.request_template.is_some(),
            )
            .field("request_body_prepared", &self.request_body.is_some())
            .field("bytes_out_estimate", &self.bytes_out_estimate)
            .field("tls_info", &self.tls_info)
            .finish()
    }
}

impl H3QuinnConnection {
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
            request.headers_mut().extend(config.headers.iter().cloned());
            self.request_template = Some(request);
        }
        if self.request_body.is_none()
            && let Some(body) = &config.body
        {
            self.request_body = Some(body.clone());
        }
        if self.bytes_out_estimate.is_none() {
            self.bytes_out_estimate = Some(estimate_h3_request_size(config));
        }
    }

    pub async fn send_request(
        &mut self,
        config: &RequestConfig,
    ) -> Result<RequestResult, RequestError> {
        if self.request_template.is_none()
            || self.bytes_out_estimate.is_none()
            || (config.body.is_some() && self.request_body.is_none())
        {
            self.prepare_request_template(config);
        }

        let start = Instant::now();

        let bytes_out = self
            .bytes_out_estimate
            .expect("h3 bytes_out estimate should be prepared");

        let request = self
            .request_template
            .as_ref()
            .expect("h3 request template should be prepared")
            .clone();
        let request_body = self.request_body.as_ref().cloned();

        let fut = async {
            let mut stream = self
                .send_request
                .send_request(request)
                .await
                .map_err(|e| RequestError::http(format!("H3 send failed: {e}")))?;

            // Send body if present
            if let Some(body) = request_body {
                stream
                    .send_data(body)
                    .await
                    .map_err(|e| RequestError::http(format!("H3 body send failed: {e}")))?;
            }

            stream
                .finish()
                .await
                .map_err(|e| RequestError::http(format!("H3 finish failed: {e}")))?;

            let response = stream
                .recv_response()
                .await
                .map_err(|e| RequestError::http(format!("H3 recv response failed: {e}")))?;

            let header_ttfb = start.elapsed();
            let status = response.status().as_u16();

            // Read response body
            let mut bytes_in = 0u64;
            let mut ttfb_us = header_ttfb.as_micros() as u64;
            let mut saw_body = false;
            while let Some(chunk) = stream
                .recv_data()
                .await
                .map_err(|e| RequestError::http(format!("H3 recv data failed: {e}")))?
            {
                if !saw_body {
                    ttfb_us = start.elapsed().as_micros() as u64;
                    saw_body = true;
                }
                bytes_in += chunk.remaining() as u64;
            }

            let latency = start.elapsed();
            Ok::<RequestResult, RequestError>(RequestResult {
                status,
                latency_us: latency.as_micros() as u64,
                ttfb_us,
                bytes_in,
                bytes_out,
            })
        };

        tokio::time::timeout(config.request_timeout, fut)
            .await
            .map_err(|_| RequestError::timeout("Request timed out"))?
    }

    /// A request with a fault (`--bad-<name>`). A function of its own
    /// (called through a boxed dyn future, see `Connection::send_request`),
    /// so that the future of `send_request` keeps its size: hooks in it
    /// made it some 300 B larger, -4 % rps on HTTP/3.
    ///
    /// `--bad-body` changes what is sent (then the response's status is the
    /// outcome; the connection carries on):
    /// - `short`: `content-length` one byte more than the body, the stream
    ///   is not finished; the server should give up after its deadline.
    /// - `long`: `BODY_LONG_EXTRA` more bytes than `content-length`
    ///   (malformed, RFC 9114 4.1.2): 400 or a stream error.
    /// - `abort`: half the body, then `RESET_STREAM(H3_REQUEST_CANCELLED)`.
    /// - `early-end`: half the body, then the stream is finished: as `long`.
    ///
    /// The other faults act after the response head, in `fault_after_head`.
    pub async fn send_fault(
        &mut self,
        config: &RequestConfig,
        fault: BadAction,
    ) -> Result<BadOutcome, RequestError> {
        if let BadKind::Drop(mode) = fault.kind {
            return self.send_drop(config, fault.drop_point(), mode).await;
        }
        self.prepare_request_template(config);
        let mut request = self
            .request_template
            .clone()
            .expect("h3 request template should be prepared");
        let mut request_body = self.request_body.clone();
        let mut finish = true;
        let body_mode = match fault.kind {
            BadKind::Body(mode) => Some(mode),
            BadKind::Cancel | BadKind::SlowRead | BadKind::SlowSend | BadKind::Drop(_) => None,
        };
        if let Some(mode) = body_mode {
            let body = request_body.take().unwrap_or_default();
            let len = body.len() as u64;
            let (announced, data, finished) = match mode {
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
            request.headers_mut().insert(
                http::header::CONTENT_LENGTH,
                http::HeaderValue::from(announced),
            );
            request_body = Some(data);
            finish = finished;
        }
        // --bad-slow-send: the body goes out in pieces (`stall`: half of
        // it, and the stream is not finished)
        let slow_send = (fault.kind == BadKind::SlowSend).then(|| fault.slow_send());
        let mut slow_body = None;
        if let Some(slow) = slow_send {
            slow_body = request_body.take();
            finish = slow.mode == SlowSendMode::Drip;
        }
        // with a wrong or slow body, the server ending the stream is an
        // expected way: counted as such, not as an error
        let sent_wrongly = body_mode.is_some() || slow_send.is_some();
        let ended = |e: &dyn std::fmt::Display, what: &str| {
            if sent_wrongly {
                tracing::debug!("wrong body ended by the server: {e}");
                Ok(BadOutcome::EndedByServer)
            } else {
                Err(RequestError::http(format!("H3 {what} failed: {e}")))
            }
        };

        let fut = async {
            let mut stream = self
                .send_request
                .send_request(request)
                .await
                .map_err(|e| RequestError::http(format!("H3 send failed: {e}")))?;
            if let Some(body) = request_body
                && let Err(e) = stream.send_data(body).await
            {
                return ended(&e, "body send");
            }
            if let Some(slow) = slow_send {
                let body = slow_body.unwrap_or_default();
                let to_send = slow.bytes_to_send(body.len());
                let mut offset = 0;
                while offset < to_send {
                    if offset > 0 {
                        tokio::time::sleep(slow.gap).await;
                    }
                    let end = (offset + slow.piece.max(1)).min(to_send);
                    if let Err(e) = stream.send_data(body.slice(offset..end)).await {
                        return ended(&e, "body send");
                    }
                    offset = end;
                }
            }
            if body_mode == Some(BodyMode::Abort) {
                stream.stop_stream(h3::error::Code::H3_REQUEST_CANCELLED);
                return Ok(BadOutcome::Done);
            }
            if finish && let Err(e) = stream.finish().await {
                return ended(&e, "finish");
            }
            let response = match stream.recv_response().await {
                Ok(response) => response,
                Err(e) => return ended(&e, "recv response"),
            };
            if body_mode.is_some() {
                return Ok(BadOutcome::Answered(response.status().as_u16()));
            }
            if slow_send.is_some() {
                // read the body, so the stream ends normally
                while let Ok(Some(..)) = stream.recv_data().await {}
                return Ok(BadOutcome::Answered(response.status().as_u16()));
            }
            fault_after_head(stream, content_length(&response), fault).await
        };
        tokio::time::timeout(config.request_timeout, fut)
            .await
            .map_err(|_| RequestError::timeout("Request timed out"))?
    }
}

impl H3QuinnConnection {
    /// `--bad-drop`: drops the whole connection at `point` (before the
    /// request, after it, or after the response head); its other streams
    /// fail with it (`collateral`). `close` sends CONNECTION_CLOSE
    /// (H3_NO_ERROR); `reset` vanishes: the endpoint's UDP socket is swapped
    /// for one that sends nothing, so the server notices only by its idle
    /// timeout. `after_head` waits 1 ms for the request to go out first.
    async fn send_drop(
        &mut self,
        config: &RequestConfig,
        point: DropPoint,
        mode: DropMode,
    ) -> Result<BadOutcome, RequestError> {
        self.prepare_request_template(config);
        let request = self
            .request_template
            .clone()
            .expect("h3 request template should be prepared");
        let body = self.request_body.clone();
        let fut = async {
            if matches!(point, DropPoint::AfterHead | DropPoint::InResponse) {
                let mut stream = self
                    .send_request
                    .send_request(request)
                    .await
                    .map_err(|e| RequestError::http(format!("H3 send failed: {e}")))?;
                if let Some(body) = body
                    && let Err(e) = stream.send_data(body).await
                {
                    return self.ended_before_drop(&e);
                }
                if let Err(e) = stream.finish().await {
                    return self.ended_before_drop(&e);
                }
                if point == DropPoint::AfterHead {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                } else if let Err(e) = stream.recv_response().await {
                    return self.ended_before_drop(&e);
                }
            }
            Ok(BadOutcome::Dropped(point))
        };
        let result = tokio::time::timeout(config.request_timeout, fut)
            .await
            .map_err(|_| RequestError::timeout("Request timed out"));
        if mode == DropMode::Reset {
            let handle = &self.drop_handle;
            match handle.endpoint.local_addr() {
                Ok(local) => {
                    if let Err(e) = handle
                        .endpoint
                        .rebind_abstract(Arc::new(BlackHole { local }))
                    {
                        tracing::debug!("drop reset: could not swap the UDP socket: {e}");
                    }
                }
                Err(e) => tracing::debug!("drop reset: no local address: {e}"),
            }
        }
        self.drop_handle.dropped.store(true, Ordering::Relaxed);
        // H3_NO_ERROR
        self.drop_handle
            .quic
            .close(quinn::VarInt::from_u32(0x100), b"");
        result?
    }
}

impl H3QuinnConnection {
    /// The connection failed before this drop: the server ended it, or
    /// another fault dropped it already (an error then, counted by the
    /// runner as `collateral`).
    fn ended_before_drop(&self, e: &dyn std::fmt::Display) -> Result<BadOutcome, RequestError> {
        if self.drop_handle.dropped.load(Ordering::Relaxed) {
            return Err(RequestError::http(format!("H3 connection dropped: {e}")));
        }
        tracing::debug!("drop ended by the server: {e}");
        Ok(BadOutcome::EndedByServer)
    }
}

/// A UDP socket that sends nothing and receives nothing: `--bad-drop-mode
/// reset` on HTTP/3 swaps it in, so the connection vanishes without a
/// CONNECTION_CLOSE.
#[derive(Debug)]
struct BlackHole {
    local: SocketAddr,
}

impl quinn::AsyncUdpSocket for BlackHole {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn quinn::UdpPoller>> {
        Box::pin(AlwaysWritable)
    }

    fn try_send(&self, _transmit: &quinn::udp::Transmit) -> std::io::Result<()> {
        Ok(())
    }

    fn poll_recv(
        &self,
        _cx: &mut Context,
        _bufs: &mut [std::io::IoSliceMut<'_>],
        _meta: &mut [quinn::udp::RecvMeta],
    ) -> Poll<std::io::Result<usize>> {
        Poll::Pending
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(self.local)
    }
}

/// The writer side of `BlackHole`: always ready.
#[derive(Debug)]
struct AlwaysWritable;

impl quinn::UdpPoller for AlwaysWritable {
    fn poll_writable(self: Pin<&mut Self>, _cx: &mut Context) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// A fault after the response head: `cancel` reads
/// up to the cancel point, then drops the stream; `slow-read` waits (pause
/// or stall), then reads the rest.
async fn fault_after_head(
    mut stream: h3::client::RequestStream<h3_quinn::BidiStream<bytes::Bytes>, bytes::Bytes>,
    announced: Option<u64>,
    fault: BadAction,
) -> Result<BadOutcome, RequestError> {
    let (cancel_after, slow_read) = match fault.kind {
        BadKind::Cancel => (Some(fault.cancel_after(announced)), false),
        BadKind::SlowRead => {
            let (pause, mode) = fault.slow_read();
            if mode == SlowReadMode::Stall {
                std::future::pending::<()>().await;
            }
            tokio::time::sleep(pause).await;
            (None, true)
        }
        kind => return Err(fault_not_built(kind)),
    };
    if cancel_after == Some(0) && announced != Some(0) {
        drop(stream);
        return Ok(BadOutcome::Done);
    }
    let mut received = 0u64;
    loop {
        match stream.recv_data().await {
            Ok(Some(chunk)) => received += chunk.remaining() as u64,
            Ok(None) => return Ok(BadOutcome::Completed),
            Err(e) if slow_read => {
                tracing::debug!("slow read ended by the server: {e}");
                return Ok(BadOutcome::EndedByServer);
            }
            Err(e) => return Err(RequestError::http(format!("H3 recv data failed: {e}"))),
        }
        if let Some(after) = cancel_after
            && received >= after
            && !announced.is_some_and(|len| received >= len)
        {
            // dropping it makes quinn send STOP_SENDING (see send_request)
            drop(stream);
            return Ok(BadOutcome::Done);
        }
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

pub struct H3QuinnFactory {
    quinn_config: quinn::ClientConfig,
    /// `quinn_config` with small stream windows (`ConnectOptions`).
    small_window_config: quinn::ClientConfig,
    server_addrs: Vec<SocketAddr>,
    server_name: String,
    connect_timeout: Duration,
}

impl H3QuinnFactory {
    pub fn new(
        quinn_config: quinn::ClientConfig,
        server_addrs: Vec<SocketAddr>,
        server_name: String,
        connect_timeout: Duration,
    ) -> Self {
        Self {
            small_window_config: tls::quinn_config_with_stream_window(
                &quinn_config,
                SLOW_READ_STREAM_WINDOW,
            ),
            quinn_config,
            server_addrs,
            server_name,
            connect_timeout,
        }
    }

    pub fn from_url(
        url: &http::Uri,
        quinn_config: quinn::ClientConfig,
        connect_timeout: Duration,
        ip_version: Option<IpVersion>,
    ) -> Result<Self, RequestError> {
        let (server_addrs, server_name) = parse_server_targets(url, ip_version)?;
        Ok(Self::new(
            quinn_config,
            server_addrs,
            server_name,
            connect_timeout,
        ))
    }

    pub async fn connect(
        &self,
        options: ConnectOptions,
    ) -> Result<H3QuinnConnection, RequestError> {
        let mut last_connect_error: Option<RequestError> = None;

        for &server_addr in &self.server_addrs {
            match self.connect_single(server_addr, options).await {
                Ok(conn) => return Ok(conn),
                Err(e) => {
                    if matches!(e.class, ErrorClass::Connect | ErrorClass::Timeout) {
                        last_connect_error = Some(e);
                        continue;
                    }
                    return Err(e);
                }
            }
        }

        Err(last_connect_error
            .unwrap_or_else(|| RequestError::connect("No resolved addresses to connect")))
    }

    async fn connect_single(
        &self,
        server_addr: SocketAddr,
        options: ConnectOptions,
    ) -> Result<H3QuinnConnection, RequestError> {
        // Create a UDP socket with enlarged send/receive buffers to reduce
        // kernel drops under high-throughput QUIC workloads.
        let socket = socket2::Socket::new(
            socket2::Domain::for_address(server_addr),
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )
        .map_err(|e| RequestError::connect(format!("UDP socket creation failed: {e}")))?;
        let local_bind_addr = match server_addr {
            SocketAddr::V4(_) => "0.0.0.0:0".parse::<SocketAddr>().unwrap(),
            SocketAddr::V6(_) => "[::]:0".parse::<SocketAddr>().unwrap(),
        };
        socket
            .bind(&local_bind_addr.into())
            .map_err(|e| RequestError::connect(format!("UDP socket bind failed: {e}")))?;
        set_udp_buffer_sizes(&socket);

        let runtime = quinn::default_runtime()
            .ok_or_else(|| RequestError::connect("No async runtime found for quinn"))?;
        let mut endpoint = quinn::Endpoint::new(
            quinn::EndpointConfig::default(),
            None,
            socket.into(),
            runtime,
        )
        .map_err(|e| RequestError::connect(format!("Failed to create QUIC endpoint: {e}")))?;
        endpoint.set_default_client_config(if options.small_receive_buffers {
            self.small_window_config.clone()
        } else {
            self.quinn_config.clone()
        });

        let connecting = endpoint
            .connect(server_addr, &self.server_name)
            .map_err(|e| RequestError::connect(format!("QUIC connect failed: {e}")))?;

        let connection = tokio::time::timeout(self.connect_timeout, connecting)
            .await
            .map_err(|_| RequestError::timeout("QUIC connect timed out"))?
            .map_err(|e| {
                let msg = e.to_string();
                if msg.contains("tls") || msg.contains("certificate") {
                    RequestError::tls(msg)
                } else {
                    RequestError::connect(msg)
                }
            })?;

        let mut builder = h3::client::builder();
        // Disable GREASE frame emission for benchmark comparability / lower control overhead.
        builder.send_grease(false);
        let quic = connection.clone();
        let (mut driver, send_request) = builder
            .build(h3_quinn::Connection::new(connection))
            .await
            .map_err(|e| RequestError::http(format!("H3 handshake failed: {e}")))?;

        tokio::spawn(async move {
            let err = std::future::poll_fn(|cx| driver.poll_close(cx)).await;
            tracing::debug!("H3 connection closed: {err}");
        });

        Ok(H3QuinnConnection {
            send_request,
            remote_addr: server_addr,
            request_template: None,
            request_body: None,
            bytes_out_estimate: None,
            // QUIC always uses TLS 1.3; quinn does not currently expose negotiated TLS cipher here.
            tls_info: TlsInfo {
                protocol: Some("TLSv1.3".to_string()),
                cipher: None,
            },
            drop_handle: Arc::new(H3DropHandle {
                quic,
                endpoint,
                dropped: AtomicBool::new(false),
            }),
        })
    }
}

fn parse_server_targets(
    url: &http::Uri,
    ip_version: Option<IpVersion>,
) -> Result<(Vec<SocketAddr>, String), RequestError> {
    let host = url
        .host()
        .ok_or_else(|| RequestError::connect("URL has no host"))?;
    let port = url.port_u16().unwrap_or(443);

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

    Ok((addrs, host.to_string()))
}

fn estimate_h3_request_size(config: &RequestConfig) -> u64 {
    // QUIC frame overhead + QPACK compressed headers
    let mut size = 20u64; // approximate QUIC overhead
    size += config.method.as_str().len() as u64;
    size += config
        .url
        .path_and_query()
        .map_or(1, |pq| pq.as_str().len()) as u64;
    for (name, value) in &config.headers {
        size += (name.as_str().len() + value.as_bytes().len() + 2) as u64;
    }
    if let Some(ref body) = config.body {
        size += body.len() as u64;
    }
    size
}
