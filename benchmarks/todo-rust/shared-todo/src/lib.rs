use serde::{Deserialize, Serialize};
use std::fmt::Write as _;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Todo {
    pub id: i64,
    pub title: String,
    pub completed: bool,
    pub tag: String,
}

#[derive(Serialize)]
pub struct TodosPayload<'a> {
    pub total: usize,
    pub completed: usize,
    pub active: usize,
    pub todos: &'a [Todo],
}

pub fn seed_todos() -> Vec<Todo> {
    vec![
        Todo { id: 1, title: "Build share-nothing per-core HTTP/1.1 engine".into(), completed: true, tag: "runtime".into() },
        Todo { id: 2, title: "Add warm Wasmtime pooling allocator + AOT .cwasm cache".into(), completed: true, tag: "wasmtime".into() },
        Todo { id: 3, title: "Accelerate Mailbox v2 zero-copy framing".into(), completed: true, tag: "mailbox".into() },
        Todo { id: 4, title: "Optimize standard WASIp2 header buffer reuse & SIMD parsing".into(), completed: true, tag: "wasip2".into() },
        Todo { id: 5, title: "Batch persistent WASIp3 run_concurrent actor loop".into(), completed: true, tag: "wasip3".into() },
        Todo { id: 6, title: "Add per-instance ChaCha20 WorkerRng CSPRNG".into(), completed: true, tag: "perf".into() },
        Todo { id: 7, title: "Implement lean:crypto/v1 host-accelerated SHA256/HMAC/AES".into(), completed: true, tag: "crypto".into() },
        Todo { id: 8, title: "Support HTTP/2 (h2/h2c), bounded SSE streaming, and gzip".into(), completed: true, tag: "http2".into() },
        Todo { id: 9, title: "Run 4-vCPU pinned apples-to-apples Rust Todo benchmark".into(), completed: false, tag: "bench".into() },
        Todo { id: 10, title: "Evaluate fast-path SQLite support in spin-fast-http".into(), completed: false, tag: "sqlite".into() },
        Todo { id: 11, title: "Validate SpinKube containerd-shim-spin deployment".into(), completed: false, tag: "k8s".into() },
        Todo { id: 12, title: "Publish benchmark results comparing Stock Spin, Fork & Axum".into(), completed: false, tag: "release".into() },
    ]
}

pub fn render_json(todos: &[Todo]) -> String {
    let completed = todos.iter().filter(|t| t.completed).count();
    let payload = TodosPayload {
        total: todos.len(),
        completed,
        active: todos.len() - completed,
        todos,
    };
    serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into())
}

pub fn render_ssr_html(todos: &[Todo]) -> String {
    let total = todos.len();
    let completed = todos.iter().filter(|t| t.completed).count();
    let active = total - completed;
    let pct = if total > 0 { (completed * 100) / total } else { 0 };

    let mut out = String::with_capacity(8192);
    out.push_str("<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">");
    out.push_str("<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">");
    out.push_str("<title>Spin Blazingly-Fast — Rust Todo Benchmark</title>");
    out.push_str("<link rel=\"stylesheet\" href=\"/assets/app.css\">");
    out.push_str("</head><body><div class=\"shell\">");
    out.push_str("<header class=\"topbar\"><div class=\"brand\"><span class=\"logo\">sp</span>");
    out.push_str("<strong>Spin Todo Benchmark</strong><span class=\"pill\">Rust SSR · JSON · Assets · SQLite</span></div>");
    out.push_str("<nav class=\"nav\"><a href=\"/\">SSR Page</a><a href=\"/api/todos\">JSON API</a>");
    out.push_str("<a href=\"/assets/app.css\">CSS Asset</a><a href=\"/api/todos/db\">SQLite DB</a></nav></header>");
    out.push_str("<main class=\"main\"><section class=\"hero\">");
    out.push_str("<h1>Uniform Rust Todo App</h1>");
    out.push_str("<p class=\"sub\">Identical Rust HTML SSR, JSON, Static Asset, and SQLite routes across Native Axum, Stock Spin, and Spin Blazingly-Fast (Mailbox v2, WASIp2, WASIp3).</p>");
    let _ = write!(
        out,
        "<div class=\"stats\"><div class=\"stat\"><span class=\"k\">Total</span><strong>{total}</strong></div>\
         <div class=\"stat\"><span class=\"k\">Completed</span><strong class=\"ok\">{completed}</strong></div>\
         <div class=\"stat\"><span class=\"k\">Remaining</span><strong class=\"warn\">{active}</strong></div>\
         <div class=\"stat\"><span class=\"k\">Progress</span><strong>{pct}%</strong></div></div>"
    );
    out.push_str("<div class=\"bar\"><div class=\"bar-fill\" style=\"width:");
    let _ = write!(out, "{pct}%\"></div></div></section><section class=\"list\">");

    for t in todos {
        let cls = if t.completed { "item done" } else { "item" };
        let mark = if t.completed { "&#10003;" } else { "" };
        let _ = write!(
            out,
            "<article class=\"{cls}\" data-id=\"{id}\"><span class=\"check\">{mark}</span>\
             <div class=\"meta\"><span class=\"title\">{title}</span>\
             <span class=\"tag\">#{tag}</span></div><span class=\"id\">#{id:02}</span></article>",
            id = t.id,
            title = escape_html(&t.title),
            tag = escape_html(&t.tag),
        );
    }

    out.push_str("</section></main><footer class=\"foot\">");
    out.push_str("<span>4 server vCPUs vs 4 load-gen vCPUs · 100% Rust</span>");
    out.push_str("</footer></div></body></html>");
    out
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

pub const APP_CSS: &str = r#"/* Spin Blazingly-Fast Uniform Todo Benchmark Stylesheet */
:root {
  --bg: #07080a;
  --surface: #101217;
  --surface-2: #161922;
  --border: rgba(255, 255, 255, 0.09);
  --text: #f4f6fa;
  --muted: #98a2b3;
  --accent: #10b981;
  --warn: #f59e0b;
  --mono: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  --sans: ui-sans-serif, system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
}
* { box-sizing: border-box; margin: 0; padding: 0; }
html, body { background: var(--bg); color: var(--text); font-family: var(--sans); line-height: 1.5; min-height: 100vh; }
body {
  background-image:
    radial-gradient(circle at 15% 10%, rgba(16, 185, 129, 0.12), transparent 40%),
    linear-gradient(to right, rgba(255,255,255,0.03) 1px, transparent 1px),
    linear-gradient(to bottom, rgba(255,255,255,0.03) 1px, transparent 1px);
  background-size: 100% 100%, 36px 36px, 36px 36px;
}
.shell { max-width: 960px; margin: 0 auto; padding: 24px 20px 64px; }
.topbar {
  display: flex; align-items: center; justify-content: space-between; gap: 16px;
  padding: 14px 18px; border: 1px solid var(--border); border-radius: 14px;
  background: rgba(16, 18, 23, 0.88); backdrop-filter: blur(12px);
}
.brand { display: flex; align-items: center; gap: 10px; }
.logo {
  width: 30px; height: 30px; border-radius: 8px; display: grid; place-items: center;
  background: var(--text); color: var(--bg); font-family: var(--mono); font-weight: 800; font-size: 13px;
}
.pill {
  font-family: var(--mono); font-size: 11px; color: var(--accent);
  border: 1px solid rgba(16, 185, 129, 0.35); background: rgba(16, 185, 129, 0.08);
  padding: 2px 8px; border-radius: 999px;
}
.nav { display: flex; gap: 14px; font-size: 13px; }
.nav a { color: var(--muted); text-decoration: none; transition: color 0.15s; }
.nav a:hover { color: var(--text); }
.main { margin-top: 28px; display: grid; gap: 22px; }
.hero {
  padding: 24px; border-radius: 16px; border: 1px solid var(--border);
  background: var(--surface);
}
.hero h1 { font-size: 28px; letter-spacing: -0.02em; margin-bottom: 8px; }
.sub { color: var(--muted); font-size: 14px; max-width: 72ch; }
.stats {
  display: grid; grid-template-columns: repeat(4, minmax(0, 1fr)); gap: 12px;
  margin-top: 20px;
}
.stat {
  padding: 14px 16px; border-radius: 12px; border: 1px solid var(--border);
  background: var(--surface-2); display: flex; flex-direction: column; gap: 4px;
}
.stat .k { font-size: 11px; text-transform: uppercase; letter-spacing: 0.08em; color: var(--muted); font-family: var(--mono); }
.stat strong { font-size: 24px; font-family: var(--mono); }
.stat strong.ok { color: var(--accent); }
.stat strong.warn { color: var(--warn); }
.bar { height: 8px; border-radius: 999px; background: rgba(255,255,255,0.08); margin-top: 16px; overflow: hidden; }
.bar-fill { height: 100%; background: linear-gradient(90deg, #10b981, #34d399); border-radius: 999px; }
.list { display: grid; gap: 10px; }
.item {
  display: flex; align-items: center; gap: 14px; padding: 14px 16px;
  border-radius: 12px; border: 1px solid var(--border); background: var(--surface);
}
.item.done { opacity: 0.78; }
.item.done .title { text-decoration: line-through; color: var(--muted); }
.check {
  width: 22px; height: 22px; border-radius: 6px; border: 1px solid var(--border);
  display: grid; place-items: center; font-size: 13px; color: var(--bg); flex-shrink: 0;
}
.item.done .check { background: var(--accent); border-color: var(--accent); }
.meta { display: flex; align-items: center; gap: 10px; flex: 1; flex-wrap: wrap; }
.title { font-size: 15px; font-weight: 500; }
.tag {
  font-family: var(--mono); font-size: 11px; color: var(--muted);
  border: 1px solid var(--border); border-radius: 6px; padding: 2px 7px;
}
.id { font-family: var(--mono); font-size: 12px; color: var(--muted); }
.foot {
  margin-top: 28px; text-align: center; font-family: var(--mono); font-size: 12px; color: var(--muted);
}
@media (max-width: 640px) {
  .topbar { flex-direction: column; align-items: flex-start; }
  .stats { grid-template-columns: repeat(2, minmax(0, 1fr)); }
}
"#;
