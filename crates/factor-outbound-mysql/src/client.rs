use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use futures::{future::FutureExt as _, stream::TryStreamExt as _};
use moka::sync::Cache;
pub use mysql_async::Conn as MysqlClient;
use mysql_async::consts::ColumnType;
use mysql_async::prelude::{FromValue, Queryable as _};
use mysql_async::{Opts, OptsBuilder, SslOpts, from_value_opt};
use spin_core::async_trait;
use spin_world::spin::mysql::mysql as v3;
use spin_world::v2::mysql::{self as v2};
use spin_world::v2::rdbms_types::{
    self as v2_types, Column, DbDataType, DbValue, ParameterValue, RowSet,
};
use tokio::sync::{Mutex, mpsc, oneshot};
use url::Url;

/// Per-DSN cache of `mysql_async::Pool` instances shared across requests.
#[derive(Clone)]
pub struct MysqlPoolCache {
    pools: Arc<Cache<String, mysql_async::Pool>>,
}

impl Default for MysqlPoolCache {
    fn default() -> Self {
        Self {
            pools: Arc::new(
                Cache::builder()
                    .max_capacity(64)
                    .time_to_idle(Duration::from_secs(300))
                    .build(),
            ),
        }
    }
}

impl MysqlPoolCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn get_conn(&self, address: &str) -> Result<MysqlClient> {
        let pool = self
            .pools
            .try_get_with(address.to_owned(), || {
                build_opts(address).map(mysql_async::Pool::new)
            })
            .map_err(|e| anyhow!("{e}"))?;
        pool.get_conn().await.map_err(|e| anyhow!(e))
    }
}

#[async_trait]
pub trait Client: Send + Sync + 'static {
    async fn build_client(address: &str) -> Result<Self>
    where
        Self: Sized;

    async fn build_client_pooled(address: &str, _pools: &MysqlPoolCache) -> Result<Self>
    where
        Self: Sized,
    {
        Self::build_client(address).await
    }

    async fn execute(
        &mut self,
        statement: String,
        params: Vec<ParameterValue>,
    ) -> Result<(), v2::Error>;

    async fn query(
        &mut self,
        statement: String,
        params: Vec<ParameterValue>,
        max_result_bytes: usize,
    ) -> Result<RowSet, v2::Error>;

    async fn query_async(
        client: Arc<Mutex<Self>>,
        statement: String,
        params: Vec<v3::ParameterValue>,
        max_result_bytes: usize,
    ) -> Result<
        (
            Vec<v3::Column>,
            mpsc::Receiver<v3::Row>,
            oneshot::Receiver<Result<(), v3::Error>>,
        ),
        v3::Error,
    >;
}

#[async_trait]
impl Client for MysqlClient {
    async fn build_client(address: &str) -> Result<Self>
    where
        Self: Sized,
    {
        tracing::debug!("Build new connection: {}", address);

        let opts = build_opts(address)?;

        let connection_pool = mysql_async::Pool::new(opts);

        connection_pool.get_conn().await.map_err(|e| anyhow!(e))
    }

    async fn build_client_pooled(address: &str, pools: &MysqlPoolCache) -> Result<Self>
    where
        Self: Sized,
    {
        pools.get_conn(address).await
    }

    async fn execute(
        &mut self,
        statement: String,
        params: Vec<ParameterValue>,
    ) -> Result<(), v2::Error> {
        let db_params = params.into_iter().map(to_sql_parameter).collect::<Vec<_>>();
        let parameters = mysql_async::Params::Positional(db_params);

        self.exec_batch(&statement, &[parameters])
            .await
            .map_err(|e| v2::Error::QueryFailed(format!("{e:?}")))
    }

    async fn query(
        &mut self,
        statement: String,
        params: Vec<ParameterValue>,
        max_result_bytes: usize,
    ) -> Result<RowSet, v2::Error> {
        let db_params = params.into_iter().map(to_sql_parameter).collect::<Vec<_>>();
        let parameters = mysql_async::Params::Positional(db_params);

        let mut query_result = self
            .exec_iter(&statement, parameters)
            .await
            .map_err(|e| v2::Error::QueryFailed(format!("{e:?}")))?;

        let columns = convert_columns(query_result.columns());

        let mut query_result = query_result
            .stream()
            .await
            .map_err(|e| v2::Error::Other(e.to_string()))?
            .ok_or_else(|| v2::Error::Other("unable to stream query result".into()))?;

        let mut rows = Vec::new();
        let mut byte_count = std::mem::size_of::<RowSet>();
        while let Some(row) = query_result
            .try_next()
            .await
            .map_err(|e| v2::Error::Other(e.to_string()))?
        {
            let row = convert_row(row, &columns)?;
            byte_count += row.iter().map(|v| v.memory_size()).sum::<usize>();
            if byte_count > max_result_bytes {
                return Err(v2::Error::Other(format!(
                    "query result exceeds limit of {max_result_bytes} bytes"
                )));
            }
            rows.push(row);
        }

        Ok(v2_types::RowSet { columns, rows })
    }

    async fn query_async(
        client: Arc<Mutex<Self>>,
        statement: String,
        params: Vec<v3::ParameterValue>,
        max_result_bytes: usize,
    ) -> Result<
        (
            Vec<v3::Column>,
            mpsc::Receiver<v3::Row>,
            oneshot::Receiver<Result<(), v3::Error>>,
        ),
        v3::Error,
    > {
        let db_params = params
            .into_iter()
            .map(|v| to_sql_parameter(v2_types::ParameterValue::from(v)))
            .collect::<Vec<_>>();
        let parameters = mysql_async::Params::Positional(db_params);

        let (rows_tx, rows_rx) = mpsc::channel(64);
        let (err_tx, err_rx) = oneshot::channel();
        let (columns_tx, columns_rx) = oneshot::channel();

        let mut byte_count = std::mem::size_of::<(
            Vec<v3::Column>,
            mpsc::Receiver<v3::Row>,
            oneshot::Receiver<Result<(), v3::Error>>,
        )>();

        tokio::spawn(
            async move {
                let mut client = client.lock().await;

                let mut query_result = client
                    .exec_iter(&statement, parameters)
                    .await
                    .map_err(|e| v3::Error::QueryFailed(format!("{e:?}")))?;

                let columns = convert_columns(query_result.columns());

                _ = columns_tx.send(
                    columns
                        .iter()
                        .map(|v| v3::Column::from(v.clone()))
                        .collect(),
                );

                let mut query_result = query_result
                    .stream()
                    .await
                    .map_err(|e| v3::Error::Other(e.to_string()))?
                    .ok_or_else(|| v3::Error::Other("unable to stream query result".into()))?;

                while let Some(row) = query_result
                    .try_next()
                    .await
                    .map_err(|e| v3::Error::Other(e.to_string()))?
                {
                    let row = convert_row(row, &columns).map_err(v3::Error::from)?;

                    byte_count += row.iter().map(|v| v.memory_size()).sum::<usize>();
                    if byte_count > max_result_bytes {
                        return Err(v3::Error::Other(format!(
                            "query result exceeds limit of {max_result_bytes} bytes"
                        )));
                    }

                    rows_tx
                        .send(row.into_iter().map(v3::DbValue::from).collect())
                        .await
                        .map_err(|e| v3::Error::Other(format!("async error: {e}")))?;
                }

                Ok(())
            }
            .map(move |result| {
                _ = err_tx.send(result);
            }),
        );

        let columns = columns_rx
            .await
            .map_err(|e| v3::Error::Other(format!("async error: {e}")))?;

        Ok((columns, rows_rx, err_rx))
    }
}

fn to_sql_parameter(value: ParameterValue) -> mysql_async::Value {
    match value {
        ParameterValue::Boolean(v) => mysql_async::Value::from(v),
        ParameterValue::Int32(v) => mysql_async::Value::from(v),
        ParameterValue::Int64(v) => mysql_async::Value::from(v),
        ParameterValue::Int8(v) => mysql_async::Value::from(v),
        ParameterValue::Int16(v) => mysql_async::Value::from(v),
        ParameterValue::Floating32(v) => mysql_async::Value::from(v),
        ParameterValue::Floating64(v) => mysql_async::Value::from(v),
        ParameterValue::Uint8(v) => mysql_async::Value::from(v),
        ParameterValue::Uint16(v) => mysql_async::Value::from(v),
        ParameterValue::Uint32(v) => mysql_async::Value::from(v),
        ParameterValue::Uint64(v) => mysql_async::Value::from(v),
        ParameterValue::Str(v) => mysql_async::Value::from(v),
        ParameterValue::Binary(v) => mysql_async::Value::from(v),
        ParameterValue::DbNull => mysql_async::Value::NULL,
    }
}

fn convert_columns(columns: Option<Arc<[mysql_async::Column]>>) -> Vec<Column> {
    match columns {
        Some(columns) => columns.iter().map(convert_column).collect(),
        None => vec![],
    }
}

fn convert_column(column: &mysql_async::Column) -> Column {
    let name = column.name_str().into_owned();
    let data_type = convert_data_type(column);

    Column { name, data_type }
}

fn convert_data_type(column: &mysql_async::Column) -> DbDataType {
    let column_type = column.column_type();

    if column_type.is_numeric_type() {
        convert_numeric_type(column)
    } else if column_type.is_character_type() {
        convert_character_type(column)
    } else {
        DbDataType::Other
    }
}

fn convert_character_type(column: &mysql_async::Column) -> DbDataType {
    match (column.column_type(), is_binary(column)) {
        (ColumnType::MYSQL_TYPE_BLOB, false) => DbDataType::Str, // TEXT type
        (ColumnType::MYSQL_TYPE_BLOB, _) => DbDataType::Binary,
        (ColumnType::MYSQL_TYPE_LONG_BLOB, _) => DbDataType::Binary,
        (ColumnType::MYSQL_TYPE_MEDIUM_BLOB, _) => DbDataType::Binary,
        (ColumnType::MYSQL_TYPE_STRING, true) => DbDataType::Binary, // BINARY type
        (ColumnType::MYSQL_TYPE_STRING, _) => DbDataType::Str,
        (ColumnType::MYSQL_TYPE_VAR_STRING, true) => DbDataType::Binary, // VARBINARY type
        (ColumnType::MYSQL_TYPE_VAR_STRING, _) => DbDataType::Str,
        (_, _) => DbDataType::Other,
    }
}

fn convert_numeric_type(column: &mysql_async::Column) -> DbDataType {
    match (column.column_type(), is_signed(column)) {
        (ColumnType::MYSQL_TYPE_DOUBLE, _) => DbDataType::Floating64,
        (ColumnType::MYSQL_TYPE_FLOAT, _) => DbDataType::Floating32,
        (ColumnType::MYSQL_TYPE_INT24, true) => DbDataType::Int32,
        (ColumnType::MYSQL_TYPE_INT24, false) => DbDataType::Uint32,
        (ColumnType::MYSQL_TYPE_LONG, true) => DbDataType::Int32,
        (ColumnType::MYSQL_TYPE_LONG, false) => DbDataType::Uint32,
        (ColumnType::MYSQL_TYPE_LONGLONG, true) => DbDataType::Int64,
        (ColumnType::MYSQL_TYPE_LONGLONG, false) => DbDataType::Uint64,
        (ColumnType::MYSQL_TYPE_SHORT, true) => DbDataType::Int16,
        (ColumnType::MYSQL_TYPE_SHORT, false) => DbDataType::Uint16,
        (ColumnType::MYSQL_TYPE_TINY, true) => DbDataType::Int8,
        (ColumnType::MYSQL_TYPE_TINY, false) => DbDataType::Uint8,
        (_, _) => DbDataType::Other,
    }
}

fn is_signed(column: &mysql_async::Column) -> bool {
    !column
        .flags()
        .contains(mysql_async::consts::ColumnFlags::UNSIGNED_FLAG)
}

fn is_binary(column: &mysql_async::Column) -> bool {
    column
        .flags()
        .contains(mysql_async::consts::ColumnFlags::BINARY_FLAG)
}

fn convert_row(mut row: mysql_async::Row, columns: &[Column]) -> Result<Vec<DbValue>, v2::Error> {
    let mut result = Vec::with_capacity(row.len());
    for index in 0..row.len() {
        result.push(convert_entry(&mut row, index, columns)?);
    }
    Ok(result)
}

fn convert_entry(
    row: &mut mysql_async::Row,
    index: usize,
    columns: &[Column],
) -> Result<DbValue, v2::Error> {
    match (row.take(index), columns.get(index)) {
        (None, _) => Ok(DbValue::DbNull), // TODO: is this right or is this an "index out of range" thing
        (_, None) => Err(v2::Error::Other(format!(
            "Can't get column at index {index}"
        ))),
        (Some(mysql_async::Value::NULL), _) => Ok(DbValue::DbNull),
        (Some(value), Some(column)) => convert_value(value, column),
    }
}

fn convert_value(value: mysql_async::Value, column: &Column) -> Result<DbValue, v2::Error> {
    match column.data_type {
        DbDataType::Binary => convert_value_to::<Vec<u8>>(value).map(DbValue::Binary),
        DbDataType::Boolean => convert_value_to::<bool>(value).map(DbValue::Boolean),
        DbDataType::Floating32 => convert_value_to::<f32>(value).map(DbValue::Floating32),
        DbDataType::Floating64 => convert_value_to::<f64>(value).map(DbValue::Floating64),
        DbDataType::Int8 => convert_value_to::<i8>(value).map(DbValue::Int8),
        DbDataType::Int16 => convert_value_to::<i16>(value).map(DbValue::Int16),
        DbDataType::Int32 => convert_value_to::<i32>(value).map(DbValue::Int32),
        DbDataType::Int64 => convert_value_to::<i64>(value).map(DbValue::Int64),
        DbDataType::Str => convert_value_to::<String>(value).map(DbValue::Str),
        DbDataType::Uint8 => convert_value_to::<u8>(value).map(DbValue::Uint8),
        DbDataType::Uint16 => convert_value_to::<u16>(value).map(DbValue::Uint16),
        DbDataType::Uint32 => convert_value_to::<u32>(value).map(DbValue::Uint32),
        DbDataType::Uint64 => convert_value_to::<u64>(value).map(DbValue::Uint64),
        DbDataType::Other => Err(v2::Error::ValueConversionFailed(format!(
            "Cannot convert value {:?} in column {} data type {:?}",
            value, column.name, column.data_type
        ))),
    }
}

fn is_ssl_param(s: &str) -> bool {
    ["ssl-mode", "sslmode"].contains(&s.to_lowercase().as_str())
}

/// The mysql_async crate blows up if you pass it an SSL parameter and doesn't support SSL opts properly. This function
/// is a workaround to manually set SSL opts if the user requests them.
///
/// We only support ssl-mode in the query as per
/// https://dev.mysql.com/doc/connector-j/8.0/en/connector-j-connp-props-security.html#cj-conn-prop_sslMode.
///
/// An issue has been filed in the upstream repository https://github.com/blackbeam/mysql_async/issues/225.
fn build_opts(address: &str) -> Result<Opts, mysql_async::Error> {
    let url = Url::parse(address)?;

    let use_ssl = url
        .query_pairs()
        .any(|(k, v)| is_ssl_param(&k) && v.to_lowercase() != "disabled");

    let query_without_ssl: Vec<(_, _)> = url
        .query_pairs()
        .filter(|(k, _v)| !is_ssl_param(k))
        .collect();
    let mut cleaned_url = url.clone();
    cleaned_url.set_query(None);
    cleaned_url
        .query_pairs_mut()
        .extend_pairs(query_without_ssl);

    let has_pool_param = url
        .query_pairs()
        .any(|(k, _)| k == "pool_min" || k == "pool_max");
    let has_inactive_ttl_param = url
        .query_pairs()
        .any(|(k, _)| k == "inactive_connection_ttl");
    let opts: Opts = cleaned_url.as_str().try_into()?;
    let mut pool_opts = opts.pool_opts().clone();
    if !has_pool_param {
        pool_opts = pool_opts.with_constraints(
            mysql_async::PoolConstraints::new(16, 64).expect("valid MySQL pool constraints"),
        );
    }
    if !has_inactive_ttl_param {
        // With the upstream default TTL of zero, `mysql_async` immediately
        // discards every idle connection above the lower pool bound. Under a
        // concurrent workload that constantly creates and closes TCP sessions.
        // Retain connections up to the configured upper bound like native
        // database pools do, while preserving an explicit guest override.
        pool_opts = pool_opts.with_inactive_connection_ttl(Duration::from_secs(60));
    }
    let builder = OptsBuilder::from_opts(opts)
        .ssl_opts(if use_ssl {
            Some(SslOpts::default())
        } else {
            None
        })
        .prefer_socket(false)
        .socket(None::<String>)
        .pool_opts(pool_opts);
    Ok(builder.into())
}

fn convert_value_to<T: FromValue>(value: mysql_async::Value) -> Result<T, v2::Error> {
    from_value_opt::<T>(value).map_err(|e| v2::Error::ValueConversionFailed(format!("{e}")))
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_mysql_address_without_ssl_mode() {
        assert!(
            build_opts("mysql://myuser:password@127.0.0.1/db")
                .unwrap()
                .ssl_opts()
                .is_none()
        )
    }

    #[test]
    fn test_mysql_address_with_ssl_mode_disabled() {
        assert!(
            build_opts("mysql://myuser:password@127.0.0.1/db?ssl-mode=DISABLED")
                .unwrap()
                .ssl_opts()
                .is_none()
        )
    }

    #[test]
    fn test_mysql_address_with_ssl_mode_verify_ca() {
        assert!(
            build_opts("mysql://myuser:password@127.0.0.1/db?sslMode=VERIFY_CA")
                .unwrap()
                .ssl_opts()
                .is_some()
        )
    }

    #[test]
    fn test_mysql_address_with_more_to_query() {
        let address = "mysql://myuser:password@127.0.0.1/db?SsLmOdE=VERIFY_CA&pool_max=10";
        assert!(build_opts(address).unwrap().ssl_opts().is_some());
        assert_eq!(
            build_opts(address).unwrap().pool_opts().constraints().max(),
            10
        )
    }

    #[test]
    fn test_mysql_pool_reset_defaults_on_but_can_be_overridden() {
        assert!(
            build_opts("mysql://myuser:password@127.0.0.1/db")
                .unwrap()
                .pool_opts()
                .reset_connection()
        );
        assert!(
            !build_opts("mysql://myuser:password@127.0.0.1/db?reset_connection=false")
                .unwrap()
                .pool_opts()
                .reset_connection()
        );
    }

    #[test]
    fn test_mysql_address_with_bad_opt_is_error() {
        // the obvious way to parse a MySQL URL can panic, so regression test to
        // remind us to do it the non-obvious way
        let address = "mysql://myuser:password@127.0.0.1/db?SsLmOdE=VERIFY_CA&pool_max=10&honk=paarp&nonsense=twaddle";
        build_opts(address).expect_err("error should have errored");
    }
    #[test]
    fn test_mysql_pool_inactive_ttl_defaults_on_but_can_be_overridden() {
        let default = build_opts("mysql://myuser:password@127.0.0.1/db").unwrap();
        assert_eq!(
            default.pool_opts().inactive_connection_ttl(),
            Duration::from_secs(60)
        );

        let explicit =
            build_opts("mysql://myuser:password@127.0.0.1/db?inactive_connection_ttl=0").unwrap();
        assert_eq!(
            explicit.pool_opts().inactive_connection_ttl(),
            Duration::ZERO
        );
    }
}
