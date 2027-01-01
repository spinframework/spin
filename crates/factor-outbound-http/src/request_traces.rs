use std::{
    collections::HashMap,
    hash::Hash,
    sync::{Arc, Mutex},
};

use opentelemetry::trace::TraceContextExt as _;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use wasmtime::component::{TaskGroupHook, TaskGroupId};

/// Tracks the active request's OpenTelemetry trace context per Wasmtime task group
/// for a shared WASIp3 worker instance.
#[derive(Clone, Default, Debug)]
pub struct RequestTraces {
    state: Arc<Mutex<RequestTraceState<TaskGroupId>>>,
}

impl RequestTraces {
    /// Associates a newly started request task group with its handler span's
    /// OpenTelemetry context.
    pub fn start(&self, id: TaskGroupId, span: &tracing::Span) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .start(id, span.context());
    }

    /// Returns the OpenTelemetry context for the currently entered task group, if any.
    pub(crate) fn current(&self) -> Option<opentelemetry::Context> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .current()
    }

    #[cfg(test)]
    pub(crate) fn set_test_active_context(&self, context: Option<opentelemetry::Context>) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .test_override = context;
    }
}

impl TaskGroupHook for RequestTraces {
    fn handle_start(&mut self, id: TaskGroupId) -> wasmtime::Result<()> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .handle_start(id);
        Ok(())
    }

    fn handle_enter(&mut self, id: TaskGroupId) -> wasmtime::Result<()> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .handle_enter(id);
        Ok(())
    }

    fn handle_exit(&mut self, id: TaskGroupId) -> wasmtime::Result<()> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .handle_exit(id);
        Ok(())
    }

    fn handle_finish(&mut self, id: TaskGroupId) -> wasmtime::Result<()> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .handle_finish(id);
        Ok(())
    }
}

#[derive(Debug)]
struct RequestTraceState<K> {
    active: Option<K>,
    contexts: HashMap<K, opentelemetry::Context>,
    #[cfg(test)]
    test_override: Option<opentelemetry::Context>,
}

impl<K> Default for RequestTraceState<K> {
    fn default() -> Self {
        Self {
            active: None,
            contexts: HashMap::new(),
            #[cfg(test)]
            test_override: None,
        }
    }
}

impl<K: Copy + Eq + Hash> RequestTraceState<K> {
    fn start(&mut self, id: K, context: opentelemetry::Context) {
        if context.span().span_context().is_valid() {
            self.contexts.insert(id, context);
        } else {
            self.contexts.remove(&id);
        }
    }

    fn current(&self) -> Option<opentelemetry::Context> {
        #[cfg(test)]
        if let Some(context) = &self.test_override {
            return Some(context.clone());
        }
        self.active.and_then(|id| self.contexts.get(&id).cloned())
    }

    fn handle_start(&mut self, id: K) {
        self.contexts.remove(&id);
    }

    fn handle_enter(&mut self, id: K) {
        self.active = Some(id);
    }

    fn handle_exit(&mut self, id: K) {
        if self.active == Some(id) {
            self.active = None;
        }
    }

    fn handle_finish(&mut self, id: K) {
        self.contexts.remove(&id);
        if self.active == Some(id) {
            self.active = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::trace::{SpanContext, SpanId, TraceFlags, TraceId, TraceState};

    fn trace_context(id: u128) -> opentelemetry::Context {
        let span_context = SpanContext::new(
            TraceId::from(id),
            SpanId::from(id as u64),
            TraceFlags::SAMPLED,
            true,
            TraceState::default(),
        );
        opentelemetry::Context::new().with_remote_span_context(span_context)
    }

    #[test]
    fn switches_between_concurrent_task_groups_and_cleans_up_on_finish() {
        let mut state = RequestTraceState::<u32>::default();
        let ctx1 = trace_context(1);
        let ctx2 = trace_context(2);

        state.handle_start(1);
        state.start(1, ctx1);
        state.handle_start(2);
        state.start(2, ctx2);
        assert!(state.current().is_none());

        state.handle_enter(1);
        assert_eq!(
            state.current().unwrap().span().span_context().trace_id(),
            TraceId::from(1)
        );

        state.handle_exit(1);
        assert!(state.current().is_none());

        state.handle_enter(2);
        assert_eq!(
            state.current().unwrap().span().span_context().trace_id(),
            TraceId::from(2)
        );

        state.handle_exit(2);
        state.handle_finish(2);

        // Resuming group 1 restores group 1's trace context.
        state.handle_enter(1);
        assert_eq!(
            state.current().unwrap().span().span_context().trace_id(),
            TraceId::from(1)
        );

        // Finishing the active group clears both its context and active marker.
        state.handle_finish(1);
        assert!(state.current().is_none());

        // Reusing a finished task group ID without calling `start` must not leak stale state.
        state.handle_start(1);
        state.handle_enter(1);
        assert!(state.current().is_none());
    }

    #[test]
    fn ignores_invalid_empty_context() {
        let mut state = RequestTraceState::<u32>::default();
        state.handle_start(1);
        state.start(1, opentelemetry::Context::new());
        state.handle_enter(1);
        assert!(state.current().is_none());
    }
}
