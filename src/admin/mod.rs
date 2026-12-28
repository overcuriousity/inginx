pub mod actions;
pub mod auth;
pub mod dashboard;
pub mod logs;
pub mod pages;
pub mod routes;
pub mod tools;
pub mod usage;

use crate::proxy::AppState;
use axum::routing::{get, post};
use axum::Router;

pub fn router(state: AppState) -> Router {
    let protected = Router::new()
        .route("/admin/keys", get(pages::keys_page).post(actions::create_key))
        .route("/admin/keys/{id}", get(dashboard::key_stats_page))
        .route("/admin/keys/{id}/revoke", post(actions::revoke_key))
        .route("/admin/keys/{id}/rotate", post(actions::rotate_key))
        .route("/admin/keys/{id}/models", post(actions::set_key_models))
        .route("/admin/backends", get(pages::backends_page).post(actions::add_backend))
        .route("/admin/backends/{id}/import", post(actions::import_backend))
        .route("/admin/backends/{id}/default", post(actions::make_default_backend))
        .route("/admin/backends/{id}/queues", get(pages::queues_part).post(actions::save_queues))
        .route("/admin/backends/{id}/cost", post(actions::save_backend_cost))
        .route("/admin/backends/{id}/queues/add", post(actions::add_queue))
        .route("/admin/backends/{id}/queues/{queue_id}/delete", post(actions::delete_queue))
        .route("/admin/routes", get(routes::routes_page))
        .route("/admin/models", post(routes::add_model))
        .route("/admin/models/{id}/alias", post(routes::rename_model))
        .route("/admin/models/{id}/toggle", post(routes::toggle_model))
        .route("/admin/models/{id}/route-map", post(routes::set_model_route_map))
        .route("/admin/models/{id}/delete", post(routes::delete_model))
        .route("/admin/route-maps", post(routes::create_map))
        .route("/admin/route-maps/{id}/rename", post(routes::rename_map))
        .route("/admin/route-maps/{id}/delete", post(routes::delete_map))
        .route("/admin/route-maps/{id}/rows", post(routes::add_row))
        .route("/admin/route-rows/{id}/delete", post(routes::delete_row))
        .route("/admin/logs", get(logs::logs_page))
        .route("/admin/logs/rows", get(logs::log_rows))
        .route("/admin/logs/{id}", get(logs::log_detail))
        .route("/admin/logs/{id}/download", get(logs::log_download))
        .route("/admin/tools", get(tools::tools_page))
        .route("/admin/tools/{name}", get(tools::tool_detail))
        .route("/admin", get(dashboard::dashboard))
        .route("/admin/live", get(pages::live))
        .route("/admin/connections", get(pages::connections_part))
        .route("/admin/api/stats", get(dashboard::stats_api))
        .route("/admin/settings", get(dashboard::settings_page))
        .route("/admin/settings/retention", post(dashboard::save_retention))
        .route("/admin/settings/cost", post(dashboard::save_cost))
        .route("/admin/settings/password", post(dashboard::change_password))
        .route("/admin/settings/rp", post(dashboard::save_rp))
        .route("/admin/settings/passkeys/{id}/delete", post(dashboard::delete_passkey))
        .route("/admin/export", get(dashboard::export))
        .with_state(state.clone());
    Router::new()
        .route("/admin/assets/{file}", get(pages::assets))
        .with_state(state.clone())
        .merge(auth::router(state.clone()))
        .merge(auth::protect(state, protected))
        // Over the whole admin surface — pages, assets, login, everything —
        // so the CSP and the frame/referrer/sniff headers are on every
        // response without a route being able to forget them.
        .layer(axum::middleware::from_fn(pages::security_headers))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::testdb;
    use crate::logstore::spawn_writer;
    use crate::queue::{BackendQueues, QueueId, QueueRules};
    use axum::http::{header, StatusCode};
    use tower::ServiceExt;

    fn main(backend_id: i64) -> QueueId {
        QueueId { backend_id, queue_id: 0 }
    }

    fn one_at_a_time() -> BackendQueues {
        BackendQueues { main: QueueRules::limit(1), ..Default::default() }
    }

    async fn logged_in() -> (AppState, Router, String) {
        let db = testdb().await;
        let st = AppState::for_test(db.clone(), spawn_writer(db.clone()), reqwest::Client::new());
        let app = router(st.clone());
        let token = auth::ensure_setup_token(&st.db).await.unwrap().unwrap();
        let setup = axum::http::Request::builder()
            .method("POST")
            .uri("/admin/setup")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(format!("t={token}&username=admin&password=longenoughpw1")))
            .unwrap();
        app.clone().oneshot(setup).await.unwrap();
        let login = axum::http::Request::builder()
            .method("POST")
            .uri("/admin/login")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(axum::body::Body::from("username=admin&password=longenoughpw1".to_string()))
            .unwrap();
        let r = app.clone().oneshot(login).await.unwrap();
        let cookie =
            r.headers().get(header::SET_COOKIE).unwrap().to_str().unwrap().split(';').next().unwrap().to_string();
        (st, app, cookie)
    }

    pub(crate) async fn get_page(app: &Router, path: &str, cookie: &str) -> (StatusCode, String) {
        let req = axum::http::Request::builder()
            .method("GET")
            .uri(path)
            .header("cookie", cookie)
            .body(axum::body::Body::empty())
            .unwrap();
        let r = app.clone().oneshot(req).await.unwrap();
        let status = r.status();
        let body = axum::body::to_bytes(r.into_body(), 1 << 22).await.unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    pub(crate) async fn post_form(app: &Router, path: &str, form: &str, cookie: &str) -> (StatusCode, String) {
        let req = axum::http::Request::builder()
            .method("POST")
            .uri(path)
            .header("cookie", cookie)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(form.to_string()))
            .unwrap();
        let r = app.clone().oneshot(req).await.unwrap();
        let status = r.status();
        let body = axum::body::to_bytes(r.into_body(), 1 << 22).await.unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    async fn seed_tool_call(st: &AppState, id: &str, tool: &str, args: &str) {
        use crate::logstore::tests::{chat_rec, log};
        let resp = serde_json::json!({"choices": [{"message": {"tool_calls": [
            {"id": id, "type": "function", "function": {"name": tool, "arguments": args}}
        ]}}]});
        log(&st.db, chat_rec(id, crate::db::now() - 5, 1, 200, serde_json::json!({"messages": []}), resp)).await;
    }

    #[tokio::test]
    async fn tools_page_lists_tools() {
        let (st, app, cookie) = logged_in().await;
        seed_tool_call(&st, "c1", "get_weather", "{}").await;
        let (status, body) = get_page(&app, "/admin/tools", &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("get_weather"), "{body}");
        assert!(body.contains("href=\"/admin/tools/get_weather"), "{body}");
        assert!(body.contains("href=\"/admin/tools\""), "nav link: {body}");
    }

    #[tokio::test]
    async fn tools_page_empty() {
        let (_st, app, cookie) = logged_in().await;
        let (status, body) = get_page(&app, "/admin/tools", &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("No tool calls"), "{body}");
    }

    #[tokio::test]
    async fn tool_page_shows_raw_call() {
        use crate::logstore::tests::{answers, chat_rec, log};
        let (st, app, cookie) = logged_in().await;
        seed_tool_call(&st, "c1", "get_weather", r#"{"city":"Bonn"}"#).await;
        log(
            &st.db,
            chat_rec(
                "ans",
                crate::db::now(),
                1,
                200,
                answers(&[("c1", "get_weather")], &[("c1", "sunny")]),
                serde_json::json!({}),
            ),
        )
        .await;
        let (status, body) = get_page(&app, "/admin/tools/get_weather", &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Bonn"), "{body}");
        assert!(body.contains("sunny"), "{body}");
        assert!(body.contains("/admin/logs/c1"), "{body}");
        assert!(body.contains("/admin/logs/ans"), "{body}");
    }

    #[tokio::test]
    async fn tool_page_no_result() {
        let (st, app, cookie) = logged_in().await;
        seed_tool_call(&st, "c1", "get_weather", "{}").await;
        let (status, body) = get_page(&app, "/admin/tools/get_weather", &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("no result"), "{body}");
    }

    #[tokio::test]
    async fn tool_page_odd_name() {
        let (st, app, cookie) = logged_in().await;
        let name = "mcp__fs/read file ü+%";
        seed_tool_call(&st, "c1", name, r#"{"path":"x"}"#).await;
        let (_, overview) = get_page(&app, "/admin/tools", &cookie).await;
        let encoded = urlencoding::encode(name).into_owned();
        assert!(overview.contains(&format!("/admin/tools/{encoded}")), "{overview}");
        let (status, body) = get_page(&app, &format!("/admin/tools/{encoded}"), &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("No calls of this tool"), "{body}");
        assert!(body.contains("&quot;x&quot;"), "{body}");
        // And a tool with no calls does not show them, so the above is not
        // passing on page chrome.
        let (_, other) = get_page(&app, "/admin/tools/nope", &cookie).await;
        assert!(!other.contains("&quot;x&quot;"), "{other}");
    }

    #[tokio::test]
    async fn keys_page_and_lifecycle() {
        let (st, app, cookie) = logged_in().await;

        let (status, body) = get_page(&app, "/admin/keys", &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Create key"), "{body}");

        let (status, body) = post_form(&app, "/admin/keys", "name=test&all_models=on", &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("sk_"), "plaintext key shown once: {body}");

        let id: i64 = st.db.call(|c| Ok(c.query_row("SELECT id FROM api_keys", [], |r| r.get(0))?)).await.unwrap();
        let (status, body) = post_form(&app, &format!("/admin/keys/{id}/revoke"), "", &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("revoked"), "{body}");
        let revoked: Option<i64> = st
            .db
            .call(move |c| Ok(c.query_row("SELECT revoked_at FROM api_keys WHERE id = ?1", [id], |r| r.get(0))?))
            .await
            .unwrap();
        assert!(revoked.is_some());
    }

    /// The set of models a key may reach is editable after the key was
    /// issued — the operator should not have to rotate a key to widen or
    /// narrow it.
    #[tokio::test]
    async fn key_model_scope_is_editable() {
        let (st, app, cookie) = logged_in().await;
        let b = crate::registry::add_backend(&st.db, "b", "http://x", None, true).await.unwrap();
        let m1 = crate::registry::add_model(&st.db, b, "qwen3-8b", "qwen3-8b").await.unwrap();
        let m2 = crate::registry::add_model(&st.db, b, "bge-m3", "bge-m3").await.unwrap();

        post_form(&app, "/admin/keys", "name=test&all_models=on", &cookie).await;
        let id: i64 = st.db.call(|c| Ok(c.query_row("SELECT id FROM api_keys", [], |r| r.get(0))?)).await.unwrap();

        // The key's page offers the picker.
        let (status, body) = get_page(&app, &format!("/admin/keys/{id}"), &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Model access"), "{body}");
        assert!(body.contains("qwen3-8b"), "{body}");

        // Narrow an all-models key to one model.
        let (status, body) =
            post_form(&app, &format!("/admin/keys/{id}/models"), &format!("model_ids={m1}"), &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Model access"), "swaps the card back: {body}");
        assert_eq!(crate::keys::model_ids(&st.db, id).await.unwrap(), vec![m1], "grant narrowed");

        // Swap one model for another.
        post_form(&app, &format!("/admin/keys/{id}/models"), &format!("model_ids={m2}"), &cookie).await;
        assert_eq!(crate::keys::model_ids(&st.db, id).await.unwrap(), vec![m2]);

        // An empty selection with "All models" unchecked would silently widen
        // the key, so it is refused rather than guessed at.
        let (status, _) = post_form(&app, &format!("/admin/keys/{id}/models"), "", &cookie).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(crate::keys::model_ids(&st.db, id).await.unwrap(), vec![m2]);

        // Widening back to all models drops the rows.
        post_form(&app, &format!("/admin/keys/{id}/models"), "all_models=on", &cookie).await;
        assert!(crate::keys::model_ids(&st.db, id).await.unwrap().is_empty());
        let all: i64 = st
            .db
            .call(move |c| Ok(c.query_row("SELECT all_models FROM api_keys WHERE id = ?1", [id], |r| r.get(0))?))
            .await
            .unwrap();
        assert_eq!(all, 1);
    }

    /// A key that reaches one model fills it in for clients that leave
    /// `model` out. Widening it ends that, and the operator is told so.
    #[tokio::test]
    async fn widening_a_one_model_key_warns() {
        let (st, app, cookie) = logged_in().await;
        let b = crate::registry::add_backend(&st.db, "b", "http://x", None, true).await.unwrap();
        let m1 = crate::registry::add_model(&st.db, b, "qwen3-8b", "qwen3-8b").await.unwrap();
        let m2 = crate::registry::add_model(&st.db, b, "bge-m3", "bge-m3").await.unwrap();
        post_form(&app, "/admin/keys", &format!("name=test&model_ids={m1}"), &cookie).await;
        let id: i64 = st.db.call(|c| Ok(c.query_row("SELECT id FROM api_keys", [], |r| r.get(0))?)).await.unwrap();
        assert_eq!(crate::keys::model_ids(&st.db, id).await.unwrap(), vec![m1], "starts with one model");

        let (status, body) =
            post_form(&app, &format!("/admin/keys/{id}/models"), &format!("model_ids={m1}&model_ids={m2}"), &cookie)
                .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("were sent to qwen3-8b"), "{body}");

        // From two models to one: nothing was being filled in, nothing to warn about.
        let (_, body) = post_form(&app, &format!("/admin/keys/{id}/models"), &format!("model_ids={m2}"), &cookie).await;
        assert!(body.contains("Saved."), "{body}");
        assert!(!body.contains("were sent to"), "{body}");

        // One model to all models: model-less requests now go to the default backend.
        let (_, body) = post_form(&app, &format!("/admin/keys/{id}/models"), "all_models=on", &cookie).await;
        assert!(body.contains("were sent to bge-m3"), "{body}");
    }

    /// With a second, suspended model a key never had `model` filled in.
    #[tokio::test]
    async fn suspended_model_counts_for_the_one_model_warning() {
        let (st, app, cookie) = logged_in().await;
        let b = crate::registry::add_backend(&st.db, "b", "http://x", None, true).await.unwrap();
        let m1 = crate::registry::add_model(&st.db, b, "qwen3-8b", "qwen3-8b").await.unwrap();
        let m2 = crate::registry::add_model(&st.db, b, "bge-m3", "bge-m3").await.unwrap();
        crate::keys::create(&st.db, "k", false, &[m1, m2], None).await.unwrap();
        st.db.call(move |c| Ok(c.execute("UPDATE models SET suspended = 'x' WHERE id = ?1", [m2])?)).await.unwrap();
        let (_, body) = post_form(&app, "/admin/keys/1/models", "all_models=on", &cookie).await;
        assert!(body.contains("Saved.") && !body.contains("were sent to"), "{body}");
    }

    #[tokio::test]
    async fn backends_page_and_import() {
        let (st, app, cookie) = logged_in().await;

        // mock upstream for import
        let mock = axum::Router::new().route(
            "/models",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({"data":[{"id":"qwen3-8b"},{"id":"bge-m3"}]}))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });

        let (status, _) =
            post_form(&app, "/admin/backends", &format!("name=gpu1&base_url=http://{addr}&is_default=on"), &cookie)
                .await;
        assert_eq!(status, StatusCode::OK);
        let backends = crate::registry::list_backends(&st.db).await.unwrap();
        assert_eq!(backends.len(), 1);

        let (status, body) = post_form(&app, &format!("/admin/backends/{}/import", backends[0].id), "", &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("qwen3-8b") && body.contains("bge-m3"), "{body}");

        let models = crate::registry::list_models(&st.db).await.unwrap();
        assert_eq!(models.len(), 2);
        let m = &models[0];
        let (status, _) = post_form(&app, &format!("/admin/models/{}/toggle", m.id), "", &cookie).await;
        assert_eq!(status, StatusCode::OK);
        let models = crate::registry::list_models(&st.db).await.unwrap();
        assert!(!models.iter().find(|x| x.id == m.id).unwrap().enabled);

        let (status, _) = post_form(&app, &format!("/admin/models/{}/alias", m.id), "alias=renamed", &cookie).await;
        assert_eq!(status, StatusCode::OK);
        let models = crate::registry::list_models(&st.db).await.unwrap();
        assert!(models.iter().any(|x| x.alias == "renamed"));
    }

    #[tokio::test]
    async fn logs_page_filter_and_detail() {
        let (st, app, cookie) = logged_in().await;
        // seed two rows directly
        for (model, status) in [("m1", 200u16), ("m2", 500u16)] {
            let rec = crate::logstore::LogRecord {
                gpu: None,
                queue_ms: None,
                backend_id: None,
                upstream_name: None,
                id: ulid::Ulid::generate().to_string(),
                ts: crate::db::now(),
                key_id: None,
                model: Some(model.into()),
                endpoint: "/v1/chat/completions".into(),
                status,
                latency_ms: 5,
                ttfb_ms: None,
                usage: crate::metering::Usage { prompt_tokens: 1, completion_tokens: 2, ..Default::default() },
                usage_source: "upstream",
                error: None,
                req_headers: "{}".into(),
                resp_headers: "{}".into(),
                req_body: br#"{"messages":[{"content":"seekable-needle"}]}"#.to_vec().into(),
                resp_body: br#"{"choices":[]}"#.to_vec().into(),
            };
            st.log.send(rec);
        }
        for _ in 0..100 {
            let n: i64 =
                st.db.call(|c| Ok(c.query_row("SELECT count(*) FROM requests", [], |r| r.get(0))?)).await.unwrap();
            if n == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let (status, body) = get_page(&app, "/admin/logs", &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("m1") && body.contains("m2"), "{body}");

        let (_, body) = get_page(&app, "/admin/logs?status=5xx", &cookie).await;
        assert!(body.contains("m2") && !body.contains(">m1<"), "{body}");

        let id: String =
            st.db.call(|c| Ok(c.query_row("SELECT id FROM requests LIMIT 1", [], |r| r.get(0))?)).await.unwrap();
        let (status, body) = get_page(&app, &format!("/admin/logs/{id}"), &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("seekable-needle"), "{body}");
    }

    #[tokio::test]
    async fn stats_retention_and_export() {
        let (st, app, cookie) = logged_in().await;
        // seed a usage_hourly row and a request row
        let hour = crate::db::now() - crate::db::now() % 3600;
        st.db
            .call(move |c| {
                c.execute(
                    "INSERT INTO usage_hourly (key_id, model, hour, n_requests, prompt_tokens, completion_tokens, n_errors)
                     VALUES (-1, 'm', ?1, 4, 10, 20, 1)",
                    [hour],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        st.log.send(crate::logstore::LogRecord {
            gpu: None,
            queue_ms: None,
            backend_id: None,
            upstream_name: None,
            id: ulid::Ulid::generate().to_string(),
            ts: crate::db::now(),
            key_id: None,
            model: Some("m".into()),
            endpoint: "/v1/chat/completions".into(),
            status: 200,
            latency_ms: 5,
            ttfb_ms: None,
            usage: crate::metering::Usage { prompt_tokens: 1, completion_tokens: 2, ..Default::default() },
            usage_source: "upstream",
            error: None,
            req_headers: "{}".into(),
            resp_headers: "{}".into(),
            req_body: b"{}".to_vec().into(),
            resp_body: b"{}".to_vec().into(),
        });
        for _ in 0..100 {
            let n: i64 =
                st.db.call(|c| Ok(c.query_row("SELECT count(*) FROM requests", [], |r| r.get(0))?)).await.unwrap();
            if n == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        // stats endpoint: aligned arrays containing the seeded totals
        let (status, body) = get_page(&app, "/admin/api/stats?range=24h", &cookie).await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        let buckets = v["buckets"].as_array().unwrap();
        let requests = v["requests"].as_array().unwrap();
        assert_eq!(buckets.len(), requests.len());
        assert_eq!(v["bucket_secs"], 3600);
        assert!(requests.iter().any(|r| r.as_i64().unwrap() >= 4));

        // ...and the same series narrowed to one key, which is what the key
        // page draws.
        let (status, body) = get_page(&app, "/admin/api/stats?range=7d&key_id=1", &cookie).await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(v["buckets"].as_array().unwrap().len() > 24);

        // retention persists to settings
        let (status, _) = post_form(&app, "/admin/settings/retention", "max_age_days=30&max_db_gb=2.0", &cookie).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(
            crate::logstore::get_setting(&st.db, "retention_max_age_secs").await.unwrap().unwrap(),
            (30i64 * 86_400).to_string()
        );
        assert_eq!(
            crate::logstore::get_setting(&st.db, "retention_max_db_bytes").await.unwrap().unwrap(),
            "2000000000"
        );

        // export returns NDJSON attachment with one line
        let req = axum::http::Request::builder()
            .uri("/admin/export?format=native")
            .header("cookie", &cookie)
            .body(axum::body::Body::empty())
            .unwrap();
        let r = app.clone().oneshot(req).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(r.headers().get(header::CONTENT_DISPOSITION).unwrap().to_str().unwrap().contains("attachment"));
        let body = axum::body::to_bytes(r.into_body(), 1 << 22).await.unwrap();
        let text = String::from_utf8_lossy(&body);
        assert_eq!(text.trim().lines().count(), 1, "{text}");

        // dashboard renders
        let (status, body) = get_page(&app, "/admin", &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("prompt / completion"), "{body}");
        assert!(body.contains("range-picker"), "{body}");
    }

    /// The palette lives in its own file, loaded ahead of the stylesheet
    /// that uses it.
    #[tokio::test]
    async fn tokens_load_before_the_stylesheet() {
        let (_st, app, cookie) = logged_in().await;
        let (_, body) = get_page(&app, "/admin", &cookie).await;
        let tokens = body.find("/admin/assets/00-tokens.css").expect("tokens linked");
        let css = body.find("/admin/assets/app.css").expect("stylesheet linked");
        assert!(tokens < css, "{body}");
    }

    /// Removing a passkey cannot be undone, so it asks for the passkey's name
    /// to be typed, and the server checks it too: the dialog is a speed bump
    /// a script could skip.
    #[tokio::test]
    async fn removing_a_passkey_needs_its_name_typed() {
        let (st, app, cookie) = logged_in().await;
        let id: i64 = st
            .db
            .call(|c| {
                c.execute("INSERT INTO webauthn_credentials (cred_json, created_at) VALUES ('{}', 0)", [])?;
                Ok(c.last_insert_rowid())
            })
            .await
            .unwrap();
        let count = || async {
            st.db
                .call(|c| Ok(c.query_row("SELECT count(*) FROM webauthn_credentials", [], |r| r.get::<_, i64>(0))?))
                .await
                .unwrap()
        };

        let (_, body) = get_page(&app, "/admin/settings", &cookie).await;
        assert!(!body.contains("data-confirm"), "no native confirm(): {body}");
        assert!(body.contains(&format!("data-oc-confirm-name=\"Passkey #{id}\"")), "{body}");
        assert!(body.contains("<dialog"), "{body}");

        let path = format!("/admin/settings/passkeys/{id}/delete");
        let (status, _) = post_form(&app, &path, "", &cookie).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = post_form(&app, &path, "name=passkey+%231", &cookie).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "the name must match exactly");
        assert_eq!(count().await, 1);

        let (status, _) = post_form(&app, &path, &format!("name=Passkey+%23{id}"), &cookie).await;
        assert!(status.is_redirection(), "{status}");
        assert_eq!(count().await, 0);
    }

    #[tokio::test]
    async fn assets_served() {
        let (_st, app, _cookie) = logged_in().await;
        // Every file the layout links, including the fonts: a stylesheet that
        // names a face nothing serves fails silently, in the one way nobody
        // notices until the page is in front of someone.
        for (file, ctype) in [
            ("00-tokens.css", "text/css"),
            ("app.css", "text/css"),
            ("app.js", "text/javascript"),
            ("htmx.min.js", "text/javascript"),
            ("uplot.iife.min.js", "text/javascript"),
            ("uplot.min.css", "text/css"),
            ("logo.svg", "image/svg+xml"),
            ("inter-400.woff2", "font/woff2"),
            ("inter-500.woff2", "font/woff2"),
            ("inter-600.woff2", "font/woff2"),
            ("jetbrains-mono-400.woff2", "font/woff2"),
        ] {
            let req = axum::http::Request::builder()
                .uri(format!("/admin/assets/{file}"))
                .body(axum::body::Body::empty())
                .unwrap();
            let r = app.clone().oneshot(req).await.unwrap();
            assert_eq!(r.status(), StatusCode::OK, "{file}");
            assert_eq!(r.headers().get(header::CONTENT_TYPE).unwrap(), ctype, "{file}");
        }
    }

    #[tokio::test]
    async fn log_detail_says_bodies_were_dropped() {
        use crate::logstore::tests::{chat_rec, log};
        let (st, app, cookie) = logged_in().await;
        let t = crate::db::now();
        log(&st.db, chat_rec("KEPT", t, 1, 200, serde_json::json!({"q": 1}), serde_json::json!({"a": 1}))).await;
        log(&st.db, chat_rec("GONE", t, 1, 200, serde_json::json!({}), serde_json::json!({}))).await;
        st.db.call(|c| Ok(c.execute("UPDATE requests SET bodies_dropped = 1 WHERE id = 'GONE'", [])?)).await.unwrap();

        let (status, html) = get_page(&app, "/admin/logs/GONE", &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert!(html.contains("Bodies dropped under load"), "{html}");
        assert!(!html.contains("(download)"), "no payload blocks for dropped bodies");

        let (_, html) = get_page(&app, "/admin/logs/KEPT", &cookie).await;
        assert!(!html.contains("Bodies dropped under load"));
    }

    #[tokio::test]
    async fn backend_api_is_chosen() {
        let (st, app, cookie) = logged_in().await;
        let add = |name: &str, api: &str| format!("name={name}&base_url=https://api.example.com&api={api}");
        let (status, page) = post_form(&app, "/admin/backends", &add("c", "anthropic"), &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert!(page.contains("Anthropic-compatible"), "{page}");
        let b = &crate::registry::list_backends(&st.db).await.unwrap()[0];
        assert_eq!((b.api, b.base_url.as_str()), (crate::registry::Api::Anthropic, "https://api.example.com/v1"));
        let (status, _) = post_form(&app, "/admin/backends", &add("d", "other"), &cookie).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn backend_limit_is_set_and_cleared() {
        let (st, app, cookie) = logged_in().await;
        let b = crate::registry::add_backend(&st.db, "gpu", "http://x", None, true).await.unwrap();
        let limit = |st: &AppState| st.db.catalog().unwrap().queues(b).main.max_concurrent;

        let (status, _) = post_form(&app, &format!("/admin/backends/{b}/queues"), "limit.0=1", &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(limit(&st), Some(1));

        let (_, html) = post_form(&app, &format!("/admin/backends/{b}/queues"), "limit.0=0", &cookie).await;
        assert!(html.contains("Concurrency limit must be an integer from 1 to 64, or empty."), "{html}");
        assert_eq!(limit(&st), Some(1));

        post_form(&app, &format!("/admin/backends/{b}/queues"), "limit.0=", &cookie).await;
        assert_eq!(limit(&st), None);

        let (_, page) = get_page(&app, "/admin/backends", &cookie).await;
        assert!(page.contains("Concurrency limit"), "{page}");
    }

    #[tokio::test]
    async fn queues_are_added_configured_and_deleted() {
        let (st, app, cookie) = logged_in().await;
        let b = crate::registry::add_backend(&st.db, "gpu", "http://x", None, true).await.unwrap();
        crate::registry::add_model(&st.db, b, "org/a:q4", "a").await.unwrap();
        let queues = || st.db.catalog().unwrap().queues(b);
        let url = format!("/admin/backends/{b}/queues");

        post_form(&app, &format!("{url}/add"), "name=small", &cookie).await;
        let (_, page) = post_form(&app, &format!("{url}/add"), "name=small", &cookie).await;
        assert!(page.contains("a queue with this name already exists"), "{page}");
        let id = queues().side[0].id;

        let form = format!(
            "limit.0=1&switch.0=20&turn.0=90&hold.0=0&limit.{id}=2&switch.{id}=&turn.{id}=&hold.{id}=5&queue.org%2Fa%3Aq4={id}&same.b=org%2Fa%3Aq4&priority.b=1"
        );
        let (_, page) = post_form(&app, &url, &form, &cookie).await;
        assert!(page.contains("queue.org/a:q4"), "{page}");
        let saved = queues();
        let main =
            QueueRules { max_concurrent: Some(1), switch_secs: Some(20), key_turn_secs: Some(90), hold_secs: Some(0) };
        assert_eq!(saved.main, main);
        assert_eq!(saved.queue_for(saved.route("b")), (id, QueueRules { hold_secs: Some(5), ..QueueRules::limit(2) }));
        assert!(saved.has_priority("b") && !saved.has_priority("org/a:q4"));
        post_form(&app, &url, "priority.b=0&priority.org%2Fa%3Aq4=1", &cookie).await;
        assert!(!queues().has_priority("b") && queues().has_priority("org/a:q4"));
        let (_, page) = get_page(&app, "/admin/backends", &cookie).await;
        assert!(page.contains(r#"<option value="1" selected>Priority"#), "{page}");

        post_form(&app, &format!("{url}/add"), "name=other", &cookie).await;
        let other = queues().side[1].id;
        post_form(&app, &url, &format!("name.{id}=other&name.{other}=small"), &cookie).await;
        let names: Vec<_> = queues().side.iter().map(|q| q.name.clone()).collect();
        assert_eq!(names, ["other", "small"]);
        assert_eq!(queues().queue_for("org/a:q4").0, id, "a rename moves no model");
        post_form(&app, &url, &format!("name.{id}=small&name.{other}=other"), &cookie).await;
        let saved = queues();

        for (form, mistake) in [
            (format!("limit.0=5&limit.{id}="), "Queue small needs a concurrency limit."),
            ("limit.0=5&switch.0=-1".into(), "Switch after must be an integer from 1"),
            ("limit.0=5&hold.0=601".into(), "Hold after priority must be an integer from 0 to 600"),
            (format!("limit.0=5&name.{id}="), "A queue needs a name."),
            (format!("limit.0=5&name.{id}=other"), "Two queues cannot have the same name."),
            ("limit.0=5&queue.b=99".into(), "This queue does not exist any more."),
            ("limit.0=5&same.c=b".into(), "c cannot share the route of b"),
        ] {
            let (_, page) = post_form(&app, &url, &form, &cookie).await;
            assert!(page.contains(mistake), "{mistake}: {page}");
            assert_eq!(queues(), saved, "nothing is saved from a form with a mistake");
        }

        post_form(&app, &format!("{url}/{id}/delete"), "", &cookie).await;
        assert_eq!(queues().side.len(), 1);
        assert_eq!(queues().queue_for("org/a:q4"), (0, main), "its model is back in the main queue");
    }

    #[tokio::test]
    async fn backends_page_shows_queue_load() {
        let (st, app, cookie) = logged_in().await;
        let b = crate::registry::add_backend(&st.db, "gpu", "http://x", None, true).await.unwrap();
        crate::registry::save_queues(&st.db, b, one_at_a_time()).await.unwrap();
        let slot = st.queues.acquire(main(b), QueueRules::limit(1), 1, "m-upstream", 0, false).await.unwrap();
        let (_, page) = get_page(&app, "/admin/backends", &cookie).await;
        assert!(page.contains("Running 1 of 1"), "{page}");
        assert!(page.contains("Waiting 0"), "{page}");
        assert!(page.contains("m-upstream"), "{page}");
        let (_, dash) = get_page(&app, "/admin", &cookie).await;
        assert!(dash.contains("Running 1 of 1"), "{dash}");

        let q = st.queues.clone();
        let _waiting =
            tokio::spawn(async move { q.acquire(main(b), QueueRules::limit(1), 1, "other", 0, false).await });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let url = format!("/admin/backends/{b}/queues");
        let (_, part) = get_page(&app, &url, &cookie).await;
        assert!(part.contains("1 waiting") && part.contains("Next switch to"), "{part}");
        assert!(part.contains(r#"aria-label="1 running, 1 waiting""#), "{part}");
        assert!(part.contains("queue-block running q-1") && part.contains("queue-block waiting q-2"), "{part}");
        drop(slot);
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let (_, part) = get_page(&app, &url, &cookie).await;
        assert!(part.contains("1 switch since") && part.contains("no request left"), "{part}");
    }

    #[tokio::test]
    async fn backends_page_shows_a_held_slot() {
        let (st, app, cookie) = logged_in().await;
        let b = crate::registry::add_backend(&st.db, "gpu", "http://x", None, true).await.unwrap();
        crate::registry::save_queues(&st.db, b, one_at_a_time()).await.unwrap();
        drop(st.queues.acquire(main(b), QueueRules::limit(1), 1, "urgent", 0, true).await.unwrap());
        let q = st.queues.clone();
        let _waiting =
            tokio::spawn(async move { q.acquire(main(b), QueueRules::limit(1), 1, "other", 0, false).await });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let (_, part) = get_page(&app, &format!("/admin/backends/{b}/queues"), &cookie).await;
        assert!(part.contains(r#"Held for the next request to <span class="mono">urgent"#), "{part}");
        assert!(part.contains("queue-block held q-1") && part.contains("at the latest"), "{part}");
    }

    #[tokio::test]
    async fn queue_changes_are_pushed_until_shutdown() {
        let (st, app, cookie) = logged_in().await;
        let req = |cookie: &str| {
            let req = axum::http::Request::builder().uri("/admin/live").header("cookie", cookie);
            app.clone().oneshot(req.body(axum::body::Body::empty()).unwrap())
        };
        assert_eq!(req("").await.unwrap().status(), StatusCode::SEE_OTHER);
        let r = req(&cookie).await.unwrap();
        assert_eq!(r.headers()[header::CONTENT_TYPE], "text/event-stream");
        assert_eq!(r.headers()["x-accel-buffering"], "no");
        let mut body = r.into_body().into_data_stream();
        let mut next = async || {
            let got = tokio::time::timeout(std::time::Duration::from_secs(2), futures_util::StreamExt::next(&mut body));
            got.await.expect("in time").map(|chunk| String::from_utf8(chunk.unwrap().to_vec()).unwrap())
        };
        let event = Some("event: queues\ndata: changed\n\n".to_string());
        assert_eq!(next().await, event, "at once, so the page knows events get through");
        let _slot = st.queues.acquire(main(1), QueueRules::limit(1), 1, "m", 0, false).await.unwrap();
        assert_eq!(next().await, event);
        st.queues.close_changes();
        assert_eq!(next().await, None);
    }

    #[tokio::test]
    async fn dashboard_shows_open_connections() {
        let (st, app, cookie) = logged_in().await;
        let backend_id = crate::registry::add_backend(&st.db, "gpu", "http://x", None, true).await.unwrap();
        let key = crate::keys::create(&st.db, "webui", true, &[], None).await.unwrap();
        let key_id = crate::keys::authenticate(&st.db, &key).await.unwrap().unwrap().id;
        let (_, dash) = get_page(&app, "/admin", &cookie).await;
        assert!(dash.contains("hx-get=\"/admin/connections\""), "{dash}");
        assert!(!dash.contains("open connection"), "{dash}");

        let tunnel = st.tunnels.register(crate::tunnel::Peers {
            backend_id,
            key_id,
            model: Some("voice".into()),
            endpoint: "/v1/realtime".into(),
        });
        let (_, dash) = get_page(&app, "/admin", &cookie).await;
        assert!(dash.contains("1 open connection"), "{dash}");
        let (_, part) = get_page(&app, "/admin/connections", &cookie).await;
        for text in ["voice", "/v1/realtime", "webui", "gpu"] {
            assert!(part.contains(text), "{text}: {part}");
        }
        drop(tunnel);
        let (_, part) = get_page(&app, "/admin/connections", &cookie).await;
        assert!(part.contains("data-poll") && !part.contains("open connection"), "{part}");
    }

    #[tokio::test]
    async fn log_detail_shows_queue_time() {
        let (st, app, cookie) = logged_in().await;
        let id = ulid::Ulid::generate().to_string();
        st.log.send(crate::logstore::LogRecord {
            gpu: None,
            queue_ms: Some(1234),
            backend_id: None,
            upstream_name: None,
            id: id.clone(),
            ts: crate::db::now(),
            key_id: None,
            model: Some("m".into()),
            endpoint: "/v1/chat/completions".into(),
            status: 200,
            latency_ms: 2000,
            ttfb_ms: None,
            usage: crate::metering::Usage::default(),
            usage_source: "none",
            error: None,
            req_headers: "{}".into(),
            resp_headers: "{}".into(),
            req_body: Default::default(),
            resp_body: Default::default(),
        });
        for _ in 0..100 {
            let n: i64 =
                st.db.call(|c| Ok(c.query_row("SELECT count(*) FROM requests", [], |r| r.get(0))?)).await.unwrap();
            if n == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let (_, page) = get_page(&app, &format!("/admin/logs/{id}"), &cookie).await;
        assert!(page.contains("Queued 1234 ms"), "{page}");
    }

    #[tokio::test]
    async fn clearing_a_limit_releases_waiting_requests() {
        let (st, app, cookie) = logged_in().await;
        let b = crate::registry::add_backend(&st.db, "gpu", "http://x", None, true).await.unwrap();
        crate::registry::save_queues(&st.db, b, one_at_a_time()).await.unwrap();
        let _held = st.queues.acquire(main(b), QueueRules::limit(1), 1, "m", 0, false).await.unwrap();
        let q = st.queues.clone();
        let waiting =
            tokio::spawn(async move { q.acquire(main(b), QueueRules::limit(1), 2, "m", 0, false).await.is_ok() });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        post_form(&app, &format!("/admin/backends/{b}/queues"), "limit.0=", &cookie).await;
        let served = tokio::time::timeout(std::time::Duration::from_secs(1), waiting).await;
        assert!(served.expect("the waiter was released").unwrap());
    }

    /// A backend that has listed `a`, with no model rows.
    async fn listed_backend(st: &AppState) -> i64 {
        let b = crate::registry::add_backend(&st.db, "gpu1", "http://x", None, true).await.unwrap();
        st.db
            .call(move |c| Ok(c.execute(r#"UPDATE backends SET listed_models = '["a"]' WHERE id = ?1"#, [b])?))
            .await
            .unwrap();
        b
    }

    async fn models(st: &AppState) -> Vec<crate::registry::Model> {
        crate::registry::list_models(&st.db).await.unwrap()
    }

    #[tokio::test]
    async fn routes_page_lists_builtins_models_and_maps() {
        let (st, app, cookie) = logged_in().await;
        let b = crate::registry::add_backend(&st.db, "gpu1", "http://x", None, true).await.unwrap();
        crate::registry::add_model(&st.db, b, "qwen-up", "qwen-alias").await.unwrap();
        crate::routes::create_map(&st.db, "speech-map").await.unwrap();
        let (status, body) = get_page(&app, "/admin/routes", &cookie).await;
        assert_eq!(status, StatusCode::OK);
        for text in ["/infill", "/upstream/", "qwen-alias", "speech-map", "href=\"/admin/routes\""] {
            assert!(body.contains(text), "{text}: {body}");
        }
    }

    #[tokio::test]
    async fn backends_page_has_no_model_table() {
        let (st, app, cookie) = logged_in().await;
        let b = crate::registry::add_backend(&st.db, "gpu1", "http://x", None, true).await.unwrap();
        crate::registry::add_model(&st.db, b, "m", "m").await.unwrap();
        let (status, body) = get_page(&app, "/admin/backends", &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("name=\"alias\""), "{body}");
    }

    #[tokio::test]
    async fn assign_and_clear_route_map() {
        let (st, app, cookie) = logged_in().await;
        let b = listed_backend(&st).await;
        let m = crate::registry::add_model(&st.db, b, "a", "a").await.unwrap();
        let map = crate::routes::create_map(&st.db, "speech").await.unwrap();
        let path = format!("/admin/models/{m}/route-map");
        let assign = format!("custom_map=on&route_map_id={map}");

        let (status, body) = post_form(&app, &path, &assign, &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(models(&st).await[0].route_map_id, Some(map));
        assert!(body.contains(&format!("<option value=\"{map}\" selected>speech</option>")), "{body}");

        // The hidden select is submitted too: without the checkbox it clears.
        let (status, _) = post_form(&app, &path, &format!("route_map_id={map}"), &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(models(&st).await[0].route_map_id, None);

        post_form(&app, &path, &assign, &cookie).await;
        post_form(&app, &path, "route_map_id=", &cookie).await;
        assert_eq!(models(&st).await[0].route_map_id, None);

        let (status, body) = post_form(&app, &path, "custom_map=on&route_map_id=999", &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("route mapping does not exist"), "{body}");
    }

    #[tokio::test]
    async fn row_with_a_conversion() {
        let (st, app, cookie) = logged_in().await;
        let map = crate::routes::create_map(&st.db, "decide").await.unwrap();
        let path = format!("/admin/route-maps/{map}/rows");
        let row = "exposed=%2Fv1%2Fdecisions&backend=%2Fv1%2Fsystemone";

        let (_, body) = post_form(&app, &path, &format!("{row}&convert=nonsense"), &cookie).await;
        assert!(body.contains("unknown conversion nonsense"), "{body}");
        let (_, body) = post_form(&app, &path, &format!("{row}&convert=decisions-systemone"), &cookie).await;
        assert!(body.contains("<td>OpenAI Decisions → System One</td>"), "{body}");
        let rows = &crate::routes::list_maps(&st.db).await.unwrap()[0].rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].convert, Some(crate::convert::Conversion::DecisionsToSystemOne));
    }

    #[tokio::test]
    async fn bad_row_is_reported_inline() {
        let (st, app, cookie) = logged_in().await;
        let map = crate::routes::create_map(&st.db, "speech").await.unwrap();
        let (status, body) =
            post_form(&app, &format!("/admin/route-maps/{map}/rows"), "exposed=%2Fadmin%2Fx&backend=%2Fx", &cookie)
                .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("/admin belongs to inginx and cannot be mapped"), "{body}");
        assert!(crate::routes::list_maps(&st.db).await.unwrap()[0].rows.is_empty());
    }

    #[tokio::test]
    async fn add_manual_model_from_listed_names() {
        let (st, app, cookie) = logged_in().await;
        let b = listed_backend(&st).await;
        let (status, _) = post_form(&app, "/admin/models", &format!("alias=mine&target={b}%3Aa"), &cookie).await;
        assert_eq!(status, StatusCode::OK);
        let rows = models(&st).await;
        assert_eq!(rows.len(), 1);
        assert!(rows[0].manual && rows[0].alias == "mine" && rows[0].upstream_name == "a");

        let (status, body) = post_form(&app, "/admin/models", &format!("alias=no&target={b}%3Az"), &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("does not list a model named z"), "{body}");
        assert_eq!(models(&st).await.len(), 1);
    }

    #[tokio::test]
    async fn model_row_buttons_name_their_model() {
        let (st, app, cookie) = logged_in().await;
        let b = listed_backend(&st).await;
        crate::registry::add_manual_model(&st.db, b, "a", "mine", None).await.unwrap();
        crate::routes::create_map(&st.db, "speech").await.unwrap();
        let (_, body) = get_page(&app, "/admin/routes", &cookie).await;
        for label in ["Save alias of mine", "Save route mapping of mine", "Disable mine", "Delete mine"] {
            assert!(body.contains(&format!("aria-label=\"{label}\"")), "{label}: {body}");
        }
    }

    #[tokio::test]
    async fn suspended_badge_shows_reason() {
        let (st, app, cookie) = logged_in().await;
        let b = listed_backend(&st).await;
        crate::registry::add_model(&st.db, b, "a", "a").await.unwrap();
        st.db.call(|c| Ok(c.execute("UPDATE models SET suspended = 'the reason text'", [])?)).await.unwrap();
        let (_, body) = get_page(&app, "/admin/routes", &cookie).await;
        assert!(body.contains(">suspended</span>"), "{body}");
        assert!(body.contains("the reason text"), "{body}");
    }

    #[tokio::test]
    async fn cost_settings_save_validate_and_reset() {
        use crate::cost::{rates, Rates};
        let (st, app, cookie) = logged_in().await;
        let save = |form: &'static str| post_form(&app, "/admin/settings/cost", form, &cookie);

        assert_eq!(save("gpu_watts=300&electricity_price_kwh=0,30").await.0, StatusCode::SEE_OTHER);
        let saved = Rates { watts: 300.0, price_kwh: 0.3 };
        assert_eq!(rates(&st.db).await.unwrap(), saved);
        let (_, page) = get_page(&app, "/admin/settings", &cookie).await;
        assert!(page.contains("Inference cost") && page.contains("value=\"300\""), "{page}");

        for bad in ["0", "-1", "NaN"] {
            for form in [
                format!("gpu_watts={bad}&electricity_price_kwh=0.5"),
                format!("gpu_watts=100&electricity_price_kwh={bad}"),
            ] {
                let (status, _) = post_form(&app, "/admin/settings/cost", &form, &cookie).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{form}");
                assert_eq!(rates(&st.db).await.unwrap(), saved, "{form}");
            }
        }

        assert_eq!(save("gpu_watts=&electricity_price_kwh=").await.0, StatusCode::SEE_OTHER);
        assert_eq!(rates(&st.db).await.unwrap(), Rates::default());
    }

    #[tokio::test]
    async fn backend_cost_type_is_saved_and_checked() {
        use crate::cost::{Costs, Pricing, TokenPrices};
        let (st, app, cookie) = logged_in().await;
        let b = crate::registry::add_backend(&st.db, "api", "http://x", None, true).await.unwrap();
        crate::registry::add_model(&st.db, b, "org/big.v1", "big").await.unwrap();
        let url = format!("/admin/backends/{b}/cost");
        let costs = || async { Costs::load(&st.db).await.unwrap() };

        let form = "cost_type=tokens&price_input=0,5&price_cached=&price_output=2\
            &price_input.org%2Fbig.v1=3&price_cached.org%2Fbig.v1=0.3\
            &price_cache_write.org%2Fbig.v1=3.75&price_cache_write_1h.org%2Fbig.v1=6&price_output.org%2Fbig.v1=15";
        let (_, page) = post_form(&app, &url, form, &cookie).await;
        assert!(page.contains("Cost: Price per token"), "{page}");
        let default = Pricing::Tokens(TokenPrices { input: 0.5, output: 2.0, ..Default::default() });
        let own = Pricing::Tokens(TokenPrices {
            input: 3.0,
            cached: Some(0.3),
            cache_write: Some(3.75),
            cache_write_1h: Some(6.0),
            output: 15.0,
        });
        assert_eq!(costs().await.pricing(Some(b), Some("other")), default);
        assert_eq!(costs().await.pricing(Some(b), Some("org/big.v1")), own);

        for (bad, message) in [
            ("cost_type=tokens&price_input=1&price_output=", "All models need an input and an output price."),
            ("cost_type=tokens&price_input=-1&price_output=1", "Prices must be numbers of zero or more."),
            (
                "cost_type=tokens&price_input=1&price_output=1&price_cached.m=1",
                "m needs an input and an output price, or none.",
            ),
            ("cost_type=gold", "Unknown cost type."),
        ] {
            let (_, page) = post_form(&app, &url, bad, &cookie).await;
            assert!(page.contains(message), "{bad}: {page}");
            assert_eq!(costs().await.backend(b), default, "{bad}");
        }

        post_form(&app, &url, "cost_type=flat&price_input=&price_output=", &cookie).await;
        assert_eq!(costs().await.pricing(Some(b), Some("org/big.v1")), Pricing::Flat);
        post_form(&app, &url, "cost_type=electricity", &cookie).await;
        assert!(costs().await.only_electricity());
    }

    #[tokio::test]
    async fn log_shows_the_cost_of_each_type() {
        use crate::cost::{save_pricing, Pricing, TokenPrices};
        let (st, app, cookie) = logged_in().await;
        let b = crate::registry::add_backend(&st.db, "api", "http://x", None, true).await.unwrap();
        // Logged without a backend, as before it was recorded.
        crate::registry::add_model(&st.db, b, "up", "m").await.unwrap();
        log_request(&st, "01A", 200, "upstream").await;
        log_request(&st, "01B", 200, "estimated").await;
        let page = |path: &'static str| get_page(&app, path, &cookie);
        assert!(page("/admin/logs/01A").await.1.contains("electricity cost · GPU time"));

        let prices = TokenPrices { input: 1000.0, output: 5000.0, ..Default::default() };
        save_pricing(&st.db, b, Pricing::Tokens(prices), Default::default()).await.unwrap();
        let (_, html) = page("/admin/logs/01A").await;
        assert!(html.contains(">0.11<") && html.contains("token cost") && !html.contains("GPU time"), "{html}");
        let (_, html) = page("/admin/logs").await;
        assert_eq!(html.matches(">0.11<").count(), 1, "an estimated count has no cost: {html}");

        save_pricing(&st.db, b, Pricing::Flat, Default::default()).await.unwrap();
        let (_, html) = page("/admin/logs/01A").await;
        assert!(html.contains("flat fee") && !html.contains("GPU time"), "{html}");
    }

    #[tokio::test]
    async fn dashboard_and_key_page_show_cost_and_speed() {
        let (st, app, cookie) = logged_in().await;
        // Usage from before GPU time was measured.
        st.db
            .call(|c| {
                let hour = crate::db::now() / 3600 * 3600;
                c.execute(
                    "INSERT INTO usage_hourly (key_id, model, hour, n_requests, prompt_tokens, completion_tokens)
                     VALUES (1, 'no-such-model', ?1, 4, 1000000, 1000000)",
                    [hour],
                )?;
                c.execute(
                    "INSERT OR IGNORE INTO api_keys (id, name, key_hash, key_prefix, all_models, created_at)
                     VALUES (1, 'k', 'h', 'p', 1, 0)",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        for path in ["/admin", "/admin/keys/1"] {
            let (status, page) = get_page(&app, path, &cookie).await;
            assert_eq!(status, StatusCode::OK);
            for want in ["GPU time", "chart-cost", "no-such-model", "250 W", "—"] {
                assert!(page.contains(want), "{path} lacks {want}: {page}");
            }
        }
        st.db
            .call(|c| {
                Ok(c.execute(
                    "UPDATE usage_hourly SET gpu_ms = 7560000, cmp_gpu_ms = 7560000, cmp_prompt_tokens = 1000000,
                        cmp_completion_tokens = 1000000, split_prompt_ms = 3600000, split_output_ms = 3960000,
                        split_prompt_tokens = 1000000, split_completion_tokens = 1000000,
                        first_token_sum_ms = 1400, first_token_n = 1, gen_sum_ms = 1000, gen_tokens = 38",
                    [],
                )?)
            })
            .await
            .unwrap();
        for path in ["/admin", "/admin/keys/1"] {
            let (_, page) = get_page(&app, path, &cookie).await;
            // cost, in, out, combined, GPU time, tok/s, first token
            for want in [">0.19<", ">0.092<", ">0.10<", ">0.097<", ">2.1 h<", ">38.0<", ">1.4 s<"] {
                assert!(page.contains(want), "{path} lacks {want}: {page}");
            }
        }
        let (_, stats) = get_page(&app, "/admin/api/stats?range=24h", &cookie).await;
        let stats: serde_json::Value = serde_json::from_str(&stats).unwrap();
        assert!(stats["cost"].as_array().unwrap().iter().any(|v| v.as_f64().unwrap() > 0.19), "{stats}");
    }

    /// Logs a request straight into the database.
    async fn log_request(st: &AppState, id: &str, status: u16, source: &'static str) {
        use crate::logstore::tests::{chat_rec, log};
        let empty = serde_json::json!({});
        let rec = chat_rec(id, crate::db::now(), 1, status, empty.clone(), empty);
        let gpu = crate::gpu::Measured {
            prompt_ms: 100,
            output_ms: 400,
            unsplit_ms: 0,
            first_token_ms: Some(80),
            gen_ms: Some(500),
        };
        let usage = crate::metering::Usage { prompt_tokens: 10, completion_tokens: 20, ..Default::default() };
        log(&st.db, crate::logstore::LogRecord { usage, usage_source: source, gpu: Some(gpu), ..rec }).await;
    }

    /// The URL the live table polls, if it is live.
    fn poll_url(html: &str) -> Option<String> {
        let rest = html.split_once("hx-get=\"")?.1;
        Some(rest.split_once('"')?.0.replace("&amp;", "&"))
    }

    #[tokio::test]
    async fn live_rows_answer_only_when_changed() {
        let (st, app, cookie) = logged_in().await;
        log_request(&st, "01A", 200, "upstream").await;
        let (_, page) = get_page(&app, "/admin/logs", &cookie).await;
        let url = poll_url(&page).expect("the newest page is live");
        assert_eq!(get_page(&app, &url, &cookie).await, (StatusCode::NO_CONTENT, String::new()));

        log_request(&st, "01B", 200, "upstream").await;
        let (status, rows) = get_page(&app, &url, &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert!(rows.starts_with("<tbody"), "{rows}");
        assert!(rows.find("/admin/logs/01B").unwrap() < rows.find("/admin/logs/01A").unwrap(), "{rows}");
        let next = poll_url(&rows).unwrap();
        assert_ne!(next, url);
        assert_eq!(get_page(&app, &next, &cookie).await.0, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn live_rows_keep_filters() {
        let (st, app, cookie) = logged_in().await;
        let (_, page) = get_page(&app, "/admin/logs?status=5xx&model=m", &cookie).await;
        let url = poll_url(&page).unwrap();
        log_request(&st, "01A", 200, "upstream").await;
        assert_eq!(get_page(&app, &url, &cookie).await.0, StatusCode::NO_CONTENT);
        log_request(&st, "01B", 502, "upstream").await;
        let (status, rows) = get_page(&app, &url, &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert!(rows.contains("/admin/logs/01B") && !rows.contains("/admin/logs/01A"), "{rows}");
    }

    #[tokio::test]
    async fn an_empty_key_means_any_wherever_a_key_is_a_filter() {
        let (_st, app, cookie) = logged_in().await;
        for path in [
            "/admin/tools?range=24h&key=&model=",
            "/admin/tools/some_tool?range=24h&key=&model=",
            "/admin/export?format=native&key=&model=",
            "/admin/api/stats?range=24h&key_id=&model=",
        ] {
            let (status, body) = get_page(&app, path, &cookie).await;
            assert_eq!(status, StatusCode::OK, "{path}: {body}");
        }
        let (status, _) = get_page(&app, "/admin/tools?key=abc", &cookie).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn empty_filter_fields_mean_any() {
        let (st, app, cookie) = logged_in().await;
        log_request(&st, "01A", 200, "upstream").await;
        log_request(&st, "01B", 502, "upstream").await;
        // What the browser sends for a form with only the status chosen.
        let (status, page) = get_page(&app, "/admin/logs?key=&model=&status=5xx&from=&to=", &cookie).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert!(page.contains("/admin/logs/01B") && !page.contains("/admin/logs/01A"), "{page}");
        assert!(poll_url(&page).is_some());
    }

    #[tokio::test]
    async fn only_the_newest_open_ended_page_is_live() {
        let (_, app, cookie) = logged_in().await;
        for (query, live) in [("", true), ("?from=2026-01-01", true), ("?page=1", false), ("?to=2026-01-01", false)] {
            let (_, page) = get_page(&app, &format!("/admin/logs{query}"), &cookie).await;
            assert_eq!(poll_url(&page).is_some(), live, "{query}");
            assert_eq!(page.contains("data-live-toggle"), live, "{query}");
        }
    }

    #[tokio::test]
    async fn expired_session_redirects_htmx_as_a_whole() {
        let (_, app, _) = logged_in().await;
        let req = |htmx: bool| {
            let mut b = axum::http::Request::builder().uri("/admin/logs/rows");
            if htmx {
                b = b.header("HX-Request", "true");
            }
            app.clone().oneshot(b.body(axum::body::Body::empty()).unwrap())
        };
        let r = req(true).await.unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(r.headers()["HX-Redirect"], "/admin/login");
        assert!(axum::body::to_bytes(r.into_body(), 1024).await.unwrap().is_empty());
        let r = req(false).await.unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
        assert_eq!(r.headers()[header::LOCATION], "/admin/login");
    }

    #[tokio::test]
    async fn log_shows_speed_and_cost() {
        let (st, app, cookie) = logged_in().await;
        log_request(&st, "01A", 200, "upstream").await;
        // 500 ms at 250 W and 0.37 per kWh.
        let cost = ">0.000013<";
        for path in ["/admin/logs", "/admin/logs/01A"] {
            let (_, page) = get_page(&app, path, &cookie).await;
            for want in ["40.0", "80 ms", cost] {
                assert!(page.contains(want), "{path} lacks {want}: {page}");
            }
        }
        let (_, detail) = get_page(&app, "/admin/logs/01A", &cookie).await;
        assert!(detail.contains("input 100 ms") && detail.contains("output 400 ms"), "{detail}");

        log_request(&st, "01B", 200, "estimated").await;
        let (_, page) = get_page(&app, "/admin/logs/01B", &cookie).await;
        assert!(page.contains(cost) && !page.contains("40.0"), "{page}");
    }

    #[tokio::test]
    async fn own_assets_are_linked_by_version() {
        let (_, app, cookie) = logged_in().await;
        let (_, page) = get_page(&app, "/admin", &cookie).await;
        for file in ["app.css", "app.js", "dashboard.js"] {
            let want = format!("/admin/assets/{file}?v={}\"", env!("CARGO_PKG_VERSION"));
            assert!(page.contains(&want), "{want}");
        }
    }

    async fn add_key(st: &AppState, id: i64, name: &'static str, revoked_days_ago: Option<i64>) {
        let revoked = revoked_days_ago.map(|d| crate::db::now() - d * 86_400);
        st.db
            .call(move |c| {
                Ok(c.execute(
                    "INSERT INTO api_keys (id, name, key_hash, key_prefix, all_models, created_at, revoked_at)
                     VALUES (?1, ?2, ?2, 'p', 1, 0, ?3)",
                    (id, name, revoked),
                )?)
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn keys_revoked_over_30_days_ago_leave_the_keys_page() {
        let (st, app, cookie) = logged_in().await;
        add_key(&st, 11, "still-active", None).await;
        add_key(&st, 12, "revoked-lately", Some(29)).await;
        add_key(&st, 13, "revoked-long-ago", Some(31)).await;
        let (_, page) = get_page(&app, "/admin/keys", &cookie).await;
        assert!(page.contains("still-active") && page.contains("revoked-lately"), "{page}");
        assert!(!page.contains("revoked-long-ago"), "{page}");
        // The log can still be narrowed to it.
        let (_, page) = get_page(&app, "/admin/logs", &cookie).await;
        assert!(page.contains("revoked-long-ago"), "{page}");
    }

    #[tokio::test]
    async fn keys_page_shows_when_a_key_was_last_used() {
        use crate::logstore::tests::{chat_rec, log};
        let (st, app, cookie) = logged_in().await;
        for (id, name) in [(11, "logged"), (12, "pruned"), (13, "unused")] {
            add_key(&st, id, name, None).await;
        }
        let empty = serde_json::json!({});
        // 2026-01-02 03:04 and 05:06 UTC; the second one's log row is pruned.
        for (id, key, ts) in [("A", 11, 1_767_323_040), ("B", 12, 1_767_330_360)] {
            log(&st.db, chat_rec(id, ts, key, 200, empty.clone(), empty.clone())).await;
        }
        st.db.call(|c| Ok(c.execute("DELETE FROM requests WHERE id = 'B'", [])?)).await.unwrap();
        let (_, page) = get_page(&app, "/admin/keys", &cookie).await;
        assert!(page.contains("Last used"), "{page}");
        let row = |id: i64| {
            let from = page.find(&format!("data-href=\"/admin/keys/{id}\"")).unwrap();
            page[from..].split("</tr>").next().unwrap().to_string()
        };
        assert!(row(11).contains("data-sort=\"1767323040\">2026-01-02 03:04<"), "{}", row(11));
        assert!(row(12).contains(">2026-01-02 05:00<"), "{}", row(12));
        assert!(row(13).contains(">never<"), "{}", row(13));
    }

    #[tokio::test]
    async fn favicon_follows_the_system_theme() {
        let (_, app, cookie) = logged_in().await;
        let (_, page) = get_page(&app, "/admin", &cookie).await;
        for (file, scheme) in [("logo.svg", "light"), ("logo-dark.svg", "dark")] {
            assert!(
                page.contains(&format!(
                    "href=\"/admin/assets/{file}\" type=\"image/svg+xml\" media=\"(prefers-color-scheme: {scheme})\""
                )),
                "{file}"
            );
        }
        let (status, svg) = get_page(&app, "/admin/assets/logo-dark.svg", "").await;
        assert_eq!(status, StatusCode::OK);
        assert!(svg.contains("#e2e4ec") && !svg.contains("currentColor"), "{svg}");
    }
}
