use crate::catalog::Catalog;
use anyhow::Result;
use rusqlite::Connection;
use std::{
    collections::HashMap,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, RwLock,
    },
};

/// The SQLite connection, plus the in-memory `Catalog` that auth and routing
/// read instead of it. An update hook marks the catalog dirty whenever a row
/// it is built from changes; `call` rebuilds it before returning, so a write
/// made through inginx is in effect for the very next request.
#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
    /// The request log's own connection, so a slow log write never holds up
    /// the GUI or a catalog rebuild. No update hook: the log never touches
    /// the catalog's tables.
    log_conn: Arc<Mutex<Connection>>,
    catalog: Arc<RwLock<Arc<Catalog>>>,
    dirty: Arc<AtomicBool>,
    /// Set when a write was committed but the catalog could not be rebuilt
    /// from it. While set, `catalog()` refuses: serving the old snapshot could
    /// let a just-revoked key in.
    stale: Arc<AtomicBool>,
    fail_next: Arc<AtomicBool>,
    sync_locks: Arc<Mutex<HashMap<i64, Arc<tokio::sync::Mutex<()>>>>>,
}

/// Returned by `Db::catalog` while the snapshot is known to be out of date.
#[derive(Debug)]
pub struct CatalogUnavailable;

impl std::fmt::Display for CatalogUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the key and model catalog is out of date and could not be rebuilt")
    }
}

impl std::error::Error for CatalogUnavailable {}

/// Rebuilds the catalog every `every`, for edits made to the database file
/// outside inginx, which the update hook cannot see.
pub fn spawn_catalog_reload(db: Db, every: std::time::Duration) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(every).await;
            let _ = db.reload_catalog().await;
        }
    });
}

/// Tables the catalog is built from.
const CATALOG_TABLES: &[&str] =
    &["api_keys", "key_models", "models", "backends", "route_maps", "route_map_rows", "queues", "model_queue"];

fn open_conn(path: &Path) -> Result<Connection> {
    let mut conn = Connection::open(path)?;
    // Two connections now write: a deferred transaction that reads and then
    // writes would fail at once (SQLITE_BUSY_SNAPSHOT) if the other committed
    // in between. Taking the write lock at BEGIN lets busy_timeout cover it.
    conn.set_transaction_behavior(rusqlite::TransactionBehavior::Immediate);
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(conn)
}

pub fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

/// Replaces a UNIQUE violation with `message`, which the operator can read.
pub(crate) fn unique_or(e: rusqlite::Error, message: &str) -> anyhow::Error {
    match e.sqlite_error() {
        Some(f) if f.extended_code.get() == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE => anyhow::anyhow!("{message}"),
        _ => e.into(),
    }
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS backends (
  id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, base_url TEXT NOT NULL,
  upstream_api_key TEXT, enabled INTEGER NOT NULL DEFAULT 1, is_default INTEGER NOT NULL DEFAULT 0,
  last_sync_at INTEGER, last_sync_error TEXT);
CREATE TABLE IF NOT EXISTS models (
  id INTEGER PRIMARY KEY, backend_id INTEGER NOT NULL REFERENCES backends(id) ON DELETE CASCADE,
  upstream_name TEXT NOT NULL, alias TEXT NOT NULL UNIQUE, enabled INTEGER NOT NULL DEFAULT 1,
  voice_map TEXT, created_at INTEGER NOT NULL DEFAULT 0, upstream_path TEXT);
CREATE TABLE IF NOT EXISTS route_maps (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);
CREATE TABLE IF NOT EXISTS route_map_rows (
  id INTEGER PRIMARY KEY, map_id INTEGER NOT NULL REFERENCES route_maps(id) ON DELETE CASCADE,
  exposed TEXT NOT NULL, backend TEXT NOT NULL, UNIQUE (map_id, exposed));
CREATE TABLE IF NOT EXISTS api_keys (
  id INTEGER PRIMARY KEY, name TEXT NOT NULL, key_hash TEXT NOT NULL UNIQUE, key_prefix TEXT NOT NULL,
  all_models INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL,
  revoked_at INTEGER, expires_at INTEGER);
CREATE TABLE IF NOT EXISTS key_models (
  key_id INTEGER NOT NULL REFERENCES api_keys(id) ON DELETE CASCADE,
  model_id INTEGER NOT NULL REFERENCES models(id) ON DELETE CASCADE,
  PRIMARY KEY (key_id, model_id));
-- Queues beside a backend's main one, whose settings are in `backends`.
CREATE TABLE IF NOT EXISTS queues (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  backend_id INTEGER NOT NULL REFERENCES backends(id) ON DELETE CASCADE,
  name TEXT NOT NULL, max_concurrent INTEGER NOT NULL, switch_secs INTEGER, key_turn_secs INTEGER,
  hold_secs INTEGER,
  UNIQUE (backend_id, name));
CREATE TABLE IF NOT EXISTS model_queue (
  backend_id INTEGER NOT NULL REFERENCES backends(id) ON DELETE CASCADE,
  upstream_name TEXT NOT NULL,
  queue_id INTEGER REFERENCES queues(id) ON DELETE SET NULL,
  same_as TEXT,
  PRIMARY KEY (backend_id, upstream_name));
-- Token prices of single models; the backend's own are in `backends`.
CREATE TABLE IF NOT EXISTS model_prices (
  backend_id INTEGER NOT NULL REFERENCES backends(id) ON DELETE CASCADE,
  upstream_name TEXT NOT NULL,
  price_input REAL NOT NULL, price_cached REAL, price_output REAL NOT NULL,
  PRIMARY KEY (backend_id, upstream_name));
CREATE TABLE IF NOT EXISTS requests (
  id TEXT PRIMARY KEY, ts INTEGER NOT NULL, key_id INTEGER, model TEXT, endpoint TEXT NOT NULL,
  status INTEGER NOT NULL, latency_ms INTEGER NOT NULL, ttfb_ms INTEGER,
  prompt_tokens INTEGER NOT NULL DEFAULT 0, completion_tokens INTEGER NOT NULL DEFAULT 0,
  usage_source TEXT NOT NULL, error TEXT, req_headers TEXT, resp_headers TEXT,
  req_body BLOB, resp_body BLOB);
CREATE INDEX IF NOT EXISTS idx_requests_ts ON requests(ts);
CREATE INDEX IF NOT EXISTS idx_requests_key ON requests(key_id, ts);
CREATE TABLE IF NOT EXISTS usage_hourly (
  key_id INTEGER NOT NULL, model TEXT NOT NULL, hour INTEGER NOT NULL,
  n_requests INTEGER NOT NULL DEFAULT 0, prompt_tokens INTEGER NOT NULL DEFAULT 0,
  completion_tokens INTEGER NOT NULL DEFAULT 0, n_errors INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (key_id, model, hour));
CREATE TABLE IF NOT EXISTS admin_credentials (
  id INTEGER PRIMARY KEY CHECK (id = 1), username TEXT NOT NULL, password_hash TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS webauthn_credentials (
  id INTEGER PRIMARY KEY, cred_json TEXT NOT NULL, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS sessions (
  token TEXT PRIMARY KEY, created_at INTEGER NOT NULL, expires_at INTEGER NOT NULL,
  full INTEGER NOT NULL DEFAULT 1);
CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS tool_calls (
  request_id TEXT NOT NULL, call_id TEXT NOT NULL, ts INTEGER NOT NULL,
  key_id INTEGER, model TEXT, tool TEXT NOT NULL,
  arguments BLOB, result BLOB, result_ts INTEGER,
  result_request_id TEXT, result_status INTEGER,
  PRIMARY KEY (request_id, call_id));
CREATE INDEX IF NOT EXISTS idx_tool_calls_match ON tool_calls(key_id, call_id);
CREATE INDEX IF NOT EXISTS idx_tool_calls_tool ON tool_calls(tool, ts);
CREATE TABLE IF NOT EXISTS tool_usage_hourly (
  key_id INTEGER NOT NULL, model TEXT NOT NULL, tool TEXT NOT NULL, hour INTEGER NOT NULL,
  n_calls INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (key_id, model, tool, hour));
"#;

/// Columns added after the first release. `CREATE TABLE IF NOT EXISTS` does
/// nothing to a table that already exists, so a database written by an older
/// build needs each new column added by hand. Every entry must carry a
/// constant default — SQLite refuses `ADD COLUMN` otherwise — and adding one
/// twice is a no-op, so `open` can run the list unconditionally.
const ADDED_COLUMNS: &[(&str, &str, &str)] = &[
    ("models", "voice_map", "TEXT"),
    ("models", "created_at", "INTEGER NOT NULL DEFAULT 0"),
    ("models", "upstream_path", "TEXT"),
    ("backends", "last_sync_at", "INTEGER"),
    ("backends", "last_sync_error", "TEXT"),
    ("requests", "bodies_dropped", "INTEGER NOT NULL DEFAULT 0"),
    ("backends", "max_concurrent", "INTEGER"),
    ("backends", "switch_secs", "INTEGER"),
    ("backends", "key_turn_secs", "INTEGER"),
    ("backends", "hold_secs", "INTEGER"),
    ("queues", "hold_secs", "INTEGER"),
    ("model_queue", "priority", "INTEGER NOT NULL DEFAULT 0"),
    ("requests", "queue_ms", "INTEGER"),
    ("models", "manual", "INTEGER NOT NULL DEFAULT 0"),
    ("models", "route_map_id", "INTEGER"),
    ("models", "suspended", "TEXT"),
    ("backends", "listed_models", "TEXT"),
    // `convert::Conversion::id`. NULL: bodies pass unchanged.
    ("route_map_rows", "convert", "TEXT"),
    // GPU time, see `gpu::Measured`. NULL: not measured.
    ("requests", "gpu_prompt_ms", "INTEGER"),
    ("requests", "gpu_output_ms", "INTEGER"),
    ("requests", "gpu_unsplit_ms", "INTEGER"),
    ("requests", "first_token_ms", "INTEGER"),
    ("requests", "gen_ms", "INTEGER"),
    // `cmp_`: requests with exact token counts. `split_`: those of them whose
    // GPU time is told apart into input and output.
    ("usage_hourly", "gpu_ms", "INTEGER NOT NULL DEFAULT 0"),
    ("usage_hourly", "cmp_gpu_ms", "INTEGER NOT NULL DEFAULT 0"),
    ("usage_hourly", "cmp_prompt_tokens", "INTEGER NOT NULL DEFAULT 0"),
    ("usage_hourly", "cmp_completion_tokens", "INTEGER NOT NULL DEFAULT 0"),
    ("usage_hourly", "split_prompt_ms", "INTEGER NOT NULL DEFAULT 0"),
    ("usage_hourly", "split_output_ms", "INTEGER NOT NULL DEFAULT 0"),
    ("usage_hourly", "split_prompt_tokens", "INTEGER NOT NULL DEFAULT 0"),
    ("usage_hourly", "split_completion_tokens", "INTEGER NOT NULL DEFAULT 0"),
    ("usage_hourly", "first_token_sum_ms", "INTEGER NOT NULL DEFAULT 0"),
    ("usage_hourly", "first_token_n", "INTEGER NOT NULL DEFAULT 0"),
    ("usage_hourly", "gen_sum_ms", "INTEGER NOT NULL DEFAULT 0"),
    ("usage_hourly", "gen_tokens", "INTEGER NOT NULL DEFAULT 0"),
    // `cost::Pricing`. Prices per million tokens; NULL `price_cached`: as input.
    ("backends", "cost_type", "TEXT NOT NULL DEFAULT 'electricity'"),
    ("backends", "price_input", "REAL"),
    ("backends", "price_cached", "REAL"),
    ("backends", "price_output", "REAL"),
    // Who served it. NULL in rows from before: the alias tells.
    ("requests", "backend_id", "INTEGER"),
    ("requests", "upstream_name", "TEXT"),
    ("requests", "cached_tokens", "INTEGER NOT NULL DEFAULT 0"),
    ("usage_hourly", "backend_id", "INTEGER"),
    ("usage_hourly", "upstream_name", "TEXT"),
    ("usage_hourly", "cmp_cached_tokens", "INTEGER NOT NULL DEFAULT 0"),
    // What is written to a prompt cache. The part kept for an hour is in both
    // counts. NULL prices: a write costs as much as input, an hour as a write.
    ("requests", "cache_write_tokens", "INTEGER NOT NULL DEFAULT 0"),
    ("requests", "cache_write_1h_tokens", "INTEGER NOT NULL DEFAULT 0"),
    ("usage_hourly", "cmp_cache_write_tokens", "INTEGER NOT NULL DEFAULT 0"),
    ("usage_hourly", "cmp_cache_write_1h_tokens", "INTEGER NOT NULL DEFAULT 0"),
    ("backends", "price_cache_write", "REAL"),
    ("backends", "price_cache_write_1h", "REAL"),
    ("model_prices", "price_cache_write", "REAL"),
    ("model_prices", "price_cache_write_1h", "REAL"),
    // `registry::Api::id`.
    ("backends", "api", "TEXT NOT NULL DEFAULT 'openai'"),
];

fn add_missing_columns(conn: &Connection) -> Result<()> {
    for (table, column, decl) in ADDED_COLUMNS {
        let present: bool = {
            let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
            let mut rows = stmt.query([])?;
            let mut found = false;
            while let Some(r) = rows.next()? {
                if r.get::<_, String>(1)? == *column {
                    found = true;
                    break;
                }
            }
            found
        };
        if !present {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"))?;
            // `ADD COLUMN` can only default to a constant, so rows that
            // predate the column carry 0 — which `/v1/models` would report as
            // a 1970 timestamp. Stamp them with the migration time instead:
            // when the model was first seen is unknowable, when inginx learned
            // to record it is not.
            if (*table, *column) == ("models", "created_at") {
                conn.execute("UPDATE models SET created_at = ?1 WHERE created_at = 0", [now()])?;
            }
        }
    }
    Ok(())
}

impl Db {
    pub fn open(path: &Path) -> Result<Db> {
        let mut conn = open_conn(path)?;
        conn.execute_batch(SCHEMA)?;
        add_missing_columns(&conn)?;
        let catalog = Catalog::load(&conn)?;
        let dirty = Arc::new(AtomicBool::new(false));
        let flag = dirty.clone();
        conn.update_hook(Some(move |_: rusqlite::hooks::Action, _: &str, table: &str, _: i64| {
            if CATALOG_TABLES.contains(&table) {
                flag.store(true, Ordering::SeqCst);
            }
        }))?;
        let log_conn = open_conn(path)?;
        Ok(Db {
            conn: Arc::new(Mutex::new(conn)),
            log_conn: Arc::new(Mutex::new(log_conn)),
            catalog: Arc::new(RwLock::new(Arc::new(catalog))),
            dirty,
            stale: Arc::new(AtomicBool::new(false)),
            fail_next: Arc::new(AtomicBool::new(false)),
            sync_locks: Arc::default(),
        })
    }

    /// The current snapshot. Never touches SQLite. Fails with
    /// `CatalogUnavailable` while a committed write has not reached it.
    pub fn catalog(&self) -> Result<Arc<Catalog>> {
        if self.stale.load(Ordering::SeqCst) {
            return Err(CatalogUnavailable.into());
        }
        Ok(self.catalog.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone())
    }

    /// Held through one model sync of a backend, from fetch to apply, so an
    /// older answer never overwrites a newer one.
    pub(crate) fn sync_lock(&self, backend_id: i64) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.sync_locks.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        locks.entry(backend_id).or_default().clone()
    }

    /// Makes the next catalog rebuild fail. For tests of the fail-closed path.
    #[doc(hidden)]
    pub fn fail_next_rebuild(&self) {
        self.fail_next.store(true, Ordering::SeqCst);
    }

    fn rebuild(&self, conn: &Connection) -> Result<()> {
        if self.fail_next.swap(false, Ordering::SeqCst) {
            anyhow::bail!("catalog rebuild failed (simulated)");
        }
        let cat = Catalog::load(conn)?;
        *self.catalog.write().unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(cat);
        self.stale.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// Like `call`, on the log's own connection. For the log writer and the
    /// pruner only.
    pub async fn call_log<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        let conn = self.log_conn.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = conn.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            f(&mut conn)
        })
        .await?
    }

    /// Rebuilds the catalog from the database. Success clears a stale
    /// catalog; failure is logged and changes nothing, so a failed periodic
    /// reload with nothing new to apply never refuses requests.
    pub async fn reload_catalog(&self) -> Result<()> {
        let db = self.clone();
        let res = tokio::task::spawn_blocking(move || {
            let conn = db.conn.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            db.rebuild(&conn)
        })
        .await?;
        if let Err(e) = &res {
            tracing::error!("catalog reload failed: {e:#}");
        }
        res
    }

    pub async fn call<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        let db = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = db.conn.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let out = f(&mut conn);
            let wrote = db.dirty.swap(false, Ordering::SeqCst);
            if wrote || db.stale.load(Ordering::SeqCst) {
                if let Err(e) = db.rebuild(&conn) {
                    db.stale.store(true, Ordering::SeqCst);
                    tracing::error!("catalog rebuild failed, refusing API requests until it succeeds: {e:#}");
                    if wrote {
                        out?;
                        return Err(e.context("rebuilding the key and model catalog"));
                    }
                }
            }
            out
        })
        .await?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn open_migrates_and_queries() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("t.db")).unwrap();
        let n: i64 = db.call(|c| Ok(c.query_row("SELECT count(*) FROM api_keys", [], |r| r.get(0))?)).await.unwrap();
        assert_eq!(n, 0);
        // migrations are idempotent
        let _db2 = Db::open(&dir.path().join("t.db")).unwrap();
    }

    #[tokio::test]
    async fn read_then_write_survives_a_log_commit_in_between() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        let db = Db::open(&path).unwrap();
        let other = path.clone();
        db.call(move |c| {
            let tx = c.transaction()?;
            let _: i64 = tx.query_row("SELECT count(*) FROM api_keys", [], |r| r.get(0))?;
            // The log writer commits on its own connection meanwhile.
            let log = Connection::open(&other)?;
            log.busy_timeout(std::time::Duration::ZERO)?;
            let _ = log.execute("INSERT INTO settings (key, value) VALUES ('x', 'y')", []);
            tx.execute(
                "INSERT INTO api_keys (name, key_hash, key_prefix, all_models, created_at)
                 VALUES ('k', 'h', 'p', 1, 0)",
                [],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn rolled_back_write_leaves_catalog_alone() {
        let db = crate::keys::testdb().await;
        let res = db
            .call::<(), _>(|c| {
                let tx = c.transaction()?;
                tx.execute(
                    "INSERT INTO api_keys (name, key_hash, key_prefix, all_models, created_at)
                     VALUES ('x', 'h', 'p', 1, 0)",
                    [],
                )?;
                anyhow::bail!("boom")
            })
            .await;
        assert!(res.is_err());
        let cat = db.catalog().unwrap();
        assert!(cat.authenticate("h", now()).is_none());
    }

    #[tokio::test]
    async fn failed_periodic_reload_does_not_refuse_requests() {
        let db = crate::keys::testdb().await;
        db.fail_next_rebuild();
        assert!(db.reload_catalog().await.is_err());
        assert!(db.catalog().is_ok());
    }

    #[tokio::test]
    async fn old_database_gets_route_and_suspension_columns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE backends (id INTEGER PRIMARY KEY, name TEXT NOT NULL, base_url TEXT NOT NULL,
                   upstream_api_key TEXT, enabled INTEGER NOT NULL DEFAULT 1, is_default INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE models (id INTEGER PRIMARY KEY, backend_id INTEGER NOT NULL,
                   upstream_name TEXT NOT NULL, alias TEXT NOT NULL UNIQUE, enabled INTEGER NOT NULL DEFAULT 1);
                 INSERT INTO backends (name, base_url) VALUES ('b', 'http://x');
                 INSERT INTO models (backend_id, upstream_name, alias) VALUES (1, 'up', 'a');",
            )
            .unwrap();
        let db = Db::open(&path).unwrap();
        let m = &crate::registry::list_models(&db).await.unwrap()[0];
        assert!(!m.manual && m.route_map_id.is_none() && m.suspended.is_none());
        assert!(crate::registry::list_backends(&db).await.unwrap()[0].listed_models.is_empty());
        assert!(crate::routes::list_maps(&db).await.unwrap().is_empty());
        assert!(db.catalog().unwrap().resolve("a").is_some());
    }

    #[tokio::test]
    async fn old_database_gets_gpu_columns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.db");
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE usage_hourly (key_id INTEGER NOT NULL, model TEXT NOT NULL, hour INTEGER NOT NULL,
                   n_requests INTEGER NOT NULL DEFAULT 0, prompt_tokens INTEGER NOT NULL DEFAULT 0,
                   completion_tokens INTEGER NOT NULL DEFAULT 0, n_errors INTEGER NOT NULL DEFAULT 0,
                   PRIMARY KEY (key_id, model, hour));
                 INSERT INTO usage_hourly (key_id, model, hour, prompt_tokens) VALUES (1, 'm', 3600, 42);",
            )
            .unwrap();
        let db = Db::open(&path).unwrap();
        let row: (i64, i64, i64) = db
            .call(|c| {
                Ok(c.query_row("SELECT prompt_tokens, gpu_ms, gen_tokens FROM usage_hourly", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?)
            })
            .await
            .unwrap();
        assert_eq!(row, (42, 0, 0));
    }
}
