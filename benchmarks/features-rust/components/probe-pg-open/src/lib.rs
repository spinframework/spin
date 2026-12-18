use http::Response;
use spin_sdk::http::{IntoResponse, Request};
use spin_sdk::http_service;
use spin_sdk::pg::Connection;

const PG_URL: &str = "postgres://bench:bench@127.0.0.1:55432/bench";

#[http_service]
async fn handle(_req: Request) -> impl IntoResponse {
    match Connection::open(PG_URL).await {
        Ok(_conn) => Response::builder()
            .status(200)
            .body("ok".to_string())
            .unwrap(),
        Err(e) => Response::builder()
            .status(500)
            .body(format!("pg open: {e}"))
            .unwrap(),
    }
}
