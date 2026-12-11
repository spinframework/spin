CREATE TABLE IF NOT EXISTS todos (id INTEGER PRIMARY KEY, title TEXT NOT NULL, completed INTEGER NOT NULL, tag TEXT NOT NULL);
DELETE FROM todos;
INSERT INTO todos (id, title, completed, tag) VALUES
  (1, 'Build share-nothing per-core HTTP/1.1 engine', 1, 'runtime'),
  (2, 'Add warm Wasmtime pooling allocator + AOT .cwasm cache', 1, 'wasmtime'),
  (3, 'Accelerate Mailbox v2 zero-copy framing', 1, 'mailbox'),
  (4, 'Optimize standard WASIp2 header buffer reuse & SIMD parsing', 1, 'wasip2'),
  (5, 'Batch persistent WASIp3 run_concurrent actor loop', 1, 'wasip3'),
  (6, 'Add per-instance ChaCha20 WorkerRng CSPRNG', 1, 'perf'),
  (7, 'Implement lean:crypto/v1 host-accelerated SHA256/HMAC/AES', 1, 'crypto'),
  (8, 'Support HTTP/2 (h2/h2c), bounded SSE streaming, and gzip', 1, 'http2'),
  (9, 'Run 4-vCPU pinned apples-to-apples Rust Todo benchmark', 0, 'bench'),
  (10, 'Evaluate fast-path SQLite support in spin-fast-http', 0, 'sqlite'),
  (11, 'Validate SpinKube containerd-shim-spin deployment', 0, 'k8s'),
  (12, 'Publish benchmark results comparing Stock Spin, Fork & ntex', 0, 'release');
