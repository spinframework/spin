//! Wasmtime 51 core-module engine, pooling allocator, and share-nothing per-worker instance pool.

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use anyhow::{Context as _, Result};
use wasmtime::{
    Config, Engine, Instance, InstanceAllocationStrategy, Linker, Memory, Module, OptLevel,
    PoolingAllocationConfig, Store, StoreLimitsBuilder, TypedFunc,
};

use crate::extract::{AnalyzedModule, FastAbi, compile_or_load_cached};
use crate::imports::{Host, INCOMING_REQUEST, RESPONSE_OUTPARAM, SpinRouteMeta, register_imports};
use crate::mailbox::{LaravelMailbox, LeanMailbox, write_simple_error};

const DEFAULT_MAX_MEMORY_BYTES: usize = 128 * 1024 * 1024;
// Keeping actors for more than the standard executor's 128 requests improved
// measured no-op WASIp3 throughput from ~129k to ~145k req/s on the local
// four-core benchmark. 1,024 retains that throughput while bounding how long
// guest linear memory and globals can accumulate before recycling.
const DEFAULT_WASIP3_MAX_REUSE_COUNT: usize = 1_024;
const DEFAULT_MAX_REUSE_COUNT: usize = 128;
const EPOCH_TICK: Duration = Duration::from_millis(10);

/// Configuration for a single compiled fast HTTP component.
#[derive(Clone, Debug)]
pub struct ComponentPoolConfig {
    pub id: String,
    pub env: Vec<(String, String)>,
    pub allowed_outbound_hosts: Vec<String>,
    pub max_memory_bytes: usize,
    pub max_reuse_count: usize,
    pub request_timeout: Option<Duration>,
    pub pool_capacity: usize,
}

impl Default for ComponentPoolConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            env: Vec::new(),
            allowed_outbound_hosts: Vec::new(),
            max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
            max_reuse_count: DEFAULT_MAX_REUSE_COUNT,
            request_timeout: None,
            pool_capacity: 64,
        }
    }
}

impl ComponentPoolConfig {
    pub(crate) fn for_core(mut self, reuse: Option<usize>) -> Self {
        self.max_reuse_count = reuse.unwrap_or(DEFAULT_MAX_REUSE_COUNT);
        self
    }

    pub(crate) fn for_wasip3(mut self, reuse: Option<usize>) -> Self {
        self.max_reuse_count = reuse.unwrap_or(DEFAULT_WASIP3_MAX_REUSE_COUNT);
        self
    }
}

#[test]
fn reuse_defaults_are_engine_specific_and_explicit_limits_win() {
    let config = ComponentPoolConfig::default();
    assert_eq!(config.clone().for_core(None).max_reuse_count, 128);
    assert_eq!(config.clone().for_wasip3(None).max_reuse_count, 1024);
    for limit in [1, 64, 128, 512] {
        assert_eq!(config.clone().for_core(Some(limit)).max_reuse_count, limit);
        assert_eq!(
            config.clone().for_wasip3(Some(limit)).max_reuse_count,
            limit
        );
    }
}

/// Shared compiled engine + module + linker for one component (cloned as `Arc` across workers).
pub struct CompiledComponent {
    pub engine: Engine,
    pub module: Module,
    pub linker: Linker<Host>,
    pub abi: FastAbi,
    pub needs_async: bool,
    pub env: Vec<(String, String)>,
    pub allowed_outbound_hosts: Arc<Vec<String>>,
    pub max_memory_bytes: usize,
    pub max_reuse_count: usize,
    pub request_timeout: Option<Duration>,
    pub epoch_enabled: bool,
    pub pool_capacity: usize,
}

impl CompiledComponent {
    /// Compiles (or loads from AOT `.cwasm` cache) an analyzed core module.
    pub fn compile(analyzed: &AnalyzedModule, cfg: ComponentPoolConfig) -> Result<Arc<Self>> {
        let epoch_enabled = cfg.request_timeout.is_some();
        // Only enable Wasmtime async fibers when the module both imports poll/outbound HTTP
        // AND is actually permitted to make outbound HTTP requests. When outbound hosts are
        // empty, outbound HTTP is denied synchronously and we can use zero-fiber `TypedFunc::call`.
        let effective_async = analyzed.needs_async && !cfg.allowed_outbound_hosts.is_empty();

        let mut wcfg = Config::new();
        wcfg.cranelift_opt_level(OptLevel::Speed);
        wcfg.wasm_simd(true);
        wcfg.wasm_relaxed_simd(true);
        wcfg.parallel_compilation(true);
        wcfg.memory_init_cow(true);
        wcfg.debug_info(false);
        wcfg.epoch_interruption(epoch_enabled);

        let max_instances = u32::try_from(cfg.pool_capacity.max(64) * 8).unwrap_or(512);
        let mut pool = PoolingAllocationConfig::default();
        pool.total_core_instances(max_instances)
            .total_memories(max_instances)
            .total_tables(max_instances * 2)
            .total_stacks(if effective_async { max_instances } else { 0 })
            .max_memory_size(cfg.max_memory_bytes)
            .linear_memory_keep_resident(2 * 1024 * 1024);
        wcfg.allocation_strategy(InstanceAllocationStrategy::Pooling(pool));

        let engine = Engine::new(&wcfg)
            .map_err(|e| anyhow::anyhow!("failed to build Wasmtime engine: {e}"))?;
        let module = compile_or_load_cached(&engine, &analyzed.core_bytes, epoch_enabled)?;

        let mut linker = Linker::new(&engine);
        register_imports(
            &mut linker,
            &module,
            &analyzed.import_modules,
            effective_async,
        )
        .map_err(|e| anyhow::anyhow!("failed to register spin-fast-http host imports: {e}"))?;

        // Resolve every import now. The analysis allowlist is broader than what is linked
        // (e.g. any `wasi_snapshot_preview1` name), and a module with an unlinked import
        // would otherwise fail to instantiate on every request. Failing here lets
        // `FastHttpServer::try_build` hand the app to the standard server instead.
        linker.instantiate_pre(&module).map_err(|e| {
            anyhow::anyhow!("core module imports are not all linked by spin-fast-http: {e}")
        })?;

        if epoch_enabled {
            let eng = engine.clone();
            std::thread::Builder::new()
                .name(format!("spin-fast-epoch-{}", cfg.id))
                .spawn(move || {
                    loop {
                        std::thread::sleep(EPOCH_TICK);
                        eng.increment_epoch();
                    }
                })
                .ok();
        }

        Ok(Arc::new(Self {
            engine,
            module,
            linker,
            abi: analyzed.abi.clone(),
            needs_async: effective_async,
            env: cfg.env,
            allowed_outbound_hosts: Arc::new(cfg.allowed_outbound_hosts),
            max_memory_bytes: cfg.max_memory_bytes,
            max_reuse_count: cfg.max_reuse_count,
            request_timeout: cfg.request_timeout,
            epoch_enabled,
            pool_capacity: cfg.pool_capacity,
        }))
    }
}

enum GuestHandle {
    Lean {
        handle: TypedFunc<(u32, u32), ()>,
        mailbox: Option<LeanMailbox>,
    },
    Laravel(LaravelMailbox),
    DirectWasi {
        handle: TypedFunc<(u32, u32), ()>,
    },
}

/// A single warm Wasmtime core instance owned exclusively by one worker thread.
pub struct GuestInstance {
    store: Store<Host>,
    memory: Memory,
    handle: GuestHandle,
    uses: usize,
}

impl GuestInstance {
    /// Synchronous zero-fiber execution path (used when `!compiled.needs_async`).
    /// Never clones `SpinRouteMeta` on the `LeanMailbox` or `LaravelMailbox` fast paths!
    #[inline]
    pub fn execute_sync(
        &mut self,
        compiled: &CompiledComponent,
        req: RequestSlice<'_>,
        meta: &SpinRouteMeta,
        client_addr: std::net::SocketAddr,
        is_tls: bool,
        out: &mut Vec<u8>,
    ) -> (u16, bool) {
        let RequestSlice {
            method,
            target,
            raw_headers,
            body,
        } = req;
        if compiled.epoch_enabled
            && let Some(timeout) = compiled.request_timeout
        {
            let ticks = (timeout.as_millis() / EPOCH_TICK.as_millis()).max(1) as u64;
            self.store.set_epoch_deadline(ticks);
        }

        self.uses += 1;

        match &self.handle {
            GuestHandle::Laravel(mb) => {
                match mb.dispatch(
                    &mut self.store,
                    self.memory,
                    method,
                    target,
                    raw_headers,
                    body,
                    is_tls,
                    out,
                ) {
                    Ok(status) => (status, self.uses < compiled.max_reuse_count),
                    Err(err) => {
                        tracing::error!(?err, "spin-fast-http: laravel_mailbox guest error");
                        write_simple_error(out, 500, b"Internal Server Error");
                        (500, false)
                    }
                }
            }
            GuestHandle::Lean { handle, mailbox } => {
                let placed = if let Some(mb) = *mailbox {
                    let data = self.memory.data_mut(&mut self.store);
                    mb.put_request(data, method, target, raw_headers, Some(body))
                } else {
                    Default::default()
                };

                if !(placed.direct && placed.headers && placed.body) {
                    let mut m = meta.clone();
                    m.client_addr = Some(client_addr);
                    m.is_tls = is_tls;
                    self.store
                        .data_mut()
                        .reset_for_request(method, target, raw_headers, body, m);
                } else {
                    self.store.data_mut().reset_for_placed_request();
                }

                if let Err(err) =
                    handle.call(&mut self.store, (INCOMING_REQUEST, RESPONSE_OUTPARAM))
                {
                    tracing::error!(?err, "spin-fast-http: lean:mailbox guest error");
                    write_simple_error(out, 500, b"Internal Server Error");
                    return (500, false);
                }

                if let Some(mb) = *mailbox {
                    let data = self.memory.data_mut(&mut self.store);
                    match mb.write_reply(data, method, out) {
                        Ok(true) => return (200, self.uses < compiled.max_reuse_count),
                        Ok(false) => {}
                        Err(err) => {
                            tracing::error!(?err, "spin-fast-http: invalid mailbox reply");
                            write_simple_error(out, 500, b"Internal Server Error");
                            return (500, false);
                        }
                    }
                }

                let status = self.store.data().format_response_into(method, out);
                (status, self.uses < compiled.max_reuse_count)
            }
            GuestHandle::DirectWasi { handle } => {
                let mut m = meta.clone();
                m.client_addr = Some(client_addr);
                m.is_tls = is_tls;
                self.store
                    .data_mut()
                    .reset_for_request(method, target, raw_headers, body, m);

                if let Err(err) =
                    handle.call(&mut self.store, (INCOMING_REQUEST, RESPONSE_OUTPARAM))
                {
                    tracing::error!(?err, "spin-fast-http: direct wasi:http guest error");
                    write_simple_error(out, 500, b"Internal Server Error");
                    return (500, false);
                }

                let status = self.store.data().format_response_into(method, out);
                (status, self.uses < compiled.max_reuse_count)
            }
        }
    }
}

/// Share-nothing per-worker instance pool (`!Send` — zero mutexes or atomics on the hot path).
pub struct WorkerPool {
    compiled: Arc<CompiledComponent>,
    idle: Vec<GuestInstance>,
}

impl WorkerPool {
    pub fn new(compiled: Arc<CompiledComponent>) -> Self {
        let cap = compiled.pool_capacity;
        Self {
            compiled,
            idle: Vec::with_capacity(cap),
        }
    }

    /// Pops a warm instance from the local idle pool without awaiting.
    #[inline]
    pub fn try_pop(&mut self) -> Option<GuestInstance> {
        self.idle.pop()
    }

    pub fn checkin(&mut self, inst: GuestInstance) {
        if inst.uses < self.compiled.max_reuse_count
            && self.idle.len() < self.compiled.pool_capacity
        {
            self.idle.push(inst);
        }
    }

    /// Instantiates a fresh guest instance from `compiled` without holding a pool borrow.
    pub async fn instantiate_from(compiled: &CompiledComponent) -> Result<GuestInstance> {
        let limits = StoreLimitsBuilder::new()
            .memory_size(compiled.max_memory_bytes)
            .build();
        let host = Host::new(
            limits,
            compiled.env.clone(),
            Arc::clone(&compiled.allowed_outbound_hosts),
        );
        let mut store = Store::new(&compiled.engine, host);
        store.limiter(|h| &mut h.limits);

        let instance: Instance = if compiled.needs_async {
            compiled
                .linker
                .instantiate_async(&mut store, &compiled.module)
                .await
                .map_err(|e| anyhow::anyhow!("failed to instantiate core module (async): {e}"))?
        } else {
            compiled
                .linker
                .instantiate(&mut store, &compiled.module)
                .map_err(|e| anyhow::anyhow!("failed to instantiate core module (sync): {e}"))?
        };

        let memory = instance
            .get_memory(&mut store, "memory")
            .context("core module missing `memory` export")?;
        let realloc = instance
            .get_typed_func::<(u32, u32, u32, u32), u32>(&mut store, "cabi_realloc")
            .ok();
        store.data_mut().memory = Some(memory);
        store.data_mut().realloc = realloc;

        let handle = match &compiled.abi {
            FastAbi::LaravelMailbox => {
                let mb = LaravelMailbox::find_sync(&instance, &mut store, memory)?;
                GuestHandle::Laravel(mb)
            }
            FastAbi::LeanMailbox { handle_export } => {
                let h = instance
                    .get_typed_func::<(u32, u32), ()>(&mut store, handle_export)
                    .map_err(|e| anyhow::anyhow!("missing export `{handle_export}`: {e}"))?;
                let mb = if compiled.needs_async {
                    LeanMailbox::find_async(&instance, &mut store, memory).await?
                } else {
                    LeanMailbox::find_sync(&instance, &mut store, memory)?
                };
                GuestHandle::Lean {
                    handle: h,
                    mailbox: mb,
                }
            }
            FastAbi::DirectWasiHttp { handle_export } => {
                let h = instance
                    .get_typed_func::<(u32, u32), ()>(&mut store, handle_export)
                    .map_err(|e| anyhow::anyhow!("missing export `{handle_export}`: {e}"))?;
                GuestHandle::DirectWasi { handle: h }
            }
        };

        Ok(GuestInstance {
            store,
            memory,
            handle,
            uses: 0,
        })
    }
}

/// Borrowed HTTP/1.1 request slice passed to [`execute_request`].
pub struct RequestSlice<'a> {
    pub method: &'a [u8],
    pub target: &'a [u8],
    pub raw_headers: &'a [u8],
    pub body: &'a [u8],
}

/// Executes one HTTP request on `inst`, writing the full HTTP/1.1 wire response into `out`.
///
/// Returns `(status, reusable)` where `reusable` is `false` if the instance trapped or
/// timed out and must be discarded.
pub async fn execute_request(
    compiled: &CompiledComponent,
    inst: &mut GuestInstance,
    req: RequestSlice<'_>,
    meta: SpinRouteMeta,
    out: &mut Vec<u8>,
) -> (u16, bool) {
    let RequestSlice {
        method,
        target,
        raw_headers,
        body,
    } = req;
    if compiled.epoch_enabled
        && let Some(timeout) = compiled.request_timeout
    {
        let ticks = (timeout.as_millis() / EPOCH_TICK.as_millis()).max(1) as u64;
        inst.store.set_epoch_deadline(ticks);
    }

    inst.uses += 1;

    match &inst.handle {
        GuestHandle::Laravel(mb) => {
            match mb.dispatch(
                &mut inst.store,
                inst.memory,
                method,
                target,
                raw_headers,
                body,
                meta.is_tls,
                out,
            ) {
                Ok(status) => (status, true),
                Err(err) => {
                    tracing::error!(?err, "spin-fast-http: laravel_mailbox guest error");
                    write_simple_error(out, 500, b"Internal Server Error");
                    (500, false)
                }
            }
        }
        GuestHandle::Lean { handle, mailbox } => {
            let placed = if let Some(mb) = *mailbox {
                let data = inst.memory.data_mut(&mut inst.store);
                mb.put_request(data, method, target, raw_headers, Some(body))
            } else {
                Default::default()
            };

            // Only copy the request into the Host fallback buffers when something didn't fit
            // in the mailbox.
            if !(placed.direct && placed.headers && placed.body) {
                inst.store
                    .data_mut()
                    .reset_for_request(method, target, raw_headers, body, meta);
            } else {
                inst.store.data_mut().reset_for_placed_request();
            }

            let call_res = call_wasi_handler(compiled, &mut inst.store, handle).await;
            if let Err(err) = call_res {
                tracing::error!(?err, "spin-fast-http: lean:mailbox guest error");
                write_simple_error(out, 500, b"Internal Server Error");
                return (500, false);
            }

            if let Some(mb) = *mailbox {
                let data = inst.memory.data_mut(&mut inst.store);
                match mb.write_reply(data, method, out) {
                    Ok(true) => return (200, true),
                    Ok(false) => {}
                    Err(err) => {
                        tracing::error!(?err, "spin-fast-http: invalid mailbox reply");
                        write_simple_error(out, 500, b"Internal Server Error");
                        return (500, false);
                    }
                }
            }

            // Guest fell back to `wasi:http` imports.
            let status = inst.store.data().format_response_into(method, out);
            (status, true)
        }
        GuestHandle::DirectWasi { handle } => {
            inst.store
                .data_mut()
                .reset_for_request(method, target, raw_headers, body, meta);

            let call_res = call_wasi_handler(compiled, &mut inst.store, handle).await;
            if let Err(err) = call_res {
                tracing::error!(?err, "spin-fast-http: direct wasi:http guest error");
                write_simple_error(out, 500, b"Internal Server Error");
                return (500, false);
            }

            let status = inst.store.data().format_response_into(method, out);
            (status, true)
        }
    }
}

/// Calls `wasi:http/incoming-handler#handle(INCOMING_REQUEST, RESPONSE_OUTPARAM)` with:
/// - Zero fiber overhead when `!compiled.needs_async` (`TypedFunc::call`)
/// - First-poll `Waker::noop()` bypass when `compiled.needs_async` so synchronous mailbox
///   requests skip Tokio's timer wheel completely!
#[inline]
async fn call_wasi_handler(
    compiled: &CompiledComponent,
    store: &mut Store<Host>,
    handle: &TypedFunc<(u32, u32), ()>,
) -> Result<()> {
    if !compiled.needs_async {
        return handle
            .call(store, (INCOMING_REQUEST, RESPONSE_OUTPARAM))
            .map_err(anyhow::Error::from);
    }

    let fut = handle.call_async(store, (INCOMING_REQUEST, RESPONSE_OUTPARAM));
    let mut fut = pin!(fut);

    // First-poll sync bypass: if the guest completes without awaiting any timer/outbound I/O,
    // we never touch Tokio's timer wheel or reactor.
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    if let Poll::Ready(res) = fut.as_mut().poll(&mut cx) {
        return res.map_err(anyhow::Error::from);
    }

    if let Some(timeout) = compiled.request_timeout {
        match tokio::time::timeout(timeout, fut).await {
            Ok(res) => res.map_err(anyhow::Error::from),
            Err(_) => anyhow::bail!("request timed out after {timeout:?}"),
        }
    } else {
        fut.await.map_err(anyhow::Error::from)
    }
}
