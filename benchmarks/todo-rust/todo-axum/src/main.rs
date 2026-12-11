use std::sync::Arc;

use axum::{
    Router,
    extract::State,
    http::{StatusCode, header},
    response::IntoResponse,
    routing::get,
};
use shared_todo::{APP_CSS, Todo, render_json, render_ssr_html, seed_todos};
use sqlx::{SqlitePool, sqlite::SqlitePoolOptions};

async fn ssr_index() -> impl IntoResponse {
    let todos = seed_todos();
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        render_ssr_html(&todos),
    )
}

async fn api_todos() -> impl IntoResponse {
    let todos = seed_todos();
    (
        [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
        render_json(&todos),
    )
}

async fn app_css() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (
                header::CACHE_CONTROL,
                "public, max-age=31536000, immutable",
            ),
        ],
        APP_CSS,
    )
}

async fn api_todos_db(State(pool): State<Arc<SqlitePool>>) -> impl IntoResponse {
    match sqlx::query_as::<_, (i64, String, i64, String)>(
        "SELECT id, title, completed, tag FROM todos ORDER BY id",
    )
    .fetch_all(pool.as_ref())
    .await
    {
        Ok(rows) => {
            let todos: Vec<Todo> = rows
                .into_iter()
                .map(|(id, title, completed, tag)| Todo {
                    id,
                    title,
                    completed: completed != 0,
                    tag,
                })
                .collect();
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
                render_json(&todos),
            )
                .into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let address = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:39200".into());
    let workers: usize = std::env::var("WORKERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()?;

    rt.block_on(async move {
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect("sqlite::memory:")
            .await?;
        sqlx::query("CREATE TABLE todos (id INTEGER PRIMARY KEY, title TEXT NOT NULL, completed INTEGER NOT NULL, tag TEXT NOT NULL)")
            .execute(&pool)
            .await?;
        for t in seed_todos() {
            sqlx::query("INSERT INTO todos (id, title, completed, tag) VALUES (?, ?, ?, ?)")
                .bind(t.id)
                .bind(&t.title)
                .bind(if t.completed { 1_i64 } else { 0_i64 })
                .bind(&t.tag)
                .execute(&pool)
                .await?;
        }

        let app = Router::new()
            .route("/", get(ssr_index))
            .route("/api/todos", get(api_todos))
            .route("/assets/app.css", get(app_css))
            .route("/api/todos/db", get(api_todos_db))
            .with_state(Arc::new(pool));

        let listener = tokio::net::TcpListener::bind(&address).await?;
        axum::serve(listener, app).await?;
        Ok(())
    })
}
