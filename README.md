<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="./docs/static/image/logo-dark.png">
    <img alt="spin logo" src="./docs/static/image/logo.png" width="300" height="128">
  </picture>
  <p>Spin is a framework for building, deploying, and running fast, secure, and composable cloud microservices with WebAssembly.</p>
      <a href="https://github.com/spinframework/spin/actions/workflows/build.yml"><img src="https://github.com/spinframework/spin/actions/workflows/build.yml/badge.svg" alt="build status" /></a>
      <a href="https://cloud-native.slack.com/archives/C089NJ9G1V0"><img alt="Slack" src="https://img.shields.io/badge/slack-spin-green.svg?logo=slack"></a>
      <a href="https://www.bestpractices.dev/projects/10373"><img src="https://www.bestpractices.dev/projects/10373/badge"></a>
</div>

## What is Spin?

Spin is an open source framework for building and running fast, secure, and
composable cloud microservices with WebAssembly. It aims to be the easiest way
to get started with WebAssembly microservices, and takes advantage of the latest
developments in the
[WebAssembly component model](https://github.com/WebAssembly/component-model)
and [Wasmtime](https://wasmtime.dev/) runtime.

Spin offers a simple CLI that helps you create, distribute, and execute
applications, and in the next sections we will learn more about Spin
applications and how to get started.

## Benchmarks

This fork includes `spin-fast-http`, a share-nothing per-core `SO_REUSEPORT` HTTP engine with warm Wasmtime pooling, AOT `.cwasm` caching, Mailbox v2, standard WASIp2/WASIp3, `lean:crypto/v1`, HTTP/2 (`h2`/`h2c`), gzip compression, SSE streaming, fast-path Variables, Key-Value (WAL + pooled readers), SQLite (WAL + pooled `rusqlite`), PostgreSQL, MySQL (per-DSN `mysql_async::Pool`), Outbound Redis (shared `MultiplexedConnection`), Outbound HTTP, and concurrent Redis trigger dispatch. The `spin.toml` manifest, the Spin SDKs and the SpinKube deployment model are unchanged, and `SPIN_DISABLE_FAST_HTTP=1` falls back to Stock Spin. [FORK.md](./FORK.md) maps every change, lists where behaviour differs from Stock Spin, and documents each switch.

All results below were measured on an 8-vCPU Linux host with **4 dedicated server vCPUs (`taskset -c 0-3`)** and **4 separate load-generator vCPUs (`taskset -c 4-7`)**, `oha -z 5s -c 64`, 100% HTTP 200.

### 1. Uniform Rust Todo App ([`benchmarks/todo-rust/`](./benchmarks/todo-rust/))

Every runtime serves identical responses from the same `shared-todo` crate (`axum` + `sqlx` native baseline). Run `./benchmarks/todo-rust/run.sh` to reproduce.

| Route | Native Rust (`axum`) | Stock Spin | **Fast Spin (Mailbox v2)** | **Fast Spin (WASIp2)** | **Fast Spin (WASIp3)** |
|---|---:|---:|---:|---:|---:|
| **`GET /`** *(SSR HTML, 4.3 KB)* | 240.6k req/s | 1.6k–34.2k | **256.6k req/s** *(**1.07x Axum**)* | **246.8k req/s** *(**1.03x Axum**)* | **90.5k req/s** *(2.6x Stock)* |
| **`GET /api/todos`** *(JSON, 1.3 KB)* | 283.7k req/s | 16.8k–33.4k | **418.0k req/s** *(**1.47x Axum**)* | **315.6k req/s** *(**1.11x Axum**)* | **97.2k req/s** *(2.9x Stock)* |
| **`GET /assets/app.css`** *(CSS, 4.1 KB)* | 319.8k req/s | 1.6k–34.5k | **394.9k req/s** *(**1.23x Axum**)* | **364.5k req/s** *(**1.14x Axum**)* | **102.7k req/s** *(3.0x Stock)* |
| **`GET /api/todos/db`** *(SQLite, 1.3 KB)* | 21.0k req/s | 1.7k req/s | **15.8k req/s** *(9.3x Stock)* | **17.3k req/s** *(10.3x Stock)* | **19.0k req/s** *(**11.3x Stock**)* |

### 2. Real-World Full Apps (`GET /`, Native `axum` Baseline)

| App & ABI | Native Rust (`axum`) | Stock Spin | **Fast Spin** | vs Stock Spin | vs Native `axum` |
|---|---:|---:|---:|---:|---:|
| **Leptos SSR — Mailbox v2** | 27.1k req/s | 1.5k req/s | **50.2k req/s** *(51.9k peak)* | **33.2x** | **1.85x faster** |
| **Leptos SSR — WASIp3** | 27.1k req/s | 16.1k req/s | **29.4k req/s** *(32.2k peak)* | **1.83x** | **1.08x faster** |
| **Leptos SSR — WASIp2** | 27.1k req/s | 5.6k req/s | **26.8k req/s** *(27.3k peak)* | **4.77x** | 0.99x *(parity)* |
| **Laravel-WASI Inertia SSR — WASIp2** *(8.5 KB)* | 42.6k req/s | 1.42k req/s | **35.0k req/s** | **24.7x** | 0.82x |
| **Laravel-WASI Inertia SSR — WASIp3** *(8.5 KB)* | 42.6k req/s | 9.6k req/s | **18.7k req/s** | **1.95x** | 0.44x |

### 3. Spin Features: Before vs After ([`benchmarks/features-rust/`](./benchmarks/features-rust/))

Same 4vCPU vs 4vCPU harness (`oha -z 5s -c 64`, 100% HTTP 200; Redis trigger: 10,000 pipelined `PUBLISH` messages). Run `./benchmarks/features-rust/run.sh` to reproduce.

| Spin Feature | Native Rust (`axum`) | Stock Spin | Before (Unoptimized) | **After (Optimized)** | Speedup vs Before |
|---|---:|---:|---:|---:|---:|
| **Variables** (`GET /variables`) | 303.2k req/s | 10.9k req/s | 12.5k req/s *(fallback)* | **75.2k req/s** *(fast WASIp3)* | **6.0x** |
| **Key-Value** (`GET /kv`) | 78.9k req/s | 11.7k req/s | 10.8k req/s *(fallback)* | **59.5k req/s** *(inline WAL readers)* | **5.5x** |
| **SQLite** (`GET /sqlite`) | 41.8k req/s | 1.7k req/s | 14.6k req/s *(fast WASIp3)* | **27.3k req/s** *(inline WAL + buffered)* | **1.87x** *(16.8x Stock)* |
| **PostgreSQL** (`GET /pg`) | 23.9k req/s | 1.85k req/s | 1.92k req/s *(fallback)* | **13.5k req/s** *(`prepare_cached` + pool)* | **7.0x** |
| **MySQL** (`GET /mysql`) | 25.7k req/s | 35 req/s | 244 req/s *(no pooling)* | **12.5k req/s** *(tuned pool + buffered)* | **51.3x** |
| **Outbound Redis** (`GET /redis`) | 122.2k req/s | 1.58k req/s | 1.66k req/s *(no pooling)* | **35.3k req/s** *(zero-alloc mux cache)* | **21.3x** |
| **Outbound HTTP** (`GET /outbound-http`) | 96.7k req/s | 1.70k req/s | 1.70k req/s *(fallback)* | **31.4k req/s** *(per-worker `HttpClients`)* | **18.5x** |
| **Redis Trigger** (`bench:trigger`, 10k msgs) | — | 3.42k msg/s | 3.42k msg/s *(serial)* | **21.1k msg/s** *(cached + concurrent)* | **6.18x** |

### Runtime behavior and settings

Fast WASIp3 HTTP actors handle up to 1,024 requests before recycling. Fast WASIp2, Mailbox and the standard HTTP executor default to 128. Use `--max-instance-reuse-count` to override these limits. Guest linear memory and globals persist between calls on a reused instance.

WASIp3 Redis actors handle up to `SPIN_REDIS_MAX_INSTANCE_REUSE_COUNT` messages (default 128). Set it to `1` for a fresh instance per message. All subscribers share the Wasmtime store budget and an idle cache capped by `SPIN_REDIS_MAX_IDLE_ACTORS` (default 64). After a successful return, Spin drives pending guest tasks in the message's consumer span before caching the actor. `SPIN_REDIS_ACTOR_IDLE_TIMEOUT_SECS` (default 60) limits this drain; a timeout logs an error and retires the actor. Once idle, actors expire after the same interval or sooner if another component needs the slot.

PostgreSQL uses safe `deadpool_postgres::RecyclingMethod::Clean` connection recycling by default. Operators can explicitly opt into lower-latency unchecked reuse with `SPIN_OUTBOUND_PG_FAST_RECYCLING=1`. MySQL keeps `mysql_async`'s reset-on-checkout behavior by default; a datasource URL may explicitly opt out with `reset_connection=false`.

## Getting started

See the [Install Spin](https://spinframework.dev/install) page of the [Spin documentation](https://spinframework.dev) for a detailed
guide on installing and configuring Spin, but in short run the following commands:
```bash
curl -fsSL https://spinframework.dev/downloads/install.sh | bash
sudo mv ./spin /usr/local/bin/spin
```

Alternatively, you could [build Spin from source](https://spinframework.dev/contributing-spin).

To get started writing apps, follow the [quickstart guide](https://spinframework.dev/quickstart/),
and then follow the
[Rust](https://spinframework.dev/rust-components/), [JavaScript](https://spinframework.dev/javascript-components), [Python](https://spinframework.dev/python-components), or [Go](https://spinframework.dev/go-components/)
language guides, and the [guide on writing Spin applications](https://spinframework.dev/writing-apps/).

## Language support

WebAssembly is a language-agnostic runtime: you can build WebAssembly components from a variety of source languages. Spin SDKs are available for several languages, including:

* JavaScript: https://github.com/spinframework/spin-js-sdk
* Rust: https://crates.io/crates/spin-sdk
* Go: https://pkg.go.dev/github.com/fermyon/spin/sdk/go/v2
* Python: https://github.com/spinframework/spin-python-sdk
* Zig: https://github.com/dasimmet/zig-spin (third party)
* Moonbit: https://github.com/gmlewis/spin-moonbit-sdk (third party)

> The Spin framework team supports the JavaScript, Rust, Go, and Python SDKs. Other language integrations are supported by their authors, and we're grateful to them for their work!

## Usage

Below is an example of using the `spin` CLI to create a new Spin application.  To run the example you will need to install the `wasm32-wasip2` target for Rust.

```bash
$ rustup target add wasm32-wasip2
```

First, run the `spin new` command to create a Spin application from a template.
```bash
# Create a new Spin application named 'hello-rust' based on the Rust http template, accepting all defaults
$ spin new --accept-defaults -t http-rust hello-rust
```
Running the `spin new` command created a `hello-rust` directory with all the necessary files for your application. Change to the `hello-rust` directory and build the application with `spin build`, then run it locally with `spin up`:

```bash
# Compile to Wasm by executing the `build` command.
$ spin build
Executing the build command for component hello-rust: cargo build --target wasm32-wasip2 --release
    Finished release [optimized] target(s) in 0.03s
Successfully ran the build command for the Spin components.

# Run the application locally.
$ spin up
Logging component stdio to ".spin/logs/"

Serving http://127.0.0.1:3000
Available Routes:
  hello-rust: http://127.0.0.1:3000 (wildcard)
```

That's it! Now that the application is running, use your browser or cURL in another shell to try it out:

```bash
# Send a request to the application.
$ curl -i 127.0.0.1:3000
HTTP/1.1 200 OK
content-type: text/plain
transfer-encoding: chunked
date: Sun, 02 Mar 2025 20:09:11 GMT

Hello World!
```

You can make the app do more by editting the `src/lib.rs` file in the `hello-rust` directory using your favorite editor or IDE. To learn more about writing Spin applications see [Writing Applications](https://spinframework.dev/writing-apps) in the Spin documentation.  To learn how to publish and distribute your application see the [Publishing and Distribution](https://spinframework.dev/distributing-apps) guide in the Spin documentation.

## Language Support for Spin Features

The table below summarizes the [feature support](https://spinframework.dev/language-support-overview) in each of the language SDKs.

| Feature | Rust SDK Supported? | TypeScript SDK Supported? | Python SDK Supported? | Tiny Go SDK Supported? | C# SDK Supported? |
|-----|-----|-----|-----|-----|-----|
| **Triggers** |
| [HTTP](https://spinframework.dev/http-trigger) | Supported | Supported | Supported | Supported | Supported |
| [Redis](https://spinframework.dev/redis-trigger) | Supported | Supported | Supported | Supported | Not Supported |
| **APIs** |
| [Outbound HTTP](https://spinframework.dev/rust-components.md#sending-outbound-http-requests) | Supported | Supported | Supported | Supported | Supported |
| [Configuration Variables](https://spinframework.dev/variables) | Supported | Supported | Supported | Supported | Supported |
| [Key Value Storage](https://spinframework.dev/kv-store-api-guide) | Supported | Supported | Supported | Supported | Not Supported |
| [SQLite Storage](https://spinframework.dev/sqlite-api-guide) | Supported | Supported | Supported | Supported | Not Supported |
| [MySQL](https://spinframework.dev/rdbms-storage#using-mysql-and-postgresql-from-applications) | Supported | Supported | Not Supported | Supported | Not Supported |
| [PostgreSQL](https://spinframework.dev/rdbms-storage#using-mysql-and-postgresql-from-applications) | Supported | Supported | Not Supported | Supported | Supported |
| [Outbound Redis](https://spinframework.dev/rust-components.md#storing-data-in-redis-from-rust-components) | Supported | Supported | Supported | Supported | Supported |
| [Serverless AI](https://spinframework.dev/serverless-ai-api-guide) | Supported | Supported | Supported | Supported | Not Supported |
| **Extensibility** |
| [Authoring Custom Triggers](https://spinframework.dev/extending-and-embedding) | Supported | Not Supported | Not Supported | Not Supported | Not Supported |

## Getting Involved and Contributing

We are delighted that you are interested in making Spin better! Thank you!

Each Monday at 9:00pm UTC, we meet to discuss Spin issues, roadmap, and ideas in our Spin Project Meetings. Demos are welcome. Link to the meeting can be found in the Spin Project Meeting agenda below.
If this meeting time does not work for you, please propose a one-off meeting at a different time or a new recurring time in the [Spin Slack Channel](https://cloud-native.slack.com/archives/C089NJ9G1V0) or in the issue queue. We will do our best to accommodate.

The [Spin Project Meeting agenda](https://docs.google.com/document/d/1EG392gb8Eg-1ZEPDy18pgFZvMMrdAEybpCSufFXoe00/edit?usp=sharing) is a public document. The document contains a rolling agenda with the date and time of each meeting, the Zoom link, and topics of discussion for the day. You will also find the meeting minutes for each meeting and the link to the recording. If you have something you would like to demo or discuss at the project meeting, we encourage you to add it to the agenda.

You can find the contributing guide [here](https://spinframework.dev/contributing-spin).

## Stay in Touch

Follow us on Twitter: [@spinframework](https://twitter.com/spinframework)

You can join the Spin community in the [Spin CNCF Slack channel](https://cloud-native.slack.com/archives/C089NJ9G1V0) where you can ask questions, get help, and show off the cool things you are doing with Spin!
