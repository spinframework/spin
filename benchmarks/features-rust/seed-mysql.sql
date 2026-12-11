CREATE TABLE IF NOT EXISTS todos (
    id BIGINT PRIMARY KEY,
    title VARCHAR(255) NOT NULL,
    completed TINYINT(1) NOT NULL,
    tag VARCHAR(64) NOT NULL
);
INSERT IGNORE INTO todos (id, title, completed, tag) VALUES
    (1, 'Wire VariablesFactor into spin-fast-http', 0, 'variables'),
    (2, 'Add WAL and pooled readers to key-value-spin', 0, 'kv'),
    (3, 'Pool mysql_async connections per component', 0, 'mysql'),
    (4, 'Reuse MultiplexedConnection in outbound-redis', 0, 'redis'),
    (5, 'Wire OutboundPgFactor into spin-fast-http', 0, 'pg'),
    (6, 'Wire OutboundHttpFactor into spin-fast-http', 0, 'http'),
    (7, 'Benchmark unoptimized baselines before coding', 1, 'bench'),
    (8, 'Verify CI on macOS and Windows child sessions', 1, 'ci');
