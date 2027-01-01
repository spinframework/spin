use std::{
    error::Error,
    future::Future,
    io::IoSlice,
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{self, Context, Poll},
    time::Duration,
};

use bytes::{Buf, Bytes};
use http::{
    HeaderMap, Uri,
    header::{CONTENT_LENGTH, HOST},
    uri::Scheme,
};
use http_body::{Body, Frame, SizeHint};
use http_body_util::{BodyExt, combinators::UnsyncBoxBody};
use hyper_util::{
    client::legacy::{
        Client,
        connect::{Connected, Connection},
    },
    rt::{TokioExecutor, TokioIo, TokioTimer},
};
use opentelemetry::{context::FutureExt as _, trace::TraceContextExt as _};
use opentelemetry_semantic_conventions::attribute as otel_attribute;
use spin_factor_outbound_networking::{
    ComponentTlsClientConfigs, TlsClientConfig,
    config::{allowed_hosts::OutboundAllowedHosts, blocked_networks::BlockedNetworks},
};
use spin_factors::RuntimeFactorsInstanceState;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
    time::timeout,
};
use tokio_rustls::client::TlsStream;
use tower_service::Service;
use tracing::{Instrument, Span, field::Empty};
use wasmtime::component::HasData;
use wasmtime_wasi_http::{
    Error as WasiHttpError, RequestOptions, WasiHttp, WasiHttpCtxView, WasiHttpHooks,
    p2::{bindings::http::types::ErrorCode, body::HyperOutgoingBody, types::IncomingResponse},
    p3,
};

use spin_factor_outbound_networking::{ConnectionPermit, ConnectionSemaphore};

use crate::{
    InstanceHttpHooks, OutboundHttpFactor, SelfRequestOrigin,
    intercept::{InterceptOutcome, OutboundHttpInterceptor},
    wasi_2023_10_18, wasi_2023_11_10, wasi_2026_03_15,
};

use tracing_opentelemetry::OpenTelemetrySpanExt as _;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);

pub(crate) struct HasHttp;

impl HasData for HasHttp {
    type Data<'a> = WasiHttpCtxView<'a>;
}

struct OutgoingRequestConfig {
    use_tls: bool,
    connect_timeout: Duration,
    first_byte_timeout: Duration,
}

impl WasiHttpHooks for InstanceHttpHooks {
    #[allow(clippy::type_complexity)]
    fn send_request(
        &mut self,
        request: http::Request<UnsyncBoxBody<Bytes, WasiHttpError>>,
        options: Option<RequestOptions>,
        fut: Box<dyn Future<Output = Result<(), WasiHttpError>> + Send>,
    ) -> Box<
        dyn Future<
                Output = Result<
                    (
                        http::Response<UnsyncBoxBody<Bytes, WasiHttpError>>,
                        Box<dyn Future<Output = Result<(), WasiHttpError>> + Send>,
                    ),
                    WasiHttpError,
                >,
            > + Send,
    > {
        let span = tracing::info_span!(
            "spin_outbound_http.send_request",
            otel.kind = "client",
            {otel_attribute::URL_FULL} = Empty,
            {otel_attribute::HTTP_REQUEST_METHOD} = %request.method(),
            otel.name = %request.method(),
            {otel_attribute::HTTP_RESPONSE_BODY_SIZE} = Empty,
            {otel_attribute::HTTP_RESPONSE_STATUS_CODE} = Empty,
            {otel_attribute::SERVER_ADDRESS} = Empty,
            {otel_attribute::SERVER_PORT} = Empty,
        );
        // Capture the active task group's context now; the send future may be
        // polled after the shared worker has switched to another request.
        let parent = self
            .request_traces
            .as_ref()
            .and_then(|traces| traces.current());
        if let Some(context) = &parent {
            span.set_parent(context.clone());
        }
        let _entered = span.enter();
        if !span.is_disabled() {
            self.otel.reparent_tracing_span();
        }
        let trace_context = parent.map(|parent| {
            let client = span.context();
            // The client span may be filtered out by SPIN_OTEL_TRACING_LEVEL.
            if client.span().span_context().is_valid() {
                client
            } else {
                parent
            }
        });

        // If the caller (i.e. the guest) has trouble consuming the response
        // (e.g. encountering a network error while forwarding it on to some
        // other place), it can report that error to us via `fut`.  However,
        // there's nothing we'll be able to do with it here, so we ignore it.
        // Presumably the guest will also drop the body stream and trailers
        // future if it encounters such an error while those things are still
        // arriving, which Hyper will deal with as appropriate (e.g. closing the
        // connection).
        _ = fut;

        let request_sender = RequestSender {
            trace_context,
            allowed_hosts: self.allowed_hosts.clone(),
            component_tls_configs: self.component_tls_configs.clone(),
            request_interceptor: self.request_interceptor.clone(),
            self_request_origin: self.self_request_origin.clone(),
            blocked_networks: self.blocked_networks.clone(),
            http_clients: self.wasi_http_clients.clone(),
            semaphore: self.semaphore.clone(),
            tcp_nodelay: self.tcp_nodelay,
        };
        let between_bytes_timeout = options
            .and_then(|v| v.between_bytes_timeout)
            .unwrap_or(DEFAULT_TIMEOUT);
        let config = OutgoingRequestConfig {
            use_tls: request.uri().scheme() == Some(&Scheme::HTTPS),
            connect_timeout: options
                .and_then(|v| v.connect_timeout)
                .unwrap_or(DEFAULT_TIMEOUT),
            first_byte_timeout: options
                .and_then(|v| v.first_byte_timeout)
                .unwrap_or(DEFAULT_TIMEOUT),
        };
        Box::new(
            async move {
                match request_sender
                    .send(
                        request.map(|body| body.map_err(WasiHttpError::from).boxed_unsync()),
                        config,
                    )
                    .await
                {
                    Ok(IncomingResponse { resp, .. }) => Ok((
                        resp.map(|body| {
                            BetweenBytesTimeoutBody {
                                body: Some(body),
                                sleep: None,
                                timeout: between_bytes_timeout,
                                byte_count: 0,
                                span: Some(Span::current()),
                            }
                            .boxed_unsync()
                        }),
                        Box::new(async {
                            // TODO: Can we plumb connection errors through to here, or
                            // will `hyper_util::client::legacy::Client` pass them all
                            // via the response body?
                            Ok(())
                        }) as Box<dyn Future<Output = _> + Send>,
                    )),
                    Err(http_error) => Err(http_error),
                }
            }
            .in_current_span(),
        )
    }
}

pin_project_lite::pin_project! {
    struct BetweenBytesTimeoutBody<B> {
        // Wrapping `body` in `Option` lets us take it out (dropping the underlying connection) when the timeout fires.
        body: Option<B>,
        #[pin]
        sleep: Option<tokio::time::Sleep>,
        timeout: Duration,
        byte_count: u64,
        span: Option<Span>,
    }
}

impl<B: Body<Error = WasiHttpError> + Unpin> Body for BetweenBytesTimeoutBody<B> {
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let mut me = self.project();

        // Scope the mutable borrow so we can touch `me.body` again below.
        let poll_result = {
            let Some(body) = me.body.as_mut() else {
                // Body already dropped by a previous timeout fire.
                return Poll::Ready(None);
            };
            Pin::new(body).poll_frame(cx)
        };

        let mut record_body_size_once = |body_size: u64| {
            if let Some(span) = me.span.take() {
                span.record(otel_attribute::HTTP_RESPONSE_BODY_SIZE, body_size);
            }
        };
        match poll_result {
            Poll::Ready(value) => {
                me.sleep.as_mut().set(None);

                match &value {
                    Some(Ok(frame)) => {
                        if let Some(data) = frame.data_ref() {
                            *me.byte_count += data.remaining() as u64;
                        }
                        if me.body.as_ref().is_some_and(|b| b.is_end_stream()) {
                            record_body_size_once(*me.byte_count);
                        }
                    }
                    None => {
                        record_body_size_once(*me.byte_count);
                    }
                    Some(Err(e)) => {
                        tracing::warn!("error reading response body: {e:?}");
                    }
                }

                Poll::Ready(value)
            }
            Poll::Pending => {
                if me.sleep.is_none() {
                    me.sleep.as_mut().set(Some(tokio::time::sleep(*me.timeout)));
                }
                task::ready!(me.sleep.as_pin_mut().unwrap().poll(cx));

                // Drop the inner body immediately to free resources (like sockets)
                // rather than waiting for the guest to release the resource.
                *me.body = None;
                record_body_size_once(*me.byte_count);

                Poll::Ready(Some(Err(WasiHttpError::ConnectionReadTimeout)))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.body.as_ref().is_none_or(|b| b.is_end_stream())
    }

    fn size_hint(&self) -> SizeHint {
        self.body
            .as_ref()
            .map(|b| b.size_hint())
            .unwrap_or_default()
    }
}

pub(crate) fn add_to_linker<C>(ctx: &mut C) -> anyhow::Result<()>
where
    C: spin_factors::InitContext<OutboundHttpFactor>,
{
    let linker = ctx.linker();

    fn get_http<C>(store: &mut C::StoreData) -> WasiHttpCtxView<'_>
    where
        C: spin_factors::InitContext<OutboundHttpFactor>,
    {
        let (state, table) = C::get_data_with_table(store);
        let ctx = &mut state.wasi_http_ctx;
        WasiHttpCtxView {
            ctx,
            table,
            hooks: &mut state.hooks,
        }
    }

    let get_http = get_http::<C> as fn(&mut C::StoreData) -> WasiHttpCtxView<'_>;
    wasmtime_wasi_http::p2::bindings::http::outgoing_handler::add_to_linker::<_, HasHttp>(
        linker, get_http,
    )?;
    wasmtime_wasi_http::p2::bindings::http::types::add_to_linker::<_, HasHttp>(
        linker,
        &Default::default(),
        get_http,
    )?;

    fn get_http_p3<C>(store: &mut C::StoreData) -> WasiHttpCtxView<'_>
    where
        C: spin_factors::InitContext<OutboundHttpFactor>,
    {
        let (state, table) = C::get_data_with_table(store);
        let ctx = &mut state.wasi_http_ctx;
        WasiHttpCtxView {
            ctx,
            table,
            hooks: &mut state.hooks,
        }
    }

    let get_http_p3 = get_http_p3::<C> as fn(&mut C::StoreData) -> WasiHttpCtxView<'_>;
    p3::bindings::http::client::add_to_linker::<_, WasiHttp>(linker, get_http_p3)?;
    p3::bindings::http::types::add_to_linker::<_, WasiHttp>(linker, get_http_p3)?;

    wasi_2023_10_18::add_to_linker(linker, get_http)?;
    wasi_2023_11_10::add_to_linker(linker, get_http)?;
    wasi_2026_03_15::add_to_linker(linker, get_http_p3)?;

    Ok(())
}

impl OutboundHttpFactor {
    pub fn get_wasi_http_impl(
        runtime_instance_state: &mut impl RuntimeFactorsInstanceState,
    ) -> Option<WasiHttpCtxView<'_>> {
        let (state, table) = runtime_instance_state.get_with_table::<OutboundHttpFactor>()?;
        let ctx = &mut state.wasi_http_ctx;
        Some(WasiHttpCtxView {
            ctx,
            table,
            hooks: &mut state.hooks,
        })
    }
}

type OutgoingRequest = http::Request<HyperOutgoingBody>;

struct RequestSender {
    trace_context: Option<opentelemetry::Context>,
    allowed_hosts: OutboundAllowedHosts,
    blocked_networks: BlockedNetworks,
    component_tls_configs: ComponentTlsClientConfigs,
    self_request_origin: Option<SelfRequestOrigin>,
    request_interceptor: Option<Arc<dyn OutboundHttpInterceptor>>,
    http_clients: HttpClients,
    semaphore: ConnectionSemaphore,
    tcp_nodelay: bool,
}

impl RequestSender {
    async fn send(
        self,
        mut request: OutgoingRequest,
        mut config: OutgoingRequestConfig,
    ) -> Result<IncomingResponse, WasiHttpError> {
        self.prepare_request(&mut request, &mut config).await?;

        if let Some(context) = &self.trace_context {
            spin_telemetry::inject_trace_context_from(&mut request, context);
        } else {
            spin_telemetry::inject_trace_context(&mut request);
        }

        // Run any configured request interceptor
        let mut override_connect_addr = None;
        if let Some(interceptor) = &self.request_interceptor {
            let intercept_request = std::mem::take(&mut request).into();
            // Service chaining dispatches directly to the next component, so
            // there is no HTTP server to extract the injected headers.
            let intercept = interceptor.intercept(intercept_request);
            let outcome = match &self.trace_context {
                Some(context) => intercept.with_context(context.clone()).await,
                None => intercept.await,
            };
            match outcome.map_err(|e| match e.downcast() {
                Ok(e) => WasiHttpError::from(e),
                Err(_) => WasiHttpError::InternalError(None),
            })? {
                InterceptOutcome::Continue(mut req) => {
                    override_connect_addr = req.override_connect_addr.take();
                    request = req.into_hyper_request();
                }
                InterceptOutcome::Complete(resp) => {
                    let resp = IncomingResponse { resp, worker: None };
                    return Ok(resp);
                }
            }
        }

        // Backfill span fields after potentially updating the URL in the interceptor
        let span = tracing::Span::current();
        if let Some(addr) = override_connect_addr {
            span.record(otel_attribute::SERVER_ADDRESS, addr.ip().to_string());
            span.record(otel_attribute::SERVER_PORT, addr.port());
        } else if let Some(authority) = request.uri().authority() {
            span.record(otel_attribute::SERVER_ADDRESS, authority.host());
            if let Some(port) = authority.port_u16() {
                span.record(otel_attribute::SERVER_PORT, port);
            }
        }

        record_content_length_header(
            &span,
            request.headers(),
            "http.request.header.content-length",
        );

        Ok(self
            .send_request(request, config, override_connect_addr)
            .await?)
    }

    async fn prepare_request(
        &self,
        request: &mut OutgoingRequest,
        config: &mut OutgoingRequestConfig,
    ) -> Result<(), ErrorCode> {
        // wasmtime-wasi-http fills in scheme and authority for relative URLs
        // (e.g. https://:443/<path>), which makes them hard to reason about.
        // Undo that here.
        let uri = request.uri_mut();
        if uri
            .authority()
            .is_some_and(|authority| authority.host().is_empty())
        {
            let mut builder = http::uri::Builder::new();
            if let Some(paq) = uri.path_and_query() {
                builder = builder.path_and_query(paq.clone());
            }
            *uri = builder.build().unwrap();
        }
        tracing::Span::current().record(otel_attribute::URL_FULL, uri.to_string());

        let is_self_request = match request.uri().authority() {
            // Some SDKs require an authority, so we support e.g. http://self.alt/self-request
            Some(authority) => authority.host() == "self.alt",
            // Otherwise self requests have no authority
            None => true,
        };

        // Enforce allowed_outbound_hosts
        let is_allowed = if is_self_request {
            self.allowed_hosts
                .check_relative_url(&["http", "https"])
                .await
                .unwrap_or(false)
        } else {
            self.allowed_hosts
                .check_url(&request.uri().to_string(), "https")
                .await
                .unwrap_or(false)
        };
        if !is_allowed {
            return Err(ErrorCode::HttpRequestDenied);
        }

        if is_self_request {
            // Replace the authority with the "self request origin"
            let Some(origin) = self.self_request_origin.as_ref() else {
                tracing::error!(
                    "Couldn't handle outbound HTTP request to relative URI; no origin set"
                );
                return Err(ErrorCode::HttpRequestUriInvalid);
            };

            config.use_tls = origin.use_tls();

            request.headers_mut().insert(HOST, origin.host_header());

            let path_and_query = request.uri().path_and_query().cloned();
            *request.uri_mut() = origin.clone().into_uri(path_and_query);
        }

        // Some servers (looking at you nginx) don't like a host header even though
        // http/2 allows it: https://github.com/hyperium/hyper/issues/3298.
        //
        // Note that we do this _before_ invoking the request interceptor.  It may
        // decide to add the `host` header back in, regardless of the nginx bug, in
        // which case we'll let it do so without interferring.
        //
        // TODO: This is invalid for HTTP/1.x requests, which require a `host`
        // header, but as of this writing there's no way for us to do it only
        // for HTTP/2 requests without e.g. forking `hyper-util` since we give
        // up ownership of the request when we pass it to `Client::request`, and
        // that happens before ALPN negotiation determines the protocol version.
        // We could fork or replace `hyper-util`, but neither option is
        // appealing at this time.
        request.headers_mut().remove(HOST);
        Ok(())
    }

    async fn send_request(
        self,
        request: OutgoingRequest,
        config: OutgoingRequestConfig,
        override_connect_addr: Option<SocketAddr>,
    ) -> Result<IncomingResponse, ErrorCode> {
        let OutgoingRequestConfig {
            use_tls,
            connect_timeout,
            first_byte_timeout,
        } = config;

        let tls_client_config = if use_tls {
            let host = request.uri().host().unwrap_or_default();
            Some(self.component_tls_configs.get_client_config(host).clone())
        } else {
            None
        };

        let resp = CONNECT_OPTIONS.scope(
            ConnectOptions {
                blocked_networks: self.blocked_networks,
                connect_timeout,
                tls_client_config,
                override_connect_addr,
                semaphore: self.semaphore,
                tcp_nodelay: self.tcp_nodelay,
            },
            async move {
                if use_tls {
                    self.http_clients.https.request(request).await
                } else {
                    // For development purposes, allow configuring plaintext HTTP/2 for a specific host.
                    let h2c_prior_knowledge_host =
                        std::env::var("SPIN_OUTBOUND_H2C_PRIOR_KNOWLEDGE").ok();
                    let use_h2c = h2c_prior_knowledge_host.as_deref()
                        == request.uri().authority().map(|a| a.as_str());

                    if use_h2c {
                        self.http_clients.http2.request(request).await
                    } else {
                        self.http_clients.http1.request(request).await
                    }
                }
            },
        );

        let resp = timeout(first_byte_timeout, resp)
            .await
            .map_err(|_| ErrorCode::ConnectionReadTimeout)?
            .map_err(hyper_legacy_request_error)?
            .map(|body| {
                body.map_err(hyper_request_error)
                    .map_err(WasiHttpError::from)
                    .boxed_unsync()
            });

        let span = tracing::Span::current();
        span.record(
            otel_attribute::HTTP_RESPONSE_STATUS_CODE,
            resp.status().as_u16(),
        );

        record_content_length_header(&span, resp.headers(), "http.response.header.content-length");

        Ok(IncomingResponse { resp, worker: None })
    }
}

type HttpClient = Client<HttpConnector, HyperOutgoingBody>;
type HttpsClient = Client<HttpsConnector, HyperOutgoingBody>;

#[derive(Clone)]
pub(super) struct HttpClients {
    /// Used for non-TLS HTTP/1 connections.
    http1: HttpClient,
    /// Used for non-TLS HTTP/2 connections (e.g. when h2 prior knowledge is available).
    http2: HttpClient,
    /// Used for HTTP-over-TLS connections, using ALPN to negotiate the HTTP version.
    https: HttpsClient,
}

impl HttpClients {
    pub(super) fn new(enable_pooling: bool) -> Self {
        let builder = move || {
            let mut builder = Client::builder(TokioExecutor::new());
            if enable_pooling {
                builder.pool_timer(TokioTimer::new());
            } else {
                builder.pool_max_idle_per_host(0);
            }
            builder
        };
        Self {
            http1: builder().build(HttpConnector),
            http2: builder().http2_only(true).build(HttpConnector),
            https: builder().build(HttpsConnector),
        }
    }
}

tokio::task_local! {
    /// The options used when establishing a new connection.
    ///
    /// We must use task-local variables for these config options when using
    /// `hyper_util::client::legacy::Client::request` because there's no way to plumb
    /// them through as parameters.  Moreover, if there's already a pooled connection
    /// ready, we'll reuse that and ignore these options anyway. After each connection
    /// is established, the options are dropped.
    static CONNECT_OPTIONS: ConnectOptions;
}

#[derive(Clone)]
struct ConnectOptions {
    /// The blocked networks configuration.
    blocked_networks: BlockedNetworks,
    /// Timeout for establishing a TCP connection.
    connect_timeout: Duration,
    /// TLS client configuration to use, if any.
    tls_client_config: Option<TlsClientConfig>,
    /// If set, override the address to connect to instead of using the given `uri`'s authority.
    override_connect_addr: Option<SocketAddr>,
    /// Semaphore to limit concurrent outbound connections.
    semaphore: ConnectionSemaphore,
    /// Set TCP_NODELAY.
    tcp_nodelay: bool,
}

impl ConnectOptions {
    /// Establish a TCP connection to the given URI and default port.
    async fn connect_tcp(
        &self,
        uri: &Uri,
        default_port: u16,
    ) -> Result<PermittedTcpStream, ErrorCode> {
        let mut socket_addrs = match self.override_connect_addr {
            Some(override_connect_addr) => vec![override_connect_addr],
            None => {
                let authority = uri.authority().ok_or(ErrorCode::HttpRequestUriInvalid)?;

                let host_and_port = if authority.port().is_some() {
                    authority.as_str().to_string()
                } else {
                    format!("{}:{}", authority.as_str(), default_port)
                };

                let socket_addrs = tokio::net::lookup_host(&host_and_port)
                    .await
                    .map_err(|err| {
                        tracing::debug!(?host_and_port, ?err, "Error resolving host");
                        dns_error("address not available".into(), 0)
                    })?
                    .collect::<Vec<_>>();
                tracing::debug!(?host_and_port, ?socket_addrs, "Resolved host");
                socket_addrs
            }
        };

        // Remove blocked IPs
        crate::remove_blocked_addrs(&self.blocked_networks, &mut socket_addrs)?;

        let connect = async {
            // If we're limiting concurrent outbound requests, acquire a permit
            let permit = self.semaphore.acquire().await;
            (TcpStream::connect(&*socket_addrs).await, permit)
        };

        // Make sure that the connect timeout applies to both acquiring the outbound request permit and establishing the TCP connection,
        // since acquiring the permit could potentially take a long time if there are many outbound requests happening.
        let (stream, permit) = timeout(self.connect_timeout, connect)
            .await
            .map_err(|_| ErrorCode::ConnectionTimeout)?;
        let permit = permit.map_err(|_| ErrorCode::ConnectionLimitReached)?;
        let stream = stream.map_err(|err| match err.kind() {
            std::io::ErrorKind::AddrNotAvailable => dns_error("address not available".into(), 0),
            _ => ErrorCode::ConnectionRefused,
        })?;
        if self.tcp_nodelay {
            _ = stream.set_nodelay(true);
        }
        Ok(PermittedTcpStream {
            inner: stream,
            _permit: permit,
        })
    }

    /// Establish a TLS connection to the given URI and default port.
    async fn connect_tls(
        &self,
        uri: &Uri,
        default_port: u16,
    ) -> Result<TlsStream<PermittedTcpStream>, ErrorCode> {
        let tcp_stream = self.connect_tcp(uri, default_port).await?;

        let mut tls_client_config = self.tls_client_config.as_deref().unwrap().clone();
        tls_client_config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

        let connector = tokio_rustls::TlsConnector::from(Arc::new(tls_client_config));
        let domain = rustls::pki_types::ServerName::try_from(uri.host().unwrap())
            .map_err(|e| {
                tracing::warn!("dns lookup error: {e:?}");
                dns_error("invalid dns name".into(), 0)
            })?
            .to_owned();
        connector.connect(domain, tcp_stream).await.map_err(|e| {
            tracing::warn!("tls protocol error: {e:?}");
            ErrorCode::TlsProtocolError
        })
    }
}

/// A connector the uses `ConnectOptions`
#[derive(Clone)]
struct HttpConnector;

impl HttpConnector {
    async fn connect(uri: Uri) -> Result<TokioIo<PermittedTcpStream>, ErrorCode> {
        let stream = CONNECT_OPTIONS.get().connect_tcp(&uri, 80).await?;
        Ok(TokioIo::new(stream))
    }
}

impl Service<Uri> for HttpConnector {
    type Response = TokioIo<PermittedTcpStream>;
    type Error = ErrorCode;
    type Future =
        Pin<Box<dyn Future<Output = Result<TokioIo<PermittedTcpStream>, ErrorCode>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        Box::pin(async move { Self::connect(uri).await })
    }
}

/// A connector that establishes TLS connections using `rustls` and `ConnectOptions`.
#[derive(Clone)]
struct HttpsConnector;

impl HttpsConnector {
    async fn connect(uri: Uri) -> Result<TokioIo<RustlsStream>, ErrorCode> {
        let stream = CONNECT_OPTIONS.get().connect_tls(&uri, 443).await?;
        Ok(TokioIo::new(RustlsStream(stream)))
    }
}

impl Service<Uri> for HttpsConnector {
    type Response = TokioIo<RustlsStream>;
    type Error = ErrorCode;
    type Future = Pin<Box<dyn Future<Output = Result<TokioIo<RustlsStream>, ErrorCode>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        Box::pin(async move { Self::connect(uri).await })
    }
}

struct RustlsStream(TlsStream<PermittedTcpStream>);

impl Connection for RustlsStream {
    fn connected(&self) -> Connected {
        if self.0.get_ref().1.alpn_protocol() == Some(b"h2") {
            self.0.get_ref().0.connected().negotiated_h2()
        } else {
            self.0.get_ref().0.connected()
        }
    }
}

impl AsyncRead for RustlsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<Result<(), std::io::Error>> {
        Pin::new(&mut self.get_mut().0).poll_read(cx, buf)
    }
}

impl AsyncWrite for RustlsStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, std::io::Error>> {
        Pin::new(&mut self.get_mut().0).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), std::io::Error>> {
        Pin::new(&mut self.get_mut().0).poll_flush(cx)
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), std::io::Error>> {
        Pin::new(&mut self.get_mut().0).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<Result<usize, std::io::Error>> {
        Pin::new(&mut self.get_mut().0).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.0.is_write_vectored()
    }
}

/// A TCP stream that holds a permit indicating that it is allowed to exist.
struct PermittedTcpStream {
    /// The wrapped TCP stream.
    inner: TcpStream,
    /// A permit indicating that this stream is allowed to exist.
    ///
    /// When this stream is dropped, the permit is also dropped, allowing another
    /// connection to be established.
    _permit: ConnectionPermit,
}

impl Connection for PermittedTcpStream {
    fn connected(&self) -> Connected {
        self.inner.connected()
    }
}

impl AsyncRead for PermittedTcpStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for PermittedTcpStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, std::io::Error>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), std::io::Error>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), std::io::Error>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// Translate a [`hyper::Error`] to a wasi-http `ErrorCode` in the context of a request.
fn hyper_request_error(err: hyper::Error) -> ErrorCode {
    // If there's a source, we might be able to extract a wasi-http error from it.
    if let Some(cause) = err.source()
        && let Some(err) = cause.downcast_ref::<ErrorCode>()
    {
        return err.clone();
    }

    tracing::warn!("hyper request error: {err:?}");

    ErrorCode::HttpProtocolError
}

/// Translate a [`hyper_util::client::legacy::Error`] to a wasi-http `ErrorCode` in the context of a request.
fn hyper_legacy_request_error(err: hyper_util::client::legacy::Error) -> ErrorCode {
    // If there's a source, we might be able to extract a wasi-http error from it.
    if let Some(cause) = err.source()
        && let Some(err) = cause.downcast_ref::<ErrorCode>()
    {
        return err.clone();
    }

    tracing::warn!("hyper request error: {err:?}");

    ErrorCode::HttpProtocolError
}

fn dns_error(rcode: String, info_code: u16) -> ErrorCode {
    ErrorCode::DnsError(
        wasmtime_wasi_http::p2::bindings::http::types::DnsErrorPayload {
            rcode: Some(rcode),
            info_code: Some(info_code),
        },
    )
}

fn record_content_length_header(span: &Span, headers: &HeaderMap, attr_name: &'static str) {
    if let Some(content_length) = headers.get(CONTENT_LENGTH)
        && let Ok(size_str) = content_length.to_str()
    {
        span.set_attribute(attr_name, size_str.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spin_factor_outbound_networking::LimitedSemaphore;

    /// Regression test: the connect timeout must cover permit acquisition, not
    /// just the TCP handshake.  Before the fix, a fully-saturated semaphore
    /// caused `connect_tcp` to hang indefinitely; after the fix it returns
    /// `ConnectionTimeout` within the configured deadline.
    #[tokio::test]
    async fn connect_timeout_applies_to_permit_acquisition() {
        // Create a semaphore with exactly 1 permit and immediately exhaust it, leaving
        // 0 permits available.  This simulates all outbound-connection slots being occupied.
        let conn_semaphore = ConnectionSemaphore::new(
            None,
            Some(LimitedSemaphore::new(1)),
            "test",
            "app-id".into(),
            None,
        );
        let _held = conn_semaphore
            .try_acquire()
            .expect("exhausting the single permit");

        let options = ConnectOptions {
            // No blocked networks; we want the address to pass the filter.
            blocked_networks: BlockedNetworks::default(),
            // A very short deadline so the test runs quickly.
            connect_timeout: Duration::from_millis(50),
            tls_client_config: None,
            // Skip DNS by supplying the address directly.
            override_connect_addr: Some("127.0.0.1:1".parse().unwrap()),
            semaphore: conn_semaphore,
            tcp_nodelay: true,
        };

        // `connect_tcp` must time out while waiting for a permit rather than
        // blocking forever.
        let result = options
            .connect_tcp(&Uri::from_static("http://test.example"), 80)
            .await;

        assert!(
            matches!(result, Err(ErrorCode::ConnectionTimeout)),
            "expected ConnectionTimeout"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn send_request_propagates_request_trace_context_across_worker_switch() {
        run_trace_propagation_test(true).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn send_request_propagates_parent_trace_context_when_client_span_filtered() {
        run_trace_propagation_test(false).await;
    }

    async fn run_trace_propagation_test(client_span_enabled: bool) {
        use std::sync::{Mutex, Once};

        use http::Response;
        use http_body_util::Empty;
        use opentelemetry::trace::{
            SpanContext, SpanId, TraceFlags, TraceId, TraceState, TracerProvider as _,
        };
        use opentelemetry_sdk::{propagation::TraceContextPropagator, trace::SdkTracerProvider};
        use spin_factor_outbound_networking::OutboundNetworkingFactor;
        use spin_factor_variables::VariablesFactor;
        use spin_factors::RuntimeFactors;
        use spin_factors_test::{TestEnvironment, toml};
        use spin_world::async_trait;
        use tracing_subscriber::{Layer as _, filter::filter_fn, layer::SubscriberExt as _};

        use crate::intercept::InterceptRequest;

        #[derive(RuntimeFactors)]
        struct TestFactors {
            variables: VariablesFactor,
            networking: OutboundNetworkingFactor,
            http: OutboundHttpFactor,
        }

        static PROPAGATOR: Once = Once::new();
        PROPAGATOR.call_once(|| {
            opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
        });

        #[derive(Default)]
        struct Captured {
            traceparent: Option<String>,
            tracestate: Option<String>,
            interceptor_trace_id: Option<TraceId>,
        }

        struct CaptureInterceptor {
            captured: Arc<Mutex<Captured>>,
        }

        #[async_trait]
        impl OutboundHttpInterceptor for CaptureInterceptor {
            async fn intercept(
                &self,
                request: InterceptRequest,
            ) -> wasmtime_wasi_http::p2::HttpResult<InterceptOutcome> {
                let mut out = self.captured.lock().unwrap();
                out.traceparent = request
                    .headers()
                    .get("traceparent")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                out.tracestate = request
                    .headers()
                    .get("tracestate")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let current_ctx = opentelemetry::Context::current();
                out.interceptor_trace_id = Some(current_ctx.span().span_context().trace_id());
                let resp = Response::builder()
                    .status(200)
                    .body(
                        Empty::<Bytes>::new()
                            .map_err(|never: std::convert::Infallible| match never {})
                            .boxed_unsync(),
                    )
                    .unwrap();
                Ok(InterceptOutcome::Complete(resp))
            }
        }

        let provider = SdkTracerProvider::builder().build();
        let otel_layer = tracing_opentelemetry::layer()
            .with_tracer(provider.tracer("test"))
            .with_filter(filter_fn(move |meta| {
                client_span_enabled || meta.name() != "spin_outbound_http.send_request"
            }));
        let subscriber = tracing_subscriber::registry().with(otel_layer);
        let _guard = tracing::subscriber::set_default(subscriber);

        let trace_id_1 = TraceId::from_hex("11111111111111111111111111111111").unwrap();
        let parent_span_id_1 = SpanId::from_hex("2222222222222222").unwrap();
        let req1_context =
            opentelemetry::Context::new().with_remote_span_context(SpanContext::new(
                trace_id_1,
                parent_span_id_1,
                TraceFlags::SAMPLED,
                true,
                TraceState::from_key_value([("test", "example")]).unwrap(),
            ));
        let req2_context =
            opentelemetry::Context::new().with_remote_span_context(SpanContext::new(
                TraceId::from_hex("33333333333333333333333333333333").unwrap(),
                SpanId::from_hex("4444444444444444").unwrap(),
                TraceFlags::SAMPLED,
                true,
                TraceState::default(),
            ));

        let factors = TestFactors {
            variables: VariablesFactor::default(),
            networking: OutboundNetworkingFactor::new(),
            http: OutboundHttpFactor::default(),
        };
        let env = TestEnvironment::new(factors).extend_manifest(toml! {
            [component.test-component]
            source = "does-not-exist.wasm"
            allowed_outbound_hosts = ["http://*"]
        });
        let mut state = env.build_instance_state().await.unwrap();

        let captured = Arc::new(Mutex::new(Captured::default()));
        state
            .http
            .set_request_interceptor(CaptureInterceptor {
                captured: Arc::clone(&captured),
            })
            .unwrap();
        let traces = state.http.enable_request_tracing();
        traces.set_test_active_context(Some(req1_context));

        // Start send_request while Request 1 is active on the shared worker (with no ambient span).
        let view = OutboundHttpFactor::get_wasi_http_impl(&mut state).unwrap();
        let req = http::Request::get("http://example.com/target")
            .body(
                Empty::<Bytes>::new()
                    .map_err(|never: std::convert::Infallible| match never {})
                    .boxed_unsync(),
            )
            .unwrap();
        let send_fut = view
            .hooks
            .send_request(req, None, Box::new(async { Ok(()) }));

        // Simulate the shared worker switching to Request 2 before Request 1's send future is polled.
        traces.set_test_active_context(Some(req2_context));

        let (_resp, cleanup) = Box::into_pin(send_fut)
            .await
            .expect("intercepted request should succeed");
        Box::into_pin(cleanup)
            .await
            .expect("cleanup future should succeed");

        let captured = captured.lock().unwrap();
        let traceparent = captured
            .traceparent
            .as_deref()
            .expect("traceparent header should be injected");
        assert!(
            traceparent.starts_with("00-11111111111111111111111111111111-"),
            "expected traceparent for request 1 trace ID, got {traceparent}"
        );
        if client_span_enabled {
            assert_ne!(
                traceparent, "00-11111111111111111111111111111111-2222222222222222-01",
                "expected child client span ID when client span is enabled"
            );
        } else {
            assert_eq!(
                traceparent, "00-11111111111111111111111111111111-2222222222222222-01",
                "expected fallback to handler parent span when client span is filtered"
            );
        }
        assert_eq!(captured.tracestate.as_deref(), Some("test=example"));
        assert_eq!(captured.interceptor_trace_id, Some(trace_id_1));
    }
}
