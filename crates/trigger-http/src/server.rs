use std::{
    collections::HashMap,
    io::{ErrorKind, IsTerminal},
    marker::PhantomData,
    net::SocketAddr,
    pin::Pin,
    sync::{Arc, OnceLock, Weak},
    task::{Context, Poll},
    time::{Duration, Instant},
};

use anyhow::{Context as _, bail};
use http::{
    Request, Response, StatusCode, Uri,
    uri::{Authority, Scheme},
};
use http_body_util::BodyExt;
use hyper::{
    body::{Bytes, Incoming},
    service::service_fn,
};
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder,
};
use pin_project_lite::pin_project;
use rand::RngExt;
use spin_app::{APP_DESCRIPTION_KEY, APP_NAME_KEY};
use spin_factor_outbound_http::{OutboundHttpFactor, SelfRequestOrigin};
use spin_factors::RuntimeFactors;
use spin_factors_executor::InstanceState;
use spin_http::{
    app_info::AppInfo,
    body,
    config::{HttpExecutorType, HttpTriggerConfig},
    routes::{RouteInfo, RouteMatch, Router},
    trigger::HandlerType,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpListener,
    task,
};
use tracing::Instrument;
use wasmtime::{Store, StoreContextMut, ToWasmtimeResult, component::TaskGroupId};
use wasmtime_wasi::p2::bindings::CommandIndices;
use wasmtime_wasi_http::Error as WasiHttpError;
use wasmtime_wasi_http::handler::{
    HandlerState, Instance, Proxy, ShouldAccept, WorkerExpiration, WorkerState, WorkerStatus,
};
use wasmtime_wasi_http::p2::body::HyperOutgoingBody;
use wasmtime_wasi_http::p3::bindings::Service;

use crate::{
    Body, InstanceReuseConfig, NotFoundRouteKind, OutputFormat, TlsConfig, TriggerApp,
    TriggerInstanceBuilder,
    headers::strip_forbidden_headers,
    instrument::{MatchedRoute, finalize_http_span, http_span, instrument_error},
    outbound_http::OutboundHttpInterceptor,
    spin::SpinHttpExecutor,
    wagi::WagiHttpExecutor,
    wasi::WasiHttpExecutor,
    wasip3::Wasip3HttpExecutor,
};

pub const MAX_RETRIES: u16 = 10;
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) fn set_request_deadline<T>(
    store: &mut spin_core::Store<T>,
    request_deadline: Option<Duration>,
) {
    if let Some(timeout) = request_deadline {
        store.set_deadline(Instant::now() + timeout);
    }
}

/// An HTTP server which runs Spin apps.
pub struct HttpServer<F: RuntimeFactors> {
    /// The address the server was configured to listen on (the `--listen` value).
    listen_addr: SocketAddr,
    /// The address the server is actually bound to, captured once after binding.
    ///
    /// This can differ from `listen_addr` when the OS assigns the port — e.g.
    /// `--listen 127.0.0.1:0` or `--find-free-port`. Self-request origins must use
    /// this real address rather than the configured one.
    local_addr: OnceLock<SocketAddr>,
    /// The TLS configuration for the server.
    tls_config: Option<TlsConfig>,
    /// The maximum buffer size for an HTTP1 connection.
    http1_max_buf_size: Option<usize>,
    /// Whether to find a free port if the specified port is already in use.
    find_free_port: bool,
    /// The output format for the server's startup information.
    output_format: OutputFormat,
    /// Hard Wasmtime request deadline for direct HTTP executor paths.
    request_deadline: Option<Duration>,
    /// WASIp3-only per-request timeout (honors `--request-timeout`).
    wasip3_request_timeout: Option<Duration>,
    /// Maximum instance reuse count for fast-path pools (honors `--max-instance-reuse-count`).
    max_instance_reuse_count: Option<usize>,
    /// Request router.
    router: Router,
    /// The app being triggered.
    trigger_app: Arc<TriggerApp<F>>,
    /// The application name, resolved once for use as the `app_id` telemetry attribute.
    app_id: Arc<str>,
    // Component ID -> component trigger config
    component_trigger_configs: HashMap<spin_http::routes::TriggerLookupKey, HttpTriggerConfig>,
    // Component ID -> handler type
    component_handler_types: HashMap<String, HandlerType<HttpHandlerState<F>>>,
}

impl<F: RuntimeFactors> HttpServer<F> {
    /// Create a new [`HttpServer`].
    pub fn new(
        listen_addr: SocketAddr,
        tls_config: Option<TlsConfig>,
        find_free_port: bool,
        trigger_app: TriggerApp<F>,
        http1_max_buf_size: Option<usize>,
        reuse_config: InstanceReuseConfig,
        output_format: OutputFormat,
    ) -> anyhow::Result<Self> {
        // This needs to be a vec before building the router to handle duplicate routes
        let component_trigger_configs = trigger_app
            .app()
            .trigger_configs::<HttpTriggerConfig>("http")?
            .into_iter()
            .map(|(trigger_id, config)| config.lookup_key(trigger_id).map(|k| (k, config)))
            .collect::<Result<Vec<_>, _>>()?;

        // Build router
        let component_routes = component_trigger_configs
            .iter()
            .map(|(key, config)| (key, &config.route));
        let mut duplicate_routes = Vec::new();
        let router = Router::build("/", component_routes, Some(&mut duplicate_routes))?;
        if !duplicate_routes.is_empty() {
            tracing::error!(
                "The following component routes are duplicates and will never be used:"
            );
            for dup in &duplicate_routes {
                tracing::error!(
                    "  {}: {} (duplicate of {})",
                    dup.replaced_id,
                    dup.route(),
                    dup.effective_id,
                );
            }
        }
        if router.contains_reserved_route() {
            tracing::error!(
                "Routes under {} are handled by the Spin runtime and will never be reached",
                spin_http::WELL_KNOWN_PREFIX
            );
        }
        tracing::trace!(
            "Constructed router: {:?}",
            router.routes().collect::<Vec<_>>()
        );

        // Now that router is built we can merge duplicate routes by component
        let component_trigger_configs = HashMap::from_iter(component_trigger_configs);

        let trigger_app = Arc::new(trigger_app);

        let app_id: Arc<str> = trigger_app
            .app()
            .get_metadata(APP_NAME_KEY)?
            .unwrap_or_else(|| "<unnamed>".into())
            .into();

        let component_handler_types = component_trigger_configs
            .iter()
            .filter_map(|(key, trigger_config)| match key {
                spin_http::routes::TriggerLookupKey::Component(component) => Some(
                    Self::handler_type_for_component(
                        &trigger_app,
                        component,
                        &trigger_config.executor,
                        reuse_config,
                    )
                    .map(|ht| (component.clone(), ht)),
                ),
                spin_http::routes::TriggerLookupKey::Trigger(_) => None,
            })
            .collect::<anyhow::Result<_>>()?;
        Ok(Self {
            listen_addr,
            local_addr: OnceLock::new(),
            tls_config,
            find_free_port,
            router,
            trigger_app,
            app_id,
            http1_max_buf_size,
            component_trigger_configs,
            component_handler_types,
            output_format,
            request_deadline: reuse_config.request_deadline,
            wasip3_request_timeout: reuse_config.request_timeout.map(|r| match r {
                crate::Range::Value(d) => d,
                // `Range::Bounds(lo, hi)` is half-open `[lo, hi)`, so clamp strictly below `hi`.
                crate::Range::Bounds(lo, hi) => hi.saturating_sub(Duration::from_nanos(1)).max(lo),
            }),
            // The standard executor's conservative reuse default protects against
            // unbounded guest memory growth. The fast engine is explicitly built
            // around long-lived actors and has its own higher default, so only
            // override it when the user supplied a non-default reuse count.
            max_instance_reuse_count: crate::fast_reuse_count_override(reuse_config),
        })
    }

    fn handler_type_for_component(
        trigger_app: &Arc<TriggerApp<F>>,
        component_id: &str,
        executor: &Option<HttpExecutorType>,
        reuse_config: InstanceReuseConfig,
    ) -> anyhow::Result<HandlerType<HttpHandlerState<F>>> {
        let pre = trigger_app.get_instance_pre(component_id)?;
        let handler_type = match executor {
            None | Some(HttpExecutorType::Http) => HandlerType::from_instance_pre(
                pre,
                HttpHandlerState {
                    component_id: component_id.into(),
                    reuse_config,
                    server: Default::default(),
                    self_scheme: Default::default(),
                },
            )?,
            Some(HttpExecutorType::Wagi(wagi_config)) => {
                anyhow::ensure!(
                    wagi_config.entrypoint == "_start",
                    "Wagi component '{component_id}' cannot use deprecated 'entrypoint' field"
                );
                HandlerType::Wagi(
                    CommandIndices::new(pre)
                        .map_err(anyhow::Error::from)
                        .context("failed to find wasi command interface for wagi executor")?,
                )
            }
        };
        Ok(handler_type)
    }

    /// Serve incoming requests over the provided [`TcpListener`].
    pub async fn serve(self: Arc<Self>) -> anyhow::Result<()> {
        // Try the share-nothing per-core engine in `spin-fast-http` first. It serves the app
        // only when every component is an eligible WASIp2 or WASIp3 HTTP component (see
        // `try_build_fast_server`). Anything else (WAGI, legacy Spin HTTP, mounted files,
        // component dependencies, unsupported imports) is served by the standard Hyper +
        // FactorsExecutor server below, as is everything when `SPIN_DISABLE_FAST_HTTP` is set.
        if let Some((fast_server, scheme)) = self.try_build_fast_server()? {
            let (first_listener, actual_addr) = if self.find_free_port {
                self.search_for_free_port_reuseport()?
            } else {
                fast_server.bind_first().map_err(|err| {
                    if err
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == ErrorKind::AddrInUse)
                    {
                        anyhow::anyhow!(
                            "{} is already in use. To have Spin search for a free port, use the --find-free-port option.",
                            self.listen_addr
                        )
                    } else {
                        err
                    }
                })?
            };
            let _ = self.local_addr.set(actual_addr);
            self.print_startup_msgs_for_addr(scheme, actual_addr)?;
            struct ShutdownGuard(tokio::sync::watch::Sender<bool>);
            impl Drop for ShutdownGuard {
                fn drop(&mut self) {
                    let _ = self.0.send(true);
                }
            }
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
            let _shutdown_guard = ShutdownGuard(shutdown_tx);
            tokio::task::spawn_blocking(move || {
                fast_server.serve_blocking_with_first_and_shutdown(first_listener, shutdown_rx)
            })
            .await
            .context("spin-fast-http worker pool panicked")??;
            return Ok(());
        }

        let listener: TcpListener = if self.find_free_port {
            self.search_for_free_port().await?
        } else {
            TcpListener::bind(self.listen_addr).await.map_err(|err| {
                if err.kind() == ErrorKind::AddrInUse {
                    anyhow::anyhow!("{} is already in use. To have Spin search for a free port, use the --find-free-port option.", self.listen_addr)
                } else {
                    anyhow::anyhow!("Unable to listen on {}: {err:?}", self.listen_addr)
                }
            })?
        };

        let _ = self.local_addr.set(listener.local_addr()?);

        if let Some(tls_config) = self.tls_config.clone() {
            self.serve_https(listener, tls_config).await?;
        } else {
            self.serve_http(listener).await?;
        }
        Ok(())
    }

    fn search_for_free_port_reuseport(
        &self,
    ) -> anyhow::Result<(std::net::TcpListener, SocketAddr)> {
        let mut addr = self.listen_addr;
        for _ in 1..=MAX_RETRIES {
            if addr.port() == u16::MAX {
                anyhow::bail!(
                    "Couldn't find a free port as we've reached the maximum port number. Consider retrying with a lower base port."
                );
            }
            match spin_fast_http::http1::bind_first_reuseport(addr) {
                Ok(listener) => {
                    let local = listener.local_addr()?;
                    return Ok((listener, local));
                }
                Err(_) => {
                    addr.set_port(addr.port() + 1);
                }
            }
        }
        anyhow::bail!(
            "Couldn't find a free port in the range {}-{}. Consider retrying with a different base port.",
            self.listen_addr.port(),
            self.listen_addr.port() + MAX_RETRIES
        )
    }

    fn try_build_fast_server(
        self: &Arc<Self>,
    ) -> anyhow::Result<Option<(spin_fast_http::FastHttpServer, &'static str)>> {
        if std::env::var_os("SPIN_DISABLE_FAST_HTTP").is_some() {
            return Ok(None);
        }

        let sqlite_app_state = self
            .trigger_app
            .configured_app()
            .app_state::<spin_factor_sqlite::SqliteFactor>()
            .ok()
            .cloned();
        let variables_app_state = self
            .trigger_app
            .configured_app()
            .app_state::<spin_factor_variables::VariablesFactor>()
            .ok()
            .cloned();
        let key_value_app_state = self
            .trigger_app
            .configured_app()
            .app_state::<spin_factor_key_value::KeyValueFactor>()
            .ok()
            .cloned();
        let outbound_networking_app_state = self
            .trigger_app
            .configured_app()
            .app_state::<spin_factor_outbound_networking::OutboundNetworkingFactor>()
            .ok()
            .cloned();
        let outbound_pg_app_state = self
            .trigger_app
            .configured_app()
            .app_state::<spin_factor_outbound_pg::OutboundPgFactor>()
            .ok()
            .cloned();
        let outbound_mysql_app_state = self
            .trigger_app
            .configured_app()
            .app_state::<spin_factor_outbound_mysql::OutboundMysqlFactor>()
            .ok()
            .cloned();
        let outbound_redis_app_state = self
            .trigger_app
            .configured_app()
            .app_state::<spin_factor_outbound_redis::OutboundRedisFactor>()
            .ok()
            .cloned();
        let outbound_http_app_state = self
            .trigger_app
            .configured_app()
            .app_state::<spin_factor_outbound_http::OutboundHttpFactor>()
            .ok()
            .cloned();
        let has_p3_networking = outbound_networking_app_state
            .as_ref()
            .is_some_and(|net| !net.has_socket_connection_semaphore())
            && variables_app_state.is_some();

        let mut fast_components = Vec::new();
        let mut static_responses = HashMap::new();
        let mut seen_components = std::collections::HashSet::new();

        for (lookup_key, trigger_cfg) in &self.component_trigger_configs {
            if let Some(sr) = &trigger_cfg.static_response {
                let headers: Vec<(String, String)> =
                    sr.headers().map(|(k, v)| (k.clone(), v.clone())).collect();
                static_responses.insert(
                    lookup_key.clone(),
                    spin_fast_http::PreformattedStaticResponse::from_parts(
                        sr.status(),
                        &headers,
                        sr.body().map(|b| b.as_bytes()),
                    ),
                );
                continue;
            }

            let Some(comp_id) = &trigger_cfg.component else {
                return Ok(None);
            };
            if !seen_components.insert(comp_id.clone()) {
                continue;
            }

            // Accelerate WASIp2 and WASIp3 components; WAGI and legacy Spin 0.x use standard Spin.
            let is_wasip3 = matches!(
                self.component_handler_types.get(comp_id),
                Some(HandlerType::Wasi0_3(_))
            );
            if !is_wasip3
                && !matches!(
                    self.component_handler_types.get(comp_id),
                    Some(HandlerType::Wasi0_2(_))
                )
            {
                return Ok(None);
            }

            let Some(app_comp) = self.trigger_app.app().get_component(comp_id) else {
                return Ok(None);
            };
            // Fall back if the component mounts host files or composes component dependencies.
            // Outbound hosts are supported on WASIp3 when OutboundNetworkingFactor + VariablesFactor
            // are wired; WASIp2 components with outbound hosts stay on standard Spin.
            let has_outbound_hosts =
                ["allowed_outbound_hosts", "allowed_http_hosts"]
                    .iter()
                    .any(|k| {
                        app_comp
                            .locked
                            .metadata
                            .get(*k)
                            .is_some_and(|v| v.as_array().is_none_or(|arr| !arr.is_empty()))
                    });
            let outbound_hosts_unsupported = has_outbound_hosts
                && (!is_wasip3
                    || !has_p3_networking
                    || self.listen_addr.port() == 0
                    || self.find_free_port);
            if app_comp.files().next().is_some()
                || !app_comp.locked.dependencies.is_empty()
                || !app_comp.locked.trigger_dependencies.is_empty()
                || outbound_hosts_unsupported
            {
                return Ok(None);
            }

            let Some(source_url) = app_comp.source().content.source.as_deref() else {
                return Ok(None);
            };
            let Ok(parsed_url) = url::Url::parse(source_url) else {
                return Ok(None);
            };
            let Ok(path) = parsed_url.to_file_path() else {
                return Ok(None);
            };
            let Ok(wasm_bytes) = std::fs::read(&path) else {
                return Ok(None);
            };

            let env: Vec<(String, String)> = app_comp
                .environment()
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect();

            fast_components.push(spin_fast_http::FastComponentSpec {
                id: comp_id.clone(),
                wasm_bytes,
                env,
                allowed_outbound_hosts: Vec::new(),
            });
        }

        let routes: Vec<_> = self.router.routes().collect();
        let single_catchall_component = if routes.len() == 1 && static_responses.is_empty() {
            let (route, key) = &routes[0];
            if route.is_wildcard() && route.path() == "/" {
                if let spin_http::routes::TriggerLookupKey::Component(id) = key {
                    Some((id.clone(), "/...".to_owned()))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let info = AppInfo::new(self.trigger_app.app());
        let app_info_json = serde_json::to_vec_pretty(&info)?;

        let (tls_acceptor, scheme, scheme_val) = if let Some(tls_cfg) = &self.tls_config {
            (Some(tls_cfg.server_config()?), "https", Scheme::HTTPS)
        } else {
            (None, "http", Scheme::HTTP)
        };

        let outbound_http_self_origin = if self.listen_addr.port() != 0 && !self.find_free_port {
            SelfRequestOrigin::create(scheme_val, &self.listen_addr.to_string()).ok()
        } else {
            None
        };
        let outbound_http_interceptor: Option<
            Arc<dyn spin_factor_outbound_http::intercept::OutboundHttpInterceptor>,
        > = Some(Arc::new(OutboundHttpInterceptor::new(self.clone())));

        let cfg = spin_fast_http::FastHttpServerConfig {
            listen_addr: self.listen_addr,
            threads: spin_fast_http::detect_worker_threads(),
            router: self.router.clone(),
            single_catchall_component,
            components: fast_components,
            static_responses,
            app_info_json,
            tls_acceptor,
            max_reuse_count: self.max_instance_reuse_count,
            request_timeout: self.request_deadline,
            wasip3_request_timeout: self.wasip3_request_timeout,
            sqlite_app_state,
            variables_app_state,
            key_value_app_state,
            outbound_networking_app_state,
            outbound_pg_app_state,
            outbound_mysql_app_state,
            outbound_redis_app_state,
            outbound_http_app_state,
            outbound_http_self_origin,
            outbound_http_interceptor,
        };

        match spin_fast_http::FastHttpServer::try_build(cfg)? {
            Some(server) => Ok(Some((server, scheme))),
            None => Ok(None),
        }
    }

    async fn search_for_free_port(&self) -> anyhow::Result<TcpListener> {
        let mut found_listener = None;
        let mut addr = self.listen_addr;

        for _ in 1..=MAX_RETRIES {
            if addr.port() == u16::MAX {
                anyhow::bail!(
                    "Couldn't find a free port as we've reached the maximum port number. Consider retrying with a lower base port."
                );
            }

            match TcpListener::bind(addr).await {
                Ok(listener) => {
                    found_listener = Some(listener);
                    break;
                }
                Err(err) if err.kind() == ErrorKind::AddrInUse => {
                    addr.set_port(addr.port() + 1);
                    continue;
                }
                Err(err) => anyhow::bail!("Unable to listen on {addr}: {err:?}",),
            }
        }

        found_listener.ok_or_else(|| anyhow::anyhow!(
            "Couldn't find a free port in the range {}-{}. Consider retrying with a different base port.",
            self.listen_addr.port(),
            self.listen_addr.port() + MAX_RETRIES
        ))
    }

    async fn serve_http(self: Arc<Self>, listener: TcpListener) -> anyhow::Result<()> {
        self.print_startup_msgs("http", &listener)?;
        loop {
            let (stream, client_addr) = listener.accept().await?;
            self.clone()
                .serve_connection(stream, Scheme::HTTP, client_addr);
        }
    }

    async fn serve_https(
        self: Arc<Self>,
        listener: TcpListener,
        tls_config: TlsConfig,
    ) -> anyhow::Result<()> {
        self.print_startup_msgs("https", &listener)?;
        let acceptor = tls_config.server_config()?;
        loop {
            let (stream, client_addr) = match listener.accept().await {
                Ok(stm_addr) => stm_addr,
                Err(e) if can_continue_after(&e) => continue,
                Err(e) => return Err(e.into()),
            };

            let server = self.clone();
            let acceptor = acceptor.clone();

            task::spawn(async move {
                match tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                    Ok(Ok(stream)) => server.serve_connection(stream, Scheme::HTTPS, client_addr),
                    Ok(Err(err)) => {
                        tracing::error!(%client_addr, ?err, "Failed to start TLS session")
                    }
                    Err(_) => {
                        tracing::warn!(%client_addr, "Handshake timeout starting TLS session")
                    }
                }
            });
        }
    }

    /// Handles incoming requests using an HTTP executor.
    ///
    /// This method handles well known paths and routes requests to the handler when the router
    /// matches the requests path.
    pub async fn handle(
        self: &Arc<Self>,
        mut req: Request<Body>,
        server_scheme: Scheme,
        client_addr: SocketAddr,
    ) -> anyhow::Result<Response<Body>> {
        strip_forbidden_headers(&mut req);

        spin_telemetry::extract_trace_context(&req);

        let path = req.uri().path().to_string();

        tracing::info!("Processing request on path '{path}'");

        // Handle well-known spin paths
        if let Some(well_known) = path.strip_prefix(spin_http::WELL_KNOWN_PREFIX) {
            return match well_known {
                "health" => Ok(MatchedRoute::with_response_extension(
                    Response::new(body::full(Bytes::from_static(b"OK"))),
                    path,
                )),
                "info" => self.app_info(path),
                _ => Self::not_found(NotFoundRouteKind::WellKnown),
            };
        }

        match self.router.route(&path) {
            Ok(route_match) => {
                self.handle_trigger_route(req, route_match, server_scheme, client_addr)
                    .await
            }
            Err(_) => Self::not_found(NotFoundRouteKind::Normal(path.to_string())),
        }
    }

    /// Handles a successful route match.
    pub async fn handle_trigger_route(
        self: &Arc<Self>,
        mut req: Request<Body>,
        route_match: RouteMatch<'_, '_>,
        server_scheme: Scheme,
        client_addr: SocketAddr,
    ) -> anyhow::Result<Response<Body>> {
        set_req_uri(&mut req, server_scheme)?;
        let lookup_key = route_match.lookup_key();

        spin_telemetry::metrics::counter!(
            spin.request_count = 1,
            trigger_type = "http",
            app_id = self.app_id.clone(),
            component_id = lookup_key.to_string()
        );

        let trigger_config = self
            .component_trigger_configs
            .get(lookup_key)
            .with_context(|| format!("unknown routing destination '{lookup_key}'"))?;

        match (&trigger_config.component, &trigger_config.static_response) {
            (Some(component), None) => {
                self.respond_wasm_component(
                    req,
                    route_match,
                    client_addr,
                    component,
                    &trigger_config.executor,
                )
                .await
            }
            (None, Some(static_response)) => Self::respond_static_response(static_response),
            // These error cases should have been ruled out by this point but belt and braces
            (None, None) => Err(anyhow::anyhow!(
                "Triggers must specify either component or static_response - neither is specified for {}",
                route_match.raw_route()
            )),
            (Some(_), Some(_)) => Err(anyhow::anyhow!(
                "Triggers must specify either component or static_response - both are specified for {}",
                route_match.raw_route()
            )),
        }
    }

    fn get_local_addr(&self) -> SocketAddr {
        self.local_addr.get().copied().unwrap_or(self.listen_addr)
    }

    async fn respond_wasm_component(
        self: &Arc<Self>,
        req: Request<Body>,
        route_match: RouteMatch<'_, '_>,
        client_addr: SocketAddr,
        component_id: &str,
        executor: &Option<HttpExecutorType>,
    ) -> anyhow::Result<Response<Body>> {
        // Prepare HTTP executor
        let handler_type = self
            .component_handler_types
            .get(component_id)
            .with_context(|| format!("unknown component ID {component_id:?}"))?;
        let executor = executor.as_ref().unwrap_or(&HttpExecutorType::Http);

        let res = match executor {
            HttpExecutorType::Http => match handler_type {
                HandlerType::Spin => {
                    SpinHttpExecutor
                        .execute(self, &route_match, req, client_addr, component_id)
                        .await
                }
                HandlerType::Wasi0_3(handler) => {
                    Wasip3HttpExecutor(handler)
                        .execute(self, &route_match, req, client_addr)
                        .await
                }
                HandlerType::Wasi0_2(_)
                | HandlerType::Wasi2023_11_10(_)
                | HandlerType::Wasi2023_10_18(_)
                | HandlerType::Wasi2026_03_15(_) => {
                    WasiHttpExecutor { handler_type }
                        .execute(self, &route_match, req, client_addr, component_id)
                        .await
                }
                HandlerType::Wagi(_) => unreachable!(),
            },
            HttpExecutorType::Wagi(wagi_config) => {
                let indices = match handler_type {
                    HandlerType::Wagi(indices) => indices,
                    _ => unreachable!(),
                };
                let executor = WagiHttpExecutor {
                    wagi_config,
                    indices,
                };
                executor
                    .execute(self, &route_match, req, client_addr, component_id)
                    .await
            }
        };
        match res {
            Ok(res) => Ok(MatchedRoute::with_response_extension(
                res,
                route_match.raw_route(),
            )),
            Err(err) => {
                tracing::error!("Error processing request: {err:?}");
                instrument_error(&err);
                Self::internal_error(None, route_match.raw_route())
            }
        }
    }

    pub(crate) fn trigger_instance_builder(
        self: &'_ Arc<Self>,
        component_id: &str,
        self_scheme: Option<&Scheme>,
    ) -> anyhow::Result<TriggerInstanceBuilder<'_, F>> {
        let mut instance_builder = self.trigger_app.prepare(component_id)?;

        // Set up outbound HTTP request origin and service chaining
        // The outbound HTTP factor is required since both inbound and outbound wasi HTTP
        // implementations assume they use the same underlying wasmtime resource storage.
        // Eventually, we may be able to factor this out to a separate factor.
        let outbound_http = instance_builder
            .factor_builder::<OutboundHttpFactor>()
            .context(
            "The wasi HTTP trigger was configured without the required wasi outbound http support",
        )?;

        let self_scheme = self_scheme.cloned().unwrap_or(Scheme::HTTPS);
        let self_addr = self.get_local_addr();
        let origin = SelfRequestOrigin::create(self_scheme, &self_addr.to_string())?;
        outbound_http.set_self_request_origin(origin);
        outbound_http.set_request_interceptor(OutboundHttpInterceptor::new(self.clone()))?;
        Ok(instance_builder)
    }

    fn respond_static_response(
        sr: &spin_http::config::StaticResponse,
    ) -> anyhow::Result<Response<Body>> {
        let mut response = Response::builder();

        response = response.status(sr.status());
        for (header_name, header_value) in sr.headers() {
            response = response.header(header_name, header_value);
        }

        let body = match sr.body() {
            Some(b) => body::full(b.clone().into()),
            None => body::empty(),
        };

        Ok(response.body(body)?)
    }

    /// Returns spin status information.
    fn app_info(&self, route: String) -> anyhow::Result<Response<Body>> {
        let info = AppInfo::new(self.trigger_app.app());
        let body = serde_json::to_vec_pretty(&info)?;
        Ok(MatchedRoute::with_response_extension(
            Response::builder()
                .header("content-type", "application/json")
                .body(body::full(body.into()))?,
            route,
        ))
    }

    /// Creates an HTTP 500 response.
    fn internal_error(
        body: Option<&str>,
        route: impl Into<String>,
    ) -> anyhow::Result<Response<Body>> {
        let body = match body {
            Some(body) => body::full(Bytes::copy_from_slice(body.as_bytes())),
            None => body::empty(),
        };

        Ok(MatchedRoute::with_response_extension(
            Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(body)?,
            route,
        ))
    }

    /// Creates an HTTP 404 response.
    fn not_found(kind: NotFoundRouteKind) -> anyhow::Result<Response<Body>> {
        use std::sync::atomic::{AtomicBool, Ordering};
        static SHOWN_GENERIC_404_WARNING: AtomicBool = AtomicBool::new(false);
        if let NotFoundRouteKind::Normal(route) = kind
            && !SHOWN_GENERIC_404_WARNING.fetch_or(true, Ordering::Relaxed)
            && std::io::stderr().is_terminal()
        {
            terminal::warn!(
                "Request to {route} matched no pattern, and received a generic 404 response. To serve a more informative 404 page, add a catch-all (/...) route."
            );
        }
        Ok(Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(body::empty())?)
    }

    fn serve_connection<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
        self: Arc<Self>,
        stream: S,
        server_scheme: Scheme,
        client_addr: SocketAddr,
    ) {
        task::spawn(async move {
            let mut server_builder = Builder::new(TokioExecutor::new());

            if let Some(http1_max_buf_size) = self.http1_max_buf_size {
                server_builder.http1().max_buf_size(http1_max_buf_size);
            }

            if let Err(err) = server_builder
                .serve_connection(
                    TokioIo::new(stream),
                    service_fn(move |request| {
                        self.clone().instrumented_service_fn(
                            server_scheme.clone(),
                            client_addr,
                            request,
                        )
                    }),
                )
                .await
            {
                tracing::warn!("Error serving HTTP connection: {err:?}");
            }
        });
    }

    async fn instrumented_service_fn(
        self: Arc<Self>,
        server_scheme: Scheme,
        client_addr: SocketAddr,
        request: Request<Incoming>,
    ) -> anyhow::Result<Response<HyperOutgoingBody>> {
        let span = http_span!(request, client_addr);
        let method = request.method().to_string();
        async {
            let result = self
                .handle(
                    request.map(|body: Incoming| body.map_err(WasiHttpError::from).boxed_unsync()),
                    server_scheme,
                    client_addr,
                )
                .await;
            finalize_http_span(result, method)
        }
        .instrument(span)
        .await
    }

    fn get_description_for_route(
        &self,
        key: &spin_http::routes::TriggerLookupKey,
    ) -> anyhow::Result<Option<String>> {
        if let spin_http::routes::TriggerLookupKey::Component(component_id) = key {
            self.trigger_app
                .app()
                .get_component(component_id)
                .and_then(|c| c.get_metadata(APP_DESCRIPTION_KEY).transpose())
                .transpose()
                .map_err(Into::into)
        } else {
            Ok(None)
        }
    }

    fn print_startup_msgs(&self, scheme: &str, listener: &TcpListener) -> anyhow::Result<()> {
        self.print_startup_msgs_for_addr(scheme, listener.local_addr()?)
    }

    fn print_startup_msgs_for_addr(
        &self,
        scheme: &str,
        local_addr: SocketAddr,
    ) -> anyhow::Result<()> {
        let base_url = format!("{scheme}://{local_addr:?}");
        tracing::info!("Serving {base_url}");

        match self.output_format {
            OutputFormat::Plain => {
                terminal::step!("\nServing", "{base_url}");
                println!("Available Routes:");
                for (route, key) in self.router.routes() {
                    println!("  {key}: {base_url}{route}");
                    if let Some(description) = self.get_description_for_route(key)? {
                        println!("    {description}");
                    }
                }
            }
            OutputFormat::Json => {
                #[derive(serde::Serialize)]
                struct RoutesOutput {
                    base_url: String,
                    routes: Vec<RouteEntry>,
                }

                #[derive(serde::Serialize)]
                struct RouteEntry {
                    id: String,
                    route: String,
                    wildcard: bool,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    description: Option<String>,
                }
                let mut routes = Vec::new();
                for (route, key) in self.router.routes() {
                    routes.push(RouteEntry {
                        id: key.to_string(),
                        route: route.path().to_string(),
                        wildcard: route.is_wildcard(),
                        description: self.get_description_for_route(key)?,
                    });
                }

                let output = RoutesOutput { base_url, routes };
                println!("{}", serde_json::to_string_pretty(&output)?);
            }
        }
        Ok(())
    }

    pub(crate) fn request_deadline(&self) -> Option<Duration> {
        self.request_deadline
    }
}

/// The incoming request's scheme and authority
///
/// The incoming request's URI is relative to the server, so we need to set the scheme and authority.
/// Either the `Host` header or the request's URI's authority is used as the source of truth for the authority.
/// This function will error if the authority cannot be unambiguously determined.
fn set_req_uri(req: &mut Request<Body>, scheme: Scheme) -> anyhow::Result<()> {
    let uri = req.uri().clone();
    let mut parts = uri.into_parts();
    let headers = req.headers();
    let header_authority = headers
        .get(http::header::HOST)
        .map(|h| -> anyhow::Result<Authority> {
            let host_header = h.to_str().context("'Host' header is not valid UTF-8")?;
            host_header
                .parse()
                .context("'Host' header contains an invalid authority")
        })
        .transpose()?;
    let uri_authority = parts.authority;

    // Get authority either from request URI or from 'Host' header
    let authority = match (header_authority, uri_authority) {
        (None, None) => bail!("no 'Host' header present in request"),
        (None, Some(a)) => a,
        (Some(a), None) => a,
        (Some(a1), Some(a2)) => {
            // Ensure that if `req.authority` is set, it matches what was in the `Host` header
            // https://github.com/hyperium/hyper/issues/1612
            if a1 != a2 {
                return Err(anyhow::anyhow!(
                    "authority in 'Host' header does not match authority in URI"
                ));
            }
            a1
        }
    };
    parts.scheme = Some(scheme);
    parts.authority = Some(authority);
    *req.uri_mut() = Uri::from_parts(parts)?;
    Ok(())
}

pin_project! {
    pub(crate) struct HttpWorkerExpiration {
        idle_timeout: Duration,
        request_timeout: Duration,
        #[pin]
        sleep: tokio::time::Sleep,
    }
}

impl WorkerExpiration for HttpWorkerExpiration {
    fn poll(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        status: WorkerStatus,
        start: Instant,
    ) -> Poll<()> {
        let mut me = self.project();

        let timeout = match status {
            WorkerStatus::Idle => *me.idle_timeout,
            // TODO: add a dedicated `post_return_timeout` config setting
            // instead of reusing `request_timeout` for
            // `WorkerStatus::PostReturn` here
            WorkerStatus::Requests | WorkerStatus::PostReturn => *me.request_timeout,
        };

        if let Some(deadline) = start.checked_add(timeout) {
            let deadline = deadline.into();
            if deadline != me.sleep.deadline() {
                me.sleep.as_mut().reset(deadline);
            }
            me.sleep.poll(cx)
        } else {
            Poll::Pending
        }
    }
}

pub(crate) struct HttpWorkerState<F: RuntimeFactors> {
    request_timeout: Duration,
    max_instance_reuse_count: usize,
    max_instance_concurrent_reuse_count: usize,
    _phantom: PhantomData<F>,
}

impl<F: RuntimeFactors> WorkerState for HttpWorkerState<F> {
    type StoreData = InstanceState<F::InstanceState, ()>;
    type RequestData = ();

    fn should_accept_request(&self, concurrent_count: usize, total_count: usize) -> ShouldAccept {
        if total_count >= self.max_instance_reuse_count {
            ShouldAccept::Never
        } else if concurrent_count >= self.max_instance_concurrent_reuse_count {
            ShouldAccept::No
        } else {
            ShouldAccept::Yes
        }
    }

    fn on_request_start(
        &self,
        _: StoreContextMut<'_, Self::StoreData>,
        _: Self::RequestData,
        _: TaskGroupId,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + Sync + 'static>> {
        Box::pin(tokio::time::sleep(self.request_timeout))
    }

    fn drop(&self, store: Store<Self::StoreData>, result: Result<(), wasmtime::Error>) {
        if let Err(error) = result {
            eprintln!("worker failed: {error:?}");
        }

        drop(store);
    }
}

pub(crate) struct HttpHandlerState<F: RuntimeFactors> {
    component_id: String,
    reuse_config: InstanceReuseConfig,
    server: OnceLock<Weak<HttpServer<F>>>,
    self_scheme: OnceLock<Scheme>,
}

impl<F: RuntimeFactors> HttpHandlerState<F> {
    pub(crate) fn init_once(&self, server: &Arc<HttpServer<F>>, first_uri: &Uri) {
        self.server.get_or_init(|| Arc::downgrade(server));
        if let Some(scheme) = first_uri.scheme() {
            self.self_scheme.get_or_init(|| scheme.clone());
        }
    }
}

impl<F: RuntimeFactors> HandlerState for HttpHandlerState<F> {
    type StoreData = InstanceState<F::InstanceState, ()>;
    type WorkerExpiration = HttpWorkerExpiration;
    type WorkerState = HttpWorkerState<F>;

    async fn instantiate(
        &self,
    ) -> wasmtime::Result<Instance<Self::StoreData, Self::WorkerExpiration, Self::WorkerState>>
    {
        let server = self
            .server
            .get()
            .expect("server should have been set")
            .upgrade()
            .ok_or_else(|| wasmtime::format_err!("HTTP server is no longer available"))?;
        let (instance, mut store) = server
            .trigger_instance_builder(&self.component_id, self.self_scheme.get())
            .to_wasmtime_result()?
            .instantiate(())
            .await
            .to_wasmtime_result()?;
        set_request_deadline(&mut store, self.reuse_config.request_deadline);

        let mut store = store.into_inner();

        let proxy = Proxy::P3(Service::new(&mut store, &instance).unwrap());

        let request_timeout = self
            .reuse_config
            .request_timeout
            .map(|range| rand::rng().random_range(range))
            .unwrap_or(Duration::MAX);

        Ok(Instance {
            store,
            proxy,
            view: |data| {
                spin_factor_outbound_http::OutboundHttpFactor::get_wasi_http_impl(
                    data.factors_instance_state_mut(),
                )
                .unwrap()
            },
            expiration: HttpWorkerExpiration {
                idle_timeout: rand::rng().random_range(self.reuse_config.idle_instance_timeout),
                request_timeout,
                sleep: tokio::time::sleep(Duration::MAX),
            },
            state: HttpWorkerState {
                request_timeout,
                max_instance_reuse_count: rand::rng()
                    .random_range(self.reuse_config.max_instance_reuse_count),
                max_instance_concurrent_reuse_count: rand::rng()
                    .random_range(self.reuse_config.max_instance_concurrent_reuse_count),
                _phantom: PhantomData,
            },
        })
    }
}

/// Whether the server can continue serving after the given `accept` error
/// (e.g. if the connection is reset that is *not* fatal to the server)
fn can_continue_after(error: &std::io::Error) -> bool {
    error.kind() == ErrorKind::ConnectionReset || error.kind() == ErrorKind::ConnectionAborted
}
