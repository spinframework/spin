# Uniform Rust Todo Benchmark Suite

Apples-to-apples Rust benchmark comparing **Native Rust (`axum` + `sqlx`)**, **Stock Spin** (`SPIN_DISABLE_FAST_HTTP=1`), and **this Spin fork (`spin-fast-http`)** across four realistic routes serving byte-for-byte identical responses from a single shared crate (`shared-todo`):

| Route | Content | Response size |
|---|---|---:|
| `GET /` | Full SSR HTML Todo page | 4,302 B |
| `GET /api/todos` | JSON API (`application/json`) | 1,289 B |
| `GET /assets/app.css` | Static CSS asset with cache headers | 4,103 B |
| `GET /api/todos/db` | SQLite query (`SELECT ... ORDER BY id`) -> JSON | 1,289 B |

## Quickstart

Prerequisites: Rust (`wasm32-wasip2` target) and [`oha`](https://github.com/hatoo/oha).

```bash
rustup target add wasm32-wasip2
cargo install oha

# Build Spin + all benchmark apps and run 4-vCPU pinned benchmarks
./benchmarks/todo-rust/run.sh
```

Environment overrides:
- `SERVER_CPUS` (default `0-3`), `LOAD_CPUS` (default `4-7`)
- `DURATION` (default `5s`), `CONNS` (default `64`)
- `SPIN_BIN` (default `../../target/release/spin`)
