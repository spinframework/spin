#!/usr/bin/env bash
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$DIR/../.." && pwd)"
SPIN_BIN="${SPIN_BIN:-$ROOT/target/release/spin}"
DURATION="${DURATION:-5s}"
WARMUP="${WARMUP:-1s}"
CONCURRENCY="${CONCURRENCY:-64}"
SERVER_CPUS="${SERVER_CPUS:-0-3}"
LOAD_CPUS="${LOAD_CPUS:-4-7}"
LOG_DIR="$(mktemp -d "${TMPDIR:-/tmp}/spin-feat-bench.XXXXXX")"

run_pin() {
  local cpus="$1"; shift
  if command -v taskset >/dev/null 2>&1; then
    taskset -c "$cpus" "$@"
  else
    "$@"
  fi
}

SERVER_PIDS=()

start_pinned() {
  local cpus="$1"
  local log="$2"
  shift 2
  if command -v taskset >/dev/null 2>&1; then
    python3 "$DIR/start_session.py" taskset -c "$cpus" "$@" >"$log" 2>&1 &
  else
    python3 "$DIR/start_session.py" "$@" >"$log" 2>&1 &
  fi
  echo $!
}

stop_process_group() {
  local pid="$1"
  kill -TERM -- "-$pid" 2>/dev/null || true
  pkill -P "$pid" 2>/dev/null || true
  kill "$pid" 2>/dev/null || true
  for _ in $(seq 1 30); do
    pgrep -g "$pid" >/dev/null 2>&1 || break
    sleep 0.1
  done
  pkill -KILL -g "$pid" 2>/dev/null || true
}

cleanup() {
  if ((${#SERVER_PIDS[@]})); then
    for pid in "${SERVER_PIDS[@]}"; do
      kill -TERM -- "-$pid" 2>/dev/null || true
    done
  fi
  jobs -p | xargs -r kill 2>/dev/null || true
  rm -rf "$LOG_DIR"
}
trap cleanup EXIT

echo "=== 1. Starting Postgres, MySQL, Redis via Docker Compose ==="
(cd "$DIR" && docker compose up -d --wait)

echo "=== 2. Seeding Redis ==="
docker compose -f "$DIR/docker-compose.yml" exec -T redis \
  redis-cli SET bench:item '{"id":1,"title":"Spin Redis Benchmark Item","tier":"fast","ok":true}' >/dev/null

echo "=== 3. Building Native Axum + 7 Spin Wasm components ==="
(cd "$DIR/features-axum" && cargo build --release)
(cd "$DIR/components" && cargo build --release --target wasm32-wasip2)

echo "=== 4. Preparing SQLite & KV databases ==="
SQLITE_DB="$LOG_DIR/sqlite.db"
KV_DB="$LOG_DIR/kv.db"
python3 - "$SQLITE_DB" "$DIR/seed-sqlite.sql" "$KV_DB" <<'PY'
import sqlite3, sys
sql_db, seed_path, kv_db = sys.argv[1], sys.argv[2], sys.argv[3]
c = sqlite3.connect(sql_db)
c.executescript(open(seed_path).read())
c.commit()
c.close()
k = sqlite3.connect(kv_db)
k.execute("CREATE TABLE IF NOT EXISTS spin_key_value (store TEXT NOT NULL, key TEXT NOT NULL, value BLOB NOT NULL, PRIMARY KEY (store, key))")
k.execute("INSERT OR REPLACE INTO spin_key_value (store, key, value) VALUES ('default', 'bench:item', ?)", (b'{"id":1,"title":"Spin Key-Value Benchmark Item","tier":"fast","ok":true}',))
k.commit()
k.close()
PY

echo "=== 5. Starting local upstream server (127.0.0.1:62109) ==="
UPSTREAM_PID=$(start_pinned "$LOAD_CPUS" "$LOG_DIR/upstream.log" \
  env WORKERS=2 "$DIR/features-axum/target/release/features-axum" 127.0.0.1:62109 --upstream)
SERVER_PIDS+=("$UPSTREAM_PID")
sleep 0.5
curl --max-time 3 -sf http://127.0.0.1:62109/ping >/dev/null

bench_url() {
  local label="$1"
  local url="$2"
  local pid="$3"
  echo "--- $label ($url) ---"
  run_pin "$LOAD_CPUS" python3 "$DIR/http_bench.py" "$url" "$WARMUP" "$DURATION" "$CONCURRENCY"
  kill -0 "$pid"
}

echo ""
echo "================ NATIVE AXUM ================"
AXUM_PID=$(start_pinned "$SERVER_CPUS" "$LOG_DIR/axum.log" \
  env WORKERS=4 \
    SQLITE_DB="$SQLITE_DB" \
    KV_DB="$KV_DB" \
    PG_URL="postgres://bench:bench@127.0.0.1:55432/bench" \
    MYSQL_URL="mysql://bench:bench@127.0.0.1:53306/bench" \
    REDIS_URL="redis://127.0.0.1:56379" \
    UPSTREAM_URL="http://127.0.0.1:62109/ping" \
    "$DIR/features-axum/target/release/features-axum" 127.0.0.1:62100)
SERVER_PIDS+=("$AXUM_PID")
for route in variables kv sqlite pg mysql redis outbound-http; do
  bench_url "Axum /$route" "http://127.0.0.1:62100/$route" "$AXUM_PID"
done
stop_process_group "$AXUM_PID"

bench_spin_mode() {
  local mode_name="$1"
  local disable_fast="$2"
  local port_base="$3"
  echo ""
  echo "================ $mode_name ================"
  local idx=0
  for feat in variables kv sqlite pg mysql redis outbound-http; do
    idx=$((idx + 1))
    local port=$((port_base + idx))
    local state_dir="$LOG_DIR/state_${mode_name// /_}_$feat"
    mkdir -p "$state_dir"
    local extra_args=(--state-dir "$state_dir")
    if [ "$feat" = "sqlite" ]; then
      extra_args+=(--sqlite "@$DIR/seed-sqlite.sql")
    fi
    if [ "$disable_fast" = "1" ]; then
      pid=$(start_pinned "$SERVER_CPUS" "$LOG_DIR/spin_${feat}_${disable_fast}.log" \
        env SPIN_DISABLE_FAST_HTTP=1 SPIN_OUTBOUND_PG_FAST_RECYCLING=1 "$SPIN_BIN" up \
          -f "$DIR/manifests/$feat/spin.toml" --listen "127.0.0.1:$port" \
          "${extra_args[@]}")
    else
      pid=$(start_pinned "$SERVER_CPUS" "$LOG_DIR/spin_${feat}_${disable_fast}.log" \
        env SPIN_OUTBOUND_PG_FAST_RECYCLING=1 "$SPIN_BIN" up \
          -f "$DIR/manifests/$feat/spin.toml" --listen "127.0.0.1:$port" \
          "${extra_args[@]}")
    fi
    SERVER_PIDS+=("$pid")
    bench_url "$mode_name /$feat" "http://127.0.0.1:$port/$feat" "$pid"
    stop_process_group "$pid"
  done
}

bench_spin_mode "Stock Spin" 1 62110
bench_spin_mode "Fast Spin (Current Main)" 0 62120

bench_native_redis_trigger() {
  echo ""
  echo "================ Native Rust Redis Trigger (64 in flight) ================"
  local pid
  python3 "$DIR/redis_bench.py" --check-empty
  pid=$(start_pinned "$SERVER_CPUS" "$LOG_DIR/native_redis_trigger.log" \
    env WORKERS=4 NATIVE_REDIS_MAX_CONCURRENCY=64 REDIS_URL="redis://127.0.0.1:56379" \
      "$DIR/features-axum/target/release/redis-trigger-native")
  SERVER_PIDS+=("$pid")
  run_pin "$LOAD_CPUS" python3 "$DIR/redis_bench.py" "Native Redis Trigger (64 in flight)"
  kill -0 "$pid"
  stop_process_group "$pid"
}

bench_redis_trigger() {
  local mode_name="$1"
  local max_conc="$2"
  echo ""
  echo "================ $mode_name (Redis Trigger) ================"
  local pid
  python3 "$DIR/redis_bench.py" --check-empty
  local -a trigger_env=(env -u SPIN_WASMTIME_INSTANCE_COUNT -u SPIN_MAX_INSTANCE_COUNT
    -u SPIN_WASMTIME_TOTAL_MEMORIES -u SPIN_WASMTIME_TOTAL_TABLES
    -u SPIN_REDIS_MAX_CONCURRENCY -u SPIN_REDIS_MAX_INSTANCE_REUSE_COUNT
    -u SPIN_REDIS_MAX_IDLE_ACTORS -u SPIN_REDIS_ACTOR_IDLE_TIMEOUT_SECS)
  if [ -n "$max_conc" ]; then
    trigger_env+=("SPIN_REDIS_MAX_CONCURRENCY=$max_conc")
  fi
  pid=$(start_pinned "$SERVER_CPUS" "$LOG_DIR/spin_redis_trigger_${max_conc:-default}.log" \
    "${trigger_env[@]}" "$SPIN_BIN" up -f "$DIR/manifests/redis-trigger/spin.toml")
  SERVER_PIDS+=("$pid")
  run_pin "$LOAD_CPUS" python3 "$DIR/redis_bench.py" "$mode_name"
  kill -0 "$pid"
  stop_process_group "$pid"
}

bench_native_redis_trigger
bench_redis_trigger "Spin Redis Trigger (64 in flight)" 64
bench_redis_trigger "Serial Redis Trigger (SPIN_REDIS_MAX_CONCURRENCY=1)" 1
bench_redis_trigger "Concurrent Redis Trigger (Default)" ""

stop_process_group "$UPSTREAM_PID"
