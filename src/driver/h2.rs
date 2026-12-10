use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use tokio::net::{TcpSocket, TcpStream};
use tokio_rustls::TlsConnector;

use crate::bad::{BadAction, BadOutcome, SlowReadMode};

use super::{
    ConnectOptions, IpVersion, RequestConfig, RequestError, RequestResult, Retry,
    SLOW_READ_STREAM_WINDOW, TlsInfo, maybe_enable_tcp_quickack, tls_info_from_rustls_conn,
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

    pub async fn send_request(
        &mut self,
        config: &RequestConfig,
    ) -> Result<RequestResult, RequestError> {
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
            let mut recv = response.into_body();
            let mut bytes_in = 0u64;

            // Release flow-control capacity in batches to reduce the overhead
            // of too-frequent WINDOW_UPDATE signaling on high-throughput runs.
            let mut pending_release = 0usize;
            while let Some(chunk) = recv.data().await {
                let chunk = chunk.map_err(classify_h2_stream_error)?;
                let len = chunk.len();
                bytes_in += len as u64;
                pending_release = pending_release.saturating_add(len);
                if pending_release >= self.release_batch {
                    recv.flow_control()
                        .release_capacity(pending_release)
                        .map_err(classify_h2_stream_error)?;
                    pending_release = 0;
                }
            }

            if pending_release > 0 {
                recv.flow_control()
                    .release_capacity(pending_release)
                    .map_err(classify_h2_stream_error)?;
            }

            let latency = start.elapsed();
            Ok::<RequestResult, RequestError>(RequestResult {
                status,
                latency_us: latency.as_micros() as u64,
                ttfb_us: ttfb.as_micros() as u64,
                bytes_in,
                bytes_out,
            })
        };

        tokio::time::timeout(config.request_timeout, fut)
            .await
            .map_err(|_| RequestError::timeout("Request timed out"))?
    }
}

impl H2Connection {
    /// `--bad-cancel`: reads the response body up to the cancel point, then
    /// resets the stream with `RST_STREAM(CANCEL)`; the connection stays
    /// and carries further requests.
    pub async fn send_cancel(
        &mut self,
        config: &RequestConfig,
        action: BadAction,
    ) -> Result<BadOutcome, RequestError> {
        let fut = async {
            let (response_fut, mut send_stream) = self.start_request(config)?;
            let response = response_fut.await.map_err(classify_h2_stream_error)?;
            let content_length = response
                .headers()
                .get(http::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok());
            let cancel_after = action.cancel_after(content_length);
            let mut recv = response.into_body();
            let mut received = 0u64;
            while received < cancel_after {
                let Some(chunk) = recv.data().await else {
                    return Ok(BadOutcome::Completed);
                };
                let chunk = chunk.map_err(classify_h2_stream_error)?;
                received += chunk.len() as u64;
                recv.flow_control()
                    .release_capacity(chunk.len())
                    .map_err(classify_h2_stream_error)?;
            }
            if recv.is_end_stream() {
                return Ok(BadOutcome::Completed);
            }
            send_stream.send_reset(h2::Reason::CANCEL);
            Ok(BadOutcome::Done)
        };

        tokio::time::timeout(config.request_timeout, fut)
            .await
            .map_err(|_| RequestError::timeout("Request timed out"))?
    }

    /// `--bad-slow-read`: after the response head, no WINDOW_UPDATE for
    /// the stream (on a connection with a small stream window, see
    /// `ConnectOptions`): `pause` for a while, then the body is read on;
    /// `stall` until the server ends the stream (or the request timeout).
    pub async fn send_slow_read(
        &mut self,
        config: &RequestConfig,
        action: BadAction,
    ) -> Result<BadOutcome, RequestError> {
        let (pause, mode) = action.slow_read();
        let fut = async {
            let (response_fut, _send_stream) = self.start_request(config)?;
            let response = response_fut.await.map_err(classify_h2_stream_error)?;
            let mut recv = response.into_body();
            if mode == SlowReadMode::Pause {
                // h2 buffers up to the stream window meanwhile
                tokio::time::sleep(pause).await;
            }
            // stall: data taken from h2's buffer, but its capacity is not
            // released, so the window stays shut
            let release = mode == SlowReadMode::Pause;
            loop {
                match recv.data().await {
                    None => return Ok(BadOutcome::Completed),
                    Some(Err(e)) => {
                        tracing::debug!("slow read ended by the server: {e}");
                        return Ok(BadOutcome::EndedByServer);
                    }
                    Some(Ok(chunk)) => {
                        if release && let Err(e) = recv.flow_control().release_capacity(chunk.len())
                        {
                            tracing::debug!("slow read ended by the server: {e}");
                            return Ok(BadOutcome::EndedByServer);
                        }
                    }
                }
            }
        };

        tokio::time::timeout(config.request_timeout, fut)
            .await
            .map_err(|_| RequestError::timeout("Request timed out"))?
    }

    /// Opens a stream for a request with a fault and sends the request.
    fn start_request(
        &mut self,
        config: &RequestConfig,
    ) -> Result<(h2::client::ResponseFuture, h2::SendStream<bytes::Bytes>), RequestError> {
        self.prepare_request_template(config);
        let request = self
            .request_template
            .clone()
            .expect("h2 request template should be prepared");
        let (response_fut, mut send_stream) = self
            .sender
            .send_request(request, self.end_of_stream)
            .map_err(classify_h2_open_error)?;
        if let Some(body) = self.request_body.clone() {
            send_stream
                .send_data(body, true)
                .map_err(classify_h2_stream_error)?;
        }
        Ok((response_fut, send_stream))
    }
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

    pub async fn connect(&self, options: ConnectOptions) -> Result<H2Connection, RequestError> {
        let (tcp, remote_addr) =
            connect_tcp_with_fallback(&self.server_addrs, self.connect_timeout).await?;
        if let Err(e) = tcp.set_nodelay(true) {
            // without TCP_NODELAY, Nagle delays small writes: latencies skew
            tracing::warn!("Failed to set TCP_NODELAY: {e}");
        }
        maybe_enable_tcp_quickack(&tcp, self.tcp_quickack);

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

        tokio::spawn(async move {
            if let Err(e) = connection.await {
                tracing::debug!("H2 connection driver closed: {e}");
            }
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
