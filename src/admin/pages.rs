use crate::catalog::Catalog;
use crate::cost::{self, Costs, Pricing, TokenPrices};
use crate::db::Db;
use crate::proxy::AppState;
use crate::queue::{BackendQueues, QueueId, QueueLoad, Reason, COLOURS};
use crate::registry::Api;
use anyhow::Result;
use axum::response::sse::{Event, Sse};
use axum::{
    extract::{Path, Request, State},
    http::{header, HeaderValue, StatusCode},
    middleware::Next,
    response::{Html, IntoResponse, Response},
};
use futures_util::stream::{self, StreamExt};
use maud::{html, Html as Markup, DOCTYPE};
use std::collections::BTreeSet;
use std::time::Duration;

/// One Content-Security-Policy for the whole admin. It is strict because it
/// can be: every script and style is a served, same-origin file, so nothing
/// here needs an inline allowance or a nonce. `script-src 'self'` is the load-
/// bearing line — an injected `<script>` or `onclick` simply does not run —
/// and it is only honest because the pages carry no inline script (the theme
/// boot, the charts and the passkey buttons were all moved out to files for
/// exactly this). `frame-ancestors 'none'` is the clickjacking defense;
/// `object-src`/`base-uri 'none'` close two old injection side doors;
/// `form-action 'self'` keeps a form from being retargeted off-origin.
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; \
img-src 'self'; font-src 'self'; connect-src 'self'; object-src 'none'; \
base-uri 'none'; frame-ancestors 'none'; form-action 'self'";

/// Response-header hardening for every admin response. These are cheap, they
/// never depend on the request, and forgetting one on a single route is
/// exactly how these gaps happen — so they go on as a layer over the whole
/// admin router rather than per handler.
pub async fn security_headers(req: Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    let set = |h: &mut axum::http::HeaderMap, k: header::HeaderName, v: &'static str| {
        h.insert(k, HeaderValue::from_static(v));
    };
    set(h, header::CONTENT_SECURITY_POLICY, CSP);
    set(h, header::X_FRAME_OPTIONS, "DENY");
    set(h, header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set(h, header::REFERRER_POLICY, "no-referrer");
    h.insert(header::HeaderName::from_static("cross-origin-opener-policy"), HeaderValue::from_static("same-origin"));
    // Only pages get `no-store`; the static assets set their own long
    // `max-age` and must keep it, so an existing Cache-Control is left alone.
    if !h.contains_key(header::CACHE_CONTROL) {
        set(h, header::CACHE_CONTROL, "no-store");
    }
    resp
}

/// The inginx mark, inlined rather than `<img src="/admin/assets/logo.svg">`
/// so it inherits the page's colour: an `<img>` is its own document and sees
/// neither `currentColor` nor the theme override. Same geometry as
/// assets/logo.svg — edit both. Decorative; the link around it carries the
/// label.
pub fn mark() -> Markup {
    html! {
        svg class="mark" viewBox="0 0 64 64" fill="none" aria-hidden="true" focusable="false" {
            g stroke="currentColor" stroke-width="2" stroke-linecap="round" {
                path d="M12 16 L32 32 M12 32 L32 32 M12 48 L32 32 M32 32 L52 18 M32 32 L52 46" {}
            }
            g fill="currentColor" opacity="0.35" {
                circle cx="12" cy="16" r="2.5" {}
                circle cx="12" cy="32" r="2.5" {}
                circle cx="12" cy="48" r="2.5" {}
            }
            g fill="currentColor" {
                circle cx="52" cy="18" r="3.5" {}
                circle cx="52" cy="46" r="3.5" {}
                circle cx="32" cy="32" r="6" {}
            }
        }
    }
}

/// The `<head>` every page shares: the pre-paint theme boot, the stylesheet,
/// the fonts' colours for an installed window, and nothing a page has to
/// remember.
pub fn head(title: &str) -> Markup {
    html! {
        head {
            meta charset="utf-8";
            meta name="viewport" content="width=device-width, initial-scale=1";
            // Blocking and same-origin, ahead of the stylesheet, so a stored
            // theme is applied before the first paint. A served file rather
            // than an inline script, so the Content-Security-Policy can forbid
            // inline script entirely — see `security_headers`.
            script src="/admin/assets/boot.js" {}
            title { (title) " · inginx" }
            // The tab bar follows the system, not the page's own theme switch.
            link rel="icon" href="/admin/assets/logo.svg" type="image/svg+xml" media="(prefers-color-scheme: light)";
            link rel="icon" href="/admin/assets/logo-dark.svg" type="image/svg+xml" media="(prefers-color-scheme: dark)";
            meta name="theme-color" content="#f8f6f1" media="(prefers-color-scheme: light)";
            meta name="theme-color" content="#0e1015" media="(prefers-color-scheme: dark)";
            link rel="stylesheet" href="/admin/assets/00-tokens.css";
            link rel="stylesheet" href=(own_asset("app.css"));
            script src=(own_asset("app.js")) defer {}
        }
    }
}

/// Assets are cached for a day. The version in the URL makes an update load
/// its own scripts and styles at once.
pub fn own_asset(file: &str) -> String {
    format!("/admin/assets/{file}?v={}", env!("CARGO_PKG_VERSION"))
}

pub fn layout(title: &str, active: &str, body: Markup) -> Markup {
    let nav = [
        ("/admin", "Dashboard", "dashboard"),
        ("/admin/keys", "API Keys", "keys"),
        ("/admin/backends", "Backends", "backends"),
        ("/admin/routes", "Routes", "routes"),
        ("/admin/logs", "Logs", "logs"),
        ("/admin/tools", "Tools", "tools"),
        ("/admin/settings", "Settings", "settings"),
    ];
    // Prose or a grid: Settings is forms and sentences and takes a reading
    // measure; everything else is a table and is as wide as its columns need.
    // Decided here from the page's own key rather than passed in by every
    // caller, because a page that knows its name already knows which it is.
    let regions = if active == "settings" { "regions regions-focus" } else { "regions regions-table" };
    html! {
        (DOCTYPE)
        html lang="en" {
            (head(title))
            body {
                // Chrome, not content. Outside `.shell` so the rule under the
                // row spans the window rather than stopping at the measure the
                // page below happens to use.
                header class="topbar" {
                    nav class="top" {
                        a href="/admin" class="brand" aria-label="inginx" {
                            (mark())
                            span { "inginx" }
                        }
                        @for (href, label, key) in nav {
                            a href=(href) aria-current=[(key == active).then_some("page")] { (label) }
                        }
                        span class="spacer" {}
                        button class="ghost btn-sm" type="button" data-theme-toggle
                            aria-label="Switch between dark and light" {
                            span data-theme-label { "Theme" }
                        }
                        form method="post" action="/admin/logout" class="inline" {
                            button class="ghost btn-sm" type="submit" { "Sign out" }
                        }
                    }
                }
                div class="shell" {
                    div class=(regions) {
                        div { h1 { (title) } }
                        (body)
                    }
                }
                script src="/admin/assets/htmx.min.js" {}
            }
        }
    }
}

/// `logo.svg` in the dark theme's text colour. As an icon it has no page to
/// take `currentColor` from and would be black.
static LOGO_DARK: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| include_str!("../../assets/logo.svg").replace("currentColor", "#e2e4ec"));

pub async fn assets(Path(file): Path<String>) -> Response {
    let (bytes, ctype): (&'static [u8], &str) = match file.as_str() {
        "00-tokens.css" => (include_bytes!("../../assets/00-tokens.css"), "text/css"),
        "app.css" => (include_bytes!("../../assets/app.css"), "text/css"),
        "app.js" => (include_bytes!("../../assets/app.js"), "text/javascript"),
        "boot.js" => (include_bytes!("../../assets/boot.js"), "text/javascript"),
        "dashboard.js" => (include_bytes!("../../assets/dashboard.js"), "text/javascript"),
        "logo-dark.svg" => (LOGO_DARK.as_bytes(), "image/svg+xml"),
        "logo.svg" => (include_bytes!("../../assets/logo.svg"), "image/svg+xml"),
        "inter-400.woff2" => (include_bytes!("../../assets/fonts/inter-400.woff2"), "font/woff2"),
        "inter-500.woff2" => (include_bytes!("../../assets/fonts/inter-500.woff2"), "font/woff2"),
        "inter-600.woff2" => (include_bytes!("../../assets/fonts/inter-600.woff2"), "font/woff2"),
        "jetbrains-mono-400.woff2" => (include_bytes!("../../assets/fonts/jetbrains-mono-400.woff2"), "font/woff2"),
        "htmx.min.js" => (include_bytes!("../../assets/vendor/htmx.min.js"), "text/javascript"),
        "webauthn.js" => (include_bytes!("../../assets/webauthn.js"), "text/javascript"),
        "uplot.iife.min.js" => (include_bytes!("../../assets/vendor/uplot.iife.min.js"), "text/javascript"),
        "uplot.min.css" => (include_bytes!("../../assets/vendor/uplot.min.css"), "text/css"),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    ([(header::CONTENT_TYPE, ctype.to_string()), (header::CACHE_CONTROL, "max-age=86400".to_string())], bytes)
        .into_response()
}

pub struct KeyRow {
    pub id: i64,
    pub name: String,
    pub key_prefix: String,
    pub all_models: bool,
    pub created_at: i64,
    pub revoked_at: Option<i64>,
    pub expires_at: Option<i64>,
    pub n_requests: i64,
    pub n_models: i64,
    /// All-time tokens, filled from the hourly rollup by `key_rows`.
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub last_used: Option<i64>,
}

impl KeyRow {
    pub fn total_tokens(&self) -> i64 {
        self.prompt_tokens + self.completion_tokens
    }
}

/// Last use is to the second while the request log goes back that far, and to
/// the hour from the statistics after that.
const KEY_COLS: &str = "k.id, k.name, k.key_prefix, k.all_models, k.created_at, k.revoked_at,
     k.expires_at, (SELECT COUNT(*) FROM key_models km WHERE km.key_id = k.id),
     COALESCE((SELECT MAX(ts) FROM requests r WHERE r.key_id = k.id),
              (SELECT MAX(hour) FROM usage_hourly u WHERE u.key_id = k.id))";

/// How long a revoked key stays on the keys page.
const SHOW_REVOKED_SECS: i64 = 30 * 86_400;

fn key_row_from(r: &rusqlite::Row) -> rusqlite::Result<KeyRow> {
    Ok(KeyRow {
        id: r.get(0)?,
        name: r.get(1)?,
        key_prefix: r.get(2)?,
        all_models: r.get::<_, i64>(3)? != 0,
        created_at: r.get(4)?,
        revoked_at: r.get(5)?,
        expires_at: r.get(6)?,
        n_models: r.get(7)?,
        last_used: r.get(8)?,
        // Filled from the rollup afterwards; one query for every key rather
        // than a correlated subquery per column per row.
        n_requests: 0,
        prompt_tokens: 0,
        completion_tokens: 0,
    })
}

pub async fn key_rows(db: &Db) -> Result<Vec<KeyRow>> {
    let mut rows: Vec<KeyRow> = db
        .call(|c| {
            let mut stmt = c.prepare(&format!("SELECT {KEY_COLS} FROM api_keys k ORDER BY k.created_at DESC"))?;
            let rows = stmt.query_map([], key_row_from)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await?;
    let usage = super::usage::totals_by_key(db).await?;
    for row in &mut rows {
        if let Some(t) = usage.get(&row.id) {
            row.n_requests = t.requests;
            row.prompt_tokens = t.prompt_tokens;
            row.completion_tokens = t.completion_tokens;
        }
    }
    Ok(rows)
}

/// One key by id, for its statistics page.
pub async fn key_row(db: &Db, id: i64) -> Result<Option<KeyRow>> {
    let row: Option<KeyRow> = db
        .call(move |c| {
            let mut stmt = c.prepare(&format!("SELECT {KEY_COLS} FROM api_keys k WHERE k.id = ?1"))?;
            Ok(stmt.query_row([id], key_row_from).map(Some).or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                e => Err(e),
            })?)
        })
        .await?;
    let Some(mut row) = row else {
        return Ok(None);
    };
    if let Some(t) = super::usage::totals_by_key(db).await?.get(&row.id) {
        row.n_requests = t.requests;
        row.prompt_tokens = t.prompt_tokens;
        row.completion_tokens = t.completion_tokens;
    }
    Ok(Some(row))
}

pub fn fmt_ts(ts: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp(ts)
        .ok()
        .and_then(|t| t.format(&time::macros::format_description!("[year]-[month]-[day] [hour]:[minute]")).ok())
        .unwrap_or_else(|| ts.to_string())
}

/// The swap target for all key actions: an optional one-time plaintext box
/// plus the keys table, without keys revoked long ago.
pub fn keys_area(rows: &[KeyRow], new_key: Option<&str>) -> Markup {
    let cutoff = crate::db::now() - SHOW_REVOKED_SECS;
    let rows: Vec<&KeyRow> = rows.iter().filter(|k| k.revoked_at.is_none_or(|t| t > cutoff)).collect();
    html! {
        div id="keys-area" {
            @if let Some(plain) = new_key {
                div class="card" {
                    strong { "Key created — copy it now, it will not be shown again:" }
                    div class="keybox" { (plain) }
                }
            }
            div class="card" {
                table class="grid" data-sortable="keys" {
                    thead { tr {
                        th data-sort-by="text" { "Name" } th data-sort-by="text" { "Key" }
                        th data-sort-by="number" { "Models" } th data-sort-by="number" { "Created" }
                        th data-sort-by="number" { "Expires" } th data-sort-by="number" { "Last used" }
                        th class="num" data-sort-by="number" { "Requests" }
                        th class="num" data-sort-by="number" { "Prompt" }
                        th class="num" data-sort-by="number" { "Completion" }
                        th class="num" data-sort-by="number" { "Tokens" }
                        th data-sort-by="text" { "Status" } th {}
                    } }
                    tbody {
                        @if rows.is_empty() {
                            tr { td colspan="12" class="muted" { "No API keys yet." } }
                        }
                        @for k in &rows {
                            // The whole row opens that key's statistics; the
                            // delegated handler in app.js leaves clicks on the
                            // buttons alone.
                            tr class="clickable" data-href=(format!("/admin/keys/{}", k.id)) {
                                td { (k.name) }
                                td class="mono" { (crate::keys::display_prefix(&k.key_prefix)) }
                                td data-sort=(if k.all_models { i64::from(i32::MAX) } else { k.n_models }) {
                                    @if k.all_models { "all" } @else { (k.n_models) }
                                }
                                td data-sort=(k.created_at) { (fmt_ts(k.created_at)) }
                                td data-sort=[k.expires_at] { @if let Some(e) = k.expires_at { (fmt_ts(e)) } @else { "—" } }
                                td data-sort=[k.last_used] { @if let Some(t) = k.last_used { (fmt_ts(t)) } @else { "never" } }
                                td class="num" data-sort=(k.n_requests) { (super::usage::fmt_count(k.n_requests)) }
                                td class="num" data-sort=(k.prompt_tokens) { (super::usage::fmt_count(k.prompt_tokens)) }
                                td class="num" data-sort=(k.completion_tokens) { (super::usage::fmt_count(k.completion_tokens)) }
                                td class="num" data-sort=(k.total_tokens()) { strong { (super::usage::fmt_count(k.total_tokens())) } }
                                td {
                                    @if k.revoked_at.is_some() { span class="badge badge-danger" { "revoked" } }
                                    @else { span class="badge badge-success" { "active" } }
                                }
                                td {
                                    @if k.revoked_at.is_none() {
                                        button class="danger"
                                            hx-post=(format!("/admin/keys/{}/revoke", k.id))
                                            hx-target="#keys-area" hx-swap="outerHTML"
                                            hx-confirm=(format!("Revoke key '{}'?", k.name)) { "Revoke" }
                                        " "
                                        button
                                            hx-post=(format!("/admin/keys/{}/rotate", k.id))
                                            hx-target="#keys-area" hx-swap="outerHTML"
                                            hx-confirm=(format!("Rotate key '{}'? The old key stops working immediately.", k.name)) { "Rotate" }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The checkbox list of models shared by the create form and a key's model
/// access card.
///
/// A native `<select multiple>` asked the operator to ctrl-click inside a
/// five-row window; with a couple of dozen models that is a guessing game.
/// Checkboxes say what is selected without being clicked, and the filter box
/// makes a long list usable. While "All models" is checked the list is inert —
/// that is a CSS `:has()` rule rather than a JS toggle, so the form still
/// behaves correctly if app.js never loads.
///
/// `filter_id` keeps the two instances' label/input pairs distinct, since both
/// can be on the page at once.
fn model_picker(models: &[crate::registry::Model], selected: &[i64], filter_id: &str) -> Markup {
    let n = selected.len();
    html! {
        div class="model-picker" data-model-picker {
            label for=(filter_id) { "Or select specific models" }
            input type="search" id=(filter_id) placeholder="Filter models…"
                autocomplete="off" data-model-filter;
            div class="model-picker__list" {
                @for m in models {
                    label class="model-option" data-model-name=(m.alias) {
                        input type="checkbox" name="model_ids" value=(m.id)
                            checked[selected.contains(&m.id)];
                        span { (m.alias) }
                    }
                }
                @if models.is_empty() {
                    p class="hint" { "No models yet — add a backend and import its models first." }
                }
            }
            div class="model-picker__foot" {
                span class="muted" data-model-count { (n) " selected" }
                button type="button" class="ghost btn-sm" data-model-clear { "Clear" }
            }
        }
    }
}

/// The swap target for editing one key's model scope. A key's grants outlive
/// the moment it was issued — the models an app needs change — so the same
/// picker used at creation is offered here, without rotating the key.
pub fn key_models_card(
    key: &KeyRow,
    models: &[crate::registry::Model],
    granted: &[i64],
    notice: Option<&str>,
) -> Markup {
    html! {
        div id="key-models" class="card" {
            h2 { "Model access" }
            @if let Some(n) = notice {
                p class="hint" { (n) }
            }
            @if key.revoked_at.is_some() {
                // Nothing this key is allowed to reach matters any more; an
                // editable form would only invite pointless saves.
                p class="hint" { "This key is revoked." }
                p {
                    @if key.all_models { "Had access to all models." }
                    @else if granted.is_empty() { "Had access to no models." }
                    @else {
                        "Had access to: "
                        (models.iter().filter(|m| granted.contains(&m.id))
                            .map(|m| m.alias.as_str()).collect::<Vec<_>>().join(", "))
                    }
                }
            } @else {
                form hx-post=(format!("/admin/keys/{}/models", key.id))
                    hx-target="#key-models" hx-swap="outerHTML" {
                    label {
                        input type="checkbox" name="all_models" checked[key.all_models] data-all-models;
                        " All models"
                    }
                    (model_picker(models, granted, "key-model-filter"))
                    button type="submit" class="primary" { "Save access" }
                }
            }
        }
    }
}

pub async fn keys_page(State(st): State<AppState>) -> Response {
    let rows = match key_rows(&st.db).await {
        Ok(r) => r,
        Err(e) => return err500(e),
    };
    let models = match crate::registry::list_models(&st.db).await {
        Ok(m) => m,
        Err(e) => return err500(e),
    };
    let body = html! {
        div class="card" {
            h2 { "Create key" }
            form hx-post="/admin/keys" hx-target="#keys-area" hx-swap="outerHTML" {
                label { "Name" }
                input type="text" name="name" required placeholder="my-app";
                label { input type="checkbox" name="all_models" checked data-all-models; " All models" }
                (model_picker(&models, &[], "model-filter"))
                label { "Expires after (days, empty = never)" }
                input type="number" name="expires_days" min="1" placeholder="never";
                button type="submit" class="primary" { "Create key" }
            }
        }
        (keys_area(&rows, None))
    };
    Html(layout("API Keys", "keys", body).into_string()).into_response()
}

// ---------------------------------------------------------------------------
// Backends
// ---------------------------------------------------------------------------

/// Pings `{base_url}/models` with a short timeout; used for the health dot.
pub async fn backend_up(http: &reqwest::Client, b: &crate::registry::Backend) -> bool {
    let req = b.list_models(http).timeout(std::time::Duration::from_millis(1500));
    matches!(req.send().await, Ok(r) if r.status().is_success())
}

/// "just now", "5 min ago", "3 h ago" or "2 days ago".
fn ago(ts: i64) -> String {
    match (crate::db::now() - ts).max(0) {
        s if s < 60 => "just now".into(),
        s if s < 3600 => format!("{} min ago", s / 60),
        s if s < 86_400 => format!("{} h ago", s / 3600),
        s => format!("{} days ago", s / 86_400),
    }
}

/// `850 ms`, `12 s` or `3 min 5 s`.
fn fmt_wait(d: Duration) -> String {
    match d.as_secs() {
        0 => format!("{} ms", d.as_millis()),
        s if s < 60 => format!("{s} s"),
        s => format!("{} min {} s", s / 60, s % 60),
    }
}

fn route_name(route: &str) -> &str {
    if route.is_empty() {
        "no model"
    } else {
        route
    }
}

/// Requests drawn one by one in a queue's bar; the rest are a number.
const BLOCKS: usize = 40;

/// The CSS class for a route's colour.
fn route_colour(load: &QueueLoad, route: &str) -> &'static str {
    const CLASSES: [&str; COLOURS] = ["q-1", "q-2", "q-3", "q-4", "q-5", "q-6", "q-7", "q-8"];
    load.colours.get(route).map_or("", |i| CLASSES[*i])
}

/// A queue as a row of blocks, one per request: the slots, then who waits, in
/// the order they are expected to run.
fn queue_bar(load: &QueueLoad, limit: usize, key: impl Fn(i64) -> String) -> Markup {
    let waiting: usize = load.waiting.iter().map(|g| g.count).sum();
    let free = limit.min(BLOCKS).saturating_sub(load.running.len());
    let blocks = load.waiting.iter().flat_map(|g| std::iter::repeat_n(g, g.count)).take(BLOCKS);
    html! {
        div class="queue-bar" role="img" aria-label=(format!("{} running, {waiting} waiting", load.running.len())) {
            div class="queue-slots" {
                @for r in load.running.iter().take(BLOCKS) {
                    span class=(format!("queue-block running {}", route_colour(load, &r.route)))
                        title=(format!("{} · {} · running", route_name(&r.route), key(r.key_id))) {}
                }
                @for _ in 0..free {
                    @match &load.held {
                        Some((route, _)) => span class=(format!("queue-block held {}", route_colour(load, route)))
                            title=(format!("Held for {}", route_name(route))) {},
                        None => span class="queue-block" title="Free slot" {},
                    }
                }
            }
            @if waiting > 0 {
                div class="queue-line" {
                    @for g in blocks {
                        span class=(format!("queue-block waiting {}", route_colour(load, &g.route)))
                            title=(format!("{} · {} · waiting{}", route_name(&g.route), key(g.key_id),
                                if g.priority { ", priority" } else { "" })) {}
                    }
                    @if waiting > BLOCKS { span class="queue-more" { "+" (waiting - BLOCKS) } }
                }
            }
        }
    }
}

/// A duration that app.js keeps counting.
fn timer(d: Duration, down: bool) -> Markup {
    html! { span data-timer=(d.as_millis()) data-timer-down[down] { (fmt_wait(d)) } }
}

/// What a backend's queues are doing. app.js fetches it again when `live`
/// reports a change. Empty for a backend without a queue.
pub(crate) fn queues_load(st: &AppState, backend_id: i64, catalog: &Catalog) -> Markup {
    let queues = catalog.queues(backend_id);
    if !queues.in_use() {
        return html! {};
    }
    let key = |id: i64| catalog.key_name(id).unwrap_or("revoked key").to_string();
    html! {
        div data-queues hx-get=(format!("/admin/backends/{backend_id}/queues"))
            hx-trigger="poll" hx-target="this" hx-swap="outerHTML" hx-request=r#"{"timeout":10000}"# {
            @for (queue_id, name, rules) in queues.all().filter(|q| q.2.max_concurrent.is_some()) {
                @let load = st.queues.load(QueueId { backend_id, queue_id });
                p class="hint" {
                    @if !queues.side.is_empty() { strong { (name.unwrap_or("Main queue")) } " · " }
                    "Running " (load.running.len()) " of " (rules.max_concurrent.unwrap_or_default())
                    " · Waiting " (load.waiting.iter().map(|g| g.count).sum::<usize>())
                    @if let Some((route, _)) = &load.held {
                        " · Held for the next request to " span class="mono" { (route_name(route)) }
                    }
                    @if let Some((route, left)) = &load.next_switch {
                        " · Next switch to " span class="mono" { (route_name(route)) }
                        @if left.is_zero() { " when the running request ends" }
                        @else { " in " (timer(*left, true)) " at the latest" }
                    }
                }
                (queue_bar(&load, rules.max_concurrent.unwrap_or_default() as usize, key))
                @if !load.running.is_empty() || !load.waiting.is_empty() {
                    table class="grid" {
                        thead { tr { th { "Route" } th { "Key" } th { "State" } th class="num" { "For" } } }
                        tbody {
                            @for r in &load.running {
                                tr {
                                    td class="mono" {
                                        span class=(format!("queue-swatch running {}", route_colour(&load, &r.route))) {}
                                        (route_name(&r.route))
                                    }
                                    td { (key(r.key_id)) }
                                    td { "running" }
                                    td class="num" { (timer(r.elapsed, false)) }
                                }
                            }
                            @for g in &load.waiting {
                                tr {
                                    td class="mono" {
                                        span class=(format!("queue-swatch waiting {}", route_colour(&load, &g.route))) {}
                                        (route_name(&g.route))
                                    }
                                    td { (key(g.key_id)) }
                                    td { (g.count) " waiting" @if g.priority { ", priority" } }
                                    td class="num" { (timer(g.longest, false)) }
                                }
                            }
                        }
                    }
                }
                @if !load.switches.is_empty() {
                    details class="advanced" data-keep-open=(format!("switches-{backend_id}-{queue_id}")) {
                        summary {
                            (load.switch_count) @if load.switch_count == 1 { " switch" } @else { " switches" }
                            " since inginx started"
                        }
                        table class="grid" {
                            thead { tr { th { "Time (UTC)" } th { "From" } th { "To" } th { "Reason" } } }
                            tbody {
                                @for s in &load.switches {
                                    tr {
                                        td { (fmt_ts(s.at)) }
                                        td class="mono" { (route_name(&s.from)) }
                                        td class="mono" { (route_name(&s.to)) }
                                        td {
                                            @match s.reason {
                                                Reason::Series | Reason::Empty => "no request left",
                                                Reason::Timeout => "timeout",
                                                Reason::KeyTurn => "another key's turn",
                                                Reason::Priority => "priority",
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

pub async fn queues_part(State(st): State<AppState>, Path(id): Path<i64>) -> Response {
    match st.db.catalog() {
        Ok(cat) => Html(queues_load(&st, id, &cat).into_string()).into_response(),
        Err(e) => err500(e),
    }
}

/// An event whenever a queue changed, and every ten seconds as a sign of life.
/// The events say only that; the page fetches what it shows.
pub async fn live(State(st): State<AppState>) -> Response {
    let event = || Ok::<_, std::convert::Infallible>(Event::default().event("queues").data("changed"));
    let first = stream::once(async move { event() });
    let changes = stream::unfold(st.queues.changes(), move |mut changes| async move {
        changes.next(Duration::from_secs(10)).await.map(|()| (event(), changes))
    });
    // nginx buffers a response unless told otherwise.
    ([("x-accel-buffering", "no")], Sse::new(first.chain(changes))).into_response()
}

/// The open WebSocket connections. app.js polls it while the tab is visible,
/// so the element is there even when there are none.
pub(crate) fn connections(st: &AppState, catalog: &Catalog, backends: &[crate::registry::Backend]) -> Markup {
    let backend = |id| backends.iter().find(|b| b.id == id).map_or("—", |b| b.name.as_str());
    let open = st.tunnels.open();
    html! {
        div data-poll hx-get="/admin/connections" hx-trigger="poll" hx-target="this" hx-swap="outerHTML"
            hx-request=r#"{"timeout":10000}"# {
            @if !open.is_empty() {
                p class="hint" { (open.len()) @if open.len() == 1 { " open connection" } @else { " open connections" } }
                table class="grid" {
                    thead { tr {
                        th { "Model" } th { "Path" } th { "Key" } th { "Backend" }
                        th class="num" { "Open for" } th class="num" { "Last traffic" }
                        th class="num" { "To backend" } th class="num" { "To client" }
                    } }
                    tbody {
                        @for c in &open {
                            tr {
                                td class="mono" { (c.model.as_deref().unwrap_or("no model")) }
                                td class="mono" { (c.endpoint) }
                                td { (catalog.key_name(c.key_id).unwrap_or("revoked key")) }
                                td { (backend(c.backend_id)) }
                                td class="num" { (fmt_wait(c.open_for)) }
                                td class="num" { (fmt_wait(c.silent_for)) " ago" }
                                td class="num" { (fmt_kb(c.to_backend)) }
                                td class="num" { (fmt_kb(c.to_client)) }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn fmt_kb(bytes: u64) -> String {
    match bytes {
        b if b < 1_000_000 => format!("{} kB", b.div_ceil(1000)),
        b => format!("{:.1} MB", b as f64 / 1e6),
    }
}

pub async fn connections_part(State(st): State<AppState>) -> Response {
    match (st.db.catalog(), crate::registry::list_backends(&st.db).await) {
        (Ok(cat), Ok(backends)) => Html(connections(&st, &cat, &backends).into_string()).into_response(),
        (Err(e), _) | (_, Err(e)) => err500(e),
    }
}

/// The settings of a backend's queues. `models` are its model names.
fn queues_form(st: &AppState, backend_id: i64, queues: &BackendQueues, models: &BTreeSet<&str>) -> Markup {
    let cfg = st.queues.config();
    html! {
        form hx-post=(format!("/admin/backends/{backend_id}/queues"))
            hx-target="#backends-area" hx-swap="outerHTML" {
            table class="grid" {
                thead { tr { th { "Queue" } th { "Concurrency limit" } th { "Switch after (s)" } th { "Key turn after (s)" }
                    th { "Hold after priority (s)" } th {} } }
                tbody {
                    @for (id, name, rules) in queues.all() {
                        @let title = name.unwrap_or("Main queue");
                        tr {
                            td {
                                @if id == 0 { (title) }
                                @else {
                                    input type="text" name=(format!("name.{id}")) class="alias-input" required
                                        aria-label=(format!("Name of {title}")) value=(title);
                                }
                            }
                            td {
                                input type="number" min="1" max="64" name=(format!("limit.{id}")) class="alias-input"
                                    aria-label=(format!("Concurrency limit of {title}"))
                                    placeholder=[(id == 0).then_some("unlimited")] value=[rules.max_concurrent];
                            }
                            td {
                                input type="number" min="1" max="86400" name=(format!("switch.{id}")) class="alias-input"
                                    aria-label=(format!("Switch after, {title}"))
                                    placeholder=(cfg.switch_deadline.as_secs()) value=[rules.switch_secs];
                            }
                            td {
                                input type="number" min="1" max="86400" name=(format!("turn.{id}")) class="alias-input"
                                    aria-label=(format!("Key turn after, {title}"))
                                    placeholder=(cfg.key_turn.as_secs()) value=[rules.key_turn_secs];
                            }
                            td {
                                input type="number" min="0" max="600" name=(format!("hold.{id}")) class="alias-input"
                                    aria-label=(format!("Hold after priority, {title}"))
                                    placeholder=(cfg.hold.as_secs()) value=[rules.hold_secs];
                            }
                            td {
                                @if id != 0 {
                                    button type="button" class="danger btn-sm"
                                        hx-post=(format!("/admin/backends/{backend_id}/queues/{id}/delete"))
                                        hx-target="#backends-area" hx-swap="outerHTML" { "Delete" }
                                }
                            }
                        }
                    }
                }
            }
            p class="hint" { "Requests past the limit wait. Requests for one route run in a row until none is left or a request for another route has waited for \"Switch after\"; then the routes take turns. When one API key has occupied the queue for \"Key turn after\", a waiting request of another key gets the next slot. When a request with priority (set under \"Routes and queues\") ends, its queue holds the free slot for \"Hold after priority\", so that a follow-up for the same route can go before other routes; 0 turns this off, and a request that has waited " (cfg.hold_max_wait.as_secs()) " s is held back no more. A running request is never cut off. No limit on the main queue: nothing waits there. Backends sharing one server are scheduled independently." }
            @if !models.is_empty() {
                details class="advanced" data-keep-open=(format!("models-{backend_id}")) open[!queues.models.is_empty()] {
                    summary { "Routes and queues" }
                    p class="hint" { "Each model of the backend is a route. Queues run beside each other, each with its own limit. If two names reach the same model, let one share the route of the other, so that their requests form one series. Requests with priority go before all others in their queue, but wait for the running one; as long as they keep coming, the others wait." }
                    table class="grid" {
                        thead { tr { th { "Model" } th { "Queue" } th { "Same route as" } th { "Order" } } }
                        tbody {
                            @for m in models {
                                @let set = queues.models.get(*m).cloned().unwrap_or_default();
                                tr {
                                    td class="mono" { (m) }
                                    td {
                                        select name=(format!("queue.{m}")) aria-label=(format!("Queue of {m}")) {
                                            @for (id, name, _) in queues.all() {
                                                option value=(id) selected[set.queue_id.unwrap_or(0) == id] { (name.unwrap_or("Main queue")) }
                                            }
                                        }
                                    }
                                    td {
                                        select name=(format!("same.{m}")) aria-label=(format!("Same route as, {m}")) {
                                            option value="" { "—" }
                                            @for other in models.iter().filter(|o| *o != m) {
                                                option value=(other) selected[set.same_as.as_deref() == Some(*other)] { (other) }
                                            }
                                        }
                                    }
                                    td {
                                        select name=(format!("priority.{m}")) aria-label=(format!("Order of {m}")) {
                                            option value="0" { "In turn" }
                                            option value="1" selected[set.priority] { "Priority" }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            button type="submit" class="primary btn-sm" { "Save queues" }
        }
        form class="cell-form" hx-post=(format!("/admin/backends/{backend_id}/queues/add"))
            hx-target="#backends-area" hx-swap="outerHTML" {
            input type="text" name="name" required class="alias-input" placeholder="queue name" aria-label="Name of the new queue";
            button type="submit" class="ghost btn-sm" { "Add queue" }
        }
    }
}

/// How a backend's requests are charged. `models` are its model names. The
/// stylesheet shows the prices only while token prices are chosen.
fn cost_form(backend_id: i64, costs: &Costs, models: &BTreeSet<&str>) -> Markup {
    let kind = match costs.backend(backend_id) {
        Pricing::Electricity => cost::ELECTRICITY,
        Pricing::Tokens(_) => cost::TOKENS,
        Pricing::Flat => cost::FLAT,
    };
    let types = [(cost::ELECTRICITY, "Electricity"), (cost::TOKENS, "Price per token"), (cost::FLAT, "Flat fee")];
    let own = costs.model_prices(backend_id);
    const AS: [&str; 2] = ["as input", "as write"];
    // `optional`: what an empty field means where `hint` does not say it.
    let inputs =
        |suffix: &str, of: &str, p: Option<TokenPrices>, optional: Option<[&'static str; 2]>, hint: &'static str| {
            let [as_input, as_write] = optional.unwrap_or([hint; 2]);
            let fields = [
                ("price_input", "Input", p.map(|p| p.input), hint),
                ("price_cached", "Cached input", p.and_then(|p| p.cached), as_input),
                ("price_cache_write", "Cache write", p.and_then(|p| p.cache_write), as_input),
                ("price_cache_write_1h", "Cache write, 1 hour", p.and_then(|p| p.cache_write_1h), as_write),
                ("price_output", "Output", p.map(|p| p.output), hint),
            ];
            html! {
                @for (name, label, value, placeholder) in fields {
                    td {
                        input type="text" inputmode="decimal" name=(format!("{name}{suffix}")) class="alias-input"
                            aria-label=(format!("{label} price, {of}")) placeholder=(placeholder) value=[value];
                    }
                }
            }
        };
    html! {
        details class="advanced" data-keep-open=(format!("cost-{backend_id}")) {
            summary { "Cost: " (types.iter().find(|(v, _)| *v == kind).map_or("", |(_, l)| l)) }
            form class="cost-form" hx-post=(format!("/admin/backends/{backend_id}/cost"))
                hx-target="#backends-area" hx-swap="outerHTML" {
                label for=(format!("cost-type-{backend_id}")) { "Cost type" }
                select id=(format!("cost-type-{backend_id}")) name="cost_type" {
                    @for (value, label) in types { option value=(value) selected[value == kind] { (label) } }
                }
                p class="hint" {
                    "Electricity: GPU time at the rates under " a href="/admin/settings" { "Settings" }
                    ". Price per token: for paid APIs. Flat fee: for subscriptions, where a request adds no cost. "
                    "A change also applies to earlier requests." }
                div class="cost-prices" {
                    p class="hint" {
                        "Prices per million tokens, in the currency of your electricity price: costs of all backends are "
                        "added up without conversion. An empty price for cached input or cache writes means the input price, an empty one for writes kept "
                        "for an hour that of other writes. A model without prices "
                        "of its own has those of the backend." }
                    table class="grid" {
                        thead { tr { th { "Model" } th { "Input" } th { "Cached input" } th { "Cache write" } th { "Cache write, 1 h" } th { "Output" } } }
                        tbody {
                            tr { td { "All models" } (inputs("", "all models", costs.saved_prices(backend_id), Some(AS), "")) }
                            @for m in models {
                                tr {
                                    td class="mono" { (m) }
                                    @let p = own.get(*m).copied();
                                    (inputs(&format!(".{m}"), m, p, p.map(|_| AS), "as above"))
                                }
                            }
                        }
                    }
                }
                button type="submit" class="primary btn-sm" { "Save cost type" }
            }
        }
    }
}

pub async fn backends_area(st: &AppState, notice: Option<String>) -> anyhow::Result<Markup> {
    let backends = crate::registry::list_backends(&st.db).await?;
    let models = crate::registry::list_models(&st.db).await?;
    let catalog = st.db.catalog()?;
    let costs = Costs::load(&st.db).await?;
    let mut health = Vec::new();
    for b in &backends {
        health.push(backend_up(&st.http, b).await);
    }
    Ok(html! {
        div id="backends-area" {
            @if let Some(n) = notice {
                div class="card" { (n) }
            }
            @for (b, up) in backends.iter().zip(&health) {
                div class="card" {
                    h2 {
                        span class=(if *up { "health-dot up" } else { "health-dot down" }) {}
                        (b.name) " "
                        span class="muted mono backend-url" { (b.base_url) }
                        @if b.api != Api::OpenAi { " " span class="badge badge-muted" { (b.api.label()) } }
                        @if b.is_default { " " span class="badge badge-muted" { "default" } }
                        @if !b.enabled { " " span class="badge badge-danger" { "disabled" } }
                    }
                    p class="hint" {
                        @match (&b.last_sync_error, b.last_sync_at) {
                            (Some(e), _) => { "Last model sync failed: " (e) "." }
                            (None, Some(t)) => { "Models synced " (ago(t)) "." }
                            (None, None) => { "Models not synced yet." }
                        }
                        @let n = models.iter().filter(|m| m.backend_id == b.id).count();
                        " " (n) @if n == 1 { " model" } @else { " models" } ", managed on "
                        a href="/admin/routes#models" { "Routes" } "."
                    }
                    div class="row backend-actions" {
                        button hx-post=(format!("/admin/backends/{}/import", b.id))
                            hx-target="#backends-area" hx-swap="outerHTML"
                            title="Add new models and suspend those the backend no longer lists" { "Sync from /models" }
                        " "
                        @if !b.is_default {
                            button hx-post=(format!("/admin/backends/{}/default", b.id))
                                hx-target="#backends-area" hx-swap="outerHTML" { "Make default" }
                        }
                    }
                    @let queues = catalog.queues(b.id);
                    (queues_load(st, b.id, &catalog))
                    @let names = models.iter().filter(|m| m.backend_id == b.id).map(|m| m.upstream_name.as_str());
                    (queues_form(st, b.id, &queues,
                        &names.clone().chain(queues.models.keys().map(String::as_str)).collect()))
                    @let priced = costs.model_prices(b.id);
                    (cost_form(b.id, &costs, &names.chain(priced.keys().map(String::as_str)).collect()))
                }
            }
        }
    })
}

pub async fn backends_page(State(st): State<AppState>) -> Response {
    let area = match backends_area(&st, None).await {
        Ok(a) => a,
        Err(e) => return err500(e),
    };
    let body = html! {
        div class="card" {
            h2 { "Add backend" }
            form hx-post="/admin/backends" hx-target="#backends-area" hx-swap="outerHTML" {
                label { "Name" }
                input type="text" name="name" required placeholder="gpu1";
                label for="backend-api" { "API" }
                select id="backend-api" name="api" {
                    @for api in Api::ALL { option value=(api.id()) { (api.label()) } }
                }
                p class="hint" {
                    "Clients can use /v1/chat/completions with both. Anthropic-compatible is for backends that offer "
                    "/v1/messages, such as https://api.anthropic.com/v1. Set the price of a paid API under Cost afterwards." }
                label { "Base URL (including /v1)" }
                input type="text" name="base_url" required placeholder="http://10.0.0.5:8080/v1";
                label { "Upstream API key (optional)" }
                input type="password" name="upstream_api_key";
                label { input type="checkbox" name="is_default"; " Default backend (for requests without a known model)" }
                button type="submit" class="primary" { "Add backend" }
            }
        }
        (area)
    };
    Html(layout("Backends", "backends", body).into_string()).into_response()
}

pub fn err500(e: anyhow::Error) -> Response {
    tracing::error!("admin page error: {e}");
    (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
}
