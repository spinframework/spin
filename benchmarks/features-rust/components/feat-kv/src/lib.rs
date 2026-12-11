use http::Response;
use spin_sdk::http::{IntoResponse, Request};
use spin_sdk::http_service;
use spin_sdk::key_value::Store;

const SEED_VALUE: &[u8] =
    b"{\"id\":1,\"title\":\"Spin Key-Value Benchmark Item\",\"tier\":\"fast\",\"ok\":true}";

#[http_service]
async fn handle(_req: Request) -> impl IntoResponse {
    let store = match Store::open_default().await {
        Ok(s) => s,
        Err(e) => {
            return Response::builder()
                .status(500)
                .body(format!("kv open: {e}"))
                .unwrap();
        }
    };
    let val = match store.get("bench:item").await {
        Ok(Some(v)) => v,
        Ok(None) => {
            let _ = store.set("bench:item", SEED_VALUE).await;
            SEED_VALUE.to_vec()
        }
        Err(e) => {
            return Response::builder()
                .status(500)
                .body(format!("kv get: {e}"))
                .unwrap();
        }
    };
    Response::builder()
        .status(200)
        .header("content-type", "application/json; charset=utf-8")
        .body(String::from_utf8_lossy(&val).into_owned())
        .unwrap()
}
