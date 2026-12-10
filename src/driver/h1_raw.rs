use std::future::Future;
use std::net::{SocketAddr, ToSocketAddrs};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use super::{
    BODY_LONG_H1_EXCESS, ConnectOptions, Exchange, IpVersion, RequestConfig, RequestError,
    RequestResult, Retry, SLOW_READ_TCP_RCVBUF, TlsInfo, fault_not_built,
    maybe_enable_tcp_quickack, set_linger_zero, tls_info_from_rustls_conn,
};
use crate::bad::{
    BadAction, BadKind, BadOutcome, BodyMode, DropMode, DropPoint, SlowReadMode, SlowSend,
    SlowSendMode, SlowSendPart,
};
use crate::metrics::ErrorClass;

#[derive(Debug)]
pub struct H1RawConnection {
    stream: Option<IoStream>,
    remote_addr: SocketAddr,
    authority: String,
    path_query: String,
    tls_info: TlsInfo,
    bytes_out_estimate: Option<u64>,
    request_head: Option<Vec<u8>>,
    read_buf: Vec<u8>,
    /// Read buffer for the socket, zeroed once per connection: lives on the
    /// heap, not in the request future, and is not zeroed again per read
    /// (tokio-rustls zeroes the uninitialized part of a buffer on every read).
    scratch: Box<[u8]>,
    read_pos: usize,
    /// The connection waited idle for this request: kept alive after a
    /// response, or connected ahead (`mark_idle`). The server may have
    /// closed it meanwhile.
    waited: bool,
    /// A byte of the current response has arrived.
    response_seen: bool,
}

#[derive(Debug)]
enum IoStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl IoStream {
    async fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        match self {
            IoStream::Plain(s) => s.write_all(buf).await,
            IoStream::Tls(s) => s.write_all(buf).await,
        }
    }

    async fn flush(&mut self) -> std::io::Result<()> {
        match self {
            IoStream::Plain(s) => s.flush().await,
            IoStream::Tls(s) => s.flush().await,
        }
    }

    async fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            IoStream::Plain(s) => s.read(buf).await,
            IoStream::Tls(s) => s.read(buf).await,
        }
    }
}

impl H1RawConnection {
    pub fn tls_info(&self) -> &TlsInfo {
        &self.tls_info
    }

    pub fn remote_addr(&self) -> SocketAddr {
        self.remote_addr
    }

    /// Whether the server closed the connection after the last response
    /// (`Connection: close`, HTTP/1.0 without keep-alive, or a body read to
    /// EOF): the next request needs a new connection.
    pub fn is_closed(&self) -> bool {
        self.stream.is_none()
    }

    /// The connection was made ahead and waits idle for its first request.
    pub fn mark_idle(&mut self) {
        self.waited = true;
    }

    pub fn prepare_request_template(&mut self, config: &RequestConfig) {
        if self.request_head.is_none() {
            self.request_head = Some(build_request_head(
                config,
                &self.authority,
                &self.path_query,
            ));
        }
        if self.bytes_out_estimate.is_none() {
            let head_len = self.request_head.as_ref().map_or(0, Vec::len);
            let body_len = config.body.as_ref().map_or(0, |b| b.len());
            self.bytes_out_estimate = Some((head_len + body_len) as u64);
        }
    }

    /// Sends a request and reads its response. With a fault
    /// (`--bad-<name>`), the request goes the same way up to the response
    /// head (one call site per function, so the normal path stays
    /// inlined), then on in `fault_after_head`.
    pub async fn send_request(
        &mut self,
        config: &RequestConfig,
        fault: Option<BadAction>,
    ) -> Result<Exchange, RequestError> {
        self.prepare_request_template(config);
        let request_timeout = config.request_timeout;
        let start = Instant::now();
        let bytes_out = self
            .bytes_out_estimate
            .expect("raw h1 bytes_out estimate should be prepared");
        let waited = self.waited;
        self.response_seen = false;

        let fut = async {
            let stream = self
                .stream
                .as_mut()
                .ok_or_else(|| RequestError::connect("raw h1 stream not connected"))?;
            let head = self
                .request_head
                .as_ref()
                .expect("raw h1 request head should be prepared");
            if let Some(body) = &config.body {
                // Single write: merge head + body to avoid extra syscall
                let mut combined = Vec::with_capacity(head.len() + body.len());
                combined.extend_from_slice(head);
                combined.extend_from_slice(body);
                stream
                    .write_all(&combined)
                    .await
                    .map_err(classify_io_error)?;
            } else {
                stream.write_all(head).await.map_err(classify_io_error)?;
            }
            stream.flush().await.map_err(classify_io_error)?;

            let head = self.read_response_head::<false>(start).await?;
            if let Some(fault) = fault {
                // a boxed dyn future: neither its states nor its code (a
                // virtual poll) go into this future, which stays small enough
                // to be inlined
                let fault_future: Pin<Box<dyn Future<Output = _> + '_>> =
                    Box::pin(self.fault_after_head(config, head, fault));
                return fault_future.await.map(Exchange::Fault);
            }
            let ResponseHead {
                status,
                content_length,
                chunked,
                close,
                ttfb_us,
            } = head;
            let has_no_body = has_no_body(config, status);

            let bytes_in = if has_no_body {
                0
            } else if let Some(len) = content_length {
                self.read_content_length_body(len as usize, config.tail_friendly)
                    .await?
            } else if chunked {
                self.read_chunked_body(config.tail_friendly).await?
            } else {
                let bytes = self.read_to_eof_body(config.tail_friendly).await?;
                self.stream = None;
                bytes
            };
            if close {
                // the server closes it after this response (RFC 9112 9.6):
                // the next request goes on a new connection
                self.stream = None;
                self.read_buf.clear();
                self.read_pos = 0;
            }

            let latency = start.elapsed();
            Ok::<Exchange, RequestError>(Exchange::Response(RequestResult {
                status,
                latency_us: latency.as_micros() as u64,
                ttfb_us,
                bytes_in,
                bytes_out,
            }))
        };

        let result = tokio::time::timeout(request_timeout, fut)
            .await
            .map_err(|_| RequestError::timeout("Request timed out"))?;
        self.finish(result, waited, config)
    }

    /// A fault after the response head. It reads with its own helpers
    /// (`skip_body_bytes`, `read_chunked_upto`), not those of the normal
    /// path, which then keep one call site.
    ///
    /// - `cancel`: reads the body up to the cancel point, then closes the
    ///   connection (HTTP/1.1 has no other way; with unread data the kernel
    ///   sends RST instead of FIN). The next request connects anew.
    /// - `slow-read`: does not read the socket (on a connection with a
    ///   small `SO_RCVBUF`, see `ConnectOptions`): `pause` for a while,
    ///   then reads the body; `stall` until the server closes the
    ///   connection (or the request timeout).
    async fn fault_after_head(
        &mut self,
        config: &RequestConfig,
        head: ResponseHead,
        fault: BadAction,
    ) -> Result<BadOutcome, RequestError> {
        let no_body = has_no_body(config, head.status);
        let read_to_eof = !no_body && head.content_length.is_none() && !head.chunked;
        match fault.kind {
            BadKind::Cancel => {
                let cancel_after = fault.cancel_after(head.content_length);
                let completed = if no_body {
                    true
                } else if let Some(len) = head.content_length {
                    if cancel_after >= len {
                        if self.skip_body_bytes(len).await? {
                            return Err(RequestError::connect(
                                "Connection closed while reading response body",
                            ));
                        }
                        true
                    } else {
                        self.skip_body_bytes(cancel_after).await?
                    }
                } else if head.chunked {
                    self.read_chunked_upto(cancel_after).await?
                } else {
                    self.skip_body_bytes(cancel_after).await?
                };
                if !completed || head.close || read_to_eof {
                    self.close();
                }
                Ok(if completed {
                    BadOutcome::Completed
                } else {
                    BadOutcome::Done
                })
            }
            BadKind::SlowRead => {
                let (pause, mode) = fault.slow_read();
                if mode == SlowReadMode::Stall {
                    self.wait_for_close().await?;
                    self.close();
                    return Ok(BadOutcome::EndedByServer);
                }
                tokio::time::sleep(pause).await;
                let read = if no_body {
                    Ok(false)
                } else if let Some(len) = head.content_length {
                    self.skip_body_bytes(len).await
                } else if head.chunked {
                    self.read_chunked_upto(u64::MAX).await.map(|_| false)
                } else {
                    self.skip_body_bytes(u64::MAX).await.map(|_| false)
                };
                match read {
                    // all of the body came
                    Ok(false) => {
                        if head.close || read_to_eof {
                            self.close();
                        }
                        Ok(BadOutcome::Completed)
                    }
                    // closed before the end of the body
                    Ok(true) => {
                        self.close();
                        Ok(BadOutcome::EndedByServer)
                    }
                    Err(e) => {
                        tracing::debug!("slow read ended by the server: {e}");
                        self.close();
                        Ok(BadOutcome::EndedByServer)
                    }
                }
            }
            kind => Err(fault_not_built(kind)),
        }
    }

    /// `--bad-body`: a request with a wrong body (its own function, called
    /// through a boxed dyn future, see `Connection::send_request`):
    ///
    /// - `short`: `content-length` one byte more than the body sent; the
    ///   server should give up after its deadline (408 or close).
    /// - `long`: the body, then `BODY_LONG_H1_EXCESS`, which HTTP/1.1 reads
    ///   as the next request: after the response to the request, the
    ///   server should answer it with 400 or close.
    /// - `abort`: half the body, then the connection is closed.
    ///
    /// The connection is closed after it in any case.
    pub async fn send_body_fault(
        &mut self,
        config: &RequestConfig,
        mode: BodyMode,
    ) -> Result<BadOutcome, RequestError> {
        let start = Instant::now();
        let body = config.body.clone().unwrap_or_default();
        let len = body.len() as u64;
        let (announced, sent, excess): (u64, &[u8], &[u8]) = match mode {
            BodyMode::Short => (len + 1, &body, b""),
            BodyMode::Long => (len, &body, BODY_LONG_H1_EXCESS),
            BodyMode::Abort => (len, &body[..body.len() / 2], b""),
            BodyMode::EarlyEnd => return Err(fault_not_built(BadKind::Body(mode))),
        };
        let mut request =
            build_head_with_length(config, &self.authority, &self.path_query, announced);
        request.extend_from_slice(sent);
        request.extend_from_slice(excess);

        let fut = async {
            let stream = self
                .stream
                .as_mut()
                .ok_or_else(|| RequestError::connect("raw h1 stream not connected"))?;
            write_now(stream, &request)
                .await
                .map_err(classify_io_error)?;
            if mode == BodyMode::Abort {
                return Ok(BadOutcome::Done);
            }
            let head = match self.read_response_head::<true>(start).await {
                Ok(head) => head,
                // closed or reset without an answer
                Err(e) if matches!(e.class, ErrorClass::Connect) => {
                    return Ok(BadOutcome::EndedByServer);
                }
                Err(e) => return Err(e),
            };
            if mode == BodyMode::Short || head.status >= 400 {
                return Ok(BadOutcome::Answered(head.status));
            }
            // long, answered: then the excess, read as the next request
            let body_ended = if has_no_body(config, head.status) {
                false
            } else if let Some(len) = head.content_length {
                self.skip_body_bytes(len).await?
            } else if head.chunked {
                !self.read_chunked_upto(u64::MAX).await?
            } else {
                // a body to EOF: the server closes after it
                return Ok(BadOutcome::EndedByServer);
            };
            if body_ended || head.close {
                return Ok(BadOutcome::EndedByServer);
            }
            match self.read_response_head::<true>(start).await {
                Ok(next) => Ok(BadOutcome::Answered(next.status)),
                Err(e) if matches!(e.class, ErrorClass::Connect) => Ok(BadOutcome::EndedByServer),
                Err(e) => Err(e),
            }
        };

        let result = tokio::time::timeout(config.request_timeout, fut)
            .await
            .map_err(|_| RequestError::timeout("Request timed out"));
        // the connection's state is unclear after a wrong body
        self.close();
        result?
    }

    /// `--bad-drop` (its own function, called through a boxed dyn future,
    /// see `Connection::send_request`): the connection is dropped at
    /// `point` (before the head, after half of it, after the request, or
    /// after the response head), closed (FIN) or reset (RST, `SO_LINGER`
    /// 0). The next request connects anew. `in_handshake` is done by the
    /// runner on a new connection (`ConnectionFactory::drop_in_handshake`).
    pub async fn send_drop(
        &mut self,
        config: &RequestConfig,
        point: DropPoint,
        mode: DropMode,
    ) -> Result<BadOutcome, RequestError> {
        self.prepare_request_template(config);
        let start = Instant::now();
        let mut request = self
            .request_head
            .clone()
            .expect("raw h1 request head should be prepared");
        let head_len = request.len();
        if let Some(body) = &config.body {
            request.extend_from_slice(body);
        }

        let fut = async {
            let stream = self
                .stream
                .as_mut()
                .ok_or_else(|| RequestError::connect("raw h1 stream not connected"))?;
            let to_send = match point {
                DropPoint::BeforeHead | DropPoint::InHandshake => 0,
                DropPoint::InHead => head_len / 2,
                DropPoint::AfterHead | DropPoint::InResponse => request.len(),
            };
            if to_send > 0 && write_now(stream, &request[..to_send]).await.is_err() {
                return Ok(BadOutcome::EndedByServer);
            }
            if point == DropPoint::InResponse {
                match self.read_response_head::<true>(start).await {
                    Ok(..) => {}
                    Err(e) if matches!(e.class, ErrorClass::Connect) => {
                        return Ok(BadOutcome::EndedByServer);
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(BadOutcome::Dropped(point))
        };

        let result = tokio::time::timeout(config.request_timeout, fut)
            .await
            .map_err(|_| RequestError::timeout("Request timed out"));
        if mode == DropMode::Reset {
            match self.stream.as_ref() {
                Some(IoStream::Plain(s)) => set_linger_zero(s),
                Some(IoStream::Tls(s)) => set_linger_zero(s.get_ref().0),
                None => {}
            }
        }
        self.close();
        result?
    }

    /// `--bad-slow-send` (slowloris; its own function, called through a
    /// boxed dyn future, see `Connection::send_request`): the head or the
    /// body goes out in pieces with a gap between them; `stall` sends only
    /// the first half of the part, then nothing more. Then the response
    /// head decides (see `BadOutcome::Answered`); a server that ends it
    /// while it is sent (close, reset) ends it. The connection is closed
    /// after it.
    pub async fn send_slow_send(
        &mut self,
        config: &RequestConfig,
        action: BadAction,
    ) -> Result<BadOutcome, RequestError> {
        self.prepare_request_template(config);
        let start = Instant::now();
        let slow = action.slow_send();
        let head = self
            .request_head
            .clone()
            .expect("raw h1 request head should be prepared");
        let body = config.body.clone().unwrap_or_default();

        let fut = async {
            let stream = self
                .stream
                .as_mut()
                .ok_or_else(|| RequestError::connect("raw h1 stream not connected"))?;
            let sent_all = match slow.part {
                SlowSendPart::Head => {
                    drip(stream, &head, slow).await && write_now(stream, &body).await.is_ok()
                }
                SlowSendPart::Body => {
                    write_now(stream, &head).await.is_ok() && drip(stream, &body, slow).await
                }
            };
            if !sent_all && slow.mode == SlowSendMode::Drip {
                // the server stopped taking it
                return Ok(BadOutcome::EndedByServer);
            }
            match self.read_response_head::<true>(start).await {
                Ok(head) => Ok(BadOutcome::Answered(head.status)),
                Err(e) if matches!(e.class, ErrorClass::Connect) => Ok(BadOutcome::EndedByServer),
                Err(e) => Err(e),
            }
        };

        let result = tokio::time::timeout(config.request_timeout, fut)
            .await
            .map_err(|_| RequestError::timeout("Request timed out"));
        // the response body is not read: the connection is not reused
        self.close();
        result?
    }

    /// Waits, without reading, until the server closes the connection (FIN
    /// or RST); unread data stays in the socket.
    async fn wait_for_close(&self) -> Result<(), RequestError> {
        let tcp = match self.stream.as_ref() {
            Some(IoStream::Plain(s)) => s,
            Some(IoStream::Tls(s)) => s.get_ref().0,
            None => return Ok(()),
        };
        loop {
            let ready = tcp
                .ready(tokio::io::Interest::READABLE)
                .await
                .map_err(classify_io_error)?;
            if ready.is_read_closed() || ready.is_error() {
                return Ok(());
            }
            // data waits (it is not read): readiness stays set, so look
            // again later instead of spinning
            tokio::time::sleep(STALL_POLL).await;
        }
    }

    /// After a request: the connection waits idle for the next one; a
    /// failed one may be sent again.
    fn finish<T>(
        &mut self,
        result: Result<T, RequestError>,
        waited: bool,
        config: &RequestConfig,
    ) -> Result<T, RequestError> {
        match result {
            Ok(r) => {
                self.waited = true;
                Ok(r)
            }
            // A connection that waited idle failed before any byte of the
            // response: the server most likely closed it meanwhile and did
            // not process the request. An idempotent one may be sent again
            // on a new connection (RFC 9110 9.2.2, RFC 9112 9.3.1).
            Err(mut e)
                if waited
                    && !self.response_seen
                    && !matches!(e.class, ErrorClass::Timeout)
                    && config.method.is_idempotent() =>
            {
                e.retry = Retry::NewConnection;
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    /// Drops the connection; the next request connects anew.
    fn close(&mut self) {
        self.stream = None;
        self.read_buf.clear();
        self.read_pos = 0;
    }

    /// Reads at least `limit` body bytes (fewer at EOF), raw. Whether the
    /// body ended (EOF) before.
    async fn skip_body_bytes(&mut self, limit: u64) -> Result<bool, RequestError> {
        let buffered = self.buffered().len();
        self.consume(buffered);
        let mut received = buffered as u64;
        while received < limit {
            let n = self.read_scratch(usize::MAX).await?;
            if n == 0 {
                return Ok(true);
            }
            received += n as u64;
        }
        Ok(false)
    }

    /// Reads a chunked body until `limit` data bytes or its end; whether
    /// it ended before (then the connection is ready for the next request).
    async fn read_chunked_upto(&mut self, limit: u64) -> Result<bool, RequestError> {
        let mut received = 0u64;
        loop {
            let line_end = self.read_until_crlf().await?;
            let chunk_size = parse_chunk_size(&self.buffered()[..line_end])?;
            self.consume(line_end + 2);
            if chunk_size == 0 {
                loop {
                    let trailer_end = self.read_until_crlf().await?;
                    self.consume(trailer_end + 2);
                    if trailer_end == 0 {
                        return Ok(true);
                    }
                }
            }
            if received + chunk_size as u64 > limit {
                // the cancel point is inside this chunk
                self.ensure_buffer((limit - received) as usize).await?;
                return Ok(false);
            }
            self.ensure_buffer(chunk_size + 2).await?;
            if &self.buffered()[chunk_size..chunk_size + 2] != b"\r\n" {
                return Err(RequestError::http("Invalid chunk terminator"));
            }
            received += chunk_size as u64;
            self.consume(chunk_size + 2);
        }
    }

    /// `FAULT`: a copy of its own for the fault paths (`send_body_fault`,
    /// `send_slow_send`), so that the one of `send_request` has a single
    /// caller and stays inlined there (shared by three, it was not: -5 %
    /// rps on HTTP/1.1).
    async fn read_response_head<const FAULT: bool>(
        &mut self,
        start: Instant,
    ) -> Result<ResponseHead, RequestError> {
        let mut ttfb_us = None;
        let head_end = loop {
            if let Some(pos) = find_headers_end(self.buffered()) {
                break pos;
            }
            let n = self.read_more().await?;
            if n == 0 {
                return Err(RequestError::connect(
                    "Connection closed while reading response headers",
                ));
            }
            if ttfb_us.is_none() {
                ttfb_us = Some(start.elapsed().as_micros() as u64);
            }
        };
        let ttfb_us = ttfb_us.unwrap_or_else(|| start.elapsed().as_micros() as u64);

        let mut headers = [httparse::EMPTY_HEADER; 64];
        let mut res = httparse::Response::new(&mut headers);
        let parsed = res
            .parse(&self.buffered()[..head_end])
            .map_err(|e| RequestError::http(format!("Failed to parse response headers: {e}")))?;
        if !parsed.is_complete() {
            return Err(RequestError::http(
                "Incomplete response headers after delimiter",
            ));
        }

        let status = res
            .code
            .ok_or_else(|| RequestError::http("Missing response status code"))?;

        let mut content_length = None;
        let mut chunked = false;
        // HTTP/1.0 closes unless the server says keep-alive (RFC 9112 9.3)
        let http10 = res.version == Some(0);
        let mut conn_close = false;
        let mut conn_keep_alive = false;
        for h in res.headers {
            if h.name.eq_ignore_ascii_case("content-length") {
                if let Ok(v) = std::str::from_utf8(h.value)
                    && let Ok(n) = v.trim().parse::<u64>()
                {
                    content_length = Some(n);
                }
            } else if h.name.eq_ignore_ascii_case("transfer-encoding")
                && contains_chunked_token(h.value)
            {
                chunked = true;
            } else if h.name.eq_ignore_ascii_case("connection") {
                conn_close |= has_token(h.value, b"close");
                conn_keep_alive |= has_token(h.value, b"keep-alive");
            }
        }

        self.consume(head_end);
        Ok(ResponseHead {
            status,
            content_length,
            chunked,
            close: conn_close || (http10 && !conn_keep_alive),
            ttfb_us,
        })
    }

    async fn read_content_length_body(
        &mut self,
        mut remaining: usize,
        tail_friendly: bool,
    ) -> Result<u64, RequestError> {
        let take = remaining.min(self.buffered().len());
        let mut bytes_in = take as u64;
        remaining -= take;
        self.consume(take);

        // the body is only counted: read it into scratch, not into read_buf
        let mut chunks = 0u32;
        while remaining > 0 {
            let n = self.read_scratch(remaining).await?;
            if n == 0 {
                return Err(RequestError::connect(
                    "Connection closed while reading response body",
                ));
            }
            bytes_in += n as u64;
            remaining -= n;
            if tail_friendly {
                chunks = chunks.wrapping_add(1);
                if chunks.is_multiple_of(4) {
                    tokio::task::yield_now().await;
                }
            }
        }
        Ok(bytes_in)
    }

    async fn read_chunked_body(&mut self, tail_friendly: bool) -> Result<u64, RequestError> {
        let mut bytes_in = 0u64;
        let mut chunks = 0u32;
        loop {
            let line_end = self.read_until_crlf().await?;
            let line = &self.buffered()[..line_end];
            let chunk_size = parse_chunk_size(line)?;
            self.consume(line_end + 2); // line + CRLF

            if chunk_size == 0 {
                // Consume trailers until empty line.
                loop {
                    let trailer_end = self.read_until_crlf().await?;
                    self.consume(trailer_end + 2);
                    if trailer_end == 0 {
                        break;
                    }
                }
                break;
            }

            self.ensure_buffer(chunk_size + 2).await?;
            let trailer_ok = &self.buffered()[chunk_size..chunk_size + 2] == b"\r\n";
            if !trailer_ok {
                return Err(RequestError::http("Invalid chunk terminator"));
            }
            bytes_in += chunk_size as u64;
            self.consume(chunk_size + 2);
            if tail_friendly {
                chunks = chunks.wrapping_add(1);
                if chunks.is_multiple_of(4) {
                    tokio::task::yield_now().await;
                }
            }
        }
        Ok(bytes_in)
    }

    async fn read_to_eof_body(&mut self, tail_friendly: bool) -> Result<u64, RequestError> {
        let buffered = self.buffered().len();
        let mut bytes_in = buffered as u64;
        self.consume(buffered);

        let mut chunks = 0u32;
        loop {
            let n = self.read_scratch(usize::MAX).await?;
            if n == 0 {
                break;
            }
            bytes_in += n as u64;
            if tail_friendly {
                chunks = chunks.wrapping_add(1);
                if chunks.is_multiple_of(4) {
                    tokio::task::yield_now().await;
                }
            }
        }
        Ok(bytes_in)
    }

    async fn read_until_crlf(&mut self) -> Result<usize, RequestError> {
        loop {
            if let Some(pos) = find_crlf(self.buffered()) {
                return Ok(pos);
            }
            let n = self.read_more().await?;
            if n == 0 {
                return Err(RequestError::connect(
                    "Connection closed while reading chunked line",
                ));
            }
        }
    }

    async fn ensure_buffer(&mut self, n: usize) -> Result<(), RequestError> {
        while self.buffered().len() < n {
            let got = self.read_more().await?;
            if got == 0 {
                return Err(RequestError::connect(
                    "Connection closed while reading chunked body",
                ));
            }
        }
        Ok(())
    }

    /// Reads what the socket has (at most `limit` bytes) into `scratch`.
    /// A stack buffer instead would sit in every request future (16 KiB,
    /// zeroed and moved per request, for all protocols, as the `Connection`
    /// future takes the size of its largest variant).
    async fn read_scratch(&mut self, limit: usize) -> Result<usize, RequestError> {
        let stream = self
            .stream
            .as_mut()
            .ok_or_else(|| RequestError::connect("raw h1 stream not connected"))?;
        let len = limit.min(self.scratch.len());
        let n = stream
            .read(&mut self.scratch[..len])
            .await
            .map_err(classify_io_error)?;
        if n > 0 {
            self.response_seen = true;
        }
        Ok(n)
    }

    /// Reads what the socket has and appends it to `read_buf` (for the head
    /// and chunked framing, which are parsed from there).
    async fn read_more(&mut self) -> Result<usize, RequestError> {
        let n = self.read_scratch(usize::MAX).await?;
        self.read_buf.extend_from_slice(&self.scratch[..n]);
        Ok(n)
    }

    #[inline]
    fn buffered(&self) -> &[u8] {
        &self.read_buf[self.read_pos..]
    }

    #[inline]
    fn consume(&mut self, n: usize) {
        self.read_pos += n;
        self.compact_if_needed();
    }

    #[inline]
    fn compact_if_needed(&mut self) {
        if self.read_pos == self.read_buf.len() {
            self.read_buf.clear();
            self.read_pos = 0;
            return;
        }

        // Avoid per-request drain/memmove; compact only occasionally.
        if self.read_pos >= 32 * 1024 || self.read_pos * 2 >= self.read_buf.len() {
            self.read_buf.drain(..self.read_pos);
            self.read_pos = 0;
        }
    }
}

/// Sends `data` at once; an error means the server ended the connection.
/// Not via `IoStream::write_all`/`flush`: those of the normal path keep a
/// single caller (and stay inlined there).
async fn write_now(stream: &mut IoStream, data: &[u8]) -> std::io::Result<()> {
    match stream {
        IoStream::Plain(s) => {
            s.write_all(data).await?;
            s.flush().await
        }
        IoStream::Tls(s) => {
            s.write_all(data).await?;
            s.flush().await
        }
    }
}

/// `--bad-slow-send`: sends `data` (all, or the first half for `stall`) in
/// pieces with a gap between them. Whether all of `data` went out (false
/// for `stall`, or when the server ended the connection meanwhile).
async fn drip(stream: &mut IoStream, data: &[u8], slow: SlowSend) -> bool {
    let to_send = slow.bytes_to_send(data.len());
    for (i, piece) in data[..to_send].chunks(slow.piece.max(1)).enumerate() {
        if i > 0 {
            tokio::time::sleep(slow.gap).await;
        }
        if let Err(e) = write_now(stream, piece).await {
            tracing::debug!("slow send ended by the server: {e}");
            return false;
        }
    }
    to_send == data.len()
}

/// Whether a response has no body (RFC 9112 6.3).
fn has_no_body(config: &RequestConfig, status: u16) -> bool {
    config.method == http::Method::HEAD || status / 100 == 1 || status == 204 || status == 304
}

/// How often a stalled read looks whether the server closed.
const STALL_POLL: Duration = Duration::from_millis(50);

/// Size of the per-connection read buffer (`scratch`).
const READ_CHUNK: usize = 16 * 1024;

/// What the response head says about the body and the connection.
struct ResponseHead {
    status: u16,
    content_length: Option<u64>,
    chunked: bool,
    /// The server closes the connection after this response.
    close: bool,
    ttfb_us: u64,
}

pub struct H1RawFactory {
    tls_config: Arc<rustls::ClientConfig>,
    server_addrs: Vec<SocketAddr>,
    server_name: String,
    authority: String,
    path_query: String,
    connect_timeout: Duration,
    tcp_quickack: bool,
    use_tls: bool,
}

impl H1RawFactory {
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
        let scheme = url.scheme_str().unwrap_or("http");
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

        let authority = url
            .authority()
            .map(|a| a.as_str().to_string())
            .unwrap_or_else(|| format!("{host}:{port}"));
        let path_query = url
            .path_and_query()
            .map(|pq| pq.as_str().to_string())
            .unwrap_or_else(|| "/".to_string());

        Ok(Self {
            tls_config,
            server_addrs: addrs,
            server_name: host.to_string(),
            authority,
            path_query,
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
        options: ConnectOptions,
    ) -> Result<(TcpStream, Arc<rustls::ClientConfig>, String), RequestError> {
        let recv_buffer = options
            .small_receive_buffers
            .then_some(SLOW_READ_TCP_RCVBUF);
        let (tcp, _) =
            connect_tcp_with_fallback(&self.server_addrs, self.connect_timeout, recv_buffer)
                .await?;
        Ok((tcp, self.tls_config.clone(), self.server_name.clone()))
    }

    pub async fn connect(&self, options: ConnectOptions) -> Result<H1RawConnection, RequestError> {
        let recv_buffer = options
            .small_receive_buffers
            .then_some(SLOW_READ_TCP_RCVBUF);
        let (tcp, remote_addr) =
            connect_tcp_with_fallback(&self.server_addrs, self.connect_timeout, recv_buffer)
                .await?;
        if let Err(e) = tcp.set_nodelay(true) {
            // without TCP_NODELAY, Nagle delays small writes: latencies skew
            tracing::warn!("Failed to set TCP_NODELAY: {e}");
        }
        maybe_enable_tcp_quickack(&tcp, self.tcp_quickack);

        let (stream, tls_info) = if self.use_tls {
            let connector = TlsConnector::from(self.tls_config.clone());
            let server_name = ServerName::try_from(self.server_name.clone())
                .map_err(|e| RequestError::tls(format!("Invalid TLS server name: {e}")))?;
            let tls_stream =
                tokio::time::timeout(self.connect_timeout, connector.connect(server_name, tcp))
                    .await
                    .map_err(|_| RequestError::timeout("TLS handshake timed out"))?
                    .map_err(|e| RequestError::tls(format!("TLS handshake failed: {e}")))?;
            let info = tls_info_from_rustls_conn(tls_stream.get_ref().1);
            (IoStream::Tls(Box::new(tls_stream)), info)
        } else {
            (IoStream::Plain(tcp), TlsInfo::default())
        };

        Ok(H1RawConnection {
            stream: Some(stream),
            remote_addr,
            authority: self.authority.clone(),
            path_query: self.path_query.clone(),
            tls_info,
            bytes_out_estimate: None,
            request_head: None,
            read_buf: Vec::with_capacity(64 * 1024),
            scratch: vec![0u8; READ_CHUNK].into_boxed_slice(),
            read_pos: 0,
            waited: false,
            response_seen: false,
        })
    }
}

async fn connect_tcp_with_fallback(
    server_addrs: &[SocketAddr],
    connect_timeout: Duration,
    recv_buffer: Option<u32>,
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

        // before connect, so the window the server sees is small too
        if let Some(size) = recv_buffer {
            socket
                .set_recv_buffer_size(size)
                .map_err(classify_io_error)?;
        }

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

fn build_request_head(config: &RequestConfig, authority: &str, path_query: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(512 + config.headers.len() * 48);
    out.extend_from_slice(config.method.as_str().as_bytes());
    out.extend_from_slice(b" ");
    out.extend_from_slice(path_query.as_bytes());
    out.extend_from_slice(b" HTTP/1.1\r\n");

    let mut has_host = false;
    let mut has_content_length = false;
    for (name, value) in &config.headers {
        let n = name.as_str();
        if n.eq_ignore_ascii_case("host") {
            has_host = true;
        } else if n.eq_ignore_ascii_case("content-length") {
            has_content_length = true;
        }
        out.extend_from_slice(n.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }

    if !has_host {
        out.extend_from_slice(b"Host: ");
        out.extend_from_slice(authority.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    if !has_content_length && let Some(body) = &config.body {
        out.extend_from_slice(b"Content-Length: ");
        out.extend_from_slice(body.len().to_string().as_bytes());
        out.extend_from_slice(b"\r\n");
    }

    out.extend_from_slice(b"\r\n");
    out
}

/// A request head like `build_request_head`, with this `content-length`
/// (a `Content-Length` of the configured headers is left out).
fn build_head_with_length(
    config: &RequestConfig,
    authority: &str,
    path_query: &str,
    content_length: u64,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(512 + config.headers.len() * 48);
    out.extend_from_slice(config.method.as_str().as_bytes());
    out.extend_from_slice(b" ");
    out.extend_from_slice(path_query.as_bytes());
    out.extend_from_slice(b" HTTP/1.1\r\n");
    let mut has_host = false;
    for (name, value) in &config.headers {
        let n = name.as_str();
        if n.eq_ignore_ascii_case("content-length") {
            continue;
        }
        has_host |= n.eq_ignore_ascii_case("host");
        out.extend_from_slice(n.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    if !has_host {
        out.extend_from_slice(b"Host: ");
        out.extend_from_slice(authority.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"Content-Length: ");
    out.extend_from_slice(content_length.to_string().as_bytes());
    out.extend_from_slice(b"\r\n\r\n");
    out
}

fn parse_chunk_size(line: &[u8]) -> Result<usize, RequestError> {
    let size_part = line.split(|b| *b == b';').next().unwrap_or(&[]);
    let size_str = std::str::from_utf8(size_part)
        .map_err(|e| RequestError::http(format!("Invalid chunk size utf8: {e}")))?;
    usize::from_str_radix(size_str.trim(), 16)
        .map_err(|e| RequestError::http(format!("Invalid chunk size: {e}")))
}

fn contains_chunked_token(value: &[u8]) -> bool {
    // Case-insensitive token scan without temporary allocation.
    value.windows(7).any(|w| w.eq_ignore_ascii_case(b"chunked"))
}

/// Whether a comma-separated header value lists `token`, case ignored
/// (e.g. `Connection: keep-alive, Close`).
fn has_token(value: &[u8], token: &[u8]) -> bool {
    value
        .split(|b| *b == b',')
        .any(|part| part.trim_ascii().eq_ignore_ascii_case(token))
}

fn find_headers_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|pos| pos + 4)
}

fn find_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(2).position(|w| w == b"\r\n")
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
        _ => {
            let msg = e.to_string().to_lowercase();
            if msg.contains("tls") || msg.contains("certificate") || msg.contains("ssl") {
                RequestError::tls(e.to_string())
            } else {
                RequestError::http(e.to_string())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::has_token;

    #[test]
    fn connection_tokens() {
        assert!(has_token(b"close", b"close"));
        assert!(has_token(b"Close", b"close"));
        assert!(has_token(b"keep-alive, close", b"close"));
        assert!(has_token(b" upgrade ,CLOSE ", b"close"));
        assert!(!has_token(b"keep-alive", b"close"));
        assert!(!has_token(b"closed", b"close"));
        assert!(!has_token(b"", b"close"));
    }
}
