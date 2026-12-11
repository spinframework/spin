use http::Response;
use spin_sdk::http::{IntoResponse, Request};
use spin_sdk::http_service;
use spin_sdk::pg::Connection;

const PG_URL: &str = "postgres://bench:bench@127.0.0.1:55432/bench";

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
    let conn = match Connection::open(PG_URL).await {
        Ok(c) => c,
        Err(e) => {
            return Response::builder()
                .status(500)
                .body(format!("pg open: {e}"))
                .unwrap();
        }
    };
    let mut qr = match conn
        .query("SELECT id, title, completed, tag FROM todos ORDER BY id", [])
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return Response::builder()
                .status(500)
                .body(format!("pg query: {e}"))
                .unwrap();
        }
    };
    let mut todos = Vec::with_capacity(16);
    while let Some(row) = qr.next().await {
        let id = row.get::<i64>("id").unwrap_or(0);
        let title = row.get::<String>("title").unwrap_or_default();
        let completed = row.get::<bool>("completed").unwrap_or(false);
        let tag = row.get::<String>("tag").unwrap_or_default();
        todos.push((id, title, completed, tag));
    }
    if let Err(e) = qr.result().await {
        return Response::builder()
            .status(500)
            .body(format!("pg result: {e}"))
            .unwrap();
    }
    Response::builder()
        .status(200)
        .header("content-type", "application/json; charset=utf-8")
        .body(render_todos_json(&todos))
        .unwrap()
}
