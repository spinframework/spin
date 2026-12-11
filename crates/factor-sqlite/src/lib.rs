mod host;
pub mod runtime_config;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use spin_factor_otel::OtelFactorState;
use spin_factors::{Factor, anyhow};
use spin_locked_app::MetadataKey;
use spin_world::spin::sqlite3_1_0::sqlite as v3;
use spin_world::v1::sqlite as v1;
use spin_world::v2::sqlite as v2;

pub use host::InstanceState;
pub use runtime_config::RuntimeConfig;

#[derive(Default)]
pub struct SqliteFactor {
    _priv: (),
}

impl SqliteFactor {
    /// Create a new `SqliteFactor`
    pub fn new() -> Self {
        Self { _priv: () }
    }
}

impl Factor for SqliteFactor {
    type RuntimeConfig = RuntimeConfig;
    type AppState = AppState;
    type InstanceBuilder = InstanceState;

    fn init<T: spin_factors::InitContext<Self>>(&mut self, ctx: &mut T) -> anyhow::Result<()> {
        ctx.link_bindings(v1::add_to_linker::<_, SqliteFactorData>)?;
        ctx.link_bindings(v2::add_to_linker::<_, SqliteFactorData>)?;
        ctx.link_bindings(v3::add_to_linker::<_, SqliteFactorData>)?;
        Ok(())
    }

    fn configure_app<T: spin_factors::RuntimeFactors>(
        &self,
        mut ctx: spin_factors::ConfigureAppContext<T, Self>,
    ) -> anyhow::Result<Self::AppState> {
        let connection_creators = ctx
            .take_runtime_config()
            .unwrap_or_default()
            .connection_creators;

        let allowed_databases = ctx
            .app()
            .components()
            .map(|component| {
                Ok((
                    component.id().to_string(),
                    Arc::new(
                        component
                            .get_metadata(ALLOWED_DATABASES_KEY)?
                            .unwrap_or_default()
                            .into_iter()
                            .collect::<HashSet<_>>(),
                    ),
                ))
            })
            .collect::<anyhow::Result<HashMap<_, _>>>()?;

        ensure_allowed_databases_are_configured(&allowed_databases, |label| {
            connection_creators.contains_key(label)
        })?;

        Ok(AppState::new(allowed_databases, connection_creators))
    }

    fn prepare<T: spin_factors::RuntimeFactors>(
        &self,
        mut ctx: spin_factors::PrepareContext<T, Self>,
    ) -> spin_factors::anyhow::Result<Self::InstanceBuilder> {
        let allowed_databases = ctx
            .app_state()
            .allowed_databases
            .get(ctx.app_component().id())
            .cloned()
            .unwrap_or_default();
        let otel = OtelFactorState::from_prepare_context(&mut ctx)?;
        Ok(InstanceState::new(
            allowed_databases,
            ctx.app_state().connection_creators.clone(),
            otel,
        ))
    }
}

/// Ensure that all the databases in the allowed databases list for each component are configured
fn ensure_allowed_databases_are_configured(
    allowed_databases: &HashMap<String, Arc<HashSet<String>>>,
    is_configured: impl Fn(&str) -> bool,
) -> anyhow::Result<()> {
    let mut errors = Vec::new();
    for (component_id, allowed_dbs) in allowed_databases {
        for allowed in allowed_dbs.iter() {
            if !is_configured(allowed) {
                errors.push(format!(
                    "- Component {component_id} uses database '{allowed}'"
                ));
            }
        }
    }

    if !errors.is_empty() {
        let prologue = vec![
            "One or more components use SQLite databases which are not defined.",
            "Check the spelling, or pass a runtime configuration file that defines these stores.",
            "See https://spinframework.dev/dynamic-configuration#sqlite-storage-runtime-configuration",
            "Details:",
        ];
        let lines: Vec<_> = prologue
            .into_iter()
            .map(|s| s.to_owned())
            .chain(errors)
            .collect();
        return Err(anyhow::anyhow!(lines.join("\n")));
    }
    Ok(())
}

/// Metadata key for a list of allowed databases for a component.
pub const ALLOWED_DATABASES_KEY: MetadataKey<Vec<String>> = MetadataKey::new("databases");

#[derive(Clone)]
pub struct AppState {
    /// A map from component id to a set of allowed database labels.
    allowed_databases: HashMap<String, Arc<HashSet<String>>>,
    /// A mapping from database label to a connection creator.
    connection_creators: HashMap<String, Arc<dyn ConnectionCreator>>,
}

impl AppState {
    /// Create a new `AppState`
    pub fn new(
        allowed_databases: HashMap<String, Arc<HashSet<String>>>,
        connection_creators: HashMap<String, Arc<dyn ConnectionCreator>>,
    ) -> Self {
        Self {
            allowed_databases,
            connection_creators,
        }
    }

    /// Get a connection for a given database label.
    ///
    /// Returns `None` if there is no connection creator for the given label.
    pub async fn get_connection(
        &self,
        label: &str,
    ) -> Option<Result<Arc<dyn Connection>, v3::Error>> {
        let connection = self
            .connection_creators
            .get(label)?
            .create_connection(label)
            .await;
        Some(connection)
    }

    /// Returns true if the given database label is used by any component.
    pub fn database_is_used(&self, label: &str) -> bool {
        self.allowed_databases
            .values()
            .any(|stores| stores.contains(label))
    }

    /// Build a standalone SQLite [`InstanceState`] for a component outside `FactorsExecutor`
    /// (used by `spin-fast-http` to enforce identical `sqlite_databases` ACLs and connection
    /// creators on the fast path).
    pub fn build_instance_state(&self, component_id: &str) -> InstanceState {
        let allowed_databases = self
            .allowed_databases
            .get(component_id)
            .cloned()
            .unwrap_or_default();
        InstanceState::new(
            allowed_databases,
            self.connection_creators.clone(),
            OtelFactorState::default(),
        )
    }
}

/// A creator of a connections for a particular SQLite database.
#[async_trait]
pub trait ConnectionCreator: Send + Sync {
    /// Get a *new* [`Connection`]
    ///
    /// The connection should be a new connection, not a reused one.
    async fn create_connection(
        &self,
        label: &str,
    ) -> Result<Arc<dyn Connection + 'static>, v3::Error>;
}

#[async_trait]
impl<F> ConnectionCreator for F
where
    F: Fn() -> anyhow::Result<Arc<dyn Connection + 'static>> + Send + Sync + 'static,
{
    async fn create_connection(
        &self,
        label: &str,
    ) -> Result<Arc<dyn Connection + 'static>, v3::Error> {
        let _ = label;
        (self)().map_err(|_| v3::Error::InvalidConnection)
    }
}

/// A trait abstracting over operations to a SQLite database
#[async_trait]
pub trait Connection: Send + Sync {
    async fn query(
        &self,
        query: &str,
        parameters: Vec<v3::Value>,
        max_result_bytes: usize,
    ) -> Result<v3::QueryResult, v3::Error>;

    async fn query_async(
        &self,
        query: &str,
        parameters: Vec<v3::Value>,
        max_result_bytes: usize,
    ) -> Result<QueryAsyncResult, v3::Error>;

    async fn execute_batch(&self, statements: &str) -> anyhow::Result<()>;

    async fn changes(&self) -> Result<u64, v3::Error>;

    async fn last_insert_rowid(&self) -> Result<i64, v3::Error>;

    /// A human-readable summary of the connection's configuration
    ///
    /// Example: "libSQL at libsql://example.com"
    fn summary(&self) -> Option<String> {
        None
    }
}

pub struct QueryAsyncResult {
    pub columns: Vec<String>,
    pub rows: tokio::sync::mpsc::Receiver<v3::RowResult>,
    pub error: tokio::sync::oneshot::Receiver<Result<(), v3::Error>>,
}

pub struct SqliteFactorData(SqliteFactor);

impl spin_core::wasmtime::component::HasData for SqliteFactorData {
    type Data<'a> = &'a mut InstanceState;
}
