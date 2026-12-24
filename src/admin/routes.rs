//! The Routes page: built-in routes, models and route mappings.

use super::actions::form_fields;
use super::pages::{err500, layout};
use crate::convert::Conversion;
use crate::proxy::AppState;
use crate::registry::{self, Backend, Model};
use crate::routes::{self as route_maps, RouteMap, BUILTIN_ROOT};
use anyhow::{Context, Result};
use axum::{
    extract::{Path, RawForm, State},
    response::{Html, IntoResponse, Response},
};
use maud::{html, Html as Markup};

fn builtin_routes() -> Markup {
    html! {
        details class="card fold" {
            summary { h2 { "Built-in routes" } }
            p class="hint" {
                "Always served. " code { "{base_url}" } " is the backend's base URL, "
                code { "{root}" } " the same without " code { "/v1" } "."
            }
            table class="grid" {
                thead { tr { th { "Client path" } th { "Backend URL" } } }
                tbody class="mono" {
                    tr { td { "/v1/*" } td { "{base_url}/*" } }
                    @for path in BUILTIN_ROOT {
                        tr { td { (path) } td { "{root}" (path) } }
                    }
                    tr { td { "/upstream/<model>/*" } td { "{root}/upstream/<backend model>/*" } }
                }
            }
        }
    }
}

fn map_options(maps: &[RouteMap], selected: Option<i64>) -> Markup {
    html! {
        @for map in maps {
            option value=(map.id) selected[selected == Some(map.id)] { (map.name) }
        }
    }
}

fn advanced_cell(m: &Model, maps: &[RouteMap]) -> Markup {
    let assigned = maps.iter().find(|map| Some(map.id) == m.route_map_id);
    let select_id = format!("model-{}-map", m.id);
    html! {
        details class="advanced" {
            summary {
                "Advanced"
                @if let Some(map) = assigned {
                    span class="advanced-dot" title="Custom route mapping" { "• " (map.name) }
                }
            }
            @if maps.is_empty() {
                p class="hint" {
                    "Custom route mapping: none exist yet. " a href="#route-mappings" { "Create one" } " first."
                }
            } @else {
                form hx-post=(format!("/admin/models/{}/route-map", m.id)) {
                    label { input type="checkbox" name="custom_map" checked[assigned.is_some()]; "Custom route mapping" }
                    div class="custom-map" {
                        label for=(select_id) { "Mapping" }
                        select id=(select_id) name="route_map_id" class="alias-input" {
                            (map_options(maps, m.route_map_id))
                        }
                    }
                    button type="submit" class="btn-sm" aria-label=(format!("Save route mapping of {}", m.alias)) { "Save" }
                }
            }
        }
    }
}

fn model_row(m: &Model, backends: &[Backend], maps: &[RouteMap]) -> Markup {
    let backend = backends.iter().find(|b| b.id == m.backend_id);
    html! {
        tr {
            td {
                form class="cell-form" hx-post=(format!("/admin/models/{}/alias", m.id)) {
                    input type="text" name="alias" value=(m.alias) required
                        class="alias-input" aria-label=(format!("Alias of {}", m.alias));
                    button type="submit" class="ghost btn-sm" aria-label=(format!("Save alias of {}", m.alias)) { "Save" }
                }
            }
            td { (backend.map_or("—", |b| b.name.as_str())) }
            td class="mono" { (m.upstream_name) }
            td {
                div class="routes-status" {
                    @if m.manual { span class="badge badge-muted" { "manual" } }
                    @if m.suspended.is_some() { span class="badge badge-warning" { "suspended" } }
                    @if !m.enabled { span class="badge badge-muted" { "disabled" } }
                    // A suspended model is not served, whatever its switch says.
                    @else if m.suspended.is_none() { span class="badge badge-success" { "enabled" } }
                }
                @if let Some(reason) = &m.suspended { p class="hint" { (reason) } }
            }
            td { (advanced_cell(m, maps)) }
            td {
                @let toggle = if m.enabled { "Disable" } else { "Enable" };
                button hx-post=(format!("/admin/models/{}/toggle", m.id))
                    aria-label=(format!("{toggle} {}", m.alias)) { (toggle) }
                @if m.manual || m.suspended.is_some() {
                    " "
                    button class="danger" hx-post=(format!("/admin/models/{}/delete", m.id))
                        aria-label=(format!("Delete {}", m.alias))
                        hx-confirm=(format!("Delete model '{}'? API keys restricted to it lose it.", m.alias)) { "Delete" }
                }
            }
        }
    }
}

fn add_model_form(backends: &[Backend], maps: &[RouteMap]) -> Markup {
    html! {
        details class="advanced route-forms" {
            summary { "Add model" }
            @if backends.iter().all(|b| b.listed_models.is_empty()) {
                p class="hint" {
                    "No backend has listed any models yet. Sync one on " a href="/admin/backends" { "Backends" } " first."
                }
            } @else {
                form hx-post="/admin/models" {
                    label for="add-model-alias" { "Alias (public)" }
                    input type="text" id="add-model-alias" name="alias" required autocomplete="off";
                    div {
                        label for="add-model-target" { "Backend model" }
                        select id="add-model-target" name="target" required {
                            @for b in backends.iter().filter(|b| !b.listed_models.is_empty()) {
                                optgroup label=(b.name) {
                                    @for name in &b.listed_models {
                                        option value=(format!("{}:{name}", b.id)) { (name) }
                                    }
                                }
                            }
                        }
                    }
                    @if !maps.is_empty() {
                        div {
                            label for="add-model-map" { "Route mapping (optional)" }
                            select id="add-model-map" name="route_map_id" {
                                option value="" { "None" }
                                (map_options(maps, None))
                            }
                        }
                    }
                    button type="submit" class="primary" { "Add model" }
                }
            }
        }
    }
}

fn map_card(map: &RouteMap, models: &[Model]) -> Markup {
    let users: Vec<&str> = models.iter().filter(|m| m.route_map_id == Some(map.id)).map(|m| m.alias.as_str()).collect();
    let id = map.id;
    html! {
        div class="card" {
            h3 { (map.name) }
            p class="hint" {
                @if users.is_empty() { "Not used by any model." } @else { "Used by " (users.join(", ")) "." }
            }
            table class="grid" {
                thead { tr { th { "Exposed path" } th { "Backend path" } th { "Bodies" } th aria-label="Actions" {} } }
                tbody {
                    @if map.rows.is_empty() {
                        tr { td colspan="4" class="muted" { "No paths yet." } }
                    }
                    @for row in &map.rows {
                        tr {
                            td class="mono" { (row.exposed) }
                            td class="mono" { (row.backend) }
                            td { (row.convert.map_or("unchanged", Conversion::label)) }
                            td {
                                button class="btn-sm" hx-post=(format!("/admin/route-rows/{}/delete", row.id))
                                    aria-label=(format!("Delete {}", row.exposed)) { "Delete" }
                            }
                        }
                    }
                }
            }
            form class="filters route-forms" hx-post=(format!("/admin/route-maps/{id}/rows")) {
                div {
                    label for=(format!("map-{id}-exposed")) { "Exposed path" }
                    input type="text" id=(format!("map-{id}-exposed")) name="exposed" required
                        autocomplete="off" placeholder="/v1/systemone";
                }
                div {
                    label for=(format!("map-{id}-backend")) { "Backend path" }
                    input type="text" id=(format!("map-{id}-backend")) name="backend" required
                        autocomplete="off" placeholder="/systemone";
                }
                div {
                    label for=(format!("map-{id}-convert")) { "Bodies" }
                    select id=(format!("map-{id}-convert")) name="convert" {
                        option value="" { "Unchanged" }
                        @for c in Conversion::ALL { option value=(c.id()) { (c.label()) } }
                    }
                }
                button type="submit" { "Add path" }
            }
            details class="advanced route-forms" {
                summary { "Rename or delete" }
                form class="filters route-forms" hx-post=(format!("/admin/route-maps/{id}/rename")) {
                    div {
                        label for=(format!("map-{id}-name")) { "Name" }
                        input type="text" id=(format!("map-{id}-name")) name="name" value=(map.name)
                            required autocomplete="off";
                    }
                    button type="submit" { "Rename" }
                    button type="button" class="danger" hx-post=(format!("/admin/route-maps/{id}/delete"))
                        hx-confirm=(format!("Delete mapping '{}'? Models using it: {}.", map.name, users.len())) {
                        "Delete mapping"
                    }
                }
            }
        }
    }
}

async fn routes_area(st: &AppState, notice: Option<&str>) -> Result<Markup> {
    let backends = registry::list_backends(&st.db).await?;
    let models = registry::list_models(&st.db).await?;
    let maps = route_maps::list_maps(&st.db).await?;
    Ok(html! {
        // Every form and button below inherits this target.
        div id="routes-area" hx-target="#routes-area" hx-swap="outerHTML" {
            div id="routes-notice" class="routes-notice" role="alert" {
                @if let Some(n) = notice { div class="card" { (n) } }
            }
            (builtin_routes())
            div class="card" id="models" {
                h2 { "Models" }
                table class="grid" {
                    thead { tr {
                        th { "Alias (public)" } th { "Backend" } th { "Backend model" }
                        th { "Status" } th { "Advanced" } th aria-label="Actions" {}
                    } }
                    tbody {
                        @if models.is_empty() {
                            tr { td colspan="6" class="muted" {
                                "No models yet. Sync a backend on " a href="/admin/backends" { "Backends" } "."
                            } }
                        }
                        @for m in &models { (model_row(m, &backends, &maps)) }
                    }
                }
                (add_model_form(&backends, &maps))
            }
            div class="card" id="route-mappings" {
                h2 { "Route mappings" }
                p class="hint" {
                    "Extra paths for the models a mapping is assigned to, tried before the built-in routes. "
                    "Backend paths start at " code { "{root}" } ". "
                    code { "/a/*" } " to " code { "/b/*" } " maps everything below a path; "
                    code { "{model}" } " becomes the backend model. "
                    "Outside " code { "/v1" } " a mapped path needs a body that names the model; for GET, use "
                    code { "/upstream/<model>/..." } ". "
                    "Restricted keys can use what a row spells out, even " code { "/unload" } ". What clients fill in for "
                    code { "*" } " cannot reach llama-swap's control routes or, through " code { "/upstream/" }
                    ", another model."
                }
                form class="filters route-forms" hx-post="/admin/route-maps" {
                    div {
                        label for="new-map-name" { "New mapping" }
                        input type="text" id="new-map-name" name="name" required autocomplete="off";
                    }
                    button type="submit" { "Create mapping" }
                }
            }
            @for map in &maps { (map_card(map, &models)) }
        }
    })
}

pub async fn routes_page(State(st): State<AppState>) -> Response {
    match routes_area(&st, None).await {
        Ok(area) => Html(layout("Routes", "routes", area).into_string()).into_response(),
        Err(e) => err500(e),
    }
}

/// Answers an action with the whole area. On an error htmx takes only the
/// notice out of it, so what the operator typed stays in the form.
async fn answer<T>(st: &AppState, failed: &str, result: Result<T>) -> Response {
    let notice = result.err().map(|e| format!("{failed}: {e}"));
    let area = match routes_area(st, notice.as_deref()).await {
        Ok(a) => Html(a.into_string()),
        Err(e) => return err500(e),
    };
    if notice.is_none() {
        return area.into_response();
    }
    let only_notice =
        [("HX-Retarget", "#routes-notice"), ("HX-Reselect", "#routes-notice > *"), ("HX-Reswap", "innerHTML")];
    (only_notice, area).into_response()
}

fn field(body: &[u8], name: &str) -> String {
    form_fields(body).into_iter().find(|(k, _)| k == name).map(|(_, v)| v.trim().to_string()).unwrap_or_default()
}

/// The chosen mapping; an empty choice is none.
fn map_id(body: &[u8]) -> Result<Option<i64>> {
    match field(body, "route_map_id").as_str() {
        "" => Ok(None),
        id => Ok(Some(id.parse().context("route mapping does not exist")?)),
    }
}

pub async fn add_model(State(st): State<AppState>, RawForm(body): RawForm) -> Response {
    let add = async {
        let target = field(&body, "target");
        // Model names may contain `:` themselves; the backend id cannot.
        let (backend, name) = target.split_once(':').context("choose a backend model")?;
        let backend = backend.parse().context("backend does not exist")?;
        registry::add_manual_model(&st.db, backend, name, &field(&body, "alias"), map_id(&body)?).await
    };
    let result = add.await;
    answer(&st, "Not added", result).await
}

pub async fn rename_model(State(st): State<AppState>, Path(id): Path<i64>, RawForm(body): RawForm) -> Response {
    let alias = field(&body, "alias");
    let result = if alias.is_empty() {
        Err(anyhow::anyhow!("alias must not be empty"))
    } else {
        registry::set_model_alias(&st.db, id, &alias).await
    };
    answer(&st, "Not saved", result).await
}

pub async fn toggle_model(State(st): State<AppState>, Path(id): Path<i64>) -> Response {
    let toggle = async {
        let models = registry::list_models(&st.db).await?;
        let model = models.iter().find(|m| m.id == id).context("model does not exist")?;
        registry::set_model_enabled(&st.db, id, !model.enabled).await
    };
    let result = toggle.await;
    answer(&st, "Not saved", result).await
}

pub async fn set_model_route_map(State(st): State<AppState>, Path(id): Path<i64>, RawForm(body): RawForm) -> Response {
    // The select is submitted while hidden too; only the checkbox decides.
    let custom = !field(&body, "custom_map").is_empty();
    let result = match if custom { map_id(&body) } else { Ok(None) } {
        Ok(map) => registry::set_model_route_map(&st.db, id, map).await,
        Err(e) => Err(e),
    };
    answer(&st, "Not saved", result).await
}

pub async fn delete_model(State(st): State<AppState>, Path(id): Path<i64>) -> Response {
    let result = registry::delete_model(&st.db, id).await;
    answer(&st, "Not deleted", result).await
}

pub async fn create_map(State(st): State<AppState>, RawForm(body): RawForm) -> Response {
    let result = route_maps::create_map(&st.db, &field(&body, "name")).await;
    answer(&st, "Not created", result).await
}

pub async fn rename_map(State(st): State<AppState>, Path(id): Path<i64>, RawForm(body): RawForm) -> Response {
    let result = route_maps::rename_map(&st.db, id, &field(&body, "name")).await;
    answer(&st, "Not renamed", result).await
}

pub async fn delete_map(State(st): State<AppState>, Path(id): Path<i64>) -> Response {
    let result = route_maps::delete_map(&st.db, id).await;
    answer(&st, "Not deleted", result).await
}

pub async fn add_row(State(st): State<AppState>, Path(id): Path<i64>, RawForm(body): RawForm) -> Response {
    let add = async {
        let convert = match field(&body, "convert").as_str() {
            "" => None,
            id => Some(route_maps::conversion(id)?),
        };
        route_maps::add_row(&st.db, id, &field(&body, "exposed"), &field(&body, "backend"), convert).await
    };
    let result = add.await;
    answer(&st, "Not added", result).await
}

pub async fn delete_row(State(st): State<AppState>, Path(id): Path<i64>) -> Response {
    let result = route_maps::delete_row(&st.db, id).await;
    answer(&st, "Not deleted", result).await
}
