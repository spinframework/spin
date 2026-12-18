use http::Response;
use spin_sdk::http::{IntoResponse, Request};
use spin_sdk::http_service;
use spin_sdk::sqlite::Connection;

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

#[http_service]
async fn handle(_req: Request) -> impl IntoResponse {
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
    let todos: Vec<(i64, String, bool, String)> = rows
        .iter()
        .map(|row| {
            (
                row.get::<i64>(0).unwrap_or(0),
                row.get::<&str>(1).unwrap_or("").to_string(),
                row.get::<i64>(2).unwrap_or(0) != 0,
                row.get::<&str>(3).unwrap_or("").to_string(),
            )
        })
        .collect();
    Response::builder()
        .status(200)
        .header("content-type", "application/json; charset=utf-8")
        .body(render_todos_json(&todos))
        .unwrap()
}
