use http::Response;
use spin_sdk::http::{IntoResponse, Request};
use spin_sdk::http_service;

#[http_service]
async fn handle(_req: Request) -> impl IntoResponse {
    let app_name = spin_sdk::variables::get("app_name").await.unwrap_or_default();
    let region = spin_sdk::variables::get("region").await.unwrap_or_default();
    let tier = spin_sdk::variables::get("tier").await.unwrap_or_default();
    Response::builder()
        .status(200)
        .header("content-type", "application/json; charset=utf-8")
        .body(format!(
            "{{\"app_name\":\"{app_name}\",\"region\":\"{region}\",\"tier\":\"{tier}\"}}"
        ))
        .unwrap()
}
