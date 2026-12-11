//! Share-nothing per-core WASI Preview 3 (`wasi:http/handler@0.3.*`) engine.
//!
//! Bypasses Hyper, `BoxBody`, `tracing::instrument`, `CallHook`, `HashSet` header rebuilding,
//! and global `ProxyHandler` lock contention by running a warm pool of reusable WASIp3
//! `Store<P3Host>` + `Service` instances inside each per-core `SO_REUSEPORT` Tokio `LocalSet`.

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
use wasmtime::component::{Component, Linker, ResourceTable};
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
}

impl P3Host {
    fn new(env: &[(String, String)]) -> Self {
        let mut builder = WasiCtxBuilder::new();
        for (k, v) in env {
            builder.env(k, v);
        }
        Self {
            table: ResourceTable::new(),
            wasi: builder.build(),
            http: WasiHttpCtx::new(),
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
    pub env: Arc<Vec<(String, String)>>,
    pub max_reuse_count: usize,
    pub pool_capacity: usize,
}

pub struct P3Instance {
    store: Store<P3Host>,
    service: Service,
    uses: usize,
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
        let mut store = Store::new(&compiled.engine, P3Host::new(&compiled.env));
        let service = compiled
            .pre
            .instantiate_async(&mut store)
            .await
            .map_err(|e| anyhow!("wasip3 instantiate failed: {e:?}"))?;
        Ok(P3Instance {
            store,
            service,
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

pub fn compile_wasip3(wasm_bytes: &[u8], cfg: ComponentPoolConfig) -> Result<Arc<WasiP3Compiled>> {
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

    let instance_pre = linker
        .instantiate_pre(&component)
        .map_err(|e| anyhow!("wasip3 instantiate_pre: {e:?}"))?;
    let pre =
        ServicePre::new(instance_pre).map_err(|e| anyhow!("wasip3 ServicePre::new: {e:?}"))?;

    Ok(Arc::new(WasiP3Compiled {
        engine,
        pre,
        env: Arc::new(cfg.env),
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

pub async fn execute_wasip3(
    compiled: &WasiP3Compiled,
    inst: &mut P3Instance,
    req: RequestSlice<'_>,
    meta: &SpinRouteMeta,
    client_addr: SocketAddr,
    is_tls: bool,
    out: &mut Vec<u8>,
) -> (u16, bool) {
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

    // Standard Spin synthetic headers.
    let scheme_str = if is_tls { "https" } else { "http" };
    let host_str = authority
        .as_ref()
        .map(|a| a.as_str())
        .unwrap_or("localhost");
    let full_url = format!("{scheme_str}://{host_str}{target_str}");
    let path_only = target_str.split('?').next().unwrap_or(target_str);
    let path_info = if meta.path_info.is_empty() {
        path_only
    } else {
        meta.path_info.as_str()
    };
    if let Ok(v) = HeaderValue::from_str(&full_url) {
        headers.insert(HeaderName::from_static("spin-full-url"), v);
    }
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
    if let Ok(v) = HeaderValue::from_str(&client_addr.to_string()) {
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

    let field_map =
        wasmtime_wasi_http::FieldMap::new_immutable(inst.store.data_mut().http().hooks, headers);
    let body = Full::new(Bytes::copy_from_slice(req.body));
    let (p3_req, _req_io) = wasmtime_wasi_http::p3::Request::new(
        method,
        Some(scheme),
        authority,
        path_and_query,
        field_map,
        None,
        body,
    );

    let service = &inst.service;
    let res = inst
        .store
        .run_concurrent(async move |accessor| -> Result<(u16, HeaderMap, Vec<u8>)> {
            let resp = service
                .handle(accessor, p3_req)
                .await
                .map_err(|e| anyhow!("wasip3 handle trap: {e:?}"))?
                .map_err(|e| anyhow!("wasip3 handler error: {e:?}"))?;
            let http_resp = accessor
                .with(|mut store| resp.into_http(store.as_context_mut(), async { Ok(()) }))
                .map_err(|e| anyhow!("wasip3 into_http: {e:?}"))?;
            let (parts, mut body) = http_resp.into_parts();
            let mut out_body = Vec::new();
            while let Some(frame) = body.frame().await {
                let frame = frame.map_err(|e| anyhow!("wasip3 body frame: {e:?}"))?;
                if let Ok(data) = frame.into_data() {
                    out_body.extend_from_slice(&data);
                }
            }
            Ok((parts.status.as_u16(), parts.headers, out_body))
        })
        .await;

    inst.uses += 1;
    let reusable = inst.uses < compiled.max_reuse_count;

    match res {
        Ok(Ok((status, resp_headers, body_bytes))) => {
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
            out.extend_from_slice(&body_bytes);
            (status, reusable)
        }
        Ok(Err(err)) => {
            tracing::error!(?err, "spin-fast-http: wasip3 request error");
            write_p3_error(out, 500, b"Internal Server Error");
            (500, false)
        }
        Err(err) => {
            tracing::error!(?err, "spin-fast-http: wasip3 run_concurrent trap");
            write_p3_error(out, 500, b"Internal Server Error");
            (500, false)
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
