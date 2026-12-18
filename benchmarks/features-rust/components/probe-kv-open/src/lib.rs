use http::Response;
use spin_sdk::http::{IntoResponse, Request};
use spin_sdk::http_service;
use spin_sdk::key_value::Store;

#[http_service]
async fn handle(_req: Request) -> impl IntoResponse {
    match Store::open_default().await {
        Ok(_store) => Response::builder()
            .status(200)
            .body("ok".to_string())
            .unwrap(),
        Err(e) => Response::builder()
            .status(500)
            .body(format!("kv open: {e}"))
            .unwrap(),
    }
}
