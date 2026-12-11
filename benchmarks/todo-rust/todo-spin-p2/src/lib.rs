use shared_todo::{APP_CSS, render_json, render_ssr_html, seed_todos};
use wasi::exports::wasi::http::incoming_handler::Guest;
use wasi::http::types::{
    Fields, IncomingRequest, OutgoingBody, OutgoingResponse, ResponseOutparam,
};

struct TodoP2;

impl Guest for TodoP2 {
    fn handle(req: IncomingRequest, outparam: ResponseOutparam) {
        let path = req.path_with_query().unwrap_or_default();
        let path = path.split('?').next().unwrap_or("/");
        let (status, ct, extra, body): (u16, &str, Option<(&str, &str)>, Vec<u8>) = match path {
            "/" => (200, "text/html; charset=utf-8", None, render_ssr_html(&seed_todos()).into_bytes()),
            "/api/todos" => (200, "application/json; charset=utf-8", None, render_json(&seed_todos()).into_bytes()),
            "/assets/app.css" => (
                200,
                "text/css; charset=utf-8",
                Some(("cache-control", "public, max-age=31536000, immutable")),
                APP_CSS.as_bytes().to_vec(),
            ),
            _ => (404, "text/plain; charset=utf-8", None, b"Not Found".to_vec()),
        };

        let hdrs = Fields::new();
        let _ = hdrs.append(&"content-type".to_string(), &ct.as_bytes().to_vec());
        if let Some((k, v)) = extra {
            let _ = hdrs.append(&k.to_string(), &v.as_bytes().to_vec());
        }
        let resp = OutgoingResponse::new(hdrs);
        let _ = resp.set_status_code(status);
        let out_body = resp.body().unwrap();
        ResponseOutparam::set(outparam, Ok(resp));
        {
            let stream = out_body.write().unwrap();
            let mut offset = 0;
            while offset < body.len() {
                let end = (offset + 4096).min(body.len());
                let _ = stream.blocking_write_and_flush(&body[offset..end]);
                offset = end;
            }
        }
        let _ = OutgoingBody::finish(out_body, None);
    }
}

wasi::http::proxy::export!(TodoP2 with_types_in wasi);
