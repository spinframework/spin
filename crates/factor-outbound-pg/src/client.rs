#![allow(clippy::result_large_err)]

use std::sync::Arc;

use anyhow::{Context, Result};
use futures::stream::TryStreamExt as _;
use native_tls::TlsConnector;
use postgres_native_tls::MakeTlsConnector;
use spin_common::sha256::ContentDigest;
use spin_world::async_trait;
use spin_world::spin::postgres4_2_0::postgres::{
    self as v4, Column, DbValue, ParameterValue, RowSet,
};
use tokio_postgres::config::SslMode;
use tokio_postgres::types::ToSql;
use tokio_postgres::{NoTls, Row};

use crate::types::{convert_data_type, convert_entry, to_sql_parameter, to_sql_parameters};

/// Max connections in a given address' connection pool
const CONNECTION_POOL_SIZE: usize = 64;
/// Max addresses for which to keep pools in cache.
const CONNECTION_POOL_CACHE_CAPACITY: u64 = 16;
const FAST_RECYCLING_ENV: &str = "SPIN_OUTBOUND_PG_FAST_RECYCLING";

fn fast_recycling_enabled(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// A factory object for Postgres clients. This abstracts
/// details of client creation such as pooling.
#[async_trait]
pub trait ClientFactory: Default + Send + Sync + 'static {
    /// The type of client produced by `get_client`.
    type Client: Client;
    /// Gets a client from the factory.
    async fn get_client(
        &self,
        address: &str,
        root_ca: Option<HashableCertificate>,
    ) -> Result<Self::Client>;
}

#[derive(Clone)]
pub struct HashableCertificate {
    certificate: native_tls::Certificate,
    hash: String,
}

impl HashableCertificate {
    pub fn from_pem(text: &str) -> anyhow::Result<Self> {
        let cert_bytes = text.as_bytes();
        let hash = ContentDigest::from_content(cert_bytes).unprefixed().into();
        let certificate =
            native_tls::Certificate::from_pem(cert_bytes).context("invalid root certificate")?;
        Ok(Self { certificate, hash })
    }
}

/// A `ClientFactory` that uses a connection pool per address.
pub struct PooledTokioClientFactory {
    pools: moka::sync::Cache<(String, Option<String>), deadpool_postgres::Pool>,
}

impl Default for PooledTokioClientFactory {
    fn default() -> Self {
        Self {
            pools: moka::sync::Cache::new(CONNECTION_POOL_CACHE_CAPACITY),
        }
    }
}

#[derive(Clone)]
pub struct PooledTokioClient(Arc<deadpool_postgres::Object>);

impl AsRef<deadpool_postgres::Object> for PooledTokioClient {
    fn as_ref(&self) -> &deadpool_postgres::Object {
        self.0.as_ref()
    }
}

#[async_trait]
impl ClientFactory for PooledTokioClientFactory {
    type Client = PooledTokioClient;

    async fn get_client(
        &self,
        address: &str,
        root_ca: Option<HashableCertificate>,
    ) -> Result<Self::Client> {
        let (root_ca, root_ca_hash) = match root_ca {
            None => (None, None),
            Some(HashableCertificate { certificate, hash }) => (Some(certificate), Some(hash)),
        };
        let pool_key = (address.to_string(), root_ca_hash);
        let pool = self
            .pools
            .try_get_with_by_ref(&pool_key, || create_connection_pool(address, root_ca))
            .map_err(ArcError)
            .context("establishing PostgreSQL connection pool")?;

        Ok(PooledTokioClient(Arc::new(pool.get().await?)))
    }
}

/// Creates a Postgres connection pool for the given address.
fn create_connection_pool(
    address: &str,
    root_ca: Option<native_tls::Certificate>,
) -> Result<deadpool_postgres::Pool> {
    let config = address
        .parse::<tokio_postgres::Config>()
        .context("parsing Postgres connection string")?;

    // The debug form isn't as easy to read as logging the address,
    // but it redacts the password!
    tracing::debug!("Build new connection: {config:?}");

    // Keep upstream's `Clean` session reset as the safe default because pools are
    // shared by later borrowers; operators must explicitly opt into `Fast`.
    let recycling_method =
        if fast_recycling_enabled(std::env::var(FAST_RECYCLING_ENV).ok().as_deref()) {
            // Explicit operator opt-in for latency-sensitive workloads. Unlike
            // `Clean`, this does not clear session state between borrowers.
            deadpool_postgres::RecyclingMethod::Fast
        } else {
            deadpool_postgres::RecyclingMethod::Clean
        };
    let mgr_config = deadpool_postgres::ManagerConfig { recycling_method };

    let mgr = if config.get_ssl_mode() == SslMode::Disable {
        deadpool_postgres::Manager::from_config(config, NoTls, mgr_config)
    } else {
        let mut builder = TlsConnector::builder();
        if let Some(root_ca) = root_ca {
            builder.add_root_certificate(root_ca);
        }
        let connector = MakeTlsConnector::new(builder.build()?);
        deadpool_postgres::Manager::from_config(config, connector, mgr_config)
    };

    // TODO: what is our max size heuristic?  Should this be passed in so that different
    // hosts can manage it according to their needs?  Will a plain number suffice for
    // sophisticated hosts anyway?
    let pool = deadpool_postgres::Pool::builder(mgr)
        .max_size(CONNECTION_POOL_SIZE)
        .build()
        .context("building Postgres connection pool")?;

    Ok(pool)
}

#[async_trait]
pub trait Client: Clone + Send + Sync + 'static {
    async fn execute(
        &self,
        statement: String,
        params: Vec<ParameterValue>,
    ) -> Result<u64, v4::Error>;

    async fn query(
        &self,
        statement: String,
        params: Vec<ParameterValue>,
        max_result_bytes: usize,
    ) -> Result<RowSet, v4::Error>;

    async fn query_async(
        &self,
        statement: String,
        params: Vec<ParameterValue>,
        max_result_bytes: usize,
    ) -> Result<QueryAsyncResult, v4::Error>;
}

pub struct QueryAsyncResult {
    pub columns: Vec<v4::Column>,
    pub rows: tokio::sync::mpsc::Receiver<v4::Row>,
    pub error: tokio::sync::oneshot::Receiver<Result<(), v4::Error>>,
}

/// Extract weak-typed error data for WIT purposes
fn pg_extras(dbe: &tokio_postgres::error::DbError) -> Vec<(String, String)> {
    let mut extras = vec![];

    macro_rules! pg_extra {
        ( $n:ident ) => {
            if let Some(value) = dbe.$n() {
                extras.push((stringify!($n).to_owned(), value.to_string()));
            }
        };
    }

    pg_extra!(column);
    pg_extra!(constraint);
    pg_extra!(routine);
    pg_extra!(hint);
    pg_extra!(table);
    pg_extra!(datatype);
    pg_extra!(schema);
    pg_extra!(file);
    pg_extra!(line);
    pg_extra!(where_);

    extras
}

fn query_failed(e: tokio_postgres::error::Error) -> v4::Error {
    let flattened = format!("{e:?}");
    let query_error = match e.as_db_error() {
        None => v4::QueryError::Text(flattened),
        Some(dbe) => v4::QueryError::DbError(v4::DbError {
            as_text: flattened,
            severity: dbe.severity().to_owned(),
            code: dbe.code().code().to_owned(),
            message: dbe.message().to_owned(),
            detail: dbe.detail().map(|s| s.to_owned()),
            extras: pg_extras(dbe),
        }),
    };
    v4::Error::QueryFailed(query_error)
}

fn query_failed_anyhow(e: anyhow::Error) -> v4::Error {
    let text = format!("{e:?}");
    v4::Error::QueryFailed(v4::QueryError::Text(text))
}

#[async_trait]
impl Client for PooledTokioClient {
    async fn execute(
        &self,
        statement: String,
        params: Vec<ParameterValue>,
    ) -> Result<u64, v4::Error> {
        let params = params
            .iter()
            .map(to_sql_parameter)
            .collect::<Result<Vec<_>>>()
            .map_err(|e| v4::Error::ValueConversionFailed(format!("{e:?}")))?;

        let params_refs: Vec<&(dyn ToSql + Sync)> = params
            .iter()
            .map(|b| b.as_ref() as &(dyn ToSql + Sync))
            .collect();

        let stmt = self
            .prepare_statement(&statement)
            .await
            .map_err(query_failed)?;

        match self.as_ref().execute(&stmt, params_refs.as_slice()).await {
            Ok(n) => Ok(n),
            Err(e) => {
                // Evict on 0A000 so a stale cached plan is never stuck, but do not
                // replay `execute` (a stored procedure could have committed work
                // before a nested statement failed with 0A000).
                if e.code() == Some(&tokio_postgres::error::SqlState::FEATURE_NOT_SUPPORTED) {
                    self.as_ref().statement_cache.remove(&statement, &[]);
                }
                Err(query_failed(e))
            }
        }
    }

    async fn query(
        &self,
        statement: String,
        params: Vec<ParameterValue>,
        max_result_bytes: usize,
    ) -> Result<RowSet, v4::Error> {
        let (columns, mut results) = self.query_stream(statement, params).await?;

        let mut byte_count = std::mem::size_of::<RowSet>();
        let mut rows = Vec::new();

        async {
            while let Some(row) = results.try_next().await? {
                byte_count += row.iter().map(|v| v.memory_size()).sum::<usize>();
                if byte_count > max_result_bytes {
                    anyhow::bail!("query result exceeds limit of {max_result_bytes} bytes")
                }
                rows.push(row);
            }
            Ok(())
        }
        .await
        .map_err(|e| v4::Error::QueryFailed(v4::QueryError::Text(format!("{e:?}"))))?;

        Ok(RowSet { columns, rows })
    }

    async fn query_async(
        &self,
        statement: String,
        params: Vec<ParameterValue>,
        max_result_bytes: usize,
    ) -> Result<QueryAsyncResult, v4::Error> {
        use futures::StreamExt;

        let (columns, mut rows) = self.query_stream(statement, params).await?;

        let (rows_tx, rows_rx) = tokio::sync::mpsc::channel(64);
        let (err_tx, err_rx) = tokio::sync::oneshot::channel();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    // Exit immediately if the consumer (rows_rx) has been dropped,
                    // preventing this task from leaking.
                    _ = rows_tx.closed() => {
                        _ = err_tx.send(Ok(()));
                        return;
                    }
                    row = rows.next() => {
                        let Some(row) = row else {
                            _ = err_tx.send(Ok(()));
                            return;
                        };
                        match row {
                            Ok(row) => {
                                let byte_count = row.iter().map(|v| v.memory_size()).sum::<usize>();
                                if byte_count > max_result_bytes {
                                    _ = err_tx.send(Err(v4::Error::QueryFailed(v4::QueryError::Text(
                                        format!("query result exceeds limit of {max_result_bytes} bytes"),
                                    ))));
                                    return;
                                }

                                if let Err(e) = rows_tx.send(row).await {
                                    _ = err_tx.send(Err(v4::Error::QueryFailed(v4::QueryError::Text(
                                        format!("async error: {e}"),
                                    ))));
                                    return;
                                }
                            }
                            Err(e) => {
                                _ = err_tx.send(Err(e));
                                return;
                            }
                        }
                    }
                }
            }
        });

        Ok(QueryAsyncResult {
            columns,
            rows: rows_rx,
            error: err_rx,
        })
    }
}

/// Maximum number of prepared statements cached per pooled PostgreSQL connection.
/// Prevents unbounded Spin + PostgreSQL session memory growth on dynamic SQL
/// while keeping static hot-path queries cached.
const MAX_CACHED_STATEMENTS_PER_CONN: usize = 64;

/// Returns `true` only when PostgreSQL rejects a cached statement plan before
/// execution due to a schema change (`0A000` from `RevalidateCachedQuery` /
/// `"cached plan must not change result type"`). Checking `db_err.routine()`
/// works regardless of PostgreSQL's `lc_messages` locale while avoiding replays
/// of stored procedures that raise an unrelated `0A000` after committing work.
fn is_cached_plan_changed_error(err: &tokio_postgres::Error) -> bool {
    err.as_db_error().is_some_and(|db_err| {
        *db_err.code() == tokio_postgres::error::SqlState::FEATURE_NOT_SUPPORTED
            && (db_err.routine() == Some("RevalidateCachedQuery")
                || db_err
                    .message()
                    .contains("cached plan must not change result type"))
    })
}

impl PooledTokioClient {
    async fn prepare_statement(
        &self,
        statement: &str,
    ) -> Result<tokio_postgres::Statement, tokio_postgres::Error> {
        let client = self.as_ref();
        let stmt = client.prepare_cached(statement).await?;
        if client.statement_cache.size() > MAX_CACHED_STATEMENTS_PER_CONN {
            // Bound Spin + PostgreSQL session memory on dynamic SQL workloads;
            // dropping the cached `tokio_postgres::Statement`s closes them server-side.
            // Checking after `prepare_cached` preserves 100% cache hits for workloads
            // with up to `MAX_CACHED_STATEMENTS_PER_CONN` distinct statements.
            client.statement_cache.clear();
        }
        Ok(stmt)
    }

    async fn query_stream(
        &self,
        statement: String,
        params: Vec<ParameterValue>,
    ) -> Result<
        (
            Vec<v4::Column>,
            impl futures::Stream<Item = Result<Vec<DbValue>, v4::Error>> + 'static,
        ),
        v4::Error,
    > {
        use futures::StreamExt;

        let params = to_sql_parameters(params)?;
        let stmt = self
            .prepare_statement(&statement)
            .await
            .map_err(query_failed)?;

        let (columns, results) = match self
            .as_ref()
            .query_raw(
                &stmt,
                params.iter().map(|b| b.as_ref() as &(dyn ToSql + Sync)),
            )
            .await
        {
            Ok(r) => (
                stmt.columns().iter().map(infer_column).collect(),
                Box::pin(r),
            ),
            Err(e) if is_cached_plan_changed_error(&e) => {
                self.as_ref().statement_cache.remove(&statement, &[]);
                let stmt = self
                    .prepare_statement(&statement)
                    .await
                    .map_err(query_failed)?;
                let r = self
                    .as_ref()
                    .query_raw(
                        &stmt,
                        params.iter().map(|b| b.as_ref() as &(dyn ToSql + Sync)),
                    )
                    .await
                    .map_err(query_failed)?;
                (
                    stmt.columns().iter().map(infer_column).collect(),
                    Box::pin(r),
                )
            }
            Err(e) => {
                if e.code() == Some(&tokio_postgres::error::SqlState::FEATURE_NOT_SUPPORTED) {
                    self.as_ref().statement_cache.remove(&statement, &[]);
                }
                return Err(query_failed(e));
            }
        };

        let row_stm = results.map(move |row_res| {
            let row_res = row_res.map_err(query_failed);
            row_res.and_then(|r| convert_row(&r).map_err(query_failed_anyhow))
        });

        Ok((columns, Box::pin(row_stm)))
    }
}

fn infer_column(column: &tokio_postgres::Column) -> Column {
    let name = column.name().to_owned();
    let data_type = convert_data_type(column.type_());
    Column { name, data_type }
}

fn convert_row(row: &Row) -> anyhow::Result<Vec<DbValue>> {
    let mut result = Vec::with_capacity(row.len());
    for index in 0..row.len() {
        result.push(convert_entry(row, index)?);
    }
    Ok(result)
}

/// Workaround for moka returning Arc<Error> which, although
/// necessary for concurrency, does not play well with others.
struct ArcError(std::sync::Arc<anyhow::Error>);

impl std::error::Error for ArcError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

impl std::fmt::Debug for ArcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.0, f)
    }
}

impl std::fmt::Display for ArcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_recycling_requires_explicit_truthy_opt_in() {
        assert!(!fast_recycling_enabled(None));
        assert!(!fast_recycling_enabled(Some("0")));
        assert!(!fast_recycling_enabled(Some("false")));
        assert!(fast_recycling_enabled(Some("1")));
        assert!(fast_recycling_enabled(Some("true")));
        assert!(fast_recycling_enabled(Some(" yes ")));
        assert!(fast_recycling_enabled(Some("ON")));
    }
}
