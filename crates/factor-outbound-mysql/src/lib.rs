pub mod client;
mod host;
pub mod runtime_config;

use std::sync::Arc;

use client::{Client, MysqlPoolCache};
use mysql_async::Conn as MysqlClient;
use runtime_config::RuntimeConfig;
use spin_factor_otel::OtelFactorState;
use spin_factor_outbound_networking::{
    ConnectionPermit, ConnectionSemaphore, OutboundNetworkingFactor, build_connection_semaphore,
    config::allowed_hosts::OutboundAllowedHosts,
};
use spin_factors::{Factor, FactorData, InitContext, RuntimeFactors, SelfInstanceBuilder};
use spin_world::spin::mysql::mysql as v3;
use spin_world::v1::mysql as v1;
use spin_world::v2::mysql as v2;
use tokio::sync::Mutex;

pub struct OutboundMysqlFactor<C = MysqlClient> {
    _phantom: std::marker::PhantomData<C>,
}

#[derive(Clone)]
pub struct AppState {
    /// Semaphore to limit concurrent outbound MySQL connections.
    pub semaphore: ConnectionSemaphore,
    /// Shared per-DSN `mysql_async::Pool` cache so `open()` reuses warm connections.
    pub pools: MysqlPoolCache,
}

impl AppState {
    /// Build a standalone MySQL [`InstanceState`] outside `FactorsExecutor`
    /// (used by `spin-fast-http` to preserve identical allowlist, pooling, and semaphore semantics).
    pub fn build_instance_state(
        &self,
        allowed_hosts: OutboundAllowedHosts,
    ) -> InstanceState<MysqlClient> {
        InstanceState {
            inner: Arc::new(Mutex::new(InstanceStateInner {
                allowed_hosts,
                connections: Default::default(),
                pools: self.pools.clone(),
                otel: OtelFactorState::default(),
            })),
            semaphore: self.semaphore.clone(),
        }
    }
}

impl<C: Send + Sync + Client + 'static> Factor for OutboundMysqlFactor<C> {
    type RuntimeConfig = RuntimeConfig;
    type AppState = AppState;
    type InstanceBuilder = InstanceState<C>;

    fn init<T: InitContext<Self>>(&mut self, ctx: &mut T) -> anyhow::Result<()> {
        ctx.link_bindings(v1::add_to_linker::<_, FactorData<Self>>)?;
        ctx.link_bindings(v2::add_to_linker::<_, FactorData<Self>>)?;
        ctx.link_bindings(v3::add_to_linker::<_, MysqlFactorData<C>>)?;
        Ok(())
    }

    fn configure_app<T: RuntimeFactors>(
        &self,
        mut ctx: spin_factors::ConfigureAppContext<T, Self>,
    ) -> anyhow::Result<Self::AppState> {
        let config = ctx.take_runtime_config().unwrap_or_default();
        let networking = ctx.app_state::<OutboundNetworkingFactor>().ok();

        Ok(AppState {
            semaphore: build_connection_semaphore(
                networking,
                "mysql",
                config.max_connections,
                config.wait_timeout,
            ),
            pools: MysqlPoolCache::new(),
        })
    }

    fn prepare<T: spin_factors::RuntimeFactors>(
        &self,
        mut ctx: spin_factors::PrepareContext<T, Self>,
    ) -> anyhow::Result<Self::InstanceBuilder> {
        let allowed_hosts = ctx
            .instance_builder::<OutboundNetworkingFactor>()?
            .allowed_hosts();
        let otel = OtelFactorState::from_prepare_context(&mut ctx)?;

        Ok(InstanceState {
            inner: Arc::new(Mutex::new(InstanceStateInner {
                allowed_hosts,
                connections: Default::default(),
                pools: ctx.app_state().pools.clone(),
                otel,
            })),
            semaphore: ctx.app_state().semaphore.clone(),
        })
    }
}

impl<C> Default for OutboundMysqlFactor<C> {
    fn default() -> Self {
        Self {
            _phantom: Default::default(),
        }
    }
}

impl<C> OutboundMysqlFactor<C> {
    pub fn new() -> Self {
        Self::default()
    }
}

pub struct InstanceStateInner<C> {
    allowed_hosts: OutboundAllowedHosts,
    connections: spin_resource_table::Table<(Arc<Mutex<C>>, ConnectionPermit)>,
    pools: MysqlPoolCache,
    otel: OtelFactorState,
}

pub struct InstanceState<C = MysqlClient> {
    pub(crate) inner: Arc<Mutex<InstanceStateInner<C>>>,
    pub semaphore: ConnectionSemaphore,
}

impl<C: Send + 'static> SelfInstanceBuilder for InstanceState<C> {}

pub struct MysqlFactorData<C: Client>(OutboundMysqlFactor<C>);

impl<C: Client> spin_core::wasmtime::component::HasData for MysqlFactorData<C> {
    type Data<'a> = &'a mut InstanceState<C>;
}

impl<C: Client> spin_core::wasmtime::component::HasData for InstanceState<C> {
    type Data<'a> = &'a mut InstanceState<C>;
}
