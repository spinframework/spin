CREATE TABLE IF NOT EXISTS todos (
    id BIGINT PRIMARY KEY,
    title TEXT NOT NULL,
    completed BOOLEAN NOT NULL,
    tag TEXT NOT NULL
);
INSERT INTO todos (id, title, completed, tag) VALUES
    (1, 'Wire VariablesFactor into spin-fast-http', false, 'variables'),
    (2, 'Add WAL and pooled readers to key-value-spin', false, 'kv'),
    (3, 'Pool mysql_async connections per component', false, 'mysql'),
    (4, 'Reuse MultiplexedConnection in outbound-redis', false, 'redis'),
    (5, 'Wire OutboundPgFactor into spin-fast-http', false, 'pg'),
    (6, 'Wire OutboundHttpFactor into spin-fast-http', false, 'http'),
    (7, 'Benchmark unoptimized baselines before coding', true, 'bench'),
    (8, 'Verify CI on macOS and Windows child sessions', true, 'ci')
ON CONFLICT (id) DO NOTHING;
