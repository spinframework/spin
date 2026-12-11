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
    conns: Arc<RwLock<HashMap<String, HashMap<String, MultiplexedConnection>>>>,
}

impl RedisConnectionCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, component_id: &str, address: &str) -> Option<MultiplexedConnection> {
        let guard = self.conns.read().ok()?;
        guard.get(component_id)?.get(address).cloned()
    }

    pub fn insert(&self, component_id: &str, address: &str, conn: MultiplexedConnection) {
        if let Ok(mut guard) = self.conns.write() {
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
        if let Ok(mut guard) = self.conns.write()
            && let Some(by_addr) = guard.get_mut(component_id)
        {
            by_addr.remove(address);
            if by_addr.is_empty() {
                guard.remove(component_id);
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
