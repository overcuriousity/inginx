//! Which backend URL a client path maps to, and the storage of route mappings.
//! `plan` and what it calls are pure: no database, no requests.

use crate::convert::Conversion;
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

/// llama-swap's operator routes and its routes to one fixed model's server,
/// with all below them. They reach past the model a request names, so clients
/// get there only through a mapping row that spells one out.
const CONTROL: &[&str] = &[
    "/unload",
    "/running",
    "/logs",
    "/ui",
    "/metrics",
    "/comfyui",
    "/audiocpp",
    "/api/captures",
    "/api/events",
    "/api/hardware",
    "/api/inflight",
    "/api/mcp",
    "/api/metrics",
    "/api/models",
    "/api/peers",
    "/api/performance",
    "/api/profiles",
    "/api/tailcat",
    "/api/version",
];

#[derive(Debug, Clone)]
pub struct RouteRow {
    pub id: i64,
    pub map_id: i64,
    /// Client path: exact, or a prefix ending in `/*`.
    pub exposed: String,
    /// Path below the backend root; may hold one `*` and `{model}`.
    pub backend: String,
    /// How bodies are converted; `None` passes them unchanged.
    pub convert: Option<Conversion>,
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

    // Matched against the path as clients send it.
    if !exposed.is_ascii() {
        return Err("Exposed path must be in percent-encoded form, such as /caf%C3%A9 for /café".into());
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

/// The path as servers may read it: decoded, without empty segments.
fn segments(path: &str) -> Vec<String> {
    let decoded = urlencoding::decode(path).unwrap_or_default();
    decoded.split('/').filter(|s| !s.is_empty()).map(String::from).collect()
}

fn is_control(path: &str) -> bool {
    let path = format!("/{}/", segments(path).join("/").to_ascii_lowercase());
    CONTROL.iter().any(|c| path.starts_with(&format!("{c}/")))
}

/// Whether the path goes through `/upstream/` to anything but `model`.
fn is_other_model(path: &str, model: Option<&str>) -> bool {
    let segments = segments(path);
    if !segments.first().is_some_and(|s| s.eq_ignore_ascii_case("upstream")) {
        return false;
    }
    let own = self::segments(&encode_model(model.unwrap_or_default()));
    own.is_empty() || !path.starts_with("/upstream/") || !segments[1..].starts_with(&own)
}

/// Whether a client may be sent to `path` by a mapping row. The operator
/// decides what the row spells out; what the client puts in for `*` must not
/// lead on to a control route or another model.
fn row_allows(template: &str, path: &str, model: &str) -> bool {
    let Some((before, _)) = template.split_once('*') else { return true };
    let spelled_out = before.ends_with('/') && is_control(before);
    !is_other_model(path, Some(model)) && (spelled_out || !is_control(path))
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
            let path = render_backend(&row.backend, star, model);
            return url(root, &path, i.query, row_allows(&row.backend, &path, model));
        }
    }
    if let Some(rest) = i.path.strip_prefix("/v1/") {
        let path = format!("{}/{rest}", &i.base_url[root.len()..]);
        // Without `/v1` in the base URL this is a path below the root.
        return url(root, &path, i.query, !is_control(&path) && !is_other_model(&path, i.upstream_model));
    }
    if BUILTIN_ROOT.contains(&i.path) {
        return url(root, i.path, i.query, true);
    }
    if let (Some(model), Some(rest)) = (i.upstream_model, i.upstream_rest) {
        return url(root, &format!("/upstream/{}/{rest}", encode_model(model)), i.query, true);
    }
    match (i.exposed_elsewhere, i.upstream_model) {
        (true, Some(_)) => Plan::NotThisModel,
        (true, None) => Plan::MissingModel,
        (false, _) => Plan::NotServed,
    }
}

fn url(root: &str, path: &str, query: Option<&str>, allowed: bool) -> Plan {
    // Without the slash the path would extend the host name.
    if !path.starts_with('/') || !path_is_safe(path) {
        return Plan::UnsafePath;
    }
    if !allowed {
        return Plan::NotServed;
    }
    Plan::Url(match query {
        Some(q) => format!("{root}{path}?{q}"),
        None => format!("{root}{path}"),
    })
}

/// Every mapping by name, its rows by exposed path.
pub(crate) fn load_maps(c: &Connection) -> Result<Vec<RouteMap>> {
    let mut rows: HashMap<i64, Vec<RouteRow>> = HashMap::new();
    let mut stmt = c.prepare("SELECT id, map_id, exposed, backend, convert FROM route_map_rows ORDER BY exposed")?;
    let mut found = stmt.query([])?;
    while let Some(r) = found.next()? {
        let convert = r.get::<_, Option<String>>(4)?.map(|id| conversion(&id)).transpose()?;
        let row = RouteRow { id: r.get(0)?, map_id: r.get(1)?, exposed: r.get(2)?, backend: r.get(3)?, convert };
        rows.entry(row.map_id).or_default().push(row);
    }
    let mut stmt = c.prepare("SELECT id, name FROM route_maps ORDER BY name")?;
    let maps = stmt.query_map([], |r| {
        let id = r.get(0)?;
        Ok(RouteMap { id, name: r.get(1)?, rows: rows.remove(&id).unwrap_or_default() })
    })?;
    Ok(maps.collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn conversion(id: &str) -> Result<Conversion> {
    Conversion::from_id(id).ok_or_else(|| anyhow!("unknown conversion {id}"))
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

pub async fn add_row(db: &Db, map_id: i64, exposed: &str, backend: &str, convert: Option<Conversion>) -> Result<i64> {
    let (exposed, backend) = (exposed.trim().to_string(), backend.trim().to_string());
    validate_row(&exposed, &backend).map_err(|e| anyhow!(e))?;
    db.call(move |c| {
        ensure_map(c, map_id)?;
        c.execute(
            "INSERT INTO route_map_rows (map_id, exposed, backend, convert) VALUES (?1, ?2, ?3, ?4)",
            params![map_id, exposed, backend, convert.map(Conversion::id)],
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::testdb;
    use crate::registry;

    fn row(exposed: &str, backend: &str) -> RouteRow {
        RouteRow { id: 0, map_id: 0, exposed: exposed.into(), backend: backend.into(), convert: None }
    }

    fn input(path: &str) -> PlanInput<'_> {
        PlanInput {
            base_url: "http://h/v1",
            path,
            query: None,
            upstream_model: Some("up"),
            upstream_rest: None,
            rows: None,
            exposed_elsewhere: false,
        }
    }

    fn to(url: &str) -> Plan {
        Plan::Url(url.into())
    }

    #[test]
    fn validate_row_rules() {
        assert!(validate_row("/v1/systemone", "/systemone").is_ok());
        assert!(validate_row("/v1/decide/*", "/api/decide/*").is_ok());
        for exposed in ["/admin", "/admin/x", "/v1/models", "v1/x", "", "/a*b", "/*"] {
            assert!(validate_row(exposed, "/x").is_err(), "{exposed}");
        }
        assert!(validate_row("/v1/x", "x").is_err());
        assert!(validate_row("/v1/café", "/x").unwrap_err().contains("percent-encoded"));
        assert!(validate_row("/v1/caf%C3%A9", "/x").is_ok());
    }

    #[test]
    fn a_row_reaches_what_the_operator_spelled_out() {
        let rows = [
            row("/stop", "/unload"),
            row("/logs/*", "/logs/*"),
            row("/peek", "/upstream/other/props"),
            row("/own/*", "/upstream/{model}/*"),
        ];
        for (path, seen) in [
            ("/stop", "http://h/unload"),
            ("/logs/stream", "http://h/logs/stream"),
            ("/peek", "http://h/upstream/other/props"),
            ("/own/props", "http://h/upstream/up/props"),
        ] {
            assert_eq!(plan(&PlanInput { rows: Some(&rows), ..input(path) }), to(seen), "{path}");
        }
    }

    /// Neither through `*` nor on a backend stored without `/v1`.
    #[test]
    fn clients_cannot_reach_control_routes_or_other_models() {
        for path in ["/v1/unload", "/v1//unload", "/v1/%75nload", "/v1/api/models/unload", "/v1/upstream/other/x"] {
            let bare = PlanInput { base_url: "http://h", ..input(path) };
            assert_eq!(plan(&bare), Plan::NotServed, "{path}");
            assert_eq!(plan(&PlanInput { upstream_model: None, ..bare }), Plan::NotServed, "{path}");
        }
        let bare = PlanInput { base_url: "http://h", ..input("/v1/upstream/up/props") };
        assert_eq!(plan(&bare), to("http://h/upstream/up/props"));
        // Below `/v1` the names mean nothing special.
        assert_eq!(plan(&input("/v1/metrics")), to("http://h/v1/metrics"));

        let rows = [row("/r/*", "/*"), row("/m/*", "/upstream/{model}*"), row("/a/*", "/api/*"), row("/u/*", "/un*")];
        for path in [
            "/r/unload",
            "/r//unload",
            "/r/UNLOAD",
            "/r/%75nload",
            "/r/logs/stream",
            "/r/upstream",
            "/r/upstream/other/x",
            "/r//upstream/up/x",
            "/m/-other/x",
            "/a/models/unload/up",
            "/r/comfyui/prompt",
            "/u/load",
        ] {
            assert_eq!(plan(&PlanInput { rows: Some(&rows), ..input(path) }), Plan::NotServed, "{path}");
        }
        for (path, seen) in [("/r/upstream/up/x", "http://h/upstream/up/x"), ("/a/v2/chat", "http://h/api/v2/chat")] {
            assert_eq!(plan(&PlanInput { rows: Some(&rows), ..input(path) }), to(seen), "{path}");
        }
    }

    #[test]
    fn backend_root_strips_v1() {
        assert_eq!(backend_root("http://h:1/v1"), "http://h:1");
        assert_eq!(backend_root("http://h:1"), "http://h:1");
        assert_eq!(backend_root("http://h:1/api"), "http://h:1/api");
    }

    #[test]
    fn most_specific_row_wins() {
        let rows = [row("/v1/a/*", "/1"), row("/v1/a/b/*", "/2"), row("/v1/a/b/c", "/3")];
        let hit = |path: &'static str| match_rows(&rows, path).map(|(r, star)| (r.exposed.clone(), star));
        assert_eq!(hit("/v1/a/b/c"), Some(("/v1/a/b/c".into(), "")));
        assert_eq!(hit("/v1/a/b/x"), Some(("/v1/a/b/*".into(), "x")));
        assert_eq!(hit("/v1/a/z/y"), Some(("/v1/a/*".into(), "z/y")));
        assert_eq!(hit("/v1/q"), None);
    }

    #[test]
    fn prefix_row_stops_at_the_segment() {
        let rows = [row("/v1/decide/*", "/d/*")];
        assert!(match_rows(&rows, "/v1/decidex").is_none());
        assert!(match_rows(&rows, "/v1/decide/x").is_some());
    }

    #[test]
    fn render_substitutes() {
        assert_eq!(render_backend("/upstream/{model}/*", "voices", "zonos"), "/upstream/zonos/voices");
    }

    #[test]
    fn substitutions_are_not_expanded_again() {
        assert_eq!(render_backend("/a/{model}/*", "{model}/*", "m"), "/a/m/{model}/*");
        assert_eq!(render_backend("/a/{model}/*", "x", "m*{model}"), "/a/m%2A%7Bmodel%7D/x");
        let rows = [row("/x/*", "/y/*")];
        let i = PlanInput { rows: Some(&rows), ..input("/x/{model}") };
        assert_eq!(plan(&i), to("http://h/y/{model}"));
    }

    #[test]
    fn plan_order() {
        let rows = [row("/v1/systemone", "/systemone")];
        let i = PlanInput { rows: Some(&rows), query: Some("x=1"), ..input("/v1/systemone") };
        assert_eq!(plan(&i), to("http://h/systemone?x=1"));
        let i = PlanInput { rows: Some(&rows), ..input("/v1/chat/completions") };
        assert_eq!(plan(&i), to("http://h/v1/chat/completions"));
        assert_eq!(plan(&input("/infill")), to("http://h/infill"));
        let i = PlanInput { upstream_rest: Some("props"), ..input("/upstream/alias/props") };
        assert_eq!(plan(&i), to("http://h/upstream/up/props"));

        let elsewhere = PlanInput { exposed_elsewhere: true, ..input("/foo") };
        assert_eq!(plan(&elsewhere), Plan::NotThisModel);
        assert_eq!(plan(&PlanInput { upstream_model: None, ..elsewhere }), Plan::MissingModel);
        assert_eq!(plan(&input("/foo")), Plan::NotServed);
    }

    #[test]
    fn upstream_model_names_are_encoded_per_segment() {
        for (model, encoded) in [("openai/whisper:q4", "openai/whisper:q4"), ("my model", "my%20model")] {
            let i =
                PlanInput { upstream_model: Some(model), upstream_rest: Some("props"), ..input("/upstream/a/props") };
            assert_eq!(plan(&i), to(&format!("http://h/upstream/{encoded}/props")));
        }
    }

    #[test]
    fn rendered_path_is_safety_checked() {
        let rows = [row("/x/*", "/y/*")];
        let i = PlanInput { rows: Some(&rows), ..input("/x/%2e%2e/unload") };
        assert_eq!(plan(&i), Plan::UnsafePath);
    }

    #[tokio::test]
    async fn map_crud_round_trip() {
        let db = testdb().await;
        let id = create_map(&db, "tts").await.unwrap();
        add_row(&db, id, "/v1/systemone", "/systemone", None).await.unwrap();
        let second =
            add_row(&db, id, "/v1/decide/*", "/decide/*", Some(Conversion::DecisionsToSystemOne)).await.unwrap();
        assert!(add_row(&db, id, "/v1/systemone", "/other", None).await.is_err());
        assert!(add_row(&db, id, "/admin/x", "/x", None).await.is_err());
        let maps = list_maps(&db).await.unwrap();
        assert_eq!((maps.len(), maps[0].name.as_str(), maps[0].rows.len()), (1, "tts", 2));
        let convert: Vec<_> = maps[0].rows.iter().map(|r| r.convert).collect();
        assert_eq!(convert, [Some(Conversion::DecisionsToSystemOne), None]);

        rename_map(&db, id, "speech").await.unwrap();
        delete_row(&db, second).await.unwrap();
        let maps = list_maps(&db).await.unwrap();
        assert_eq!((maps[0].name.as_str(), maps[0].rows.len()), ("speech", 1));
    }

    #[tokio::test]
    async fn deleting_a_map_unassigns_models() {
        let db = testdb().await;
        let b = registry::add_backend(&db, "b", "http://x", None, true).await.unwrap();
        let m = registry::add_model(&db, b, "up", "a").await.unwrap();
        let id = create_map(&db, "tts").await.unwrap();
        add_row(&db, id, "/v1/systemone", "/systemone", None).await.unwrap();
        registry::set_model_route_map(&db, m, Some(id)).await.unwrap();

        delete_map(&db, id).await.unwrap();
        assert_eq!(registry::list_models(&db).await.unwrap()[0].route_map_id, None);
        let rows: i64 =
            db.call(|c| Ok(c.query_row("SELECT count(*) FROM route_map_rows", [], |r| r.get(0))?)).await.unwrap();
        assert_eq!(rows, 0);
    }
}
