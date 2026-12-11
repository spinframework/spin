#!/usr/bin/env bash
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$DIR/../.." && pwd)"
SPIN_BIN="${SPIN_BIN:-$ROOT/target/release/spin}"
DURATION="${DURATION:-5s}"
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

cleanup() {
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

echo "=== 5. Starting local upstream server (127.0.0.1:39409) ==="
WORKERS=2 run_pin "$LOAD_CPUS" "$DIR/features-axum/target/release/features-axum" 127.0.0.1:39409 --upstream >"$LOG_DIR/upstream.log" 2>&1 &
UPSTREAM_PID=$!
sleep 0.5
curl -sf http://127.0.0.1:39409/ping >/dev/null

bench_url() {
  local label="$1"
  local url="$2"
  curl -sf "$url" >/dev/null
  echo "--- $label ($url) ---"
  run_pin "$LOAD_CPUS" oha -z "$DURATION" -c "$CONCURRENCY" --no-tui "$url" | grep -E "Requests/sec:|50\.00%|99\.00%|\[200\]"
}

echo ""
echo "================ NATIVE AXUM ================"
WORKERS=4 \
  SQLITE_DB="$SQLITE_DB" \
  KV_DB="$KV_DB" \
  PG_URL="postgres://bench:bench@127.0.0.1:55432/bench" \
  MYSQL_URL="mysql://bench:bench@127.0.0.1:53306/bench" \
  REDIS_URL="redis://127.0.0.1:56379" \
  UPSTREAM_URL="http://127.0.0.1:39409/ping" \
  run_pin "$SERVER_CPUS" "$DIR/features-axum/target/release/features-axum" 127.0.0.1:39400 >"$LOG_DIR/axum.log" 2>&1 &
AXUM_PID=$!
for _ in $(seq 1 30); do curl -sf http://127.0.0.1:39400/variables >/dev/null && break; sleep 0.2; done
for route in variables kv sqlite pg mysql redis outbound-http; do
  bench_url "Axum /$route" "http://127.0.0.1:39400/$route"
done
kill "$AXUM_PID" 2>/dev/null || true
wait "$AXUM_PID" 2>/dev/null || true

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
      SPIN_DISABLE_FAST_HTTP=1 run_pin "$SERVER_CPUS" "$SPIN_BIN" up \
        -f "$DIR/manifests/$feat/spin.toml" --listen "127.0.0.1:$port" \
        "${extra_args[@]}" >"$LOG_DIR/spin_${feat}_${disable_fast}.log" 2>&1 &
    else
      run_pin "$SERVER_CPUS" "$SPIN_BIN" up \
        -f "$DIR/manifests/$feat/spin.toml" --listen "127.0.0.1:$port" \
        "${extra_args[@]}" >"$LOG_DIR/spin_${feat}_${disable_fast}.log" 2>&1 &
    fi
    local pid=$!
    for _ in $(seq 1 80); do
      if curl -sf "http://127.0.0.1:$port/$feat" >/dev/null 2>&1; then
        break
      fi
      sleep 0.25
    done
    bench_url "$mode_name /$feat" "http://127.0.0.1:$port/$feat"
    pkill -P "$pid" 2>/dev/null || true
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  done
}

bench_spin_mode "Stock Spin" 1 39410
bench_spin_mode "Fast Spin (Current Main)" 0 39420

bench_redis_trigger() {
  local mode_name="$1"
  local max_conc="$2"
  echo ""
  echo "================ $mode_name (Redis Trigger) ================"
  if [ -n "$max_conc" ]; then
    SPIN_REDIS_MAX_CONCURRENCY="$max_conc" run_pin "$SERVER_CPUS" "$SPIN_BIN" up \
      -f "$DIR/manifests/redis-trigger/spin.toml" >"$LOG_DIR/spin_redis_trigger_${max_conc}.log" 2>&1 &
  else
    run_pin "$SERVER_CPUS" "$SPIN_BIN" up \
      -f "$DIR/manifests/redis-trigger/spin.toml" >"$LOG_DIR/spin_redis_trigger_default.log" 2>&1 &
  fi
  local pid=$!
  sleep 2
  run_pin "$LOAD_CPUS" python3 - <<'PY'
import socket, time

N = 10000
s = socket.create_connection(("127.0.0.1", 56379))

def cmd(*args):
    buf = f"*{len(args)}\r\n".encode()
    for a in args:
        b = a.encode() if isinstance(a, str) else a
        buf += f"${len(b)}\r\n".encode() + b + b"\r\n"
    s.sendall(buf)

def read_int_reply(sock, count):
    data = b""
    lines = 0
    while lines < count:
        chunk = sock.recv(65536)
        if not chunk:
            break
        data += chunk
        lines = data.count(b"\r\n")

pipe = b"".join(f"*3\r\n$7\r\nPUBLISH\r\n$13\r\nbench:trigger\r\n$6\r\nwarmup\r\n".encode() for _ in range(100))
s.sendall(pipe)
read_int_reply(s, 100)
time.sleep(0.5)

cmd("SET", "bench:redis_trigger_count", "0")
s.recv(1024)

t0 = time.perf_counter()
pipe = b"".join(
    f"*3\r\n$7\r\nPUBLISH\r\n$13\r\nbench:trigger\r\n${len(f'msg-{i}')}\r\nmsg-{i}\r\n".encode()
    for i in range(N)
)
s.sendall(pipe)
read_int_reply(s, N)

while True:
    cmd("GET", "bench:redis_trigger_count")
    resp = s.recv(1024)
    parts = resp.split(b"\r\n")
    if len(parts) >= 2 and parts[1].isdigit() and int(parts[1]) >= N:
        t1 = time.perf_counter()
        print(f"  Redis Trigger: {N} msgs in {t1 - t0:.4f}s => {N / (t1 - t0):.1f} msg/s")
        break
    time.sleep(0.002)
PY
  kill "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
}

bench_redis_trigger "Serial Redis Trigger (SPIN_REDIS_MAX_CONCURRENCY=1)" 1
bench_redis_trigger "Concurrent Redis Trigger (Default)" ""

kill "$UPSTREAM_PID" 2>/dev/null || true
