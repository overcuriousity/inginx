//! Which model and backend a request goes to, decided in one place.
//!
//! A scoped key reaches the models granted to it and nothing else. The body is
//! read once here, and the model that is checked against the key's grants is
//! the model the backend is sent: the same parse feeds both.

use crate::db::Db;
use crate::keys::{self, ApiKey};
use crate::multipart::{self, Field, Form};
use crate::{metering, registry};
use axum::body::Bytes;
use axum::http::StatusCode;

/// A request that will be forwarded.
pub struct Target {
    /// `None` when `alias` is.
    pub model_id: Option<i64>,
    /// The public model name; `None` only for an all-models key's model-less
    /// request, which goes to the default backend.
    pub alias: Option<String>,
    pub upstream_model: Option<String>,
    pub route_map_id: Option<i64>,
    pub backend: registry::Backend,
    /// The exact bytes to forward.
    pub body: Bytes,
    /// inginx asked for the usage chunk; it is filtered out of the stream.
    pub usage_injected: bool,
}

/// A request turned away, as the OpenAI-shaped error it becomes.
pub struct Refusal {
    pub status: StatusCode,
    pub message: String,
    pub code: &'static str,
}

enum Kind {
    Empty,
    Json(serde_json::Value),
    Multipart(Form),
    /// Labelled multipart but does not frame as such.
    BadMultipart,
    Other,
}

fn classify(content_type: &str, body: &[u8]) -> Kind {
    if body.is_empty() {
        return Kind::Empty;
    }
    // JSON first, whatever the content type says: a backend may read the
    // body as JSON however it is labelled, so it is rewritten as JSON.
    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) {
        if v.is_object() {
            return Kind::Json(v);
        }
    }
    if content_type.trim_start().to_ascii_lowercase().starts_with("multipart/") {
        return match multipart::parse(body, content_type) {
            Some(form) => Kind::Multipart(form),
            None => Kind::BadMultipart,
        };
    }
    Kind::Other
}

pub fn not_found(alias: &str) -> Refusal {
    Refusal {
        status: StatusCode::NOT_FOUND,
        message: format!("The model `{alias}` does not exist or you do not have access to it."),
        code: "model_not_found",
    }
}

fn names_none() -> Refusal {
    Refusal {
        status: StatusCode::NOT_FOUND,
        message: "This key can only reach the models granted to it, and this request names none.".into(),
        code: "model_not_found",
    }
}

fn none_available() -> Refusal {
    Refusal {
        status: StatusCode::NOT_FOUND,
        message: "None of the models granted to this key is available now.".into(),
        code: "model_not_found",
    }
}

fn invalid_body() -> Refusal {
    Refusal {
        status: StatusCode::BAD_REQUEST,
        message: "The request body could not be parsed as JSON or multipart form data.".into(),
        code: "invalid_body",
    }
}

/// Decides where a request goes, or why it does not go anywhere.
/// `inject_usage` asks the backend for a usage chunk when the client did not.
pub async fn route(
    db: &Db,
    key: &ApiKey,
    content_type: &str,
    body: &Bytes,
    inject_usage: bool,
) -> anyhow::Result<Result<Target, Refusal>> {
    let kind = classify(content_type, body);
    let named = match &kind {
        Kind::Json(v) => v.get("model").and_then(|m| m.as_str()).map(String::from),
        Kind::Multipart(form) => match form.field(body, "model") {
            Field::One(m) => Some(m),
            Field::Absent => None,
            // Backends disagree on which of two `model` parts wins.
            Field::Ambiguous => return Ok(Err(invalid_body())),
        },
        Kind::Empty | Kind::BadMultipart | Kind::Other => None,
    };

    let (model, backend) = match named {
        Some(alias) => {
            let Some((model, backend)) = registry::resolve(db, &alias).await? else {
                return Ok(Err(not_found(&alias)));
            };
            if !keys::key_allows_model(db, key, model.id).await? {
                return Ok(Err(not_found(&alias)));
            }
            (model, backend)
        }
        None if key.all_models => {
            let Some(backend) = registry::default_backend(db).await? else {
                return Ok(Err(Refusal {
                    status: StatusCode::BAD_GATEWAY,
                    message: "No backend configured".into(),
                    code: "no_backend",
                }));
            };
            let (body, usage_injected) = match kind {
                Kind::Json(mut v) if inject_usage => {
                    let (changed, injected) = metering::prepare_upstream_json(&mut v, None);
                    (if changed { Bytes::from(serde_json::to_vec(&v)?) } else { body.clone() }, injected)
                }
                _ => (body.clone(), false),
            };
            return Ok(Ok(Target {
                model_id: None,
                alias: None,
                upstream_model: None,
                route_map_id: None,
                backend,
                body,
                usage_injected,
            }));
        }
        None => {
            match kind {
                Kind::Empty => return Ok(Err(names_none())),
                Kind::Other | Kind::BadMultipart => return Ok(Err(invalid_body())),
                Kind::Json(_) | Kind::Multipart(_) => {}
            }
            // Suspended models count, or a request would switch models while
            // one of two is suspended.
            let cat = db.catalog()?;
            let model = match cat.granted_models(key)[..] {
                [] => return Ok(Err(names_none())),
                [model] => model,
                _ => {
                    return Ok(Err(Refusal {
                        status: StatusCode::BAD_REQUEST,
                        message: "you must provide a model parameter".into(),
                        code: "missing_model",
                    }))
                }
            };
            // Resolved by alias so the backend comes with it, under the same
            // enabled checks as a named model.
            let Some(pair) = cat.resolve(&model.alias) else {
                return Ok(Err(none_available()));
            };
            pair
        }
    };

    let Some((body, usage_injected)) = set_model(kind, body, &model.upstream_name, inject_usage)? else {
        return Ok(Err(invalid_body()));
    };
    Ok(Ok(Target {
        model_id: Some(model.id),
        alias: Some(model.alias),
        upstream_model: Some(model.upstream_name),
        route_map_id: model.route_map_id,
        backend,
        body,
        usage_injected,
    }))
}

/// `route` for a request whose path names the model. The body is not read.
pub async fn route_named(db: &Db, key: &ApiKey, alias: &str, body: &Bytes) -> anyhow::Result<Result<Target, Refusal>> {
    let Some((model, backend)) = registry::resolve(db, alias).await? else {
        return Ok(Err(not_found(alias)));
    };
    if !keys::key_allows_model(db, key, model.id).await? {
        return Ok(Err(not_found(alias)));
    }
    Ok(Ok(Target {
        model_id: Some(model.id),
        alias: Some(model.alias),
        upstream_model: Some(model.upstream_name),
        route_map_id: model.route_map_id,
        backend,
        body: body.clone(),
        usage_injected: false,
    }))
}

/// The `model` parameters of a query, decoded, with where each value is.
/// `;` separates too: some backends read it that way.
fn query_models(query: &str) -> Vec<(std::ops::Range<usize>, String)> {
    let mut at = 0;
    let mut found = Vec::new();
    for pair in query.split(['&', ';']) {
        let end = at + pair.len();
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        if *urlencoding::decode_binary(name.as_bytes()) == *b"model" {
            let value_at = end - value.len();
            let value = value.replace('+', " ");
            found.push((value_at..end, String::from_utf8_lossy(&urlencoding::decode_binary(value.as_bytes())).into()));
        }
        at = end + 1;
    }
    found
}

/// Whether the query has a `model` parameter, which some backends route by.
pub fn query_names_model(query: &str) -> bool {
    !query_models(query).is_empty()
}

/// `route` for a WebSocket request, which has no body: its query names the
/// model. Also returns the query to forward, naming the backend's model.
/// `None` if the query names no model.
pub async fn route_query(
    db: &Db,
    key: &ApiKey,
    query: &str,
) -> anyhow::Result<Option<Result<(Target, String), Refusal>>> {
    let (at, alias) = match &query_models(query)[..] {
        [] => return Ok(None),
        [one] => one.clone(),
        // Backends disagree on which one wins.
        _ => {
            return Ok(Some(Err(Refusal {
                status: StatusCode::BAD_REQUEST,
                message: "The query string must name one model.".into(),
                code: "invalid_query",
            })))
        }
    };
    let target = match route_named(db, key, &alias, &Bytes::new()).await? {
        Ok(target) => target,
        Err(refusal) => return Ok(Some(Err(refusal))),
    };
    let mut query = query.to_string();
    if let Some(model) = &target.upstream_model {
        query.replace_range(at, &urlencoding::encode(model));
    }
    Ok(Some(Ok((target, query))))
}

/// Makes the body name `upstream_model`, whatever it named before. For a path
/// that names the model but is mapped to a backend path that may not.
pub fn name_model(
    key: &ApiKey,
    content_type: &str,
    body: &Bytes,
    upstream_model: &str,
) -> anyhow::Result<Result<Bytes, Refusal>> {
    let kind = classify(content_type, body);
    // A scoped key may not send what cannot be checked for a second model.
    if !key.all_models && matches!(kind, Kind::BadMultipart | Kind::Other) {
        return Ok(Err(invalid_body()));
    }
    Ok(set_model(kind, body, upstream_model, false)?.map(|(b, _)| b).ok_or_else(invalid_body))
}

/// The body with its model set, and whether usage was injected. `None` if a
/// multipart body names several models.
fn set_model(kind: Kind, body: &Bytes, upstream: &str, inject_usage: bool) -> anyhow::Result<Option<(Bytes, bool)>> {
    Ok(match kind {
        Kind::Json(mut v) => {
            let injected = if inject_usage {
                metering::prepare_upstream_json(&mut v, Some(upstream)).1
            } else {
                v["model"] = upstream.into();
                false
            };
            Some((Bytes::from(serde_json::to_vec(&v)?), injected))
        }
        Kind::Multipart(form) => form.set(body, "model", upstream).map(|b| (Bytes::from(b), false)),
        Kind::Empty | Kind::BadMultipart | Kind::Other => Some((body.clone(), false)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{keys, registry};
    use axum::http::StatusCode;

    const JSON: &str = "application/json";

    /// One backend, models `a` -> `a-up` and `b` -> `b-up`.
    async fn db() -> (Db, i64, i64) {
        let db = keys::testdb().await;
        let backend = registry::add_backend(&db, "b", "http://x", None, true).await.unwrap();
        let a = registry::add_model(&db, backend, "a-up", "a").await.unwrap();
        let b = registry::add_model(&db, backend, "b-up", "b").await.unwrap();
        (db, a, b)
    }

    async fn key(db: &Db, all: bool, models: &[i64]) -> ApiKey {
        let plain = keys::create(db, "k", all, models, None).await.unwrap();
        keys::authenticate(db, &plain).await.unwrap().unwrap()
    }

    async fn target(db: &Db, key: &ApiKey, ct: &str, body: &[u8]) -> Target {
        match route(db, key, ct, &Bytes::copy_from_slice(body), true).await.unwrap() {
            Ok(t) => t,
            Err(r) => panic!("refused: {} {} {}", r.status, r.code, r.message),
        }
    }

    async fn refusal(db: &Db, key: &ApiKey, ct: &str, body: &[u8]) -> Refusal {
        match route(db, key, ct, &Bytes::copy_from_slice(body), true).await.unwrap() {
            Ok(t) => panic!("routed to {:?}", t.alias),
            Err(r) => r,
        }
    }

    fn json(body: &[u8]) -> serde_json::Value {
        serde_json::from_slice(body).unwrap()
    }

    #[tokio::test]
    async fn named_model_is_rewritten() {
        let (db, _, _) = db().await;
        let k = key(&db, true, &[]).await;
        let t = target(&db, &k, JSON, br#"{"model":"a"}"#).await;
        assert_eq!(t.alias.as_deref(), Some("a"));
        assert_eq!(t.upstream_model.as_deref(), Some("a-up"));
        assert_eq!(json(&t.body)["model"], "a-up");
    }

    #[tokio::test]
    async fn ungranted_model_is_404() {
        let (db, a, _) = db().await;
        let k = key(&db, false, &[a]).await;
        let r = refusal(&db, &k, JSON, br#"{"model":"b"}"#).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND);
        assert_eq!(r.code, "model_not_found");
        assert_eq!(r.message, "The model `b` does not exist or you do not have access to it.");
    }

    #[tokio::test]
    async fn one_model_key_fills_in_model() {
        let (db, a, _) = db().await;
        let k = key(&db, false, &[a]).await;
        let t = target(&db, &k, JSON, br#"{"input":"x"}"#).await;
        assert_eq!(t.alias.as_deref(), Some("a"));
        let v = json(&t.body);
        assert_eq!(v["model"], "a-up");
        assert_eq!(v["input"], "x");
    }

    #[tokio::test]
    async fn two_model_key_needs_model() {
        let (db, a, b) = db().await;
        let k = key(&db, false, &[a, b]).await;
        let r = refusal(&db, &k, JSON, br#"{"input":"x"}"#).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
        assert_eq!(r.code, "missing_model");
        assert_eq!(r.message, "you must provide a model parameter");
    }

    #[tokio::test]
    async fn zero_reachable_models_is_404() {
        let (db, a, _) = db().await;
        let k = key(&db, false, &[a]).await;
        registry::set_model_enabled(&db, a, false).await.unwrap();
        let r = refusal(&db, &k, JSON, br#"{"input":"x"}"#).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND);
        assert_eq!(r.code, "model_not_found");
        assert_eq!(r.message, "This key can only reach the models granted to it, and this request names none.");
    }

    async fn suspend(db: &Db, id: i64) {
        db.call(move |c| Ok(c.execute("UPDATE models SET suspended = 'x' WHERE id = ?1", [id])?)).await.unwrap();
    }

    /// Otherwise the request would go to `a` only while `b` is suspended.
    #[tokio::test]
    async fn suspended_models_count_when_none_is_named() {
        let (db, a, b) = db().await;
        let k = key(&db, false, &[a, b]).await;
        for id in [b, a] {
            suspend(&db, id).await;
            let r = refusal(&db, &k, JSON, br#"{"input":"x"}"#).await;
            assert_eq!((r.status, r.code), (StatusCode::BAD_REQUEST, "missing_model"));
        }
    }

    #[tokio::test]
    async fn disabled_models_do_not_count_when_none_is_named() {
        let (db, a, b) = db().await;
        let k = key(&db, false, &[a, b]).await;
        registry::set_model_enabled(&db, b, false).await.unwrap();
        suspend(&db, b).await;
        assert_eq!(target(&db, &k, JSON, br#"{"input":"x"}"#).await.alias.as_deref(), Some("a"));
    }

    #[tokio::test]
    async fn only_model_suspended_says_so() {
        let (db, a, _) = db().await;
        let k = key(&db, false, &[a]).await;
        suspend(&db, a).await;
        let r = refusal(&db, &k, JSON, br#"{"input":"x"}"#).await;
        assert_eq!((r.status, r.code), (StatusCode::NOT_FOUND, "model_not_found"));
        assert_eq!(r.message, "None of the models granted to this key is available now.");
    }

    #[tokio::test]
    async fn scoped_empty_body_is_refused() {
        let (db, a, _) = db().await;
        let k = key(&db, false, &[a]).await;
        let r = refusal(&db, &k, "", b"").await;
        assert_eq!(r.status, StatusCode::NOT_FOUND);
        assert_eq!(r.code, "model_not_found");
    }

    #[tokio::test]
    async fn json_array_body_is_refused_for_scoped_key() {
        let (db, a, _) = db().await;
        let k = key(&db, false, &[a]).await;
        let r = refusal(&db, &k, JSON, b"[1,2]").await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
        assert_eq!(r.code, "invalid_body");
        assert_eq!(r.message, "The request body could not be parsed as JSON or multipart form data.");
    }

    #[tokio::test]
    async fn non_string_model_counts_as_absent() {
        let (db, a, _) = db().await;
        let k = key(&db, false, &[a]).await;
        let t = target(&db, &k, JSON, br#"{"model":123}"#).await;
        assert_eq!(t.alias.as_deref(), Some("a"));
        assert_eq!(json(&t.body)["model"], "a-up");
    }

    #[tokio::test]
    async fn content_type_does_not_matter_for_json() {
        let (db, a, _) = db().await;
        let k = key(&db, false, &[a]).await;
        let t = target(&db, &k, "text/plain", br#"{"model":"a"}"#).await;
        assert_eq!(json(&t.body)["model"], "a-up");
    }

    #[tokio::test]
    async fn all_models_key_without_model_uses_default_backend() {
        let (db, _, _) = db().await;
        let k = key(&db, true, &[]).await;
        let t = target(&db, &k, JSON, br#"{"state":"x"}"#).await;
        assert!(t.alias.is_none());
        assert!(t.upstream_model.is_none());
        assert!(json(&t.body).get("model").is_none());
        let t = target(&db, &k, "text/plain", b"ping").await;
        assert_eq!(&t.body[..], b"ping");
    }

    #[tokio::test]
    async fn one_model_key_multipart_gets_model_part() {
        let (db, a, _) = db().await;
        let k = key(&db, false, &[a]).await;
        let ct = "multipart/form-data; boundary=X";
        let body = b"--X\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\r\nRIFF\x00\xff\r\n--X--\r\n";
        let t = target(&db, &k, ct, body).await;
        assert_eq!(t.alias.as_deref(), Some("a"));
        assert_eq!(forwarded_models(&t.body), vec!["a-up"]);
        assert!(t.body.windows(6).any(|w| w == b"RIFF\x00\xff"), "file bytes survive");
    }

    const MP: &str = "multipart/form-data; boundary=X";

    /// Every `model` value a backend's form parser could pick up, whatever
    /// its spelling of the part name.
    fn forwarded_models(body: &[u8]) -> Vec<String> {
        let text = String::from_utf8_lossy(body);
        text.split("--X")
            .filter_map(|part| {
                let (head, value) = part.split_once("\r\n\r\n")?;
                let head = head.to_ascii_lowercase();
                let named_model = head.contains("name=\"model\"") || head.contains("name=model");
                named_model.then(|| value.trim_end_matches("\r\n").to_string())
            })
            .collect()
    }

    /// Probe A: `filename="model"` on another part must not be taken for the
    /// model field.
    #[tokio::test]
    async fn filename_named_model_is_not_the_model_field() {
        let (db, a, _) = db().await;
        let k = key(&db, false, &[a]).await;
        let body = b"--X\r\nContent-Disposition: form-data; name=\"dummy\"; filename=\"model\"\r\n\r\na\r\n--X\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nb-up\r\n--X--\r\n";
        let r = refusal(&db, &k, MP, body).await;
        assert_eq!(r.code, "model_not_found", "b-up is not an alias this key holds");
    }

    /// Probe B: two `model` parts; a last-value-wins backend reads the second.
    #[tokio::test]
    async fn duplicate_model_parts_are_refused() {
        let (db, a, _) = db().await;
        let k = key(&db, false, &[a]).await;
        let body = b"--X\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\na\r\n--X\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nb-up\r\n--X--\r\n";
        let r = refusal(&db, &k, MP, body).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
        assert_eq!(r.code, "invalid_body");
    }

    /// Probe C: an unquoted or differently-cased name is still the model field.
    #[tokio::test]
    async fn variant_spellings_of_the_model_part_are_the_model_field() {
        let (db, a, _) = db().await;
        let k = key(&db, false, &[a]).await;
        for head in ["Content-Disposition: form-data; name=model", "content-disposition: form-data; Name=\"model\""] {
            let body = format!("--X\r\n{head}\r\n\r\nb-up\r\n--X\r\nContent-Disposition: form-data; name=\"file\"\r\n\r\ndata\r\n--X--\r\n");
            let r = refusal(&db, &k, MP, body.as_bytes()).await;
            assert_eq!(r.code, "model_not_found", "{head}");
            let body = body.replace("b-up", "a");
            let t = target(&db, &k, MP, body.as_bytes()).await;
            assert_eq!(forwarded_models(&t.body), vec!["a-up"], "{head}");
        }
    }

    #[tokio::test]
    async fn json_labelled_multipart_is_json() {
        let (db, a, _) = db().await;
        let k = key(&db, false, &[a]).await;
        let r = refusal(&db, &k, MP, br#"{"model":"b-up","messages":[]}"#).await;
        assert_eq!(r.code, "model_not_found", "read as JSON, so b-up is checked against the grants");
        let t = target(&db, &k, MP, br#"{"messages":[]}"#).await;
        assert_eq!(json(&t.body)["model"], "a-up");
    }

    #[tokio::test]
    async fn uppercase_multipart_content_type_is_multipart() {
        let (db, a, b) = db().await;
        let k = key(&db, false, &[a, b]).await;
        let body = b"--X\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nb\r\n--X--\r\n";
        let t = target(&db, &k, "Multipart/Form-Data; boundary=X", body).await;
        assert_eq!(t.alias.as_deref(), Some("b"));
        assert_eq!(forwarded_models(&t.body), vec!["b-up"]);
    }

    #[tokio::test]
    async fn inserted_model_part_goes_after_the_preamble() {
        let (db, a, _) = db().await;
        let k = key(&db, false, &[a]).await;
        let body = b"preamble\r\n--X\r\nContent-Disposition: form-data; name=\"file\"\r\n\r\ndata\r\n--X--\r\n";
        let t = target(&db, &k, MP, body).await;
        assert!(t.body.starts_with(b"preamble\r\n--X\r\n"), "{}", String::from_utf8_lossy(&t.body));
        assert_eq!(forwarded_models(&t.body), vec!["a-up"]);
    }

    #[tokio::test]
    async fn badly_framed_multipart_is_refused_for_scoped_key() {
        let (db, a, _) = db().await;
        let k = key(&db, false, &[a]).await;
        let r = refusal(&db, &k, MP, b"--X\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\na").await;
        assert_eq!(r.code, "invalid_body");
    }

    #[tokio::test]
    async fn multipart_without_boundary_is_refused() {
        let (db, a, _) = db().await;
        let k = key(&db, false, &[a]).await;
        let body = b"--X\r\nContent-Disposition: form-data; name=\"file\"\r\n\r\ndata\r\n--X--\r\n";
        let r = refusal(&db, &k, "multipart/form-data", body).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
        assert_eq!(r.code, "invalid_body");
    }
}
