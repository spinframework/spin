# Spin Feature Benchmarks (Rust / Native Axum vs Stock Spin vs Fast Spin)

Reproducible before/after benchmark suite covering Spin's core capabilities:
- **Variables** (`GET /variables`)
- **Key-Value** (`GET /kv`)
- **SQLite** (`GET /sqlite`)
- **PostgreSQL** (`GET /pg`)
- **MySQL** (`GET /mysql`)
- **Outbound Redis** (`GET /redis`)
- **Outbound HTTP** (`GET /outbound-http`)
- **Redis Trigger** (`bench:trigger` pub/sub -> `INCR`)

## Run

```bash
./benchmarks/features-rust/run.sh
```

Requires Docker (for Postgres 16, MySQL 8.4, Redis 7), Python 3, `curl`, `oha` with JSON output and `-w`, and `cargo build --release --bin spin`.

Both scripts stop on unready routes, incomplete measurements, transport errors or non-200 responses, including during warmup. Set `DURATION` and `WARMUP` in `ms`, `s`, `m` or `h` (or `WARMUP=0`). Redis requires an unused `bench:trigger` channel, exactly one subscriber per publish and exact counter completion within 60 seconds of publishing each batch. Run `python3 -B benchmarks/features-rust/test_benchmarks.py` to test these checks without starting services.

## Current Optimized Results (this PR)

Measured on Linux with 4 server vCPUs (`0-3`) and 4 load-generator vCPUs (`4-7`), `oha -z 5s -c 64`, 1s HTTP warmup, and 100% HTTP 200 responses. Native is the Axum baseline in this directory; Fast Spin is the WASIp3 fast path. Stock Spin is included only for context. The benchmark harness explicitly opts into `SPIN_OUTBOUND_PG_FAST_RECYCLING=1` and the MySQL component URL explicitly uses `?reset_connection=false`; neither behavior is a runtime default.

| Capability / route | Native Axum | Fast Spin | Fast vs native | Fast vs stock | Fast latency p50 / p99 |
|---|---:|---:|---:|---:|---:|
| Variables (`GET /variables`) | 353.0k req/s | **115.6k req/s** | 32.7% | 3.3x | 0.55ms / 0.91ms |
| Key-Value (`GET /kv`) | 85.1k req/s | **84.2k req/s** | **98.9%** | 2.5x | 0.75ms / 1.25ms |
| SQLite (`GET /sqlite`) | 44.2k req/s | **53.6k req/s** | **121.2%** | 31.2x | 1.08ms / 2.06ms |
| PostgreSQL (`GET /pg`) | 33.7k req/s | **29.6k req/s** | **87.7%** | 15.7x | 2.10ms / 4.03ms |
| MySQL (`GET /mysql`) | 32.9k req/s | **31.5k req/s** | **95.9%** | 355x | 1.90ms / 3.99ms |
| Outbound Redis (`GET /redis`) | 155.0k req/s | **74.3k req/s** | 47.9% | 42.9x | 0.89ms / 1.60ms |
| Outbound HTTP (`GET /outbound-http`) | 108.3k req/s | **44.6k req/s** | 41.2% | 24.7x | 1.36ms / 2.21ms |

### Redis trigger: matched native comparison

`run.sh` explicitly sets both `NATIVE_REDIS_MAX_CONCURRENCY` and `SPIN_REDIS_MAX_CONCURRENCY` to 64 for the comparison. It clears instance-count overrides for the fixed Spin runs so they cannot silently clamp concurrency. Serial and default Spin runs are controls, not the native comparison. On four CPUs Spin normally defaults to 16 in flight.

Median messages/s over six interleaved rounds per configuration on Linux, server CPUs 0–3 and publisher CPUs 4–7, Redis 7 in Docker. Each run warmed up with 100 messages, then verified exactly 100,000 increments from 100,000 pipelined publishes. The WASIp3 guest opens a Redis handle and increments once per message, with the default 128-use actor lifetime. These results are separate from the HTTP measurements above.

| In flight | Server allocator | Native Rust | Spin before ([fb1a4510](https://github.com/codeitlikemiley/spin/commit/fb1a451059a3aa966dca467ad57637af49908cdf)) | Spin after | After / native |
|---:|---|---:|---:|---:|---:|
| 64 | System | 180,141 | 25,817 | 57,116 | 31.7% |
| 64 | jemalloc 5.2.1 | 198,874 | 27,669 | 68,280 | 34.3% |
| 16 | System | 94,003 | 28,201 | 51,697 | 55.0% |

For the additional 16-in-flight case, set both concurrency variables to 16 when launching the servers directly. For the allocator experiment, preload jemalloc only for the native and Spin servers, not the publisher or Redis. Neither the allocator nor the trigger defaults changed. Compare results on the same machine and in the same run series; the earlier 57.4k default-concurrency result was not measured at matched concurrency.

## Fixed-Cost and Capability-Open Probes

Run:

```bash
./benchmarks/features-rust/probe.sh
```

The probes use the same pinned `oha` settings and isolate the fixed WASIp3 request cost from logical capability-open cost:

| Probe | Throughput | Interpretation |
|---|---:|---|
| No-op WASIp3 response | 148.6k req/s | Fixed component invocation + HTTP response floor |
| One Variables read | 139.4k req/s | One extra host-variable call costs only ~9k req/s at this scale |
| KV open only | 143.0k req/s | Logical KV opens are effectively amortized |
| SQLite open only | 100.0k req/s | SQLite connection lookup/open path has measurable fixed cost |
| PostgreSQL open only | 120.7k req/s | Logical pool checkout is no longer the main bottleneck |
| MySQL open only | 122.8k req/s | Logical pool checkout is no longer the main bottleneck after TTL fix |
| Redis open only | 135.6k req/s | Cached multiplexed connections are no longer the main bottleneck |

Important implications:

- A backend-free WASIp3 guest peaks near **149k req/s** on this harness, while the native Axum Variables route reaches **353k req/s**. Variables and outbound HTTP therefore cannot reach full native parity without reducing standard component-model/WASI HTTP resource, stream, future, and canonical-ABI work. Mailbox v2 can go faster because it uses a custom ABI, but these changes intentionally preserve standard WASIp2/WASIp3 portability.
- The database open probes are high relative to their full routes, so the remaining PostgreSQL/MySQL gap is mostly query execution, row decoding, row conversion into WIT `DbValue`s, and canonical-ABI copies rather than connection establishment.
- KV, PostgreSQL, and MySQL are at or near native parity on the full workload; SQLite is faster than the native sqlx baseline in this harness.
- Outbound Redis and outbound HTTP still have the largest native gaps after pooling because every request crosses additional standard WASI resource/stream boundaries.

## Validation Notes for This Round

Measurement-supported changes in this round include:

- Fast WASIp3 HTTP actor reuse raised the valid no-op floor from roughly **129k** to **145k req/s** before subsequent noise-sensitive runs.
- PostgreSQL uses upstream's safe `RecyclingMethod::Clean` by default; these benchmark numbers enable the explicit `SPIN_OUTBOUND_PG_FAST_RECYCLING=1` opt-in. MySQL uses upstream's safe reset-on-recycle behavior by default; these benchmark numbers use the component's explicit `?reset_connection=false` URL opt-out and retain surge pool connections for 60s. The controlled MySQL route improved from ~**18.5k** to ~**30.5k req/s**, matching the native MySQL baseline.
- Redis trigger actors are reused instead of instantiated per message; exact-count validation processed exactly 10,000/10,000 messages, and throughput improved from ~**20k** to the ~**55–75k msg/s** range depending on concurrency and sample size.
- Redis handlers run in the message's consumer span. Reusable WASIp3 stores share a live-store budget across components and subscribers, separate from the active message limit.
- Fast-path Redis connections are now cached per share-nothing worker rather than funneled into one cross-core multiplexed connection. Controlled route measurements improved from ~**63–66k** to ~**81–82k req/s**; the integrated full-suite result was **74.3k req/s** under competing benchmark load.
- WIT stream production batches currently available rows/items instead of forcing one host interaction per row.

Experiments that were reverted because measurement did not support them:

- Route metadata caching in fast HTTP: no meaningful no-op gain.
- Direct PostgreSQL row streaming without the forwarding task: no gain and a slight regression.
- Redis ACL/allocation micro-optimizations: no reproducible gain.

## Behavioral Caveats

These optimizations preserve the public Spin SDK, `spin.toml`, WASIp2/WASIp3 interfaces, and standard fallback path, but operators should understand the runtime trade-offs:

- PostgreSQL pooled connections use upstream deadpool's multi-statement `Clean` session reset by default. Operators can explicitly opt into `SPIN_OUTBOUND_PG_FAST_RECYCLING=1` for lower latency, but `Fast` does not clear session state between borrowers.
- MySQL pooled connections use mysql_async's reset-on-recycle behavior by default. Explicitly adding `reset_connection=false` to the connection URL preserves session state and avoids that round trip. `inactive_connection_ttl=60` remains the runtime default unless overridden by the URL, so idle pools can retain more connections than upstream's zero-TTL default.
- Fast WASIp3 HTTP instances may be reused for up to 1,024 requests by default. This raised measured no-op throughput from roughly 129k to 145k req/s, but guest memory and globals can persist for up to that many requests; the explicit cap bounds that retention compared with unbounded reuse. Explicit executor reuse settings and single-use deadline behavior still take precedence.
- Redis trigger actors may handle up to 128 messages before recycling, so guest memory and globals persist across those messages. Actors are retired after errors; `SPIN_REDIS_MAX_INSTANCE_REUSE_COUNT=1` restores fresh-instance-per-message behavior. Idle actors are capped by `SPIN_REDIS_MAX_IDLE_ACTORS` (default 64) and expire after `SPIN_REDIS_ACTOR_IDLE_TIMEOUT_SECS` seconds (default 60).
- Fast-path Redis uses one cached multiplexed connection per worker per `(component, address)` rather than one app-wide connection. This improves core locality but can increase Redis connection count to approximately the fast worker count for a hot component.
- Run benchmarks on ports outside Linux's ephemeral source-port range (this harness uses 621xx) or widen `net.ipv4.ip_local_port_range`; otherwise loopback benchmark results can be invalidated by address collisions and TIME_WAIT exhaustion.

## Historical Results

The sections below are retained for historical comparison. They used earlier harness revisions and sometimes different native absolute throughput, so compare within each section rather than mixing those numbers with the current table above.

## Phase 0 Unoptimized Baseline (on `main` `cee48899`)

4 server vCPUs (`0-3`) vs 4 load-gen vCPUs (`4-7`), `oha -z 5s -c 64`, 100% HTTP 200:

| Feature / Route | Native Rust (`axum`) | Stock Spin (`SPIN_DISABLE_FAST_HTTP=1`) | Fast Spin (Current `main`, Unoptimized) | Gap vs Axum |
|---|---:|---:|---:|---:|
| **Variables** (`GET /variables`) | 303.2k req/s *(p50: 0.18ms)* | 10.9k req/s *(p99: 42.8ms)* | 12.5k req/s *(fallback)* | 24.3x slower |
| **Key-Value** (`GET /kv`) | 74.7k req/s *(p50: 0.82ms)* | 11.7k req/s *(p99: 42.5ms)* | 10.8k req/s *(fallback)* | 6.9x slower |
| **SQLite** (`GET /sqlite`) | 41.7k req/s *(p50: 1.51ms)* | 1.7k req/s *(p50: 41.0ms)* | **14.6k req/s** *(p50: 3.93ms, 8.5x Stock)* | 2.9x slower |
| **PostgreSQL** (`GET /pg`) | 26.7k req/s *(p50: 2.29ms)* | 1.85k req/s *(p50: 42.0ms)* | 1.92k req/s *(fallback)* | 13.9x slower |
| **MySQL** (`GET /mysql`) | 19.8k req/s *(p50: 2.95ms)* | 35 req/s *(p99: 84.0ms)* | 244 req/s *(fallback, no pooling)* | **81x–560x slower** |
| **Outbound Redis** (`GET /redis`) | 122.2k req/s *(p50: 0.45ms)* | 1.58k req/s *(p50: 42.0ms)* | 1.66k req/s *(fallback, no pooling)* | 73.5x slower |
| **Outbound HTTP** (`GET /outbound-http`) | 85.1k req/s *(p50: 0.70ms)* | 1.70k req/s *(p50: 41.1ms)* | 1.70k req/s *(fallback)* | 50.1x slower |

## Batch 1 Results (Before vs After — Variables, Key-Value, SQLite)

Same harness (4 server vCPUs `0-3` vs 4 load-gen vCPUs `4-7`, `oha -z 5s -c 64`, 100% HTTP 200):

| Feature / Route | Native Rust (`axum`) | Phase 0 Fast Spin (Before) | Batch 1 Fast Spin (After) | Speedup vs Before | Latency (p50 / p99) |
|---|---:|---:|---:|---:|---:|
| **Variables** (`GET /variables`) | 303.2k req/s | 12.5k req/s *(fallback)* | **75.2k req/s** *(fast WASIp3)* | **6.0x** | **0.80ms / 1.95ms** *(was 42.8ms p99)* |
| **Key-Value** (`GET /kv`) | 74.7k req/s | 10.8k req/s *(fallback)* | **32.4k req/s** *(fast WASIp3 + WAL readers)* | **3.0x** | **1.74ms / 6.02ms** *(was 42.5ms p99)* |
| **SQLite** (`GET /sqlite`) | 41.7k req/s | 14.6k req/s *(fast WASIp3)* | **15.9k req/s** *(fast WASIp3 + WAL/mmap)* | **1.09x** *(10.1x Stock)* | **3.64ms / 11.20ms** |

## Batch 2 Results (Before vs After — PostgreSQL, MySQL, Outbound Redis, Outbound HTTP)

Same harness (4 server vCPUs `0-3` vs 4 load-gen vCPUs `4-7`, `oha -z 5s -c 64`, 100% HTTP 200):

| Feature / Route | Native Rust (`axum`) | Phase 0 Fast Spin (Before) | Batch 2 Fast Spin (After) | Speedup vs Before | Latency (p50 / p99) |
|---|---:|---:|---:|---:|---:|
| **PostgreSQL** (`GET /pg`) | 26.7k req/s | 1.92k req/s *(fallback)* | **7.39k req/s** *(fast WASIp3)* | **3.85x** *(4.3x Stock)* | **8.09ms / 18.90ms** *(was 42.0ms p50)* |
| **MySQL** (`GET /mysql`) | 19.8k req/s | 244 req/s *(fallback, no pooling)* | **6.63k req/s** *(fast WASIp3 + pool)* | **27.2x** *(24.2x Stock)* | **8.47ms / 27.41ms** *(was 84.0ms p99)* |
| **Outbound Redis** (`GET /redis`) | 122.2k req/s | 1.66k req/s *(fallback, no pooling)* | **35.3k req/s** *(fast WASIp3 + mux)* | **21.3x** *(21.3x Stock)* | **1.68ms / 4.39ms** *(was 42.0ms p50)* |
| **Outbound HTTP** (`GET /outbound-http`) | 85.1k req/s | 1.70k req/s *(fallback)* | **18.4k req/s** *(fast WASIp3)* | **10.8x** *(11.2x Stock)* | **3.10ms / 10.37ms** *(was 41.1ms p50)* |

## Batch 3 Results (Before vs After — Redis Trigger)

10,000 pipelined `PUBLISH` messages on `bench:trigger` (4 server vCPUs `0-3` vs 4 load-gen vCPUs `4-7`), handler `INCR`s `bench:redis_trigger_count` in Redis:

| Feature | Before (Serial + Per-Msg Export Lookup) | After (Cached `HandlerType` + Bounded Concurrency) | Speedup |
|---|---:|---:|---:|
| **Redis Trigger** (`bench:trigger`, 10k msgs) | 3.42k msg/s *(2.93s)* | **21.1k msg/s** *(0.47s)* | **6.18x** |

## Batch 4 Results (Factor Hot-Path Optimizations vs Batch 1–3)

Same harness (4 server vCPUs `0-3` vs 4 load-gen vCPUs `4-7`, `oha -z 5s -c 64`, 100% HTTP 200):

| Feature / Route | Native Rust (`axum`) | Batch 1–3 | **Batch 4** | Batch 4 Gain | Latency (p50 / p99) |
|---|---:|---:|---:|---:|---:|
| **Key-Value** (`GET /kv`) | 78.9k req/s | 32.4k req/s | **59.5k req/s** | **+84%** *(75% of Axum)* | **1.04ms / 2.15ms** |
| **SQLite** (`GET /sqlite`) | 41.8k req/s | 15.9k req/s | **27.3k req/s** | **+72%** *(65% of Axum)* | **2.26ms / 4.47ms** |
| **PostgreSQL** (`GET /pg`) | 23.9k req/s | 7.39k req/s | **13.5k req/s** | **+82%** *(56% of Axum)* | **4.27ms / 13.81ms** |
| **MySQL** (`GET /mysql`) | 25.7k req/s | 6.63k req/s | **12.5k req/s** | **+89%** *(49% of Axum)* | **4.80ms / 11.29ms** |
| **Outbound HTTP** (`GET /outbound-http`) | 96.7k req/s | 18.4k req/s | **31.4k req/s** | **+71%** *(p99 3.3x lower)* | **2.05ms / 3.13ms** |
