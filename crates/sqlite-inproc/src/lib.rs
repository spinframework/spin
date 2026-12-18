use std::{
    path::PathBuf,
    sync::OnceLock,
    sync::atomic::{AtomicBool, Ordering},
    sync::{Arc, Mutex},
};

use anyhow::Context as _;
use async_trait::async_trait;
use spin_factor_sqlite::{Connection, QueryAsyncResult};
use spin_world::spin::sqlite3_1_0::sqlite;
use spin_world::spin::sqlite3_1_0::sqlite::{self as v3};

/// The location of an in-process sqlite database.
#[derive(Debug, Clone)]
pub enum InProcDatabaseLocation {
    /// An in-memory sqlite database.
    InMemory,
    /// The path to the sqlite database.
    Path(PathBuf),
}

impl InProcDatabaseLocation {
    /// Convert an optional path to a database location.
    ///
    /// Ensures that the parent directory of the database exists. If path is None, then an in memory
    /// database will be used.
    pub fn from_path(path: Option<PathBuf>) -> anyhow::Result<Self> {
        match path {
            Some(path) => {
                // Create the store's parent directory if necessary
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).with_context(|| {
                        format!(
                            "failed to create sqlite database directory '{}'",
                            parent.display()
                        )
                    })?;
                }
                Ok(Self::Path(path))
            }
            None => Ok(Self::InMemory),
        }
    }
}

/// Bounded pool of idle file-backed [`rusqlite::Connection`] handles.
///
/// Reusing clean autocommit connections avoids reopening the SQLite file and
/// reparsing `sqlite_master` on every request while keeping `prepare_cached`
/// statements warm. Connections that executed session-mutating statements
/// (`ATTACH`, `PRAGMA`, `TEMP`/`TEMPORARY`, `execute_batch`) or are left inside
/// an open transaction (`!is_autocommit()`) are dropped instead of returned.
pub struct InProcConnectionPool {
    idle: Mutex<Vec<Arc<Mutex<rusqlite::Connection>>>>,
    max_idle: usize,
}

impl Default for InProcConnectionPool {
    fn default() -> Self {
        Self::new(32)
    }
}

impl InProcConnectionPool {
    pub fn new(max_idle: usize) -> Self {
        Self {
            idle: Mutex::new(Vec::with_capacity(max_idle.min(16))),
            max_idle,
        }
    }

    fn take(&self) -> Option<Arc<Mutex<rusqlite::Connection>>> {
        self.idle.lock().ok()?.pop()
    }

    fn put(&self, conn: Arc<Mutex<rusqlite::Connection>>) {
        if let Ok(mut idle) = self.idle.lock()
            && idle.len() < self.max_idle
        {
            idle.push(conn);
        }
    }
}

/// Returns true if a SQL statement may mutate connection-scoped session state
/// (temp tables, attached databases, or connection pragmas).
fn query_mutates_session_state(query: &str) -> bool {
    let bytes = query.as_bytes();
    // Fast case-insensitive substring check without allocating a lowercase copy.
    fn contains_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
        haystack
            .windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle))
    }
    contains_ascii_ci(bytes, b"pragma")
        || contains_ascii_ci(bytes, b"attach")
        || contains_ascii_ci(bytes, b"temp")
}

/// A connection to a sqlite database
pub struct InProcConnection {
    location: InProcDatabaseLocation,
    allow_attach_file: bool,
    connection: OnceLock<Arc<Mutex<rusqlite::Connection>>>,
    pool: Option<Arc<InProcConnectionPool>>,
    dirty: AtomicBool,
}

impl Drop for InProcConnection {
    fn drop(&mut self) {
        let Some(pool) = self.pool.take() else {
            return;
        };
        if self.dirty.load(Ordering::Relaxed)
            || !matches!(self.location, InProcDatabaseLocation::Path(_))
        {
            return;
        }
        let Some(conn) = self.connection.take() else {
            return;
        };
        // Only recycle if no other clone holds the Arc, no transaction is open,
        // and no writes mutated connection-level counters (changes / last_insert_rowid).
        let can_recycle = Arc::strong_count(&conn) == 1
            && conn.lock().is_ok_and(|guard| {
                guard.is_autocommit() && guard.changes() == 0 && guard.last_insert_rowid() == 0
            });
        if can_recycle {
            pool.put(conn);
        }
    }
}

impl InProcConnection {
    pub fn new(
        location: InProcDatabaseLocation,
        allow_attach_file: bool,
    ) -> Result<Self, sqlite::Error> {
        Ok(Self {
            location,
            allow_attach_file,
            connection: OnceLock::new(),
            pool: None,
            dirty: AtomicBool::new(false),
        })
    }

    pub fn new_pooled(
        location: InProcDatabaseLocation,
        allow_attach_file: bool,
        pool: Arc<InProcConnectionPool>,
    ) -> Result<Self, sqlite::Error> {
        let use_pool = matches!(location, InProcDatabaseLocation::Path(_)) && !allow_attach_file;
        Ok(Self {
            location,
            allow_attach_file,
            connection: OnceLock::new(),
            pool: use_pool.then_some(pool),
            dirty: AtomicBool::new(false),
        })
    }

    pub fn db_connection(&self) -> Result<Arc<Mutex<rusqlite::Connection>>, sqlite::Error> {
        if let Some(c) = self.connection.get() {
            return Ok(c.clone());
        }
        // Try a warm pooled connection first before opening a new file descriptor.
        let new = match self.pool.as_ref().and_then(|p| p.take()) {
            Some(pooled) => pooled,
            None => self.create_connection()?,
        };
        Ok(self.connection.get_or_init(|| new)).cloned()
    }

    fn create_connection(&self) -> Result<Arc<Mutex<rusqlite::Connection>>, sqlite::Error> {
        let mut connection = match &self.location {
            InProcDatabaseLocation::InMemory => rusqlite::Connection::open_in_memory(),
            InProcDatabaseLocation::Path(path) => rusqlite::Connection::open(path),
        }
        .map_err(|e| sqlite::Error::Io(e.to_string()))?;

        if matches!(self.location, InProcDatabaseLocation::Path(_)) {
            let _ = connection.busy_timeout(std::time::Duration::from_secs(5));
            // Enable WAL + relaxed sync + memory temp store + mmap on file-backed DBs for
            // concurrent multi-core reads without writer stalls; ignore errors on read-only DBs.
            let _ = connection.execute_batch(
                "PRAGMA journal_mode = WAL;\
                 PRAGMA synchronous = NORMAL;\
                 PRAGMA temp_store = MEMORY;\
                 PRAGMA mmap_size = 268435456;",
            );
        }

        // fts3_tokenizer() reads and installs raw native pointers when given bound
        // parameters, which guests control. It must be removed from the connection
        // rather than denied by the authorizer, because some contexts (e.g. CHECK
        // constraints on TEMP tables) are compiled without consulting the authorizer.
        for n_arg in [1, 2] {
            connection
                .remove_function("fts3_tokenizer", n_arg)
                .map_err(|e| sqlite::Error::Io(e.to_string()))?;
        }

        // Defensive mode makes virtual table shadow tables (e.g. FTS5's `_data`)
        // read-only to ordinary SQL. SQLite trusts their contents, so guest writes to
        // them can corrupt host memory.
        connection
            .set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)
            .map_err(|e| sqlite::Error::Io(e.to_string()))?;

        let allow_attach_file = self.allow_attach_file;
        // SAFETY: the authorizer is owned by this connection and only invoked by
        // SQLite while preparing statements on it, so the handle is valid whenever
        // the closure runs.
        let db = DbHandle(unsafe { connection.handle() });
        connection
            .authorizer(Some(move |ctx: rusqlite::hooks::AuthContext<'_>| {
                use rusqlite::hooks::{AuthAction, Authorization};
                match ctx.action {
                    // If not allowed to attach files: deny attaching files except
                    // tempfile ("") and in-memory (":memory:") databases [two cases]
                    AuthAction::Attach { filename }
                        if !allow_attach_file && !matches!(filename, "" | ":memory:") =>
                    {
                        Authorization::Deny
                    }
                    // This is the attach case if the file is passed as a parameter -
                    // rusqlite doesn't translate it to the typed Attach in this case
                    AuthAction::Unknown { code, .. }
                        if !allow_attach_file && code == rusqlite::ffi::SQLITE_ATTACH =>
                    {
                        Authorization::Deny
                    }
                    // Always deny unsafe pragmas
                    AuthAction::Pragma {
                        pragma_name,
                        pragma_value: Some(_),
                    } if is_unsafe_pragma(pragma_name) => Authorization::Deny,
                    // Defensive mode lets SQL compiled while another statement is
                    // running (i.e. a virtual table's own SQL) write to shadow tables.
                    // Deny writes from guest triggers compiled in that context, so a
                    // trigger on a table a virtual table writes to can't bypass it.
                    AuthAction::Insert { .. }
                    | AuthAction::Update { .. }
                    | AuthAction::Delete { .. }
                        if ctx.accessor.is_some() && db.any_statement_running() =>
                    {
                        Authorization::Deny
                    }
                    _ => Authorization::Allow,
                }
            }))
            .map_err(|e| sqlite::Error::Io(e.to_string()))?;

        Ok(Arc::new(Mutex::new(connection)))
    }
}

/// A raw connection handle that can be captured by the (`Send`) authorizer.
struct DbHandle(*mut rusqlite::ffi::sqlite3);

// SAFETY: the handle is only used from the authorizer, which SQLite invokes on
// whichever thread is currently using the (mutex-guarded) connection.
unsafe impl Send for DbHandle {}

impl DbHandle {
    /// Returns true if any statement on the connection is mid-execution.
    fn any_statement_running(&self) -> bool {
        // SAFETY: see `DbHandle`; these only read the connection's statement list.
        unsafe {
            let mut stmt = rusqlite::ffi::sqlite3_next_stmt(self.0, std::ptr::null_mut());
            while !stmt.is_null() {
                if rusqlite::ffi::sqlite3_stmt_busy(stmt) != 0 {
                    return true;
                }
                stmt = rusqlite::ffi::sqlite3_next_stmt(self.0, stmt);
            }
        }
        false
    }
}

#[async_trait]
impl Connection for InProcConnection {
    async fn query(
        &self,
        query: &str,
        parameters: Vec<sqlite::Value>,
        max_result_bytes: usize,
    ) -> Result<sqlite::QueryResult, sqlite::Error> {
        if query_mutates_session_state(query) {
            self.dirty.store(true, Ordering::Relaxed);
        }
        let connection = self.db_connection()?;
        let query = query.to_owned();
        // Tell the tokio runtime that we're going to block while making the query
        tokio::task::spawn_blocking(move || {
            execute_query(&connection, &query, parameters, max_result_bytes)
        })
        .await
        .context("internal runtime error")
        .map_err(|e| sqlite::Error::Io(e.to_string()))?
    }

    async fn query_async(
        &self,
        query: &str,
        parameters: Vec<v3::Value>,
        max_result_bytes: usize,
    ) -> Result<QueryAsyncResult, v3::Error> {
        if query_mutates_session_state(query) {
            self.dirty.store(true, Ordering::Relaxed);
        }
        let connection = self.db_connection()?;
        execute_query_async(connection, query, parameters, max_result_bytes).await
    }

    async fn execute_batch(&self, statements: &str) -> anyhow::Result<()> {
        self.dirty.store(true, Ordering::Relaxed);
        let connection = self.db_connection()?;
        let statements = statements.to_owned();
        tokio::task::spawn_blocking(move || {
            let conn = connection.lock().unwrap();
            conn.execute_batch(&statements)
                .context("failed to execute batch statements")
        })
        .await?
        .context("failed to spawn blocking task")?;
        Ok(())
    }

    async fn changes(&self) -> Result<u64, sqlite::Error> {
        let connection = self.db_connection()?;
        let conn = connection.lock().unwrap();
        Ok(conn.changes())
    }

    async fn last_insert_rowid(&self) -> Result<i64, sqlite::Error> {
        let connection = self.db_connection()?;
        let conn = connection.lock().unwrap();
        Ok(conn.last_insert_rowid())
    }

    fn summary(&self) -> Option<String> {
        Some(match &self.location {
            InProcDatabaseLocation::InMemory => "a temporary in-memory database".to_string(),
            InProcDatabaseLocation::Path(path) => format!("\"{}\"", path.display()),
        })
    }
}

fn io_error_v3(err: rusqlite::Error) -> v3::Error {
    v3::Error::Io(err.to_string())
}

fn convert_row(
    row: &rusqlite::Row,
    max_result_bytes: usize,
) -> Result<sqlite::RowResult, sqlite::Error> {
    let mut byte_count = 0;
    convert_row_capped(row, &mut byte_count, max_result_bytes)
}

fn convert_row_capped(
    row: &rusqlite::Row,
    curr_result_bytes: &mut usize,
    max_result_bytes: usize,
) -> Result<sqlite::RowResult, sqlite::Error> {
    use rusqlite::types::FromSql;

    let mut values = vec![];
    for column in 0.. {
        let value_ref = row.get_ref(column);
        if let Err(rusqlite::Error::InvalidColumnIndex(_)) = value_ref {
            break;
        }
        let value_ref = value_ref.map_err(io_error_v3)?;
        let predicted_size = predicted_size(value_ref);

        *curr_result_bytes += predicted_size;
        if *curr_result_bytes > max_result_bytes {
            return Err(sqlite::Error::Io(format!(
                "query result exceeds limit of {max_result_bytes} bytes"
            )));
        }

        let value = ValueWrapper::column_result(value_ref)
            .map_err(|e| io_error_v3(rusqlite::Error::from(e)))?;
        let value = value.0;

        values.push(value);
    }
    Ok(sqlite::RowResult { values })
}

// This function lives outside the query function to make it more readable.
fn execute_query(
    connection: &Mutex<rusqlite::Connection>,
    query: &str,
    parameters: Vec<sqlite::Value>,
    max_result_bytes: usize,
) -> Result<sqlite::QueryResult, sqlite::Error> {
    let conn = connection.lock().unwrap();
    let mut statement = conn
        .prepare_cached(query)
        .map_err(|e| sqlite::Error::Io(e.to_string()))?;
    let columns = statement.column_names().map(ToOwned::to_owned).collect();
    let mut byte_count = std::mem::size_of::<sqlite::QueryResult>();

    let convert_checked = |row: &rusqlite::Row| {
        // See docs on SqliteErrorConv for why we need the map_err
        convert_row_capped(row, &mut byte_count, max_result_bytes).map_err(SqliteErrorConv)
    };

    let params = rusqlite::params_from_iter(convert_data(parameters.into_iter()));
    let rows = statement.query(params).map_err(io_error_v3)?;
    let rows = rows
        .and_then(convert_checked)
        .collect::<Result<Vec<_>, _>>()?;

    Ok(sqlite::QueryResult { columns, rows })
}

// This function lives outside the host to make it more testable.
async fn execute_query_async(
    connection: Arc<Mutex<rusqlite::Connection>>,
    query: &str,
    parameters: Vec<v3::Value>,
    max_result_bytes: usize,
) -> Result<QueryAsyncResult, v3::Error> {
    const INLINE_ROW_LIMIT: usize = 64;

    // Fast path: if the connection lock is immediately available and the
    // prepared statement is read-only and finishes within `INLINE_ROW_LIMIT`
    // rows, avoid a `tokio::task::spawn_blocking` thread-pool hop entirely.
    if let Ok(conn) = connection.try_lock()
        && let Ok(mut statement) = conn.prepare_cached(query)
        && statement.readonly()
    {
        let columns: Vec<_> = statement.column_names().map(ToOwned::to_owned).collect();
        let mut buffered = Vec::with_capacity(16);
        let mut inline_complete = true;
        let mut inline_err: Option<v3::Error> = None;
        match statement.query(rusqlite::params_from_iter(convert_data(
            parameters.iter().cloned(),
        ))) {
            Ok(mut rows) => loop {
                match rows.next().map_err(io_error_v3) {
                    Ok(None) => break,
                    Ok(Some(r)) => {
                        if buffered.len() >= INLINE_ROW_LIMIT {
                            inline_complete = false;
                            break;
                        }
                        match convert_row(r, max_result_bytes) {
                            Ok(row) => buffered.push(row),
                            Err(e) => {
                                inline_err = Some(e);
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        inline_err = Some(e);
                        break;
                    }
                }
            },
            Err(e) => {
                inline_err = Some(io_error_v3(e));
            }
        }
        if inline_complete {
            let (rows_tx, rows_rx) = tokio::sync::mpsc::channel(buffered.len().max(1));
            let (err_tx, err_rx) = tokio::sync::oneshot::channel();
            for row in buffered {
                let _ = rows_tx.try_send(row);
            }
            let _ = err_tx.send(match inline_err {
                Some(e) => Err(e),
                None => Ok(()),
            });
            return Ok(QueryAsyncResult {
                columns,
                rows: rows_rx,
                error: err_rx,
            });
        }
    }

    let query = query.to_owned();

    let (cols_tx, cols_rx) = tokio::sync::oneshot::channel();
    let (rows_tx, rows_rx) = tokio::sync::mpsc::channel(64);
    let (err_tx, err_rx) = tokio::sync::oneshot::channel();

    let the_work = move || {
        let conn = connection.lock().unwrap();
        let mut statement = match conn.prepare_cached(&query) {
            Ok(s) => s,
            Err(e) => {
                _ = cols_tx.send(Default::default());
                return Err(io_error_v3(e));
            }
        };
        let columns: Vec<_> = statement.column_names().map(ToOwned::to_owned).collect();
        cols_tx
            .send(columns)
            .map_err(|_| v3::Error::Io("column send error".into()))?;

        let mut rows = statement
            .query(rusqlite::params_from_iter(convert_data(
                parameters.into_iter(),
            )))
            .map_err(io_error_v3)?;

        loop {
            let row = match rows.next().map_err(io_error_v3)? {
                None => break,
                Some(r) => r,
            };

            let row = convert_row(row, max_result_bytes)?;

            rows_tx
                .blocking_send(row)
                .map_err(|_| v3::Error::Io("row send error".into()))?;
        }

        Ok(())
    };
    tokio::task::spawn_blocking(move || {
        let res = the_work();
        _ = err_tx.send(res);
    });

    let columns = cols_rx.await.map_err(|e| v3::Error::Io(e.to_string()))?;

    Ok(QueryAsyncResult {
        columns,
        rows: rows_rx,
        error: err_rx,
    })
}

fn predicted_size<'a>(value: rusqlite::types::ValueRef<'a>) -> usize {
    let enum_size = std::mem::size_of::<sqlite::Value>();
    match value {
        rusqlite::types::ValueRef::Null
        | rusqlite::types::ValueRef::Integer(_)
        | rusqlite::types::ValueRef::Real(_) => enum_size,
        rusqlite::types::ValueRef::Text(items) | rusqlite::types::ValueRef::Blob(items) => {
            enum_size + items.len()
        }
    }
}

fn convert_data(
    arguments: impl Iterator<Item = sqlite::Value>,
) -> impl Iterator<Item = rusqlite::types::Value> {
    arguments.map(|a| match a {
        sqlite::Value::Null => rusqlite::types::Value::Null,
        sqlite::Value::Integer(i) => rusqlite::types::Value::Integer(i),
        sqlite::Value::Real(r) => rusqlite::types::Value::Real(r),
        sqlite::Value::Text(t) => rusqlite::types::Value::Text(t),
        sqlite::Value::Blob(b) => rusqlite::types::Value::Blob(b),
    })
}

// A wrapper around sqlite::Value so that we can convert from rusqlite ValueRef
struct ValueWrapper(sqlite::Value);

impl rusqlite::types::FromSql for ValueWrapper {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        let value = match value {
            rusqlite::types::ValueRef::Null => sqlite::Value::Null,
            rusqlite::types::ValueRef::Integer(i) => sqlite::Value::Integer(i),
            rusqlite::types::ValueRef::Real(f) => sqlite::Value::Real(f),
            rusqlite::types::ValueRef::Text(t) => {
                sqlite::Value::Text(String::from_utf8(t.to_vec()).unwrap())
            }
            rusqlite::types::ValueRef::Blob(b) => sqlite::Value::Blob(b.to_vec()),
        };
        Ok(ValueWrapper(value))
    }
}

/// A wrapper around sqlite::Error which is in this crate so we can
/// put `From<rusqlite::Error>` on it. The only reason it exists is to
/// thwart the orphan rule, which is in turn needed for `Rows::and_then`
/// to be an iterator.
struct SqliteErrorConv(sqlite::Error);

impl From<rusqlite::Error> for SqliteErrorConv {
    fn from(value: rusqlite::Error) -> Self {
        Self(io_error_v3(value))
    }
}

impl From<SqliteErrorConv> for sqlite::Error {
    fn from(value: SqliteErrorConv) -> Self {
        value.0
    }
}

const UNSAFE_PRAGMAS: &[&str] = &[
    "data_store_directory",
    "hard_heap_limit",
    "soft_heap_limit",
    "temp_store_directory",
];

fn is_unsafe_pragma(pragma_name: &str) -> bool {
    UNSAFE_PRAGMAS
        .iter()
        .any(|p| p.eq_ignore_ascii_case(pragma_name))
}

#[cfg(test)]
mod test {
    use super::*;

    fn make_bloaty_table() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute("CREATE TABLE bloaty(f1 TEXT, f2 TEXT, f3 TEXT)", [])
            .unwrap();

        for index in 0..10_000 {
            let f1 = format!("abcdefghijklm{index}");
            let f2 = f1.clone();
            let f3 = f1.clone();
            // This should result in about 150 bytes per row: ~51 bytes of text plus 96 for
            // three instances of Value
            conn.execute(
                "INSERT INTO bloaty(f1, f2, f3) VALUES (?, ?, ?)",
                rusqlite::params![f1, f2, f3],
            )
            .unwrap();
        }

        conn
    }

    fn make_typey_table() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute(
            "CREATE TABLE typey(f1 INTEGER, f2 READ, f3 TEXT, f4 BLOB)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO typey(f1, f2, f3, f4) VALUES (?, ?, ?, ?)",
            rusqlite::params![123, 123.45, "biscuits", b"moar biscuits"],
        )
        .unwrap();

        conn
    }

    async fn discard_rows(mut res: QueryAsyncResult) -> Result<(), sqlite::Error> {
        // drain rows to completion
        while res.rows.recv().await.is_some() {}
        // return the error
        res.error.await.expect("error future should be received")
    }

    #[test]
    fn sync_query_respects_max_bytes() {
        let conn = make_bloaty_table();

        let mx = Mutex::new(conn);
        let res = execute_query(&mx, "SELECT * FROM bloaty", vec![], 1_400_000);
        assert!(res.is_err());
        assert!(
            res.err()
                .unwrap()
                .to_string()
                .contains("exceeds limit of 1400000 bytes")
        );

        let res = execute_query(&mx, "SELECT * FROM bloaty", vec![], 1_800_000);
        assert!(res.is_ok());
    }

    #[tokio::test]
    async fn async_query_respects_max_bytes_per_row() {
        let conn = make_bloaty_table();

        let mx = Arc::new(Mutex::new(conn));
        let res = execute_query_async(mx.clone(), "SELECT * FROM bloaty", vec![], 120)
            .await
            .expect("query should have succeeded");

        let err = discard_rows(res).await;
        assert!(err.is_err());
        assert!(
            err.err()
                .unwrap()
                .to_string()
                .contains("exceeds limit of 120 bytes")
        );

        let res = execute_query_async(mx.clone(), "SELECT * FROM bloaty", vec![], 200)
            .await
            .expect("query should have succeeded");
        let err = discard_rows(res).await;
        assert!(err.is_ok());
    }

    fn assert_function_missing(err: &rusqlite::Error) {
        let msg = err.to_string();
        assert!(
            msg.contains("no such function") || msg.contains("unknown function"),
            "{msg}"
        );
    }

    #[test]
    fn fts3_tokenizer_is_unavailable() {
        let conn = InProcConnection::new(InProcDatabaseLocation::InMemory, false).unwrap();
        let conn = conn.db_connection().unwrap();
        let conn = conn.lock().unwrap();

        // Leak attempt: one-arg form with a bound parameter returns a module pointer.
        let err = conn
            .query_row("SELECT fts3_tokenizer(?)", ["simple"], |r| {
                r.get::<_, Vec<u8>>(0)
            })
            .unwrap_err();
        assert_function_missing(&err);

        // Install attempt: two-arg form with bound parameters registers a pointer.
        let err = conn
            .execute(
                "SELECT fts3_tokenizer(?, ?)",
                rusqlite::params!["fake", vec![0u8; 8]],
            )
            .unwrap_err();
        assert_function_missing(&err);

        // Authorizer-bypass route: CHECK constraint added to a TEMP table.
        let err = conn
            .execute_batch(
                "CREATE TEMP TABLE t(a);
                 ALTER TABLE t ADD COLUMN b CHECK (fts3_tokenizer('simple') IS NOT NULL);
                 INSERT INTO t(a) VALUES (1);",
            )
            .unwrap_err();
        assert_function_missing(&err);

        // FTS itself still works with built-in tokenizers.
        conn.execute_batch(
            "CREATE VIRTUAL TABLE docs USING fts4(body, tokenize=porter);
             INSERT INTO docs(body) VALUES ('hello world');",
        )
        .unwrap();
        let n: i64 = conn
            .query_row(
                "SELECT count(*) FROM docs WHERE docs MATCH 'hello'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
    }

    fn fts5_data(conn: &rusqlite::Connection) -> Vec<(i64, Vec<u8>)> {
        conn.prepare("SELECT id, block FROM f_data ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn shadow_tables_are_read_only() {
        let conn = InProcConnection::new(InProcDatabaseLocation::InMemory, false).unwrap();
        let conn = conn.db_connection().unwrap();
        let conn = conn.lock().unwrap();

        // Set up a trigger fired by a virtual table's own SQL: pre-create FTS4's
        // `_stat` table with a trigger before the FTS4 table adopts it, so FTS4's
        // internal `REPLACE INTO s_stat` fires it. The trigger targets FTS5's
        // `f_data` before `f` exists, so SQLite can't reject it at creation time.
        conn.execute_batch(
            "CREATE TABLE s_stat(id INTEGER PRIMARY KEY, value BLOB);
             CREATE TRIGGER t AFTER INSERT ON s_stat BEGIN
                 UPDATE f_data SET block = x'00';
             END;
             CREATE VIRTUAL TABLE s USING fts4(x);
             CREATE VIRTUAL TABLE f USING fts5(x);
             INSERT INTO f(x) VALUES ('hello world');",
        )
        .unwrap();
        let before = fts5_data(&conn);

        // Direct writes to shadow tables are rejected.
        let err = conn
            .execute("UPDATE f_data SET block = x'00'", [])
            .unwrap_err();
        assert!(err.to_string().contains("may not be modified"), "{err}");
        assert_eq!(before, fts5_data(&conn));

        // So are writes from the trigger.
        let err = conn
            .execute("INSERT INTO s(x) VALUES ('boom')", [])
            .unwrap_err();
        assert!(err.to_string().contains("authorization denied"), "{err}");
        assert_eq!(before, fts5_data(&conn));

        // FTS still works.
        conn.execute("INSERT INTO f(x) VALUES ('more')", [])
            .unwrap();
        let n: i64 = conn
            .query_row("SELECT count(*) FROM f WHERE f MATCH 'hello'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn ordinary_triggers_still_work() {
        let conn = InProcConnection::new(InProcDatabaseLocation::InMemory, false).unwrap();
        let conn = conn.db_connection().unwrap();
        let conn = conn.lock().unwrap();

        conn.execute_batch(
            "CREATE TABLE notes(body TEXT);
             CREATE TABLE audit(n INTEGER);
             CREATE VIRTUAL TABLE idx4 USING fts4(body);
             CREATE VIRTUAL TABLE idx5 USING fts5(body);
             CREATE TRIGGER tn AFTER INSERT ON notes BEGIN
                 INSERT INTO audit(n) VALUES (1);
                 INSERT INTO idx4(body) VALUES (new.body);
                 INSERT INTO idx5(body) VALUES (new.body);
             END;
             INSERT INTO notes(body) VALUES ('hello world');",
        )
        .unwrap();
        let counts: (i64, i64, i64) = conn
            .query_row(
                "SELECT (SELECT count(*) FROM audit),
                        (SELECT count(*) FROM idx4 WHERE idx4 MATCH 'hello'),
                        (SELECT count(*) FROM idx5 WHERE idx5 MATCH 'hello')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(counts, (1, 1, 1));
    }

    #[test]
    fn types_are_inferred() {
        let conn = make_typey_table();

        let mx = Arc::new(Mutex::new(conn));
        let res = execute_query(&mx, "SELECT f1, f2, f3, f4 FROM typey", vec![], 1000).unwrap();

        assert!(matches!(res.rows[0].values[0], sqlite::Value::Integer(123)));
        assert!(matches!(res.rows[0].values[1], sqlite::Value::Real(123.45)));
        assert!(matches!(res.rows[0].values[2], sqlite::Value::Text(ref t) if t == "biscuits"));
        assert!(
            matches!(res.rows[0].values[3], sqlite::Value::Blob(ref b) if b == b"moar biscuits")
        );
    }

    #[tokio::test]
    async fn pool_reuses_clean_connections_and_evicts_dirty_or_open_tx() {
        let dir = std::env::temp_dir().join(format!("spin_pool_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let db_path = dir.join("pool.db");
        let loc = InProcDatabaseLocation::Path(db_path.clone());
        let pool = Arc::new(InProcConnectionPool::new(4));

        // Clean SELECT returns the connection to the pool on Drop.
        {
            let c = InProcConnection::new_pooled(loc.clone(), false, pool.clone()).unwrap();
            let _ = c.query("SELECT 1", vec![], 1024).await.unwrap();
        }
        assert_eq!(pool.idle.lock().unwrap().len(), 1);

        // Session-mutating PRAGMA marks the connection dirty so it is not returned.
        {
            let c = InProcConnection::new_pooled(loc.clone(), false, pool.clone()).unwrap();
            let _ = c.query("PRAGMA user_version = 1", vec![], 1024).await;
        }
        assert_eq!(pool.idle.lock().unwrap().len(), 0);

        // Uncommitted transaction is not returned to the pool.
        {
            let c = InProcConnection::new_pooled(loc.clone(), false, pool.clone()).unwrap();
            let _ = c.query("BEGIN", vec![], 1024).await.unwrap();
        }
        assert_eq!(pool.idle.lock().unwrap().len(), 0);

        // Connections that wrote rows are evicted so new connections never observe
        // stale changes() / last_insert_rowid() counters.
        {
            let c = InProcConnection::new_pooled(loc.clone(), false, pool.clone()).unwrap();
            let _ = c
                .query(
                    "CREATE TABLE IF NOT EXISTS t (id INTEGER PRIMARY KEY, v TEXT)",
                    vec![],
                    1024,
                )
                .await
                .unwrap();
            let _ = c
                .query("INSERT INTO t (v) VALUES ('a')", vec![], 1024)
                .await
                .unwrap();
            assert_eq!(c.changes().await.unwrap(), 1);
            assert!(c.last_insert_rowid().await.unwrap() > 0);
        }
        assert_eq!(pool.idle.lock().unwrap().len(), 0);
        {
            let c = InProcConnection::new_pooled(loc.clone(), false, pool.clone()).unwrap();
            assert_eq!(c.changes().await.unwrap(), 0);
            assert_eq!(c.last_insert_rowid().await.unwrap(), 0);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
