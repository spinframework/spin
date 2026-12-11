use ntex::web::{self, App, HttpResponse, HttpServer};
use shared_todo::{APP_CSS, Todo, render_json, render_ssr_html, seed_todos};
use sqlx::sqlite::SqlitePoolOptions;

#[ntex::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let address = std::env::args().nth(1).unwrap_or_else(|| "127.0.0.1:39200".into());
    let workers: usize = std::env::var("WORKERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4);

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

    HttpServer::new(move || {
        let pool = pool.clone();
        async move {
            App::new()
                .route("/", web::get().to(async || {
                    let todos = seed_todos();
                    HttpResponse::Ok()
                        .content_type("text/html; charset=utf-8")
                        .body(render_ssr_html(&todos))
                }))
                .route("/api/todos", web::get().to(async || {
                    let todos = seed_todos();
                    HttpResponse::Ok()
                        .content_type("application/json; charset=utf-8")
                        .body(render_json(&todos))
                }))
                .route("/assets/app.css", web::get().to(async || {
                    HttpResponse::Ok()
                        .content_type("text/css; charset=utf-8")
                        .header("cache-control", "public, max-age=31536000, immutable")
                        .body(APP_CSS)
                }))
                .route("/api/todos/db", web::get().to(async move || {
                    match sqlx::query_as::<_, (i64, String, i64, String)>(
                        "SELECT id, title, completed, tag FROM todos ORDER BY id"
                    )
                    .fetch_all(&pool)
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
                            HttpResponse::Ok()
                                .content_type("application/json; charset=utf-8")
                                .body(render_json(&todos))
                        }
                        Err(e) => HttpResponse::InternalServerError().body(e.to_string()),
                    }
                }))
        }
    })
    .workers(workers)
    .bind(address)?
    .run()
    .await?;
    Ok(())
}
