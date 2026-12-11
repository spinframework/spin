use http::Response;
use shared_todo::{APP_CSS, render_json, render_ssr_html, seed_todos};
use spin_sdk::http::{IntoResponse, Request};
use spin_sdk::http_service;

#[http_service]
async fn handle_todo(req: Request) -> impl IntoResponse {
    let path = req.uri().path();
    match path {
        "/" => Response::builder()
            .status(200)
            .header("content-type", "text/html; charset=utf-8")
            .body(render_ssr_html(&seed_todos()))
            .unwrap(),
        "/api/todos" => Response::builder()
            .status(200)
            .header("content-type", "application/json; charset=utf-8")
            .body(render_json(&seed_todos()))
            .unwrap(),
        "/assets/app.css" => Response::builder()
            .status(200)
            .header("content-type", "text/css; charset=utf-8")
            .header("cache-control", "public, max-age=31536000, immutable")
            .body(APP_CSS.to_string())
            .unwrap(),
        _ => Response::builder()
            .status(404)
            .header("content-type", "text/plain; charset=utf-8")
            .body("Not Found".to_string())
            .unwrap(),
    }
}
