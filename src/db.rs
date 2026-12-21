use crate::catalog::Catalog;
use anyhow::Result;
use rusqlite::Connection;
use std::{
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
    catalog: Arc<RwLock<Arc<Catalog>>>,
    dirty: Arc<AtomicBool>,
}

/// Tables the catalog is built from.
const CATALOG_TABLES: &[&str] = &["api_keys", "key_models", "models", "backends"];

fn open_conn(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(conn)
}

pub fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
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
CREATE TABLE IF NOT EXISTS api_keys (
  id INTEGER PRIMARY KEY, name TEXT NOT NULL, key_hash TEXT NOT NULL UNIQUE, key_prefix TEXT NOT NULL,
  all_models INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL,
  revoked_at INTEGER, expires_at INTEGER);
CREATE TABLE IF NOT EXISTS key_models (
  key_id INTEGER NOT NULL REFERENCES api_keys(id) ON DELETE CASCADE,
  model_id INTEGER NOT NULL REFERENCES models(id) ON DELETE CASCADE,
  PRIMARY KEY (key_id, model_id));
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
        Ok(Db { conn: Arc::new(Mutex::new(conn)), catalog: Arc::new(RwLock::new(Arc::new(catalog))), dirty })
    }

    /// The current snapshot. Never touches SQLite.
    pub fn catalog(&self) -> Result<Arc<Catalog>> {
        Ok(self.catalog.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone())
    }

    fn swap_catalog(&self, cat: Catalog) {
        *self.catalog.write().unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(cat);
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
            if db.dirty.swap(false, Ordering::SeqCst) {
                match Catalog::load(&conn) {
                    Ok(cat) => db.swap_catalog(cat),
                    Err(e) => {
                        db.dirty.store(true, Ordering::SeqCst);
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
}
