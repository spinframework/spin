//! Share-nothing per-core WASI Preview 3 (`wasi:http/handler@0.3.*`) engine.
//!
//! Bypasses Hyper, `BoxBody`, `tracing::instrument`, `CallHook`, `HashSet` header rebuilding,
//! per-request `Store::run_concurrent` setup/teardown, and global `ProxyHandler` lock contention
//! by running a warm pool of persistent WASIp3 `LocalSet` actors inside each per-core
//! `SO_REUSEPORT` Tokio worker.

use std::cell::RefCell;
use std::future::poll_fn;
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Poll, Waker};
use std::time::Duration;

use anyhow::{Result, anyhow};
use bytes::Bytes;
use http::header::{HeaderName, HeaderValue};
use http::uri::{Authority, PathAndQuery, Scheme};
use http::{HeaderMap, Method};
use http_body_util::{BodyExt as _, Empty, Full};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use wasmtime::component::{Accessor, Component, Linker, ResourceTable};
use wasmtime::{
    AsContextMut, Config, Engine, InstanceAllocationStrategy, OptLevel, PoolingAllocationConfig,
    Store,
};
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};
use wasmtime_wasi_http::p3::bindings::{Service, ServicePre};
use wasmtime_wasi_http::{WasiHttpCtx, WasiHttpCtxView, WasiHttpView};

use crate::guard::{self, RunGuard};
use crate::imports::{SpinRouteMeta, is_spin_synthetic_header};
use crate::mailbox::{push_status_line, push_u64_decimal};
use crate::pool::{ComponentPoolConfig, RequestSlice};

/// Optional Spin factor app states available on the fast WASIp3 path.
#[derive(Clone, Default)]
pub struct FastFactorStates {
    pub sqlite: Option<spin_factor_sqlite::AppState>,
    pub variables: Option<spin_factor_variables::AppState>,
    pub key_value: Option<spin_factor_key_value::AppState>,
    pub outbound_networking: Option<spin_factor_outbound_networking::AppState>,
    pub outbound_pg: Option<
        spin_factor_outbound_pg::AppState<
            spin_factor_outbound_pg::client::PooledTokioClientFactory,
        >,
    >,
    pub outbound_mysql: Option<spin_factor_outbound_mysql::AppState>,
    pub outbound_redis: Option<spin_factor_outbound_redis::AppState>,
    pub outbound_http: Option<spin_factor_outbound_http::AppState>,
    pub outbound_http_self_origin: Option<spin_factor_outbound_http::SelfRequestOrigin>,
    pub outbound_http_interceptor:
        Option<Arc<dyn spin_factor_outbound_http::intercept::OutboundHttpInterceptor>>,
}

pub struct P3Host {
    table: ResourceTable,
    wasi: WasiCtx,
    http: WasiHttpCtx,
    sqlite: Option<spin_factor_sqlite::InstanceState>,
    variables: Option<spin_factor_variables::InstanceState>,
    key_value: Option<spin_factor_key_value::KeyValueDispatch>,
    outbound_pg: Option<
        spin_factor_outbound_pg::InstanceState<
            spin_factor_outbound_pg::client::PooledTokioClientFactory,
        >,
    >,
    outbound_mysql: Option<spin_factor_outbound_mysql::InstanceState>,
    outbound_redis: Option<spin_factor_outbound_redis::InstanceState>,
    outbound_http: Option<spin_factor_outbound_http::InstanceState>,
    guard: RunGuard,
}

/// Largest response body collected before it is sent. A larger one is streamed instead, so
/// what a response holds in host memory does not grow with what the guest writes.
const MAX_BUFFERED_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

impl P3Host {
    fn new(
        env: &[(String, String)],
        factors: &FastFactorStates,
        component_id: &str,
        worker_outbound_http: Option<&spin_factor_outbound_http::AppState>,
        worker_outbound_redis: Option<&spin_factor_outbound_redis::AppState>,
        max_run: Option<Duration>,
    ) -> Self {
        let mut builder = WasiCtxBuilder::new();
        for (k, v) in env {
            builder.env(k, v);
        }
        let net = factors
            .outbound_networking
            .as_ref()
            .zip(factors.variables.as_ref())
            .and_then(|(net, vars)| {
                net.build_component_networking_state(
                    component_id,
                    vars.expression_resolver().clone(),
                )
            });
        if let Some(n) = &net {
            let allow_tcp_udp = !n.allowed_hosts.is_empty();
            builder.allow_tcp(allow_tcp_udp);
            builder.allow_udp(allow_tcp_udp);
            let allowed_hosts = n.allowed_hosts.clone();
            let blocked_networks = n.blocked_networks.clone();
            builder.socket_addr_check(move |addr, addr_use| {
                let allowed_hosts = allowed_hosts.clone();
                let blocked_networks = blocked_networks.clone();
                Box::pin(async move {
                    match addr_use {
                        wasmtime_wasi::sockets::SocketAddrUse::TcpListen
                        | wasmtime_wasi::sockets::SocketAddrUse::TcpAccept
                        | wasmtime_wasi::sockets::SocketAddrUse::UdpReceive => false,
                        wasmtime_wasi::sockets::SocketAddrUse::TcpBind
                        | wasmtime_wasi::sockets::SocketAddrUse::TcpConnect
                        | wasmtime_wasi::sockets::SocketAddrUse::UdpBind
                        | wasmtime_wasi::sockets::SocketAddrUse::UdpSend => {
                            spin_factor_outbound_networking::check_socket_addr_use(
                                allowed_hosts,
                                blocked_networks,
                                addr,
                                addr_use,
                            )
                            .await
                            .is_ok()
                        }
                    }
                })
            });
        }
        let outbound_pg = net.as_ref().and_then(|n| {
            factors
                .outbound_pg
                .as_ref()
                .and_then(|pg| pg.build_instance_state(component_id, n.allowed_hosts.clone()))
        });
        let outbound_mysql = net.as_ref().and_then(|n| {
            factors
                .outbound_mysql
                .as_ref()
                .map(|my| my.build_instance_state(n.allowed_hosts.clone()))
        });
        let outbound_redis = net.as_ref().and_then(|n| {
            worker_outbound_redis
                .or(factors.outbound_redis.as_ref())
                .map(|r| {
                    r.build_instance_state(
                        component_id,
                        n.allowed_hosts.clone(),
                        n.blocked_networks.clone(),
                    )
                })
        });
        let outbound_http = net.as_ref().and_then(|n| {
            worker_outbound_http
                .or(factors.outbound_http.as_ref())
                .map(|h| {
                    h.build_instance_state(
                        n.allowed_hosts.clone(),
                        n.blocked_networks.clone(),
                        n.component_tls_configs.clone(),
                        factors.outbound_http_self_origin.clone(),
                        factors.outbound_http_interceptor.clone(),
                    )
                })
        });
        Self {
            table: ResourceTable::new(),
            wasi: builder.build(),
            http: WasiHttpCtx::new(),
            sqlite: factors
                .sqlite
                .as_ref()
                .map(|s| s.build_instance_state(component_id)),
            variables: factors
                .variables
                .as_ref()
                .map(|s| s.build_instance_state(component_id)),
            key_value: factors
                .key_value
                .as_ref()
                .map(|s| s.build_instance_state(component_id)),
            outbound_pg,
            outbound_mysql,
            outbound_redis,
            outbound_http,
            guard: RunGuard::new(max_run),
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
        if let Some(outbound) = self.outbound_http.as_mut() {
            return outbound.wasi_http_ctx_view(&mut self.table);
        }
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
    pub factors: FastFactorStates,
    pub max_reuse_count: usize,
    pub pool_capacity: usize,
    pub request_timeout: Option<Duration>,
    pub max_run: Option<Duration>,
}

/// One step of a streamed response body.
///
/// The body is complete only once `End` arrives: a channel that closes without it means the
/// guest's body failed part-way, and the client must not be told the response is whole.
pub enum BodyEvent {
    Data(Bytes),
    End,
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

    fn into_bytes(self) -> Bytes {
        match self {
            Self::Empty => Bytes::new(),
            Self::Single(b) => b,
            Self::Multi(v) => Bytes::from(v),
        }
    }
}

enum P3Outcome {
    Buffered(u16, HeaderMap, P3Body),
    Streaming {
        status: u16,
        headers: HeaderMap,
        rx: mpsc::Receiver<BodyEvent>,
    },
}

/// Public result of executing a WASIp3 request: either buffered into `out` or streaming chunks.
pub enum P3ExecResult {
    Buffered(u16, bool),
    Streaming {
        status: u16,
        headers: Vec<(String, Vec<u8>)>,
        rx: mpsc::Receiver<BodyEvent>,
    },
}

struct P3WorkItem {
    method: Method,
    scheme: Scheme,
    authority: Option<Authority>,
    path_and_query: Option<PathAndQuery>,
    headers: HeaderMap,
    body: Bytes,
}

/// Zero-allocation single-threaded IPC slot between `execute_wasip3` and its
/// `LocalSet` WASIp3 actor, replacing `mpsc::unbounded_channel` + per-request
/// `oneshot::channel` and recycling `HeaderMap` + `spin-client-addr` across requests.
struct LocalSlot {
    req: Option<P3WorkItem>,
    res: Option<Result<P3Outcome>>,
    closed: bool,
    actor_waker: Option<Waker>,
    caller_waker: Option<Waker>,
    reusable_headers: Option<HeaderMap>,
    cached_client_addr: Option<(SocketAddr, HeaderValue)>,
}

impl LocalSlot {
    fn new() -> Self {
        Self {
            req: None,
            res: None,
            closed: false,
            actor_waker: None,
            caller_waker: None,
            reusable_headers: Some(HeaderMap::with_capacity(16)),
            cached_client_addr: None,
        }
    }

    #[inline]
    fn send_reply(&mut self, outcome: Result<P3Outcome>) -> bool {
        if self.closed {
            return false;
        }
        self.res = Some(outcome);
        if let Some(w) = self.caller_waker.take() {
            w.wake();
        }
        true
    }
}

/// Handle to a persistent `LocalSet` actor running a single long-lived
/// `Store::run_concurrent` loop for this WASIp3 instance.
///
/// Dropping `P3Instance` marks the slot closed and wakes the actor so it exits
/// cleanly and returns its `Store` to Wasmtime's pooling allocator. When an
/// instance retires (reuse limit or error), `execute_wasip3` awaits `task` so
/// the pooling slot is released before the caller can instantiate a replacement.
pub struct P3Instance {
    slot: Rc<RefCell<LocalSlot>>,
    task: Option<tokio::task::JoinHandle<()>>,
    uses: usize,
}

impl Drop for P3Instance {
    fn drop(&mut self) {
        let mut s = self.slot.borrow_mut();
        s.closed = true;
        s.res = None;
        if let Some(w) = s.actor_waker.take() {
            w.wake();
        }
    }
}

impl P3Instance {
    async fn retire(&mut self) {
        {
            let mut s = self.slot.borrow_mut();
            s.closed = true;
            if let Some(w) = s.actor_waker.take() {
                w.wake();
            }
        }
        if let Some(handle) = self.task.take() {
            let _ = handle.await;
        }
    }
}

pub struct P3WorkerPool {
    compiled: Arc<WasiP3Compiled>,
    idle: Vec<P3Instance>,
    worker_outbound_http: Option<spin_factor_outbound_http::AppState>,
    worker_outbound_redis: Option<spin_factor_outbound_redis::AppState>,
}

impl P3WorkerPool {
    pub fn new(compiled: Arc<WasiP3Compiled>) -> Self {
        let worker_outbound_http = compiled
            .factors
            .outbound_http
            .as_ref()
            .map(|h| h.with_worker_http_clients());
        let worker_outbound_redis = compiled
            .factors
            .outbound_redis
            .as_ref()
            .map(|r| r.with_worker_connection_cache());
        Self {
            idle: Vec::with_capacity(compiled.pool_capacity.min(32)),
            compiled,
            worker_outbound_http,
            worker_outbound_redis,
        }
    }

    #[inline]
    pub fn worker_outbound_http(&self) -> Option<spin_factor_outbound_http::AppState> {
        self.worker_outbound_http.clone()
    }

    #[inline]
    pub fn worker_outbound_redis(&self) -> Option<spin_factor_outbound_redis::AppState> {
        self.worker_outbound_redis.clone()
    }

    #[inline]
    pub fn try_pop(&mut self) -> Option<P3Instance> {
        self.idle.pop()
    }

    pub async fn instantiate_from(
        compiled: &WasiP3Compiled,
        worker_outbound_http: Option<&spin_factor_outbound_http::AppState>,
        worker_outbound_redis: Option<&spin_factor_outbound_redis::AppState>,
    ) -> Result<P3Instance> {
        let mut store = Store::new(
            &compiled.engine,
            P3Host::new(
                &compiled.env,
                &compiled.factors,
                &compiled.component_id,
                worker_outbound_http,
                worker_outbound_redis,
                compiled.max_run,
            ),
        );
        guard::install(&mut store, |host| &host.guard);
        let clock = store.data().guard.clock();
        let request_timeout = compiled.request_timeout;
        let service = compiled
            .pre
            .instantiate_async(&mut store)
            .await
            .map_err(|e| anyhow!("wasip3 instantiate failed: {e:?}"))?;
        let slot = Rc::new(RefCell::new(LocalSlot::new()));
        let actor_slot = Rc::clone(&slot);

        let task = tokio::task::spawn_local(async move {
            // Re-enter `store.run_concurrent` every 4096 requests so we amortize
            // `ConcurrentState` setup/teardown while still periodically
            // reclaiming any per-session async tables inside Wasmtime.
            const CONCURRENT_BATCH: usize = 4096;
            loop {
                let mut batch_complete = false;
                let run_res = {
                    let run = std::pin::pin!(store.run_concurrent(async |accessor| {
                        for _ in 0..CONCURRENT_BATCH {
                            let item = poll_fn(|cx| {
                                let mut s = actor_slot.borrow_mut();
                                if let Some(item) = s.req.take() {
                                    Poll::Ready(Some(item))
                                } else if s.closed {
                                    Poll::Ready(None)
                                } else {
                                    s.actor_waker = Some(cx.waker().clone());
                                    Poll::Pending
                                }
                            })
                            .await;
                            let Some(item) = item else {
                                return;
                            };
                            let P3WorkItem {
                                method,
                                scheme,
                                authority,
                                path_and_query,
                                headers,
                                body,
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
                                request_timeout,
                                &actor_slot,
                            )
                            .await;
                            if failed {
                                return;
                            }
                        }
                        batch_complete = true;
                    }));
                    clock.track(run).await
                };
                if !batch_complete || run_res.is_err() {
                    let mut s = actor_slot.borrow_mut();
                    s.closed = true;
                    if let Some(w) = s.caller_waker.take() {
                        w.wake();
                    }
                    break;
                }
            }
        });

        Ok(P3Instance {
            slot,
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
    request_timeout: Option<Duration>,
    slot: &Rc<RefCell<LocalSlot>>,
) -> bool {
    let p3_req = accessor.with(|mut store| {
        store.data_mut().guard.begin_request(request_timeout);
        let field_map =
            wasmtime_wasi_http::FieldMap::new_immutable(store.data_mut().http().hooks, headers);
        if body.is_empty() {
            let (p3_req, _req_io) = wasmtime_wasi_http::p3::Request::new(
                method,
                Some(scheme),
                authority,
                path_and_query,
                field_map,
                None,
                Empty::<Bytes>::new(),
            );
            p3_req
        } else {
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
        }
    });

    let resp = match service.handle(accessor, p3_req).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            slot.borrow_mut()
                .send_reply(Err(anyhow!("wasip3 handler error: {e:?}")));
            return true;
        }
        Err(e) => {
            slot.borrow_mut()
                .send_reply(Err(anyhow!("wasip3 handle trap: {e:?}")));
            return true;
        }
    };
    let http_resp =
        match accessor.with(|mut store| resp.into_http(store.as_context_mut(), async { Ok(()) })) {
            Ok(r) => r,
            Err(e) => {
                slot.borrow_mut()
                    .send_reply(Err(anyhow!("wasip3 into_http: {e:?}")));
                return true;
            }
        };
    let (parts, mut resp_body) = http_resp.into_parts();

    // Collect the body so it can be sent with a content-length, unless the guest asked for a
    // stream or the body turns out to be too large to hold.
    let mut buffered = P3Body::Empty;
    if !is_streaming_response(&parts.headers) {
        let mut len = 0usize;
        loop {
            match resp_body.frame().await {
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        len = len.saturating_add(data.len());
                        buffered.push(data);
                    }
                    if len > MAX_BUFFERED_RESPONSE_BYTES {
                        break;
                    }
                }
                Some(Err(e)) => {
                    slot.borrow_mut()
                        .send_reply(Err(anyhow!("wasip3 body frame: {e:?}")));
                    return true;
                }
                None => {
                    slot.borrow_mut().send_reply(Ok(P3Outcome::Buffered(
                        parts.status.as_u16(),
                        parts.headers,
                        buffered,
                    )));
                    return false;
                }
            }
        }
    }

    // Bounded channel applies backpressure to slow readers, and `closed()` wakes immediately
    // if the client disconnects while the stream is idle.
    let (chunk_tx, chunk_rx) = mpsc::channel::<BodyEvent>(16);
    if !slot.borrow_mut().send_reply(Ok(P3Outcome::Streaming {
        status: parts.status.as_u16(),
        headers: parts.headers,
        rx: chunk_rx,
    })) {
        return false;
    }
    let buffered = buffered.into_bytes();
    if !buffered.is_empty() && chunk_tx.send(BodyEvent::Data(buffered)).await.is_err() {
        return false;
    }
    loop {
        let next_frame = tokio::select! {
            biased;
            _ = chunk_tx.closed() => return false,
            frame = resp_body.frame() => frame,
        };
        match next_frame {
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data()
                    && !data.is_empty()
                    && chunk_tx.send(BodyEvent::Data(data)).await.is_err()
                {
                    return false;
                }
            }
            Some(Err(e)) => {
                // Dropping the sender without `End` tells the writer the body is incomplete.
                tracing::debug!(?e, "wasip3 streaming body frame error");
                return true;
            }
            None => {
                let _ = chunk_tx.send(BodyEvent::End).await;
                return false;
            }
        }
    }
}

pub fn compile_wasip3(wasm_bytes: &[u8], cfg: ComponentPoolConfig) -> Result<Arc<WasiP3Compiled>> {
    compile_wasip3_with_factors(wasm_bytes, cfg, FastFactorStates::default())
}

pub fn compile_wasip3_with_sqlite(
    wasm_bytes: &[u8],
    cfg: ComponentPoolConfig,
    sqlite_app_state: Option<spin_factor_sqlite::AppState>,
) -> Result<Arc<WasiP3Compiled>> {
    compile_wasip3_with_factors(
        wasm_bytes,
        cfg,
        FastFactorStates {
            sqlite: sqlite_app_state,
            ..Default::default()
        },
    )
}

pub fn compile_wasip3_with_factors(
    wasm_bytes: &[u8],
    cfg: ComponentPoolConfig,
    factors: FastFactorStates,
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
    // Always on: it is what lets `guard` stop a guest that does not return.
    wcfg.epoch_interruption(true);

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
    guard::drive_epoch(&engine)
        .map_err(|e| anyhow!("failed to start the epoch ticker thread: {e}"))?;
    let cache_dir = default_p3_cache_dir();
    let component = load_or_compile_p3_component(&engine, wasm_bytes, cache_dir.as_ref())?;

    let mut linker: Linker<P3Host> = Linker::new(&engine);
    wasmtime_wasi::p2::add_to_linker_async(&mut linker)
        .map_err(|e| anyhow!("wasip3 linker p2: {e:?}"))?;
    wasmtime_wasi::p3::add_to_linker(&mut linker)
        .map_err(|e| anyhow!("wasip3 linker p3: {e:?}"))?;
    wasmtime_wasi_http::p3::add_to_linker(&mut linker)
        .map_err(|e| anyhow!("wasip3 linker http p3: {e:?}"))?;

    if factors.sqlite.is_some() {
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

    if factors.variables.is_some() {
        spin_world::v1::config::add_to_linker::<P3Host, spin_factor_variables::VariablesFactorData>(
            &mut linker,
            |host| host.variables.as_mut().expect("variables state initialized"),
        )
        .map_err(|e| anyhow!("wasip3 linker variables v1: {e:?}"))?;
        spin_world::v2::variables::add_to_linker::<
            P3Host,
            spin_factor_variables::VariablesFactorData,
        >(&mut linker, |host| {
            host.variables
                .as_mut()
                .expect("variables state initialized")
        })
        .map_err(|e| anyhow!("wasip3 linker variables v2: {e:?}"))?;
        spin_world::wasi::config::store::add_to_linker::<
            P3Host,
            spin_factor_variables::VariablesFactorData,
        >(&mut linker, |host| {
            host.variables
                .as_mut()
                .expect("variables state initialized")
        })
        .map_err(|e| anyhow!("wasip3 linker wasi:config: {e:?}"))?;
        spin_world::spin::variables::variables::add_to_linker::<
            P3Host,
            spin_factor_variables::VariablesFactorData,
        >(&mut linker, |host| {
            host.variables
                .as_mut()
                .expect("variables state initialized")
        })
        .map_err(|e| anyhow!("wasip3 linker variables v3: {e:?}"))?;
    }

    if factors.key_value.is_some() {
        spin_world::v1::key_value::add_to_linker::<
            P3Host,
            spin_factor_key_value::KeyValueFactorData,
        >(&mut linker, |host| {
            host.key_value.as_mut().expect("key_value state initialized")
        })
        .map_err(|e| anyhow!("wasip3 linker key_value v1: {e:?}"))?;
        spin_world::v2::key_value::add_to_linker::<
            P3Host,
            spin_factor_key_value::KeyValueFactorData,
        >(&mut linker, |host| {
            host.key_value.as_mut().expect("key_value state initialized")
        })
        .map_err(|e| anyhow!("wasip3 linker key_value v2: {e:?}"))?;
        spin_world::spin::key_value::key_value::add_to_linker::<
            P3Host,
            spin_factor_key_value::KeyValueFactorData,
        >(&mut linker, |host| {
            host.key_value
                .as_mut()
                .expect("key_value state initialized")
        })
        .map_err(|e| anyhow!("wasip3 linker key_value v3: {e:?}"))?;
        spin_world::wasi::keyvalue::store::add_to_linker::<
            P3Host,
            spin_factor_key_value::KeyValueFactorData,
        >(&mut linker, |host| {
            host.key_value
                .as_mut()
                .expect("key_value state initialized")
        })
        .map_err(|e| anyhow!("wasip3 linker wasi:keyvalue/store: {e:?}"))?;
        spin_world::wasi::keyvalue::batch::add_to_linker::<
            P3Host,
            spin_factor_key_value::KeyValueFactorData,
        >(&mut linker, |host| {
            host.key_value
                .as_mut()
                .expect("key_value state initialized")
        })
        .map_err(|e| anyhow!("wasip3 linker wasi:keyvalue/batch: {e:?}"))?;
        spin_world::wasi::keyvalue::atomics::add_to_linker::<
            P3Host,
            spin_factor_key_value::KeyValueFactorData,
        >(&mut linker, |host| {
            host.key_value
                .as_mut()
                .expect("key_value state initialized")
        })
        .map_err(|e| anyhow!("wasip3 linker wasi:keyvalue/atomics: {e:?}"))?;
    }

    let has_networking = factors.outbound_networking.is_some() && factors.variables.is_some();

    if has_networking && factors.outbound_pg.is_some() {
        type PgData = spin_factor_outbound_pg::PgFactorData<
            spin_factor_outbound_pg::client::PooledTokioClientFactory,
        >;
        spin_world::v1::postgres::add_to_linker::<P3Host, PgData>(&mut linker, |host| {
            host.outbound_pg.as_mut().expect("pg state initialized")
        })
        .map_err(|e| anyhow!("wasip3 linker pg v1: {e:?}"))?;
        spin_world::v2::postgres::add_to_linker::<P3Host, PgData>(&mut linker, |host| {
            host.outbound_pg.as_mut().expect("pg state initialized")
        })
        .map_err(|e| anyhow!("wasip3 linker pg v2: {e:?}"))?;
        spin_world::spin::postgres3_0_0::postgres::add_to_linker::<P3Host, PgData>(
            &mut linker,
            |host| host.outbound_pg.as_mut().expect("pg state initialized"),
        )
        .map_err(|e| anyhow!("wasip3 linker pg v3: {e:?}"))?;
        spin_world::spin::postgres4_2_0::postgres::add_to_linker::<P3Host, PgData>(
            &mut linker,
            |host| host.outbound_pg.as_mut().expect("pg state initialized"),
        )
        .map_err(|e| anyhow!("wasip3 linker pg v4: {e:?}"))?;
    }

    if has_networking && factors.outbound_mysql.is_some() {
        type MysqlData = spin_factor_outbound_mysql::MysqlFactorData<
            spin_factor_outbound_mysql::client::MysqlClient,
        >;
        spin_world::v1::mysql::add_to_linker::<P3Host, MysqlData>(&mut linker, |host| {
            host.outbound_mysql
                .as_mut()
                .expect("mysql state initialized")
        })
        .map_err(|e| anyhow!("wasip3 linker mysql v1: {e:?}"))?;
        spin_world::v2::mysql::add_to_linker::<P3Host, MysqlData>(&mut linker, |host| {
            host.outbound_mysql
                .as_mut()
                .expect("mysql state initialized")
        })
        .map_err(|e| anyhow!("wasip3 linker mysql v2: {e:?}"))?;
        spin_world::spin::mysql::mysql::add_to_linker::<P3Host, MysqlData>(&mut linker, |host| {
            host.outbound_mysql
                .as_mut()
                .expect("mysql state initialized")
        })
        .map_err(|e| anyhow!("wasip3 linker mysql v3: {e:?}"))?;
    }

    if has_networking && factors.outbound_redis.is_some() {
        spin_world::v1::redis::add_to_linker::<P3Host, spin_factor_outbound_redis::RedisFactorData>(
            &mut linker,
            |host| {
                host.outbound_redis
                    .as_mut()
                    .expect("redis state initialized")
            },
        )
        .map_err(|e| anyhow!("wasip3 linker redis v1: {e:?}"))?;
        spin_world::v2::redis::add_to_linker::<P3Host, spin_factor_outbound_redis::RedisFactorData>(
            &mut linker,
            |host| {
                host.outbound_redis
                    .as_mut()
                    .expect("redis state initialized")
            },
        )
        .map_err(|e| anyhow!("wasip3 linker redis v2: {e:?}"))?;
        spin_world::spin::redis::redis::add_to_linker::<
            P3Host,
            spin_factor_outbound_redis::RedisFactorData,
        >(&mut linker, |host| {
            host.outbound_redis
                .as_mut()
                .expect("redis state initialized")
        })
        .map_err(|e| anyhow!("wasip3 linker redis v3: {e:?}"))?;
    }

    if has_networking && factors.outbound_http.is_some() {
        wasmtime_wasi_http::p2::bindings::http::outgoing_handler::add_to_linker::<
            P3Host,
            wasmtime_wasi_http::WasiHttp,
        >(&mut linker, |host| host.http())
        .map_err(|e| anyhow!("wasip3 linker http p2 outgoing-handler: {e:?}"))?;
        wasmtime_wasi_http::p2::bindings::http::types::add_to_linker::<
            P3Host,
            wasmtime_wasi_http::WasiHttp,
        >(&mut linker, &Default::default(), |host| host.http())
        .map_err(|e| anyhow!("wasip3 linker http p2 types: {e:?}"))?;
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
        factors,
        max_reuse_count: cfg.max_reuse_count,
        pool_capacity: cfg.pool_capacity,
        request_timeout: cfg.request_timeout,
        max_run: cfg.max_run,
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
        h.update(b"spin-fast-http-p3-aot-v2:");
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

#[inline]
fn fast_header_name(name: &[u8]) -> Result<HeaderName, http::header::InvalidHeaderName> {
    if name.eq_ignore_ascii_case(b"host") {
        return Ok(http::header::HOST);
    }
    if name.eq_ignore_ascii_case(b"user-agent") {
        return Ok(http::header::USER_AGENT);
    }
    if name.eq_ignore_ascii_case(b"accept") {
        return Ok(http::header::ACCEPT);
    }
    if name.eq_ignore_ascii_case(b"accept-encoding") {
        return Ok(http::header::ACCEPT_ENCODING);
    }
    if name.eq_ignore_ascii_case(b"connection") {
        return Ok(http::header::CONNECTION);
    }
    if name.eq_ignore_ascii_case(b"content-type") {
        return Ok(http::header::CONTENT_TYPE);
    }
    if name.eq_ignore_ascii_case(b"content-length") {
        return Ok(http::header::CONTENT_LENGTH);
    }
    HeaderName::from_bytes(name)
}

#[inline]
fn static_or_parse_header_value(s: &str) -> Option<HeaderValue> {
    match s {
        "/..." => Some(HeaderValue::from_static("/...")),
        "/" => Some(HeaderValue::from_static("/")),
        _ => HeaderValue::from_str(s).ok(),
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
    let method = match req.method {
        b"GET" => Method::GET,
        b"POST" => Method::POST,
        b"HEAD" => Method::HEAD,
        b"PUT" => Method::PUT,
        b"DELETE" => Method::DELETE,
        other => Method::from_bytes(other).unwrap_or(Method::GET),
    };
    let scheme = if is_tls { Scheme::HTTPS } else { Scheme::HTTP };
    let target_str = std::str::from_utf8(req.target).unwrap_or("/");
    let path_and_query = PathAndQuery::try_from(target_str).ok();

    let (mut headers, cached_addr_hv) = {
        let mut s = inst.slot.borrow_mut();
        let h = s
            .reusable_headers
            .take()
            .unwrap_or_else(|| HeaderMap::with_capacity(16));
        let addr_hv = match &s.cached_client_addr {
            Some((a, hv)) if *a == client_addr => Some(hv.clone()),
            _ => {
                let hv = format_client_addr_header(client_addr);
                if let Some(ref v) = hv {
                    s.cached_client_addr = Some((client_addr, v.clone()));
                }
                hv
            }
        };
        (h, addr_hv)
    };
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
            if let (Ok(hn), Ok(hv)) = (fast_header_name(name), HeaderValue::from_bytes(value)) {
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

    // Standard Spin synthetic headers (zero-alloc static fast paths for common routes).
    let scheme_str = if is_tls { "https" } else { "http" };
    let host_str = authority
        .as_ref()
        .map(|a| a.as_str())
        .unwrap_or("localhost");
    if let Some(v) = format_full_url_header(scheme_str, host_str, target_str) {
        headers.insert(HeaderName::from_static("spin-full-url"), v);
    }
    let path_only = target_str.split('?').next().unwrap_or(target_str);
    // Stock Spin sends the trailing wildcard, which is empty for an exact route.
    let path_info = if meta.path_info_from_target {
        path_only
    } else {
        meta.path_info.as_str()
    };
    if let Some(v) = static_or_parse_header_value(path_info) {
        headers.insert(HeaderName::from_static("spin-path-info"), v);
    }
    if let Some(v) = static_or_parse_header_value(&meta.based_route) {
        headers.insert(HeaderName::from_static("spin-matched-route"), v);
    }
    if let Some(v) = static_or_parse_header_value(&meta.raw_route) {
        headers.insert(HeaderName::from_static("spin-raw-component-route"), v);
    }
    if let Some(v) = static_or_parse_header_value(&meta.component_route) {
        headers.insert(HeaderName::from_static("spin-component-route"), v);
    }
    headers.insert(
        HeaderName::from_static("spin-base-path"),
        HeaderValue::from_static("/"),
    );
    if let Some(v) = cached_addr_hv {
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

    let send_failed = {
        let mut s = inst.slot.borrow_mut();
        if s.closed {
            true
        } else {
            s.req = Some(P3WorkItem {
                method,
                scheme,
                authority,
                path_and_query,
                headers,
                body,
            });
            if let Some(w) = s.actor_waker.take() {
                w.wake();
            }
            false
        }
    };
    if send_failed {
        inst.retire().await;
        write_p3_error(out, 500, b"Internal Server Error");
        return P3ExecResult::Buffered(500, false);
    }

    let wait_outcome = poll_fn(|cx| {
        let mut s = inst.slot.borrow_mut();
        if let Some(outcome) = s.res.take() {
            Poll::Ready(Ok(outcome))
        } else if s.closed {
            Poll::Ready(Err(()))
        } else {
            s.caller_waker = Some(cx.waker().clone());
            Poll::Pending
        }
    });
    let res = match compiled.request_timeout {
        Some(dur) => match tokio::time::timeout(dur, wait_outcome).await {
            Ok(r) => r,
            Err(_) => {
                {
                    let mut s = inst.slot.borrow_mut();
                    s.closed = true;
                    s.res = None;
                }
                if let Some(handle) = inst.task.take() {
                    handle.abort();
                    let _ = handle.await;
                }
                write_p3_error(out, 504, b"Gateway Timeout");
                return P3ExecResult::Buffered(504, false);
            }
        },
        None => wait_outcome.await,
    };
    inst.uses += 1;
    let reusable = inst.uses < compiled.max_reuse_count;

    match res {
        Ok(Ok(P3Outcome::Buffered(status, mut resp_headers, p3_body))) => {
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
            if reusable {
                resp_headers.clear();
                inst.slot.borrow_mut().reusable_headers = Some(resp_headers);
            }
            P3ExecResult::Buffered(status, reusable)
        }
        Ok(Ok(P3Outcome::Streaming {
            status,
            headers: resp_headers,
            rx,
        })) => {
            // Do not return this instance to the pool while the actor is still streaming;
            // marking the slot closed ensures the actor exits cleanly once the stream finishes.
            {
                let mut s = inst.slot.borrow_mut();
                s.closed = true;
                if let Some(w) = s.actor_waker.take() {
                    w.wake();
                }
            }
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
        Err(()) => {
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
