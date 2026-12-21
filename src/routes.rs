//! Which backend URL a client path maps to, and the storage of route mappings.
//! `plan` and what it calls are pure: no database, no requests.

use crate::db::{unique_or, Db};
use crate::proxy::path_is_safe;
use anyhow::{anyhow, ensure, Result};
use rusqlite::{params, Connection};
use std::collections::HashMap;

/// llama-server's own root routes, served as they are on `{root}<path>`.
/// Control routes (`/unload`, `/running`, `/logs`, ...) must stay off this list.
pub const BUILTIN_ROOT: &[&str] = &[
    "/completion",
    "/completions",
    "/infill",
    "/embedding",
    "/embeddings",
    "/rerank",
    "/reranking",
    "/tokenize",
    "/detokenize",
    "/apply-template",
];

const MODEL: &str = "{model}";

#[derive(Debug, Clone)]
pub struct RouteRow {
    pub id: i64,
    pub map_id: i64,
    /// Client path: exact, or a prefix ending in `/*`.
    pub exposed: String,
    /// Path below the backend root; may hold one `*` and `{model}`.
    pub backend: String,
}

#[derive(Debug, Clone)]
pub struct RouteMap {
    pub id: i64,
    pub name: String,
    pub rows: Vec<RouteRow>,
}

/// Checks a mapping row; the error is shown to the operator.
pub fn validate_row(exposed: &str, backend: &str) -> Result<(), String> {
    for (label, path) in [("Exposed", exposed), ("Backend", backend)] {
        if !path.starts_with('/') {
            return Err(format!("{label} path must start with /"));
        }
        if path.contains(|c: char| c == '?' || c == '#' || c.is_whitespace() || c.is_control()) {
            return Err(format!("{label} path must not contain ?, # or whitespace"));
        }
        if !path_is_safe(path) {
            return Err(format!("{label} path must not contain . or .. segments, or encoded slashes"));
        }
    }

    let prefix = exposed.strip_suffix("/*");
    if prefix.unwrap_or(exposed).contains('*') {
        return Err("Exposed path may contain * only as a final /*".into());
    }
    if prefix == Some("") {
        return Err("Exposed path /* would cover inginx's own pages".into());
    }
    if exposed == "/admin" || exposed.starts_with("/admin/") {
        return Err("/admin belongs to inginx and cannot be mapped".into());
    }
    if exposed == "/v1/models" {
        return Err("/v1/models is answered by inginx and cannot be mapped".into());
    }

    match backend.matches('*').count() {
        0 => Ok(()),
        1 if prefix.is_some() => Ok(()),
        1 => Err("Backend path may contain * only if the exposed path ends in /*".into()),
        _ => Err("Backend path may contain only one *".into()),
    }
}

/// `base_url` without a trailing `/v1`.
pub fn backend_root(base_url: &str) -> &str {
    match base_url.strip_suffix("/v1") {
        // `http://v1` is a host named v1, not a path.
        Some(root) if !root.ends_with(":/") => root,
        _ => base_url,
    }
}

/// Best row for `path` and the text matched by `*` ("" for exact rows).
/// Exact rows beat prefixes, longer prefixes beat shorter ones.
pub fn match_rows<'a>(rows: &'a [RouteRow], path: &'a str) -> Option<(&'a RouteRow, &'a str)> {
    rows.iter()
        .filter_map(|row| match row.exposed.strip_suffix('*') {
            // The prefix keeps its slash, so `/a/*` does not match `/ab`.
            Some(prefix) => path.strip_prefix(prefix).map(|star| (prefix.len(), row, star)),
            None => (row.exposed == path).then_some((usize::MAX, row, "")),
        })
        .max_by_key(|(specificity, ..)| *specificity)
        .map(|(_, row, star)| (row, star))
}

/// Fills in `*` and `{model}`. One pass over the template, so neither is
/// expanded again when it occurs in the client's path or in the model name.
pub fn render_backend(template: &str, star: &str, upstream_model: &str) -> String {
    let mut out = String::with_capacity(template.len() + star.len() + upstream_model.len());
    let mut rest = template;
    while let Some(at) = rest.find(['*', '{']) {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if let Some(tail) = rest.strip_prefix('*') {
            out.push_str(star);
            rest = tail;
        } else if let Some(tail) = rest.strip_prefix(MODEL) {
            out.push_str(&encode_model(upstream_model));
            rest = tail;
        } else {
            out.push('{');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

/// Percent-encodes a model name for a URL path; `/` and `:` stay literal.
fn encode_model(name: &str) -> String {
    urlencoding::encode(name).replace("%2F", "/").replace("%3A", ":")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    Url(String),
    /// Some mapping exposes the path, but not this model's.
    NotThisModel,
    /// Some mapping exposes the path, but the request names no model.
    MissingModel,
    NotServed,
    /// The backend path would climb out of where it was put.
    UnsafePath,
}

#[derive(Debug, Clone, Copy)]
pub struct PlanInput<'a> {
    pub base_url: &'a str,
    /// The client's path as sent, still percent-encoded.
    pub path: &'a str,
    pub query: Option<&'a str>,
    /// `None` for a request without a model.
    pub upstream_model: Option<&'a str>,
    /// The part after the alias of an `/upstream/<alias>/<rest>` request, still
    /// percent-encoded and without a leading slash; `None` for other requests.
    pub upstream_rest: Option<&'a str>,
    /// The model's mapping rows.
    pub rows: Option<&'a [RouteRow]>,
    /// Whether any mapping exposes `path`.
    pub exposed_elsewhere: bool,
}

pub fn plan(i: &PlanInput) -> Plan {
    let root = backend_root(i.base_url);

    if let (Some(model), Some(rows)) = (i.upstream_model, i.rows) {
        if let Some((row, star)) = match_rows(rows, i.path) {
            return url(root, &render_backend(&row.backend, star, model), i.query);
        }
    }
    if let Some(rest) = i.path.strip_prefix("/v1/") {
        return url(i.base_url, &format!("/{rest}"), i.query);
    }
    if BUILTIN_ROOT.contains(&i.path) {
        return url(root, i.path, i.query);
    }
    if let (Some(model), Some(rest)) = (i.upstream_model, i.upstream_rest) {
        return url(root, &format!("/upstream/{}/{rest}", encode_model(model)), i.query);
    }
    match (i.exposed_elsewhere, i.upstream_model) {
        (true, Some(_)) => Plan::NotThisModel,
        (true, None) => Plan::MissingModel,
        (false, _) => Plan::NotServed,
    }
}

fn url(base: &str, path: &str, query: Option<&str>) -> Plan {
    // Without the slash the path would extend the host name.
    if !path.starts_with('/') || !path_is_safe(path) {
        return Plan::UnsafePath;
    }
    Plan::Url(match query {
        Some(q) => format!("{base}{path}?{q}"),
        None => format!("{base}{path}"),
    })
}

/// Every mapping by name, its rows by exposed path.
pub(crate) fn load_maps(c: &Connection) -> Result<Vec<RouteMap>> {
    let mut rows: HashMap<i64, Vec<RouteRow>> = HashMap::new();
    let mut stmt = c.prepare("SELECT id, map_id, exposed, backend FROM route_map_rows ORDER BY exposed")?;
    for row in stmt
        .query_map([], |r| Ok(RouteRow { id: r.get(0)?, map_id: r.get(1)?, exposed: r.get(2)?, backend: r.get(3)? }))?
    {
        let row = row?;
        rows.entry(row.map_id).or_default().push(row);
    }
    let mut stmt = c.prepare("SELECT id, name FROM route_maps ORDER BY name")?;
    let maps = stmt.query_map([], |r| {
        let id = r.get(0)?;
        Ok(RouteMap { id, name: r.get(1)?, rows: rows.remove(&id).unwrap_or_default() })
    })?;
    Ok(maps.collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn ensure_map(c: &Connection, id: i64) -> Result<()> {
    let found: bool = c.query_row("SELECT EXISTS (SELECT 1 FROM route_maps WHERE id = ?1)", [id], |r| r.get(0))?;
    ensure!(found, NO_MAP);
    Ok(())
}

const NO_MAP: &str = "route mapping does not exist";
const NAME_TAKEN: &str = "a route mapping with this name already exists";

fn map_name(name: &str) -> Result<String> {
    let name = name.trim();
    ensure!(!name.is_empty(), "mapping name must not be empty");
    Ok(name.to_string())
}

pub async fn list_maps(db: &Db) -> Result<Vec<RouteMap>> {
    db.call(|c| load_maps(c)).await
}

pub async fn create_map(db: &Db, name: &str) -> Result<i64> {
    let name = map_name(name)?;
    db.call(move |c| {
        c.execute("INSERT INTO route_maps (name) VALUES (?1)", [name]).map_err(|e| unique_or(e, NAME_TAKEN))?;
        Ok(c.last_insert_rowid())
    })
    .await
}

pub async fn rename_map(db: &Db, id: i64, name: &str) -> Result<()> {
    let name = map_name(name)?;
    db.call(move |c| {
        let n = c
            .execute("UPDATE route_maps SET name = ?1 WHERE id = ?2", params![name, id])
            .map_err(|e| unique_or(e, NAME_TAKEN))?;
        ensure!(n > 0, NO_MAP);
        Ok(())
    })
    .await
}

/// Deletes a mapping with its rows; its models are left without a mapping.
pub async fn delete_map(db: &Db, id: i64) -> Result<()> {
    db.call(move |c| {
        let tx = c.transaction()?;
        tx.execute("UPDATE models SET route_map_id = NULL WHERE route_map_id = ?1", [id])?;
        let n = tx.execute("DELETE FROM route_maps WHERE id = ?1", [id])?;
        ensure!(n > 0, NO_MAP);
        tx.commit()?;
        Ok(())
    })
    .await
}

pub async fn add_row(db: &Db, map_id: i64, exposed: &str, backend: &str) -> Result<i64> {
    let (exposed, backend) = (exposed.trim().to_string(), backend.trim().to_string());
    validate_row(&exposed, &backend).map_err(|e| anyhow!(e))?;
    db.call(move |c| {
        ensure_map(c, map_id)?;
        c.execute(
            "INSERT INTO route_map_rows (map_id, exposed, backend) VALUES (?1, ?2, ?3)",
            params![map_id, exposed, backend],
        )
        .map_err(|e| unique_or(e, "this mapping already has a row for that exposed path"))?;
        Ok(c.last_insert_rowid())
    })
    .await
}

pub async fn delete_row(db: &Db, row_id: i64) -> Result<()> {
    db.call(move |c| {
        let n = c.execute("DELETE FROM route_map_rows WHERE id = ?1", [row_id])?;
        ensure!(n > 0, "mapping row does not exist");
        Ok(())
    })
    .await
}
