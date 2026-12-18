use futures_util::StreamExt as _;
use redis::AsyncCommands as _;
use std::sync::Arc;
use tokio::sync::Semaphore;

fn main() {
    let workers: usize = std::env::var("WORKERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()
        .expect("tokio runtime");
    rt.block_on(async_main());
}

async fn async_main() {
    let redis_url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:56379".into());
    let client = redis::Client::open(redis_url).expect("redis client");
    let conn = client
        .get_multiplexed_async_connection()
        .await
        .expect("redis command connection");
    let pubsub_conn = client
        .get_async_pubsub()
        .await
        .expect("redis pubsub connection");
    let mut pubsub = pubsub_conn;
    pubsub.subscribe("bench:trigger").await.expect("subscribe");
    let max_concurrency = std::env::var("NATIVE_REDIS_MAX_CONCURRENCY")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(64);
    let semaphore = Arc::new(Semaphore::new(max_concurrency));
    let mut messages = pubsub.into_on_message();
    while let Some(_msg) = messages.next().await {
        let permit = semaphore
            .clone()
            .acquire_owned()
            .await
            .expect("semaphore open");
        let mut conn = conn.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _: redis::RedisResult<usize> = conn.incr("bench:redis_trigger_count", 1).await;
        });
    }
}
