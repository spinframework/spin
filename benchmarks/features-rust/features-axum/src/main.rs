use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use redis::AsyncCommands;
use sqlx::mysql::MySqlPoolOptions;
use sqlx::postgres::PgPoolOptions;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{MySqlPool, PgPool, Row, SqlitePool};

struct AppState {
    app_name: String,
    region: String,
    tier: String,
    kv_pool: SqlitePool,
    sqlite_pool: SqlitePool,
    pg_pool: Option<PgPool>,
    mysql_pool: Option<MySqlPool>,
    redis_conn: Option<redis::aio::ConnectionManager>,
    http_client: reqwest::Client,
    upstream_url: String,
}

fn json_ok(body: String) -> impl IntoResponse {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        )],
        body,
    )
}

fn render_todos_json(rows: &[(i64, String, bool, String)]) -> String {
    let mut out = String::with_capacity(1024);
    out.push('[');
    for (i, (id, title, completed, tag)) in rows.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"id\":");
        out.push_str(&id.to_string());
        out.push_str(",\"title\":\"");
        out.push_str(title);
        out.push_str("\",\"completed\":");
        out.push_str(if *completed { "true" } else { "false" });
        out.push_str(",\"tag\":\"");
        out.push_str(tag);
        out.push_str("\"}");
    }
    out.push(']');
    out
}

async fn handle_variables(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    json_ok(format!(
        "{{\"app_name\":\"{}\",\"region\":\"{}\",\"tier\":\"{}\"}}",
        st.app_name, st.region, st.tier
    ))
}

async fn handle_kv(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    let val: Vec<u8> = sqlx::query_scalar(
        "SELECT value FROM spin_key_value WHERE store = 'default' AND key = 'bench:item'",
    )
    .fetch_one(&st.kv_pool)
    .await
    .unwrap_or_default();
    json_ok(String::from_utf8_lossy(&val).into_owned())
}

async fn handle_sqlite(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    let rows = sqlx::query("SELECT id, title, completed, tag FROM todos ORDER BY id")
        .fetch_all(&st.sqlite_pool)
        .await
        .unwrap_or_default();
    let todos: Vec<(i64, String, bool, String)> = rows
        .into_iter()
        .map(|r| {
            (
                r.get::<i64, _>(0),
                r.get::<String, _>(1),
                r.get::<i64, _>(2) != 0,
                r.get::<String, _>(3),
            )
        })
        .collect();
    json_ok(render_todos_json(&todos))
}

async fn handle_pg(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    let Some(pool) = &st.pg_pool else {
        return (StatusCode::SERVICE_UNAVAILABLE, "pg not configured".to_string()).into_response();
    };
    let rows = sqlx::query("SELECT id, title, completed, tag FROM todos ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap_or_default();
    let todos: Vec<(i64, String, bool, String)> = rows
        .into_iter()
        .map(|r| {
            (
                r.get::<i64, _>(0),
                r.get::<String, _>(1),
                r.get::<bool, _>(2),
                r.get::<String, _>(3),
            )
        })
        .collect();
    json_ok(render_todos_json(&todos)).into_response()
}

async fn handle_mysql(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    let Some(pool) = &st.mysql_pool else {
        return (StatusCode::SERVICE_UNAVAILABLE, "mysql not configured".to_string()).into_response();
    };
    let rows = sqlx::query("SELECT id, title, completed, tag FROM todos ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap_or_default();
    let todos: Vec<(i64, String, bool, String)> = rows
        .into_iter()
        .map(|r| {
            (
                r.get::<i64, _>(0),
                r.get::<String, _>(1),
                r.get::<i8, _>(2) != 0,
                r.get::<String, _>(3),
            )
        })
        .collect();
    json_ok(render_todos_json(&todos)).into_response()
}

async fn handle_redis(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    let Some(mut conn) = st.redis_conn.clone() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "redis not configured".to_string()).into_response();
    };
    let val: String = conn.get("bench:item").await.unwrap_or_default();
    json_ok(val).into_response()
}

async fn handle_outbound_http(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    let body = st
        .http_client
        .get(&st.upstream_url)
        .send()
        .await
        .expect("upstream send")
        .text()
        .await
        .expect("upstream body");
    json_ok(body)
}

async fn handle_ping() -> impl IntoResponse {
    json_ok("{\"ok\":true,\"service\":\"upstream\"}".to_string())
}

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
    let addr = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:39400".to_string());
    if std::env::args().nth(2).as_deref() == Some("--upstream") {
        let app = Router::new().route("/ping", get(handle_ping));
        let listener = tokio::net::TcpListener::bind(&addr).await.expect("bind upstream");
        eprintln!("upstream-axum listening on http://{addr}");
        axum::serve(listener, app).await.expect("serve upstream");
        return;
    }

    let sqlite_path = std::env::var("SQLITE_DB").unwrap_or_else(|_| "/tmp/feat_sqlite.db".into());
    let kv_path = std::env::var("KV_DB").unwrap_or_else(|_| "/tmp/feat_kv.db".into());
    let sqlite_opts = SqliteConnectOptions::new()
        .filename(&sqlite_path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal);
    let sqlite_pool = SqlitePoolOptions::new()
        .max_connections(16)
        .connect_with(sqlite_opts)
        .await
        .expect("sqlite pool");

    let kv_opts = SqliteConnectOptions::new()
        .filename(&kv_path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal);
    let kv_pool = SqlitePoolOptions::new()
        .max_connections(16)
        .connect_with(kv_opts)
        .await
        .expect("kv pool");

    let pg_pool = match std::env::var("PG_URL") {
        Ok(url) if !url.is_empty() => Some(
            PgPoolOptions::new()
                .max_connections(32)
                .connect(&url)
                .await
                .expect("pg pool"),
        ),
        _ => None,
    };

    let mysql_pool = match std::env::var("MYSQL_URL") {
        Ok(url) if !url.is_empty() => Some(
            MySqlPoolOptions::new()
                .max_connections(32)
                .connect(&url)
                .await
                .expect("mysql pool"),
        ),
        _ => None,
    };

    let redis_conn = match std::env::var("REDIS_URL") {
        Ok(url) if !url.is_empty() => {
            let client = redis::Client::open(url).expect("redis client");
            Some(client.get_connection_manager().await.expect("redis conn"))
        }
        _ => None,
    };

    let upstream_url = std::env::var("UPSTREAM_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:39409/ping".to_string());

    let state = Arc::new(AppState {
        app_name: "spin-feature-bench".to_string(),
        region: "ap-southeast-1".to_string(),
        tier: "production".to_string(),
        kv_pool,
        sqlite_pool,
        pg_pool,
        mysql_pool,
        redis_conn,
        http_client: reqwest::Client::builder()
            .pool_max_idle_per_host(64)
            .tcp_nodelay(true)
            .build()
            .expect("reqwest client"),
        upstream_url,
    });

    let app = Router::new()
        .route("/variables", get(handle_variables))
        .route("/kv", get(handle_kv))
        .route("/sqlite", get(handle_sqlite))
        .route("/pg", get(handle_pg))
        .route("/mysql", get(handle_mysql))
        .route("/redis", get(handle_redis))
        .route("/outbound-http", get(handle_outbound_http))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(&addr).await.expect("bind");
    eprintln!("features-axum listening on http://{addr}");
    axum::serve(listener, app).await.expect("serve");
}
