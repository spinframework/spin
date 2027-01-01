use opentelemetry::{
    global,
    propagation::{Extractor, Injector},
};
use tracing_opentelemetry::OpenTelemetrySpanExt;

/// Injects the current W3C TraceContext into the provided request.
pub fn inject_trace_context<'a>(req: impl Into<HeaderInjector<'a>>) {
    inject_trace_context_from(req, &tracing::Span::current().context());
}

/// Injects a W3C TraceContext captured before handing a request to another task.
pub fn inject_trace_context_from<'a>(
    req: impl Into<HeaderInjector<'a>>,
    context: &opentelemetry::Context,
) {
    let mut injector = req.into();
    global::get_text_map_propagator(|propagator| {
        propagator.inject_context(context, &mut injector);
    });
}

/// Extracts the W3C TraceContext from the provided request and sets it as the parent of the
/// current span.
pub fn extract_trace_context<'a>(req: impl Into<HeaderExtractor<'a>>) {
    let extractor = req.into();
    let parent_context =
        global::get_text_map_propagator(|propagator| propagator.extract(&extractor));
    tracing::Span::current().set_parent(parent_context);
}

pub enum HeaderInjector<'a> {
    Http0(&'a mut http0::HeaderMap),
    Http1(&'a mut http1::HeaderMap),
}

impl Injector for HeaderInjector<'_> {
    fn set(&mut self, key: &str, value: String) {
        match self {
            HeaderInjector::Http0(headers) => {
                if let Ok(name) = http0::header::HeaderName::from_bytes(key.as_bytes())
                    && let Ok(val) = http0::header::HeaderValue::from_str(&value)
                {
                    headers.insert(name, val);
                }
            }
            HeaderInjector::Http1(headers) => {
                if let Ok(name) = http1::header::HeaderName::from_bytes(key.as_bytes())
                    && let Ok(val) = http1::header::HeaderValue::from_str(&value)
                {
                    headers.insert(name, val);
                }
            }
        }
    }
}

impl<'a, T> From<&'a mut http0::Request<T>> for HeaderInjector<'a> {
    fn from(req: &'a mut http0::Request<T>) -> Self {
        Self::Http0(req.headers_mut())
    }
}

impl<'a, T> From<&'a mut http1::Request<T>> for HeaderInjector<'a> {
    fn from(req: &'a mut http1::Request<T>) -> Self {
        Self::Http1(req.headers_mut())
    }
}

impl<'a> From<&'a mut http0::HeaderMap> for HeaderInjector<'a> {
    fn from(headers: &'a mut http0::HeaderMap) -> Self {
        Self::Http0(headers)
    }
}

impl<'a> From<&'a mut http1::HeaderMap> for HeaderInjector<'a> {
    fn from(headers: &'a mut http1::HeaderMap) -> Self {
        Self::Http1(headers)
    }
}

pub enum HeaderExtractor<'a> {
    Http0(&'a http0::HeaderMap),
    Http1(&'a http1::HeaderMap),
}

impl Extractor for HeaderExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        match self {
            HeaderExtractor::Http0(headers) => {
                headers.get(key).map(|v| v.to_str().unwrap_or_default())
            }
            HeaderExtractor::Http1(headers) => {
                headers.get(key).map(|v| v.to_str().unwrap_or_default())
            }
        }
    }

    fn keys(&self) -> Vec<&str> {
        match self {
            HeaderExtractor::Http0(headers) => headers.keys().map(|k| k.as_str()).collect(),
            HeaderExtractor::Http1(headers) => headers.keys().map(|k| k.as_str()).collect(),
        }
    }
}

impl<'a, T> From<&'a http0::Request<T>> for HeaderExtractor<'a> {
    fn from(req: &'a http0::Request<T>) -> Self {
        Self::Http0(req.headers())
    }
}

impl<'a, T> From<&'a http1::Request<T>> for HeaderExtractor<'a> {
    fn from(req: &'a http1::Request<T>) -> Self {
        Self::Http1(req.headers())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::trace::{
        SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId, TraceState,
    };
    use opentelemetry_sdk::propagation::TraceContextPropagator;

    #[test]
    fn inject_trace_context_from_preserves_captured_context_when_detached() {
        global::set_text_map_propagator(TraceContextPropagator::new());

        let span_context = SpanContext::new(
            TraceId::from_hex("11111111111111111111111111111111").unwrap(),
            SpanId::from_hex("2222222222222222").unwrap(),
            TraceFlags::SAMPLED,
            true,
            TraceState::from_key_value([("test", "example")]).unwrap(),
        );
        let captured = opentelemetry::Context::new().with_remote_span_context(span_context);

        let mut req = http1::Request::get("http://example.com/target")
            .body(())
            .unwrap();
        inject_trace_context_from(&mut req, &captured);

        assert_eq!(
            req.headers()
                .get("traceparent")
                .and_then(|v| v.to_str().ok()),
            Some("00-11111111111111111111111111111111-2222222222222222-01")
        );
        assert_eq!(
            req.headers()
                .get("tracestate")
                .and_then(|v| v.to_str().ok()),
            Some("test=example")
        );
    }
}
