use super::pages::{err500, key_models_card, key_row, key_rows, keys_area};
use crate::db::now;
use crate::keys;
use crate::proxy::AppState;
use axum::{
    extract::{Path, RawForm, State},
    response::{Html, IntoResponse, Response},
};

/// Form parser that tolerates repeated fields (`model_ids` multi-select).
pub(super) fn form_fields(body: &[u8]) -> Vec<(String, String)> {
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

/// The alias of the one model granted to a key, suspended or not, when there
/// is exactly one.
async fn only_model(st: &AppState, id: i64) -> anyhow::Result<Option<String>> {
    let Some(row) = key_row(&st.db, id).await? else {
        return Ok(None);
    };
    if row.all_models {
        return Ok(None);
    }
    let key = keys::ApiKey { id: row.id, name: row.name, all_models: row.all_models };
    Ok(match st.db.catalog()?.granted_models(&key)[..] {
        [model] => Some(model.alias.clone()),
        _ => None,
    })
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
use crate::cost::{self, Pricing, TokenPrices};
use crate::queue::{BackendQueues, ModelQueue};
use crate::registry;
use std::collections::{HashMap, HashSet};
use std::ops::RangeInclusive;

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
    let api = match get("api").as_str() {
        "" => registry::Api::default(),
        id => match registry::Api::from_id(id) {
            Some(api) => api,
            None => return (axum::http::StatusCode::BAD_REQUEST, "unknown API").into_response(),
        },
    };
    match registry::add_backend_as(&st.db, api, &name, &base_url, key, is_default).await {
        Ok(_) => render_backends(&st, None).await,
        Err(e) => err500(e),
    }
}

pub async fn import_backend(State(st): State<AppState>, Path(id): Path<i64>) -> Response {
    match registry::sync_models(&st.db, id).await {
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
        ("Suspended", &sync.suspended),
        ("Resumed", &sync.resumed),
        ("Moved here from another backend", &sync.moved),
        ("Removed duplicates", &sync.removed),
        ("Not added, name already used as an alias", &sync.clashed),
    ];
    parts
        .iter()
        .filter(|(_, names)| !names.is_empty())
        .map(|(label, names)| format!("{label} ({}): {}.", names.len(), names.join(", ")))
        .collect::<Vec<_>>()
        .join(" ")
}

/// An optional whole number from a form field.
fn optional_number(raw: &str, range: RangeInclusive<u32>, name: &str) -> Result<Option<u32>, String> {
    if raw.is_empty() {
        return Ok(None);
    }
    match raw.parse() {
        Ok(n) if range.contains(&n) => Ok(Some(n)),
        _ => Err(format!("{name} must be an integer from {} to {}, or empty.", range.start(), range.end())),
    }
}

/// `queues` with the submitted fields changed: `limit.<queue>`,
/// `switch.<queue>`, `turn.<queue>` and `hold.<queue>` by queue id, 0 for the main queue,
/// `name.<queue>` for the others, and
/// `queue.<model>`, `same.<model>` and `priority.<model>` by the backend's model name.
fn changed_queues(mut queues: BackendQueues, fields: &[(String, String)]) -> Result<BackendQueues, String> {
    for (name, raw) in fields {
        let raw = raw.trim();
        let Some((field, of)) = name.split_once('.') else { continue };
        match field {
            "limit" | "switch" | "turn" | "hold" => {
                let rules = match of.parse::<i64>() {
                    Ok(0) => &mut queues.main,
                    id => match queues.side.iter_mut().find(|q| id == Ok(q.id)) {
                        Some(q) => &mut q.rules,
                        None => return Err("This queue does not exist any more.".into()),
                    },
                };
                match field {
                    "limit" => rules.max_concurrent = optional_number(raw, 1..=64, "Concurrency limit")?,
                    "switch" => rules.switch_secs = optional_number(raw, 1..=86_400, "Switch after")?,
                    "turn" => rules.key_turn_secs = optional_number(raw, 1..=86_400, "Key turn after")?,
                    _ => rules.hold_secs = optional_number(raw, 0..=600, "Hold after priority")?,
                }
            }
            "name" => match queues.side.iter_mut().find(|q| of.parse() == Ok(q.id)) {
                Some(_) if raw.is_empty() => return Err("A queue needs a name.".into()),
                Some(q) => q.name = raw.to_string(),
                None => return Err("This queue does not exist any more.".into()),
            },
            "queue" => {
                let id = raw.parse().ok().filter(|id| queues.side.iter().any(|q| q.id == *id));
                if id.is_none() && raw != "0" {
                    return Err("This queue does not exist any more.".into());
                }
                queues.models.entry(of.into()).or_default().queue_id = id;
            }
            "same" => {
                queues.models.entry(of.into()).or_default().same_as = (!raw.is_empty()).then(|| raw.to_string());
            }
            "priority" => queues.models.entry(of.into()).or_default().priority = raw == "1",
            _ => {}
        }
    }
    if let Some(q) = queues.side.iter().find(|q| q.rules.max_concurrent.is_none()) {
        return Err(format!("Queue {} needs a concurrency limit.", q.name));
    }
    let names: HashSet<&str> = queues.side.iter().map(|q| q.name.as_str()).collect();
    if names.len() < queues.side.len() {
        return Err("Two queues cannot have the same name.".into());
    }
    let shares = |model: &str| queues.models.get(model).is_some_and(|m| m.same_as.is_some());
    if let Some((model, target)) =
        queues.models.iter().filter_map(|(m, q)| Some((m, q.same_as.as_ref()?))).find(|(_, t)| shares(t))
    {
        return Err(format!("{model} cannot share the route of {target}, which has none of its own."));
    }
    queues.models.retain(|_, m| *m != ModelQueue::default());
    Ok(queues)
}

/// Lets waiting requests follow changed settings, then shows the backends.
async fn queues_changed(st: &AppState, backend_id: i64, notice: Option<String>) -> Response {
    match st.db.catalog() {
        Ok(cat) => st.queues.set_rules(backend_id, &cat.queues(backend_id)),
        Err(e) => return err500(e),
    }
    render_backends(st, notice).await
}

pub async fn save_queues(State(st): State<AppState>, Path(id): Path<i64>, RawForm(body): RawForm) -> Response {
    let current = match st.db.catalog() {
        Ok(cat) => cat.queues(id),
        Err(e) => return err500(e),
    };
    let queues = match changed_queues((*current).clone(), &form_fields(&body)) {
        Ok(q) => q,
        Err(e) => return render_backends(&st, Some(e)).await,
    };
    match registry::save_queues(&st.db, id, queues).await {
        Ok(()) => queues_changed(&st, id, None).await,
        Err(e) => err500(e),
    }
}

pub async fn add_queue(State(st): State<AppState>, Path(id): Path<i64>, RawForm(body): RawForm) -> Response {
    let fields = form_fields(&body);
    let name = fields.iter().find(|(k, _)| k == "name").map_or("", |(_, v)| v.as_str());
    let notice = registry::add_queue(&st.db, id, name).await.err().map(|e| format!("Queue not added: {e}."));
    render_backends(&st, notice).await
}

pub async fn delete_queue(State(st): State<AppState>, Path((id, queue_id)): Path<(i64, i64)>) -> Response {
    match registry::delete_queue(&st.db, id, queue_id).await {
        Ok(()) => queues_changed(&st, id, None).await,
        Err(e) => err500(e),
    }
}

/// The prices in the `price_` fields with this suffix; `None` if all are empty
/// or missing.
fn token_prices(fields: &[(String, String)], suffix: &str, incomplete: &str) -> Result<Option<TokenPrices>, String> {
    let read = |field: &str| {
        let name = format!("{field}{suffix}");
        match fields.iter().find(|(k, _)| *k == name).map_or("", |(_, v)| v.trim()) {
            "" => Ok(None),
            raw => cost::parse_number(raw).map(Some).ok_or("Prices must be numbers of zero or more."),
        }
    };
    let (cached, cache_write) = (read("price_cached")?, read("price_cache_write")?);
    let cache_write_1h = read("price_cache_write_1h")?;
    match (read("price_input")?, read("price_output")?) {
        (None, None) if [cached, cache_write, cache_write_1h].iter().all(Option::is_none) => Ok(None),
        (Some(input), Some(output)) => Ok(Some(TokenPrices { input, cached, cache_write, cache_write_1h, output })),
        _ => Err(incomplete.into()),
    }
}

/// The submitted pricing, and the prices of single models.
fn read_pricing(fields: &[(String, String)]) -> Result<(Pricing, HashMap<String, TokenPrices>), String> {
    let mut models = HashMap::new();
    let pricing = match fields.iter().find(|(k, _)| k == "cost_type").map(|(_, v)| v.as_str()) {
        Some(cost::ELECTRICITY) => Pricing::Electricity,
        Some(cost::FLAT) => Pricing::Flat,
        Some(cost::TOKENS) => {
            let incomplete = "All models need an input and an output price.";
            let default = token_prices(fields, "", incomplete)?.ok_or(incomplete)?;
            for model in fields.iter().filter_map(|(k, _)| Some(k.split_once('.')?.1)) {
                let incomplete = format!("{model} needs an input and an output price, or none.");
                if let Some(p) = token_prices(fields, &format!(".{model}"), &incomplete)? {
                    models.insert(model.to_string(), p);
                }
            }
            Pricing::Tokens(default)
        }
        _ => return Err("Unknown cost type.".into()),
    };
    Ok((pricing, models))
}

pub async fn save_backend_cost(State(st): State<AppState>, Path(id): Path<i64>, RawForm(body): RawForm) -> Response {
    let (pricing, models) = match read_pricing(&form_fields(&body)) {
        Ok(p) => p,
        Err(e) => return render_backends(&st, Some(format!("Cost type not saved. {e}"))).await,
    };
    match cost::save_pricing(&st.db, id, pricing, models).await {
        Ok(()) => render_backends(&st, None).await,
        Err(e) => err500(e),
    }
}

pub async fn make_default_backend(State(st): State<AppState>, Path(id): Path<i64>) -> Response {
    match registry::make_default(&st.db, id).await {
        Ok(()) => render_backends(&st, None).await,
        Err(e) => err500(e),
    }
}

async fn render_area(st: &AppState, new_key: Option<&str>) -> Response {
    match key_rows(&st.db).await {
        Ok(rows) => Html(keys_area(&rows, new_key).into_string()).into_response(),
        Err(e) => err500(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_notice_names_moved_models() {
        let sync = registry::ModelSync { moved: vec!["m".into()], ..Default::default() };
        assert_eq!(sync_notice(&sync), "Moved here from another backend (1): m.");
    }
}
