use std::{collections::HashMap, sync::Arc};

use anyhow::Context;
use futures::{StreamExt, TryFutureExt};
use redis::{Client, Msg};
use serde::Deserialize;
use spin_factor_variables::VariablesFactor;
use spin_factors::RuntimeFactors;
use spin_trigger::{App, Trigger, TriggerApp, cli::NoCliArgs};
use spin_world::exports::fermyon::spin::inbound_redis as v1;
use spin_world::exports::spin::redis::inbound_redis as v3;
use tokio::{sync::Semaphore, task::JoinSet};
use tracing::{Level, instrument};

const MAX_CONCURRENCY_ENV: &str = "SPIN_REDIS_MAX_CONCURRENCY";
const MAX_INSTANCE_COUNT_ENV: &str = "SPIN_MAX_INSTANCE_COUNT";
const WASMTIME_INSTANCE_COUNT_ENV: &str = "SPIN_WASMTIME_INSTANCE_COUNT";
const DEFAULT_POOL_INSTANCE_LIMIT: usize = 1_000;
const MIN_DEFAULT_CONCURRENCY: usize = 16;
const MAX_DEFAULT_CONCURRENCY: usize = 64;

fn default_max_concurrency() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .saturating_mul(4)
        .clamp(MIN_DEFAULT_CONCURRENCY, MAX_DEFAULT_CONCURRENCY)
}

fn parse_positive_usize(val: Option<&str>, env_name: &str, fallback: usize) -> usize {
    match val {
        Some(raw) => match raw.trim().parse::<usize>() {
            Ok(n) if n > 0 => n,
            _ => {
                tracing::warn!("Ignoring invalid {env_name}={raw:?}; using default {fallback}");
                fallback
            }
        },
        None => fallback,
    }
}

fn parse_max_concurrency(
    concurrency_val: Option<&str>,
    wasmtime_instance_count: Option<&str>,
    max_instance_count: Option<&str>,
) -> usize {
    let requested = parse_positive_usize(
        concurrency_val,
        MAX_CONCURRENCY_ENV,
        default_max_concurrency(),
    );
    let base_pool_limit = parse_positive_usize(
        max_instance_count,
        MAX_INSTANCE_COUNT_ENV,
        DEFAULT_POOL_INSTANCE_LIMIT,
    );
    let pool_limit = parse_positive_usize(
        wasmtime_instance_count,
        WASMTIME_INSTANCE_COUNT_ENV,
        base_pool_limit,
    );
    requested
        .min(pool_limit)
        .min(Semaphore::MAX_PERMITS.min(u32::MAX as usize))
        .max(1)
}

fn max_concurrency() -> usize {
    let concurrency_val = std::env::var(MAX_CONCURRENCY_ENV).ok();
    let wasmtime_instance_count = std::env::var(WASMTIME_INSTANCE_COUNT_ENV).ok();
    let max_instance_count = std::env::var(MAX_INSTANCE_COUNT_ENV).ok();
    parse_max_concurrency(
        concurrency_val.as_deref(),
        wasmtime_instance_count.as_deref(),
        max_instance_count.as_deref(),
    )
}

pub struct RedisTrigger;

/// Redis trigger metadata.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TriggerMetadata {
    address: String,
}

/// Redis trigger configuration.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TriggerConfig {
    /// Component ID to invoke
    component: String,
    /// Channel to subscribe to
    channel: String,
    /// Optionally override address for trigger
    address: Option<String>,
}

impl<F: RuntimeFactors> Trigger<F> for RedisTrigger {
    const TYPE: &'static str = "redis";

    type CliArgs = NoCliArgs;

    type InstanceState = ();

    fn new(_cli_args: Self::CliArgs, _app: &App) -> anyhow::Result<Self> {
        Ok(Self)
    }

    async fn run(self, trigger_app: spin_trigger::TriggerApp<Self, F>) -> anyhow::Result<()> {
        let app_variables = trigger_app
            .configured_app()
            .app_state::<VariablesFactor>()
            .context("RedisTrigger depends on VariablesFactor")?;

        let app = trigger_app.app();
        let trigger_type = <Self as Trigger<F>>::TYPE;
        let metadata = app
            .get_trigger_metadata::<TriggerMetadata>(trigger_type)?
            .unwrap_or_default();
        let default_address_expr = &metadata.address;
        let default_address = app_variables
            .resolve_expression(default_address_expr.clone())
            .await
            .with_context(|| {
                format!("failed to resolve redis trigger default address {default_address_expr:?}")
            })?;

        // Maps <server address> -> <channel> -> <component IDs>
        let mut server_channel_components: HashMap<String, ChannelComponents> = HashMap::new();

        // Resolve trigger configs before starting any subscribers
        for (_, config) in app
            .trigger_configs::<TriggerConfig>(trigger_type)?
            .into_iter()
            .collect::<Vec<_>>()
        {
            let component_id = config.component;

            let address_expr = config.address.as_ref().unwrap_or(&default_address);
            let address = app_variables
                .resolve_expression(address_expr.clone())
                .await
                .with_context(|| {
                    format!(
                        "failed to resolve redis trigger address {address_expr:?} for component {component_id}"
                    )
                })?;

            let channel_expr = &config.channel;
            let channel = app_variables
                .resolve_expression(channel_expr.clone())
                .await
                .with_context(|| {
                    format!(
                        "failed to resolve redis trigger channel {channel_expr:?} for component {component_id}"
                    )
                })?;

            server_channel_components
                .entry(address)
                .or_default()
                .entry(channel)
                .or_default()
                .push(component_id);
        }

        // Start subscriber(s) sharing a single instance-concurrency budget so
        // concurrent bursts never exceed the Wasmtime pooling allocator limit.
        let trigger_app = Arc::new(trigger_app);
        let concurrency = max_concurrency();
        let semaphore = Arc::new(Semaphore::new(concurrency));
        let mut subscriber_tasks = Vec::new();
        for (address, channel_components) in server_channel_components {
            let subscriber = Subscriber::new(
                address,
                trigger_app.clone(),
                channel_components,
                concurrency,
                semaphore.clone(),
            )?;
            let task = tokio::spawn(subscriber.run_listener());
            subscriber_tasks.push(task);
        }

        // Wait for any task to complete
        let (res, _, _) = futures::future::select_all(subscriber_tasks).await;
        res?
    }
}

/// Maps <channel> -> <component IDs>
type ChannelComponents = HashMap<String, Vec<String>>;

/// Subscribes to channels from a single Redis server.
struct Subscriber<F: RuntimeFactors> {
    client: Client,
    trigger_app: Arc<TriggerApp<RedisTrigger, F>>,
    channel_components: ChannelComponents,
    handlers: HashMap<String, HandlerType>,
    concurrency: usize,
    semaphore: Arc<Semaphore>,
}

impl<F: RuntimeFactors> Subscriber<F> {
    fn new(
        address: String,
        trigger_app: Arc<TriggerApp<RedisTrigger, F>>,
        channel_components: ChannelComponents,
        concurrency: usize,
        semaphore: Arc<Semaphore>,
    ) -> anyhow::Result<Self> {
        let client = Client::open(address)?;
        let mut handlers = HashMap::new();
        for components in channel_components.values() {
            for component_id in components {
                if !handlers.contains_key(component_id) {
                    let pre = trigger_app.get_instance_pre(component_id)?;
                    let handler_type = HandlerType::from_instance_pre(pre).with_context(|| {
                        format!("failed to resolve Redis handler for component {component_id:?}")
                    })?;
                    handlers.insert(component_id.clone(), handler_type);
                }
            }
        }
        Ok(Self {
            client,
            trigger_app,
            channel_components,
            handlers,
            concurrency,
            semaphore,
        })
    }

    async fn run_listener(self) -> anyhow::Result<()> {
        let server_addr = self.client.get_connection_info().addr().to_string();

        tracing::info!("Connecting to Redis server at {server_addr}");
        let mut pubsub = self
            .client
            .get_async_pubsub()
            .await
            .with_context(|| format!("Redis trigger failed to connect to {server_addr}"))?;

        println!("Active Channels on {server_addr}:");

        // Subscribe to channels
        for (channel, components) in &self.channel_components {
            tracing::info!("Subscribing to {channel:?} on {server_addr}");
            pubsub.subscribe(channel).await.with_context(|| {
                format!("Redis trigger failed to subscribe to channel {channel:?} on {server_addr}")
            })?;
            println!("\t{server_addr}/{channel}: [{}]", components.join(","));
        }

        let concurrency = self.concurrency;
        let mut message_stream = pubsub.on_message();

        if concurrency == 1 {
            while let Some(msg) = message_stream.next().await {
                let _permit = self
                    .semaphore
                    .acquire()
                    .await
                    .expect("concurrency semaphore is never closed");
                if let Err(err) = self.handle_message(msg, 1).await {
                    tracing::error!("Error handling message from {server_addr}: {err}");
                }
            }
            return Err(anyhow::anyhow!("disconnected from {server_addr}"));
        }

        let subscriber = Arc::new(self);
        let mut in_flight = JoinSet::new();

        while let Some(msg) = message_stream.next().await {
            while in_flight.try_join_next().is_some() {}
            let needed = subscriber
                .channel_components
                .get(msg.get_channel_name())
                .map_or(1, |c| c.len().max(1))
                .min(concurrency);
            let permit = subscriber
                .semaphore
                .clone()
                .acquire_many_owned(needed as u32)
                .await
                .expect("concurrency semaphore is never closed");
            let subscriber = Arc::clone(&subscriber);
            let server_addr = server_addr.clone();
            in_flight.spawn(async move {
                let _permit = permit;
                if let Err(err) = subscriber.handle_message(msg, needed).await {
                    tracing::error!("Error handling message from {server_addr}: {err}");
                }
            });
        }

        while in_flight.join_next().await.is_some() {}
        Err(anyhow::anyhow!("disconnected from {server_addr}"))
    }

    #[instrument(name = "spin_trigger_redis.handle_message", skip_all, err(level = Level::INFO), fields(
        otel.name = format!("{} receive", msg.get_channel_name()),
        otel.kind = "consumer",
        messaging.operation = "receive",
        messaging.system = "redis"
    ))]
    async fn handle_message(&self, msg: Msg, max_parallel_components: usize) -> anyhow::Result<()> {
        let server_addr = self.client.get_connection_info().addr();
        let channel = msg.get_channel_name();
        tracing::trace!(%server_addr, %channel, "Received message");

        let Some(component_ids) = self.channel_components.get(channel) else {
            anyhow::bail!("message from unexpected channel {channel:?}");
        };

        let chunk_size = max_parallel_components.max(1);
        for chunk in component_ids.chunks(chunk_size) {
            let dispatch_futures = chunk.iter().map(|component_id| {
                tracing::trace!("Executing Redis component {component_id}");
                self.dispatch_handler(&msg, component_id)
                    .inspect_err(move |err| {
                        tracing::info!("Component {component_id} handler failed: {err}");
                    })
            });
            futures::future::join_all(dispatch_futures).await;
        }

        Ok(())
    }

    async fn dispatch_handler(&self, msg: &Msg, component_id: &str) -> anyhow::Result<()> {
        spin_telemetry::metrics::counter!(
            spin.request_count = 1,
            trigger_type = "redis",
            app_id = self.trigger_app.app().id().to_string(),
            component_id = component_id.to_string()
        );

        let handler_type = self.handlers.get(component_id).with_context(|| {
            format!("no pre-resolved Redis handler for component {component_id:?}")
        })?;

        let (instance, mut store) = self
            .trigger_app
            .prepare(component_id)?
            .instantiate(())
            .await?;

        match handler_type {
            HandlerType::V1(guest_indices) => {
                let guest = guest_indices.load(&mut store, &instance)?;

                let payload = msg.get_payload_bytes().to_vec();

                guest
                    .call_handle_message(&mut store, &payload)
                    .await?
                    .context("Redis handler returned an error")
            }
            HandlerType::V3(guest_indices) => {
                let guest = guest_indices.load(&mut store, &instance)?;

                let payload = msg.get_payload_bytes().to_vec();
                let res = std::pin::pin!(store.as_mut().run_concurrent(async |accessor| {
                    guest.call_handle_message(accessor, payload).await
                }))
                .await;

                res.map_err(|e| anyhow::anyhow!("{e}"))
                    .context("Redis handler returned an error (run_concurrent)")?
                    .map_err(|e| anyhow::anyhow!("{e}"))
                    .context("Redis handler returned an error")?
                    .context("Redis handler returned an error")
            }
        }
    }
}

/// The type of Redis handler export used by a component.
pub enum HandlerType /*<S: HandlerState>*/ {
    V1(v1::GuestIndices),
    V3(v3::GuestIndices),
}

impl HandlerType {
    /// Determine the handler type from the exports of a component.
    pub fn from_instance_pre<T: 'static>(
        pre: &spin_factors::wasmtime::component::InstancePre<T>, /*, handler_state: S*/
    ) -> anyhow::Result<Self> {
        let mut candidates = Vec::new();
        if let Ok(indices) = v1::GuestIndices::new(pre) {
            candidates.push(HandlerType::V1(indices));
        }
        if let Ok(indices) = v3::GuestIndices::new(pre) {
            candidates.push(HandlerType::V3(indices));
        }

        match candidates.len() {
            0 => anyhow::bail!("component does not export a Redis interface"),
            1 => Ok(candidates.pop().unwrap()),
            _ => anyhow::bail!("component exports multiple Redis interfaces"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_max_concurrency_defaults_and_overrides() {
        let default = default_max_concurrency();
        assert!((MIN_DEFAULT_CONCURRENCY..=MAX_DEFAULT_CONCURRENCY).contains(&default));
        assert_eq!(parse_max_concurrency(None, None, None), default);
        assert_eq!(parse_max_concurrency(Some("1"), None, None), 1);
        assert_eq!(parse_max_concurrency(Some(" 32 "), None, None), 32);
        assert_eq!(parse_max_concurrency(Some("0"), None, None), default);
        assert_eq!(parse_max_concurrency(Some("-4"), None, None), default);
        assert_eq!(
            parse_max_concurrency(Some("not-a-number"), None, None),
            default
        );
    }

    #[test]
    fn parse_max_concurrency_clamps_to_pool_instance_limits() {
        assert_eq!(parse_max_concurrency(Some("64"), None, Some("8")), 8);
        assert_eq!(parse_max_concurrency(Some("64"), Some("4"), Some("16")), 4);
        assert_eq!(parse_max_concurrency(None, Some("2"), None), 2);
        assert_eq!(parse_max_concurrency(Some("64"), Some("1"), None), 1);
        assert_eq!(parse_max_concurrency(Some("8"), Some("32"), Some("16")), 8);
    }
}
