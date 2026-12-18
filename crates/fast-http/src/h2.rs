//! HTTP/2 (`h2` over TLS ALPN and cleartext `h2c` prior-knowledge) server running on the
//! share-nothing per-core `LocalSet` alongside the direct HTTP/1.1 engine.

use std::cell::Cell;
use std::convert::Infallible;
use std::future::Future;
use std::io::Write as _;
use std::net::SocketAddr;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http::header::{HeaderName, HeaderValue};
use http::{Request, Response, StatusCode};
use http_body_util::BodyExt as _;
use hyper::body::{Body, Frame, Incoming};
use hyper::server::conn::http2;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::mpsc;

use crate::http1::{DispatchOutcome, WorkerState, dispatch_http_request_outcome};
use crate::pool::RequestSlice;
use crate::wasip3::BodyEvent;

/// 24-byte HTTP/2 client connection preface (RFC 9113 §3.4).
pub(crate) const H2_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// Maximum HTTP/2 request body size per stream and aggregate across all in-flight streams on one
/// connection (matches HTTP/1.1 `MAX_BODY_BYTES`).
const MAX_H2_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Maximum idle wait for the next HTTP/2 request body frame before returning 408 Request Timeout.
const H2_BODY_FRAME_TIMEOUT: Duration = Duration::from_secs(30);

/// RAII guard tracking a single stream's bytes against the per-connection upload budget.
struct ConnBodyBudgetGuard {
    shared: Rc<Cell<usize>>,
    reserved: usize,
}

impl ConnBodyBudgetGuard {
    fn new(shared: Rc<Cell<usize>>) -> Self {
        Self {
            shared,
            reserved: 0,
        }
    }

    fn try_reserve(&mut self, len: usize) -> bool {
        let cur = self.shared.get();
        let Some(next) = cur.checked_add(len) else {
            return false;
        };
        if next > MAX_H2_BODY_BYTES {
            return false;
        }
        self.shared.set(next);
        self.reserved += len;
        true
    }
}

impl Drop for ConnBodyBudgetGuard {
    fn drop(&mut self) {
        self.shared
            .set(self.shared.get().saturating_sub(self.reserved));
    }
}

/// Replays an already-buffered prefix (e.g. detected `h2c` preface) before reading from `inner`.
pub(crate) struct PrefixedIo<S> {
    prefix: Vec<u8>,
    pos: usize,
    inner: S,
}

impl<S> PrefixedIo<S> {
    pub(crate) fn new(prefix: Vec<u8>, inner: S) -> Self {
        Self {
            prefix,
            pos: 0,
            inner,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedIo<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.pos < self.prefix.len() {
            let rem = &self.prefix[self.pos..];
            let n = rem.len().min(buf.remaining());
            buf.put_slice(&rem[..n]);
            self.pos += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedIo<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Single-threaded `LocalSet` executor for `hyper::server::conn::http2`.
#[derive(Clone, Copy)]
struct LocalExec;

impl<F> hyper::rt::Executor<F> for LocalExec
where
    F: Future + 'static,
    F::Output: 'static,
{
    fn execute(&self, fut: F) {
        tokio::task::spawn_local(fut);
    }
}

/// HTTP/2 response body supporting both zero-overhead buffered responses and incremental streaming.
pub(crate) enum H2Body {
    Buffered(Option<Bytes>),
    Streaming(mpsc::Receiver<BodyEvent>),
}

impl Body for H2Body {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match &mut *self {
            H2Body::Buffered(slot) => match slot.take() {
                Some(b) if !b.is_empty() => Poll::Ready(Some(Ok(Frame::data(b)))),
                _ => Poll::Ready(None),
            },
            H2Body::Streaming(rx) => match rx.poll_recv(cx) {
                Poll::Ready(Some(BodyEvent::Data(chunk))) => {
                    Poll::Ready(Some(Ok(Frame::data(chunk))))
                }
                Poll::Ready(Some(BodyEvent::End)) => Poll::Ready(None),
                // The body failed part-way: an error here resets the stream instead of
                // ending it cleanly.
                Poll::Ready(None) => Poll::Ready(Some(Err(std::io::Error::other(
                    "response body ended before it was complete",
                )))),
                Poll::Pending => Poll::Pending,
            },
        }
    }
}

/// Serves an HTTP/2 connection (`h2` over TLS ALPN or `h2c` prior knowledge) on the current worker.
pub(crate) async fn serve_h2<S>(
    stream: S,
    client_addr: SocketAddr,
    is_tls: bool,
    state: Rc<WorkerState>,
) where
    S: AsyncRead + AsyncWrite + Unpin + 'static,
{
    let io = TokioIo::new(stream);
    let conn_body_budget = Rc::new(Cell::new(0usize));
    let svc = service_fn(move |req: Request<Incoming>| {
        let state = Rc::clone(&state);
        let budget = Rc::clone(&conn_body_budget);
        async move {
            Ok::<_, Infallible>(handle_h2_request(req, client_addr, is_tls, state, budget).await)
        }
    });

    let mut builder = http2::Builder::new(LocalExec);
    builder
        .adaptive_window(true)
        .max_concurrent_streams(64)
        .max_header_list_size(64 * 1024);

    if let Err(err) = builder.serve_connection(io, svc).await {
        tracing::debug!(?err, "http2 connection closed");
    }
}

async fn handle_h2_request(
    req: Request<Incoming>,
    client_addr: SocketAddr,
    is_tls: bool,
    state: Rc<WorkerState>,
    conn_body_budget: Rc<Cell<usize>>,
) -> Response<H2Body> {
    let (parts, mut body) = req.into_parts();

    // Collect request body with a shared per-connection 16 MiB cap and per-frame read timeout.
    let mut body_bytes = Vec::new();
    let mut budget_guard = ConnBodyBudgetGuard::new(conn_body_budget);
    loop {
        let next_frame = match tokio::time::timeout(H2_BODY_FRAME_TIMEOUT, body.frame()).await {
            Ok(Some(frame_res)) => frame_res,
            Ok(None) => break,
            Err(_) => {
                return Response::builder()
                    .status(StatusCode::REQUEST_TIMEOUT)
                    .body(H2Body::Buffered(Some(Bytes::from_static(
                        b"Request Timeout",
                    ))))
                    .unwrap();
            }
        };
        match next_frame {
            Ok(frame) => {
                if let Some(data) = frame.data_ref() {
                    if body_bytes.len().saturating_add(data.len()) > MAX_H2_BODY_BYTES
                        || !budget_guard.try_reserve(data.len())
                    {
                        return Response::builder()
                            .status(StatusCode::PAYLOAD_TOO_LARGE)
                            .body(H2Body::Buffered(Some(Bytes::from_static(
                                b"Payload Too Large",
                            ))))
                            .unwrap();
                    }
                    body_bytes.extend_from_slice(data);
                }
            }
            Err(_) => {
                return Response::builder()
                    .status(StatusCode::BAD_REQUEST)
                    .body(H2Body::Buffered(Some(Bytes::from_static(b"Bad Request"))))
                    .unwrap();
            }
        }
    }

    // Serialize HTTP/2 headers + :authority into the canonical raw header block expected by
    // the fast-http dispatchers.
    let mut raw_headers = Vec::with_capacity(256);
    let mut has_host = false;
    for (name, val) in &parts.headers {
        if name.as_str().eq_ignore_ascii_case("host") {
            has_host = true;
        }
        raw_headers.extend_from_slice(name.as_str().as_bytes());
        raw_headers.extend_from_slice(b": ");
        raw_headers.extend_from_slice(val.as_bytes());
        raw_headers.extend_from_slice(b"\r\n");
    }
    if !has_host && let Some(auth) = parts.uri.authority() {
        let _ = write!(raw_headers, "host: {}\r\n", auth.as_str());
    }

    let method = parts.method.as_str().as_bytes();
    let target = parts
        .uri
        .path_and_query()
        .map(|pq| pq.as_str().as_bytes())
        .unwrap_or(b"/");

    let slice = RequestSlice {
        method,
        target,
        raw_headers: &raw_headers,
        body: &body_bytes,
    };

    let mut wbuf = Vec::with_capacity(4096);
    match dispatch_http_request_outcome(&state, slice, client_addr, is_tls, &mut wbuf).await {
        DispatchOutcome::Buffered => http1_wire_to_h2_response(&wbuf),
        DispatchOutcome::Streaming {
            status,
            headers,
            rx,
        } => {
            let mut builder = Response::builder().status(status);
            for (k, v) in headers {
                if is_h2_forbidden_header(&k) {
                    continue;
                }
                if let (Ok(hn), Ok(hv)) = (
                    HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_bytes(&v),
                ) {
                    builder = builder.header(hn, hv);
                }
            }
            builder.body(H2Body::Streaming(rx)).unwrap_or_else(|_| {
                Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .body(H2Body::Buffered(None))
                    .unwrap()
            })
        }
    }
}

/// Converts a formatted HTTP/1.1 wire response buffer into an `http::Response<H2Body>`,
/// stripping HTTP/1.1 connection-specific headers forbidden in HTTP/2 (RFC 9113 §8.2.2).
fn http1_wire_to_h2_response(wire: &[u8]) -> Response<H2Body> {
    let Some(head_end) = memchr::memmem::find(wire, b"\r\n\r\n") else {
        return Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(H2Body::Buffered(None))
            .unwrap();
    };
    let head = &wire[..head_end];
    let body = Bytes::copy_from_slice(&wire[head_end + 4..]);

    let status_end = memchr::memmem::find(head, b"\r\n").unwrap_or(head.len());
    let status_line = &head[..status_end];
    let status_code = memchr::memchr(b' ', status_line)
        .and_then(|sp| std::str::from_utf8(&status_line[sp + 1..]).ok())
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|code| code.parse::<u16>().ok())
        .and_then(|code| StatusCode::from_u16(code).ok())
        .unwrap_or(StatusCode::OK);

    let mut builder = Response::builder().status(status_code);
    if status_end + 2 <= head.len() {
        let mut cursor = status_end + 2;
        while cursor < head.len() {
            let rem = &head[cursor..];
            let line_len = memchr::memmem::find(rem, b"\r\n").unwrap_or(rem.len());
            let line = &rem[..line_len];
            cursor += line_len + 2;
            let Some(colon) = memchr::memchr(b':', line) else {
                continue;
            };
            let name = line[..colon].trim_ascii();
            let val = line[colon + 1..].trim_ascii();
            if let Ok(name_str) = std::str::from_utf8(name)
                && is_h2_forbidden_header(name_str)
            {
                continue;
            }
            if let (Ok(hn), Ok(hv)) = (HeaderName::from_bytes(name), HeaderValue::from_bytes(val)) {
                builder = builder.header(hn, hv);
            }
        }
    }

    builder
        .body(H2Body::Buffered(Some(body)))
        .unwrap_or_else(|_| {
            Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(H2Body::Buffered(None))
                .unwrap()
        })
}

#[inline]
fn is_h2_forbidden_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("connection")
        || name.eq_ignore_ascii_case("keep-alive")
        || name.eq_ignore_ascii_case("proxy-connection")
        || name.eq_ignore_ascii_case("transfer-encoding")
        || name.eq_ignore_ascii_case("upgrade")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_http1_wire_to_h2_and_strips_hop_by_hop_headers() {
        let wire = b"HTTP/1.1 201 Created\r\ncontent-type: text/plain\r\nconnection: keep-alive\r\ntransfer-encoding: chunked\r\nx-custom: ok\r\n\r\nhello h2";
        let resp = http1_wire_to_h2_response(wire);
        assert_eq!(resp.status(), StatusCode::CREATED);
        assert_eq!(resp.headers().get("content-type").unwrap(), "text/plain");
        assert_eq!(resp.headers().get("x-custom").unwrap(), "ok");
        assert!(resp.headers().get("connection").is_none());
        assert!(resp.headers().get("transfer-encoding").is_none());
    }
}
