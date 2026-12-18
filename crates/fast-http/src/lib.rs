//! `spin-fast-http`: Share-nothing per-core `SO_REUSEPORT` Wasmtime core-module + Mailbox v2
//! HTTP engine for Spin.
//!
//! A fast path inside `spin-trigger-http::HttpServer`: `spin up` uses it when every HTTP
//! component of the app is eligible (WASIp2 core-module or mailbox components, and WASIp3
//! components) and otherwise serves the app with the standard executor. The manifest, CLI
//! and SDK are unchanged. See `FORK.md` at the repository root for where its behaviour
//! differs from the standard server, and `benchmarks/` for measurements.

mod compress;
mod crypto;
pub mod extract;
mod guard;
mod h2;
pub mod http1;
pub mod imports;
pub mod mailbox;
pub mod pool;
mod rng;
pub mod wasip3;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use spin_http_routes::{Router, TriggerLookupKey};
use tokio_rustls::TlsAcceptor;

pub use extract::{
    AnalyzedModule, FastAbi, FastFactorFlags, analyze_wasm, is_eligible_wasip3_component,
    is_eligible_wasip3_component_with_factors, is_eligible_wasip3_component_with_sqlite,
};
pub use http1::{CompiledEntry, PreformattedStaticResponse, SharedApp, run_workers};
pub use imports::SpinRouteMeta;
pub use pool::{CompiledComponent, ComponentPoolConfig};
pub use wasip3::{
    FastFactorStates, WasiP3Compiled, compile_wasip3, compile_wasip3_with_factors,
    compile_wasip3_with_sqlite,
};

/// Specification of one HTTP component for the fast engine.
pub struct FastComponentSpec {
    pub id: String,
    pub wasm_bytes: Vec<u8>,
    pub env: Vec<(String, String)>,
    pub allowed_outbound_hosts: Vec<String>,
}

/// Top-level configuration to build and run a [`FastHttpServer`].
pub struct FastHttpServerConfig {
    pub listen_addr: SocketAddr,
    pub threads: usize,
    pub router: Router,
    pub single_catchall_component: Option<(String, String)>,
    pub components: Vec<FastComponentSpec>,
    pub static_responses: HashMap<TriggerLookupKey, PreformattedStaticResponse>,
    pub app_info_json: Vec<u8>,
    pub tls_acceptor: Option<TlsAcceptor>,
    pub max_reuse_count: Option<usize>,
    pub request_timeout: Option<Duration>,
    /// WASIp3-only per-request timeout (honors `--request-timeout` without affecting WASIp2/core).
    pub wasip3_request_timeout: Option<Duration>,
    pub sqlite_app_state: Option<spin_factor_sqlite::AppState>,
    pub variables_app_state: Option<spin_factor_variables::AppState>,
    pub key_value_app_state: Option<spin_factor_key_value::AppState>,
    pub outbound_networking_app_state: Option<spin_factor_outbound_networking::AppState>,
    pub outbound_pg_app_state: Option<
        spin_factor_outbound_pg::AppState<
            spin_factor_outbound_pg::client::PooledTokioClientFactory,
        >,
    >,
    pub outbound_mysql_app_state: Option<spin_factor_outbound_mysql::AppState>,
    pub outbound_redis_app_state: Option<spin_factor_outbound_redis::AppState>,
    pub outbound_http_app_state: Option<spin_factor_outbound_http::AppState>,
    pub outbound_http_self_origin: Option<spin_factor_outbound_http::SelfRequestOrigin>,
    pub outbound_http_interceptor:
        Option<Arc<dyn spin_factor_outbound_http::intercept::OutboundHttpInterceptor>>,
}

/// A compiled, ready-to-serve fast HTTP server.
pub struct FastHttpServer {
    listen_addr: SocketAddr,
    threads: usize,
    shared: Arc<SharedApp>,
}

impl FastHttpServer {
    /// Attempts to build a [`FastHttpServer`] if ALL provided HTTP components are eligible:
    /// each is either a WASIp2 component whose core module imports only what this crate
    /// implements, or a WASIp3 component accepted by
    /// `is_eligible_wasip3_component_with_factors`. Returns `Ok(None)` if any component needs
    /// Spin's standard `FactorsExecutor` (e.g. WAGI, legacy Spin HTTP, unsupported imports).
    pub fn try_build(cfg: FastHttpServerConfig) -> Result<Option<Self>> {
        if std::env::var_os("SPIN_DISABLE_FAST_HTTP").is_some() {
            return Ok(None);
        }
        if cfg.components.is_empty() && cfg.static_responses.is_empty() {
            return Ok(None);
        }

        let mut compiled_map = HashMap::with_capacity(cfg.components.len());
        for spec in cfg.components {
            let pool_cfg = ComponentPoolConfig {
                id: spec.id.clone(),
                env: spec.env,
                allowed_outbound_hosts: spec.allowed_outbound_hosts,
                request_timeout: cfg.request_timeout,
                ..ComponentPoolConfig::default()
            };

            let has_networking =
                cfg.outbound_networking_app_state.is_some() && cfg.variables_app_state.is_some();
            let factor_flags = FastFactorFlags {
                sqlite: cfg.sqlite_app_state.is_some(),
                variables: cfg.variables_app_state.is_some(),
                key_value: cfg.key_value_app_state.is_some(),
                outbound_pg: has_networking && cfg.outbound_pg_app_state.is_some(),
                outbound_mysql: has_networking && cfg.outbound_mysql_app_state.is_some(),
                outbound_redis: has_networking && cfg.outbound_redis_app_state.is_some(),
                outbound_http: has_networking && cfg.outbound_http_app_state.is_some(),
            };
            if let Some(analyzed) = analyze_wasm(&spec.wasm_bytes)? {
                tracing::info!(
                    component = %spec.id,
                    abi = ?analyzed.abi,
                    needs_async = analyzed.needs_async,
                    "spin-fast-http: component eligible for the fast core engine"
                );
                // A component that passes analysis but cannot be compiled or linked here is
                // not an error for the app: the standard server may still run it.
                let compiled = match CompiledComponent::compile(
                    &analyzed,
                    pool_cfg.for_core(cfg.max_reuse_count),
                ) {
                    Ok(compiled) => compiled,
                    Err(err) => {
                        tracing::warn!(
                            component = %spec.id,
                            ?err,
                            "spin-fast-http: could not prepare component, falling back to standard Spin server"
                        );
                        return Ok(None);
                    }
                };
                compiled_map.insert(spec.id, CompiledEntry::Core(compiled));
            } else if is_eligible_wasip3_component_with_factors(&spec.wasm_bytes, factor_flags)? {
                tracing::info!(
                    component = %spec.id,
                    abi = "WasiP3",
                    sqlite = factor_flags.sqlite,
                    variables = factor_flags.variables,
                    key_value = factor_flags.key_value,
                    outbound_pg = factor_flags.outbound_pg,
                    outbound_mysql = factor_flags.outbound_mysql,
                    outbound_redis = factor_flags.outbound_redis,
                    outbound_http = factor_flags.outbound_http,
                    "spin-fast-http: component eligible for the fast WASIp3 engine"
                );
                let mut p3_pool_cfg = pool_cfg.for_wasip3(cfg.max_reuse_count);
                p3_pool_cfg.request_timeout =
                    match (cfg.request_timeout, cfg.wasip3_request_timeout) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (Some(a), None) => Some(a),
                        (None, Some(b)) => Some(b),
                        (None, None) => None,
                    };
                let compiled = match compile_wasip3_with_factors(
                    &spec.wasm_bytes,
                    p3_pool_cfg,
                    FastFactorStates {
                        sqlite: cfg.sqlite_app_state.clone(),
                        variables: cfg.variables_app_state.clone(),
                        key_value: cfg.key_value_app_state.clone(),
                        outbound_networking: cfg.outbound_networking_app_state.clone(),
                        outbound_pg: cfg.outbound_pg_app_state.clone(),
                        outbound_mysql: cfg.outbound_mysql_app_state.clone(),
                        outbound_redis: cfg.outbound_redis_app_state.clone(),
                        outbound_http: cfg.outbound_http_app_state.clone(),
                        outbound_http_self_origin: cfg.outbound_http_self_origin.clone(),
                        outbound_http_interceptor: cfg.outbound_http_interceptor.clone(),
                    },
                ) {
                    Ok(compiled) => compiled,
                    Err(err) => {
                        tracing::warn!(
                            component = %spec.id,
                            ?err,
                            "spin-fast-http: could not prepare component, falling back to standard Spin server"
                        );
                        return Ok(None);
                    }
                };
                compiled_map.insert(spec.id, CompiledEntry::WasiP3(compiled));
            } else {
                tracing::debug!(
                    component = %spec.id,
                    "spin-fast-http: component not eligible, falling back to standard Spin server"
                );
                return Ok(None);
            }
        }

        let single_catchall = cfg.single_catchall_component.map(|(id, raw_route)| {
            let r: Arc<str> = Arc::from(raw_route);
            let meta = SpinRouteMeta {
                raw_route: Arc::clone(&r),
                based_route: r,
                // As `RouteMatch::raw_route_or_prefix`: the route without its trailing wildcard.
                component_route: Arc::from(""),
                path_info: String::new(),
                path_info_from_target: true,
                named_wildcards: Vec::new(),
                client_addr: None,
                is_tls: cfg.tls_acceptor.is_some(),
            };
            (id, meta)
        });

        let shared = Arc::new(SharedApp {
            router: cfg.router,
            single_catchall,
            components: compiled_map,
            static_responses: cfg.static_responses,
            app_info_json: cfg.app_info_json,
            tls_acceptor: cfg.tls_acceptor,
        });

        Ok(Some(Self {
            listen_addr: cfg.listen_addr,
            threads: cfg.threads.max(1),
            shared,
        }))
    }

    /// Binds the primary `SO_REUSEPORT` listener and returns it along with the resolved address.
    pub fn bind_first(&self) -> Result<(std::net::TcpListener, SocketAddr)> {
        let listener = http1::bind_first_reuseport(self.listen_addr)?;
        let addr = listener.local_addr()?;
        Ok((listener, addr))
    }

    /// Runs the share-nothing per-core `SO_REUSEPORT` worker pool using a pre-bound listener
    /// and exits cleanly when `shutdown` is signaled.
    pub fn serve_blocking_with_first_and_shutdown(
        self,
        first_listener: std::net::TcpListener,
        shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> Result<()> {
        http1::run_workers_with_first_and_shutdown(
            first_listener,
            self.threads,
            self.shared,
            shutdown,
        )
    }

    /// Runs the share-nothing per-core `SO_REUSEPORT` worker pool using a pre-bound listener.
    pub fn serve_blocking_with_first(self, first_listener: std::net::TcpListener) -> Result<()> {
        http1::run_workers_with_first(first_listener, self.threads, self.shared)
    }

    /// Runs the share-nothing per-core `SO_REUSEPORT` worker pool (blocks until shutdown).
    pub fn serve_blocking(self) -> Result<()> {
        run_workers(self.listen_addr, self.threads, self.shared)
    }
}

/// Detects the effective worker thread count from `SPIN_FAST_THREADS`, Linux cgroup quotas,
/// or `available_parallelism`.
pub fn detect_worker_threads() -> usize {
    if let Ok(val) = std::env::var("SPIN_FAST_THREADS")
        && let Ok(n) = val.parse::<usize>()
        && n > 0
    {
        return n;
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}
