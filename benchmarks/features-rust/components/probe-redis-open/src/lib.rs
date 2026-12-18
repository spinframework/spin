use http::Response;
use spin_sdk::http::{IntoResponse, Request};
use spin_sdk::http_service;
use spin_sdk::redis::Connection;

const REDIS_URL: &str = "redis://127.0.0.1:56379";

#[http_service]
async fn handle(_req: Request) -> impl IntoResponse {
    match Connection::open(REDIS_URL).await {
        Ok(_conn) => Response::builder()
            .status(200)
            .body("ok".to_string())
            .unwrap(),
        Err(e) => Response::builder()
            .status(500)
            .body(format!("redis open: {e}"))
            .unwrap(),
    }
}
