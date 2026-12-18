#!/usr/bin/env bash
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$DIR/../.." && pwd)"
SPIN="${SPIN_BIN:-$ROOT/target/release/spin}"
SEED="$DIR/seed.sql"
SERVER_CPUS="${SERVER_CPUS:-0-3}"
LOAD_CPUS="${LOAD_CPUS:-4-7}"
DURATION="${DURATION:-5s}"
CONNS="${CONNS:-64}"
LOG_DIR="$(mktemp -d)"
trap 'rm -rf "$LOG_DIR"' EXIT

if ! command -v oha >/dev/null 2>&1; then
  echo "error: 'oha' is required (cargo install oha)" >&2
  exit 1
fi
if [ ! -x "$SPIN" ]; then
  echo "Building Spin release binary..."
  (cd "$ROOT" && cargo build --release --bin spin)
fi

echo "Building uniform Rust Todo benchmark apps..."
(cd "$DIR/todo-axum" && cargo build --release)
(cd "$DIR/todo-spin-p2" && cargo build --release --target wasm32-wasip2)
(cd "$DIR/todo-spin-p3" && cargo build --release --target wasm32-wasip2)
(cd "$DIR/todo-spin-sqlite" && cargo build --release --target wasm32-wasip2)

run_pin() {
  local cpus="$1"; shift
  if command -v taskset >/dev/null 2>&1; then
    taskset -c "$cpus" "$@"
  else
    "$@"
  fi
}

run_oha() {
  local label="$1" url="$2"
  local out rps p50 p99 ok
  out=$(run_pin "$LOAD_CPUS" oha -z "$DURATION" -c "$CONNS" --no-tui "$url" 2>&1)
  rps=$(echo "$out" | awk '/Requests\/sec:/ {print $2}')
  p50=$(echo "$out" | awk '/50\.00% in/ {print $3, $4}')
  p99=$(echo "$out" | awk '/99\.00% in/ {print $3, $4}')
  ok=$(echo "$out" | awk '/\[200\]/ {print $2}')
  printf "%-40s | %10s req/s | p50: %-10s | p99: %-10s | [200]: %s\n" "$label" "$rps" "$p50" "$p99" "$ok"
}

echo ""
echo "=== Uniform Rust Todo Benchmark (SSR · JSON · Static Asset · SQLite) ==="
echo "Server CPUs: $SERVER_CPUS | Load CPUs: $LOAD_CPUS | oha -z $DURATION -c $CONNS"
echo ""

# 1. Native Rust Axum
WORKERS=4 run_pin "$SERVER_CPUS" "$DIR/todo-axum/target/release/todo-axum" 127.0.0.1:39300 >"$LOG_DIR/bench_axum.log" 2>&1 &
PID=$!
for _ in $(seq 1 40); do curl -sf http://127.0.0.1:39300/ >/dev/null 2>&1 && break; sleep 0.2; done
for p in "/" "/api/todos" "/assets/app.css" "/api/todos/db"; do
  run_oha "Native Axum | $p" "http://127.0.0.1:39300${p}"
done
kill "$PID" 2>/dev/null; wait "$PID" 2>/dev/null || true

# 2. Stock Spin vs Fast Spin (WASIp2 + SQLite and WASIp3 + SQLite)
port=39310
for mode in wasip2 wasip3; do
  manifest="$DIR/manifests/${mode}/spin.toml"

  SPIN_DISABLE_FAST_HTTP=1 run_pin "$SERVER_CPUS" "$SPIN" up -f "$manifest" --sqlite "@${SEED}" --listen "127.0.0.1:${port}" >"$LOG_DIR/bench_stock_${mode}.log" 2>&1 &
  PID=$!
  for _ in $(seq 1 60); do curl -sf "http://127.0.0.1:${port}/api/todos/db" >/dev/null 2>&1 && break; sleep 0.25; done
  for p in "/" "/api/todos" "/assets/app.css" "/api/todos/db"; do
    run_oha "Stock Spin (${mode}) | $p" "http://127.0.0.1:${port}${p}"
  done
  kill "$PID" 2>/dev/null; wait "$PID" 2>/dev/null || true
  port=$((port + 1))

  run_pin "$SERVER_CPUS" "$SPIN" up -f "$manifest" --sqlite "@${SEED}" --listen "127.0.0.1:${port}" >"$LOG_DIR/bench_fast_${mode}.log" 2>&1 &
  PID=$!
  for _ in $(seq 1 60); do curl -sf "http://127.0.0.1:${port}/api/todos/db" >/dev/null 2>&1 && break; sleep 0.25; done
  for p in "/" "/api/todos" "/assets/app.css" "/api/todos/db"; do
    run_oha "Fast Spin (${mode}) | $p" "http://127.0.0.1:${port}${p}"
  done
  kill "$PID" 2>/dev/null; wait "$PID" 2>/dev/null || true
  port=$((port + 1))
done
