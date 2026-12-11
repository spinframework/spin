use http::Response;
use spin_sdk::http::{IntoResponse, Request};
use spin_sdk::http_service;
use spin_sdk::redis::Connection;

const REDIS_URL: &str = "redis://127.0.0.1:56379";

#[http_service]
async fn handle(_req: Request) -> impl IntoResponse {
    let conn = match Connection::open(REDIS_URL).await {
        Ok(c) => c,
        Err(e) => {
            return Response::builder()
                .status(500)
                .body(format!("redis open: {e}"))
                .unwrap();
        }
    };
    let val = match conn.get("bench:item").await {
        Ok(Some(v)) => v,
        Ok(None) => b"{}".to_vec(),
        Err(e) => {
            return Response::builder()
                .status(500)
                .body(format!("redis get: {e}"))
                .unwrap();
        }
    };
    Response::builder()
        .status(200)
        .header("content-type", "application/json; charset=utf-8")
        .body(String::from_utf8_lossy(&val).into_owned())
        .unwrap()
}
