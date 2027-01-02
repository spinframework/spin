use anyhow::Result;
use std::time::Instant;
use wasmtime::UpdateDeadline;

use crate::{State, WasmtimeEngine, limits::StoreLimitsAsync};

#[cfg(doc)]
use crate::EngineBuilder;

/// A `Store` holds the runtime state of a Spin instance.
///
/// In general, a `Store` is expected to live only for the lifetime of a single
/// Spin trigger invocation.
///
/// A `Store` can be built with a [`StoreBuilder`].
pub struct Store<T: 'static> {
    inner: wasmtime::Store<T>,
}

impl<T: 'static> Store<T> {
    /// Sets the execution deadline.
    ///
    /// This is a rough deadline; an instance will trap some time after this
    /// deadline, determined by [`EngineBuilder::epoch_tick_interval`] and
    /// details of the system's thread scheduler. Until the deadline is reached,
    /// the store continues yielding cooperatively via [`tokio::task::yield_now`]
    /// on each epoch tick.
    ///
    /// See [`wasmtime::Store::set_epoch_deadline`](https://docs.rs/wasmtime/latest/wasmtime/struct.Store.html#method.set_epoch_deadline).
    pub fn set_deadline(&mut self, deadline: Instant) {
        let now = Instant::now();
        let ticks = if deadline <= now {
            tracing::warn!("Execution deadline set in past: {deadline:?} < {now:?}");
            0
        } else {
            1
        };
        self.inner.set_epoch_deadline(ticks);
        self.inner.epoch_deadline_callback(move |_| {
            if Instant::now() >= deadline {
                Ok(UpdateDeadline::Interrupt)
            } else {
                Ok(yield_now_deadline())
            }
        });
    }

    /// Provides access to the inner [`wasmtime::Store`]'s data.
    pub fn data(&self) -> &T {
        self.inner.data()
    }

    /// Provides access to the inner [`wasmtime::Store`]'s data.
    pub fn data_mut(&mut self) -> &mut T {
        self.inner.data_mut()
    }

    /// Convert `self` to the inner [`wasmtime::Store`].
    pub fn into_inner(self) -> wasmtime::Store<T> {
        self.inner
    }
}

impl<T: 'static> AsRef<wasmtime::Store<T>> for Store<T> {
    fn as_ref(&self) -> &wasmtime::Store<T> {
        &self.inner
    }
}

impl<T: 'static> AsMut<wasmtime::Store<T>> for Store<T> {
    fn as_mut(&mut self) -> &mut wasmtime::Store<T> {
        &mut self.inner
    }
}

impl<T: 'static> wasmtime::AsContext for Store<T> {
    type Data = T;

    fn as_context(&self) -> wasmtime::StoreContext<'_, Self::Data> {
        self.inner.as_context()
    }
}

impl<T: 'static> wasmtime::AsContextMut for Store<T> {
    fn as_context_mut(&mut self) -> wasmtime::StoreContextMut<'_, Self::Data> {
        self.inner.as_context_mut()
    }
}

/// A builder interface for configuring a new [`Store`].
///
/// A new [`StoreBuilder`] can be obtained with [`crate::Engine::store_builder`].
pub struct StoreBuilder {
    engine: WasmtimeEngine,
    store_limits: StoreLimitsAsync,
}

impl StoreBuilder {
    // Called by Engine::store_builder.
    pub(crate) fn new(engine: WasmtimeEngine) -> Self {
        Self {
            engine,
            store_limits: StoreLimitsAsync::default(),
        }
    }

    /// Sets a maximum memory allocation limit.
    ///
    /// See [`wasmtime::ResourceLimiter::memory_growing`] (`maximum`) for
    /// details on how this limit is enforced.
    pub fn max_memory_size(&mut self, max_memory_size: usize) {
        self.store_limits = StoreLimitsAsync::new(Some(max_memory_size), None);
    }

    /// Builds a [`Store`] from this builder with given host state data.
    ///
    /// The `T` parameter must provide access to a [`State`] via `impl
    /// AsMut<State>`.
    pub fn build<T: AsState>(self, mut data: T) -> Result<Store<T>> {
        data.as_state().store_limits = self.store_limits;

        let mut inner = wasmtime::Store::new(&self.engine, data);
        inner.limiter_async(|data| &mut data.as_state().store_limits);

        // Yield cooperatively via `tokio::task::yield_now` on each epoch tick
        // so CPU-bound guests defer past Tokio's LIFO slot instead of starving
        // other tasks on the worker thread.
        inner.set_epoch_deadline(1);
        inner.epoch_deadline_callback(|_| Ok(yield_now_deadline()));

        Ok(Store { inner })
    }
}

fn yield_now_deadline() -> UpdateDeadline {
    UpdateDeadline::YieldCustom(1, Box::pin(tokio::task::yield_now()))
}

/// For consumers that need to use a type other than [`State`] as the [`Store`]
/// `data`, this trait must be implemented for that type.
pub trait AsState {
    /// Gives access to the inner [`State`].
    fn as_state(&mut self) -> &mut State;
}

impl AsState for State {
    fn as_state(&mut self) -> &mut State {
        self
    }
}
