use http::Response;
use shared_todo::{Todo, render_json};
use spin_sdk::http::{IntoResponse, Request};
use spin_sdk::http_service;
use spin_sdk::sqlite::Connection;

#[http_service]
async fn handle_db(_req: Request) -> impl IntoResponse {
    let conn = match Connection::open_default().await {
        Ok(c) => c,
        Err(e) => {
            return Response::builder()
                .status(500)
                .body(format!("sqlite open: {e}"))
                .unwrap();
        }
    };
    let qr = match conn
        .execute("SELECT id, title, completed, tag FROM todos ORDER BY id", [])
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return Response::builder()
                .status(500)
                .body(format!("sqlite exec: {e}"))
                .unwrap();
        }
    };
    let rows = match qr.collect().await {
        Ok(r) => r,
        Err(e) => {
            return Response::builder()
                .status(500)
                .body(format!("sqlite collect: {e}"))
                .unwrap();
        }
    };
    let todos: Vec<Todo> = rows
        .iter()
        .map(|row| Todo {
            id: row.get::<i64>(0).unwrap_or(0),
            title: row.get::<&str>(1).unwrap_or("").to_string(),
            completed: row.get::<i64>(2).unwrap_or(0) != 0,
            tag: row.get::<&str>(3).unwrap_or("").to_string(),
        })
        .collect();
    Response::builder()
        .status(200)
        .header("content-type", "application/json; charset=utf-8")
        .body(render_json(&todos))
        .unwrap()
}
