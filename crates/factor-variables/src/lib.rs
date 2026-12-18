mod host;
pub mod runtime_config;

use std::sync::Arc;

use runtime_config::RuntimeConfig;
pub use spin_expressions::ProviderResolver as ExpressionResolver;
use spin_expressions::Template;
use spin_factor_otel::OtelFactorState;
use spin_factors::{
    ConfigureAppContext, Factor, FactorData, InitContext, PrepareContext, RuntimeFactors,
    SelfInstanceBuilder, anyhow,
};
use spin_world::spin::variables::variables as v3;

/// A factor for providing variables to components.
#[derive(Default)]
pub struct VariablesFactor {
    _priv: (),
}

impl VariablesFactor {
    /// Creates a new `VariablesFactor`.
    pub fn new() -> Self {
        Default::default()
    }
}

impl Factor for VariablesFactor {
    type RuntimeConfig = RuntimeConfig;
    type AppState = AppState;
    type InstanceBuilder = InstanceState;

    fn init<T: InitContext<Self>>(&mut self, ctx: &mut T) -> anyhow::Result<()> {
        ctx.link_bindings(spin_world::v1::config::add_to_linker::<_, FactorData<Self>>)?;
        ctx.link_bindings(spin_world::v2::variables::add_to_linker::<_, FactorData<Self>>)?;
        ctx.link_bindings(spin_world::wasi::config::store::add_to_linker::<_, FactorData<Self>>)?;
        ctx.link_bindings(v3::add_to_linker::<_, VariablesFactorData>)?;
        Ok(())
    }

    fn configure_app<T: RuntimeFactors>(
        &self,
        mut ctx: ConfigureAppContext<T, Self>,
    ) -> anyhow::Result<Self::AppState> {
        let app = ctx.app();
        let mut expression_resolver =
            ExpressionResolver::new(app.variables().map(|(key, val)| (key.clone(), val.clone())))?;

        for component in app.components() {
            expression_resolver.add_component_variables(
                component.id(),
                component.config().map(|(k, v)| (k.into(), v.into())),
            )?;
        }

        let providers = ctx.take_runtime_config().unwrap_or_default();
        for provider in providers {
            expression_resolver.add_provider(provider);
        }

        Ok(AppState {
            expression_resolver: Arc::new(expression_resolver),
        })
    }

    fn prepare<T: RuntimeFactors>(
        &self,
        mut ctx: PrepareContext<T, Self>,
    ) -> anyhow::Result<InstanceState> {
        let component_id = ctx.app_component().id().to_string();
        let expression_resolver = ctx.app_state().expression_resolver.clone();
        let otel = OtelFactorState::from_prepare_context(&mut ctx)?;
        Ok(InstanceState {
            component_id,
            expression_resolver,
            otel,
        })
    }
}

#[derive(Clone)]
pub struct AppState {
    expression_resolver: Arc<ExpressionResolver>,
}

impl AppState {
    pub async fn resolve_expression(
        &self,
        expr: impl Into<Box<str>>,
    ) -> spin_expressions::Result<String> {
        let template = Template::new(expr)?;
        self.expression_resolver.resolve_template(&template).await
    }

    pub fn expression_resolver(&self) -> &Arc<ExpressionResolver> {
        &self.expression_resolver
    }

    /// Build a standalone Variables [`InstanceState`] for a component outside `FactorsExecutor`
    /// (used by `spin-fast-http` to preserve identical variable resolution and component ACLs).
    pub fn build_instance_state(&self, component_id: &str) -> InstanceState {
        InstanceState {
            component_id: component_id.to_owned(),
            expression_resolver: self.expression_resolver.clone(),
            otel: OtelFactorState::default(),
        }
    }
}

pub struct InstanceState {
    component_id: String,
    expression_resolver: Arc<ExpressionResolver>,
    otel: OtelFactorState,
}

impl InstanceState {
    pub fn expression_resolver(&self) -> &Arc<ExpressionResolver> {
        &self.expression_resolver
    }
}

impl SelfInstanceBuilder for InstanceState {}

pub struct VariablesFactorData(VariablesFactor);

impl spin_core::wasmtime::component::HasData for VariablesFactorData {
    type Data<'a> = &'a mut InstanceState;
}
