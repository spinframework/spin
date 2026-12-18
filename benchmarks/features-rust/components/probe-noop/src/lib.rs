use http::Response;
use spin_sdk::http::{IntoResponse, Request};
use spin_sdk::http_service;

#[http_service]
async fn handle(_req: Request) -> impl IntoResponse {
    Response::builder()
        .status(200)
        .body("ok".to_string())
        .unwrap()
}
