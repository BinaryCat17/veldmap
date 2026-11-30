//! Test-only networking utilities (`DecodeCompletionProbe` and loopback
//! [`MockHttpServer`] with both async and Tokio-free synchronous handlers).
//!
//! Enabled solely via `#[cfg(test)]` or the `test-support` feature (which
//! enables `tokio/io-util` and `tokio/net`); never compiled in production
//! library/binary builds.

use std::fmt::Write as _;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use veldmap_core::sync::CancelToken;

pub use crate::fetcher::test_support::{DecodeCompletionProbe, decode_completion_channel};

/// Parsed HTTP/1.1 request received by [`MockHttpServer`].
#[derive(Clone, Debug)]
pub struct MockHttpRequest {
    pub method: String,
    pub path_and_query: String,
    pub local_addr: SocketAddr,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl MockHttpRequest {
    /// Request target path without any `?query` suffix.
    pub fn path(&self) -> &str {
        self.path_and_query
            .split('?')
            .next()
            .unwrap_or(&self.path_and_query)
    }

    /// Optional `?query` substring (without the leading `?`).
    pub fn query(&self) -> Option<&str> {
        self.path_and_query.split_once('?').map(|(_, q)| q)
    }

    /// Base HTTP origin URL for this mock server (`http://127.0.0.1:<port>`).
    pub fn base_url(&self) -> String {
        format!("http://{}", self.local_addr)
    }

    /// Case-insensitive lookup of the first matching HTTP request header.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Raw request body bytes.
    pub fn body(&self) -> &[u8] {
        &self.body
    }

    /// Lossy UTF-8 decoding of the request body.
    pub fn body_string(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// HTTP/1.1 response returned by [`MockHttpServer::start_sync`] or written via
/// [`write_mock_response`].
#[derive(Clone, Debug)]
pub struct MockHttpResponse {
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl MockHttpResponse {
    /// Construct an HTTP/1.1 response with an explicit status code, reason
    /// phrase, and body payload.
    pub fn status(status: u16, reason: impl Into<String>, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            reason: reason.into(),
            headers: Vec::new(),
            body: body.into(),
        }
    }

    /// Construct a `200 OK` response.
    pub fn ok(body: impl Into<Vec<u8>>) -> Self {
        Self::status(200, "OK", body)
    }

    /// Construct a `200 OK` response with `Content-Type: application/json`.
    pub fn json(body: impl Into<Vec<u8>>) -> Self {
        Self::ok(body).with_header("Content-Type", "application/json")
    }

    /// Construct a `200 OK` response with `Content-Type: application/geo+json`.
    pub fn geo_json(body: impl Into<Vec<u8>>) -> Self {
        Self::ok(body).with_header("Content-Type", "application/geo+json")
    }

    /// Construct an empty `404 Not Found` response.
    pub fn not_found() -> Self {
        Self::status(404, "Not Found", Vec::new())
    }

    /// Construct a `401 Unauthorized` response.
    pub fn unauthorized(body: impl Into<Vec<u8>>) -> Self {
        Self::status(401, "Unauthorized", body)
    }

    /// Construct a `403 Forbidden` response.
    pub fn forbidden(body: impl Into<Vec<u8>>) -> Self {
        Self::status(403, "Forbidden", body)
    }

    /// Construct a `400 Bad Request` response.
    pub fn bad_request(body: impl Into<Vec<u8>>) -> Self {
        Self::status(400, "Bad Request", body)
    }

    /// Construct a `206 Partial Content` response with `Content-Range` and
    /// `Accept-Ranges: bytes` headers.
    pub fn partial_content(
        start: u64,
        end_incl: u64,
        total: u64,
        body: impl Into<Vec<u8>>,
    ) -> Self {
        Self::status(206, "Partial Content", body)
            .with_header("Content-Range", format!("bytes {start}-{end_incl}/{total}"))
            .with_header("Accept-Ranges", "bytes")
    }

    /// Append a response header.
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Append multiple response headers.
    pub fn with_headers<I, K, V>(mut self, headers: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        for (k, v) in headers {
            self.headers.push((k.into(), v.into()));
        }
        self
    }

    /// Return a canonical HTTP reason phrase for common status codes.
    pub fn reason_for_status(status: u16) -> &'static str {
        match status {
            200 => "OK",
            201 => "Created",
            204 => "No Content",
            206 => "Partial Content",
            301 => "Moved Permanently",
            302 => "Found",
            304 => "Not Modified",
            307 => "Temporary Redirect",
            308 => "Permanent Redirect",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            408 => "Request Timeout",
            412 => "Precondition Failed",
            416 => "Range Not Satisfiable",
            429 => "Too Many Requests",
            500 => "Internal Server Error",
            502 => "Bad Gateway",
            503 => "Service Unavailable",
            504 => "Gateway Timeout",
            _ => "Status",
        }
    }
}

/// Result of parsing an RFC 9110 `Range: bytes=...` header against a payload length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParsedByteRange {
    Satisfied { start: usize, end_incl: usize },
    Unsatisfiable,
    Invalid,
}

/// Parse a `Range: bytes=...` header supporting closed (`A-B`), open-ended (`A-`),
/// and suffix (`-N`) byte ranges.
pub fn parse_byte_range(range_header: &str, total_len: usize) -> ParsedByteRange {
    let Some((unit, spec)) = range_header.trim().split_once('=') else {
        return ParsedByteRange::Invalid;
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return ParsedByteRange::Invalid;
    }
    let spec = spec.trim();
    if spec.is_empty() || spec.contains(',') {
        return ParsedByteRange::Invalid;
    }
    let Some((start_raw, end_raw)) = spec.split_once('-') else {
        return ParsedByteRange::Invalid;
    };
    let start_str = start_raw.trim();
    let end_str = end_raw.trim();

    if start_str.is_empty() {
        let Ok(suffix_len) = end_str.parse::<usize>() else {
            return ParsedByteRange::Invalid;
        };
        if total_len == 0 || suffix_len == 0 {
            return ParsedByteRange::Unsatisfiable;
        }
        let start = total_len.saturating_sub(suffix_len);
        return ParsedByteRange::Satisfied {
            start,
            end_incl: total_len - 1,
        };
    }

    let Ok(start) = start_str.parse::<usize>() else {
        return ParsedByteRange::Invalid;
    };

    if end_str.is_empty() {
        if start >= total_len {
            return ParsedByteRange::Unsatisfiable;
        }
        return ParsedByteRange::Satisfied {
            start,
            end_incl: total_len - 1,
        };
    }

    let Ok(end) = end_str.parse::<usize>() else {
        return ParsedByteRange::Invalid;
    };
    if start > end {
        return ParsedByteRange::Invalid;
    }
    if start >= total_len {
        return ParsedByteRange::Unsatisfiable;
    }
    ParsedByteRange::Satisfied {
        start,
        end_incl: end.min(total_len - 1),
    }
}

/// Build a `206 Partial Content`, `416 Range Not Satisfiable`, `400 Bad Request`,
/// or `200 OK` (when `range_header` is `None`) response with `Accept-Ranges: bytes`
/// and optional verbatim `ETag` (e.g. `Some("\"v1\"")`).
pub fn serve_byte_range(
    data: &[u8],
    range_header: Option<&str>,
    etag: Option<&str>,
) -> MockHttpResponse {
    let attach_etag = |resp: MockHttpResponse| match etag {
        Some(tag) => resp.with_header("ETag", tag),
        None => resp,
    };

    let Some(hdr) = range_header else {
        let resp = MockHttpResponse::ok(data.to_vec()).with_header("Accept-Ranges", "bytes");
        return attach_etag(resp);
    };

    match parse_byte_range(hdr, data.len()) {
        ParsedByteRange::Satisfied { start, end_incl } => {
            let resp = MockHttpResponse::partial_content(
                start as u64,
                end_incl as u64,
                data.len() as u64,
                data[start..=end_incl].to_vec(),
            );
            attach_etag(resp)
        }
        ParsedByteRange::Unsatisfiable => {
            let resp = MockHttpResponse::status(416, "Range Not Satisfiable", Vec::new())
                .with_header("Content-Range", format!("bytes */{}", data.len()))
                .with_header("Accept-Ranges", "bytes");
            attach_etag(resp)
        }
        ParsedByteRange::Invalid => MockHttpResponse::bad_request(Vec::new()),
    }
}

/// Read full HTTP/1.1 request headers and any `Content-Length` body from `stream`,
/// returning `None` on EOF, I/O error, or `stop` cancellation.
pub async fn read_http_request(
    stream: &mut TcpStream,
    local_addr: SocketAddr,
    stop: &CancelToken,
) -> Option<MockHttpRequest> {
    const MAX_MOCK_REQUEST_BYTES: usize = 1024 * 1024;
    let mut buf = vec![0u8; 16 * 1024];
    let mut filled = 0usize;
    let mut header_end = None;
    let mut content_len = 0usize;

    loop {
        let n = tokio::select! {
            biased;
            _ = stop.cancelled() => return None,
            r = stream.read(&mut buf[filled..]) => match r {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            }
        };
        filled += n;
        if header_end.is_none()
            && let Some(pos) = buf[..filled].windows(4).position(|w| w == b"\r\n\r\n")
        {
            let head = String::from_utf8_lossy(&buf[..pos]);
            for line in head.lines().skip(1) {
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
            header_end = Some(pos + 4);
        }
        if let Some(he) = header_end {
            let needed = he.saturating_add(content_len);
            if filled >= needed {
                break;
            }
            if buf.len() < needed && needed <= MAX_MOCK_REQUEST_BYTES {
                buf.resize(needed, 0);
            }
        }
        if filled == buf.len() {
            break;
        }
    }

    if filled == 0 {
        return None;
    }

    let he = header_end.unwrap_or(filled);
    let head_str = String::from_utf8_lossy(&buf[..he]);
    let first_line = head_str.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_owned();
    let path_and_query = parts.next().unwrap_or("/").to_owned();
    let mut headers = Vec::new();
    for line in head_str.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
        }
    }
    let body_end = filled.min(he.saturating_add(content_len));
    let body = buf[he..body_end].to_vec();

    Some(MockHttpRequest {
        method,
        path_and_query,
        local_addr,
        headers,
        body,
    })
}

/// Write a `Connection: close` HTTP/1.1 response with an automatic `Content-Length` header.
pub async fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    extra_headers: &str,
    body: &[u8],
) {
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes()).await;
    if !body.is_empty() {
        let _ = stream.write_all(body).await;
    }
    let _ = stream.shutdown().await;
}

/// Write a [`MockHttpResponse`] as a `Connection: close` HTTP/1.1 response.
pub async fn write_mock_response(stream: &mut TcpStream, response: &MockHttpResponse) {
    let mut extra_headers = String::new();
    for (name, value) in &response.headers {
        if name.eq_ignore_ascii_case("content-length") || name.eq_ignore_ascii_case("connection") {
            continue;
        }
        let _ = write!(extra_headers, "{name}: {value}\r\n");
    }
    write_http_response(
        stream,
        response.status,
        &response.reason,
        &extra_headers,
        &response.body,
    )
    .await;
}

/// Loopback TCP HTTP/1.1 server running on a dedicated `current_thread` Tokio
/// runtime with deterministic [`CancelToken`] shutdown on drop.
pub struct MockHttpServer {
    addr: SocketAddr,
    shutdown: CancelToken,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockHttpServer {
    /// Start an async mock HTTP/1.1 server receiving `(MockHttpRequest, TcpStream, CancelToken)`.
    #[expect(clippy::expect_used, reason = "mock test server setup")]
    pub fn start<F, Fut>(handler: F) -> Self
    where
        F: Fn(MockHttpRequest, TcpStream, CancelToken) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let shutdown = CancelToken::new();
        let stop = shutdown.clone();
        let handler = Arc::new(handler);
        let (addr_tx, addr_rx) = mpsc::channel();

        let handle = thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("mock http server runtime");
            rt.block_on(async move {
                let listener = TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind loopback");
                let addr = listener.local_addr().expect("local_addr");
                let _ = addr_tx.send(addr);

                loop {
                    let accepted = tokio::select! {
                        biased;
                        _ = stop.cancelled() => break,
                        res = listener.accept() => res,
                    };
                    let Ok((mut stream, _)) = accepted else {
                        break;
                    };
                    let handler_conn = Arc::clone(&handler);
                    let stop_conn = stop.clone();
                    tokio::spawn(async move {
                        let Some(req) = read_http_request(&mut stream, addr, &stop_conn).await
                        else {
                            return;
                        };
                        handler_conn(req, stream, stop_conn).await;
                    });
                }
            });
            rt.shutdown_timeout(Duration::from_secs(2));
        });

        let addr = addr_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("mock http server addr");
        Self {
            addr,
            shutdown,
            handle: Some(handle),
        }
    }

    /// Start a synchronous mock HTTP/1.1 server (no `tokio` types exposed to callers)
    /// executing `handler` on Tokio's blocking pool (`tokio::task::spawn_blocking`).
    /// Returning `None` closes the connection without writing a response.
    pub fn start_sync<F>(handler: F) -> Self
    where
        F: Fn(MockHttpRequest, &CancelToken) -> Option<MockHttpResponse> + Send + Sync + 'static,
    {
        let handler = Arc::new(handler);
        Self::start(move |req, mut stream, stop| {
            let handler = Arc::clone(&handler);
            async move {
                let stop_blocking = stop.clone();
                let maybe_resp = tokio::select! {
                    biased;
                    _ = stop.cancelled() => return,
                    res = tokio::task::spawn_blocking(move || handler(req, &stop_blocking)) => {
                        res.ok().flatten()
                    }
                };
                if let Some(resp) = maybe_resp {
                    write_mock_response(&mut stream, &resp).await;
                }
            }
        })
    }

    /// Bound loopback socket address (`127.0.0.1:<port>`).
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Base HTTP origin URL for this server (`http://127.0.0.1:<port>`).
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Full HTTP URL for `path` on this server (normalizing a leading `/`).
    pub fn url(&self, path: &str) -> String {
        if path.starts_with('/') {
            format!("http://{}{}", self.addr, path)
        } else {
            format!("http://{}/{}", self.addr, path)
        }
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.shutdown.cancel();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    use super::*;

    #[test]
    fn parse_byte_range_handles_closed_open_suffix_zero_oob_and_invalid() {
        assert_eq!(
            parse_byte_range("bytes=0-9", 100),
            ParsedByteRange::Satisfied {
                start: 0,
                end_incl: 9
            }
        );
        assert_eq!(
            parse_byte_range("bytes=90-999", 100),
            ParsedByteRange::Satisfied {
                start: 90,
                end_incl: 99
            }
        );
        assert_eq!(
            parse_byte_range("bytes=50-", 100),
            ParsedByteRange::Satisfied {
                start: 50,
                end_incl: 99
            }
        );
        assert_eq!(
            parse_byte_range("bytes=-16", 100),
            ParsedByteRange::Satisfied {
                start: 84,
                end_incl: 99
            }
        );
        assert_eq!(
            parse_byte_range("bytes=-500", 100),
            ParsedByteRange::Satisfied {
                start: 0,
                end_incl: 99
            }
        );

        assert_eq!(
            parse_byte_range("bytes=0-0", 0),
            ParsedByteRange::Unsatisfiable
        );
        assert_eq!(
            parse_byte_range("bytes=-10", 0),
            ParsedByteRange::Unsatisfiable
        );
        assert_eq!(
            parse_byte_range("bytes=-0", 100),
            ParsedByteRange::Unsatisfiable
        );
        assert_eq!(
            parse_byte_range("bytes=100-110", 100),
            ParsedByteRange::Unsatisfiable
        );
        assert_eq!(
            parse_byte_range("bytes=100-", 100),
            ParsedByteRange::Unsatisfiable
        );

        assert_eq!(parse_byte_range("items=0-5", 100), ParsedByteRange::Invalid);
        assert_eq!(
            parse_byte_range("bytes=10-5", 100),
            ParsedByteRange::Invalid
        );
        assert_eq!(
            parse_byte_range("bytes=0-1,2-3", 100),
            ParsedByteRange::Invalid
        );
        assert_eq!(
            parse_byte_range("bytes=abc-def", 100),
            ParsedByteRange::Invalid
        );
        assert_eq!(parse_byte_range("bad", 100), ParsedByteRange::Invalid);
    }

    #[test]
    fn serve_byte_range_builds_200_206_416_and_400_with_etag() {
        let data = b"0123456789";

        let r200 = serve_byte_range(data, None, Some("\"v1\""));
        assert_eq!(r200.status, 200);
        assert_eq!(r200.body, data);
        assert!(
            r200.headers
                .iter()
                .any(|(k, v)| k == "ETag" && v == "\"v1\"")
        );
        assert!(
            r200.headers
                .iter()
                .any(|(k, v)| k == "Accept-Ranges" && v == "bytes")
        );

        let r206 = serve_byte_range(data, Some("bytes=2-5"), Some("\"v1\""));
        assert_eq!(r206.status, 206);
        assert_eq!(r206.body, b"2345");
        assert!(
            r206.headers
                .iter()
                .any(|(k, v)| k == "Content-Range" && v == "bytes 2-5/10")
        );

        let r416 = serve_byte_range(b"", Some("bytes=0-10"), Some("\"empty\""));
        assert_eq!(r416.status, 416);
        assert!(
            r416.headers
                .iter()
                .any(|(k, v)| k == "Content-Range" && v == "bytes */0")
        );
        assert!(
            r416.headers
                .iter()
                .any(|(k, v)| k == "ETag" && v == "\"empty\"")
        );

        let r400 = serve_byte_range(data, Some("bytes=9-1"), None);
        assert_eq!(r400.status, 400);
    }

    #[test]
    fn mock_http_request_accessors_and_server_urls_work() {
        let addr: SocketAddr = "127.0.0.1:43210".parse().expect("valid addr");
        let req = MockHttpRequest {
            method: "GET".to_owned(),
            path_and_query: "/stac/items?sig=tok&foo=bar".to_owned(),
            local_addr: addr,
            headers: vec![("x-api-key".to_owned(), "secret".to_owned())],
            body: b"hello".to_vec(),
        };
        assert_eq!(req.path(), "/stac/items");
        assert_eq!(req.query(), Some("sig=tok&foo=bar"));
        assert_eq!(req.base_url(), "http://127.0.0.1:43210");
        assert_eq!(req.header("X-Api-Key"), Some("secret"));
        assert_eq!(req.body(), b"hello");
        assert_eq!(req.body_string(), "hello");

        let srv = MockHttpServer::start_sync(|_, _| Some(MockHttpResponse::ok(Vec::new())));
        assert_eq!(srv.base_url(), format!("http://{}", srv.addr()));
        assert_eq!(srv.url("/a/b"), format!("http://{}/a/b", srv.addr()));
        assert_eq!(srv.url("a/b"), format!("http://{}/a/b", srv.addr()));
    }

    #[test]
    fn start_sync_wakes_and_drops_promptly_when_handler_polls_stop_token() {
        let entered = Arc::new(AtomicBool::new(false));
        let entered_srv = Arc::clone(&entered);

        let srv = MockHttpServer::start_sync(move |_req, stop| {
            entered_srv.store(true, Ordering::Release);
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline && !stop.is_cancelled() {
                thread::sleep(Duration::from_millis(10));
            }
            None
        });

        let addr = srv.addr();
        let req_thread = thread::spawn(move || {
            let mut stream = std::net::TcpStream::connect(addr).expect("connect mock server");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            stream
                .write_all(b"GET /slow HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .expect("write HTTP request");
            let mut buf = [0u8; 64];
            let _ = stream.read(&mut buf);
        });

        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while !entered.load(Ordering::Acquire) && Instant::now() < wait_deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(entered.load(Ordering::Acquire), "sync handler must start");

        let drop_start = Instant::now();
        drop(srv);
        assert!(
            drop_start.elapsed() < Duration::from_secs(1),
            "MockHttpServer::start_sync drop took too long: {:?}",
            drop_start.elapsed()
        );
        let _ = req_thread.join();
    }
}
