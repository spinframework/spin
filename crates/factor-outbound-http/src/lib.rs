pub mod intercept;
pub mod runtime_config;
mod spin;
mod wasi;
pub mod wasi_2023_10_18;
pub mod wasi_2023_11_10;
pub mod wasi_2026_03_15;

use std::{net::SocketAddr, sync::Arc};

use anyhow::Context;
use http::{
    HeaderValue, Uri,
    uri::{Authority, Parts, PathAndQuery, Scheme},
};
use intercept::OutboundHttpInterceptor;
use runtime_config::RuntimeConfig;
use spin_factor_otel::OtelFactorState;
use spin_factor_outbound_networking::{
    ComponentTlsClientConfigs, ConnectionSemaphore, OutboundNetworkingFactor,
    build_connection_semaphore,
    config::{allowed_hosts::OutboundAllowedHosts, blocked_networks::BlockedNetworks},
};
use spin_factors::{
    ConfigureAppContext, Factor, FactorData, PrepareContext, RuntimeFactors, SelfInstanceBuilder,
    anyhow,
};
use wasmtime_wasi_http::WasiHttpCtx;

pub use wasmtime_wasi_http::p2::{
    HttpResult, bindings::http::types::ErrorCode, body::HyperOutgoingBody,
    types::HostFutureIncomingResponse,
};

#[derive(Default)]
pub struct OutboundHttpFactor {
    _priv: (),
}

impl Factor for OutboundHttpFactor {
    type RuntimeConfig = RuntimeConfig;
    type AppState = AppState;
    type InstanceBuilder = InstanceState;

    fn init<T: spin_factors::InitContext<Self>>(&mut self, ctx: &mut T) -> anyhow::Result<()> {
        ctx.link_bindings(spin_world::v1::http::add_to_linker::<_, FactorData<Self>>)?;
        wasi::add_to_linker(ctx)?;
        Ok(())
    }

    fn configure_app<T: RuntimeFactors>(
        &self,
        mut ctx: ConfigureAppContext<T, Self>,
    ) -> anyhow::Result<Self::AppState> {
        let config = ctx.take_runtime_config().unwrap_or_default();
        let networking = ctx.app_state::<OutboundNetworkingFactor>().ok();

        Ok(AppState {
            wasi_http_clients: wasi::HttpClients::new(config.connection_pooling_enabled),
            connection_pooling_enabled: config.connection_pooling_enabled,
            tcp_nodelay: config.tcp_nodelay,
            semaphore: build_connection_semaphore(
                networking,
                "http",
                config.max_concurrent_connections,
                config.wait_timeout,
            ),
        })
    }

    fn prepare<T: RuntimeFactors>(
        &self,
        mut ctx: PrepareContext<T, Self>,
    ) -> anyhow::Result<Self::InstanceBuilder> {
        let outbound_networking = ctx.instance_builder::<OutboundNetworkingFactor>()?;
        let allowed_hosts = outbound_networking.allowed_hosts();
        let blocked_networks = outbound_networking.blocked_networks();
        let component_tls_configs = outbound_networking.component_tls_configs();
        let otel = OtelFactorState::from_prepare_context(&mut ctx)?;
        let app_state = ctx.app_state();
        Ok(InstanceState {
            wasi_http_ctx: WasiHttpCtx::new(),
            hooks: InstanceHttpHooks {
                allowed_hosts,
                blocked_networks,
                component_tls_configs,
                tcp_nodelay: app_state.tcp_nodelay,
                self_request_origin: None,
                request_interceptor: None,
                spin_http_client: None,
                wasi_http_clients: app_state.wasi_http_clients.clone(),
                connection_pooling_enabled: app_state.connection_pooling_enabled,
                semaphore: app_state.semaphore.clone(),
                otel,
            },
        })
    }
}

pub struct InstanceState {
    wasi_http_ctx: WasiHttpCtx,
    hooks: InstanceHttpHooks,
}

struct InstanceHttpHooks {
    allowed_hosts: OutboundAllowedHosts,
    blocked_networks: BlockedNetworks,
    component_tls_configs: ComponentTlsClientConfigs,
    self_request_origin: Option<SelfRequestOrigin>,
    request_interceptor: Option<Arc<dyn OutboundHttpInterceptor>>,
    // Connection-pooling client for 'fermyon:spin/http' interface
    //
    // TODO: We could move this to `AppState` like the
    // `wasi:http/outgoing-handler` pool for consistency, although it's probably
    // not a high priority given that `fermyon:spin/http` is deprecated anyway.
    spin_http_client: Option<reqwest::Client>,
    // Connection pooling clients for `wasi:http/outgoing-handler` interface
    //
    // This is a clone of `AppState::wasi_http_clients`, meaning it is shared
    // among all instances of the app.
    wasi_http_clients: wasi::HttpClients,
    /// Whether connection pooling is enabled for this instance.
    connection_pooling_enabled: bool,
    /// Semaphore to limit concurrent outbound connections.
    semaphore: ConnectionSemaphore,
    /// Manages access to the OtelFactor state.
    otel: OtelFactorState,
    /// Enables TCP_NODELAY.
    tcp_nodelay: bool,
}

impl InstanceState {
    /// Sets the [`SelfRequestOrigin`] for this instance.
    ///
    /// This is used to handle outbound requests to relative URLs. If unset,
    /// those requests will fail.
    pub fn set_self_request_origin(&mut self, origin: SelfRequestOrigin) {
        self.hooks.self_request_origin = Some(origin);
    }

    /// Sets a [`OutboundHttpInterceptor`] for this instance.
    ///
    /// Returns an error if it has already been called for this instance.
    pub fn set_request_interceptor(
        &mut self,
        interceptor: impl OutboundHttpInterceptor + 'static,
    ) -> anyhow::Result<()> {
        if self.hooks.request_interceptor.is_some() {
            anyhow::bail!("set_request_interceptor can only be called once");
        }
        self.hooks.request_interceptor = Some(Arc::new(interceptor));
        Ok(())
    }

    /// Borrow a [`wasmtime_wasi_http::WasiHttpCtxView`] backed by Spin's outbound HTTP hooks.
    pub fn wasi_http_ctx_view<'a>(
        &'a mut self,
        table: &'a mut wasmtime::component::ResourceTable,
    ) -> wasmtime_wasi_http::WasiHttpCtxView<'a> {
        wasmtime_wasi_http::WasiHttpCtxView {
            ctx: &mut self.wasi_http_ctx,
            table,
            hooks: &mut self.hooks,
        }
    }
}

impl SelfInstanceBuilder for InstanceState {}

pub type Request = http::Request<wasmtime_wasi_http::p2::body::HyperOutgoingBody>;
pub type Response = http::Response<wasmtime_wasi_http::p2::body::HyperIncomingBody>;

/// SelfRequestOrigin indicates the base URI to use for "self" requests.
#[derive(Clone, Debug)]
pub struct SelfRequestOrigin {
    pub scheme: Scheme,
    pub authority: Authority,
}

impl SelfRequestOrigin {
    pub fn create(scheme: Scheme, auth: &str) -> anyhow::Result<Self> {
        Ok(SelfRequestOrigin {
            scheme,
            authority: auth
                .parse()
                .with_context(|| format!("address '{auth}' is not a valid authority"))?,
        })
    }

    pub fn from_uri(uri: &Uri) -> anyhow::Result<Self> {
        Ok(Self {
            scheme: uri.scheme().context("URI missing scheme")?.clone(),
            authority: uri.authority().context("URI missing authority")?.clone(),
        })
    }

    fn into_uri(self, path_and_query: Option<PathAndQuery>) -> Uri {
        let mut parts = Parts::default();
        parts.scheme = Some(self.scheme);
        parts.authority = Some(self.authority);
        parts.path_and_query = path_and_query;
        Uri::from_parts(parts).unwrap()
    }

    fn use_tls(&self) -> bool {
        self.scheme == Scheme::HTTPS
    }

    fn host_header(&self) -> HeaderValue {
        HeaderValue::from_str(self.authority.as_str()).unwrap()
    }
}

impl std::fmt::Display for SelfRequestOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}://{}", self.scheme, self.authority)
    }
}

#[derive(Clone)]
pub struct AppState {
    // Connection pooling clients for `wasi:http/outgoing-handler` interface
    wasi_http_clients: wasi::HttpClients,
    /// Whether connection pooling is enabled for this app.
    connection_pooling_enabled: bool,
    /// Enables TCP_NODELAY on connection sockets.
    tcp_nodelay: bool,
    /// Semaphore to limit concurrent outbound connections.
    semaphore: ConnectionSemaphore,
}

impl AppState {
    /// Returns a clone of this `AppState` backed by a fresh `HttpClients`
    /// connection pool when no global/factor connection semaphore limit is
    /// configured (eliminating cross-core Hyper pool mutex contention). When a
    /// connection limit is active, shares the parent `HttpClients` pool so idle
    /// sockets holding semaphore permits remain reusable across all workers.
    pub fn with_worker_http_clients(&self) -> Self {
        let wasi_http_clients = if self.semaphore.is_limited() {
            self.wasi_http_clients.clone()
        } else {
            wasi::HttpClients::new(self.connection_pooling_enabled)
        };
        Self {
            wasi_http_clients,
            connection_pooling_enabled: self.connection_pooling_enabled,
            tcp_nodelay: self.tcp_nodelay,
            semaphore: self.semaphore.clone(),
        }
    }

    /// Build a standalone Outbound HTTP [`InstanceState`] outside `FactorsExecutor`
    /// (used by `spin-fast-http` to preserve identical allowlist, blocked-networks,
    /// TLS, pooling, semaphore, and interceptor semantics).
    pub fn build_instance_state(
        &self,
        allowed_hosts: OutboundAllowedHosts,
        blocked_networks: BlockedNetworks,
        component_tls_configs: ComponentTlsClientConfigs,
        self_request_origin: Option<SelfRequestOrigin>,
        request_interceptor: Option<Arc<dyn OutboundHttpInterceptor>>,
    ) -> InstanceState {
        InstanceState {
            wasi_http_ctx: WasiHttpCtx::new(),
            hooks: InstanceHttpHooks {
                allowed_hosts,
                blocked_networks,
                component_tls_configs,
                tcp_nodelay: self.tcp_nodelay,
                self_request_origin,
                request_interceptor,
                spin_http_client: None,
                wasi_http_clients: self.wasi_http_clients.clone(),
                connection_pooling_enabled: self.connection_pooling_enabled,
                semaphore: self.semaphore.clone(),
                otel: OtelFactorState::default(),
            },
        }
    }
}

/// Removes IPs in the given [`BlockedNetworks`].
///
/// Returns [`ErrorCode::DestinationIpProhibited`] if all IPs are removed.
fn remove_blocked_addrs(
    blocked_networks: &BlockedNetworks,
    addrs: &mut Vec<SocketAddr>,
) -> Result<(), ErrorCode> {
    if addrs.is_empty() {
        return Ok(());
    }
    let blocked_addrs = blocked_networks.remove_blocked(addrs);
    if addrs.is_empty() && !blocked_addrs.is_empty() {
        tracing::error!(
            "error.type" = "destination_ip_prohibited",
            ?blocked_addrs,
            "all destination IP(s) prohibited by runtime config"
        );
        return Err(ErrorCode::DestinationIpProhibited);
    }
    Ok(())
}
