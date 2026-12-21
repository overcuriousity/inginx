use super::pages::{err500, key_models_card, key_row, key_rows, keys_area};
use crate::db::now;
use crate::keys;
use crate::proxy::AppState;
use axum::{
    extract::{Path, RawForm, State},
    response::{Html, IntoResponse, Response},
};

/// Form parser that tolerates repeated fields (`model_ids` multi-select).
fn form_fields(body: &[u8]) -> Vec<(String, String)> {
    body.split(|&b| b == b'&')
        .filter_map(|pair| {
            let s = std::str::from_utf8(pair).ok()?;
            let (k, v) = s.split_once('=')?;
            Some((
                urlencoding::decode(k).ok()?.into_owned(),
                urlencoding::decode(&v.replace('+', " ")).ok()?.into_owned(),
            ))
        })
        .collect()
}

pub async fn create_key(State(st): State<AppState>, RawForm(body): RawForm) -> Response {
    let fields = form_fields(&body);
    let name = fields.iter().find(|(k, _)| k == "name").map(|(_, v)| v.trim().to_string()).unwrap_or_default();
    if name.is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST, "name is required").into_response();
    }
    let model_ids: Vec<i64> =
        fields.iter().filter(|(k, _)| k == "model_ids").filter_map(|(_, v)| v.parse().ok()).collect();
    let all_models = fields.iter().any(|(k, _)| k == "all_models") || model_ids.is_empty();
    let expires_at = fields
        .iter()
        .find(|(k, _)| k == "expires_days")
        .and_then(|(_, v)| v.parse::<i64>().ok())
        .map(|days| now() + days * 86_400);

    let plain = match keys::create(&st.db, &name, all_models, &model_ids, expires_at).await {
        Ok(p) => p,
        Err(e) => return err500(e),
    };
    render_area(&st, Some(&plain)).await
}

/// Rewrites which models an existing key may reach.
pub async fn set_key_models(State(st): State<AppState>, Path(id): Path<i64>, RawForm(body): RawForm) -> Response {
    let fields = form_fields(&body);
    let model_ids: Vec<i64> =
        fields.iter().filter(|(k, _)| k == "model_ids").filter_map(|(_, v)| v.parse().ok()).collect();
    let all_models = fields.iter().any(|(k, _)| k == "all_models");
    // `create_key` reads an empty selection as "all models", which is a
    // reasonable default for a key that does not exist yet. Here the same
    // reading would silently widen a key the operator was trying to narrow,
    // so it is refused instead.
    if !all_models && model_ids.is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST, "select at least one model, or check All models").into_response();
    }
    let before = match only_model(&st, id).await {
        Ok(m) => m,
        Err(e) => return err500(e),
    };
    if let Err(e) = keys::set_models(&st.db, id, all_models, &model_ids).await {
        return err500(e);
    }
    let after = match only_model(&st, id).await {
        Ok(m) => m,
        Err(e) => return err500(e),
    };
    // A key that reaches one model fills it in for clients that leave
    // `model` out (see `route`). A save that ends that breaks those clients,
    // so the operator hears about it here rather than from them.
    let notice = match (before, after) {
        (Some(was), now) if now.as_deref() != Some(was.as_str()) => {
            format!("Saved. Clients that leave out \"model\" were sent to {was} — not any more.")
        }
        _ => "Saved.".to_string(),
    };
    render_key_models(&st, id, Some(&notice)).await
}

/// The alias of the one model a key reaches, when it reaches exactly one.
async fn only_model(st: &AppState, id: i64) -> anyhow::Result<Option<String>> {
    let Some(row) = key_row(&st.db, id).await? else {
        return Ok(None);
    };
    if row.all_models {
        return Ok(None);
    }
    let key = keys::ApiKey { id: row.id, name: row.name, all_models: row.all_models };
    let mut models = crate::registry::models_for_key(&st.db, &key).await?;
    Ok((models.len() == 1).then(|| models.remove(0).alias))
}

async fn render_key_models(st: &AppState, id: i64, notice: Option<&str>) -> Response {
    let key = match key_row(&st.db, id).await {
        Ok(Some(k)) => k,
        Ok(None) => return (axum::http::StatusCode::NOT_FOUND, "no such key").into_response(),
        Err(e) => return err500(e),
    };
    let models = match registry::list_models(&st.db).await {
        Ok(m) => m,
        Err(e) => return err500(e),
    };
    let granted = match keys::model_ids(&st.db, id).await {
        Ok(g) => g,
        Err(e) => return err500(e),
    };
    Html(key_models_card(&key, &models, &granted, notice).into_string()).into_response()
}

pub async fn revoke_key(State(st): State<AppState>, Path(id): Path<i64>) -> Response {
    if let Err(e) = keys::revoke(&st.db, id).await {
        return err500(e);
    }
    render_area(&st, None).await
}

pub async fn rotate_key(State(st): State<AppState>, Path(id): Path<i64>) -> Response {
    match keys::rotate(&st.db, id).await {
        Ok(plain) => render_area(&st, Some(&plain)).await,
        Err(e) => err500(e),
    }
}

// ---------------------------------------------------------------------------
// Backends
// ---------------------------------------------------------------------------

use super::pages::backends_area;
use crate::registry;

async fn render_backends(st: &AppState, notice: Option<String>) -> Response {
    match backends_area(st, notice).await {
        Ok(a) => Html(a.into_string()).into_response(),
        Err(e) => err500(e),
    }
}

pub async fn add_backend(State(st): State<AppState>, RawForm(body): RawForm) -> Response {
    let fields = form_fields(&body);
    let get =
        |name: &str| fields.iter().find(|(k, _)| k == name).map(|(_, v)| v.trim().to_string()).unwrap_or_default();
    let (name, base_url, api_key) = (get("name"), get("base_url"), get("upstream_api_key"));
    if name.is_empty() || base_url.is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST, "name and base_url are required").into_response();
    }
    // A bad URL is the operator mistyping, not the server failing — answer it
    // as the client error it is. `registry::add_backend` re-checks the same
    // rules as a backstop for any other caller.
    let lower = base_url.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return (axum::http::StatusCode::BAD_REQUEST, "base_url must be an http(s) URL").into_response();
    }
    let has_userinfo = base_url
        .split_once("//")
        .and_then(|(_, rest)| rest.split('/').next())
        .map(|authority| authority.contains('@'))
        .unwrap_or(false);
    if has_userinfo {
        return (axum::http::StatusCode::BAD_REQUEST, "base_url must not embed credentials").into_response();
    }
    let is_default = fields.iter().any(|(k, _)| k == "is_default");
    let key = (!api_key.is_empty()).then_some(api_key);
    match registry::add_backend(&st.db, &name, &base_url, key, is_default).await {
        Ok(_) => render_backends(&st, None).await,
        Err(e) => err500(e),
    }
}

pub async fn import_backend(State(st): State<AppState>, Path(id): Path<i64>) -> Response {
    match registry::sync_models(&st.db, id, registry::SyncTrigger::Manual).await {
        Ok(sync) => render_backends(&st, Some(sync_notice(&sync))).await,
        Err(e) => render_backends(&st, Some(format!("Sync failed: {e}"))).await,
    }
}

fn sync_notice(sync: &registry::ModelSync) -> String {
    if sync.is_noop() {
        return "Model list is up to date.".into();
    }
    let parts = [
        ("Added", &sync.added),
        ("Removed", &sync.removed),
        ("Not added, name already used as an alias", &sync.clashed),
    ];
    parts
        .iter()
        .filter(|(_, names)| !names.is_empty())
        .map(|(label, names)| format!("{label} ({}): {}.", names.len(), names.join(", ")))
        .collect::<Vec<_>>()
        .join(" ")
}

pub async fn set_backend_limit(State(st): State<AppState>, Path(id): Path<i64>, RawForm(body): RawForm) -> Response {
    let fields = form_fields(&body);
    let raw = fields.iter().find(|(k, _)| k == "max_concurrent").map(|(_, v)| v.trim().to_string()).unwrap_or_default();
    let limit = if raw.is_empty() {
        None
    } else {
        match raw.parse::<u32>() {
            Ok(n) if (1..=64).contains(&n) => Some(n),
            _ => {
                return render_backends(
                    &st,
                    Some("Concurrency limit must be an integer from 1 to 64, or empty for unlimited.".into()),
                )
                .await
            }
        }
    };
    match registry::set_backend_limit(&st.db, id, limit).await {
        Ok(()) => {
            // Requests already waiting follow the new limit now.
            st.queues.set_limit(id, limit);
            render_backends(&st, None).await
        }
        Err(e) => err500(e),
    }
}

pub async fn make_default_backend(State(st): State<AppState>, Path(id): Path<i64>) -> Response {
    match registry::make_default(&st.db, id).await {
        Ok(()) => render_backends(&st, None).await,
        Err(e) => err500(e),
    }
}

pub async fn toggle_model(State(st): State<AppState>, Path(id): Path<i64>) -> Response {
    let enabled: Option<bool> = st
        .db
        .call(move |c| {
            Ok(c.query_row("SELECT enabled FROM models WHERE id = ?1", [id], |r| Ok(r.get::<_, i64>(0)? != 0)).ok())
        })
        .await
        .ok()
        .flatten();
    let Some(enabled) = enabled else {
        return (axum::http::StatusCode::NOT_FOUND, "no such model").into_response();
    };
    match registry::set_model_enabled(&st.db, id, !enabled).await {
        Ok(()) => render_backends(&st, None).await,
        Err(e) => err500(e),
    }
}

pub async fn rename_model(State(st): State<AppState>, Path(id): Path<i64>, RawForm(body): RawForm) -> Response {
    let fields = form_fields(&body);
    let alias = fields.iter().find(|(k, _)| k == "alias").map(|(_, v)| v.trim().to_string()).unwrap_or_default();
    if alias.is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST, "alias is required").into_response();
    }
    match registry::set_model_alias(&st.db, id, &alias).await {
        Ok(()) => render_backends(&st, None).await,
        Err(e) => render_backends(&st, Some(format!("Rename failed: {e}"))).await,
    }
}

/// Sets a model's voice map from the `from=to, from=to` form field. An empty
/// field clears it.
pub async fn set_model_voices(State(st): State<AppState>, Path(id): Path<i64>, RawForm(body): RawForm) -> Response {
    let fields = form_fields(&body);
    let raw = fields.iter().find(|(k, _)| k == "voice_map").map(|(_, v)| v.trim().to_string()).unwrap_or_default();
    let map = match crate::proxy::parse_voice_map(&raw) {
        Ok(m) => m,
        Err(e) => return render_backends(&st, Some(format!("Voice map rejected: {e}"))).await,
    };
    match registry::set_model_voice_map(&st.db, id, map).await {
        Ok(()) => render_backends(&st, None).await,
        Err(e) => render_backends(&st, Some(format!("Voice map update failed: {e}"))).await,
    }
}

/// Sets a model's upstream path override; an empty field clears it.
pub async fn set_model_path(State(st): State<AppState>, Path(id): Path<i64>, RawForm(body): RawForm) -> Response {
    let fields = form_fields(&body);
    let raw = fields.iter().find(|(k, _)| k == "upstream_path").map(|(_, v)| v.trim().to_string()).unwrap_or_default();
    let path = (!raw.is_empty()).then_some(raw);
    match registry::set_model_upstream_path(&st.db, id, path).await {
        Ok(()) => render_backends(&st, None).await,
        Err(e) => render_backends(&st, Some(format!("Upstream path update failed: {e}"))).await,
    }
}

async fn render_area(st: &AppState, new_key: Option<&str>) -> Response {
    match key_rows(&st.db).await {
        Ok(rows) => Html(keys_area(&rows, new_key).into_string()).into_response(),
        Err(e) => err500(e),
    }
}
