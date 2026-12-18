mod allowed_hosts;
mod host;
pub mod runtime_config;

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

pub use host::InstanceState;
use redis::aio::MultiplexedConnection;
use runtime_config::RuntimeConfig;
use spin_factor_otel::OtelFactorState;
use spin_factor_outbound_networking::{
    ConnectionSemaphore, OutboundNetworkingFactor, build_connection_semaphore,
    config::{allowed_hosts::OutboundAllowedHosts, blocked_networks::BlockedNetworks},
};
use spin_factors::{
    ConfigureAppContext, Factor, FactorData, PrepareContext, RuntimeFactors, SelfInstanceBuilder,
    anyhow,
};
use spin_world::spin::redis::redis as v3;
use tokio::sync::watch;

use crate::allowed_hosts::AllowedHostChecker;

/// The [`Factor`] for `fermyon:spin/outbound-redis`.
#[derive(Default)]
pub struct OutboundRedisFactor {
    _priv: (),
}

impl OutboundRedisFactor {
    pub fn new() -> Self {
        Self::default()
    }
}

const REDIS_CACHE_MAX_ENTRIES: usize = 64;

/// Per-`(component_id, address)` cache of `MultiplexedConnection` handles.
///
/// `MultiplexedConnection` is `Clone` and pipelines commands over one async TCP
/// socket, avoiding a full TCP + AUTH handshake on every `open()` call. Uses a
/// nested `HashMap` under an `RwLock` so hot-path `get()` lookups take a shared
/// read lock with zero heap allocations.
#[derive(Clone, Default)]
pub struct RedisConnectionCache {
    inner: Arc<RwLock<CacheState>>,
}

#[derive(Default)]
struct CacheState {
    conns: HashMap<String, HashMap<String, MultiplexedConnection>>,
    pending: HashMap<(String, String), watch::Receiver<Option<v3::Error>>>,
}

struct Connecting<'a> {
    cache: &'a RedisConnectionCache,
    key: (String, String),
    failure: watch::Sender<Option<v3::Error>>,
}

impl Drop for Connecting<'_> {
    fn drop(&mut self) {
        // Remove the key before closing the channel, including on cancellation.
        self.cache.inner.write().unwrap().pending.remove(&self.key);
    }
}

impl RedisConnectionCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, component_id: &str, address: &str) -> Option<MultiplexedConnection> {
        let guard = self.inner.read().ok()?;
        guard.conns.get(component_id)?.get(address).cloned()
    }

    async fn get_or_connect(
        &self,
        component_id: &str,
        address: &str,
        connect: impl Future<Output = Result<MultiplexedConnection, v3::Error>>,
    ) -> Result<MultiplexedConnection, v3::Error> {
        if let Some(conn) = self.get(component_id, address) {
            return Ok(conn);
        }
        let key = (component_id.to_owned(), address.to_owned());
        let attempt = loop {
            let mut pending = {
                let mut state = self.inner.write().unwrap();
                if let Some(conn) = state.conns.get(component_id).and_then(|m| m.get(address)) {
                    return Ok(conn.clone());
                }
                if let Some(pending) = state.pending.get(&key) {
                    pending.clone()
                } else {
                    let (failure, rx) = watch::channel(None);
                    state.pending.insert(key.clone(), rx);
                    break Connecting {
                        cache: self,
                        key,
                        failure,
                    };
                }
            };
            // Success and cancellation both close the channel. Recheck the
            // cache rather than reusing a connection invalidated in the meantime.
            if pending.changed().await.is_ok()
                && let Some(err) = pending.borrow().clone()
            {
                return Err(err);
            }
        };
        let conn = connect.await.inspect_err(|err| {
            attempt.failure.send_replace(Some(err.clone()));
        })?;
        self.insert(component_id, address, conn.clone());
        Ok(conn)
    }

    pub fn insert(&self, component_id: &str, address: &str, conn: MultiplexedConnection) {
        if let Ok(mut state) = self.inner.write() {
            let guard = &mut state.conns;
            let total: usize = guard.values().map(HashMap::len).sum();
            if total >= REDIS_CACHE_MAX_ENTRIES
                && !guard
                    .get(component_id)
                    .is_some_and(|m| m.contains_key(address))
            {
                guard.clear();
            }
            guard
                .entry(component_id.to_owned())
                .or_default()
                .insert(address.to_owned(), conn);
        }
    }

    pub fn invalidate(&self, component_id: &str, address: &str) {
        if let Ok(mut state) = self.inner.write()
            && let Some(by_addr) = state.conns.get_mut(component_id)
        {
            by_addr.remove(address);
            if by_addr.is_empty() {
                state.conns.remove(component_id);
            }
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    /// Semaphore to limit concurrent outbound Redis connections.
    pub semaphore: ConnectionSemaphore,
    /// Shared per-`(component_id, address)` multiplexed connection cache.
    pub connection_cache: RedisConnectionCache,
}

impl AppState {
    /// Returns a clone backed by a fresh connection cache for use by one
    /// share-nothing fast-path worker. Keeping the driver task for a
    /// multiplexed connection on the same worker avoids cross-core channel
    /// wakeups; standard executor instances continue to share the app cache.
    pub fn with_worker_connection_cache(&self) -> Self {
        Self {
            semaphore: self.semaphore.clone(),
            connection_cache: RedisConnectionCache::new(),
        }
    }

    /// Build a standalone Redis [`InstanceState`] outside `FactorsExecutor`
    /// (used by `spin-fast-http` to preserve identical allowlist, blocked-networks,
    /// pooling, and semaphore semantics).
    pub fn build_instance_state(
        &self,
        component_id: &str,
        allowed_hosts: OutboundAllowedHosts,
        blocked_networks: BlockedNetworks,
    ) -> InstanceState {
        InstanceState {
            component_id: component_id.to_owned(),
            allowed_host_checker: AllowedHostChecker::new(allowed_hosts),
            blocked_networks,
            connections: spin_resource_table::Table::new(1024),
            connection_cache: self.connection_cache.clone(),
            semaphore: self.semaphore.clone(),
            otel: OtelFactorState::default(),
        }
    }
}

impl Factor for OutboundRedisFactor {
    type RuntimeConfig = RuntimeConfig;
    type AppState = AppState;
    type InstanceBuilder = InstanceState;

    fn init<T: spin_factors::InitContext<Self>>(&mut self, ctx: &mut T) -> anyhow::Result<()> {
        ctx.link_bindings(spin_world::v1::redis::add_to_linker::<_, FactorData<Self>>)?;
        ctx.link_bindings(spin_world::v2::redis::add_to_linker::<_, FactorData<Self>>)?;
        ctx.link_bindings(v3::add_to_linker::<_, RedisFactorData>)?;
        Ok(())
    }

    fn configure_app<T: RuntimeFactors>(
        &self,
        mut ctx: ConfigureAppContext<T, Self>,
    ) -> anyhow::Result<Self::AppState> {
        let config = ctx.take_runtime_config().unwrap_or_default();
        let networking = ctx.app_state::<OutboundNetworkingFactor>().ok();

        Ok(AppState {
            semaphore: build_connection_semaphore(
                networking,
                "redis",
                config.max_connections,
                config.wait_timeout,
            ),
            connection_cache: RedisConnectionCache::new(),
        })
    }

    fn prepare<T: RuntimeFactors>(
        &self,
        mut ctx: PrepareContext<T, Self>,
    ) -> anyhow::Result<Self::InstanceBuilder> {
        let component_id = ctx.app_component().id().to_owned();
        let otel = OtelFactorState::from_prepare_context(&mut ctx)?;
        let outbound_networking = ctx.instance_builder::<OutboundNetworkingFactor>()?;
        let allowed_hosts = outbound_networking.allowed_hosts();
        let blocked_networks = outbound_networking.blocked_networks();

        Ok(InstanceState {
            component_id,
            allowed_host_checker: AllowedHostChecker::new(allowed_hosts),
            blocked_networks,
            connections: spin_resource_table::Table::new(1024),
            connection_cache: ctx.app_state().connection_cache.clone(),
            semaphore: ctx.app_state().semaphore.clone(),
            otel,
        })
    }
}

impl SelfInstanceBuilder for InstanceState {}

pub struct RedisFactorData(OutboundRedisFactor);

impl spin_core::wasmtime::component::HasData for RedisFactorData {
    type Data<'a> = &'a mut InstanceState;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::{Context, Waker};
    use tokio::io::AsyncWriteExt;

    async fn connection() -> Result<MultiplexedConnection, v3::Error> {
        let (stream, mut server) = tokio::io::duplex(1024);
        // Answer redis-rs's two CLIENT SETINFO handshake commands.
        server.write_all(b"+OK\r\n+OK\r\n").await.unwrap();
        server.shutdown().await.unwrap();
        let info = Default::default();
        let (conn, _driver) = MultiplexedConnection::new(&info, stream).await.unwrap();
        Ok(conn)
    }

    #[tokio::test]
    async fn concurrent_misses_share_one_connection_until_invalidated() {
        let cache = RedisConnectionCache::new();
        let (a, b) = tokio::join!(biased;
            cache.get_or_connect("a", "one", async {
                tokio::task::yield_now().await;
                connection().await
            }),
            cache.get_or_connect("a", "one", async { panic!("duplicate connection") })
        );
        assert!(a.is_ok() && b.is_ok());
        assert!(cache.inner.read().unwrap().pending.is_empty());
        cache.invalidate("a", "one");
        assert!(cache.get("a", "one").is_none());
        assert!(cache.get_or_connect("a", "one", connection()).await.is_ok());
    }

    #[tokio::test]
    async fn failed_attempt_wakes_waiters_and_allows_retry() {
        let cache = RedisConnectionCache::new();
        let (a, b) = tokio::join!(biased;
            cache.get_or_connect("a", "one", async {
                tokio::task::yield_now().await;
                Err(v3::Error::InvalidAddress)
            }),
            cache.get_or_connect("a", "one", async { panic!("duplicate attempt") })
        );
        assert!(matches!(a, Err(v3::Error::InvalidAddress)));
        assert!(matches!(b, Err(v3::Error::InvalidAddress)));
        assert!(cache.get_or_connect("a", "one", connection()).await.is_ok());
    }

    #[tokio::test]
    async fn cancellation_hands_off_to_waiter_without_blocking_other_keys() {
        let cache = RedisConnectionCache::new();
        let mut cx = Context::from_waker(Waker::noop());
        let mut first = Box::pin(cache.get_or_connect("a", "one", std::future::pending()));
        assert!(first.as_mut().poll(&mut cx).is_pending());
        let mut waiter = Box::pin(cache.get_or_connect("a", "one", connection()));
        assert!(waiter.as_mut().poll(&mut cx).is_pending());
        for (component, address) in [("b", "one"), ("a", "two")] {
            let mut independent = Box::pin(
                cache.get_or_connect(component, address, async { Err(v3::Error::InvalidAddress) }),
            );
            assert!(independent.as_mut().poll(&mut cx).is_ready());
        }
        drop(first);
        assert!(waiter.await.is_ok());
        assert!(cache.inner.read().unwrap().pending.is_empty());
    }
}
