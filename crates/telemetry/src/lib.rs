use std::io::IsTerminal;

use anyhow::Context;
use env::otel_logs_enabled;
use env::otel_metrics_enabled;
use env::otel_tracing_enabled;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::resource::ResourceDetector;
use tracing_subscriber::{EnvFilter, Layer, fmt, prelude::*, registry};

mod alert_in_dev;
pub mod detector;
pub mod env;
pub mod logs;
pub mod metrics;
mod propagation;
pub mod traces;

#[cfg(feature = "testing")]
pub mod testing;

pub use metrics::HistogramBuckets;
pub use propagation::extract_trace_context;
pub use propagation::inject_trace_context;

/// Per-layer filter for Spin's stderr formatting layer.
///
/// Application log events are identified by a static field name, so they can be
/// suppressed without using `EnvFilter`'s dynamic field directives. Keeping the
/// default filter static lets tracing cache most hot-path callsites as disabled
/// instead of re-evaluating field filters for every span and event.
struct SpinFmtFilter {
    inner: EnvFilter,
}

impl SpinFmtFilter {
    fn new(inner: EnvFilter) -> Self {
        Self { inner }
    }

    fn is_app_log(metadata: &tracing::Metadata<'_>) -> bool {
        metadata.fields().field("app_log").is_some()
            || metadata.fields().field("app_log_non_utf8").is_some()
    }
}

impl<S> tracing_subscriber::layer::Filter<S> for SpinFmtFilter {
    fn enabled(
        &self,
        metadata: &tracing::Metadata<'_>,
        cx: &tracing_subscriber::layer::Context<'_, S>,
    ) -> bool {
        if Self::is_app_log(metadata) {
            return false;
        }
        <EnvFilter as tracing_subscriber::layer::Filter<S>>::enabled(&self.inner, metadata, cx)
    }

    fn callsite_enabled(
        &self,
        metadata: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        if Self::is_app_log(metadata) {
            return tracing::subscriber::Interest::never();
        }
        <EnvFilter as tracing_subscriber::layer::Filter<S>>::callsite_enabled(&self.inner, metadata)
    }

    fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
        <EnvFilter as tracing_subscriber::layer::Filter<S>>::max_level_hint(&self.inner)
    }

    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        id: &tracing::span::Id,
        cx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        <EnvFilter as tracing_subscriber::layer::Filter<S>>::on_new_span(
            &self.inner,
            attrs,
            id,
            cx,
        );
    }

    fn on_record(
        &self,
        id: &tracing::span::Id,
        values: &tracing::span::Record<'_>,
        cx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        <EnvFilter as tracing_subscriber::layer::Filter<S>>::on_record(&self.inner, id, values, cx);
    }

    fn on_enter(&self, id: &tracing::span::Id, cx: tracing_subscriber::layer::Context<'_, S>) {
        <EnvFilter as tracing_subscriber::layer::Filter<S>>::on_enter(&self.inner, id, cx);
    }

    fn on_exit(&self, id: &tracing::span::Id, cx: tracing_subscriber::layer::Context<'_, S>) {
        <EnvFilter as tracing_subscriber::layer::Filter<S>>::on_exit(&self.inner, id, cx);
    }

    fn on_close(&self, id: tracing::span::Id, cx: tracing_subscriber::layer::Context<'_, S>) {
        <EnvFilter as tracing_subscriber::layer::Filter<S>>::on_close(&self.inner, id, cx);
    }
}

/// Initializes telemetry for Spin using the [tracing] library.
///
/// Under the hood this involves initializing a [tracing::Subscriber] with multiple [Layer]s. One
/// [Layer] emits [tracing] events to stderr, and another sends spans to an OTel collector. Metrics
/// are handled separately from the tracing [Layer]s: a global OTel meter provider is registered
/// directly, and the metric macros in [`metrics`] record to it without going through `tracing`.
///
/// Configuration for the OTel layers and the meter provider is pulled from the environment. This
/// sets the global [tracing::Subscriber] and the global OTel meter provider, so it should be
/// called early in the process before any other code that emits telemetry.
///
/// Examples of emitting traces from Spin:
///
/// ```no_run
/// # use tracing::instrument;
/// # use tracing::Level;
/// #[instrument(name = "span_name", err(level = Level::INFO), fields(otel.name = "dynamically set name"))]
/// fn func_you_want_to_trace() -> anyhow::Result<String> {
///     Ok("Hello, world!".to_string())
/// }
/// ```
///
/// Some notes on tracing:
///
/// - If you don't want the span to be collected by default emit it at a trace or debug level.
/// - Make sure you `.in_current_span()` any spawned tasks so the span context is propagated.
/// - Use the otel.name attribute to dynamically set the span name.
/// - Use the err argument to have instrument automatically handle errors.
///
/// Examples of emitting metrics from Spin:
///
/// ```no_run
/// spin_telemetry::metrics::counter!(spin.metric_name = 1, metric_attribute = "value");
/// ```
///
/// `histogram_buckets` lets callers override the OTel default histogram boundaries for specific
/// metrics (e.g. those recorded on a 0.0..=1.0 scale rather than millisecond durations). Pass an
/// empty `Vec` to use the defaults for everything.
pub fn init(spin_version: String, histogram_buckets: Vec<HistogramBuckets>) -> anyhow::Result<()> {
    // This layer will print all tracing library log messages to stderr. The
    // formatting layer's type is parameterized by the subscriber beneath it,
    // so expand it separately in each conditional subscriber stack below.
    macro_rules! stderr_fmt_layer {
        () => {
            fmt::layer()
                .with_writer(std::io::stderr)
                .with_ansi(std::io::stderr().is_terminal())
                .with_filter(SpinFmtFilter::new(
                    // Filter directives explained here https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html#directives
                    EnvFilter::from_default_env()
                        // Wasmtime is too noisy
                        .add_directive("wasmtime_wasi_http=warn".parse()?)
                        // Watchexec is too noisy
                        .add_directive("watchexec=off".parse()?),
                ))
        };
    }

    // Build a registry subscriber with the layers we want to use. Do not
    // compose a disabled optional OTel layer as `Option::None`: `Option`'s
    // pass-through `Layer` implementation reports interest in every callsite,
    // which would force span construction even when all real layers filter it
    // out.
    if otel_tracing_enabled() {
        let otel_tracing_layer = traces::otel_tracing_layer(spin_version.clone())
            .context("failed to initialize otel tracing")?;
        registry()
            .with(otel_tracing_layer)
            .with(stderr_fmt_layer!())
            .with(alert_in_dev::alert_in_dev_layer())
            .init();
    } else {
        registry()
            .with(stderr_fmt_layer!())
            .with(alert_in_dev::alert_in_dev_layer())
            .init();
    }

    // Used to propagate trace information in the standard W3C TraceContext format. Even if the otel
    // layer is disabled we still want to propagate trace context.
    opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());

    if otel_metrics_enabled() {
        // Initialize and register the global OTel meter provider.
        let resource_detectors: Vec<Box<dyn ResourceDetector>> = vec![Box::new(
            detector::SpinResourceDetector::new(spin_version.clone()),
        )];
        let meter_provider = metrics::metrics_provider(None, resource_detectors, histogram_buckets)
            .context("failed to initialize otel metrics")?;
        opentelemetry::global::set_meter_provider(meter_provider);
    }

    if otel_logs_enabled() {
        logs::init_otel_logging_backend(spin_version)
            .context("failed to initialize otel logging")?;
    }

    Ok(())
}

/// Build a reqwest::Client that explicitly uses rustls as the TLS backend with native root certs.
pub(crate) fn rustls_reqwest_client() -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .use_rustls_tls()
        .build()
        .context("failed to build rustls reqwest client for OTLP exporter")
}
