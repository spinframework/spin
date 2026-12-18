use http::Response;
use spin_sdk::http::{IntoResponse, Request};
use spin_sdk::http_service;

#[http_service]
async fn handle(_req: Request) -> impl IntoResponse {
    let app_name = spin_sdk::variables::get("app_name")
        .await
        .unwrap_or_default();
    Response::builder().status(200).body(app_name).unwrap()
}
