//! Share-nothing per-core WASI Preview 3 (`wasi:http/handler@0.3.*`) engine.
//!
//! Bypasses Hyper, `BoxBody`, `tracing::instrument`, `CallHook`, `HashSet` header rebuilding,
//! per-request `Store::run_concurrent` setup/teardown, and global `ProxyHandler` lock contention
//! by running a warm pool of persistent WASIp3 `LocalSet` actors inside each per-core
//! `SO_REUSEPORT` Tokio worker.

use std::io::Write as _;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Result, anyhow};
use bytes::Bytes;
use http::header::{HeaderName, HeaderValue};
use http::uri::{Authority, PathAndQuery, Scheme};
use http::{HeaderMap, Method};
use http_body_util::{BodyExt as _, Full};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot};
use wasmtime::component::{Accessor, Component, Linker, ResourceTable};
use wasmtime::{
    AsContextMut, Config, Engine, InstanceAllocationStrategy, OptLevel, PoolingAllocationConfig,
    Store,
};
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};
use wasmtime_wasi_http::p3::bindings::{Service, ServicePre};
use wasmtime_wasi_http::{WasiHttpCtx, WasiHttpCtxView, WasiHttpView};

use crate::imports::{SpinRouteMeta, is_spin_synthetic_header};
use crate::mailbox::{push_status_line, push_u64_decimal};
use crate::pool::{ComponentPoolConfig, RequestSlice};

pub struct P3Host {
    table: ResourceTable,
    wasi: WasiCtx,
    http: WasiHttpCtx,
    sqlite: Option<spin_factor_sqlite::InstanceState>,
}

impl P3Host {
    fn new(
        env: &[(String, String)],
        sqlite: Option<(&spin_factor_sqlite::AppState, &str)>,
    ) -> Self {
        let mut builder = WasiCtxBuilder::new();
        for (k, v) in env {
            builder.env(k, v);
        }
        Self {
            table: ResourceTable::new(),
            wasi: builder.build(),
            http: WasiHttpCtx::new(),
            sqlite: sqlite.map(|(state, comp_id)| state.build_instance_state(comp_id)),
        }
    }
}

impl WasiView for P3Host {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl WasiHttpView for P3Host {
    fn http(&mut self) -> WasiHttpCtxView<'_> {
        WasiHttpCtxView {
            ctx: &mut self.http,
            table: &mut self.table,
            hooks: Default::default(),
        }
    }
}

pub struct WasiP3Compiled {
    pub engine: Engine,
    pub pre: ServicePre<P3Host>,
    pub component_id: Arc<str>,
    pub env: Arc<Vec<(String, String)>>,
    pub sqlite_app_state: Option<spin_factor_sqlite::AppState>,
    pub max_reuse_count: usize,
    pub pool_capacity: usize,
}

enum P3Body {
    Empty,
    Single(Bytes),
    Multi(Vec<u8>),
}

impl P3Body {
    #[inline]
    fn push(&mut self, data: Bytes) {
        if data.is_empty() {
            return;
        }
        match self {
            Self::Empty => *self = Self::Single(data),
            Self::Single(prev) => {
                let mut v = Vec::with_capacity(prev.len() + data.len());
                v.extend_from_slice(prev);
                v.extend_from_slice(&data);
                *self = Self::Multi(v);
            }
            Self::Multi(v) => v.extend_from_slice(&data),
        }
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Empty => &[],
            Self::Single(b) => b.as_ref(),
            Self::Multi(v) => v.as_slice(),
        }
    }
}

enum P3Outcome {
    Buffered(u16, HeaderMap, P3Body),
    Streaming {
        status: u16,
        headers: HeaderMap,
        rx: mpsc::Receiver<Bytes>,
    },
}

/// Public result of executing a WASIp3 request: either buffered into `out` or streaming chunks.
pub enum P3ExecResult {
    Buffered(u16, bool),
    Streaming {
        status: u16,
        headers: Vec<(String, Vec<u8>)>,
        rx: mpsc::Receiver<Bytes>,
    },
}

struct P3WorkItem {
    method: Method,
    scheme: Scheme,
    authority: Option<Authority>,
    path_and_query: Option<PathAndQuery>,
    headers: HeaderMap,
    body: Bytes,
    reply: oneshot::Sender<Result<P3Outcome>>,
}

/// Handle to a persistent `LocalSet` actor running a single long-lived
/// `Store::run_concurrent` loop for this WASIp3 instance.
///
/// Dropping `P3Instance` closes `tx`, which cleanly terminates the actor task
/// and returns its `Store` to Wasmtime's pooling allocator. When an instance
/// retires (reuse limit or error), `execute_wasip3` awaits `task` so the
/// pooling slot is released before the caller can instantiate a replacement.
pub struct P3Instance {
    tx: Option<mpsc::UnboundedSender<P3WorkItem>>,
    task: Option<tokio::task::JoinHandle<()>>,
    uses: usize,
}

impl P3Instance {
    async fn retire(&mut self) {
        self.tx.take();
        if let Some(handle) = self.task.take() {
            let _ = handle.await;
        }
    }
}

pub struct P3WorkerPool {
    compiled: Arc<WasiP3Compiled>,
    idle: Vec<P3Instance>,
}

impl P3WorkerPool {
    pub fn new(compiled: Arc<WasiP3Compiled>) -> Self {
        Self {
            idle: Vec::with_capacity(compiled.pool_capacity.min(32)),
            compiled,
        }
    }

    #[inline]
    pub fn try_pop(&mut self) -> Option<P3Instance> {
        self.idle.pop()
    }

    pub async fn instantiate_from(compiled: &WasiP3Compiled) -> Result<P3Instance> {
        let sqlite = compiled
            .sqlite_app_state
            .as_ref()
            .map(|s| (s, compiled.component_id.as_ref()));
        let mut store = Store::new(&compiled.engine, P3Host::new(&compiled.env, sqlite));
        let service = compiled
            .pre
            .instantiate_async(&mut store)
            .await
            .map_err(|e| anyhow!("wasip3 instantiate failed: {e:?}"))?;
        let (tx, mut rx) = mpsc::unbounded_channel::<P3WorkItem>();

        let task = tokio::task::spawn_local(async move {
            // Re-enter `store.run_concurrent` every 256 requests so we amortize
            // `ConcurrentState` setup/teardown by 256x while still periodically
            // reclaiming any per-session async tables inside Wasmtime.
            const CONCURRENT_BATCH: usize = 256;
            loop {
                let mut batch_complete = false;
                let run_res = store
                    .run_concurrent(async |accessor| {
                        for _ in 0..CONCURRENT_BATCH {
                            let Some(item) = rx.recv().await else {
                                return;
                            };
                            let P3WorkItem {
                                method,
                                scheme,
                                authority,
                                path_and_query,
                                headers,
                                body,
                                reply,
                            } = item;
                            let failed = handle_one_p3(
                                accessor,
                                &service,
                                method,
                                scheme,
                                authority,
                                path_and_query,
                                headers,
                                body,
                                reply,
                            )
                            .await;
                            if failed {
                                return;
                            }
                        }
                        batch_complete = true;
                    })
                    .await;
                if !batch_complete || run_res.is_err() {
                    break;
                }
            }
        });

        Ok(P3Instance {
            tx: Some(tx),
            task: Some(task),
            uses: 0,
        })
    }

    #[inline]
    pub fn checkin(&mut self, inst: P3Instance) {
        if self.idle.len() < self.compiled.pool_capacity {
            self.idle.push(inst);
        }
    }
}

fn is_streaming_response(headers: &HeaderMap) -> bool {
    headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| {
            ct.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("text/event-stream")
        })
}

/// Returns `true` if the actor encountered an error and should retire its `Store`.
#[allow(clippy::too_many_arguments)]
async fn handle_one_p3(
    accessor: &Accessor<P3Host>,
    service: &Service,
    method: Method,
    scheme: Scheme,
    authority: Option<Authority>,
    path_and_query: Option<PathAndQuery>,
    headers: HeaderMap,
    body: Bytes,
    reply: oneshot::Sender<Result<P3Outcome>>,
) -> bool {
    let p3_req = accessor.with(|mut store| {
        let field_map =
            wasmtime_wasi_http::FieldMap::new_immutable(store.data_mut().http().hooks, headers);
        let (p3_req, _req_io) = wasmtime_wasi_http::p3::Request::new(
            method,
            Some(scheme),
            authority,
            path_and_query,
            field_map,
            None,
            Full::new(body),
        );
        p3_req
    });

    let resp = match service.handle(accessor, p3_req).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            let _ = reply.send(Err(anyhow!("wasip3 handler error: {e:?}")));
            return true;
        }
        Err(e) => {
            let _ = reply.send(Err(anyhow!("wasip3 handle trap: {e:?}")));
            return true;
        }
    };
    let http_resp =
        match accessor.with(|mut store| resp.into_http(store.as_context_mut(), async { Ok(()) })) {
            Ok(r) => r,
            Err(e) => {
                let _ = reply.send(Err(anyhow!("wasip3 into_http: {e:?}")));
                return true;
            }
        };
    let (parts, mut resp_body) = http_resp.into_parts();
    if is_streaming_response(&parts.headers) {
        // Bounded channel applies backpressure to slow SSE readers, and `closed()` wakes
        // immediately if a subscriber disconnects while the stream is idle.
        let (chunk_tx, chunk_rx) = mpsc::channel::<Bytes>(16);
        if reply
            .send(Ok(P3Outcome::Streaming {
                status: parts.status.as_u16(),
                headers: parts.headers,
                rx: chunk_rx,
            }))
            .is_err()
        {
            return false;
        }
        loop {
            let next_frame = tokio::select! {
                biased;
                _ = chunk_tx.closed() => break,
                frame = resp_body.frame() => frame,
            };
            let Some(frame) = next_frame else {
                break;
            };
            match frame {
                Ok(frame) => {
                    if let Ok(data) = frame.into_data()
                        && !data.is_empty()
                        && chunk_tx.send(data).await.is_err()
                    {
                        break;
                    }
                }
                Err(e) => {
                    tracing::debug!(?e, "wasip3 streaming body frame error");
                    return true;
                }
            }
        }
        return false;
    }

    let mut p3_body = P3Body::Empty;
    while let Some(frame) = resp_body.frame().await {
        match frame {
            Ok(frame) => {
                if let Ok(data) = frame.into_data() {
                    p3_body.push(data);
                }
            }
            Err(e) => {
                let _ = reply.send(Err(anyhow!("wasip3 body frame: {e:?}")));
                return true;
            }
        }
    }
    let _ = reply.send(Ok(P3Outcome::Buffered(
        parts.status.as_u16(),
        parts.headers,
        p3_body,
    )));
    false
}

pub fn compile_wasip3(wasm_bytes: &[u8], cfg: ComponentPoolConfig) -> Result<Arc<WasiP3Compiled>> {
    compile_wasip3_with_sqlite(wasm_bytes, cfg, None)
}

pub fn compile_wasip3_with_sqlite(
    wasm_bytes: &[u8],
    cfg: ComponentPoolConfig,
    sqlite_app_state: Option<spin_factor_sqlite::AppState>,
) -> Result<Arc<WasiP3Compiled>> {
    let mut wcfg = Config::new();
    wcfg.cranelift_opt_level(OptLevel::Speed);
    wcfg.wasm_component_model(true);
    wcfg.wasm_component_model_async(true);
    wcfg.wasm_simd(true);
    wcfg.wasm_relaxed_simd(true);
    wcfg.parallel_compilation(true);
    wcfg.memory_init_cow(true);
    wcfg.debug_info(false);

    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let max_instances = ((cfg.pool_capacity * threads).max(64)) as u32;
    let mut pool = PoolingAllocationConfig::default();
    pool.total_component_instances(max_instances)
        .total_core_instances(max_instances * 4)
        .total_memories(max_instances * 2)
        .total_tables(max_instances * 4)
        .total_stacks(max_instances * 2)
        .max_memory_size(cfg.max_memory_bytes)
        .linear_memory_keep_resident(2 * 1024 * 1024);
    wcfg.allocation_strategy(InstanceAllocationStrategy::Pooling(pool));

    let engine = Engine::new(&wcfg).map_err(|e| anyhow!("wasip3 engine creation failed: {e:?}"))?;
    let cache_dir = default_p3_cache_dir();
    let component = load_or_compile_p3_component(&engine, wasm_bytes, cache_dir.as_ref())?;

    let mut linker: Linker<P3Host> = Linker::new(&engine);
    wasmtime_wasi::p2::add_to_linker_async(&mut linker)
        .map_err(|e| anyhow!("wasip3 linker p2: {e:?}"))?;
    wasmtime_wasi::p3::add_to_linker(&mut linker)
        .map_err(|e| anyhow!("wasip3 linker p3: {e:?}"))?;
    wasmtime_wasi_http::p3::add_to_linker(&mut linker)
        .map_err(|e| anyhow!("wasip3 linker http p3: {e:?}"))?;

    if sqlite_app_state.is_some() {
        spin_world::v1::sqlite::add_to_linker::<P3Host, spin_factor_sqlite::SqliteFactorData>(
            &mut linker,
            |host| host.sqlite.as_mut().expect("sqlite state initialized"),
        )
        .map_err(|e| anyhow!("wasip3 linker sqlite v1: {e:?}"))?;
        spin_world::v2::sqlite::add_to_linker::<P3Host, spin_factor_sqlite::SqliteFactorData>(
            &mut linker,
            |host| host.sqlite.as_mut().expect("sqlite state initialized"),
        )
        .map_err(|e| anyhow!("wasip3 linker sqlite v2: {e:?}"))?;
        spin_world::spin::sqlite3_1_0::sqlite::add_to_linker::<
            P3Host,
            spin_factor_sqlite::SqliteFactorData,
        >(&mut linker, |host| {
            host.sqlite.as_mut().expect("sqlite state initialized")
        })
        .map_err(|e| anyhow!("wasip3 linker sqlite v3: {e:?}"))?;
    }

    let instance_pre = linker
        .instantiate_pre(&component)
        .map_err(|e| anyhow!("wasip3 instantiate_pre: {e:?}"))?;
    let pre =
        ServicePre::new(instance_pre).map_err(|e| anyhow!("wasip3 ServicePre::new: {e:?}"))?;

    Ok(Arc::new(WasiP3Compiled {
        engine,
        pre,
        component_id: Arc::from(cfg.id),
        env: Arc::new(cfg.env),
        sqlite_app_state,
        max_reuse_count: cfg.max_reuse_count,
        pool_capacity: cfg.pool_capacity,
    }))
}

fn default_p3_cache_dir() -> Option<PathBuf> {
    if std::env::var_os("SPIN_FAST_HTTP_NO_CACHE").is_some() {
        return None;
    }
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(base.join("spin-fast-http"))
}

fn load_or_compile_p3_component(
    engine: &Engine,
    wasm_bytes: &[u8],
    cache_dir: Option<&PathBuf>,
) -> Result<Component> {
    if let Some(dir) = cache_dir {
        let mut h = Sha256::new();
        h.update(b"spin-fast-http-p3-aot-v1:");
        h.update(wasm_bytes);
        let key = format!("{:x}.cwasm", h.finalize());
        let path = dir.join(key);
        if let Ok(cached) = std::fs::read(&path)
            && let Ok(c) = unsafe { Component::deserialize(engine, &cached) }
        {
            return Ok(c);
        }
        let component = Component::new(engine, wasm_bytes)
            .map_err(|e| anyhow!("wasip3 compile failed: {e:?}"))?;
        if let Ok(serialized) = component.serialize() {
            let _ = std::fs::create_dir_all(dir);
            let tmp = path.with_extension("cwasm.tmp");
            if std::fs::write(&tmp, &serialized).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
        return Ok(component);
    }
    Component::new(engine, wasm_bytes).map_err(|e| anyhow!("wasip3 compile failed: {e:?}"))
}

#[inline]
fn format_full_url_header(scheme: &str, host: &str, target: &str) -> Option<HeaderValue> {
    let needed = scheme.len() + 3 + host.len() + target.len();
    if needed <= 256 {
        let mut buf = [0u8; 256];
        let mut pos = 0;
        buf[pos..pos + scheme.len()].copy_from_slice(scheme.as_bytes());
        pos += scheme.len();
        buf[pos..pos + 3].copy_from_slice(b"://");
        pos += 3;
        buf[pos..pos + host.len()].copy_from_slice(host.as_bytes());
        pos += host.len();
        buf[pos..pos + target.len()].copy_from_slice(target.as_bytes());
        pos += target.len();
        HeaderValue::from_bytes(&buf[..pos]).ok()
    } else {
        let s = format!("{scheme}://{host}{target}");
        HeaderValue::from_str(&s).ok()
    }
}

#[inline]
fn format_client_addr_header(addr: SocketAddr) -> Option<HeaderValue> {
    let mut buf = [0u8; 64];
    let mut cursor = std::io::Cursor::new(&mut buf[..]);
    if write!(cursor, "{addr}").is_ok() {
        let len = cursor.position() as usize;
        HeaderValue::from_bytes(&buf[..len]).ok()
    } else {
        HeaderValue::from_str(&addr.to_string()).ok()
    }
}

pub async fn execute_wasip3(
    compiled: &WasiP3Compiled,
    inst: &mut P3Instance,
    req: RequestSlice<'_>,
    meta: &SpinRouteMeta,
    client_addr: SocketAddr,
    is_tls: bool,
    out: &mut Vec<u8>,
) -> P3ExecResult {
    out.clear();
    let method = Method::from_bytes(req.method).unwrap_or(Method::GET);
    let scheme = if is_tls { Scheme::HTTPS } else { Scheme::HTTP };
    let target_str = std::str::from_utf8(req.target).unwrap_or("/");
    let path_and_query = PathAndQuery::try_from(target_str).ok();

    let mut headers = HeaderMap::with_capacity(16);
    let mut authority: Option<Authority> = None;

    // Parse raw HTTP/1.1 header block (`name: value\r\n...`) with SIMD memchr.
    let mut rest = req.raw_headers;
    while !rest.is_empty() {
        let line_end = match memchr::memchr(b'\n', rest) {
            Some(lf) => lf,
            None => rest.len(),
        };
        let line = if line_end > 0 && rest[line_end - 1] == b'\r' {
            &rest[..line_end - 1]
        } else {
            &rest[..line_end]
        };
        rest = if line_end < rest.len() {
            &rest[line_end + 1..]
        } else {
            &[]
        };
        if let Some(colon) = memchr::memchr(b':', line) {
            let name = &line[..colon];
            let value = line[colon + 1..].trim_ascii();
            if let (Ok(hn), Ok(hv)) = (HeaderName::from_bytes(name), HeaderValue::from_bytes(value))
            {
                if is_spin_synthetic_header(hn.as_str()) {
                    continue;
                }
                if hn == http::header::HOST && authority.is_none() {
                    authority = Authority::try_from(value).ok();
                }
                headers.append(hn, hv);
            }
        }
    }

    // Standard Spin synthetic headers (stack-formatted fast paths for full_url and client_addr).
    let scheme_str = if is_tls { "https" } else { "http" };
    let host_str = authority
        .as_ref()
        .map(|a| a.as_str())
        .unwrap_or("localhost");
    if let Some(v) = format_full_url_header(scheme_str, host_str, target_str) {
        headers.insert(HeaderName::from_static("spin-full-url"), v);
    }
    let path_only = target_str.split('?').next().unwrap_or(target_str);
    let path_info = if meta.path_info.is_empty() {
        path_only
    } else {
        meta.path_info.as_str()
    };
    if let Ok(v) = HeaderValue::from_str(path_info) {
        headers.insert(HeaderName::from_static("spin-path-info"), v);
    }
    if let Ok(v) = HeaderValue::from_str(&meta.based_route) {
        headers.insert(HeaderName::from_static("spin-matched-route"), v);
    }
    if let Ok(v) = HeaderValue::from_str(&meta.raw_route) {
        headers.insert(HeaderName::from_static("spin-raw-component-route"), v);
    }
    if let Ok(v) = HeaderValue::from_str(&meta.component_route) {
        headers.insert(HeaderName::from_static("spin-component-route"), v);
    }
    headers.insert(
        HeaderName::from_static("spin-base-path"),
        HeaderValue::from_static("/"),
    );
    if let Some(v) = format_client_addr_header(client_addr) {
        headers.insert(HeaderName::from_static("spin-client-addr"), v);
    }
    for (wild_name, wild_val) in &meta.named_wildcards {
        let header_name = format!(
            "spin-path-match-{}",
            wild_name.to_ascii_lowercase().replace('_', "-")
        );
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(header_name.as_bytes()),
            HeaderValue::from_str(wild_val),
        ) {
            headers.insert(hn, hv);
        }
    }

    let body = if req.body.is_empty() {
        Bytes::new()
    } else {
        Bytes::copy_from_slice(req.body)
    };

    let (reply_tx, reply_rx) = oneshot::channel();
    let send_failed = match inst.tx.as_ref() {
        Some(tx) => tx
            .send(P3WorkItem {
                method,
                scheme,
                authority,
                path_and_query,
                headers,
                body,
                reply: reply_tx,
            })
            .is_err(),
        None => true,
    };
    if send_failed {
        inst.retire().await;
        write_p3_error(out, 500, b"Internal Server Error");
        return P3ExecResult::Buffered(500, false);
    }

    let res = reply_rx.await;
    inst.uses += 1;
    let reusable = inst.uses < compiled.max_reuse_count;

    match res {
        Ok(Ok(P3Outcome::Buffered(status, resp_headers, p3_body))) => {
            if !reusable {
                inst.retire().await;
            }
            let body_bytes = p3_body.as_slice();
            push_status_line(out, status);
            for (name, value) in &resp_headers {
                let n = name.as_str().as_bytes();
                if n.eq_ignore_ascii_case(b"content-length")
                    || n.eq_ignore_ascii_case(b"transfer-encoding")
                {
                    continue;
                }
                out.extend_from_slice(n);
                out.extend_from_slice(b": ");
                out.extend_from_slice(value.as_bytes());
                out.extend_from_slice(b"\r\n");
            }
            out.extend_from_slice(b"content-length: ");
            push_u64_decimal(out, body_bytes.len() as u64);
            out.extend_from_slice(b"\r\n\r\n");
            out.extend_from_slice(body_bytes);
            P3ExecResult::Buffered(status, reusable)
        }
        Ok(Ok(P3Outcome::Streaming {
            status,
            headers: resp_headers,
            rx,
        })) => {
            // Do not return this instance to the pool while the actor is still streaming;
            // dropping `tx` ensures the actor exits cleanly once the stream finishes.
            inst.tx.take();
            let headers = resp_headers
                .iter()
                .map(|(k, v)| (k.as_str().to_string(), v.as_bytes().to_vec()))
                .collect();
            P3ExecResult::Streaming {
                status,
                headers,
                rx,
            }
        }
        Ok(Err(err)) => {
            inst.retire().await;
            tracing::error!(?err, "spin-fast-http: wasip3 request error");
            write_p3_error(out, 500, b"Internal Server Error");
            P3ExecResult::Buffered(500, false)
        }
        Err(_) => {
            inst.retire().await;
            tracing::error!("spin-fast-http: wasip3 actor exited unexpectedly");
            write_p3_error(out, 500, b"Internal Server Error");
            P3ExecResult::Buffered(500, false)
        }
    }
}

fn write_p3_error(out: &mut Vec<u8>, status: u16, msg: &[u8]) {
    push_status_line(out, status);
    out.extend_from_slice(b"content-type: text/plain; charset=utf-8\r\ncontent-length: ");
    push_u64_decimal(out, msg.len() as u64);
    out.extend_from_slice(b"\r\n\r\n");
    out.extend_from_slice(msg);
}
