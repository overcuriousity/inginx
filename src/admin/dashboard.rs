use super::pages::{backend_up, err500, layout};
use crate::admin::usage;
use crate::cost::{self, Costs};
use crate::db::Db;
use crate::logstore::{get_setting, set_setting};
use crate::proxy::AppState;
use anyhow::Result;
use axum::{
    extract::{Query, State},
    http::header,
    response::{Html, IntoResponse, Redirect, Response},
    Form,
};
use maud::{html, Html as Markup};
use serde::Deserialize;

// ---------------------------------------------------------------------------
// Stats
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct StatsQuery {
    pub range: Option<String>,
    #[serde(default, deserialize_with = "usage::empty_as_none")]
    pub key_id: Option<i64>,
    pub model: Option<String>,
}

impl StatsQuery {
    pub fn range(&self) -> usage::Range {
        usage::range(self.range.as_deref())
    }
    pub fn filter(&self) -> usage::Filter {
        usage::Filter { key_id: self.key_id, model: self.model.clone().filter(|m| !m.is_empty()) }
    }
}

/// The series behind a chart. Same endpoint for the dashboard and for one
/// key's page — the filter is in the query string.
pub async fn stats_api(State(st): State<AppState>, Query(q): Query<StatsQuery>) -> Response {
    let costs = match Costs::load(&st.db).await {
        Ok(c) => c,
        Err(e) => return err500(e),
    };
    match usage::series(&st.db, q.range(), &q.filter(), &costs).await {
        Ok(s) => axum::Json(s).into_response(),
        Err(e) => err500(e),
    }
}

// ---------------------------------------------------------------------------
// Dashboard
// ---------------------------------------------------------------------------

/// The range selector, rendered as links so it works without JavaScript and
/// so a chosen range is a shareable URL.
pub fn range_picker(base: &str, current: usage::Range) -> Markup {
    html! {
        div class="range-picker" {
            @for r in usage::RANGES {
                @if r.key == current.key {
                    span class="range-option current" { (r.label) }
                } @else {
                    a class="range-option" href=(format!("{base}?range={}", r.key)) { (r.label) }
                }
            }
        }
    }
}

/// The numbers above the charts.
fn measures(t: &usage::Totals, spend: &usage::Spend, extra: Option<Markup>) -> Markup {
    html! {
        div class="measures" {
            div class="measure" {
                div class="measure-figure" { (usage::fmt_count(t.requests)) }
                div class="measure-sub" { "requests" }
            }
            div class="measure" {
                div class="measure-figure" { (usage::fmt_count(t.total_tokens())) }
                div class="measure-sub" { "tokens" }
            }
            div class="measure" {
                div class="measure-figure" {
                    (usage::fmt_count(t.prompt_tokens)) " / " (usage::fmt_count(t.completion_tokens))
                }
                div class="measure-sub" { "prompt / completion" }
            }
            div class="measure" {
                div class="measure-figure" { (usage::fmt_count(t.errors)) }
                div class="measure-sub" { "errors" }
            }
            div class="measure" {
                div class="measure-figure" { (cost::fmt_cost(spend.cost().unwrap_or(0.0))) }
                div class="measure-sub" { "cost" }
            }
            div class="measure" {
                div class="measure-figure" { (usage::fmt_duration(spend.gpu_ms)) }
                div class="measure-sub" { "GPU time" }
            }
            @if let Some(e) = extra { (e) }
        }
    }
}

/// The charts, wired to `/admin/api/stats` with this page's filter. The
/// URL travels in a data attribute because the CSP forbids inline script.
fn charts(stats_url: &str, bucket_secs: i64) -> Markup {
    let bucket_label = match bucket_secs {
        3600 => "hour",
        86_400 => "day",
        _ => "week",
    };
    html! {
        div class="card" data-stats-url=(stats_url) {
            h2 { "Requests per " (bucket_label) }
            div class="chart-wrap" { div id="chart-req" {} }
            h2 { "Tokens per " (bucket_label) }
            div class="chart-wrap" { div id="chart-tok" {} }
            h2 { "Cost per " (bucket_label) }
            div class="chart-wrap" { div id="chart-cost" {} }
        }
        link rel="stylesheet" href="/admin/assets/uplot.min.css";
        script src="/admin/assets/uplot.iife.min.js" {}
        script src=(super::pages::own_asset("dashboard.js")) defer {}
    }
}

/// `—` for a value there is no data for.
pub(crate) fn or_dash(v: Option<String>) -> String {
    v.unwrap_or_else(|| "—".into())
}

/// A leaderboard table. `link` turns the name into a link to that row's own
/// statistics page when there is one. Models also get speed and prices.
fn breakdown_table(title: &str, rows: &[usage::Row], link: Option<&str>, costs: &Costs, by: usage::By) -> Markup {
    let models = by == usage::By::Model;
    let price = |v: Option<f64>| or_dash(v.map(cost::fmt_cost));
    html! {
        div class="card" {
            h2 { (title) }
            table class="grid" {
                thead { tr {
                    th { "Name" } th class="num" { "Requests" } th class="num" { "Prompt" }
                    th class="num" { "Completion" } th class="num" { "Total" } th class="num" { "Errors" }
                    @if models {
                        th class="num" { "Tokens/s" } th class="num" { "First token" }
                    }
                    th class="num" { "GPU time" }
                    @if models {
                        th class="num" { "Per 1M input" } th class="num" { "Per 1M output" } th class="num" { "Per 1M mixed" }
                    }
                    th class="num" { "Cost" }
                } }
                tbody {
                    @if rows.is_empty() {
                        tr { td colspan=(if models { 13 } else { 8 }) class="muted" { "No usage recorded yet." } }
                    }
                    @for r in rows {
                        tr {
                            td {
                                @match (link, r.id) {
                                    (Some(base), Some(id)) => a href=(format!("{base}{id}")) { (r.name) },
                                    _ => span { (r.name) },
                                }
                            }
                            td class="num" { (usage::fmt_count(r.requests)) }
                            td class="num" { (usage::fmt_count(r.prompt_tokens)) }
                            td class="num" { (usage::fmt_count(r.completion_tokens)) }
                            td class="num" { (usage::fmt_count(r.total_tokens())) }
                            td class="num" { (usage::fmt_count(r.errors)) }
                            @if models {
                                td class="num" { (or_dash(r.perf.tokens_per_sec().map(|v| format!("{v:.1}")))) }
                                td class="num" { (or_dash(r.perf.first_token_ms().map(usage::fmt_duration))) }
                            }
                            td class="num" { (or_dash((r.spend.gpu_ms > 0).then(|| usage::fmt_duration(r.spend.gpu_ms)))) }
                            @if models {
                                td class="num" { (price(r.spend.price_in())) }
                                td class="num" { (price(r.spend.price_out())) }
                                td class="num" { (price(r.spend.price_combined())) }
                            }
                            td class="num" { (price(r.spend.cost())) }
                        }
                    }
                }
            }
            @if models {
                p class="hint" {
                    "Electricity of running requests at " (costs.rates.watts) " W and " (costs.rates.price_kwh)
                    " per kWh, without idle power or hardware. Input includes loading a model when the backend "
                    "reports no timings. "
                    @if !costs.only_electricity() {
                        "Backends with token prices are charged for exact token counts instead, those with a flat fee "
                        "nothing per request; neither has GPU time. " a href="/admin/backends" { "Change cost types" } " · "
                    }
                    a href="/admin/settings" { "Change rates" }
                }
            }
        }
    }
}

pub async fn dashboard(State(st): State<AppState>, Query(q): Query<StatsQuery>) -> Response {
    let costs = match Costs::load(&st.db).await {
        Ok(c) => c,
        Err(e) => return err500(e),
    };
    let r = q.range();
    let filter = usage::Filter::default();
    let (totals, spend) = match usage::totals(&st.db, r, &filter, &costs).await {
        Ok(t) => t,
        Err(e) => return err500(e),
    };
    let top_models = usage::breakdown(&st.db, r, &filter, usage::By::Model, 10, &costs).await.unwrap_or_default();
    let top_keys = usage::breakdown(&st.db, r, &filter, usage::By::Key, 10, &costs).await.unwrap_or_default();
    let backends = crate::registry::list_backends(&st.db).await.unwrap_or_default();
    let mut health = Vec::new();
    for b in &backends {
        health.push(backend_up(&st.http, b).await);
    }
    let catalog = match st.db.catalog() {
        Ok(c) => c,
        Err(e) => return err500(e),
    };
    let health_measure = html! {
        div class="measure" {
            div class="measure-figure" {
                @for (b, up) in backends.iter().zip(&health) {
                    span class=(if *up { "health-dot up" } else { "health-dot down" }) title=(b.name) {}
                }
                @if backends.is_empty() { "—" }
            }
            div class="measure-sub" { "backends" }
        }
    };
    let body = html! {
        (range_picker("/admin", r))
        (measures(&totals, &spend, Some(health_measure)))
        @for b in backends.iter().filter(|b| catalog.queues(b.id).in_use()) {
            div class="card" {
                h3 { a href="/admin/backends" { (b.name) } }
                (super::pages::queues_load(&st, b.id, &catalog))
            }
        }
        (super::pages::connections(&st, &catalog, &backends))
        (charts(&format!("/admin/api/stats?range={}", r.key), r.bucket_secs))
        (breakdown_table("Top models", &top_models, None, &costs, usage::By::Model))
        (breakdown_table("Top keys", &top_keys, Some("/admin/keys/"), &costs, usage::By::Key))
    };
    Html(layout("Dashboard", "dashboard", body).into_string()).into_response()
}

/// One key's own statistics: the same charts, narrowed to it, plus what it
/// spent per model.
pub async fn key_stats_page(
    State(st): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<i64>,
    Query(q): Query<StatsQuery>,
) -> Response {
    let key = match crate::admin::pages::key_row(&st.db, id).await {
        Ok(Some(k)) => k,
        Ok(None) => return (axum::http::StatusCode::NOT_FOUND, "no such key").into_response(),
        Err(e) => return err500(e),
    };
    let costs = match Costs::load(&st.db).await {
        Ok(c) => c,
        Err(e) => return err500(e),
    };
    let r = q.range();
    let filter = usage::Filter { key_id: Some(id), model: None };
    let (totals, spend) = match usage::totals(&st.db, r, &filter, &costs).await {
        Ok(t) => t,
        Err(e) => return err500(e),
    };
    let per_model = usage::breakdown(&st.db, r, &filter, usage::By::Model, 0, &costs).await.unwrap_or_default();
    let (all_time, _) = usage::totals(&st.db, usage::range(Some("all")), &filter, &costs).await.unwrap_or_default();
    let models = match crate::registry::list_models(&st.db).await {
        Ok(m) => m,
        Err(e) => return err500(e),
    };
    let granted = match crate::keys::model_ids(&st.db, id).await {
        Ok(g) => g,
        Err(e) => return err500(e),
    };

    let body = html! {
        div class="row page-head" {
            h2 { (key.name) }
            span class="badge mono" { (crate::keys::display_prefix(&key.key_prefix)) }
            @if key.revoked_at.is_some() { span class="badge badge-danger" { "revoked" } }
            @else { span class="badge badge-success" { "active" } }
            a class="btn btn-sm" href=(format!("/admin/logs?key={id}")) { "Requests" }
            a class="btn btn-sm" href="/admin/keys" { "All keys" }
        }
        p class="hint" {
            "Created " (crate::admin::pages::fmt_ts(key.created_at)) " · "
            @if let Some(e) = key.expires_at { "expires " (crate::admin::pages::fmt_ts(e)) }
            @else { "never expires" }
            " · all time: " (usage::fmt_count(all_time.total_tokens())) " tokens over "
            (usage::fmt_count(all_time.requests)) " requests"
        }
        (crate::admin::pages::key_models_card(&key, &models, &granted, None))
        (range_picker(&format!("/admin/keys/{id}"), r))
        (measures(&totals, &spend, None))
        (charts(&format!("/admin/api/stats?range={}&key_id={id}", r.key), r.bucket_secs))
        (breakdown_table("Per model", &per_model, None, &costs, usage::By::Model))
    };
    Html(layout(&format!("Key · {}", key.name), "keys", body).into_string()).into_response()
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

pub async fn settings_page(State(st): State<AppState>) -> Response {
    let retention_days = get_setting(&st.db, "retention_max_age_secs")
        .await
        .ok()
        .flatten()
        .and_then(|v| v.parse::<i64>().ok())
        .map(|s| s / 86_400);
    let retention_usage_days = get_setting(&st.db, "retention_usage_max_age_secs")
        .await
        .ok()
        .flatten()
        .and_then(|v| v.parse::<i64>().ok())
        .map(|s| s / 86_400);
    let retention_gb = get_setting(&st.db, "retention_max_db_bytes")
        .await
        .ok()
        .flatten()
        .and_then(|v| v.parse::<f64>().ok())
        .map(|b| b / 1e9);
    let (rp_id, rp_origin) = (
        get_setting(&st.db, "rp_id").await.ok().flatten().unwrap_or_default(),
        get_setting(&st.db, "rp_origin").await.ok().flatten().unwrap_or_default(),
    );
    let used_bytes = st.db.call(|c| crate::logstore::used_bytes(c)).await.unwrap_or(0);
    let passkeys: Vec<(i64, i64)> = st
        .db
        .call(|c| {
            let mut stmt = c.prepare("SELECT id, created_at FROM webauthn_credentials ORDER BY id")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .unwrap_or_default();

    let rates = match cost::rates(&st.db).await {
        Ok(r) => r,
        Err(e) => return err500(e),
    };

    let body = html! {
        div class="card" {
            h2 { "Inference cost" }
            p class="hint" {
                "Electricity only: the GPU counts at full rated power while a request runs. "
                "Changing these values also applies to earlier requests. For a backend that is paid by token or "
                "by a flat fee, set the cost type on the " a href="/admin/backends" { "Backends" } " page." }
            form method="post" action="/admin/settings/cost" {
                label for="gpu-watts" { "GPU power (watts, empty = " (cost::DEFAULT_WATTS) ")" }
                input id="gpu-watts" type="text" inputmode="decimal" name="gpu_watts" value=(rates.watts);
                label for="price-kwh" { "Electricity price per kWh (empty = " (cost::DEFAULT_PRICE_KWH) ")" }
                input id="price-kwh" type="text" inputmode="decimal" name="electricity_price_kwh" value=(rates.price_kwh);
                button type="submit" class="primary" { "Save rates" }
            }
        }
        div class="card" {
            h2 { "Retention" }
            p class="hint" { "Data stored: " (format!("{:.2} GB", used_bytes as f64 / 1e9))
                ". Full request/response payloads are logged for every request; pruning runs hourly." }
            form method="post" action="/admin/settings/retention" {
                label { "Delete logs older than (days, empty = keep forever)" }
                input type="number" name="max_age_days" min="1"
                    value=(retention_days.map(|d| d.to_string()).unwrap_or_default());
                label { "Keep stored data under (GB, empty = unlimited)" }
                input type="number" step="0.1" name="max_db_gb" min="0.1"
                    value=(retention_gb.map(|g| format!("{g:.1}")).unwrap_or_default());
                label { "Delete usage statistics older than (days, empty = keep forever)" }
                input type="number" name="usage_max_age_days" min="1"
                    value=(retention_usage_days.map(|d| d.to_string()).unwrap_or_default());
                p class="hint" {
                    "Statistics are the hourly rollup behind the dashboard and the key pages — "
                    "a few dozen bytes per key, model and hour. Keeping them long outlives the "
                    "payload retention above and costs almost nothing." }
                button type="submit" class="primary" { "Save retention" }
            }
        }
        div class="card" {
            h2 { "Export logs" }
            form method="get" action="/admin/export" {
                label { "Format" }
                select name="format" {
                    option value="native" { "Native JSONL (lossless)" }
                    option value="otel" { "OpenTelemetry GenAI JSONL (OTLP/JSON)" }
                }
                label { "From (optional)" }
                input type="date" name="from";
                label { "To (optional)" }
                input type="date" name="to";
                button type="submit" class="primary" { "Download" }
            }
        }
        div class="card" {
            h2 { "Passkeys (FIDO2 second factor)" }
            @if passkeys.is_empty() {
                p class="hint" { "No passkeys enrolled — login uses password only. Enroll one to enable 2FA." }
            }
            table class="grid" {
                tbody { @for (id, created) in &passkeys {
                    tr {
                        td { "Passkey #" (id) }
                        td class="muted" { "enrolled " (super::pages::fmt_ts(*created)) }
                        td { (passkey_remove_dialog(*id)) }
                    }
                } }
            }
            // Wired by webauthn.js on load — no inline handler, so the page
            // needs no script-src exception. `data-passkey-error` is where a
            // failure is shown; success reloads the list.
            button class="primary" data-passkey-enroll data-passkey-reload { "Enroll new passkey" }
            p class="err" data-passkey-error {}
            script src="/admin/assets/webauthn.js" defer {}
        }
        div class="card" {
            h2 { "WebAuthn relying party" }
            p class="hint" { "Must match the domain the admin GUI is served on. Changing it invalidates enrolled passkeys." }
            form method="post" action="/admin/settings/rp" {
                label { "RP ID (domain)" }
                input type="text" name="rp_id" value=(rp_id) placeholder="admin.example.com";
                label { "Origin" }
                input type="text" name="rp_origin" value=(rp_origin) placeholder="https://admin.example.com";
                button type="submit" { "Save" }
            }
        }
        div class="card" {
            h2 { "Change admin password" }
            form method="post" action="/admin/settings/password" {
                label { "Current password" }
                input type="password" name="current" required;
                label { "New password (min 12 characters)" }
                input type="password" name="new" required minlength="12";
                button type="submit" class="primary" { "Change password" }
            }
        }
    };
    Html(layout("Settings", "settings", body).into_string()).into_response()
}

#[derive(Deserialize)]
pub struct CostForm {
    gpu_watts: String,
    electricity_price_kwh: String,
}

pub async fn save_cost(State(st): State<AppState>, Form(f): Form<CostForm>) -> Response {
    let read = |s: &str, default: f64| match s.trim() {
        "" => Some(default),
        s => cost::parse_number(s).filter(|v| *v > 0.0),
    };
    let (Some(watts), Some(price_kwh)) =
        (read(&f.gpu_watts, cost::DEFAULT_WATTS), read(&f.electricity_price_kwh, cost::DEFAULT_PRICE_KWH))
    else {
        return (axum::http::StatusCode::BAD_REQUEST, "GPU power and electricity price must be numbers above zero")
            .into_response();
    };
    match cost::save_rates(&st.db, cost::Rates { watts, price_kwh }).await {
        Ok(()) => Redirect::to("/admin/settings").into_response(),
        Err(e) => err500(e),
    }
}

#[derive(Deserialize)]
pub struct RetentionForm {
    max_age_days: Option<String>,
    max_db_gb: Option<String>,
    usage_max_age_days: Option<String>,
}

pub async fn save_retention(State(st): State<AppState>, Form(f): Form<RetentionForm>) -> Response {
    let age = f.max_age_days.as_deref().unwrap_or("").trim().parse::<i64>().ok();
    let usage_age = f.usage_max_age_days.as_deref().unwrap_or("").trim().parse::<i64>().ok();
    let gb = f.max_db_gb.as_deref().unwrap_or("").trim().parse::<f64>().ok();
    let res: Result<()> = async {
        match age {
            Some(d) if d > 0 => set_setting(&st.db, "retention_max_age_secs", &(d * 86_400).to_string()).await?,
            _ => clear_setting(&st.db, "retention_max_age_secs").await?,
        }
        match usage_age {
            Some(d) if d > 0 => set_setting(&st.db, "retention_usage_max_age_secs", &(d * 86_400).to_string()).await?,
            _ => clear_setting(&st.db, "retention_usage_max_age_secs").await?,
        }
        match gb {
            Some(g) if g > 0.0 => {
                set_setting(&st.db, "retention_max_db_bytes", &((g * 1e9) as i64).to_string()).await?
            }
            _ => clear_setting(&st.db, "retention_max_db_bytes").await?,
        }
        Ok(())
    }
    .await;
    match res {
        Ok(()) => Redirect::to("/admin/settings").into_response(),
        Err(e) => err500(e),
    }
}

async fn clear_setting(db: &Db, key: &str) -> Result<()> {
    let key = key.to_string();
    db.call(move |c| {
        c.execute("DELETE FROM settings WHERE key = ?1", [key])?;
        Ok(())
    })
    .await
}

#[derive(Deserialize)]
pub struct RpForm {
    rp_id: String,
    rp_origin: String,
}

pub async fn save_rp(State(st): State<AppState>, Form(f): Form<RpForm>) -> Response {
    let res: Result<()> = async {
        set_setting(&st.db, "rp_id", f.rp_id.trim()).await?;
        set_setting(&st.db, "rp_origin", f.rp_origin.trim()).await?;
        Ok(())
    }
    .await;
    match res {
        Ok(()) => Redirect::to("/admin/settings").into_response(),
        Err(e) => err500(e),
    }
}

#[derive(Deserialize)]
pub struct PasswordForm {
    current: String,
    new: String,
}

pub async fn change_password(State(st): State<AppState>, Form(f): Form<PasswordForm>) -> Response {
    if f.new.len() < 12 {
        return (axum::http::StatusCode::BAD_REQUEST, "password must be at least 12 characters").into_response();
    }
    let stored: Option<String> = st
        .db
        .call(|c| Ok(c.query_row("SELECT password_hash FROM admin_credentials WHERE id = 1", [], |r| r.get(0)).ok()))
        .await
        .ok()
        .flatten();
    let Some(hash) = stored else {
        return (axum::http::StatusCode::CONFLICT, "no admin account").into_response();
    };
    if !super::auth::verify_password(&f.current, &hash) {
        return (axum::http::StatusCode::FORBIDDEN, "current password is wrong").into_response();
    }
    let new_hash = match super::auth::hash_password(&f.new) {
        Ok(h) => h,
        Err(e) => return err500(e),
    };
    let res = st
        .db
        .call(move |c| {
            c.execute("UPDATE admin_credentials SET password_hash = ?1 WHERE id = 1", [new_hash])?;
            Ok(())
        })
        .await;
    match res {
        Ok(()) => Redirect::to("/admin/settings").into_response(),
        Err(e) => err500(e),
    }
}

/// The name a passkey is shown under, and the text typed to remove it.
fn passkey_name(id: i64) -> String {
    format!("Passkey #{id}")
}

/// Removing a passkey cannot be undone, so the button opens a dialog whose
/// remove button enables only once the passkey's name is typed (manifest
/// INT-02). `app.js` wires the dialog; `delete_passkey` checks the name again.
fn passkey_remove_dialog(id: i64) -> Markup {
    let name = passkey_name(id);
    let dialog = format!("passkey-remove-{id}");
    html! {
        button type="button" class="danger" data-oc-dialog-open=(dialog) { "Remove" }
        dialog id=(dialog) class="oc-dialog" aria-labelledby=(format!("{dialog}-title")) {
            form class="oc-dialog__body" method="post" action=(format!("/admin/settings/passkeys/{id}/delete"))
                data-oc-confirm-name=(name) {
                h2 class="oc-dialog__title" id=(format!("{dialog}-title")) { "Remove " (name) }
                p { "Signing in with this passkey stops working at once. This cannot be undone." }
                label for=(format!("{dialog}-name")) { "Type " (name) " to confirm" }
                input id=(format!("{dialog}-name")) name="name" autocomplete="off" autocapitalize="off"
                    spellcheck="false" required;
                div class="oc-dialog__actions" {
                    button type="button" data-oc-dialog-close { "Cancel" }
                    button type="submit" class="danger" disabled { "Remove " (name) }
                }
            }
        }
    }
}

#[derive(Deserialize)]
pub struct PasskeyDelete {
    name: Option<String>,
}

pub async fn delete_passkey(
    State(st): State<AppState>,
    axum::extract::Path(id): axum::extract::Path<i64>,
    Form(form): Form<PasskeyDelete>,
) -> Response {
    if form.name.as_deref() != Some(passkey_name(id).as_str()) {
        return (axum::http::StatusCode::BAD_REQUEST, "Type the passkey's name exactly to remove it.").into_response();
    }
    let res = st
        .db
        .call(move |c| {
            c.execute("DELETE FROM webauthn_credentials WHERE id = ?1", [id])?;
            Ok(())
        })
        .await;
    match res {
        Ok(()) => Redirect::to("/admin/settings").into_response(),
        Err(e) => err500(e),
    }
}

// ---------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct ExportQuery {
    format: Option<String>,
    from: Option<String>,
    to: Option<String>,
    #[serde(default, deserialize_with = "usage::empty_as_none")]
    key: Option<i64>,
    model: Option<String>,
}

fn parse_date(s: &Option<String>, end_of_day: bool) -> Option<i64> {
    let s = s.as_deref()?.trim();
    if s.is_empty() {
        return None;
    }
    let date = time::Date::parse(s, &time::macros::format_description!("[year]-[month]-[day]")).ok()?;
    let t = if end_of_day { date.with_hms(23, 59, 59).ok()? } else { date.midnight() };
    Some(t.assume_utc().unix_timestamp())
}

pub async fn export(State(st): State<AppState>, Query(q): Query<ExportQuery>) -> Response {
    let filter = crate::export::Filter {
        from: parse_date(&q.from, false),
        to: parse_date(&q.to, true),
        key_id: q.key,
        model: q.model.clone().filter(|m| !m.is_empty()),
    };
    let format = q.format.as_deref().unwrap_or("native");
    let result = match format {
        "otel" => crate::export::otel_jsonl(&st.db, &filter).await,
        _ => crate::export::native_jsonl(&st.db, &filter).await,
    };
    match result {
        Ok(data) => (
            [
                (header::CONTENT_TYPE, "application/x-ndjson".to_string()),
                (header::CONTENT_DISPOSITION, format!("attachment; filename=\"inginx-export-{format}.jsonl\"")),
            ],
            data,
        )
            .into_response(),
        Err(e) => err500(e),
    }
}
