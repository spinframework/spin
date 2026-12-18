# Reviewing this fork

This is a fork of [spinframework/spin](https://github.com/spinframework/spin). It adds a second HTTP serving path and a set of hot-path changes to existing factors and the Redis trigger, with benchmarks. Nothing in the manifest format, the CLI or the SDKs changes.

`main` is kept merged with upstream `main` (last sync: upstream `61483f96`, "Bump next anticipated release (#3836)"), so the whole fork is one diff:

```bash
git remote add upstream https://github.com/spinframework/spin.git
git fetch upstream
git diff upstream/main...main --stat
```

## What changed, and where

| Area | Where | What it does | How to turn it off |
|---|---|---|---|
| Fast HTTP engine | `crates/fast-http` (new crate), hooked in at `HttpServer::try_build_fast_server` in `crates/trigger-http/src/server.rs` | One single-threaded runtime per core, each with its own `SO_REUSEPORT` listener, HTTP/1.1 and HTTP/2 parsing, warm instance pools and an on-disk compiled-code cache. Serves WASIp2 components through host imports implemented in this crate, and WASIp3 components through the existing factors. | `SPIN_DISABLE_FAST_HTTP=1` |
| SQLite | `crates/sqlite-inproc`, `crates/sqlite`, `crates/factor-sqlite` | File-backed databases open in WAL mode; clean connections are pooled; small read-only queries run inline. | Not switchable |
| Key-value | `crates/key-value-spin`, `crates/factor-key-value` | WAL mode and a pool of read-only connections. | Not switchable |
| PostgreSQL | `crates/factor-outbound-pg` | Cached prepared statements. Session reset on reuse is unchanged from upstream unless `SPIN_OUTBOUND_PG_FAST_RECYCLING=1`. | Default is upstream behaviour |
| MySQL | `crates/factor-outbound-mysql` | One `mysql_async` pool per connection string instead of one connection per open. | Not switchable |
| Outbound Redis | `crates/factor-outbound-redis` | One multiplexed connection per component and address is cached and shared. | Not switchable |
| Outbound HTTP, variables | `crates/factor-outbound-http`, `crates/factor-outbound-networking`, `crates/factor-variables`, `crates/variables-env`, `crates/expressions` | Per-worker HTTP clients and fewer allocations on lookups. | n/a |
| Redis trigger | `crates/trigger-redis` | WASIp3 instances are reused across messages, and messages are dispatched concurrently. | `SPIN_REDIS_MAX_INSTANCE_REUSE_COUNT=1`, `SPIN_REDIS_MAX_CONCURRENCY=1` |
| Benchmarks | `benchmarks/` | Harnesses and native baselines. Not part of the workspace. | n/a |
| CI | `.github/workflows/build.yml` | Two fork-only edits: the dependency-review job runs only in `spinframework`, and tests use a standard runner. Neither belongs in an upstream pull request. | n/a |

## When the fast engine serves an app

`try_build_fast_server` uses the fast engine only if every HTTP component of the app qualifies. Otherwise the whole app is served by the standard server, exactly as upstream. A component qualifies when all of these hold:

- it is a WASIp2 or WASIp3 HTTP component (not WAGI, not the legacy Spin HTTP executor);
- it mounts no files and has no component dependencies;
- its Wasm source is a local file;
- for WASIp2: its core module imports only functions that `crates/fast-http/src/extract.rs` lists as supported, and it declares no allowed outbound hosts;
- for WASIp3 with allowed outbound hosts: the listen port is fixed (not `0`, not `--find-free-port`).

## Where behaviour differs from stock Spin

Read this before relying on the fast paths. Each item is a deliberate trade for throughput.

- **Instances are reused between requests.** On the fast engine a WASIp2 instance serves up to 128 requests and a WASIp3 instance up to 1,024, so guest memory and globals persist across requests from different clients. `--max-instance-reuse-count` overrides both.
- **One runtime per core.** While a guest runs, nothing else on its core does. A guest that runs for more than 30 seconds without returning or awaiting is stopped and its request fails with 500 (`SPIN_FAST_MAX_RUN_SECS`); stock Spin sets no such limit. Time spent awaiting does not count. A WASIp2 guest that can wait on a timer or an outbound request runs on a fiber, so waiting does not hold the core.
- **Own HTTP/1.1 parser.** Requests are limited to 64 KiB of headers and 16 MiB of body, and the body is buffered before the guest runs. Malformed framing is rejected with 400 rather than repaired.
- **Responses are buffered.** A WASIp2 response is held in memory until the guest returns, and a body larger than the guest's memory limit (128 MiB) fails the request. A WASIp3 response is streamed if its content type is `text/event-stream` or its body passes 4 MiB; the instance that produced a streamed response is not reused. A streamed body that fails part-way closes the connection (HTTP/1.1) or resets the stream (HTTP/2) instead of ending normally.
- **No OpenTelemetry request spans or trace-context propagation** on the fast engine.
- **Redis trigger ordering.** Messages on a channel are handled concurrently (default: four per core, clamped to 16–64), so handlers no longer run in publish order.
- **SQLite and key-value files are converted to WAL** on first open, with `synchronous=NORMAL` and a 256 MiB memory map. Back up the `-wal` file together with the database.
- **Shared outbound connections.** Outbound Redis commands from one component to one address share a connection; MySQL connections come from a pool.
- **Compiled code is cached on disk** under `$XDG_CACHE_HOME` (or `~/.cache`) in `spin-fast-aot` and `spin-fast-http`, keyed by a hash of the component.
- **`lean:mailbox` and `lean:crypto/v1`** are additional guest ABIs that upstream Spin does not have. A mailbox guest receives the raw request header block, without Spin's `spin-*` headers.

## Switches

All are environment variables read by `spin up`.

| Variable | Default | Effect |
|---|---|---|
| `SPIN_DISABLE_FAST_HTTP` | unset | When set (any value), always use the standard HTTP server. |
| `SPIN_FAST_THREADS` | available cores | Number of fast-engine worker threads. |
| `SPIN_FAST_MAX_RUN_SECS` | 30 | Longest a guest may run on its worker thread without returning or awaiting. `0` removes the limit. |
| `SPIN_FAST_HTTP_COMPRESS` | off | `1` enables gzip for buffered responses. |
| `SPIN_FAST_NO_AOT_CACHE` | unset | When set, do not cache compiled WASIp2 modules on disk. |
| `SPIN_FAST_AOT_CACHE_DIR` | `$XDG_CACHE_HOME/spin-fast-aot` | Where compiled WASIp2 modules are cached. |
| `SPIN_FAST_HTTP_NO_CACHE` | unset | When set, do not cache compiled WASIp3 components on disk. |
| `SPIN_REDIS_MAX_CONCURRENCY` | 4 × cores, clamped to 16–64 | Redis trigger messages handled at once. `1` restores serial handling. |
| `SPIN_REDIS_MAX_INSTANCE_REUSE_COUNT` | 128 | Messages one WASIp3 Redis instance handles. `1` restores a fresh instance per message. |
| `SPIN_REDIS_MAX_IDLE_ACTORS` | 64 | Idle Redis trigger instances kept. |
| `SPIN_REDIS_ACTOR_IDLE_TIMEOUT_SECS` | 60 | How long an idle Redis trigger instance is kept, and how long pending guest tasks may run after a handler returns. |
| `SPIN_OUTBOUND_PG_FAST_RECYCLING` | off | `1` skips the session reset when a PostgreSQL connection is reused. |

## Suggested reading order

1. `crates/trigger-http/src/server.rs`: the gate, and what is handed to the engine.
2. `crates/fast-http/src/lib.rs`, then `http1.rs` (accept loop, parser, dispatch), `pool.rs` (instance reuse) and `guard.rs` (how a guest that does not return is stopped).
3. `crates/fast-http/src/imports.rs`: the WASIp2 host imports. This is the code that stands in for `wasmtime-wasi` and `wasmtime-wasi-http` on the WASIp2 path, so it deserves the closest read.
4. `crates/fast-http/src/wasip3.rs`: the WASIp3 path, which reuses the factors.
5. The factor and trigger crates, one at a time. Each is independent of the fast engine and can be reviewed, or proposed upstream, on its own.

## Checking it

```bash
cargo test -p spin-fast-http                 # parser, framing, compression, crypto, RNG
make lint                                    # clippy -D warnings and rustfmt, as upstream CI
make test-unit
SPIN_DISABLE_FAST_HTTP=1 spin up             # compare any app against the standard server
./benchmarks/todo-rust/run.sh                # see benchmarks/*/README.md
```
