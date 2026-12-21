use crate::db::Db;
use crate::keys::ApiKey;
use anyhow::{Context, Result};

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
}

#[derive(Debug, Clone)]
pub struct Model {
    pub id: i64,
    pub backend_id: i64,
    pub upstream_name: String,
    pub alias: String,
    pub enabled: bool,
    /// Optional JSON object rewriting the `voice` field of an audio request
    /// before it is forwarded — `{"alloy": "af_alloy"}`. Backends name their
    /// voices whatever they like (Kokoro's `af_*`, Piper's language codes),
    /// while every stock OpenAI client sends `alloy`; this is where the two
    /// are reconciled. See `proxy::apply_voice_map`.
    pub voice_map: Option<String>,
    /// Unix seconds. Reported as `created` on `/v1/models`, which some clients
    /// require to be present. Rows written before this column existed carry 0.
    pub created_at: i64,
    /// Optional override for the path this model's requests are sent to,
    /// replacing the default "the client's path, minus `/v1`". A backend that
    /// speaks the OpenAI *body* but puts it somewhere else — whisper.cpp on
    /// `/inference`, a service behind `/api/v2/chat` — is reachable with this
    /// alone. `{model}` and `{path}` are substituted; see
    /// `proxy::upstream_suffix`.
    pub upstream_path: Option<String>,
}

fn backend_from_row(r: &rusqlite::Row) -> rusqlite::Result<Backend> {
    Ok(Backend {
        id: r.get(0)?,
        name: r.get(1)?,
        base_url: r.get(2)?,
        upstream_api_key: r.get(3)?,
        enabled: r.get::<_, i64>(4)? != 0,
        is_default: r.get::<_, i64>(5)? != 0,
        last_sync_at: r.get(6)?,
        last_sync_error: r.get(7)?,
    })
}

const BACKEND_COLS: &str = "id, name, base_url, upstream_api_key, enabled, is_default, last_sync_at, last_sync_error";

fn model_from_row(r: &rusqlite::Row) -> rusqlite::Result<Model> {
    Ok(Model {
        id: r.get(0)?,
        backend_id: r.get(1)?,
        upstream_name: r.get(2)?,
        alias: r.get(3)?,
        enabled: r.get::<_, i64>(4)? != 0,
        voice_map: r.get(5)?,
        created_at: r.get(6)?,
        upstream_path: r.get(7)?,
    })
}

const MODEL_COLS: &str = "id, backend_id, upstream_name, alias, enabled, voice_map, created_at, upstream_path";

pub async fn add_backend(
    db: &Db,
    name: &str,
    base_url: &str,
    upstream_api_key: Option<String>,
    is_default: bool,
) -> Result<i64> {
    let name = name.to_string();
    let base_url = base_url.trim_end_matches('/').to_string();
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
            "INSERT INTO backends (name, base_url, upstream_api_key, is_default) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![name, base_url, upstream_api_key, is_default as i64],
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
    let alias = alias.to_string();
    db.call(move |c| {
        let mut stmt = c.prepare(
            "SELECT m.id, m.backend_id, m.upstream_name, m.alias, m.enabled,
                    m.voice_map, m.created_at, m.upstream_path,
                    b.id, b.name, b.base_url, b.upstream_api_key, b.enabled, b.is_default,
                    b.last_sync_at, b.last_sync_error
             FROM models m JOIN backends b ON b.id = m.backend_id
             WHERE m.alias = ?1 AND m.enabled = 1 AND b.enabled = 1",
        )?;
        let row = stmt
            .query_row([alias], |r| {
                Ok((
                    Model {
                        id: r.get(0)?,
                        backend_id: r.get(1)?,
                        upstream_name: r.get(2)?,
                        alias: r.get(3)?,
                        enabled: r.get::<_, i64>(4)? != 0,
                        voice_map: r.get(5)?,
                        created_at: r.get(6)?,
                        upstream_path: r.get(7)?,
                    },
                    Backend {
                        id: r.get(8)?,
                        name: r.get(9)?,
                        base_url: r.get(10)?,
                        upstream_api_key: r.get(11)?,
                        enabled: r.get::<_, i64>(12)? != 0,
                        is_default: r.get::<_, i64>(13)? != 0,
                        last_sync_at: r.get(14)?,
                        last_sync_error: r.get(15)?,
                    },
                ))
            })
            .map(Some)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                e => Err(e),
            })?;
        Ok(row)
    })
    .await
}

pub async fn default_backend(db: &Db) -> Result<Option<Backend>> {
    db.call(move |c| {
        let mut stmt = c.prepare(&format!(
            "SELECT {BACKEND_COLS} FROM backends WHERE enabled = 1 ORDER BY is_default DESC, id ASC LIMIT 1"
        ))?;
        let b = stmt.query_row([], backend_from_row).map(Some).or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            e => Err(e),
        })?;
        Ok(b)
    })
    .await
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
    let all = key.all_models;
    let key_id = key.id;
    db.call(move |c| {
        let sql = if all {
            format!(
                "SELECT {MODEL_COLS} FROM models m
                 WHERE enabled = 1 AND EXISTS
                   (SELECT 1 FROM backends b WHERE b.id = m.backend_id AND b.enabled = 1)
                 ORDER BY alias"
            )
        } else {
            "SELECT m.id, m.backend_id, m.upstream_name, m.alias, m.enabled,
                    m.voice_map, m.created_at, m.upstream_path FROM models m
             JOIN key_models km ON km.model_id = m.id AND km.key_id = ?1
             JOIN backends b ON b.id = m.backend_id AND b.enabled = 1
             WHERE m.enabled = 1 ORDER BY m.alias"
                .to_string()
        };
        let mut stmt = c.prepare(&sql)?;
        let rows = if all {
            stmt.query_map([], model_from_row)?.collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            stmt.query_map([key_id], model_from_row)?.collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(rows)
    })
    .await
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
        c.execute("UPDATE models SET alias = ?1 WHERE id = ?2", rusqlite::params![alias, model_id])?;
        Ok(())
    })
    .await
}

/// Stores (or clears, with `None`) the voice rewrite map for one model. The
/// caller is responsible for handing over a JSON object; `parse_voice_map`
/// turns the admin form's `alloy=af_alloy, nova=af_nova` into one.
pub async fn set_model_voice_map(db: &Db, model_id: i64, map: Option<String>) -> Result<()> {
    db.call(move |c| {
        c.execute("UPDATE models SET voice_map = ?1 WHERE id = ?2", rusqlite::params![map, model_id])?;
        Ok(())
    })
    .await
}

/// Sets (or clears) a model's upstream path override.
pub async fn set_model_upstream_path(db: &Db, model_id: i64, path: Option<String>) -> Result<()> {
    db.call(move |c| {
        c.execute("UPDATE models SET upstream_path = ?1 WHERE id = ?2", rusqlite::params![path, model_id])?;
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
    /// Gone from the backend's list, or a duplicate row for one name.
    pub removed: Vec<String>,
    /// Listed upstream but not added: the name is already another model's alias.
    pub clashed: Vec<String>,
}

impl ModelSync {
    pub fn is_noop(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.clashed.is_empty()
    }
}

/// Who asked for a sync. A scheduled sync refuses to empty a backend that
/// has models, because a backend that lists nothing for a moment — llama-swap
/// mid-reload, say — would otherwise cost every model and its key grants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncTrigger {
    Manual,
    Scheduled,
}

/// Bounds the `/models` fetch, so a backend that accepts the connection and
/// never answers cannot hold up the admin page or the sync loop.
const SYNC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Makes the backend's models match `{base_url}/models` and records the
/// outcome on the backend. A model is matched by upstream name, so a renamed
/// alias stays one row. New names are added with alias = upstream name; rows
/// whose name the backend no longer lists are deleted, with their key grants.
pub async fn sync_models(db: &Db, backend_id: i64, trigger: SyncTrigger) -> Result<ModelSync> {
    let result = sync_models_inner(db, backend_id, trigger).await;
    let error = result.as_ref().err().map(|e| format!("{e:#}"));
    db.call(move |c| {
        match error {
            Some(e) => {
                c.execute("UPDATE backends SET last_sync_error = ?1 WHERE id = ?2", rusqlite::params![e, backend_id])?
            }
            None => c.execute(
                "UPDATE backends SET last_sync_at = ?1, last_sync_error = NULL WHERE id = ?2",
                rusqlite::params![crate::db::now(), backend_id],
            )?,
        };
        Ok(())
    })
    .await?;
    result
}

async fn sync_models_inner(db: &Db, backend_id: i64, trigger: SyncTrigger) -> Result<ModelSync> {
    let backend = db
        .call(move |c| {
            Ok(c.query_row(
                &format!("SELECT {BACKEND_COLS} FROM backends WHERE id = ?1"),
                [backend_id],
                backend_from_row,
            )?)
        })
        .await?;

    let mut req = reqwest::Client::new().get(format!("{}/models", backend.base_url)).timeout(SYNC_TIMEOUT);
    if let Some(k) = &backend.upstream_api_key {
        req = req.bearer_auth(k);
    }
    let body: serde_json::Value = req.send().await?.error_for_status()?.json().await?;
    let mut ids: Vec<String> = body["data"]
        .as_array()
        .context("upstream /models response has no data array")?
        .iter()
        .filter_map(|m| m["id"].as_str().map(String::from))
        .collect();
    ids.sort();
    ids.dedup();

    db.call(move |c| {
        let tx = c.transaction()?;
        let mut sync = ModelSync::default();
        let existing: Vec<(i64, String)> = {
            let mut stmt = tx.prepare("SELECT id, upstream_name FROM models WHERE backend_id = ?1 ORDER BY id")?;
            let rows = stmt.query_map([backend_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        if ids.is_empty() && !existing.is_empty() && trigger == SyncTrigger::Scheduled {
            anyhow::bail!("backend listed no models; kept the {} known ones", existing.len());
        }
        let mut kept = std::collections::HashSet::new();
        for (id, name) in existing {
            // Ordered by id, so the oldest row of a duplicated name is kept.
            if ids.binary_search(&name).is_ok() && kept.insert(name.clone()) {
                continue;
            }
            tx.execute("DELETE FROM models WHERE id = ?1", [id])?;
            sync.removed.push(name);
        }
        for id in ids.into_iter().filter(|id| !kept.contains(id)) {
            let n = tx.execute(
                "INSERT OR IGNORE INTO models (backend_id, upstream_name, alias, created_at)
                 VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![backend_id, id, id, crate::db::now()],
            )?;
            if n > 0 {
                sync.added.push(id);
            } else {
                sync.clashed.push(id);
            }
        }
        tx.commit()?;
        Ok(sync)
    })
    .await
}

/// One scheduled pass over every enabled backend, one at a time, so a
/// backend sees a single `/models` request per pass.
pub async fn sync_all(db: &Db) {
    let backends = match list_backends(db).await {
        Ok(b) => b,
        Err(e) => {
            tracing::error!("model sync: cannot list backends: {e:#}");
            return;
        }
    };
    for b in backends.into_iter().filter(|b| b.enabled) {
        match sync_models(db, b.id, SyncTrigger::Scheduled).await {
            Ok(s) if s.is_noop() => {}
            Ok(s) => tracing::info!(
                backend = %b.name, added = ?s.added, removed = ?s.removed, clashed = ?s.clashed,
                "model sync changed the model list"
            ),
            Err(e) => tracing::warn!(backend = %b.name, "model sync failed: {e:#}"),
        }
    }
}

/// Syncs every enabled backend at startup and then every `interval`.
pub fn spawn_model_sync(db: Db, interval: std::time::Duration) {
    tokio::spawn(async move {
        loop {
            sync_all(&db).await;
            tokio::time::sleep(interval).await;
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
        let list = std::sync::Arc::new(std::sync::Mutex::new(ids.iter().map(|s| s.to_string()).collect::<Vec<_>>()));
        let served = list.clone();
        let app = axum::Router::new().route(
            "/models",
            axum::routing::get(move || {
                let served = served.clone();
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
        (format!("http://{addr}"), list)
    }

    fn upstream_names(models: &[Model]) -> Vec<String> {
        let mut v: Vec<String> = models.iter().map(|m| m.upstream_name.clone()).collect();
        v.sort();
        v
    }

    #[tokio::test]
    async fn sync_models_dedups() {
        let db = testdb().await;
        let (url, _) = mock_upstream(&["qwen3-8b", "bge-m3"]).await;
        let b = add_backend(&db, "gpu1", &url, None, true).await.unwrap();
        let mut sync = sync_models(&db, b, SyncTrigger::Manual).await.unwrap();
        sync.added.sort();
        assert_eq!(sync.added, vec!["bge-m3".to_string(), "qwen3-8b".to_string()]);
        assert!(sync_models(&db, b, SyncTrigger::Manual).await.unwrap().is_noop());
    }

    /// A renamed alias must not make the next import add the same upstream
    /// model a second time.
    #[tokio::test]
    async fn sync_keeps_renamed_alias_single() {
        let db = testdb().await;
        let (url, _) = mock_upstream(&["qwen3-8b-q4"]).await;
        let b = add_backend(&db, "gpu1", &url, None, true).await.unwrap();
        sync_models(&db, b, SyncTrigger::Manual).await.unwrap();
        let id = list_models(&db).await.unwrap()[0].id;
        set_model_alias(&db, id, "qwen3").await.unwrap();

        assert!(sync_models(&db, b, SyncTrigger::Manual).await.unwrap().is_noop());
        let models = list_models(&db).await.unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].alias, "qwen3");
    }

    /// The model list follows the backend: what it stops listing is removed,
    /// what it starts listing is added.
    #[tokio::test]
    async fn sync_follows_upstream_changes() {
        let db = testdb().await;
        let (url, list) = mock_upstream(&["llama-3.1-8b", "bge-m3"]).await;
        let b = add_backend(&db, "gpu1", &url, None, true).await.unwrap();
        sync_models(&db, b, SyncTrigger::Manual).await.unwrap();

        *list.lock().unwrap() = vec!["llama-3.1-8b-instruct".into(), "bge-m3".into()];
        let sync = sync_models(&db, b, SyncTrigger::Manual).await.unwrap();
        assert_eq!(sync.added, vec!["llama-3.1-8b-instruct".to_string()]);
        assert_eq!(sync.removed, vec!["llama-3.1-8b".to_string()]);
        assert_eq!(upstream_names(&list_models(&db).await.unwrap()), vec!["bge-m3", "llama-3.1-8b-instruct"]);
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
        sync_models(&db, b1, SyncTrigger::Manual).await.unwrap();

        let sync = sync_models(&db, b2, SyncTrigger::Manual).await.unwrap();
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

        let sync = sync_models(&db, b, SyncTrigger::Manual).await.unwrap();
        assert_eq!(sync.removed, vec!["m".to_string()]);
        let models = list_models(&db).await.unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, keep);
    }

    /// A scheduled sync keeps a backend's models when it suddenly lists none
    /// and records why; a manual sync does what it was asked.
    #[tokio::test]
    async fn scheduled_sync_keeps_models_when_upstream_lists_none() {
        let db = testdb().await;
        let (url, list) = mock_upstream(&["a", "b"]).await;
        let b = add_backend(&db, "gpu1", &url, None, true).await.unwrap();
        sync_models(&db, b, SyncTrigger::Scheduled).await.unwrap();

        list.lock().unwrap().clear();
        let err = sync_models(&db, b, SyncTrigger::Scheduled).await.unwrap_err();
        assert!(err.to_string().contains("listed no models"), "{err}");
        assert_eq!(list_models(&db).await.unwrap().len(), 2);
        let be = &list_backends(&db).await.unwrap()[0];
        assert!(be.last_sync_error.as_deref().unwrap_or_default().contains("listed no models"));

        let sync = sync_models(&db, b, SyncTrigger::Manual).await.unwrap();
        assert_eq!(sync.removed.len(), 2);
        assert!(list_models(&db).await.unwrap().is_empty());
        let be = &list_backends(&db).await.unwrap()[0];
        assert!(be.last_sync_error.is_none() && be.last_sync_at.is_some());
    }

    /// An unreachable backend leaves its models alone and records the error.
    #[tokio::test]
    async fn sync_against_unreachable_backend_keeps_models() {
        let db = testdb().await;
        let b = add_backend(&db, "gpu1", "http://127.0.0.1:1", None, true).await.unwrap();
        add_model(&db, b, "m", "m").await.unwrap();
        assert!(sync_models(&db, b, SyncTrigger::Scheduled).await.is_err());
        assert_eq!(list_models(&db).await.unwrap().len(), 1);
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
}
