use crate::db::{unique_or, Db};
use crate::keys::ApiKey;
use crate::queue::{BackendQueues, ModelQueue, QueueRules, SideQueue};
use anyhow::{Context, Result};
use rusqlite::OptionalExtension;
use std::collections::HashMap;

const ALIAS_TAKEN: &str = "alias already in use";

const UNREACHABLE: &str = "backend unreachable: ";

fn not_listed(upstream_name: &str) -> String {
    format!("backend no longer lists `{upstream_name}`")
}

/// The API a backend speaks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Api {
    #[default]
    OpenAi,
    /// The Messages API, as served by Anthropic and others.
    Anthropic,
}

impl Api {
    pub const ALL: [Api; 2] = [Api::OpenAi, Api::Anthropic];

    /// Stored in `backends.api` and sent by the admin form.
    pub fn id(self) -> &'static str {
        match self {
            Api::OpenAi => "openai",
            Api::Anthropic => "anthropic",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Api::OpenAi => "OpenAI-compatible",
            Api::Anthropic => "Anthropic-compatible",
        }
    }

    pub fn from_id(id: &str) -> Option<Api> {
        Self::ALL.into_iter().find(|a| a.id() == id)
    }
}

#[derive(Debug, Clone)]
pub struct Backend {
    pub id: i64,
    pub name: String,
    pub base_url: String,
    pub upstream_api_key: Option<String>,
    pub enabled: bool,
    pub is_default: bool,
    /// Unix seconds of the last model sync that reached the backend.
    pub last_sync_at: Option<i64>,
    /// Why the last sync failed; `None` once one succeeds.
    pub last_sync_error: Option<String>,
    /// Requests sent to the backend at once; more wait in `queue`. `None`:
    /// unlimited, no queue.
    pub max_concurrent: Option<u32>,
    /// Model names the backend listed at its last successful sync.
    pub listed_models: Vec<String>,
    pub api: Api,
}

impl Backend {
    /// Adds the backend's own key, if it has one, the way its API expects it.
    pub fn authorize(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match (&self.upstream_api_key, self.api) {
            (None, _) => req,
            (Some(k), Api::OpenAi) => req.bearer_auth(k),
            (Some(k), Api::Anthropic) => req.header("x-api-key", k),
        }
    }

    /// The request for the backend's model list.
    pub fn list_models(&self, http: &reqwest::Client) -> reqwest::RequestBuilder {
        let url = format!("{}/models", self.base_url);
        self.authorize(match self.api {
            Api::OpenAi => http.get(url),
            // Without a limit it lists only the first 20.
            Api::Anthropic => {
                http.get(format!("{url}?limit=1000")).header("anthropic-version", crate::anthropic::VERSION)
            }
        })
    }
}

#[derive(Debug, Clone)]
pub struct Model {
    pub id: i64,
    pub backend_id: i64,
    pub upstream_name: String,
    pub alias: String,
    pub enabled: bool,
    /// Unix seconds. Reported as `created` on `/v1/models`, which some clients
    /// require to be present. Rows written before this column existed carry 0.
    pub created_at: i64,
    /// Added by the operator, not by a sync.
    pub manual: bool,
    pub route_map_id: Option<i64>,
    /// Why the model is hidden from clients; `None` while it is active.
    pub suspended: Option<String>,
}

pub(crate) fn backend_from_row(r: &rusqlite::Row) -> rusqlite::Result<Backend> {
    Ok(Backend {
        id: r.get(0)?,
        name: r.get(1)?,
        base_url: r.get(2)?,
        upstream_api_key: r.get(3)?,
        enabled: r.get::<_, i64>(4)? != 0,
        is_default: r.get::<_, i64>(5)? != 0,
        last_sync_at: r.get(6)?,
        last_sync_error: r.get(7)?,
        max_concurrent: r.get(8)?,
        listed_models: r
            .get::<_, Option<String>>(9)?
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default(),
        api: Api::from_id(&r.get::<_, String>(10)?).unwrap_or_default(),
    })
}

pub(crate) const BACKEND_COLS: &str = "id, name, base_url, upstream_api_key, enabled, is_default, last_sync_at, \
     last_sync_error, max_concurrent, listed_models, api";

pub(crate) fn model_from_row(r: &rusqlite::Row) -> rusqlite::Result<Model> {
    Ok(Model {
        id: r.get(0)?,
        backend_id: r.get(1)?,
        upstream_name: r.get(2)?,
        alias: r.get(3)?,
        enabled: r.get::<_, i64>(4)? != 0,
        created_at: r.get(5)?,
        manual: r.get::<_, i64>(6)? != 0,
        route_map_id: r.get(7)?,
        suspended: r.get(8)?,
    })
}

pub(crate) const MODEL_COLS: &str =
    "id, backend_id, upstream_name, alias, enabled, created_at, manual, route_map_id, suspended";

pub async fn add_backend(
    db: &Db,
    name: &str,
    base_url: &str,
    upstream_api_key: Option<String>,
    is_default: bool,
) -> Result<i64> {
    add_backend_as(db, Api::OpenAi, name, base_url, upstream_api_key, is_default).await
}

pub async fn add_backend_as(
    db: &Db,
    api: Api,
    name: &str,
    base_url: &str,
    upstream_api_key: Option<String>,
    is_default: bool,
) -> Result<i64> {
    let name = name.to_string();
    let mut base_url = base_url.trim_end_matches('/').to_string();
    // Anthropic's clients take the URL without it, so that is what providers
    // write in their instructions.
    if api == Api::Anthropic && !base_url.ends_with("/v1") {
        base_url.push_str("/v1");
    }
    // The admin who sets a backend is trusted — the proxy is meant to reach
    // internal GPU hosts, so we cannot block private addresses without
    // defeating the point. But a `file://` or a URL carrying credentials is
    // never a legitimate OpenAI base, and refusing them costs nothing.
    let lower = base_url.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        anyhow::bail!("base_url must be an http(s) URL");
    }
    if base_url
        .split_once("//")
        .and_then(|(_, rest)| rest.split('/').next())
        .map(|authority| authority.contains('@'))
        .unwrap_or(false)
    {
        anyhow::bail!("base_url must not embed credentials");
    }
    db.call(move |c| {
        let tx = c.transaction()?;
        if is_default {
            tx.execute("UPDATE backends SET is_default = 0", [])?;
        }
        tx.execute(
            "INSERT INTO backends (name, base_url, upstream_api_key, is_default, api) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![name, base_url, upstream_api_key, is_default as i64, api.id()],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(id)
    })
    .await
}

pub async fn add_model(db: &Db, backend_id: i64, upstream_name: &str, alias: &str) -> Result<i64> {
    let upstream_name = upstream_name.to_string();
    let alias = alias.to_string();
    db.call(move |c| {
        c.execute(
            "INSERT INTO models (backend_id, upstream_name, alias, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![backend_id, upstream_name, alias, crate::db::now()],
        )?;
        Ok(c.last_insert_rowid())
    })
    .await
}

pub async fn resolve(db: &Db, alias: &str) -> Result<Option<(Model, Backend)>> {
    Ok(db.catalog()?.resolve(alias))
}

pub async fn default_backend(db: &Db) -> Result<Option<Backend>> {
    Ok(db.catalog()?.default_backend())
}

pub async fn list_backends(db: &Db) -> Result<Vec<Backend>> {
    db.call(move |c| {
        let mut stmt = c.prepare(&format!("SELECT {BACKEND_COLS} FROM backends ORDER BY id"))?;
        let rows = stmt.query_map([], backend_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })
    .await
}

pub async fn list_models(db: &Db) -> Result<Vec<Model>> {
    db.call(move |c| {
        let mut stmt = c.prepare(&format!("SELECT {MODEL_COLS} FROM models ORDER BY alias"))?;
        let rows = stmt.query_map([], model_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })
    .await
}

pub async fn models_for_key(db: &Db, key: &ApiKey) -> Result<Vec<Model>> {
    Ok(db.catalog()?.models_for_key(key))
}

pub async fn set_model_enabled(db: &Db, model_id: i64, enabled: bool) -> Result<()> {
    db.call(move |c| {
        c.execute("UPDATE models SET enabled = ?1 WHERE id = ?2", rusqlite::params![enabled as i64, model_id])?;
        Ok(())
    })
    .await
}

pub async fn set_model_alias(db: &Db, model_id: i64, alias: &str) -> Result<()> {
    let alias = alias.to_string();
    db.call(move |c| {
        c.execute("UPDATE models SET alias = ?1 WHERE id = ?2", rusqlite::params![alias, model_id])
            .map_err(|e| unique_or(e, ALIAS_TAKEN))?;
        Ok(())
    })
    .await
}

/// Adds an entry for a model the backend listed at its last sync. Several
/// entries may share one backend model under different aliases. While the
/// backend's models are suspended as unreachable, so is the new one.
pub async fn add_manual_model(
    db: &Db,
    backend_id: i64,
    upstream_name: &str,
    alias: &str,
    route_map_id: Option<i64>,
) -> Result<i64> {
    let upstream_name = upstream_name.to_string();
    let alias = alias.trim().to_string();
    anyhow::ensure!(!alias.is_empty(), "alias must not be empty");
    db.call(move |c| {
        let backend = c
            .query_row(&format!("SELECT {BACKEND_COLS} FROM backends WHERE id = ?1"), [backend_id], backend_from_row)
            .optional()?
            .context("backend does not exist")?;
        anyhow::ensure!(
            backend.listed_models.contains(&upstream_name),
            "backend {} does not list a model named {upstream_name}",
            backend.name
        );
        if let Some(id) = route_map_id {
            crate::routes::ensure_map(c, id)?;
        }
        c.execute(
            "INSERT INTO models (backend_id, upstream_name, alias, created_at, manual, route_map_id, suspended)
             VALUES (?1, ?2, ?3, ?4, 1, ?5,
                     (SELECT suspended FROM models WHERE backend_id = ?1 AND suspended LIKE ?6 || '%' LIMIT 1))",
            rusqlite::params![backend_id, upstream_name, alias, crate::db::now(), route_map_id, UNREACHABLE],
        )
        .map_err(|e| unique_or(e, ALIAS_TAKEN))?;
        Ok(c.last_insert_rowid())
    })
    .await
}

/// Deletes a manual or suspended model with its key grants. An active synced
/// one is refused: the next sync would add it again.
pub async fn delete_model(db: &Db, model_id: i64) -> Result<()> {
    db.call(move |c| {
        let deletable: bool = c
            .query_row("SELECT manual != 0 OR suspended IS NOT NULL FROM models WHERE id = ?1", [model_id], |r| {
                r.get(0)
            })
            .optional()?
            .context("model does not exist")?;
        anyhow::ensure!(deletable, "only manual or suspended models can be deleted");
        c.execute("DELETE FROM models WHERE id = ?1", [model_id])?;
        Ok(())
    })
    .await
}

/// Assigns a route mapping to a model, or none.
pub async fn set_model_route_map(db: &Db, model_id: i64, map_id: Option<i64>) -> Result<()> {
    db.call(move |c| {
        if let Some(id) = map_id {
            crate::routes::ensure_map(c, id)?;
        }
        let n = c.execute("UPDATE models SET route_map_id = ?1 WHERE id = ?2", rusqlite::params![map_id, model_id])?;
        anyhow::ensure!(n > 0, "model does not exist");
        Ok(())
    })
    .await
}

/// The queues of every backend.
pub(crate) fn load_queues(c: &rusqlite::Connection) -> Result<HashMap<i64, BackendQueues>> {
    let rules = |r: &rusqlite::Row| -> rusqlite::Result<QueueRules> {
        Ok(QueueRules {
            max_concurrent: r.get("max_concurrent")?,
            switch_secs: r.get("switch_secs")?,
            key_turn_secs: r.get("key_turn_secs")?,
            hold_secs: r.get("hold_secs")?,
        })
    };
    let mut out: HashMap<i64, BackendQueues> = c
        .prepare("SELECT id, max_concurrent, switch_secs, key_turn_secs, hold_secs FROM backends")?
        .query_map([], |r| Ok((r.get("id")?, BackendQueues { main: rules(r)?, ..BackendQueues::default() })))?
        .collect::<rusqlite::Result<_>>()?;
    let mut stmt = c.prepare("SELECT * FROM queues ORDER BY id")?;
    for row in stmt.query_map([], |r| {
        Ok((r.get::<_, i64>("backend_id")?, SideQueue { id: r.get("id")?, name: r.get("name")?, rules: rules(r)? }))
    })? {
        let (backend, queue) = row?;
        out.entry(backend).or_default().side.push(queue);
    }
    let mut stmt = c.prepare("SELECT backend_id, upstream_name, queue_id, same_as, priority FROM model_queue")?;
    for row in stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            ModelQueue { queue_id: r.get(2)?, same_as: r.get(3)?, priority: r.get(4)? },
        ))
    })? {
        let (backend, model, m) = row?;
        out.entry(backend).or_default().models.insert(model, m);
    }
    Ok(out)
}

/// Saves a backend's queue settings and names. `add_queue` and `delete_queue` decide
/// which side queues there are.
pub async fn save_queues(db: &Db, backend_id: i64, queues: BackendQueues) -> Result<()> {
    db.call(move |c| {
        let tx = c.transaction()?;
        let m = queues.main;
        let n = tx.execute(
            "UPDATE backends SET max_concurrent = ?1, switch_secs = ?2, key_turn_secs = ?3, hold_secs = ?4 \
             WHERE id = ?5",
            rusqlite::params![m.max_concurrent, m.switch_secs, m.key_turn_secs, m.hold_secs, backend_id],
        )?;
        anyhow::ensure!(n > 0, "backend does not exist");
        // Out of the way first, so that two queues can swap names.
        tx.execute("UPDATE queues SET name = char(0) || id WHERE backend_id = ?1", [backend_id])?;
        for q in &queues.side {
            tx.execute(
                "UPDATE queues SET max_concurrent = ?1, switch_secs = ?2, key_turn_secs = ?3, hold_secs = ?4, \
                 name = ?5 WHERE id = ?6 AND backend_id = ?7",
                rusqlite::params![
                    q.rules.max_concurrent,
                    q.rules.switch_secs,
                    q.rules.key_turn_secs,
                    q.rules.hold_secs,
                    q.name,
                    q.id,
                    backend_id
                ],
            )?;
        }
        tx.execute("DELETE FROM model_queue WHERE backend_id = ?1", [backend_id])?;
        for (model, m) in queues.models.iter().filter(|(_, m)| **m != ModelQueue::default()) {
            tx.execute(
                "INSERT INTO model_queue (backend_id, upstream_name, queue_id, same_as, priority) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![backend_id, model, m.queue_id, m.same_as, m.priority],
            )?;
        }
        tx.commit()?;
        Ok(())
    })
    .await
}

/// Adds a queue beside the backend's main one, for one request at a time.
pub async fn add_queue(db: &Db, backend_id: i64, name: &str) -> Result<i64> {
    let name = name.trim().to_string();
    anyhow::ensure!(!name.is_empty(), "name must not be empty");
    db.call(move |c| {
        c.execute(
            "INSERT INTO queues (backend_id, name, max_concurrent) VALUES (?1, ?2, 1)",
            rusqlite::params![backend_id, name],
        )
        .map_err(|e| unique_or(e, "a queue with this name already exists"))?;
        Ok(c.last_insert_rowid())
    })
    .await
}

/// Deletes a side queue; its models return to the main queue.
pub async fn delete_queue(db: &Db, backend_id: i64, queue_id: i64) -> Result<()> {
    db.call(move |c| {
        c.execute("DELETE FROM queues WHERE id = ?1 AND backend_id = ?2", [queue_id, backend_id])?;
        Ok(())
    })
    .await
}

pub async fn make_default(db: &Db, backend_id: i64) -> Result<()> {
    db.call(move |c| {
        let tx = c.transaction()?;
        tx.execute("UPDATE backends SET is_default = 0", [])?;
        tx.execute("UPDATE backends SET is_default = 1 WHERE id = ?1", [backend_id])?;
        tx.commit()?;
        Ok(())
    })
    .await
}

/// What one sync of a backend's model list changed, by upstream name.
#[derive(Debug, Default)]
pub struct ModelSync {
    pub added: Vec<String>,
    /// Active before, no longer listed.
    pub suspended: Vec<String>,
    /// Suspended before, listed again.
    pub resumed: Vec<String>,
    /// Taken over, with alias and grants, from a backend that no longer lists it.
    pub moved: Vec<String>,
    /// Duplicate synced rows for one name.
    pub removed: Vec<String>,
    /// Listed upstream but not added: the name is already another model's alias.
    pub clashed: Vec<String>,
}

impl ModelSync {
    pub fn is_noop(&self) -> bool {
        !self.changed() && self.clashed.is_empty()
    }

    fn changed(&self) -> bool {
        [&self.added, &self.suspended, &self.resumed, &self.moved, &self.removed].iter().any(|names| !names.is_empty())
    }
}

/// Bounds the `/models` fetch, so a backend that accepts the connection and
/// never answers cannot hold up the admin page or the sync loop.
const SYNC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How often a backend with a suspended model or a failed sync is asked again.
const RECHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// Fetches `{base_url}/models`, applies it to the backend's models and records
/// the outcome on the backend. Models the backend does not list are suspended,
/// all of them if the fetch fails twice in a row; alias, grants, mapping and
/// `enabled` stay.
pub async fn sync_models(db: &Db, backend_id: i64) -> Result<ModelSync> {
    let lock = db.sync_lock(backend_id);
    let _guard = lock.lock().await;
    let backend = db
        .call(move |c| {
            Ok(c.query_row(
                &format!("SELECT {BACKEND_COLS} FROM backends WHERE id = ?1"),
                [backend_id],
                backend_from_row,
            )?)
        })
        .await?;
    match fetch_model_names(&backend).await {
        Ok(names) => apply_model_list(db, backend_id, names).await,
        Err(e) => {
            let first = backend.last_sync_error.is_none();
            let suspended = record_sync_failure(db, backend_id, format!("{e:#}"), !first).await?;
            if suspended > 0 {
                tracing::warn!(backend = %backend.name, "model sync failed again, {suspended} models suspended: {e:#}");
            } else if first {
                tracing::warn!(backend = %backend.name, "model sync failed: {e:#}");
            } else {
                tracing::debug!(backend = %backend.name, "model sync still failing: {e:#}");
            }
            Err(e)
        }
    }
}

/// The names the backend lists, sorted and without duplicates.
async fn fetch_model_names(backend: &Backend) -> Result<Vec<String>> {
    let req = backend.list_models(&reqwest::Client::new()).timeout(SYNC_TIMEOUT);
    let body: serde_json::Value = req.send().await?.error_for_status()?.json().await?;
    let mut names: Vec<String> = body["data"]
        .as_array()
        .context("upstream /models response has no data array")?
        .iter()
        .filter_map(|m| m["id"].as_str().map(String::from))
        .collect();
    names.sort();
    names.dedup();
    Ok(names)
}

// Every write to `models` or `backends` rebuilds the catalog, so both
// functions below touch only rows whose value changes.

/// Returns how many active models it suspended.
async fn record_sync_failure(db: &Db, backend_id: i64, error: String, suspend: bool) -> Result<i64> {
    db.call(move |c| {
        let tx = c.transaction()?;
        let mut active = 0;
        if suspend {
            active = tx.query_row(
                "SELECT count(*) FROM models WHERE backend_id = ?1 AND suspended IS NULL",
                [backend_id],
                |r| r.get(0),
            )?;
            // "No longer lists" stays: it lets the entry move to another backend.
            tx.execute(
                "UPDATE models SET suspended = ?1 WHERE backend_id = ?2 AND suspended IS NOT ?1
                 AND (suspended IS NULL OR suspended LIKE ?3 || '%')",
                rusqlite::params![format!("{UNREACHABLE}{error}"), backend_id, UNREACHABLE],
            )?;
        }
        tx.execute(
            "UPDATE backends SET last_sync_error = ?1 WHERE id = ?2 AND last_sync_error IS NOT ?1",
            rusqlite::params![error, backend_id],
        )?;
        tx.commit()?;
        Ok(active)
    })
    .await
}

async fn apply_model_list(db: &Db, backend_id: i64, names: Vec<String>) -> Result<ModelSync> {
    db.call(move |c| {
        let tx = c.transaction()?;
        let mut sync = ModelSync::default();
        let existing: Vec<Model> = {
            let mut stmt = tx.prepare(&format!("SELECT {MODEL_COLS} FROM models WHERE backend_id = ?1 ORDER BY id"))?;
            let rows = stmt.query_map([backend_id], model_from_row)?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let mut synced = std::collections::HashSet::new();
        for m in existing {
            // Ordered by id, so the oldest row of a duplicated name is kept.
            if !m.manual && !synced.insert(m.upstream_name.clone()) {
                tx.execute("DELETE FROM models WHERE id = ?1", [m.id])?;
                sync.removed.push(m.upstream_name);
                continue;
            }
            let listed = names.binary_search(&m.upstream_name).is_ok();
            let reason = (!listed).then(|| not_listed(&m.upstream_name));
            if reason == m.suspended {
                continue;
            }
            tx.execute("UPDATE models SET suspended = ?1 WHERE id = ?2", rusqlite::params![reason, m.id])?;
            if listed {
                sync.resumed.push(m.upstream_name);
            } else if m.suspended.is_none() {
                sync.suspended.push(m.upstream_name);
            }
        }
        tx.execute(
            "UPDATE backends SET listed_models = ?1 WHERE id = ?2 AND listed_models IS NOT ?1",
            rusqlite::params![serde_json::to_string(&names)?, backend_id],
        )?;
        for name in names.into_iter().filter(|name| !synced.contains(name)) {
            let moved = tx.execute(
                "UPDATE models SET backend_id = ?1, suspended = NULL
                 WHERE alias = ?2 AND upstream_name = ?2 AND manual = 0 AND backend_id != ?1 AND suspended = ?3",
                rusqlite::params![backend_id, name, not_listed(&name)],
            )?;
            if moved > 0 {
                sync.moved.push(name);
                continue;
            }
            let n = tx.execute(
                "INSERT OR IGNORE INTO models (backend_id, upstream_name, alias, created_at)
                 VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![backend_id, name, name, crate::db::now()],
            )?;
            if n > 0 {
                sync.added.push(name);
            } else {
                sync.clashed.push(name);
            }
        }
        tx.execute(
            "UPDATE backends SET last_sync_at = ?1, last_sync_error = NULL WHERE id = ?2",
            rusqlite::params![crate::db::now(), backend_id],
        )?;
        tx.commit()?;
        Ok(sync)
    })
    .await
}

/// One pass over every enabled backend.
pub async fn sync_all(db: &Db) {
    sync_pass(db, false).await
}

/// One pass over the enabled backends with a suspended model or a failed sync,
/// and those listing a model that was dropped elsewhere and can move to them.
pub async fn sync_suspended(db: &Db) {
    sync_pass(db, true).await
}

/// All backends at once, so a dead one does not hold up the others.
async fn sync_pass(db: &Db, recheck: bool) {
    let backends = db
        .call(move |c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {BACKEND_COLS} FROM backends WHERE enabled = 1 AND (?1 = 0 OR last_sync_error IS NOT NULL OR EXISTS
                 (SELECT 1 FROM models WHERE suspended IS NOT NULL AND (backend_id = backends.id OR
                  (manual = 0 AND alias = upstream_name AND suspended NOT LIKE ?2 || '%' AND upstream_name IN
                   (SELECT value FROM json_each(backends.listed_models)))))) ORDER BY id"
            ))?;
            let rows = stmt.query_map(rusqlite::params![recheck, UNREACHABLE], backend_from_row)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await;
    let backends = match backends {
        Ok(b) => b,
        Err(e) => {
            tracing::error!("model sync: cannot list backends: {e:#}");
            return;
        }
    };
    let syncs = backends.iter().map(|b| async move {
        match sync_models(db, b.id).await {
            // An alias clash persists, so re-checks do not repeat it.
            Ok(s) if s.is_noop() || (recheck && !s.changed()) => {}
            Ok(s) => tracing::info!(
                backend = %b.name, added = ?s.added, suspended = ?s.suspended, resumed = ?s.resumed,
                moved = ?s.moved, removed = ?s.removed, clashed = ?s.clashed, "model sync changed the model list"
            ),
            // `sync_models` has logged it.
            Err(_) => {}
        }
    });
    futures_util::future::join_all(syncs).await;
}

/// Syncs every enabled backend at startup and then every `interval`; in
/// between, re-checks those with a suspended model or a failed sync.
pub fn spawn_model_sync(db: Db, interval: std::time::Duration) {
    tokio::spawn(async move {
        loop {
            sync_all(&db).await;
            let done = tokio::time::Instant::now();
            loop {
                tokio::time::sleep(interval.saturating_sub(done.elapsed()).min(RECHECK_INTERVAL)).await;
                if done.elapsed() >= interval {
                    break;
                }
                sync_suspended(&db).await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::testdb;

    #[tokio::test]
    async fn resolve_alias() {
        let db = testdb().await;
        let b = add_backend(&db, "gpu1", "http://127.0.0.1:9999", None, true).await.unwrap();
        add_model(&db, b, "qwen3-8b-q4", "qwen3-8b").await.unwrap();
        let (m, be) = resolve(&db, "qwen3-8b").await.unwrap().unwrap();
        assert_eq!(m.upstream_name, "qwen3-8b-q4");
        assert_eq!(be.name, "gpu1");
        assert!(resolve(&db, "nope").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn disabled_model_does_not_resolve() {
        let db = testdb().await;
        let b = add_backend(&db, "gpu1", "http://x", None, true).await.unwrap();
        let mid = add_model(&db, b, "m", "m").await.unwrap();
        db.call(move |c| {
            c.execute("UPDATE models SET enabled = 0 WHERE id = ?1", [mid])?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(resolve(&db, "m").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn models_for_key_respects_grants() {
        let db = testdb().await;
        let b = add_backend(&db, "gpu1", "http://x", None, true).await.unwrap();
        let a_id = add_model(&db, b, "a", "a").await.unwrap();
        add_model(&db, b, "b", "b").await.unwrap();
        let plain_all = crate::keys::create(&db, "all", true, &[], None).await.unwrap();
        let plain_one = crate::keys::create(&db, "one", false, &[a_id], None).await.unwrap();
        let k_all = crate::keys::authenticate(&db, &plain_all).await.unwrap().unwrap();
        let k_one = crate::keys::authenticate(&db, &plain_one).await.unwrap().unwrap();
        assert_eq!(models_for_key(&db, &k_all).await.unwrap().len(), 2);
        let one = models_for_key(&db, &k_one).await.unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].alias, "a");
    }

    /// Serves `/models` from a list the test can change between imports.
    async fn mock_upstream(ids: &[&str]) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let (url, list, _) = counting_upstream(ids).await;
        (url, list)
    }

    /// `mock_upstream` that also counts the requests.
    async fn counting_upstream(
        ids: &[&str],
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        let list = std::sync::Arc::new(std::sync::Mutex::new(ids.iter().map(|s| s.to_string()).collect::<Vec<_>>()));
        let served = list.clone();
        let app = axum::Router::new().route(
            "/models",
            axum::routing::get(move || {
                let served = served.clone();
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    let data: Vec<_> =
                        served.lock().unwrap().iter().map(|id| serde_json::json!({ "id": id })).collect();
                    axum::Json(serde_json::json!({ "data": data }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), list, hits)
    }

    #[tokio::test]
    async fn sync_models_dedups() {
        let db = testdb().await;
        let (url, _) = mock_upstream(&["qwen3-8b", "bge-m3"]).await;
        let b = add_backend(&db, "gpu1", &url, None, true).await.unwrap();
        let mut sync = sync_models(&db, b).await.unwrap();
        sync.added.sort();
        assert_eq!(sync.added, vec!["bge-m3".to_string(), "qwen3-8b".to_string()]);
        assert!(sync_models(&db, b).await.unwrap().is_noop());
    }

    /// A renamed alias must not make the next import add the same upstream
    /// model a second time.
    #[tokio::test]
    async fn sync_keeps_renamed_alias_single() {
        let db = testdb().await;
        let (url, _) = mock_upstream(&["qwen3-8b-q4"]).await;
        let b = add_backend(&db, "gpu1", &url, None, true).await.unwrap();
        sync_models(&db, b).await.unwrap();
        let id = list_models(&db).await.unwrap()[0].id;
        set_model_alias(&db, id, "qwen3").await.unwrap();

        assert!(sync_models(&db, b).await.unwrap().is_noop());
        let models = list_models(&db).await.unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].alias, "qwen3");
    }

    /// The model list follows the backend: what it stops listing is
    /// suspended, what it starts listing is added.
    #[tokio::test]
    async fn sync_follows_upstream_changes() {
        let db = testdb().await;
        let (url, list) = mock_upstream(&["llama-3.1-8b", "bge-m3"]).await;
        let b = add_backend(&db, "gpu1", &url, None, true).await.unwrap();
        sync_models(&db, b).await.unwrap();

        *list.lock().unwrap() = vec!["llama-3.1-8b-instruct".into(), "bge-m3".into()];
        let sync = sync_models(&db, b).await.unwrap();
        assert_eq!(sync.added, vec!["llama-3.1-8b-instruct".to_string()]);
        assert_eq!(sync.suspended, vec!["llama-3.1-8b".to_string()]);
        let models = list_models(&db).await.unwrap();
        assert_eq!(models.len(), 3);
        let gone = models.iter().find(|m| m.upstream_name == "llama-3.1-8b").unwrap();
        assert_eq!(gone.suspended.as_deref(), Some("backend no longer lists `llama-3.1-8b`"));
    }

    /// Only the synced backend's models are touched, and a name another
    /// backend already uses as an alias is reported instead of dropped.
    #[tokio::test]
    async fn sync_reports_alias_clash_and_spares_other_backends() {
        let db = testdb().await;
        let (url1, _) = mock_upstream(&["shared"]).await;
        let (url2, _) = mock_upstream(&["shared", "own"]).await;
        let b1 = add_backend(&db, "gpu1", &url1, None, true).await.unwrap();
        let b2 = add_backend(&db, "gpu2", &url2, None, false).await.unwrap();
        sync_models(&db, b1).await.unwrap();

        let sync = sync_models(&db, b2).await.unwrap();
        assert_eq!(sync.added, vec!["own".to_string()]);
        assert_eq!(sync.clashed, vec!["shared".to_string()]);
        assert!(sync.removed.is_empty());
        let models = list_models(&db).await.unwrap();
        assert_eq!(models.iter().filter(|m| m.backend_id == b1).count(), 1);
    }

    /// Rows that earlier builds duplicated (same backend, same upstream name)
    /// collapse to the oldest one, which keeps its alias and key grants.
    #[tokio::test]
    async fn sync_collapses_existing_duplicates() {
        let db = testdb().await;
        let (url, _) = mock_upstream(&["m"]).await;
        let b = add_backend(&db, "gpu1", &url, None, true).await.unwrap();
        let keep = add_model(&db, b, "m", "renamed").await.unwrap();
        add_model(&db, b, "m", "m").await.unwrap();

        let sync = sync_models(&db, b).await.unwrap();
        assert_eq!(sync.removed, vec!["m".to_string()]);
        let models = list_models(&db).await.unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, keep);
    }

    /// An empty list suspends every model; none is deleted.
    #[tokio::test]
    async fn empty_list_suspends() {
        let db = testdb().await;
        let (url, list) = mock_upstream(&["a", "b"]).await;
        let b = add_backend(&db, "gpu1", &url, None, true).await.unwrap();
        sync_models(&db, b).await.unwrap();

        list.lock().unwrap().clear();
        let sync = sync_models(&db, b).await.unwrap();
        assert_eq!(sync.suspended.len(), 2);
        let models = list_models(&db).await.unwrap();
        assert!(models.len() == 2 && models.iter().all(|m| m.suspended.is_some()));
        let be = &list_backends(&db).await.unwrap()[0];
        assert!(be.last_sync_error.is_none() && be.last_sync_at.is_some());
    }

    /// One failed sync is only recorded; the second in a row suspends.
    #[tokio::test]
    async fn sync_against_unreachable_backend_suspends_models() {
        let db = testdb().await;
        let b = add_backend(&db, "gpu1", "http://127.0.0.1:1", None, true).await.unwrap();
        add_model(&db, b, "m", "m").await.unwrap();
        assert!(sync_models(&db, b).await.is_err());
        assert!(list_backends(&db).await.unwrap()[0].last_sync_error.is_some());
        assert!(resolve(&db, "m").await.unwrap().is_some());

        assert!(sync_models(&db, b).await.is_err());
        let models = list_models(&db).await.unwrap();
        assert_eq!(models.len(), 1);
        assert!(models[0].suspended.as_deref().unwrap().starts_with("backend unreachable: "));
        let be = &list_backends(&db).await.unwrap()[0];
        assert!(be.last_sync_error.is_some() && be.last_sync_at.is_none());
    }

    /// A pass syncs enabled backends and leaves disabled ones untouched.
    #[tokio::test]
    async fn sync_all_skips_disabled_backends() {
        let db = testdb().await;
        let (url, _) = mock_upstream(&["m"]).await;
        let on = add_backend(&db, "on", &url, None, true).await.unwrap();
        let off = add_backend(&db, "off", &url, None, false).await.unwrap();
        db.call(move |c| {
            c.execute("UPDATE backends SET enabled = 0 WHERE id = ?1", [off])?;
            Ok(())
        })
        .await
        .unwrap();
        sync_all(&db).await;
        let models = list_models(&db).await.unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].backend_id, on);
    }

    async fn model(db: &Db, id: i64) -> Model {
        list_models(db).await.unwrap().into_iter().find(|m| m.id == id).expect("model row")
    }

    async fn set_base_url(db: &Db, backend_id: i64, url: &str) {
        let url = url.to_string();
        db.call(move |c| Ok(c.execute("UPDATE backends SET base_url = ?1 WHERE id = ?2", (url, backend_id))?))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn gone_model_is_suspended_not_deleted() {
        let db = testdb().await;
        let (url, list) = mock_upstream(&["a", "b"]).await;
        let be = add_backend(&db, "gpu1", &url, None, true).await.unwrap();
        sync_models(&db, be).await.unwrap();
        let b = list_models(&db).await.unwrap()[1].id;
        let plain = crate::keys::create(&db, "k", false, &[b], None).await.unwrap();
        let key = crate::keys::authenticate(&db, &plain).await.unwrap().unwrap();

        *list.lock().unwrap() = vec!["a".into()];
        sync_models(&db, be).await.unwrap();
        assert_eq!(model(&db, b).await.suspended.as_deref(), Some("backend no longer lists `b`"));
        assert_eq!(crate::keys::model_ids(&db, key.id).await.unwrap(), vec![b]);
        assert!(resolve(&db, "b").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn failed_sync_suspends_and_recovery_keeps_grants() {
        let db = testdb().await;
        let (url, _) = mock_upstream(&["a"]).await;
        let be = add_backend(&db, "gpu1", &url, None, true).await.unwrap();
        sync_models(&db, be).await.unwrap();
        let id = list_models(&db).await.unwrap()[0].id;
        let map = crate::routes::create_map(&db, "tts").await.unwrap();
        set_model_route_map(&db, id, Some(map)).await.unwrap();
        let plain = crate::keys::create(&db, "k", false, &[id], None).await.unwrap();
        let key = crate::keys::authenticate(&db, &plain).await.unwrap().unwrap();

        set_base_url(&db, be, "http://127.0.0.1:1").await;
        for _ in 0..2 {
            assert!(sync_models(&db, be).await.is_err());
        }
        assert!(model(&db, id).await.suspended.unwrap().starts_with("backend unreachable: "));

        set_base_url(&db, be, &url).await;
        let sync = sync_models(&db, be).await.unwrap();
        assert_eq!(sync.resumed, vec!["a".to_string()]);
        let m = model(&db, id).await;
        assert_eq!((m.suspended, m.route_map_id, m.alias.as_str()), (None, Some(map), "a"));
        assert_eq!(crate::keys::model_ids(&db, key.id).await.unwrap(), vec![id]);
        assert!(resolve(&db, "a").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn manual_rows_survive_and_follow_the_list() {
        let db = testdb().await;
        let (url, list) = mock_upstream(&["a"]).await;
        let be = add_backend(&db, "gpu1", &url, None, true).await.unwrap();
        sync_models(&db, be).await.unwrap();
        let map = crate::routes::create_map(&db, "tts").await.unwrap();
        let id = add_manual_model(&db, be, "a", "a-tts", Some(map)).await.unwrap();
        let other = add_manual_model(&db, be, "a", "a-two", None).await.unwrap();
        let plain = crate::keys::create(&db, "k", false, &[id], None).await.unwrap();
        let key = crate::keys::authenticate(&db, &plain).await.unwrap().unwrap();

        // Manual rows are no duplicates, of the synced row or of each other.
        let sync = sync_models(&db, be).await.unwrap();
        assert!(sync.is_noop(), "{sync:?}");
        assert_eq!(list_models(&db).await.unwrap().len(), 3);

        list.lock().unwrap().clear();
        sync_models(&db, be).await.unwrap();
        for id in [id, other] {
            assert_eq!(model(&db, id).await.suspended.as_deref(), Some("backend no longer lists `a`"));
        }

        *list.lock().unwrap() = vec!["a".into()];
        let sync = sync_models(&db, be).await.unwrap();
        assert!(sync.removed.is_empty() && sync.added.is_empty(), "{sync:?}");
        let m = model(&db, id).await;
        assert_eq!((m.suspended, m.route_map_id, m.manual), (None, Some(map), true));
        assert_eq!(model(&db, other).await.suspended, None);
        assert_eq!(crate::keys::model_ids(&db, key.id).await.unwrap(), vec![id]);
    }

    /// Sync never creates a manual entry, and a manual one does not stand in
    /// for the synced entry.
    #[tokio::test]
    async fn manual_row_does_not_replace_the_synced_one() {
        let db = testdb().await;
        let (url, _) = mock_upstream(&["a"]).await;
        let be = add_backend(&db, "gpu1", &url, None, true).await.unwrap();
        sync_models(&db, be).await.unwrap();
        let synced = list_models(&db).await.unwrap()[0].id;
        add_manual_model(&db, be, "a", "extra", None).await.unwrap();
        db.call(move |c| Ok(c.execute("DELETE FROM models WHERE id = ?1", [synced])?)).await.unwrap();
        assert_eq!(sync_models(&db, be).await.unwrap().added, vec!["a".to_string()]);
        assert_eq!(list_models(&db).await.unwrap().iter().filter(|m| m.manual).count(), 1);
    }

    #[tokio::test]
    async fn disabled_model_stays_disabled_after_resuming() {
        let db = testdb().await;
        let (url, list) = mock_upstream(&["a"]).await;
        let be = add_backend(&db, "gpu1", &url, None, true).await.unwrap();
        sync_models(&db, be).await.unwrap();
        let id = list_models(&db).await.unwrap()[0].id;
        set_model_enabled(&db, id, false).await.unwrap();

        list.lock().unwrap().clear();
        sync_models(&db, be).await.unwrap();
        *list.lock().unwrap() = vec!["a".into()];
        sync_models(&db, be).await.unwrap();
        let m = model(&db, id).await;
        assert!(!m.enabled && m.suspended.is_none());
        assert!(resolve(&db, "a").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn recheck_asks_only_backends_with_a_suspended_model() {
        use std::sync::atomic::Ordering::SeqCst;
        let db = testdb().await;
        let (url1, list1, hits1) = counting_upstream(&["a"]).await;
        let (url2, _, hits2) = counting_upstream(&["b"]).await;
        add_backend(&db, "gpu1", &url1, None, true).await.unwrap();
        add_backend(&db, "gpu2", &url2, None, false).await.unwrap();
        sync_all(&db).await;
        list1.lock().unwrap().clear();
        sync_all(&db).await;
        assert_eq!((hits1.load(SeqCst), hits2.load(SeqCst)), (2, 2));

        *list1.lock().unwrap() = vec!["a".into()];
        sync_suspended(&db).await;
        assert_eq!((hits1.load(SeqCst), hits2.load(SeqCst)), (3, 2));
        assert!(list_models(&db).await.unwrap().iter().all(|m| m.suspended.is_none()));

        sync_suspended(&db).await;
        assert_eq!((hits1.load(SeqCst), hits2.load(SeqCst)), (3, 2), "nothing left to re-check");
    }

    /// The sync that suspends models reports how many, so it is logged once.
    #[tokio::test]
    async fn failure_counts_the_models_it_suspends() {
        let db = testdb().await;
        let be = listed_backend(&db).await;
        add_model(&db, be, "a", "a").await.unwrap();
        add_model(&db, be, "b", "b").await.unwrap();
        for (suspend, n) in [(false, 0), (true, 2), (true, 0)] {
            assert_eq!(record_sync_failure(&db, be, "down".into(), suspend).await.unwrap(), n);
        }
    }

    #[tokio::test]
    async fn a_success_between_two_failures_keeps_models_active() {
        let db = testdb().await;
        let (url, _) = mock_upstream(&["a"]).await;
        let be = add_backend(&db, "gpu1", &url, None, true).await.unwrap();
        sync_models(&db, be).await.unwrap();
        for _ in 0..2 {
            set_base_url(&db, be, "http://127.0.0.1:1").await;
            assert!(sync_models(&db, be).await.is_err());
            assert!(resolve(&db, "a").await.unwrap().is_some());
            set_base_url(&db, be, &url).await;
            sync_models(&db, be).await.unwrap();
        }
    }

    #[tokio::test]
    async fn recheck_follows_up_a_first_failure() {
        let db = testdb().await;
        let be = add_backend(&db, "gpu1", "http://127.0.0.1:1", None, true).await.unwrap();
        let m = add_model(&db, be, "a", "a").await.unwrap();
        sync_all(&db).await;
        assert!(model(&db, m).await.suspended.is_none());
        sync_suspended(&db).await;
        assert!(model(&db, m).await.suspended.is_some());
    }

    #[tokio::test]
    async fn a_model_moves_to_the_backend_that_lists_it_now() {
        let db = testdb().await;
        let (url1, list1) = mock_upstream(&["m"]).await;
        let (url2, list2) = mock_upstream(&[]).await;
        let b1 = add_backend(&db, "gpu1", &url1, None, true).await.unwrap();
        let b2 = add_backend(&db, "gpu2", &url2, None, false).await.unwrap();
        sync_models(&db, b1).await.unwrap();
        let id = list_models(&db).await.unwrap()[0].id;
        let map = crate::routes::create_map(&db, "tts").await.unwrap();
        set_model_route_map(&db, id, Some(map)).await.unwrap();
        set_model_enabled(&db, id, false).await.unwrap();
        let plain = crate::keys::create(&db, "k", false, &[id], None).await.unwrap();
        let key = crate::keys::authenticate(&db, &plain).await.unwrap().unwrap();

        list1.lock().unwrap().clear();
        sync_models(&db, b1).await.unwrap();
        *list2.lock().unwrap() = vec!["m".into()];
        let sync = sync_models(&db, b2).await.unwrap();
        assert_eq!(sync.moved, ["m"]);
        assert!(sync.added.is_empty() && sync.clashed.is_empty() && !sync.is_noop(), "{sync:?}");
        assert_eq!(list_models(&db).await.unwrap().len(), 1);
        let m = model(&db, id).await;
        assert_eq!((m.backend_id, m.alias.as_str(), m.route_map_id), (b2, "m", Some(map)));
        assert!(m.suspended.is_none() && !m.enabled);
        assert_eq!(crate::keys::model_ids(&db, key.id).await.unwrap(), vec![id]);

        // The old backend does not take it back.
        *list1.lock().unwrap() = vec!["m".into()];
        assert_eq!(sync_models(&db, b1).await.unwrap().clashed, ["m"]);
        assert_eq!(model(&db, id).await.backend_id, b2);
    }

    #[tokio::test]
    async fn a_dropped_model_still_moves_after_its_backend_goes_down() {
        let db = testdb().await;
        let (url1, list1) = mock_upstream(&["m"]).await;
        let (url2, _) = mock_upstream(&["m"]).await;
        let b1 = add_backend(&db, "gpu1", &url1, None, true).await.unwrap();
        let b2 = add_backend(&db, "gpu2", &url2, None, false).await.unwrap();
        sync_models(&db, b1).await.unwrap();
        let id = list_models(&db).await.unwrap()[0].id;

        list1.lock().unwrap().clear();
        sync_models(&db, b1).await.unwrap();
        set_base_url(&db, b1, "http://127.0.0.1:1").await;
        for _ in 0..2 {
            assert!(sync_models(&db, b1).await.is_err());
        }
        assert_eq!(model(&db, id).await.suspended, Some(not_listed("m")));
        assert_eq!(sync_models(&db, b2).await.unwrap().moved, ["m"]);
    }

    /// The new backend was synced before the old one dropped the model.
    #[tokio::test]
    async fn recheck_moves_a_model_its_new_backend_already_lists() {
        let db = testdb().await;
        let (url1, list1) = mock_upstream(&["m"]).await;
        let (url2, _) = mock_upstream(&["m"]).await;
        let b1 = add_backend(&db, "gpu1", &url1, None, true).await.unwrap();
        let b2 = add_backend(&db, "gpu2", &url2, None, false).await.unwrap();
        sync_models(&db, b1).await.unwrap();
        assert_eq!(sync_models(&db, b2).await.unwrap().clashed, ["m"]);
        list1.lock().unwrap().clear();
        sync_models(&db, b1).await.unwrap();

        sync_suspended(&db).await;
        let m = &list_models(&db).await.unwrap()[0];
        assert_eq!((m.backend_id, m.suspended.as_deref()), (b2, None));
    }

    #[tokio::test]
    async fn other_entries_do_not_move() {
        // Suspended as unreachable, manual, and another backend model.
        for (upstream, manual, reason) in
            [("m", 0, format!("{UNREACHABLE}timeout")), ("m", 1, not_listed("m")), ("x", 0, not_listed("x"))]
        {
            let db = testdb().await;
            let (url, _) = mock_upstream(&["m"]).await;
            let b1 = add_backend(&db, "gpu1", "http://x", None, true).await.unwrap();
            let b2 = add_backend(&db, "gpu2", &url, None, false).await.unwrap();
            let id = add_model(&db, b1, upstream, "m").await.unwrap();
            db.call(move |c| {
                Ok(c.execute("UPDATE models SET suspended = ?1, manual = ?2 WHERE id = ?3", (reason, manual, id))?)
            })
            .await
            .unwrap();
            let sync = sync_models(&db, b2).await.unwrap();
            assert!(sync.moved.is_empty() && sync.clashed == ["m"], "{sync:?}");
            assert_eq!(model(&db, id).await.backend_id, b1);
        }
    }

    /// Serves `/models` through `answer`.
    async fn upstream_with<F, Fut>(answer: F) -> String
    where
        F: Fn() -> Fut + Clone + Send + Sync + 'static,
        Fut: std::future::Future<Output = serde_json::Value> + Send + 'static,
    {
        let app = axum::Router::new().route(
            "/models",
            axum::routing::get(move || {
                let answer = answer();
                async move { axum::Json(answer.await) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    /// The first request gets a slow, empty answer, the second lists the model.
    #[tokio::test]
    async fn an_older_sync_does_not_overwrite_a_newer_one() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let db = testdb().await;
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let started = std::sync::Arc::new(tokio::sync::Notify::new());
        let (counter, start) = (hits.clone(), started.clone());
        let url = upstream_with(move || {
            let first = counter.fetch_add(1, SeqCst) == 0;
            start.notify_one();
            async move {
                if first {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    return serde_json::json!({"data": []});
                }
                serde_json::json!({"data": [{"id": "a"}]})
            }
        })
        .await;
        let be = add_backend(&db, "gpu1", &url, None, true).await.unwrap();
        add_model(&db, be, "a", "a").await.unwrap();
        let (older, newer) = tokio::join!(sync_models(&db, be), async {
            started.notified().await;
            sync_models(&db, be).await
        });
        assert_eq!(older.unwrap().suspended, ["a"]);
        assert_eq!(newer.unwrap().resumed, ["a"]);
        assert!(resolve(&db, "a").await.unwrap().is_some());
    }

    /// Neither backend answers before both have been asked.
    #[tokio::test]
    async fn a_pass_asks_backends_at_the_same_time() {
        let db = testdb().await;
        let both = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        for name in ["one", "two"] {
            let both = both.clone();
            let url = upstream_with(move || {
                let both = both.clone();
                async move {
                    both.wait().await;
                    serde_json::json!({"data": [{"id": name}]})
                }
            })
            .await;
            add_backend(&db, name, &url, None, false).await.unwrap();
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), sync_all(&db)).await.unwrap();
        assert_eq!(list_models(&db).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn manual_model_on_an_unreachable_backend_starts_suspended() {
        let db = testdb().await;
        let be = listed_backend(&db).await;
        let synced = add_model(&db, be, "a", "a").await.unwrap();
        // One failure suspends nothing, so nothing is passed on.
        record_sync_failure(&db, be, "down".into(), false).await.unwrap();
        let early = add_manual_model(&db, be, "a", "early", None).await.unwrap();
        assert!(model(&db, early).await.suspended.is_none());

        record_sync_failure(&db, be, "down".into(), true).await.unwrap();
        let late = add_manual_model(&db, be, "a", "late", None).await.unwrap();
        let reason = model(&db, late).await.suspended;
        assert_eq!(reason.as_deref(), Some("backend unreachable: down"));
        assert_eq!(reason, model(&db, synced).await.suspended);

        // A sibling that is merely no longer listed says nothing about others.
        db.call(|c| Ok(c.execute("UPDATE models SET suspended = 'backend no longer lists `a`'", [])?)).await.unwrap();
        let other = add_manual_model(&db, be, "b", "other", None).await.unwrap();
        assert!(model(&db, other).await.suspended.is_none());
    }

    #[tokio::test]
    async fn listed_models_stored() {
        let db = testdb().await;
        let (url, list) = mock_upstream(&["b", "a", "a"]).await;
        let other = add_backend(&db, "other", &url, None, false).await.unwrap();
        add_model(&db, other, "x", "a").await.unwrap();
        let be = add_backend(&db, "gpu1", &url, None, true).await.unwrap();
        // A clashed name is listed all the same.
        assert_eq!(sync_models(&db, be).await.unwrap().clashed, vec!["a".to_string()]);
        assert_eq!(list_backends(&db).await.unwrap()[1].listed_models, ["a", "b"]);

        set_base_url(&db, be, "http://127.0.0.1:1").await;
        list.lock().unwrap().clear();
        assert!(sync_models(&db, be).await.is_err());
        assert_eq!(list_backends(&db).await.unwrap()[1].listed_models, ["a", "b"], "kept on failure");
    }

    /// A backend that has listed `a` and `b`, without any model rows.
    async fn listed_backend(db: &Db) -> i64 {
        let be = add_backend(db, "gpu1", "http://x", None, true).await.unwrap();
        db.call(move |c| Ok(c.execute(r#"UPDATE backends SET listed_models = '["a","b"]' WHERE id = ?1"#, [be])?))
            .await
            .unwrap();
        be
    }

    #[tokio::test]
    async fn manual_model_needs_a_listed_name() {
        let db = testdb().await;
        let be = listed_backend(&db).await;
        assert!(add_manual_model(&db, be, "nope", "x", None).await.is_err());
        assert!(add_manual_model(&db, be + 1, "a", "x", None).await.is_err());
        assert!(add_manual_model(&db, be, "a", "x", Some(99)).await.is_err());
        assert!(list_models(&db).await.unwrap().is_empty());
        let id = add_manual_model(&db, be, "a", "x", None).await.unwrap();
        assert!(model(&db, id).await.manual);
        let err = add_manual_model(&db, be, "b", "x", None).await.unwrap_err();
        assert_eq!(err.to_string(), "alias already in use");
    }

    #[tokio::test]
    async fn two_aliases_one_backend_model() {
        let db = testdb().await;
        let be = listed_backend(&db).await;
        add_manual_model(&db, be, "a", "one", None).await.unwrap();
        add_manual_model(&db, be, "a", "two", None).await.unwrap();
        for alias in ["one", "two"] {
            assert_eq!(resolve(&db, alias).await.unwrap().unwrap().0.upstream_name, "a");
        }
    }

    #[tokio::test]
    async fn delete_only_manual_or_suspended() {
        let db = testdb().await;
        let be = listed_backend(&db).await;
        let synced = add_model(&db, be, "a", "a").await.unwrap();
        let manual = add_manual_model(&db, be, "b", "m", None).await.unwrap();
        let plain = crate::keys::create(&db, "k", false, &[synced, manual], None).await.unwrap();
        let key = crate::keys::authenticate(&db, &plain).await.unwrap().unwrap();

        assert!(delete_model(&db, synced).await.is_err());
        delete_model(&db, manual).await.unwrap();
        assert_eq!(crate::keys::model_ids(&db, key.id).await.unwrap(), vec![synced]);
        db.call(move |c| Ok(c.execute("UPDATE models SET suspended = 'gone' WHERE id = ?1", [synced])?)).await.unwrap();
        delete_model(&db, synced).await.unwrap();
        assert!(list_models(&db).await.unwrap().is_empty());
        assert!(delete_model(&db, synced).await.is_err());
    }
}
