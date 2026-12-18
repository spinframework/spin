use http::{Request as HttpRequest, Response};
use spin_sdk::http::{IntoResponse, Request, body::IncomingBodyExt};
use spin_sdk::http_service;

const UPSTREAM_URL: &str = "http://127.0.0.1:62109/ping";

#[http_service]
async fn handle(_req: Request) -> impl IntoResponse {
    let out_req = HttpRequest::get(UPSTREAM_URL).body(String::new()).unwrap();
    let resp = match spin_sdk::http::send(out_req).await {
        Ok(r) => r,
        Err(e) => {
            return Response::builder()
                .status(500)
                .body(format!("outbound http: {e}"))
                .unwrap();
        }
    };
    let bytes = match resp.into_body().bytes().await {
        Ok(b) => b,
        Err(e) => {
            return Response::builder()
                .status(500)
                .body(format!("outbound body: {e}"))
                .unwrap();
        }
    };
    Response::builder()
        .status(200)
        .header("content-type", "application/json; charset=utf-8")
        .body(String::from_utf8_lossy(&bytes).into_owned())
        .unwrap()
}
