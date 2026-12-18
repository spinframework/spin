#!/usr/bin/env bash
# Measures fixed WASIp3 invocation cost and logical connection-open cost in
# isolation. Run docker compose and build the components first (or run.sh once).
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$DIR/../.." && pwd)"
SPIN_BIN="${SPIN_BIN:-$ROOT/target/release/spin}"
DURATION="${DURATION:-5s}"
WARMUP="${WARMUP:-1s}"
CONCURRENCY="${CONCURRENCY:-64}"
SERVER_CPUS="${SERVER_CPUS:-0-3}"
LOAD_CPUS="${LOAD_CPUS:-4-7}"
LOG_DIR="$(mktemp -d "${TMPDIR:-/tmp}/spin-probe-bench.XXXXXX")"
PORT_BASE="${PORT_BASE:-62130}"
probe_index=0

run_pin() {
  local cpus="$1"; shift
  if command -v taskset >/dev/null 2>&1; then
    taskset -c "$cpus" "$@"
  else
    "$@"
  fi
}

active_pid=""
cleanup() {
  if [[ -n "$active_pid" ]]; then
    kill -TERM -- "-$active_pid" 2>/dev/null || true
  fi
  jobs -p | xargs -r kill 2>/dev/null || true
  rm -rf "$LOG_DIR"
}
trap cleanup EXIT

probe_one() {
  local name="$1"
  local route="$2"
  local state_dir="$LOG_DIR/state-$name"
  mkdir -p "$state_dir"
  local extra_args=(--state-dir "$state_dir")
  if [ "$name" = "probe-sqlite-open" ]; then
    extra_args+=(--sqlite "@$DIR/seed-sqlite.sql")
  fi

  probe_index=$((probe_index + 1))
  local port=$((PORT_BASE + probe_index))
  if command -v taskset >/dev/null 2>&1; then
    python3 "$DIR/start_session.py" env -u RUST_LOG SPIN_FAST_THREADS=4 SPIN_OUTBOUND_PG_FAST_RECYCLING=1 taskset -c "$SERVER_CPUS" "$SPIN_BIN" up \
      -f "$DIR/manifests/$name/spin.toml" --listen "127.0.0.1:$port" \
      "${extra_args[@]}" >"$LOG_DIR/$name.log" 2>&1 &
  else
    python3 "$DIR/start_session.py" env -u RUST_LOG SPIN_FAST_THREADS=4 SPIN_OUTBOUND_PG_FAST_RECYCLING=1 "$SPIN_BIN" up \
      -f "$DIR/manifests/$name/spin.toml" --listen "127.0.0.1:$port" \
      "${extra_args[@]}" >"$LOG_DIR/$name.log" 2>&1 &
  fi
  local pid=$!
  local url="http://127.0.0.1:$port/$route"
  active_pid="$pid"
  echo "--- $name ($url) ---"
  if ! run_pin "$LOAD_CPUS" python3 "$DIR/http_bench.py" "$url" "$WARMUP" "$DURATION" "$CONCURRENCY"; then
    sed -n '1,20p' "$LOG_DIR/$name.log" >&2
    return 1
  fi
  kill -0 "$pid"
  kill -TERM -- "-$pid" 2>/dev/null || true
  pkill -P "$pid" 2>/dev/null || true
  kill "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
  for _ in $(seq 1 50); do
    pgrep -g "$pid" >/dev/null 2>&1 || break
    sleep 0.1
  done
  pkill -KILL -g "$pid" 2>/dev/null || true
  for _ in $(seq 1 20); do
    pgrep -g "$pid" >/dev/null 2>&1 || break
    sleep 0.1
  done
  active_pid=""
  sleep 0.2
}

probe_one probe-noop noop
probe_one probe-variables1 variables
probe_one probe-kv-open kv
probe_one probe-sqlite-open sqlite
probe_one probe-pg-open pg
probe_one probe-mysql-open mysql
probe_one probe-redis-open redis
