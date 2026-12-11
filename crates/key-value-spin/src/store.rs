use anyhow::Result;
use rusqlite::{Connection, named_params};
use spin_core::async_trait;
use spin_factor_key_value::{
    Cas, Error, Store, StoreManager, SwapError, log_cas_error, log_error, log_error_v3, v3,
};
use std::rc::Rc;
use std::{
    path::PathBuf,
    sync::OnceLock,
    sync::{Arc, Mutex},
};
use tokio::task;

#[derive(Clone, Debug)]
pub enum DatabaseLocation {
    InMemory,
    Path(PathBuf),
}

const MAX_IDLE_READERS: usize = 32;

type SharedConn = Arc<Mutex<Connection>>;
type ReaderPool = Arc<Mutex<Vec<SharedConn>>>;

pub struct KeyValueSqlite {
    location: DatabaseLocation,
    connection: OnceLock<SharedConn>,
    readers: ReaderPool,
}

impl KeyValueSqlite {
    /// Create a new `KeyValueSqlite` store manager.
    ///
    /// If location is `DatabaseLocation::InMemory`, the database will be created in memory.
    /// If it's `DatabaseLocation::Path`, the database will be created at the specified path.
    /// Relative paths will be resolved against the current working directory.
    pub fn new(location: DatabaseLocation) -> Self {
        Self {
            location,
            connection: OnceLock::new(),
            readers: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn create_connection(&self) -> Result<Arc<Mutex<Connection>>, Error> {
        let connection = match &self.location {
            DatabaseLocation::InMemory => Connection::open_in_memory(),
            DatabaseLocation::Path(path) => Connection::open(path),
        }
        .map_err(log_error)?;

        if matches!(self.location, DatabaseLocation::Path(_)) {
            let _ = connection.busy_timeout(std::time::Duration::from_secs(5));
            let _ = connection.execute_batch(
                "PRAGMA journal_mode = WAL;\
                 PRAGMA synchronous = NORMAL;\
                 PRAGMA temp_store = MEMORY;\
                 PRAGMA mmap_size = 268435456;",
            );
        }

        connection
            .execute(
                "CREATE TABLE IF NOT EXISTS spin_key_value (
                           store TEXT NOT NULL,
                           key   TEXT NOT NULL,
                           value BLOB NOT NULL,

                           PRIMARY KEY (store, key)
                        )",
                [],
            )
            .map_err(log_error)?;

        // the array module is needed for `rarray` usage in queries.
        rusqlite::vtab::array::load_module(&connection).map_err(log_error)?;

        Ok(Arc::new(Mutex::new(connection)))
    }
}

fn open_reader_connection(path: &std::path::Path) -> Result<Arc<Mutex<Connection>>, Error> {
    let connection = Connection::open(path).map_err(log_error)?;
    let _ = connection.busy_timeout(std::time::Duration::from_secs(5));
    let _ = connection.execute_batch(
        "PRAGMA query_only = ON;\
         PRAGMA temp_store = MEMORY;\
         PRAGMA mmap_size = 268435456;",
    );
    rusqlite::vtab::array::load_module(&connection).map_err(log_error)?;
    Ok(Arc::new(Mutex::new(connection)))
}

struct PooledReader {
    conn: Option<SharedConn>,
    pool: Option<ReaderPool>,
}

impl PooledReader {
    fn conn(&self) -> &SharedConn {
        self.conn.as_ref().expect("reader conn present")
    }
}

impl Drop for PooledReader {
    fn drop(&mut self) {
        if let (Some(conn), Some(pool)) = (self.conn.take(), self.pool.take())
            && let Ok(mut idle) = pool.lock()
            && idle.len() < MAX_IDLE_READERS
        {
            idle.push(conn);
        }
    }
}

#[async_trait]
impl StoreManager for KeyValueSqlite {
    async fn get(&self, name: &str) -> Result<Arc<dyn Store>, Error> {
        let connection = if let Some(c) = self.connection.get() {
            c.clone()
        } else {
            // Initialize schema & WAL once on a blocking thread so this is safe on
            // both multi-threaded and current_thread Tokio runtimes.
            let location = self.location.clone();
            let created = task::spawn_blocking(move || {
                let tmp = KeyValueSqlite::new(location);
                tmp.create_connection()
            })
            .await
            .map_err(log_error)??;
            self.connection.get_or_init(|| created).clone()
        };

        let reader_path = match &self.location {
            DatabaseLocation::Path(p) => Some(p.clone()),
            DatabaseLocation::InMemory => None,
        };

        Ok(Arc::new(SqliteStore {
            name: name.to_owned(),
            connection,
            reader_path,
            readers: self.readers.clone(),
        }))
    }

    fn is_defined(&self, _store_name: &str) -> bool {
        true
    }

    fn summary(&self, _store_name: &str) -> Option<String> {
        Some(match &self.location {
            DatabaseLocation::InMemory => "a temporary in-memory store".into(),
            DatabaseLocation::Path(path) => format!("\"{}\"", path.display()),
        })
    }
}

struct SqliteStore {
    name: String,
    connection: SharedConn,
    reader_path: Option<PathBuf>,
    readers: ReaderPool,
}

impl SqliteStore {
    fn checkout_reader(&self) -> Result<PooledReader, Error> {
        let Some(path) = &self.reader_path else {
            return Ok(PooledReader {
                conn: Some(self.connection.clone()),
                pool: None,
            });
        };
        if let Some(conn) = self.readers.lock().ok().and_then(|mut v| v.pop()) {
            return Ok(PooledReader {
                conn: Some(conn),
                pool: Some(self.readers.clone()),
            });
        }
        let conn = open_reader_connection(path)?;
        Ok(PooledReader {
            conn: Some(conn),
            pool: Some(self.readers.clone()),
        })
    }
}

#[async_trait]
impl Store for SqliteStore {
    async fn get(&self, key: &str, max_result_bytes: usize) -> Result<Option<Vec<u8>>, Error> {
        let value = if self.reader_path.is_some() {
            // Fast path: WAL-mode read-only reader connection never blocks on
            // writers and executes indexed PK lookups in ~5-15us, avoiding a
            // tokio::task::spawn_blocking thread-pool hop per read.
            let reader = self.checkout_reader()?;
            reader
                .conn()
                .lock()
                .unwrap()
                .prepare_cached("SELECT value FROM spin_key_value WHERE store=$1 AND key=$2")
                .map_err(log_error)?
                .query_map([self.name.as_str(), key], |row| row.get::<_, Vec<u8>>(0))
                .map_err(log_error)?
                .next()
                .transpose()
                .map_err(log_error)?
        } else {
            let reader = self.checkout_reader()?;
            let name = self.name.clone();
            let key = key.to_owned();
            task::spawn_blocking(move || {
                reader
                    .conn()
                    .lock()
                    .unwrap()
                    .prepare_cached("SELECT value FROM spin_key_value WHERE store=$1 AND key=$2")
                    .map_err(log_error)?
                    .query_map([&name, &key], |row| row.get::<_, Vec<u8>>(0))
                    .map_err(log_error)?
                    .next()
                    .transpose()
                    .map_err(log_error)
            })
            .await
            .map_err(log_error)??
        };

        // Currently there's no way to stream single row using the `rusqlite`
        // crate without buffering, so the damage (in terms of host memory
        // usage) is already done, but we can still enforce the limit:
        if std::mem::size_of::<Option<Vec<u8>>>() + value.as_ref().map(|v| v.len()).unwrap_or(0)
            > max_result_bytes
        {
            Err(Error::Other(format!(
                "query result exceeds limit of {max_result_bytes} bytes"
            )))
        } else {
            Ok(value)
        }
    }

    async fn set(&self, key: &str, value: &[u8]) -> Result<(), Error> {
        let connection = self.connection.clone();
        let name = self.name.clone();
        let key = key.to_owned();
        let value = value.to_vec();
        task::spawn_blocking(move || {
            connection
                .lock()
                .unwrap()
                .prepare_cached(
                    "INSERT INTO spin_key_value (store, key, value) VALUES ($1, $2, $3)
                     ON CONFLICT(store, key) DO UPDATE SET value=$3",
                )
                .map_err(log_error)?
                .execute(rusqlite::params![&name, &key, &value])
                .map_err(log_error)
                .map(drop)
        })
        .await
        .map_err(log_error)?
    }

    async fn delete(&self, key: &str) -> Result<(), Error> {
        let connection = self.connection.clone();
        let name = self.name.clone();
        let key = key.to_owned();
        task::spawn_blocking(move || {
            connection
                .lock()
                .unwrap()
                .prepare_cached("DELETE FROM spin_key_value WHERE store=$1 AND key=$2")
                .map_err(log_error)?
                .execute([&name, &key])
                .map_err(log_error)
                .map(drop)
        })
        .await
        .map_err(log_error)?
    }

    async fn exists(&self, key: &str) -> Result<bool, Error> {
        if self.reader_path.is_some() {
            let reader = self.checkout_reader()?;
            return reader
                .conn()
                .lock()
                .unwrap()
                .prepare_cached("SELECT 1 FROM spin_key_value WHERE store=$1 AND key=$2 LIMIT 1")
                .map_err(log_error)?
                .exists([self.name.as_str(), key])
                .map_err(log_error);
        }
        let reader = self.checkout_reader()?;
        let name = self.name.clone();
        let key = key.to_owned();
        task::spawn_blocking(move || {
            reader
                .conn()
                .lock()
                .unwrap()
                .prepare_cached("SELECT 1 FROM spin_key_value WHERE store=$1 AND key=$2 LIMIT 1")
                .map_err(log_error)?
                .exists([&name, &key])
                .map_err(log_error)
        })
        .await
        .map_err(log_error)?
    }

    async fn get_keys(&self, max_result_bytes: usize) -> Result<Vec<String>, Error> {
        let reader = self.checkout_reader()?;
        let name = self.name.clone();
        task::spawn_blocking(move || {
            let mut byte_count = std::mem::size_of::<Vec<String>>();
            reader
                .conn()
                .lock()
                .unwrap()
                .prepare_cached("SELECT key FROM spin_key_value WHERE store=$1")
                .map_err(log_error)?
                .query_map([&name], |row| row.get::<_, String>(0))
                .map_err(log_error)?
                .map(|r| match r {
                    Ok(r) => {
                        byte_count += std::mem::size_of::<String>() + r.len();
                        if byte_count > max_result_bytes {
                            Err(Error::Other(format!(
                                "query result exceeds limit of {max_result_bytes} bytes"
                            )))
                        } else {
                            Ok(r)
                        }
                    }
                    Err(e) => Err(log_error(e)),
                })
                .collect()
        })
        .await
        .map_err(log_error)?
    }

    async fn get_keys_async(
        &self,
        max_result_bytes: usize,
    ) -> (
        tokio::sync::mpsc::Receiver<String>,
        tokio::sync::oneshot::Receiver<Result<(), v3::Error>>,
    ) {
        let (keys_tx, keys_rx) = tokio::sync::mpsc::channel(4);
        let (err_tx, err_rx) = tokio::sync::oneshot::channel();

        let connection = self.connection.clone();
        let name = self.name.clone();

        let the_work = move || {
            let conn = connection.lock().unwrap();
            let mut stmt = conn
                .prepare_cached("SELECT key FROM spin_key_value WHERE store=$1")
                .map_err(log_error_v3)?;
            let mut rows = stmt.query([&name]).map_err(log_error_v3)?;

            loop {
                let row = match rows.next().map_err(log_error_v3)? {
                    None => break,
                    Some(r) => r,
                };

                let key = row.get::<_, String>(0).map_err(log_error_v3)?;
                if key.len() > max_result_bytes {
                    return Err(v3::Error::Other(format!(
                        "query result exceeds limit of {max_result_bytes} bytes"
                    )));
                }
                keys_tx.blocking_send(key).map_err(log_error_v3)?;
            }

            Ok(())
        };
        tokio::task::spawn_blocking(move || {
            let res = the_work();
            _ = err_tx.send(res);
        });

        (keys_rx, err_rx)
    }

    async fn get_many(
        &self,
        keys: Vec<String>,
        max_result_bytes: usize,
    ) -> Result<Vec<(String, Option<Vec<u8>>)>, Error> {
        let reader = self.checkout_reader()?;
        let name = self.name.clone();
        task::spawn_blocking(move || {
            let sql_value_keys: Vec<rusqlite::types::Value> =
                keys.into_iter().map(rusqlite::types::Value::from).collect();
            let ptr = Rc::new(sql_value_keys);
            let mut byte_count = std::mem::size_of::<Vec<String>>();
            let row_iter: Vec<Result<(String, Option<Vec<u8>>), Error>> = reader
                .conn()
                .lock()
                .unwrap()
                .prepare_cached("SELECT key, value FROM spin_key_value WHERE store=:name AND key IN rarray(:keys)")
                .map_err(log_error)?
                .query_map(named_params! {":name": &name, ":keys": ptr}, |row| {
                    <(String, Option<Vec<u8>>)>::try_from(row)
                })
                .map_err(log_error)?
                .map(|r| match r {
                    Ok((k, v)) => {
                        byte_count += std::mem::size_of::<(String, Option<Vec<u8>>)>() + k.len() + v.as_ref().map(|v| v.len()).unwrap_or(0);
                        if byte_count > max_result_bytes {
                            Err(Error::Other(format!(
                                "query result exceeds limit of {max_result_bytes} bytes"
                            )))
                        } else {
                            Ok((k, v))
                        }
                    }
                    Err(e) => Err(log_error(e)),
                })
                .collect();

            let mut keys_and_values: Vec<(String, Option<Vec<u8>>)> = Vec::new();
            for row in row_iter {
                let res = row.map_err(log_error)?;
                keys_and_values.push(res);
            }
            Ok(keys_and_values)
        })
        .await
        .map_err(log_error)?
    }

    async fn set_many(&self, key_values: Vec<(String, Vec<u8>)>) -> Result<(), Error> {
        let connection = self.connection.clone();
        let name = self.name.clone();
        task::spawn_blocking(move || {
            let mut binding = connection.lock().unwrap();
            let tx = binding.transaction().map_err(log_error)?;
            for kv in key_values {
                tx.prepare_cached(
                    "INSERT INTO spin_key_value (store, key, value) VALUES ($1, $2, $3)
                     ON CONFLICT(store, key) DO UPDATE SET value=$3",
                )
                .map_err(log_error)?
                .execute(rusqlite::params![&name, kv.0, kv.1])
                .map_err(log_error)
                .map(drop)?;
            }
            tx.commit().map_err(log_error)
        })
        .await
        .map_err(log_error)?
    }

    async fn delete_many(&self, keys: Vec<String>) -> Result<(), Error> {
        let connection = self.connection.clone();
        let name = self.name.clone();
        task::spawn_blocking(move || {
            let sql_value_keys: Vec<rusqlite::types::Value> =
                keys.into_iter().map(rusqlite::types::Value::from).collect();
            let ptr = Rc::new(sql_value_keys);
            connection
                .lock()
                .unwrap()
                .prepare_cached(
                    "DELETE FROM spin_key_value WHERE store=:name AND key IN rarray(:keys)",
                )
                .map_err(log_error)?
                .execute(named_params! {":name": &name, ":keys": ptr})
                .map_err(log_error)
                .map(drop)
        })
        .await
        .map_err(log_error)?
    }

    // The assumption with increment is that if the value for the key does not exist, it will be
    // assumed to be zero. In the case that we are unable to unmarshal the value into an i64 an error will be returned.
    async fn increment(&self, key: String, delta: i64) -> Result<i64, Error> {
        let connection = self.connection.clone();
        let name = self.name.clone();
        task::spawn_blocking(move || {
            let mut binding = connection.lock().unwrap();

            let tx = binding.transaction().map_err(log_error)?;

            let value: Option<Vec<u8>> = tx
                .prepare_cached("SELECT value FROM spin_key_value WHERE store=$1 AND key=$2")
                .map_err(log_error)?
                .query_map([&name, &key], |row| row.get(0))
                .map_err(log_error)?
                .next()
                .transpose()
                .map_err(log_error)?;

            let numeric: i64 = match value {
                Some(v) => {
                    let arr = v
                        .try_into()
                        .map_err(|_| Error::Other("incorrect length in store".into()))?;
                    i64::from_le_bytes(arr)
                }
                None => 0,
            };

            let new_value = numeric + delta;
            tx.prepare_cached(
                "INSERT INTO spin_key_value (store, key, value) VALUES ($1, $2, $3)
                     ON CONFLICT(store, key) DO UPDATE SET value=$3",
            )
            .map_err(log_error)?
            .execute(rusqlite::params![&name, key, new_value.to_le_bytes()])
            .map_err(log_error)
            .map(drop)?;

            tx.commit().map_err(log_error)?;
            Ok(new_value)
        })
        .await
        .map_err(log_error)?
    }

    async fn new_compare_and_swap(
        &self,
        bucket_rep: u32,
        key: &str,
    ) -> Result<Arc<dyn Cas>, Error> {
        Ok(Arc::new(CompareAndSwap {
            name: self.name.clone(),
            key: key.to_string(),
            connection: self.connection.clone(),
            value: Mutex::new(None),
            bucket_rep,
        }))
    }
}

struct CompareAndSwap {
    name: String,
    key: String,
    value: Mutex<Option<Vec<u8>>>,
    connection: Arc<Mutex<Connection>>,
    bucket_rep: u32,
}

#[async_trait]
impl Cas for CompareAndSwap {
    async fn current(&self, max_result_bytes: usize) -> Result<Option<Vec<u8>>, Error> {
        let connection = self.connection.clone();
        let name = self.name.clone();
        let key = self.key.clone();
        let value = task::spawn_blocking(move || {
            connection
                .lock()
                .unwrap()
                .prepare_cached("SELECT value FROM spin_key_value WHERE store=$1 AND key=$2")
                .map_err(log_error)?
                .query_map([&name, &key], |row| row.get(0))
                .map_err(log_error)?
                .next()
                .transpose()
                .map_err(log_error)
        })
        .await
        .map_err(log_error)??;

        self.value.lock().unwrap().clone_from(&value);

        // Currently there's no way to stream single row using the `rusqlite`
        // crate without buffering, so the damage (in terms of host memory
        // usage) is already done, but we can still enforce the limit:
        if std::mem::size_of::<Option<Vec<u8>>>() + value.as_ref().map(|v| v.len()).unwrap_or(0)
            > max_result_bytes
        {
            Err(Error::Other(format!(
                "query result exceeds limit of {max_result_bytes} bytes"
            )))
        } else {
            Ok(value)
        }
    }

    async fn swap(&self, value: Vec<u8>) -> Result<(), SwapError> {
        let old_value = self.value.lock().unwrap().clone();
        let connection = self.connection.clone();
        let name = self.name.clone();
        let key = self.key.clone();
        task::spawn_blocking(move || {
            let mut conn = connection.lock().unwrap();
            let rows_changed = match old_value {
                Some(old_val) => {
                    conn
                        .prepare_cached(
                             "UPDATE spin_key_value SET value=:new_value WHERE store=:name and key=:key and value=:old_value")
                        .map_err(log_cas_error)?
                        .execute(named_params! {
                            ":name": &name,
                            ":key": &key,
                            ":old_value": old_val,
                            ":new_value": value,
                        })
                        .map_err(log_cas_error)?
                }
                None => {
                    let tx = conn.transaction().map_err(log_cas_error)?;
                    let rows = tx
                        .prepare_cached(
                            "INSERT INTO spin_key_value (store, key, value) VALUES ($1, $2, $3)
                     ON CONFLICT(store, key) DO UPDATE SET value=$3",
                        )
                        .map_err(log_cas_error)?
                        .execute(rusqlite::params![&name, &key, value])
                        .map_err(log_cas_error)?;
                    tx.commit().map_err(log_cas_error)?;
                    rows
                }
            };

            // We expect only 1 row to be updated. If 0, we know that the underlying value has changed.
            if rows_changed == 1 {
                Ok(())
            } else {
                Err(SwapError::CasFailed("failed to update 1 row".to_owned()))
            }
        })
        .await
        .map_err(log_cas_error)?
    }

    async fn bucket_rep(&self) -> u32 {
        self.bucket_rep
    }

    async fn key(&self) -> String {
        self.key.clone()
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use spin_core::wasmtime::component::Resource;
    use spin_factor_key_value::{DelegatingStoreManager, KeyValueDispatch};
    use spin_world::v2::key_value::HostStore;
    use spin_world::wasi::keyvalue::atomics::HostCas as wasi_cas_host;
    use spin_world::wasi::keyvalue::atomics::{CasError, Host};
    use spin_world::wasi::keyvalue::batch::Host as wasi_batch_host;

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn all() -> Result<()> {
        let mut kv = KeyValueDispatch::new(
            ["default", "foo"]
                .into_iter()
                .map(ToOwned::to_owned)
                .collect(),
            Arc::new(DelegatingStoreManager::new([(
                "default".to_owned(),
                Arc::new(KeyValueSqlite::new(DatabaseLocation::InMemory)) as _,
            )])),
            Arc::from("test"),
        );

        assert!(matches!(
            kv.open("foo".to_owned()).await?,
            Err(Error::NoSuchStore)
        ));
        assert!(matches!(
            kv.open("forbidden".to_owned()).await?,
            Err(Error::AccessDenied)
        ));

        let store = kv.open("default".to_owned()).await??;
        let rep = store.rep();

        assert!(
            !kv.exists(Resource::new_own(rep), "bar".to_owned())
                .await??
        );

        assert!(matches!(
            kv.get(Resource::new_own(rep), "bar".to_owned()).await?,
            Ok(None)
        ));

        kv.set(Resource::new_own(rep), "bar".to_owned(), b"baz".to_vec())
            .await??;

        assert!(
            kv.exists(Resource::new_own(rep), "bar".to_owned())
                .await??
        );

        assert_eq!(
            Some(b"baz" as &[_]),
            kv.get(Resource::new_own(rep), "bar".to_owned())
                .await??
                .as_deref()
        );

        kv.set(Resource::new_own(rep), "bar".to_owned(), b"wow".to_vec())
            .await??;

        assert_eq!(
            Some(b"wow" as &[_]),
            kv.get(Resource::new_own(rep), "bar".to_owned())
                .await??
                .as_deref()
        );

        assert_eq!(
            &["bar".to_owned()] as &[_],
            &kv.get_keys(Resource::new_own(rep)).await??
        );

        kv.delete(Resource::new_own(rep), "bar".to_owned())
            .await??;

        assert!(
            !kv.exists(Resource::new_own(rep), "bar".to_owned())
                .await??
        );

        assert_eq!(
            &[] as &[String],
            &kv.get_keys(Resource::new_own(rep)).await??
        );

        assert!(matches!(
            kv.get(Resource::new_own(rep), "bar".to_owned()).await?,
            Ok(None)
        ));

        let keys_and_values: Vec<(String, Vec<u8>)> = vec![
            ("bin".to_string(), b"baz".to_vec()),
            ("alex".to_string(), b"pat".to_vec()),
        ];
        assert!(
            kv.set_many(Resource::new_own(rep), keys_and_values.clone())
                .await
                .is_ok()
        );

        let res = kv
            .get_many(
                Resource::new_own(rep),
                keys_and_values
                    .clone()
                    .iter()
                    .map(|key_value| key_value.0.clone())
                    .collect(),
            )
            .await;

        assert!(res.is_ok(), "failed with {:?}", res.err());
        assert_eq!(
            kv.get(Resource::new_own(rep), "bin".to_owned())
                .await??
                .unwrap(),
            b"baz".to_vec()
        );

        assert_eq!(kv_incr(&mut kv, rep, 1).await, 1);
        assert_eq!(kv_incr(&mut kv, rep, 2).await, 3);
        assert_eq!(kv_incr(&mut kv, rep, -10).await, -7);

        let res = kv
            .delete_many(
                Resource::new_own(rep),
                vec!["counter".to_owned(), "bin".to_owned(), "alex".to_owned()],
            )
            .await;
        assert!(res.is_ok(), "failed with {:?}", res.err());
        assert_eq!(kv.get_keys(Resource::new_own(rep)).await??.len(), 0);

        // Compare and Swap tests
        cas_failed(&mut kv, rep).await?;
        cas_succeeds(&mut kv, rep).await?;

        HostStore::drop(&mut kv, Resource::new_own(rep)).await?;

        Ok(())
    }

    async fn cas_failed(kv: &mut KeyValueDispatch, rep: u32) -> Result<()> {
        let cas_key = "fail".to_owned();
        let cas_orig_value = b"baz".to_vec();
        kv.set(
            Resource::new_own(rep),
            cas_key.clone(),
            cas_orig_value.clone(),
        )
        .await??;
        let cas = kv.new(Resource::new_own(rep), cas_key.clone()).await?;
        let cas_rep = cas.rep();
        let current_val = kv.current(Resource::new_own(cas_rep)).await?.unwrap();
        assert_eq!(
            String::from_utf8(cas_orig_value)?,
            String::from_utf8(current_val)?
        );

        // change the value midway through a compare_and_set
        kv.set(Resource::new_own(rep), cas_key.clone(), b"foo".to_vec())
            .await??;
        let cas_final_value = b"This should fail with a CAS error".to_vec();
        let res = kv.swap(Resource::new_own(cas.rep()), cas_final_value).await;
        match res {
            Ok(_) => panic!("expected a CAS failure"),
            Err(err) => match err {
                CasError::CasFailed(_) => Ok(()),
                CasError::StoreError(_) => panic!("expected a CasFailed error"),
            },
        }
    }

    async fn cas_succeeds(kv: &mut KeyValueDispatch, rep: u32) -> Result<()> {
        let cas_key = "succeed".to_owned();
        let cas_orig_value = b"baz".to_vec();
        kv.set(
            Resource::new_own(rep),
            cas_key.clone(),
            cas_orig_value.clone(),
        )
        .await??;
        let cas = kv.new(Resource::new_own(rep), cas_key.clone()).await?;
        let cas_rep = cas.rep();
        let current_val = kv.current(Resource::new_own(cas_rep)).await?.unwrap();
        assert_eq!(
            String::from_utf8(cas_orig_value)?,
            String::from_utf8(current_val)?
        );
        let cas_final_value = b"This should update key bar".to_vec();
        let res = kv.swap(Resource::new_own(cas.rep()), cas_final_value).await;
        match res {
            Ok(_) => Ok(()),
            Err(err) => {
                panic!("unexpected err: {:?}", err);
            }
        }
    }

    async fn kv_incr(kv: &mut KeyValueDispatch, rep: u32, delta: i64) -> i64 {
        let res = kv
            .increment(Resource::new_own(rep), "counter".to_owned(), delta)
            .await;
        assert!(res.is_ok(), "failed with {:?}", res.err());
        res.unwrap()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn current_thread_runtime_and_file_backed_wal_readers() -> Result<()> {
        let db_path = std::env::temp_dir().join(format!(
            "spin-kv-test-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let manager = KeyValueSqlite::new(DatabaseLocation::Path(db_path.clone()));
        let store = manager.get("default").await?;
        store.set("hello", b"world").await?;
        assert_eq!(
            store.get("hello", usize::MAX).await?,
            Some(b"world".to_vec())
        );
        assert!(store.exists("hello").await?);
        assert_eq!(store.increment("cnt".to_owned(), 5).await?, 5);
        let many = store.get_many(vec!["hello".to_owned()], usize::MAX).await?;
        assert_eq!(many, vec![("hello".to_owned(), Some(b"world".to_vec()))]);

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
        let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
        Ok(())
    }
}
