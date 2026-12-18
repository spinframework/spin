use http::Response;
use spin_sdk::http::{IntoResponse, Request};
use spin_sdk::http_service;
use spin_sdk::mysql::Connection;

const MYSQL_URL: &str = "mysql://bench:bench@127.0.0.1:53306/bench?reset_connection=false";

#[http_service]
async fn handle(_req: Request) -> impl IntoResponse {
    match Connection::open(MYSQL_URL).await {
        Ok(_conn) => Response::builder()
            .status(200)
            .body("ok".to_string())
            .unwrap(),
        Err(e) => Response::builder()
            .status(500)
            .body(format!("mysql open: {e}"))
            .unwrap(),
    }
}
