//! Everything a request needs to be authenticated and routed, held in memory.
//!
//! A `Catalog` is immutable. `Db` rebuilds it whenever a write touches keys,
//! grants, models, backends or route mappings, and swaps it in before that write returns, so
//! a request never waits on SQLite and a revoked key never works again.

use crate::keys::ApiKey;
use crate::queue::Rules;
use crate::registry::{backend_from_row, load_queue_rules, model_from_row, Backend, Model, BACKEND_COLS, MODEL_COLS};
use crate::routes::{load_maps, match_rows, RouteRow};
use anyhow::Result;
use rusqlite::Connection;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

struct StoredKey {
    key: ApiKey,
    expires_at: Option<i64>,
}

#[derive(Default)]
pub struct Catalog {
    /// Non-revoked keys by SHA-256 hash. Expiry is checked per request.
    keys: HashMap<String, StoredKey>,
    /// Enabled, not suspended models on enabled backends, by alias.
    models: HashMap<String, (Model, Backend)>,
    /// Enabled but suspended models on enabled backends.
    suspended: Vec<Model>,
    /// Models by id of whose backend name another model listed there is a
    /// leading run of whole segments.
    ambiguous_paths: HashSet<i64>,
    default_backend: Option<Backend>,
    grants: HashMap<i64, HashSet<i64>>,
    /// Queue settings by backend id.
    queue_rules: HashMap<i64, Arc<Rules>>,
    /// Rows of every route mapping, by mapping id.
    route_maps: HashMap<i64, Vec<RouteRow>>,
}

impl Catalog {
    pub fn load(c: &Connection) -> Result<Catalog> {
        let mut cat = Catalog::default();

        let mut stmt =
            c.prepare("SELECT key_hash, id, name, all_models, expires_at FROM api_keys WHERE revoked_at IS NULL")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                StoredKey {
                    key: ApiKey { id: r.get(1)?, name: r.get(2)?, all_models: r.get::<_, i64>(3)? != 0 },
                    expires_at: r.get(4)?,
                },
            ))
        })?;
        for row in rows {
            let (hash, k) = row?;
            cat.keys.insert(hash, k);
        }

        let mut stmt = c.prepare(&format!(
            "SELECT {BACKEND_COLS} FROM backends WHERE enabled = 1 ORDER BY is_default DESC, id ASC"
        ))?;
        let mut backends = stmt.query_map([], backend_from_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
        // Taken out: a backend is cloned for every request, which never needs the list.
        let listed: HashMap<i64, Vec<String>> =
            backends.iter_mut().map(|b| (b.id, std::mem::take(&mut b.listed_models))).collect();
        cat.default_backend = backends.first().cloned();
        let by_id: HashMap<i64, Backend> = backends.into_iter().map(|b| (b.id, b)).collect();

        let mut stmt = c.prepare(&format!("SELECT {MODEL_COLS} FROM models WHERE enabled = 1"))?;
        for m in stmt.query_map([], model_from_row)? {
            let m = m?;
            if let Some(b) = by_id.get(&m.backend_id) {
                if m.suspended.is_some() {
                    cat.suspended.push(m);
                    continue;
                }
                if listed[&b.id].iter().any(|l| m.upstream_name.strip_prefix(l).is_some_and(|r| r.starts_with('/'))) {
                    cat.ambiguous_paths.insert(m.id);
                }
                cat.models.insert(m.alias.clone(), (m, b.clone()));
            }
        }

        let mut stmt = c.prepare("SELECT key_id, model_id FROM key_models")?;
        for g in stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
            let (k, m) = g?;
            cat.grants.entry(k).or_default().insert(m);
        }

        cat.queue_rules = load_queue_rules(c)?.into_iter().map(|(id, r)| (id, Arc::new(r))).collect();
        cat.route_maps = load_maps(c)?.into_iter().map(|m| (m.id, m.rows)).collect();
        Ok(cat)
    }

    /// The name of a key that is not revoked.
    pub fn key_name(&self, id: i64) -> Option<&str> {
        self.keys.values().find(|k| k.key.id == id).map(|k| k.key.name.as_str())
    }

    pub fn queue_rules(&self, backend_id: i64) -> Arc<Rules> {
        self.queue_rules.get(&backend_id).cloned().unwrap_or_default()
    }

    pub fn authenticate(&self, key_hash: &str, now: i64) -> Option<ApiKey> {
        let k = self.keys.get(key_hash)?;
        match k.expires_at {
            Some(t) if t <= now => None,
            _ => Some(k.key.clone()),
        }
    }

    pub fn resolve(&self, alias: &str) -> Option<(Model, Backend)> {
        self.models.get(alias).cloned()
    }

    /// Splits `<alias>/<rest>`, still percent-encoded, at the longest alias of
    /// a model `key` may use. An alias may itself contain slashes. `None` if
    /// that model is suspended: a shorter alias must not take its requests.
    pub fn split_alias<'a>(&self, key: &ApiKey, path: &'a str) -> Option<(&str, &'a str)> {
        let decoded = urlencoding::decode(path).ok()?;
        let alias = self
            .granted_models(key)
            .into_iter()
            .map(|m| m.alias.as_str())
            .filter(|a| decoded.strip_prefix(a).is_some_and(|r| r.is_empty() || r.starts_with('/')))
            .max_by_key(|a| a.len())
            .filter(|a| self.models.contains_key(*a))?;
        // `path_is_safe` has refused encoded slashes, so both forms have the
        // same segments.
        let segments = alias.matches('/').count() + 1;
        Some((alias, path.splitn(segments + 1, '/').nth(segments).unwrap_or("")))
    }

    pub fn default_backend(&self) -> Option<Backend> {
        self.default_backend.clone()
    }

    pub fn allows(&self, key: &ApiKey, model_id: i64) -> bool {
        key.all_models || self.grants.get(&key.id).is_some_and(|g| g.contains(&model_id))
    }

    /// The models `key` may use, suspended ones included.
    pub fn granted_models(&self, key: &ApiKey) -> Vec<&Model> {
        self.models.values().map(|(m, _)| m).chain(&self.suspended).filter(|m| self.allows(key, m.id)).collect()
    }

    /// Whether llama-swap could read `/upstream/<backend model>/` as another model's.
    pub fn has_ambiguous_path(&self, model_id: i64) -> bool {
        self.ambiguous_paths.contains(&model_id)
    }

    /// `None` if there is no such mapping.
    pub fn route_rows(&self, map_id: i64) -> Option<&[RouteRow]> {
        self.route_maps.get(&map_id).map(Vec::as_slice)
    }

    /// Whether any mapping exposes `path`, assigned to a model or not.
    pub fn is_exposed(&self, path: &str) -> bool {
        self.route_maps.values().any(|rows| match_rows(rows, path).is_some())
    }

    /// Sorted by alias, as `/v1/models` lists them.
    pub fn models_for_key(&self, key: &ApiKey) -> Vec<Model> {
        let mut out: Vec<Model> =
            self.models.values().filter(|(m, _)| self.allows(key, m.id)).map(|(m, _)| m.clone()).collect();
        out.sort_by(|a, b| a.alias.cmp(&b.alias));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::now;
    use crate::{keys, registry, routes};

    #[tokio::test]
    async fn expired_key_is_refused_without_a_rebuild() {
        let db = keys::testdb().await;
        let t = now();
        let plain = keys::create(&db, "k", true, &[], Some(t + 2)).await.unwrap();
        let cat = db.call(|c| Catalog::load(c)).await.unwrap();
        let hash = keys::hash_key(&plain);
        assert!(cat.authenticate(&hash, t).is_some());
        assert!(cat.authenticate(&hash, t + 3).is_none());
    }

    #[tokio::test]
    async fn disabled_backend_hides_its_models() {
        let db = keys::testdb().await;
        let b = registry::add_backend(&db, "b", "http://x", None, true).await.unwrap();
        registry::add_model(&db, b, "up", "a").await.unwrap();
        db.call(move |c| Ok(c.execute("UPDATE backends SET enabled = 0 WHERE id = ?1", [b])?)).await.unwrap();
        let plain = keys::create(&db, "k", true, &[], None).await.unwrap();
        let cat = db.call(|c| Catalog::load(c)).await.unwrap();
        let key = cat.authenticate(&keys::hash_key(&plain), now()).unwrap();
        assert!(cat.resolve("a").is_none());
        assert!(cat.models_for_key(&key).is_empty());
        assert!(cat.default_backend().is_none());
    }

    #[tokio::test]
    async fn suspended_model_is_hidden() {
        let db = keys::testdb().await;
        let b = registry::add_backend(&db, "b", "http://x", None, true).await.unwrap();
        let m = registry::add_model(&db, b, "up", "a").await.unwrap();
        db.call(move |c| Ok(c.execute("UPDATE models SET suspended = 'x' WHERE id = ?1", [m])?)).await.unwrap();
        let plain = keys::create(&db, "k", false, &[m], None).await.unwrap();
        let cat = db.catalog().unwrap();
        let key = cat.authenticate(&keys::hash_key(&plain), now()).unwrap();
        assert!(cat.resolve("a").is_none());
        assert!(cat.models_for_key(&key).is_empty());
    }

    #[tokio::test]
    async fn exposed_paths_and_rows() {
        let db = keys::testdb().await;
        let id = routes::create_map(&db, "m").await.unwrap();
        routes::add_row(&db, id, "/v1/systemone", "/systemone").await.unwrap();
        let cat = db.catalog().unwrap();
        assert!(cat.is_exposed("/v1/systemone"));
        assert!(!cat.is_exposed("/v1/other"));
        assert_eq!(cat.route_rows(id).map(<[_]>::len), Some(1));
        assert!(cat.route_rows(id + 1).is_none());
    }

    #[tokio::test]
    async fn split_alias_takes_slashes_encoding_and_grants() {
        let db = keys::testdb().await;
        let b = registry::add_backend(&db, "b", "http://x", None, true).await.unwrap();
        registry::add_model(&db, b, "u1", "org").await.unwrap();
        let slash = registry::add_model(&db, b, "u2", "org/whisper").await.unwrap();
        let colon = registry::add_model(&db, b, "u3", "llama:8b").await.unwrap();
        let plain = keys::create(&db, "k", false, &[slash, colon], None).await.unwrap();
        let cat = db.catalog().unwrap();
        let key = cat.authenticate(&keys::hash_key(&plain), now()).unwrap();

        // `org` is shorter but not granted.
        assert_eq!(cat.split_alias(&key, "org/whisper/props"), Some(("org/whisper", "props")));
        assert_eq!(cat.split_alias(&key, "org/whisper"), Some(("org/whisper", "")));
        assert_eq!(cat.split_alias(&key, "llama%3A8b/a%20b/c"), Some(("llama:8b", "a%20b/c")));
        assert_eq!(cat.split_alias(&key, "org/props"), None);
        assert_eq!(cat.split_alias(&key, "org/whisperx"), None);
    }

    #[tokio::test]
    async fn split_alias_takes_the_longest_even_if_suspended() {
        let db = keys::testdb().await;
        let b = registry::add_backend(&db, "b", "http://x", None, true).await.unwrap();
        registry::add_model(&db, b, "u1", "org").await.unwrap();
        let long = registry::add_model(&db, b, "u2", "org/m").await.unwrap();
        let plain = keys::create(&db, "k", true, &[], None).await.unwrap();
        let cat = db.catalog().unwrap();
        let key = cat.authenticate(&keys::hash_key(&plain), now()).unwrap();
        assert_eq!(cat.split_alias(&key, "org/m/props"), Some(("org/m", "props")));
        assert_eq!(cat.split_alias(&key, "org/props"), Some(("org", "props")));

        db.call(move |c| Ok(c.execute("UPDATE models SET suspended = 'x' WHERE id = ?1", [long])?)).await.unwrap();
        let cat = db.catalog().unwrap();
        assert_eq!(cat.split_alias(&key, "org/m/props"), None, "not taken over by `org`");
        assert_eq!(cat.split_alias(&key, "org/props"), Some(("org", "props")));
    }

    #[tokio::test]
    async fn ambiguous_path_is_a_whole_segment_prefix_on_the_same_backend() {
        let db = keys::testdb().await;
        let b1 = registry::add_backend(&db, "b1", "http://x", None, true).await.unwrap();
        let b2 = registry::add_backend(&db, "b2", "http://y", None, false).await.unwrap();
        db.call(move |c| {
            Ok(c.execute(r#"UPDATE backends SET listed_models = '["org","org/m","organ/m"]' WHERE id = ?1"#, [b1])?)
        })
        .await
        .unwrap();
        for (backend, name, ambiguous) in
            [(b1, "org/m", true), (b1, "org", false), (b1, "organ/m", false), (b2, "org/m", false)]
        {
            let id = registry::add_model(&db, backend, name, &format!("{backend}-{name}")).await.unwrap();
            assert_eq!(db.catalog().unwrap().has_ambiguous_path(id), ambiguous, "{backend} {name}");
        }
    }
}
