//! Share-nothing per-core `SO_REUSEPORT` HTTP/1.1 keep-alive server with zero-copy framing
//! and `try_read` / `try_write` fast-path bypass.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::Write;
use std::net::SocketAddr;
use std::pin::pin;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use socket2::{Domain, Protocol, Socket, Type};
use spin_http_routes::{Router, TriggerLookupKey};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;

use crate::compress;
use crate::h2;
use crate::imports::{SpinRouteMeta, reason};
use crate::mailbox::{push_status_line, write_simple_error};
use crate::pool::{CompiledComponent, GuestInstance, RequestSlice, WorkerPool, execute_request};
use crate::wasip3::{P3ExecResult, P3WorkerPool, WasiP3Compiled, execute_wasip3};

/// Result of dispatching one HTTP request: either buffered in `wbuf` or streaming chunks.
pub(crate) enum DispatchOutcome {
    Buffered,
    Streaming {
        status: u16,
        headers: Vec<(String, Vec<u8>)>,
        rx: mpsc::Receiver<Bytes>,
    },
}

/// A compiled component entry for the fast HTTP engine (core WASIp2/mailbox or WASIp3).
pub enum CompiledEntry {
    Core(Arc<CompiledComponent>),
    WasiP3(Arc<WasiP3Compiled>),
}

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Pre-formatted in-RAM static response (for Spin `static_response` triggers).
#[derive(Clone, Debug)]
pub struct PreformattedStaticResponse {
    pub wire: Vec<u8>,
}

impl PreformattedStaticResponse {
    pub fn from_parts(status: u16, headers: &[(String, String)], body: Option<&[u8]>) -> Self {
        let body = body.unwrap_or(&[]);
        let mut wire = Vec::with_capacity(128 + body.len());
        let _ = write!(wire, "HTTP/1.1 {status} {}\r\n", reason(status));
        for (k, v) in headers {
            if k.eq_ignore_ascii_case("content-length")
                || k.eq_ignore_ascii_case("transfer-encoding")
            {
                continue;
            }
            let _ = write!(wire, "{k}: {v}\r\n");
        }
        let _ = write!(wire, "content-length: {}\r\n\r\n", body.len());
        wire.extend_from_slice(body);
        Self { wire }
    }
}

/// Shared immutable routing & component table cloned into every worker thread.
pub struct SharedApp {
    pub router: Router,
    /// When there is a single catch-all `/...` component route, skip `routefinder` on the hot path.
    pub single_catchall: Option<(String, SpinRouteMeta)>,
    pub components: HashMap<String, CompiledEntry>,
    pub static_responses: HashMap<TriggerLookupKey, PreformattedStaticResponse>,
    pub app_info_json: Vec<u8>,
    pub tls_acceptor: Option<TlsAcceptor>,
}

/// Per-worker thread-local pool map (`!Send`, zero locking).
pub(crate) struct WorkerState {
    shared: Arc<SharedApp>,
    pools: HashMap<String, Rc<RefCell<WorkerPool>>>,
    p3_pools: HashMap<String, Rc<RefCell<P3WorkerPool>>>,
    single_pool: Option<Rc<RefCell<WorkerPool>>>,
    single_p3_pool: Option<Rc<RefCell<P3WorkerPool>>>,
    /// Single-core hot instance for sync `single_catchall` apps: zero pop/push, 100% L1/L2 cache hit.
    hot_single: RefCell<Option<GuestInstance>>,
    /// Coarse monotonic seconds counter ticked once per second on this worker (avoids per-request timer wheel ops).
    coarse_secs: Cell<u64>,
    /// Opt-in gzip compression (`SPIN_FAST_HTTP_COMPRESS=1`).
    compress_enabled: bool,
}

impl WorkerState {
    fn new(shared: Arc<SharedApp>) -> Self {
        let mut pools = HashMap::new();
        let mut p3_pools = HashMap::new();
        for (id, entry) in &shared.components {
            match entry {
                CompiledEntry::Core(comp) => {
                    pools.insert(
                        id.clone(),
                        Rc::new(RefCell::new(WorkerPool::new(Arc::clone(comp)))),
                    );
                }
                CompiledEntry::WasiP3(comp) => {
                    p3_pools.insert(
                        id.clone(),
                        Rc::new(RefCell::new(P3WorkerPool::new(Arc::clone(comp)))),
                    );
                }
            }
        }
        let single_pool = shared
            .single_catchall
            .as_ref()
            .and_then(|(id, _)| pools.get(id).cloned());
        let single_p3_pool = shared
            .single_catchall
            .as_ref()
            .and_then(|(id, _)| p3_pools.get(id).cloned());
        let compress_enabled = std::env::var("SPIN_FAST_HTTP_COMPRESS")
            .ok()
            .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes"));
        Self {
            shared,
            pools,
            p3_pools,
            single_pool,
            single_p3_pool,
            hot_single: RefCell::new(None),
            coarse_secs: Cell::new(0),
            compress_enabled,
        }
    }

    async fn prewarm(&self) {
        if let Some((comp_id, _)) = &self.shared.single_catchall
            && let CompiledEntry::Core(compiled) = &self.shared.components[comp_id]
            && !compiled.needs_async
            && let Ok(inst) = WorkerPool::instantiate_from(compiled).await
        {
            *self.hot_single.borrow_mut() = Some(inst);
            return;
        }
        for (id, pool) in &self.pools {
            if let CompiledEntry::Core(compiled) = &self.shared.components[id] {
                for _ in 0..2 {
                    if let Ok(inst) = WorkerPool::instantiate_from(compiled).await {
                        pool.borrow_mut().checkin(inst);
                    }
                }
            }
        }
        for (id, pool) in &self.p3_pools {
            if let CompiledEntry::WasiP3(compiled) = &self.shared.components[id] {
                let worker_http = pool.borrow().worker_outbound_http();
                let worker_redis = pool.borrow().worker_outbound_redis();
                for _ in 0..2 {
                    if let Ok(inst) = P3WorkerPool::instantiate_from(
                        compiled,
                        worker_http.as_ref(),
                        worker_redis.as_ref(),
                    )
                    .await
                    {
                        pool.borrow_mut().checkin(inst);
                    }
                }
            }
        }
    }
}

/// Binds the initial `SO_REUSEPORT` listener, verifying first that no other process
/// already owns `addr` so two independent Spin apps never silently share one port.
pub fn bind_first_reuseport(addr: SocketAddr) -> Result<std::net::TcpListener> {
    if addr.port() != 0 {
        let domain = if addr.is_ipv4() {
            Domain::IPV4
        } else {
            Domain::IPV6
        };
        let probe = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
        probe.set_reuse_address(true)?;
        probe
            .bind(&addr.into())
            .with_context(|| format!("failed to bind {addr}"))?;
        drop(probe);
    }
    bind_reuseport(addr)
}

/// Binds a `SO_REUSEPORT` TCP listener on `addr` (or standard bind if port == 0).
pub fn bind_reuseport(addr: SocketAddr) -> Result<std::net::TcpListener> {
    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let sock = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    sock.set_reuse_address(true)?;
    #[cfg(unix)]
    sock.set_reuse_port(true)?;
    sock.set_nonblocking(true)?;
    sock.bind(&addr.into())
        .with_context(|| format!("failed to bind {addr}"))?;
    sock.listen(4096)?;
    Ok(sock.into())
}

/// Spawns `threads` share-nothing single-threaded Tokio workers with `SO_REUSEPORT`
/// starting from an already-bound first listener, exiting cleanly when `shutdown` signals.
pub fn run_workers_with_first_and_shutdown(
    first_listener: std::net::TcpListener,
    threads: usize,
    shared: Arc<SharedApp>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let threads = threads.max(1);
    let actual_addr = first_listener.local_addr()?;

    let mut handles = Vec::with_capacity(threads);
    for idx in 0..threads {
        let std_listener = if idx == 0 {
            first_listener.try_clone()?
        } else {
            bind_reuseport(actual_addr)?
        };
        let shared = Arc::clone(&shared);
        let shutdown = shutdown.clone();
        let h = std::thread::Builder::new()
            .name(format!("spin-fast-w{idx}"))
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .event_interval(31)
                    .max_io_events_per_tick(256)
                    .build()
                    .expect("failed to build worker Tokio runtime");
                let local = tokio::task::LocalSet::new();
                rt.block_on(local.run_until(async move {
                    let listener = TcpListener::from_std(std_listener)
                        .expect("failed to convert std TcpListener");
                    let state = Rc::new(WorkerState::new(shared));
                    state.prewarm().await;
                    // Single 1-second coarse clock task per worker so keep-alive connections
                    // never thrash Tokio's timer wheel on every request.
                    let tick_state = Rc::clone(&state);
                    tokio::task::spawn_local(async move {
                        let mut interval = tokio::time::interval(Duration::from_secs(1));
                        loop {
                            interval.tick().await;
                            tick_state
                                .coarse_secs
                                .set(tick_state.coarse_secs.get().wrapping_add(1));
                        }
                    });
                    accept_loop(listener, state, shutdown).await;
                }));
            })
            .context("failed to spawn worker thread")?;
        handles.push(h);
    }

    for h in handles {
        let _ = h.join();
    }
    Ok(())
}

/// Spawns `threads` share-nothing single-threaded Tokio workers with `SO_REUSEPORT`
/// starting from an already-bound first listener.
pub fn run_workers_with_first(
    first_listener: std::net::TcpListener,
    threads: usize,
    shared: Arc<SharedApp>,
) -> Result<()> {
    let (_tx, rx) = tokio::sync::watch::channel(false);
    run_workers_with_first_and_shutdown(first_listener, threads, shared, rx)
}

/// Spawns `threads` share-nothing single-threaded Tokio workers with `SO_REUSEPORT`.
pub fn run_workers(listen_addr: SocketAddr, threads: usize, shared: Arc<SharedApp>) -> Result<()> {
    let first_listener = bind_first_reuseport(listen_addr)?;
    run_workers_with_first(first_listener, threads, shared)
}

async fn accept_loop(
    listener: TcpListener,
    state: Rc<WorkerState>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        if *shutdown.borrow() {
            break;
        }
        let (stream, client_addr) = tokio::select! {
            biased;
            res = shutdown.changed() => {
                if res.is_err() || *shutdown.borrow() {
                    break;
                }
                continue;
            }
            accepted = listener.accept() => match accepted {
                Ok(pair) => pair,
                Err(err) => {
                    tracing::debug!(?err, "accept error");
                    continue;
                }
            },
        };
        let _ = stream.set_nodelay(true);
        let state = Rc::clone(&state);
        tokio::task::spawn_local(async move {
            if let Some(acceptor) = state.shared.tls_acceptor.clone() {
                if let Ok(Ok(tls_stream)) =
                    tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream)).await
                {
                    if tls_stream.get_ref().1.alpn_protocol() == Some(b"h2") {
                        h2::serve_h2(tls_stream, client_addr, true, state).await;
                    } else {
                        serve_generic_conn(tls_stream, client_addr, true, state).await;
                    }
                }
            } else {
                serve_tcp_conn(stream, client_addr, state).await;
            }
        });
    }
}

struct ParsedHead {
    method_end: usize,
    target_start: usize,
    target_end: usize,
    headers_start: usize,
    headers_end: usize,
    body_start: usize,
    content_length: usize,
    chunked: bool,
    keep_alive: bool,
    expect_continue: bool,
}

/// Zero-allocation HTTP/1.1 request head parser.
#[inline]
fn parse_head(buf: &[u8]) -> Result<Option<ParsedHead>, u16> {
    let Some(header_end_rel) = find_crlfcrlf(buf) else {
        if buf.len() > MAX_HEADER_BYTES {
            return Err(431);
        }
        return Ok(None);
    };
    let head = &buf[..header_end_rel];
    let body_start = header_end_rel + 4;

    let Some(line_end) = find_crlf(head) else {
        return Err(400);
    };
    let req_line = &head[..line_end];
    let Some(sp1) = memchr::memchr(b' ', req_line) else {
        return Err(400);
    };
    let rest1 = &req_line[sp1 + 1..];
    let Some(sp2_rel) = memchr::memchr(b' ', rest1) else {
        return Err(400);
    };
    let target_start = sp1 + 1;
    let target_end = target_start + sp2_rel;
    let version = &rest1[sp2_rel + 1..];
    let mut keep_alive = version == b"HTTP/1.1";

    let headers_start = line_end + 2;
    let headers_end = header_end_rel;
    let mut content_length: Option<usize> = None;
    let mut has_transfer_encoding = false;
    let mut chunked = false;
    let mut expect_continue = false;

    let mut cursor = headers_start;
    while cursor < headers_end {
        let rem = &head[cursor..headers_end];
        let next = find_crlf(rem).unwrap_or(rem.len());
        let line = &rem[..next];
        cursor += next + 2;
        if line.is_empty() {
            continue;
        }
        // Fast-skip headers that don't start with 'c'/'C', 't'/'T', or 'e'/'E'
        let first = line[0] | 0x20;
        if first != b'c' && first != b't' && first != b'e' {
            continue;
        }
        let Some(colon) = memchr::memchr(b':', line) else {
            return Err(400);
        };
        let name = &line[..colon];
        let val = line[colon + 1..].trim_ascii();
        if name.eq_ignore_ascii_case(b"content-length") {
            let Ok(s) = std::str::from_utf8(val) else {
                return Err(400);
            };
            // Reject non-ASCII-digit characters (e.g. "+10", spaces, comma-separated conflicting values)
            if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                return Err(400);
            }
            let Ok(n) = s.parse::<usize>() else {
                return Err(400);
            };
            if n > MAX_BODY_BYTES {
                return Err(413);
            }
            if let Some(prev) = content_length
                && prev != n
            {
                return Err(400);
            }
            content_length = Some(n);
        } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
            has_transfer_encoding = true;
            if val.eq_ignore_ascii_case(b"chunked") {
                chunked = true;
            } else {
                return Err(400);
            }
        } else if name.eq_ignore_ascii_case(b"connection") {
            if val.eq_ignore_ascii_case(b"close") {
                keep_alive = false;
            } else if val.eq_ignore_ascii_case(b"keep-alive") {
                keep_alive = true;
            }
        } else if name.eq_ignore_ascii_case(b"expect") {
            if val.eq_ignore_ascii_case(b"100-continue") {
                expect_continue = true;
            } else {
                return Err(417);
            }
        }
    }

    // RFC 9112 §6.3: reject messages containing both Transfer-Encoding and Content-Length.
    if has_transfer_encoding && content_length.is_some() {
        return Err(400);
    }

    Ok(Some(ParsedHead {
        method_end: sp1,
        target_start,
        target_end,
        headers_start,
        headers_end,
        body_start,
        content_length: content_length.unwrap_or(0),
        chunked,
        keep_alive,
        expect_continue,
    }))
}

#[inline]
fn find_crlf(buf: &[u8]) -> Option<usize> {
    let mut pos = 0;
    while let Some(i) = memchr::memchr(b'\n', &buf[pos..]) {
        let idx = pos + i;
        if idx > 0 && buf[idx - 1] == b'\r' {
            return Some(idx - 1);
        }
        pos = idx + 1;
    }
    None
}

#[inline]
fn find_crlfcrlf(buf: &[u8]) -> Option<usize> {
    memchr::memmem::find(buf, b"\r\n\r\n")
}

/// Fast plain-TCP connection loop using `try_read_buf` / `try_write` bypasses (zero extra copies)
/// and a single reusable per-connection idle timer (zero per-request timer-wheel thrash).
async fn serve_tcp_conn(mut stream: TcpStream, client_addr: SocketAddr, state: Rc<WorkerState>) {
    let mut rbuf = Vec::<u8>::with_capacity(16 * 1024);
    let mut wbuf = Vec::<u8>::with_capacity(16 * 1024);
    let mut coalesce_buf = Vec::<u8>::new();
    let mut idle_sleep = pin!(tokio::time::sleep(IDLE_TIMEOUT));
    let mut last_timer_reset = state.coarse_secs.get();
    let mut first_request = true;

    loop {
        // Parse request head
        let head = loop {
            if first_request && !rbuf.is_empty() && rbuf[0] == b'P' {
                let cmp_len = rbuf.len().min(h2::H2_PREFACE.len());
                if rbuf[..cmp_len] == h2::H2_PREFACE[..cmp_len] {
                    if rbuf.len() >= h2::H2_PREFACE.len() {
                        h2::serve_h2(h2::PrefixedIo::new(rbuf, stream), client_addr, false, state)
                            .await;
                        return;
                    }
                    // Wait for the rest of the 24-byte h2c preface before deciding.
                    match tokio::time::timeout(READ_TIMEOUT, stream.read_buf(&mut rbuf)).await {
                        Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return,
                        Ok(Ok(_)) => continue,
                    }
                }
            }
            match parse_head(&rbuf) {
                Ok(Some(h)) => break h,
                Ok(None) => {
                    if !coalesce_buf.is_empty() {
                        if write_all_fast_tcp(&mut stream, &coalesce_buf)
                            .await
                            .is_err()
                        {
                            return;
                        }
                        coalesce_buf.clear();
                    }
                    if rbuf.capacity() - rbuf.len() < 4096 {
                        rbuf.reserve(8192);
                    }
                    let now_s = state.coarse_secs.get();
                    if now_s.wrapping_sub(last_timer_reset) >= 5 {
                        let timeout = if rbuf.is_empty() {
                            IDLE_TIMEOUT
                        } else {
                            READ_TIMEOUT
                        };
                        idle_sleep
                            .as_mut()
                            .reset(tokio::time::Instant::now() + timeout);
                        last_timer_reset = now_s;
                    }
                    tokio::select! {
                        biased;
                        res = stream.read_buf(&mut rbuf) => match res {
                            Ok(0) | Err(_) => return,
                            Ok(_) => {}
                        },
                        _ = &mut idle_sleep => return,
                    }
                }
                Err(code) => {
                    if !coalesce_buf.is_empty() {
                        let _ = write_all_fast_tcp(&mut stream, &coalesce_buf).await;
                        coalesce_buf.clear();
                    }
                    write_simple_error(&mut wbuf, code, reason(code).as_bytes());
                    let _ = stream.write_all(&wbuf).await;
                    return;
                }
            }
        };

        // Flush coalesced responses before sending 100-continue or waiting on a request body.
        if !coalesce_buf.is_empty()
            && (head.chunked || rbuf.len() < head.body_start + head.content_length)
        {
            if write_all_fast_tcp(&mut stream, &coalesce_buf)
                .await
                .is_err()
            {
                return;
            }
            coalesce_buf.clear();
        }

        // Acknowledge Expect: 100-continue before waiting for the request body.
        if head.expect_continue
            && (head.chunked || head.content_length > 0)
            && rbuf.len() <= head.body_start
            && write_all_fast_tcp(&mut stream, b"HTTP/1.1 100 Continue\r\n\r\n")
                .await
                .is_err()
        {
            return;
        }

        // Read body if present
        let mut chunked_body: Option<Vec<u8>> = None;
        let (body_slice_range, consumed) = if head.chunked {
            let mut tmp = [0u8; 8192];
            match read_chunked(&mut stream, &mut rbuf, head.body_start, &mut tmp).await {
                Ok((decoded, consumed)) => {
                    chunked_body = Some(decoded);
                    ((0..0), consumed)
                }
                Err(code) => {
                    write_simple_error(&mut wbuf, code, reason(code).as_bytes());
                    let _ = stream.write_all(&wbuf).await;
                    return;
                }
            }
        } else {
            let need = head.body_start + head.content_length;
            if rbuf.len() < need {
                rbuf.reserve(need - rbuf.len());
            }
            while rbuf.len() < need {
                match tokio::time::timeout(READ_TIMEOUT, stream.read_buf(&mut rbuf)).await {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return,
                    Ok(Ok(_)) => {}
                }
            }
            ((head.body_start..need), need)
        };

        // Dispatch request
        let req = RequestSlice {
            method: &rbuf[..head.method_end],
            target: &rbuf[head.target_start..head.target_end],
            raw_headers: &rbuf[head.headers_start..head.headers_end],
            body: chunked_body.as_deref().unwrap_or(&rbuf[body_slice_range]),
        };

        first_request = false;
        let outcome =
            dispatch_http_request_outcome(&state, req, client_addr, false, &mut wbuf).await;

        match outcome {
            DispatchOutcome::Buffered => {
                let has_pipelined = head.keep_alive && consumed < rbuf.len();
                if has_pipelined && coalesce_buf.len() + wbuf.len() < 64 * 1024 {
                    coalesce_buf.extend_from_slice(&wbuf);
                } else if !coalesce_buf.is_empty() {
                    coalesce_buf.extend_from_slice(&wbuf);
                    if write_all_fast_tcp(&mut stream, &coalesce_buf)
                        .await
                        .is_err()
                    {
                        return;
                    }
                    coalesce_buf.clear();
                } else if write_all_fast_tcp(&mut stream, &wbuf).await.is_err() {
                    return;
                }
            }
            DispatchOutcome::Streaming {
                status,
                headers,
                rx,
            } => {
                if !coalesce_buf.is_empty() {
                    if write_all_fast_tcp(&mut stream, &coalesce_buf)
                        .await
                        .is_err()
                    {
                        return;
                    }
                    coalesce_buf.clear();
                }
                if write_streaming_http1(&mut stream, status, &headers, rx, &mut wbuf)
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }

        if !head.keep_alive {
            return;
        }
        if consumed == rbuf.len() {
            rbuf.clear();
        } else {
            rbuf.drain(..consumed);
        }
    }
}

#[inline]
async fn write_all_fast_tcp(stream: &mut TcpStream, mut buf: &[u8]) -> Result<(), ()> {
    while !buf.is_empty() {
        match stream.try_write(buf) {
            Ok(0) => return Err(()),
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                stream.write_all(buf).await.map_err(|_| ())?;
                return Ok(());
            }
            Err(_) => return Err(()),
        }
    }
    Ok(())
}

/// Generic `AsyncRead + AsyncWrite` loop (used for TLS streams).
async fn serve_generic_conn<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    client_addr: SocketAddr,
    is_tls: bool,
    state: Rc<WorkerState>,
) {
    let mut rbuf = Vec::<u8>::with_capacity(16 * 1024);
    let mut wbuf = Vec::<u8>::with_capacity(16 * 1024);
    let mut tmp = [0u8; 8192];

    loop {
        let head = loop {
            match parse_head(&rbuf) {
                Ok(Some(h)) => break h,
                Ok(None) => {
                    let timeout = if rbuf.is_empty() {
                        IDLE_TIMEOUT
                    } else {
                        READ_TIMEOUT
                    };
                    match tokio::time::timeout(timeout, stream.read(&mut tmp)).await {
                        Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return,
                        Ok(Ok(n)) => rbuf.extend_from_slice(&tmp[..n]),
                    }
                }
                Err(code) => {
                    write_simple_error(&mut wbuf, code, reason(code).as_bytes());
                    let _ = stream.write_all(&wbuf).await;
                    return;
                }
            }
        };

        // Acknowledge Expect: 100-continue before waiting for the request body.
        if head.expect_continue
            && (head.chunked || head.content_length > 0)
            && rbuf.len() <= head.body_start
            && stream
                .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
                .await
                .is_err()
        {
            return;
        }

        let mut chunked_body: Option<Vec<u8>> = None;
        let (body_slice_range, consumed) = if head.chunked {
            match read_chunked(&mut stream, &mut rbuf, head.body_start, &mut tmp).await {
                Ok((decoded, consumed)) => {
                    chunked_body = Some(decoded);
                    ((0..0), consumed)
                }
                Err(code) => {
                    write_simple_error(&mut wbuf, code, reason(code).as_bytes());
                    let _ = stream.write_all(&wbuf).await;
                    return;
                }
            }
        } else {
            let need = head.body_start + head.content_length;
            while rbuf.len() < need {
                match tokio::time::timeout(READ_TIMEOUT, stream.read(&mut tmp)).await {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return,
                    Ok(Ok(n)) => rbuf.extend_from_slice(&tmp[..n]),
                }
            }
            ((head.body_start..need), need)
        };

        let req = RequestSlice {
            method: &rbuf[..head.method_end],
            target: &rbuf[head.target_start..head.target_end],
            raw_headers: &rbuf[head.headers_start..head.headers_end],
            body: chunked_body.as_deref().unwrap_or(&rbuf[body_slice_range]),
        };

        match dispatch_http_request_outcome(&state, req, client_addr, is_tls, &mut wbuf).await {
            DispatchOutcome::Buffered => {
                if stream.write_all(&wbuf).await.is_err() {
                    return;
                }
            }
            DispatchOutcome::Streaming {
                status,
                headers,
                rx,
            } => {
                if write_streaming_http1(&mut stream, status, &headers, rx, &mut wbuf)
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
        if !head.keep_alive {
            return;
        }
        if consumed == rbuf.len() {
            rbuf.clear();
        } else {
            rbuf.drain(..consumed);
        }
    }
}

const MAX_CHUNK_LINE_BYTES: usize = 1024;
const MAX_CHUNK_FRAMING_BYTES: usize = 2 * 1024 * 1024;

async fn read_chunked<S: AsyncRead + Unpin>(
    stream: &mut S,
    rbuf: &mut Vec<u8>,
    body_start: usize,
    tmp: &mut [u8],
) -> Result<(Vec<u8>, usize), u16> {
    let mut out = Vec::new();
    let mut cursor = body_start;
    let mut total_framing_bytes: usize = 0;
    loop {
        // Read chunk-size line with strict byte bound to prevent unbounded memory growth.
        let size_end = loop {
            if let Some(rel) = find_crlf(&rbuf[cursor..]) {
                if rel > MAX_CHUNK_LINE_BYTES {
                    return Err(400);
                }
                break cursor + rel;
            }
            if rbuf.len().saturating_sub(cursor) > MAX_CHUNK_LINE_BYTES {
                return Err(400);
            }
            match tokio::time::timeout(READ_TIMEOUT, stream.read(tmp)).await {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return Err(400),
                Ok(Ok(n)) => rbuf.extend_from_slice(&tmp[..n]),
            }
        };
        total_framing_bytes = total_framing_bytes.saturating_add((size_end - cursor) + 4);
        if total_framing_bytes > MAX_CHUNK_FRAMING_BYTES {
            return Err(413);
        }
        let line = &rbuf[cursor..size_end];
        let hex_part = line.split(|&b| b == b';').next().unwrap_or(line);
        let Ok(s) = std::str::from_utf8(hex_part) else {
            return Err(400);
        };
        let Ok(chunk_len) = usize::from_str_radix(s.trim(), 16) else {
            return Err(400);
        };
        cursor = size_end + 2;
        if chunk_len == 0 {
            // Trailing CRLF (or optional trailer headers terminated by CRLF).
            loop {
                if rbuf.len() >= cursor + 2 && &rbuf[cursor..cursor + 2] == b"\r\n" {
                    return Ok((out, cursor + 2));
                }
                if let Some(end_rel) = find_crlfcrlf(&rbuf[cursor..]) {
                    return Ok((out, cursor + end_rel + 4));
                }
                if rbuf.len().saturating_sub(cursor) > MAX_HEADER_BYTES {
                    return Err(431);
                }
                match tokio::time::timeout(READ_TIMEOUT, stream.read(tmp)).await {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return Err(400),
                    Ok(Ok(n)) => rbuf.extend_from_slice(&tmp[..n]),
                }
            }
        }
        if out.len().saturating_add(chunk_len) > MAX_BODY_BYTES {
            return Err(413);
        }
        let chunk_end = cursor
            .checked_add(chunk_len)
            .and_then(|n| n.checked_add(2))
            .ok_or(413u16)?;
        while rbuf.len() < chunk_end {
            match tokio::time::timeout(READ_TIMEOUT, stream.read(tmp)).await {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return Err(400),
                Ok(Ok(n)) => rbuf.extend_from_slice(&tmp[..n]),
            }
        }
        if &rbuf[cursor + chunk_len..chunk_end] != b"\r\n" {
            return Err(400);
        }
        out.extend_from_slice(&rbuf[cursor..cursor + chunk_len]);
        cursor = chunk_end;
        // Reclaim already-decoded chunk bytes from `rbuf` (preserving `..body_start` headers
        // and any pipelined bytes past `cursor`) so chunk framing never inflates memory.
        if cursor == rbuf.len() {
            rbuf.truncate(body_start);
            cursor = body_start;
        } else if cursor - body_start >= 64 * 1024 {
            rbuf.drain(body_start..cursor);
            cursor = body_start;
        }
    }
}

/// Streams an HTTP/1.1 `Transfer-Encoding: chunked` response incrementally as chunks arrive.
async fn write_streaming_http1<S: AsyncWrite + Unpin>(
    stream: &mut S,
    status: u16,
    headers: &[(String, Vec<u8>)],
    mut rx: mpsc::Receiver<Bytes>,
    wbuf: &mut Vec<u8>,
) -> Result<(), ()> {
    wbuf.clear();
    push_status_line(wbuf, status);
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("content-length") || k.eq_ignore_ascii_case("transfer-encoding") {
            continue;
        }
        wbuf.extend_from_slice(k.as_bytes());
        wbuf.extend_from_slice(b": ");
        wbuf.extend_from_slice(v);
        wbuf.extend_from_slice(b"\r\n");
    }
    wbuf.extend_from_slice(b"transfer-encoding: chunked\r\n\r\n");
    stream.write_all(wbuf).await.map_err(|_| ())?;
    stream.flush().await.map_err(|_| ())?;

    while let Some(chunk) = rx.recv().await {
        if chunk.is_empty() {
            continue;
        }
        wbuf.clear();
        let _ = write!(wbuf, "{:x}\r\n", chunk.len());
        wbuf.extend_from_slice(&chunk);
        wbuf.extend_from_slice(b"\r\n");
        stream.write_all(wbuf).await.map_err(|_| ())?;
        stream.flush().await.map_err(|_| ())?;
    }

    stream.write_all(b"0\r\n\r\n").await.map_err(|_| ())?;
    stream.flush().await.map_err(|_| ())
}

/// Routes and executes one parsed HTTP request, returning either a buffered wire response in `wbuf`
/// or an incremental streaming response.
#[inline]
pub(crate) async fn dispatch_http_request_outcome(
    state: &WorkerState,
    req: RequestSlice<'_>,
    client_addr: SocketAddr,
    is_tls: bool,
    wbuf: &mut Vec<u8>,
) -> DispatchOutcome {
    let method = req.method;
    let raw_headers = req.raw_headers;
    let outcome = dispatch_http_request_inner(state, req, client_addr, is_tls, wbuf).await;
    if state.compress_enabled && matches!(outcome, DispatchOutcome::Buffered) {
        compress::maybe_compress_http1_response(method, raw_headers, wbuf);
    }
    outcome
}

#[inline]
async fn dispatch_http_request_inner(
    state: &WorkerState,
    req: RequestSlice<'_>,
    client_addr: SocketAddr,
    is_tls: bool,
    wbuf: &mut Vec<u8>,
) -> DispatchOutcome {
    let target = req.target;

    // 1. Well-known Spin endpoints (fast prefix check)
    if target.starts_with(b"/.well-known/spin/") {
        let path = target.split(|&b| b == b'?').next().unwrap_or(target);
        if path == b"/.well-known/spin/health" {
            wbuf.clear();
            wbuf.extend_from_slice(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nOK");
            return DispatchOutcome::Buffered;
        }
        if path == b"/.well-known/spin/info" {
            wbuf.clear();
            let _ = write!(
                wbuf,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
                state.shared.app_info_json.len()
            );
            wbuf.extend_from_slice(&state.shared.app_info_json);
            return DispatchOutcome::Buffered;
        }
        write_simple_error(wbuf, 404, b"Not Found");
        return DispatchOutcome::Buffered;
    }

    // 2. Single catch-all `/...` fast path (zero routing, zero Arc clone, zero fiber when sync!)
    if let Some((comp_id, base_meta)) = &state.shared.single_catchall {
        match &state.shared.components[comp_id] {
            CompiledEntry::Core(compiled) => {
                if !compiled.needs_async {
                    // Ultra-fast synchronous single-core hot instance: ZERO Vec pop/push, ZERO Arc clone,
                    // ZERO Wasmtime fiber switch, 100% L1/L2 cache residency across all connections!
                    {
                        let mut slot = state.hot_single.borrow_mut();
                        if let Some(inst) = slot.as_mut() {
                            let (_status, reusable) = inst.execute_sync(
                                compiled,
                                req,
                                base_meta,
                                client_addr,
                                is_tls,
                                wbuf,
                            );
                            if !reusable {
                                *slot = None;
                            }
                            return DispatchOutcome::Buffered;
                        }
                    }
                    match WorkerPool::instantiate_from(compiled).await {
                        Ok(mut inst) => {
                            let (_status, reusable) = inst.execute_sync(
                                compiled,
                                req,
                                base_meta,
                                client_addr,
                                is_tls,
                                wbuf,
                            );
                            if reusable {
                                *state.hot_single.borrow_mut() = Some(inst);
                            }
                        }
                        Err(err) => {
                            tracing::error!(?err, "spin-fast-http: instantiation error");
                            write_simple_error(wbuf, 500, b"Internal Server Error");
                        }
                    }
                    return DispatchOutcome::Buffered;
                }
                if let Some(pool_rc) = &state.single_pool {
                    let popped = pool_rc.borrow_mut().try_pop();
                    let inst_res = match popped {
                        Some(inst) => Ok(inst),
                        None => WorkerPool::instantiate_from(compiled).await,
                    };
                    match inst_res {
                        Ok(mut inst) => {
                            let mut meta = base_meta.clone();
                            meta.client_addr = Some(client_addr);
                            meta.is_tls = is_tls;
                            let (_status, reusable) =
                                execute_request(compiled, &mut inst, req, meta, wbuf).await;
                            if reusable {
                                pool_rc.borrow_mut().checkin(inst);
                            }
                        }
                        Err(err) => {
                            tracing::error!(?err, "spin-fast-http: instantiation error");
                            write_simple_error(wbuf, 500, b"Internal Server Error");
                        }
                    }
                    return DispatchOutcome::Buffered;
                }
            }
            CompiledEntry::WasiP3(compiled) => {
                if let Some(pool_rc) = &state.single_p3_pool {
                    let popped = pool_rc.borrow_mut().try_pop();
                    let inst_res = match popped {
                        Some(inst) => Ok(inst),
                        None => {
                            let worker_http = pool_rc.borrow().worker_outbound_http();
                            let worker_redis = pool_rc.borrow().worker_outbound_redis();
                            P3WorkerPool::instantiate_from(
                                compiled,
                                worker_http.as_ref(),
                                worker_redis.as_ref(),
                            )
                            .await
                        }
                    };
                    match inst_res {
                        Ok(mut inst) => {
                            match execute_wasip3(
                                compiled,
                                &mut inst,
                                req,
                                base_meta,
                                client_addr,
                                is_tls,
                                wbuf,
                            )
                            .await
                            {
                                P3ExecResult::Buffered(_status, reusable) => {
                                    if reusable {
                                        pool_rc.borrow_mut().checkin(inst);
                                    }
                                    return DispatchOutcome::Buffered;
                                }
                                P3ExecResult::Streaming {
                                    status,
                                    headers,
                                    rx,
                                } => {
                                    return DispatchOutcome::Streaming {
                                        status,
                                        headers,
                                        rx,
                                    };
                                }
                            }
                        }
                        Err(err) => {
                            tracing::error!(?err, "spin-fast-http: wasip3 instantiation error");
                            write_simple_error(wbuf, 500, b"Internal Server Error");
                        }
                    }
                    return DispatchOutcome::Buffered;
                }
            }
        }
    }

    // 3. Full Spin Router dispatch (multi-component & static_response parity)
    let path_bytes = target.split(|&b| b == b'?').next().unwrap_or(target);
    let Ok(path_str) = std::str::from_utf8(path_bytes) else {
        write_simple_error(wbuf, 400, b"Bad Request");
        return DispatchOutcome::Buffered;
    };

    let Ok(route_match) = state.shared.router.route(path_str) else {
        write_simple_error(wbuf, 404, b"Not Found");
        return DispatchOutcome::Buffered;
    };

    let lookup_key = route_match.lookup_key();
    if let Some(sr) = state.shared.static_responses.get(lookup_key) {
        wbuf.clear();
        wbuf.extend_from_slice(&sr.wire);
        return DispatchOutcome::Buffered;
    }

    let TriggerLookupKey::Component(comp_id) = lookup_key else {
        write_simple_error(wbuf, 404, b"Not Found");
        return DispatchOutcome::Buffered;
    };

    let meta = SpinRouteMeta {
        raw_route: Arc::from(route_match.raw_route()),
        based_route: Arc::from(route_match.based_route()),
        component_route: Arc::from(route_match.raw_route_or_prefix()),
        path_info: route_match.trailing_wildcard().into_owned(),
        named_wildcards: route_match
            .named_wildcards()
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        client_addr: Some(client_addr),
        is_tls,
    };

    let Some(entry) = state.shared.components.get(comp_id) else {
        write_simple_error(wbuf, 500, b"Unknown component");
        return DispatchOutcome::Buffered;
    };

    match entry {
        CompiledEntry::Core(compiled) => {
            let Some(pool_rc) = state.pools.get(comp_id) else {
                write_simple_error(wbuf, 500, b"Unknown component");
                return DispatchOutcome::Buffered;
            };
            let popped = pool_rc.borrow_mut().try_pop();
            let inst_res = match popped {
                Some(inst) => Ok(inst),
                None => WorkerPool::instantiate_from(compiled).await,
            };
            match inst_res {
                Ok(mut inst) => {
                    let (_status, reusable) =
                        execute_request(compiled, &mut inst, req, meta, wbuf).await;
                    if reusable {
                        pool_rc.borrow_mut().checkin(inst);
                    }
                }
                Err(err) => {
                    tracing::error!(?err, "spin-fast-http: instantiation error");
                    write_simple_error(wbuf, 500, b"Internal Server Error");
                }
            }
        }
        CompiledEntry::WasiP3(compiled) => {
            let Some(pool_rc) = state.p3_pools.get(comp_id) else {
                write_simple_error(wbuf, 500, b"Unknown component");
                return DispatchOutcome::Buffered;
            };
            let popped = pool_rc.borrow_mut().try_pop();
            let inst_res = match popped {
                Some(inst) => Ok(inst),
                None => {
                    let worker_http = pool_rc.borrow().worker_outbound_http();
                    let worker_redis = pool_rc.borrow().worker_outbound_redis();
                    P3WorkerPool::instantiate_from(
                        compiled,
                        worker_http.as_ref(),
                        worker_redis.as_ref(),
                    )
                    .await
                }
            };
            match inst_res {
                Ok(mut inst) => {
                    match execute_wasip3(compiled, &mut inst, req, &meta, client_addr, is_tls, wbuf)
                        .await
                    {
                        P3ExecResult::Buffered(_status, reusable) => {
                            if reusable {
                                pool_rc.borrow_mut().checkin(inst);
                            }
                        }
                        P3ExecResult::Streaming {
                            status,
                            headers,
                            rx,
                        } => {
                            return DispatchOutcome::Streaming {
                                status,
                                headers,
                                rx,
                            };
                        }
                    }
                }
                Err(err) => {
                    tracing::error!(?err, "spin-fast-http: wasip3 instantiation error");
                    write_simple_error(wbuf, 500, b"Internal Server Error");
                }
            }
        }
    }
    DispatchOutcome::Buffered
}
