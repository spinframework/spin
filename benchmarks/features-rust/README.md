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

Requires Docker (for Postgres 16, MySQL 8.4, Redis 7), `oha`, and `cargo build --release --bin spin`.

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
