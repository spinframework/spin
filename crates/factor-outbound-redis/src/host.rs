use std::net::SocketAddr;

use anyhow::Result;
use opentelemetry_semantic_conventions::attribute as otel_attribute;
use redis::AsyncConnectionConfig;
use redis::io::AsyncDNSResolver;
use redis::{AsyncCommands, FromRedisValue, Value, aio::MultiplexedConnection};
use spin_core::wasmtime::component::{Accessor, Resource};
use spin_factor_otel::OtelFactorState;
use spin_factor_outbound_networking::ConnectionSemaphore;
use spin_factor_outbound_networking::config::blocked_networks::BlockedNetworks;
use spin_world::MAX_HOST_BUFFERED_BYTES;
use spin_world::spin::redis::redis as v3;
use spin_world::v1::{redis as v1, redis_types};
use spin_world::v2::redis as v2;
use tracing::field::Empty;
use tracing::{Level, instrument};

use crate::RedisConnectionCache;
use crate::allowed_hosts::AllowedHostChecker;

const REDIS_CONNECTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

const WRONG_TYPE: &str = "WRONGTYPE";

pub struct InstanceState {
    pub component_id: String,
    pub(crate) allowed_host_checker: AllowedHostChecker,
    pub blocked_networks: BlockedNetworks,
    pub connections: spin_resource_table::Table<(
        MultiplexedConnection,
        String,
        spin_factor_outbound_networking::ConnectionPermit,
    )>,
    pub connection_cache: RedisConnectionCache,
    pub semaphore: ConnectionSemaphore,
    pub otel: OtelFactorState,
}

impl InstanceState {
    async fn is_address_allowed(&self, address: &str) -> Result<bool> {
        self.allowed_host_checker.is_address_allowed(address).await
    }

    async fn establish_connection(
        &mut self,
        address: String,
    ) -> Result<Resource<v2::Connection>, v2::Error> {
        let (conn, permit) = Self::establish_connection_impl(
            &self.component_id,
            &self.connection_cache,
            &self.semaphore,
            &self.blocked_networks,
            address.as_str(),
        )
        .await
        .map_err(to_v2_error)?;
        self.connections
            .push((conn, address, permit))
            .map(Resource::new_own)
            .map_err(|_| v2::Error::TooManyConnections)
    }

    async fn establish_connection_impl(
        component_id: &str,
        connection_cache: &RedisConnectionCache,
        semaphore: &ConnectionSemaphore,
        blocked_networks: &BlockedNetworks,
        address: &str,
    ) -> Result<
        (
            MultiplexedConnection,
            spin_factor_outbound_networking::ConnectionPermit,
        ),
        v3::Error,
    > {
        let permit = semaphore
            .acquire()
            .await
            .map_err(|_| v3::Error::TooManyConnections)?;
        if let Some(conn) = connection_cache.get(component_id, address) {
            return Ok((conn, permit));
        }
        let config = AsyncConnectionConfig::new()
            .set_dns_resolver(SpinDnsResolver(blocked_networks.clone()))
            .set_connection_timeout(Some(REDIS_CONNECTION_TIMEOUT))
            .set_response_timeout(Some(REDIS_CONNECTION_TIMEOUT));
        let conn = redis::Client::open(address)
            .map_err(|_| v3::Error::InvalidAddress)?
            .get_multiplexed_async_connection_with_config(&config)
            .await
            .map_err(other_error_v3)?;
        connection_cache.insert(component_id, address, conn.clone());
        Ok((conn, permit))
    }

    fn get_conn_v2(
        &mut self,
        connection: Resource<v2::Connection>,
    ) -> Result<(MultiplexedConnection, String), v2::Error> {
        self.connections
            .get(connection.rep())
            .map(|(conn, addr, _permit)| (conn.clone(), addr.clone()))
            .ok_or(v2::Error::Other(
                "could not find connection for resource".into(),
            ))
    }

    fn get_conn_v3(
        &mut self,
        connection: Resource<v3::Connection>,
    ) -> Result<(MultiplexedConnection, String), v3::Error> {
        self.connections
            .get(connection.rep())
            .map(|(conn, addr, _permit)| (conn.clone(), addr.clone()))
            .ok_or(v3::Error::Other(
                "could not find connection for resource".into(),
            ))
    }
}

mod operations {
    use super::*;

    pub async fn publish(
        conn: &mut MultiplexedConnection,
        channel: String,
        payload: v3::Payload,
    ) -> Result<(), v3::Error> {
        // The `let () =` syntax is needed to suppress a warning when the result type is inferred.
        // You can read more about the issue here: <https://github.com/redis-rs/redis-rs/issues/1228>
        let () = conn
            .publish(&channel, &payload)
            .await
            .map_err(other_error_v3)?;
        Ok(())
    }

    pub async fn get(
        conn: &mut MultiplexedConnection,
        key: String,
    ) -> Result<Option<Vec<u8>>, v3::Error> {
        let value = conn
            .get::<_, Option<Vec<u8>>>(&key)
            .await
            .map_err(other_error_v3)?;

        // Currently there's no way to stream a `GET` result using the `redis`
        // crate without buffering, so the damage (in terms of host memory
        // usage) is already done, but we can still enforce the limit:
        if std::mem::size_of::<Option<Vec<u8>>>() + value.as_ref().map(|v| v.len()).unwrap_or(0)
            > MAX_HOST_BUFFERED_BYTES
        {
            Err(v3::Error::Other(format!(
                "query result exceeds limit of {MAX_HOST_BUFFERED_BYTES} bytes"
            )))
        } else {
            Ok(value)
        }
    }

    pub async fn set(
        conn: &mut MultiplexedConnection,
        key: String,
        value: Vec<u8>,
    ) -> Result<(), v3::Error> {
        // The `let () =` syntax is needed to suppress a warning when the result type is inferred.
        // You can read more about the issue here: <https://github.com/redis-rs/redis-rs/issues/1228>
        let () = conn.set(&key, &value).await.map_err(other_error_v3)?;
        Ok(())
    }

    pub async fn incr(conn: &mut MultiplexedConnection, key: String) -> Result<i64, v3::Error> {
        conn.incr(&key, 1).await.map_err(other_error_v3)
    }

    pub async fn del(
        conn: &mut MultiplexedConnection,
        keys: Vec<String>,
    ) -> Result<u32, v3::Error> {
        conn.del(&keys).await.map_err(other_error_v3)
    }

    pub async fn sadd(
        conn: &mut MultiplexedConnection,
        key: String,
        values: Vec<String>,
    ) -> Result<u32, v3::Error> {
        let value = conn.sadd(&key, &values).await.map_err(|e| {
            if e.code().is_some_and(|c| c == WRONG_TYPE) {
                v3::Error::TypeError
            } else {
                v3::Error::Other(e.to_string())
            }
        })?;
        Ok(value)
    }

    pub async fn smembers(
        conn: &mut MultiplexedConnection,
        key: String,
    ) -> Result<Vec<String>, v3::Error> {
        conn.smembers(&key).await.map_err(other_error_v3)
    }

    pub async fn srem(
        conn: &mut MultiplexedConnection,
        key: String,
        values: Vec<String>,
    ) -> Result<u32, v3::Error> {
        conn.srem(&key, &values).await.map_err(other_error_v3)
    }

    pub async fn execute(
        conn: &mut MultiplexedConnection,
        command: String,
        arguments: impl IntoIterator<Item = v3::RedisParameter>,
    ) -> Result<RedisResults, v3::Error> {
        let mut cmd = redis::cmd(&command);
        arguments.into_iter().for_each(|value| match value {
            v3::RedisParameter::Int64(v) => {
                cmd.arg(v);
            }
            v3::RedisParameter::Binary(v) => {
                cmd.arg(v);
            }
        });

        let results = cmd
            .query_async::<RedisResults>(conn)
            .await
            .map_err(other_error_v3)?;

        // Currently there's no way to stream results using the `redis`
        // crate without buffering, so the damage (in terms of host memory
        // usage) is already done, but we can still enforce the limit:
        if std::mem::size_of::<Vec<v3::RedisResult>>()
            + results.0.iter().map(memory_size).sum::<usize>()
            > MAX_HOST_BUFFERED_BYTES
        {
            Err(v3::Error::Other(format!(
                "query result exceeds limit of {MAX_HOST_BUFFERED_BYTES} bytes"
            )))
        } else {
            Ok(results)
        }
    }
}

impl v3::Host for crate::InstanceState {
    fn convert_error(&mut self, error: v3::Error) -> anyhow::Result<v3::Error> {
        Ok(error)
    }
}

impl v3::HostConnection for crate::InstanceState {
    async fn drop(&mut self, connection: Resource<v3::Connection>) -> anyhow::Result<()> {
        self.connections.remove(connection.rep());
        Ok(())
    }
}

impl crate::RedisFactorData {
    fn get_conn<T: Send>(
        accessor: &Accessor<T, Self>,
        connection: Resource<v3::Connection>,
    ) -> Result<(MultiplexedConnection, String, String, RedisConnectionCache), v3::Error> {
        accessor.with(|mut access| {
            let host = access.get();
            host.otel.reparent_tracing_span();
            let (conn, addr) = host.get_conn_v3(connection)?;
            Ok((
                conn,
                host.component_id.clone(),
                addr,
                host.connection_cache.clone(),
            ))
        })
    }
}

fn is_session_mutating_command(command: &str) -> bool {
    matches!(
        command.trim().to_ascii_uppercase().as_str(),
        "SELECT"
            | "AUTH"
            | "HELLO"
            | "CLIENT"
            | "MULTI"
            | "EXEC"
            | "DISCARD"
            | "WATCH"
            | "UNWATCH"
            | "SUBSCRIBE"
            | "PSUBSCRIBE"
            | "SSUBSCRIBE"
            | "MONITOR"
            | "RESET"
            | "READONLY"
            | "READWRITE"
            | "QUIT"
    )
}

fn evict_on_error<T>(
    res: Result<T, v3::Error>,
    component_id: &str,
    addr: &str,
    cache: &RedisConnectionCache,
) -> Result<T, v3::Error> {
    if matches!(&res, Err(v3::Error::Other(_))) {
        cache.invalidate(component_id, addr);
    }
    res
}

impl<T: Send> v3::HostConnectionWithStore<T> for crate::RedisFactorData {
    #[instrument(name = "spin_outbound_redis.open_connection", skip(accessor, address), err(level = Level::INFO),
        fields(otel.kind = "client", {otel_attribute::DB_SYSTEM_NAME} = "redis", {otel_attribute::SERVER_ADDRESS} = Empty, {otel_attribute::SERVER_PORT} = Empty, {otel_attribute::DB_NAMESPACE} = Empty))]
    async fn open(
        accessor: &Accessor<T, Self>,
        address: String,
    ) -> Result<Resource<v3::Connection>, v3::Error> {
        let (component_id, connection_cache, allowed_host_checker, blocked_networks, semaphore) =
            accessor.with(|mut access| {
                let host = access.get();
                host.otel.reparent_tracing_span();
                (
                    host.component_id.clone(),
                    host.connection_cache.clone(),
                    host.allowed_host_checker.clone(),
                    host.blocked_networks.clone(),
                    host.semaphore.clone(),
                )
            });

        if !allowed_host_checker
            .is_address_allowed(&address)
            .await
            .map_err(|e| v3::Error::Other(e.to_string()))?
        {
            return Err(v3::Error::InvalidAddress);
        }

        let (conn, permit) = InstanceState::establish_connection_impl(
            &component_id,
            &connection_cache,
            &semaphore,
            &blocked_networks,
            address.as_str(),
        )
        .await?;

        accessor.with(|mut access| {
            let host = access.get();
            host.connections
                .push((conn, address, permit))
                .map(Resource::new_own)
                .map_err(|_| v3::Error::TooManyConnections)
        })
    }

    #[instrument(name = "spin_outbound_redis.publish", skip(accessor, connection, payload), err(level = Level::INFO),
        fields(otel.kind = "client", {otel_attribute::DB_SYSTEM_NAME} = "redis", otel.name = "PUBLISH"))]
    async fn publish(
        accessor: &Accessor<T, Self>,
        connection: Resource<v3::Connection>,
        channel: String,
        payload: v3::Payload,
    ) -> Result<(), v3::Error> {
        let (mut conn, comp_id, addr, cache) = Self::get_conn(accessor, connection)?;
        evict_on_error(
            operations::publish(&mut conn, channel, payload).await,
            &comp_id,
            &addr,
            &cache,
        )
    }

    #[instrument(name = "spin_outbound_redis.get", skip(accessor, connection), err(level = Level::INFO),
        fields(otel.kind = "client", {otel_attribute::DB_SYSTEM_NAME} = "redis", otel.name = "GET"))]
    async fn get(
        accessor: &Accessor<T, Self>,
        connection: Resource<v3::Connection>,
        key: String,
    ) -> Result<Option<v3::Payload>, v3::Error> {
        let (mut conn, comp_id, addr, cache) = Self::get_conn(accessor, connection)?;
        evict_on_error(
            operations::get(&mut conn, key).await,
            &comp_id,
            &addr,
            &cache,
        )
    }

    #[instrument(name = "spin_outbound_redis.set", skip(accessor, connection, value), err(level = Level::INFO),
        fields(otel.kind = "client", {otel_attribute::DB_SYSTEM_NAME} = "redis", otel.name = "SET"))]
    async fn set(
        accessor: &Accessor<T, Self>,
        connection: Resource<v3::Connection>,
        key: String,
        value: v3::Payload,
    ) -> Result<(), v3::Error> {
        let (mut conn, comp_id, addr, cache) = Self::get_conn(accessor, connection)?;
        evict_on_error(
            operations::set(&mut conn, key, value).await,
            &comp_id,
            &addr,
            &cache,
        )
    }

    #[instrument(name = "spin_outbound_redis.incr", skip(accessor, connection), err(level = Level::INFO),
        fields(otel.kind = "client", {otel_attribute::DB_SYSTEM_NAME} = "redis", otel.name = "INCRBY"))]
    async fn incr(
        accessor: &Accessor<T, Self>,
        connection: Resource<v3::Connection>,
        key: String,
    ) -> Result<i64, v3::Error> {
        let (mut conn, comp_id, addr, cache) = Self::get_conn(accessor, connection)?;
        evict_on_error(
            operations::incr(&mut conn, key).await,
            &comp_id,
            &addr,
            &cache,
        )
    }

    #[instrument(name = "spin_outbound_redis.del", skip(accessor, connection), err(level = Level::INFO),
        fields(otel.kind = "client", {otel_attribute::DB_SYSTEM_NAME} = "redis", otel.name = "DEL"))]
    async fn del(
        accessor: &Accessor<T, Self>,
        connection: Resource<v3::Connection>,
        keys: Vec<String>,
    ) -> Result<u32, v3::Error> {
        let (mut conn, comp_id, addr, cache) = Self::get_conn(accessor, connection)?;
        evict_on_error(
            operations::del(&mut conn, keys).await,
            &comp_id,
            &addr,
            &cache,
        )
    }

    #[instrument(name = "spin_outbound_redis.sadd", skip(accessor, connection, values), err(level = Level::INFO),
        fields(otel.kind = "client", {otel_attribute::DB_SYSTEM_NAME} = "redis", otel.name = "SADD"))]
    async fn sadd(
        accessor: &Accessor<T, Self>,
        connection: Resource<v3::Connection>,
        key: String,
        values: Vec<String>,
    ) -> Result<u32, v3::Error> {
        let (mut conn, comp_id, addr, cache) = Self::get_conn(accessor, connection)?;
        evict_on_error(
            operations::sadd(&mut conn, key, values).await,
            &comp_id,
            &addr,
            &cache,
        )
    }

    #[instrument(name = "spin_outbound_redis.smembers", skip(accessor, connection), err(level = Level::INFO),
        fields(otel.kind = "client", {otel_attribute::DB_SYSTEM_NAME} = "redis", otel.name = "SMEMBERS"))]
    async fn smembers(
        accessor: &Accessor<T, Self>,
        connection: Resource<v3::Connection>,
        key: String,
    ) -> Result<Vec<String>, v3::Error> {
        let (mut conn, comp_id, addr, cache) = Self::get_conn(accessor, connection)?;
        evict_on_error(
            operations::smembers(&mut conn, key).await,
            &comp_id,
            &addr,
            &cache,
        )
    }

    #[instrument(name = "spin_outbound_redis.srem", skip(accessor, connection, values), err(level = Level::INFO),
        fields(otel.kind = "client", {otel_attribute::DB_SYSTEM_NAME} = "redis", otel.name = "SREM"))]
    async fn srem(
        accessor: &Accessor<T, Self>,
        connection: Resource<v3::Connection>,
        key: String,
        values: Vec<String>,
    ) -> Result<u32, v3::Error> {
        let (mut conn, comp_id, addr, cache) = Self::get_conn(accessor, connection)?;
        evict_on_error(
            operations::srem(&mut conn, key, values).await,
            &comp_id,
            &addr,
            &cache,
        )
    }

    #[instrument(name = "spin_outbound_redis.execute", skip(accessor, connection), err(level = Level::INFO),
        fields(otel.kind = "client", {otel_attribute::DB_SYSTEM_NAME} = "redis", otel.name = command.clone()))]
    async fn execute(
        accessor: &Accessor<T, Self>,
        connection: Resource<v3::Connection>,
        command: String,
        arguments: Vec<v3::RedisParameter>,
    ) -> Result<Vec<v3::RedisResult>, v3::Error> {
        let (mut conn, comp_id, addr, cache) = Self::get_conn(accessor, connection)?;
        if is_session_mutating_command(&command) {
            cache.invalidate(&comp_id, &addr);
        }
        evict_on_error(
            operations::execute(&mut conn, command, arguments).await,
            &comp_id,
            &addr,
            &cache,
        )
        .map(RedisResults::into_v3)
    }
}

fn to_v2_error(error: v3::Error) -> v2::Error {
    match error {
        v3::Error::InvalidAddress => v2::Error::InvalidAddress,
        v3::Error::TooManyConnections => v2::Error::TooManyConnections,
        v3::Error::TypeError => v2::Error::TypeError,
        v3::Error::Other(msg) => v2::Error::Other(msg),
    }
}

impl v2::Host for crate::InstanceState {
    fn convert_error(&mut self, error: v2::Error) -> Result<v2::Error> {
        Ok(error)
    }
}

impl v2::HostConnection for crate::InstanceState {
    #[instrument(name = "spin_outbound_redis.open_connection", skip(self, address), err(level = Level::INFO),
        fields(otel.kind = "client", {otel_attribute::DB_SYSTEM_NAME} = "redis", {otel_attribute::SERVER_ADDRESS} = Empty, {otel_attribute::SERVER_PORT} = Empty, {otel_attribute::DB_NAMESPACE} = Empty))]
    async fn open(&mut self, address: String) -> Result<Resource<v2::Connection>, v2::Error> {
        self.otel.reparent_tracing_span();
        if !self
            .is_address_allowed(&address)
            .await
            .map_err(|e| v2::Error::Other(e.to_string()))?
        {
            return Err(v2::Error::InvalidAddress);
        }

        self.establish_connection(address).await
    }

    #[instrument(name = "spin_outbound_redis.publish", skip(self, connection, payload), err(level = Level::INFO),
        fields(otel.kind = "client", {otel_attribute::DB_SYSTEM_NAME} = "redis", otel.name = "PUBLISH"))]
    async fn publish(
        &mut self,
        connection: Resource<v2::Connection>,
        channel: String,
        payload: Vec<u8>,
    ) -> Result<(), v2::Error> {
        self.otel.reparent_tracing_span();

        let (mut conn, addr) = self.get_conn_v2(connection).map_err(other_error_v2)?;

        Ok(evict_on_error(
            operations::publish(&mut conn, channel, payload).await,
            &self.component_id,
            &addr,
            &self.connection_cache,
        )?)
    }

    #[instrument(name = "spin_outbound_redis.get", skip(self, connection), err(level = Level::INFO),
        fields(otel.kind = "client", {otel_attribute::DB_SYSTEM_NAME} = "redis", otel.name = "GET"))]
    async fn get(
        &mut self,
        connection: Resource<v2::Connection>,
        key: String,
    ) -> Result<Option<Vec<u8>>, v2::Error> {
        self.otel.reparent_tracing_span();

        let (mut conn, addr) = self.get_conn_v2(connection).map_err(other_error_v2)?;

        Ok(evict_on_error(
            operations::get(&mut conn, key).await,
            &self.component_id,
            &addr,
            &self.connection_cache,
        )?)
    }

    #[instrument(name = "spin_outbound_redis.set", skip(self, connection, value), err(level = Level::INFO),
        fields(otel.kind = "client", {otel_attribute::DB_SYSTEM_NAME} = "redis", otel.name = "SET"))]
    async fn set(
        &mut self,
        connection: Resource<v2::Connection>,
        key: String,
        value: Vec<u8>,
    ) -> Result<(), v2::Error> {
        self.otel.reparent_tracing_span();

        let (mut conn, addr) = self.get_conn_v2(connection).map_err(other_error_v2)?;
        Ok(evict_on_error(
            operations::set(&mut conn, key, value).await,
            &self.component_id,
            &addr,
            &self.connection_cache,
        )?)
    }

    #[instrument(name = "spin_outbound_redis.incr", skip(self, connection), err(level = Level::INFO),
        fields(otel.kind = "client", {otel_attribute::DB_SYSTEM_NAME} = "redis", otel.name = "INCRBY"))]
    async fn incr(
        &mut self,
        connection: Resource<v2::Connection>,
        key: String,
    ) -> Result<i64, v2::Error> {
        self.otel.reparent_tracing_span();

        let (mut conn, addr) = self.get_conn_v2(connection).map_err(other_error_v2)?;
        Ok(evict_on_error(
            operations::incr(&mut conn, key).await,
            &self.component_id,
            &addr,
            &self.connection_cache,
        )?)
    }

    #[instrument(name = "spin_outbound_redis.del", skip(self, connection), err(level = Level::INFO),
        fields(otel.kind = "client", {otel_attribute::DB_SYSTEM_NAME} = "redis", otel.name = "DEL"))]
    async fn del(
        &mut self,
        connection: Resource<v2::Connection>,
        keys: Vec<String>,
    ) -> Result<u32, v2::Error> {
        self.otel.reparent_tracing_span();

        let (mut conn, addr) = self.get_conn_v2(connection).map_err(other_error_v2)?;
        Ok(evict_on_error(
            operations::del(&mut conn, keys).await,
            &self.component_id,
            &addr,
            &self.connection_cache,
        )?)
    }

    #[instrument(name = "spin_outbound_redis.sadd", skip(self, connection, values), err(level = Level::INFO),
        fields(otel.kind = "client", {otel_attribute::DB_SYSTEM_NAME} = "redis", otel.name = "SADD"))]
    async fn sadd(
        &mut self,
        connection: Resource<v2::Connection>,
        key: String,
        values: Vec<String>,
    ) -> Result<u32, v2::Error> {
        self.otel.reparent_tracing_span();

        let (mut conn, addr) = self.get_conn_v2(connection).map_err(other_error_v2)?;
        Ok(evict_on_error(
            operations::sadd(&mut conn, key, values).await,
            &self.component_id,
            &addr,
            &self.connection_cache,
        )?)
    }

    #[instrument(name = "spin_outbound_redis.smembers", skip(self, connection), err(level = Level::INFO),
        fields(otel.kind = "client", {otel_attribute::DB_SYSTEM_NAME} = "redis", otel.name = "SMEMBERS"))]
    async fn smembers(
        &mut self,
        connection: Resource<v2::Connection>,
        key: String,
    ) -> Result<Vec<String>, v2::Error> {
        self.otel.reparent_tracing_span();

        let (mut conn, addr) = self.get_conn_v2(connection).map_err(other_error_v2)?;
        Ok(evict_on_error(
            operations::smembers(&mut conn, key).await,
            &self.component_id,
            &addr,
            &self.connection_cache,
        )?)
    }

    #[instrument(name = "spin_outbound_redis.srem", skip(self, connection, values), err(level = Level::INFO),
        fields(otel.kind = "client", {otel_attribute::DB_SYSTEM_NAME} = "redis", otel.name = "SREM"))]
    async fn srem(
        &mut self,
        connection: Resource<v2::Connection>,
        key: String,
        values: Vec<String>,
    ) -> Result<u32, v2::Error> {
        self.otel.reparent_tracing_span();

        let (mut conn, addr) = self.get_conn_v2(connection).map_err(other_error_v2)?;
        Ok(evict_on_error(
            operations::srem(&mut conn, key, values).await,
            &self.component_id,
            &addr,
            &self.connection_cache,
        )?)
    }

    #[instrument(name = "spin_outbound_redis.execute", skip(self, connection, arguments), err(level = Level::INFO),
        fields(otel.kind = "client", {otel_attribute::DB_SYSTEM_NAME} = "redis", otel.name = command))]
    async fn execute(
        &mut self,
        connection: Resource<v2::Connection>,
        command: String,
        arguments: Vec<v2::RedisParameter>,
    ) -> Result<Vec<v2::RedisResult>, v2::Error> {
        fn to_v3_param(value: v2::RedisParameter) -> v3::RedisParameter {
            match value {
                v2::RedisParameter::Int64(v) => v3::RedisParameter::Int64(v),
                v2::RedisParameter::Binary(v) => v3::RedisParameter::Binary(v),
            }
        }

        self.otel.reparent_tracing_span();

        let (mut conn, addr) = self.get_conn_v2(connection)?;
        if is_session_mutating_command(&command) {
            self.connection_cache.invalidate(&self.component_id, &addr);
        }

        let arguments = arguments.into_iter().map(to_v3_param);
        Ok(evict_on_error(
            operations::execute(&mut conn, command, arguments).await,
            &self.component_id,
            &addr,
            &self.connection_cache,
        )?
        .into_v2())
    }

    async fn drop(&mut self, connection: Resource<v2::Connection>) -> anyhow::Result<()> {
        self.connections.remove(connection.rep());
        Ok(())
    }
}

fn other_error_v2(e: impl std::fmt::Display) -> v2::Error {
    v2::Error::Other(e.to_string())
}

fn other_error_v3(e: impl std::fmt::Display) -> v3::Error {
    v3::Error::Other(e.to_string())
}

/// Delegate a function call to the v2::HostConnection implementation
macro_rules! delegate {
    ($self:ident.$name:ident($address:expr, $($arg:expr),*)) => {{
        if !$self.is_address_allowed(&$address).await.map_err(|_| v1::Error::Error)?  {
            return Err(v1::Error::Error);
        }
        let connection = match $self.establish_connection($address).await {
            Ok(c) => c,
            Err(_) => return Err(v1::Error::Error),
        };
        // v1 has no persistent connections, so remove the table entry immediately
        // after the call to release the semaphore permit.
        let rep = connection.rep();
        let result = <Self as v2::HostConnection>::$name($self, connection, $($arg),*)
            .await
            .map_err(|_| v1::Error::Error);
        $self.connections.remove(rep);
        result
    }};
}

impl v1::Host for crate::InstanceState {
    async fn publish(
        &mut self,
        address: String,
        channel: String,
        payload: Vec<u8>,
    ) -> Result<(), v1::Error> {
        delegate!(self.publish(address, channel, payload))
    }

    async fn get(&mut self, address: String, key: String) -> Result<Vec<u8>, v1::Error> {
        delegate!(self.get(address, key)).map(|v| v.unwrap_or_default())
    }

    async fn set(&mut self, address: String, key: String, value: Vec<u8>) -> Result<(), v1::Error> {
        delegate!(self.set(address, key, value))
    }

    async fn incr(&mut self, address: String, key: String) -> Result<i64, v1::Error> {
        delegate!(self.incr(address, key))
    }

    async fn del(&mut self, address: String, keys: Vec<String>) -> Result<i64, v1::Error> {
        delegate!(self.del(address, keys)).map(|v| v as i64)
    }

    async fn sadd(
        &mut self,
        address: String,
        key: String,
        values: Vec<String>,
    ) -> Result<i64, v1::Error> {
        delegate!(self.sadd(address, key, values)).map(|v| v as i64)
    }

    async fn smembers(&mut self, address: String, key: String) -> Result<Vec<String>, v1::Error> {
        delegate!(self.smembers(address, key))
    }

    async fn srem(
        &mut self,
        address: String,
        key: String,
        values: Vec<String>,
    ) -> Result<i64, v1::Error> {
        delegate!(self.srem(address, key, values)).map(|v| v as i64)
    }

    async fn execute(
        &mut self,
        address: String,
        command: String,
        arguments: Vec<v1::RedisParameter>,
    ) -> Result<Vec<v1::RedisResult>, v1::Error> {
        delegate!(self.execute(
            address,
            command,
            arguments.into_iter().map(Into::into).collect()
        ))
        .map(|v| v.into_iter().map(Into::into).collect())
    }
}

impl redis_types::Host for crate::InstanceState {
    fn convert_error(&mut self, error: redis_types::Error) -> Result<redis_types::Error> {
        Ok(error)
    }
}

struct RedisResults(Vec<v3::RedisResult>);

impl RedisResults {
    fn into_v2(self) -> Vec<v2::RedisResult> {
        fn into_v2(value: v3::RedisResult) -> v2::RedisResult {
            match value {
                v3::RedisResult::Nil => v2::RedisResult::Nil,
                v3::RedisResult::Status(v) => v2::RedisResult::Status(v),
                v3::RedisResult::Int64(v) => v2::RedisResult::Int64(v),
                v3::RedisResult::Binary(v) => v2::RedisResult::Binary(v),
            }
        }

        self.0.into_iter().map(into_v2).collect()
    }

    fn into_v3(self) -> Vec<v3::RedisResult> {
        self.0
    }
}

impl FromRedisValue for RedisResults {
    fn from_redis_value(value: Value) -> Result<Self, redis::ParsingError> {
        fn append(
            values: &mut Vec<v3::RedisResult>,
            value: Value,
        ) -> Result<(), redis::ParsingError> {
            match value {
                Value::Nil => {
                    values.push(v3::RedisResult::Nil);
                    Ok(())
                }
                Value::Int(v) => {
                    values.push(v3::RedisResult::Int64(v));
                    Ok(())
                }
                Value::BulkString(bytes) => {
                    values.push(v3::RedisResult::Binary(bytes));
                    Ok(())
                }
                Value::SimpleString(s) => {
                    values.push(v3::RedisResult::Status(s));
                    Ok(())
                }
                Value::Okay => {
                    values.push(v3::RedisResult::Status("OK".to_string()));
                    Ok(())
                }
                Value::Map(_) => Err(redis::ParsingError::from("Redis Map type is not supported")),
                Value::Attribute { .. } => Err(redis::ParsingError::from(
                    "Redis Attribute type is not supported",
                )),
                Value::Array(arr) | Value::Set(arr) => {
                    arr.into_iter().try_for_each(|value| append(values, value))
                }
                Value::Double(v) => {
                    values.push(v3::RedisResult::Binary(v.to_string().into_bytes()));
                    Ok(())
                }
                Value::VerbatimString { .. } => Err(redis::ParsingError::from(
                    "Redis string with format attribute is not supported",
                )),
                Value::Boolean(v) => {
                    values.push(v3::RedisResult::Int64(if v { 1 } else { 0 }));
                    Ok(())
                }
                Value::BigNumber(v) => {
                    values.push(v3::RedisResult::Binary(v.to_string().as_bytes().to_owned()));
                    Ok(())
                }
                Value::Push { .. } => Err(redis::ParsingError::from(
                    "Redis Pub/Sub types are not supported",
                )),
                Value::ServerError(err) => {
                    Err(redis::ParsingError::from(format!("Server error: {err:?}")))
                }
                _ => Err(redis::ParsingError::from("Unknown Redis value type")),
            }
        }
        let mut values = Vec::new();
        append(&mut values, value)?;
        Ok(RedisResults(values))
    }
}

fn memory_size(value: &v3::RedisResult) -> usize {
    match value {
        v3::RedisResult::Nil | v3::RedisResult::Int64(_) => std::mem::size_of::<v3::RedisResult>(),
        v3::RedisResult::Binary(b) => std::mem::size_of::<v3::RedisResult>() + b.len(),
        v3::RedisResult::Status(s) => std::mem::size_of::<v3::RedisResult>() + s.len(),
    }
}

/// Resolves DNS using Tokio's resolver, filtering out blocked IPs.
struct SpinDnsResolver(BlockedNetworks);

impl AsyncDNSResolver for SpinDnsResolver {
    fn resolve<'a, 'b: 'a>(
        &'a self,
        host: &'b str,
        port: u16,
    ) -> redis::RedisFuture<'a, Box<dyn Iterator<Item = std::net::SocketAddr> + Send + 'a>> {
        Box::pin(async move {
            let mut addrs = tokio::net::lookup_host((host, port))
                .await?
                .collect::<Vec<_>>();
            // Remove blocked IPs
            let blocked_addrs = self.0.remove_blocked(&mut addrs);
            if addrs.is_empty() && !blocked_addrs.is_empty() {
                tracing::error!(
                    "error.type" = "destination_ip_prohibited",
                    ?blocked_addrs,
                    "all destination IP(s) prohibited by runtime config"
                );
            }
            Ok(Box::new(addrs.into_iter()) as Box<dyn Iterator<Item = SocketAddr> + Send>)
        })
    }
}
