#![allow(clippy::unwrap_used, clippy::expect_used)]

use inginx::queue::{BackendQueues, ModelQueue, QueueId, QueueRules};
use inginx::{db::Db, keys, logstore, proxy, registry, routes};
use std::net::SocketAddr;

async fn spawn_app(app: axum::Router) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

/// Mimics llama.cpp: streams SSE when `stream:true`, and emits the final
/// usage chunk only when `stream_options.include_usage` was requested.
async fn mock_chat(axum::Json(body): axum::Json<serde_json::Value>) -> axum::response::Response {
    use axum::response::IntoResponse;
    if body["stream"].as_bool() != Some(true) {
        return axum::Json(serde_json::json!({
            // A real backend answers with its own model name.
            "model": body["model"],
            "choices":[{"message":{"role":"assistant","content":"hi"}}],
            "usage":{"prompt_tokens":3,"completion_tokens":2,"prompt_tokens_details":{"cached_tokens":1}}
        }))
        .into_response();
    }
    let include_usage = body["stream_options"]["include_usage"].as_bool() == Some(true);
    let model = body["model"].as_str().unwrap_or("").to_string();
    let mut events: Vec<String> = vec![
        format!("data: {{\"model\":\"{model}\",\"choices\":[{{\"delta\":{{\"content\":\"He\"}}}}]}}\n\n"),
        format!("data: {{\"model\":\"{model}\",\"choices\":[{{\"delta\":{{\"content\":\"llo\"}}}}]}}\n\n"),
        format!("data: {{\"model\":\"{model}\",\"choices\":[{{\"delta\":{{\"content\":\"!\"}}}}]}}\n\n"),
    ];
    if include_usage {
        events.push("data: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":3}}\n\n".into());
    }
    events.push("data: [DONE]\n\n".into());
    use futures_util::StreamExt;
    let stream = futures_util::stream::iter(events).then(|e| async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        Ok::<_, std::convert::Infallible>(e)
    });
    axum::response::Response::builder()
        .header("content-type", "text/event-stream")
        .body(axum::body::Body::from_stream(stream))
        .unwrap()
}

/// Never answers. Stands in for a backend that accepted the request and then
/// went quiet — llama-swap with a model that failed to start.
async fn mock_hang() -> axum::response::Response {
    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
    axum::response::Response::new(axum::body::Body::empty())
}

/// 502 with a plain-text body the first time, 200 after that: a model swapper
/// reporting a swap in progress and then succeeding.
async fn mock_flaky(
    axum::extract::State(hits): axum::extract::State<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let n = hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    if n == 0 {
        return (
            axum::http::StatusCode::BAD_GATEWAY,
            "unable to start process: process was already starting but wound up in state stopped",
        )
            .into_response();
    }
    axum::Json(serde_json::json!({
        "choices":[{"message":{"content":"second try"}}],
        "usage":{"prompt_tokens":1,"completion_tokens":1}
    }))
    .into_response()
}

async fn spawn_mock_upstream() -> SocketAddr {
    use axum::{routing::get, routing::post, Json, Router};
    let flaky_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let slow_hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let app = Router::new()
        .route("/chat/completions", post(mock_chat))
        .route("/hang", post(mock_hang).get(mock_hang))
        .route("/tokenize", post(mock_hang))
        .route(
            "/slow",
            post({
                let hits = slow_hits.clone();
                move || async move {
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    Json(serde_json::json!({"ok": true}))
                }
            }),
        )
        .route(
            "/slow-hits",
            get({
                let hits = slow_hits.clone();
                move || async move { hits.load(std::sync::atomic::Ordering::SeqCst).to_string() }
            }),
        )
        // One chunk, then silence: a stream that stalls mid-flight.
        .route(
            "/stall",
            post(|| async {
                use futures_util::StreamExt;
                let stream = futures_util::stream::iter(vec![
                    "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".to_string(),
                ])
                .chain(futures_util::stream::once(async {
                    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    String::new()
                }))
                .map(Ok::<_, std::convert::Infallible>);
                axum::response::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from_stream(stream))
                    .unwrap()
            }),
        )
        .route("/flaky", post(mock_flaky).with_state(flaky_hits))
        .route(
            "/broken",
            post(|| async {
                (
                    axum::http::StatusCode::BAD_GATEWAY,
                    "unable to start process: process was already starting but wound up in state stopped",
                )
            }),
        )
        // Reports the model it was asked for, the way llama-swap would fail
        // on one it does not know.
        .route(
            "/audio/transcriptions",
            post(|body: axum::body::Bytes| async move {
                let text = String::from_utf8_lossy(&body);
                let model = text
                    .split_once("name=\"model\"")
                    .and_then(|(_, rest)| rest.split_once("\r\n\r\n"))
                    .and_then(|(_, v)| v.split("\r\n").next())
                    .unwrap_or("")
                    .to_string();
                Json(serde_json::json!({"text": "hello", "model_seen": model}))
            }),
        )
        // Reports the headers it received, so a test can assert what survived
        // the hop.
        .route(
            "/echo-headers",
            post(|headers: axum::http::HeaderMap| async move {
                let m: serde_json::Map<String, serde_json::Value> = headers
                    .iter()
                    .map(|(k, v)| (k.to_string(), serde_json::Value::String(v.to_str().unwrap_or("").to_string())))
                    .collect();
                Json(serde_json::Value::Object(m))
            }),
        )
        // Decision-model endpoints (OpenAI Decisions, System One): typed
        // answers, usage reported as input tokens only.
        .route(
            "/decisions",
            post(|Json(b): Json<serde_json::Value>| async move {
                Json(serde_json::json!({
                    "model": b["model"],
                    "model_seen": b["model"],
                    "answers": [{"type": "predicate", "probability": 0.93}],
                    "usage": {"input_tokens": 11}
                }))
            }),
        )
        .route(
            "/systemone",
            post(|Json(b): Json<serde_json::Value>| async move {
                Json(serde_json::json!({
                    "model_seen": b.get("model"),
                    "answers": {"is_spam": {"probability": 0.02}}
                }))
            }),
        )
        .route("/models", get(|| async { Json(serde_json::json!({"data":[{"id":"m-upstream"}]})) }))
        .route(
            "/audio/speech",
            post(|| async {
                axum::response::Response::builder()
                    .header("content-type", "audio/wav")
                    .body(axum::body::Body::from(&b"RIFFfakewavdata"[..]))
                    .unwrap()
            }),
        )
        .route("/echo", post(|body: String| async move { format!("echoed:{body}") }));
    spawn_app(app).await
}

struct Ctx {
    db: Db,
    inginx: SocketAddr,
    key: String,
}

/// Backend pointed at the mock upstream, model alias "m" -> "m-upstream",
/// one all-models API key.
async fn setup() -> Ctx {
    setup_with(|_| {}).await
}

/// `setup`, with a chance to change the proxy's knobs before it is served.
async fn setup_with(tweak: impl FnOnce(&mut proxy::AppState)) -> Ctx {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("t.db")).unwrap();
    std::mem::forget(dir);
    let upstream = spawn_mock_upstream().await;
    let b = registry::add_backend(&db, "mock", &format!("http://{upstream}"), None, true).await.unwrap();
    registry::add_model(&db, b, "m-upstream", "m").await.unwrap();
    let key = keys::create(&db, "test", true, &[], None).await.unwrap();
    let mut state = proxy::AppState::for_test(db.clone(), logstore::spawn_writer(db.clone()), reqwest::Client::new());
    tweak(&mut state);
    let inginx = spawn_app(proxy::router(state)).await;
    Ctx { db, inginx, key }
}

async fn wait_for_rows(db: &Db, n: i64) {
    for _ in 0..200 {
        let count: i64 =
            db.call(|c| Ok(c.query_row("SELECT count(*) FROM requests", [], |r| r.get(0))?)).await.unwrap();
        if count >= n {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {n} log rows");
}

#[tokio::test]
async fn chat_roundtrip_metered_and_logged() {
    let ctx = setup().await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({"model":"m","messages":[{"role":"user","content":"hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let v: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(v["choices"][0]["message"]["content"], "hi");
    wait_for_rows(&ctx.db, 1).await;
    let (pt, ct, src, model): (i64, i64, String, String) = ctx
        .db
        .call(|c| {
            Ok(c.query_row("SELECT prompt_tokens, completion_tokens, usage_source, model FROM requests", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?)
        })
        .await
        .unwrap();
    assert_eq!((pt, ct), (3, 2));
    assert_eq!(src, "upstream");
    assert_eq!(model, "m");
    let served = |table: &'static str, cached: &'static str| {
        ctx.db.call(move |c| {
            let sql = format!(
                "SELECT b.name, t.upstream_name, t.{cached} FROM {table} t JOIN backends b ON b.id = t.backend_id"
            );
            Ok(c.query_row(&sql, [], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))?)
        })
    };
    let want = ("mock".to_string(), "m-upstream".to_string(), 1);
    assert_eq!(served("requests", "cached_tokens").await.unwrap(), want);
    assert_eq!(served("usage_hourly", "cmp_cached_tokens").await.unwrap(), want);
}

#[tokio::test]
async fn stream_passthrough_suppresses_injected_usage() {
    let ctx = setup().await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({"model":"m","stream":true,"messages":[{"role":"user","content":"hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(body.contains("data: [DONE]"), "body: {body}");
    assert!(body.contains("\"He\"") && body.contains("\"llo\""), "chunks must be forwarded: {body}");
    assert!(!body.contains("\"usage\""), "injected usage chunk must be suppressed: {body}");
    wait_for_rows(&ctx.db, 1).await;
    let (pt, ct, src): (i64, i64, String) = ctx
        .db
        .call(|c| {
            Ok(c.query_row("SELECT prompt_tokens, completion_tokens, usage_source FROM requests", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?)
        })
        .await
        .unwrap();
    assert_eq!((pt, ct), (11, 3));
    assert_eq!(src, "upstream");
}

#[tokio::test]
async fn stream_forwards_usage_when_client_asked() {
    let ctx = setup().await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({
            "model":"m","stream":true,
            "stream_options":{"include_usage":true},
            "messages":[{"role":"user","content":"hello"}]
        }))
        .send()
        .await
        .unwrap();
    let body = resp.text().await.unwrap();
    assert!(body.contains("\"usage\""), "client asked for usage: {body}");
    assert!(body.contains("data: [DONE]"));
}

#[tokio::test]
async fn client_disconnect_still_logs() {
    use futures_util::StreamExt;
    let ctx = setup().await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({"model":"m","stream":true,"messages":[{"role":"user","content":"hello"}]}))
        .send()
        .await
        .unwrap();
    let mut stream = resp.bytes_stream();
    let _first = stream.next().await.unwrap().unwrap();
    drop(stream); // client walks away mid-stream

    for _ in 0..300 {
        let err: Option<String> = ctx
            .db
            .call(|c| Ok(c.query_row("SELECT error FROM requests LIMIT 1", [], |r| r.get(0)).ok()))
            .await
            .unwrap();
        if err.as_deref() == Some("client_disconnected") {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("no client_disconnected log row appeared");
}

#[tokio::test]
async fn bad_key_401_openai_shape() {
    let ctx = setup().await;
    for auth in [None, Some("igx_definitelywrong")] {
        let mut req = reqwest::Client::new()
            .post(format!("http://{}/v1/chat/completions", ctx.inginx))
            .json(&serde_json::json!({"model":"m","messages":[]}));
        if let Some(a) = auth {
            req = req.bearer_auth(a);
        }
        let resp = req.send().await.unwrap();
        assert_eq!(resp.status(), 401);
        let v: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(v["error"]["code"], "invalid_api_key");
    }
}

#[tokio::test]
async fn unknown_model_404() {
    let ctx = setup().await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({"model":"ghost","messages":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
    let v: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(v["error"]["code"], "model_not_found");
}

#[tokio::test]
async fn tts_binary_response_estimated_usage() {
    let ctx = setup().await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/audio/speech", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({"model":"m","input":"Hello world, please speak this.","voice":"alloy"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers().get("content-type").unwrap(), "audio/wav");
    let body = resp.bytes().await.unwrap();
    assert_eq!(&body[..], b"RIFFfakewavdata");
    wait_for_rows(&ctx.db, 1).await;
    let (pt, ct, src): (i64, i64, String) = ctx
        .db
        .call(|c| {
            Ok(c.query_row("SELECT prompt_tokens, completion_tokens, usage_source FROM requests", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?)
        })
        .await
        .unwrap();
    assert!(pt > 0, "prompt tokens estimated from input text");
    assert_eq!(ct, 0);
    assert_eq!(src, "estimated");
}

#[tokio::test]
async fn unknown_path_passthrough_to_default_backend() {
    let ctx = setup().await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/echo", ctx.inginx))
        .bearer_auth(&ctx.key)
        .body("ping")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "echoed:ping");
    wait_for_rows(&ctx.db, 1).await;
    let endpoint: String =
        ctx.db.call(|c| Ok(c.query_row("SELECT endpoint FROM requests", [], |r| r.get(0))?)).await.unwrap();
    assert_eq!(endpoint, "/v1/echo");
}

#[tokio::test]
async fn unreachable_backend_502_openai_shape() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("t.db")).unwrap();
    std::mem::forget(dir);
    // port from a listener we immediately drop -> nothing listens there
    let dead_addr = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let b = registry::add_backend(&db, "dead", &format!("http://{dead_addr}"), None, true).await.unwrap();
    registry::add_model(&db, b, "dead-m", "dead-m").await.unwrap();
    let key = keys::create(&db, "k", true, &[], None).await.unwrap();
    let state = proxy::AppState::for_test(db.clone(), logstore::spawn_writer(db.clone()), reqwest::Client::new());
    let inginx = spawn_app(proxy::router(state)).await;

    let resp = reqwest::Client::new()
        .post(format!("http://{inginx}/v1/chat/completions"))
        .bearer_auth(&key)
        .json(&serde_json::json!({"model":"dead-m","messages":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 502);
    let v: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(v["error"]["code"], "upstream_unreachable");
    wait_for_rows(&db, 1).await;
    let err: Option<String> =
        db.call(|c| Ok(c.query_row("SELECT error FROM requests", [], |r| r.get(0))?)).await.unwrap();
    assert!(err.unwrap().contains("unreachable"));
}

#[tokio::test]
async fn merged_listener_serves_api_and_admin() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("t.db")).unwrap();
    std::mem::forget(dir);
    let state = proxy::AppState::for_test(db.clone(), logstore::spawn_writer(db.clone()), reqwest::Client::new());
    let app = proxy::router(state.clone()).merge(inginx::admin::router(state));
    let addr = spawn_app(app).await;
    let client = reqwest::Client::new();
    // admin login page renders
    let r = client.get(format!("http://{addr}/admin/login")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.text().await.unwrap().contains("Sign in"));
    // API answers on the same port (401 without key, OpenAI shape)
    let r = client.get(format!("http://{addr}/v1/models")).send().await.unwrap();
    assert_eq!(r.status(), 401);
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(v["error"]["code"], "invalid_api_key");
}

#[tokio::test]
async fn models_filtered_per_key() {
    let ctx = setup().await;
    // second model the limited key cannot use
    let backends = registry::list_backends(&ctx.db).await.unwrap();
    registry::add_model(&ctx.db, backends[0].id, "other-upstream", "other").await.unwrap();
    let models = registry::list_models(&ctx.db).await.unwrap();
    let m_id = models.iter().find(|m| m.alias == "m").unwrap().id;
    let limited = keys::create(&ctx.db, "limited", false, &[m_id], None).await.unwrap();

    let v: serde_json::Value = reqwest::Client::new()
        .get(format!("http://{}/v1/models", ctx.inginx))
        .bearer_auth(&limited)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ids: Vec<&str> = v["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!(ids, vec!["m"]);

    let v: serde_json::Value = reqwest::Client::new()
        .get(format!("http://{}/v1/models", ctx.inginx))
        .bearer_auth(&ctx.key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["data"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn hung_backend_times_out_and_is_logged() {
    // The failure this was written for: the backend takes the request and
    // never answers. Before the timeout the request hung until the client
    // gave up and — because the log row is written after the response — left
    // no trace at all.
    let ctx = setup_with(|st| {
        st.upstream_timeout = Some(std::time::Duration::from_millis(300));
        st.upstream_retry_on_5xx = false;
    })
    .await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/hang", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({"model":"m"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 504);
    let v: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(v["error"]["code"], "upstream_timeout");

    wait_for_rows(&ctx.db, 1).await;
    let (status, error): (i64, String) = ctx
        .db
        .call(|c| Ok(c.query_row("SELECT status, error FROM requests", [], |r| Ok((r.get(0)?, r.get(1)?)))?))
        .await
        .unwrap();
    assert_eq!(status, 504);
    assert!(error.contains("did not respond"), "{error}");
}

#[tokio::test]
async fn swap_in_progress_502_is_retried_once() {
    let ctx = setup().await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/flaky", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({"model":"m"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let v: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(v["choices"][0]["message"]["content"], "second try");
}

#[tokio::test]
async fn plain_text_upstream_error_is_reshaped_for_the_client() {
    let ctx = setup_with(|st| st.upstream_retry_on_5xx = false).await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/broken", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({"model":"m"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 502);
    let v: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(v["error"]["code"], "upstream_error");
    assert!(v["error"]["message"].as_str().unwrap().contains("wound up in state stopped"));

    // The log keeps the upstream's own body, not the reshaped one.
    wait_for_rows(&ctx.db, 1).await;
    let raw: Vec<u8> =
        ctx.db.call(|c| Ok(c.query_row("SELECT resp_body FROM requests", [], |r| r.get(0))?)).await.unwrap();
    assert!(!raw.is_empty());
}

#[tokio::test]
async fn audio_upload_is_not_token_counted() {
    let ctx = setup().await;
    let form = reqwest::multipart::Form::new().text("model", "m").part(
        "file",
        reqwest::multipart::Part::bytes(vec![0u8, 159, 146, 150, 7, 7, 7])
            .file_name("a.wav")
            .mime_str("audio/wav")
            .unwrap(),
    );
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/audio/transcriptions", ctx.inginx))
        .bearer_auth(&ctx.key)
        .multipart(form)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    wait_for_rows(&ctx.db, 1).await;
    let (pt, src): (i64, String) = ctx
        .db
        .call(|c| {
            Ok(c.query_row("SELECT prompt_tokens, usage_source FROM requests", [], |r| Ok((r.get(0)?, r.get(1)?)))?)
        })
        .await
        .unwrap();
    assert_eq!(pt, 0, "a blob of audio has no prompt tokens to estimate");
    assert_eq!(src, "none");
}

#[tokio::test]
async fn rejected_requests_are_logged_and_then_throttled() {
    let ctx = setup_with(|st| {
        st.api_throttle =
            std::sync::Arc::new(inginx::ratelimit::LoginThrottle::new(2, std::time::Duration::from_secs(60)));
    })
    .await;
    let client = reqwest::Client::new();
    for _ in 0..2 {
        let resp = client
            .post(format!("http://{}/v1/chat/completions", ctx.inginx))
            .bearer_auth("igx_wrong")
            .json(&serde_json::json!({"model":"m"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
    }
    // The wall goes up on the third try.
    let resp = client
        .post(format!("http://{}/v1/chat/completions", ctx.inginx))
        .bearer_auth("igx_wrong")
        .json(&serde_json::json!({"model":"m"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 429);

    wait_for_rows(&ctx.db, 2).await;
    let (id, status, key_id): (String, i64, Option<i64>) = ctx
        .db
        .call(|c| {
            Ok(c.query_row("SELECT id, status, key_id FROM requests LIMIT 1", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?)
        })
        .await
        .unwrap();
    assert_eq!(status, 401);
    assert!(key_id.is_none());
    // The layer runs before the body is read, and that stays true: an
    // unauthenticated caller still cannot make us buffer a body.
    let req_body = logstore::get_bodies(&ctx.db, &id).await.unwrap().unwrap().req;
    assert!(req_body.is_empty());
}

#[tokio::test]
async fn models_list_carries_created() {
    let ctx = setup().await;
    let v: serde_json::Value = reqwest::Client::new()
        .get(format!("http://{}/v1/models", ctx.inginx))
        .bearer_auth(&ctx.key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["data"][0]["id"], "m");
    assert!(
        v["data"][0]["created"].as_i64().unwrap() > 1_600_000_000,
        "created must be a real timestamp: {}",
        v["data"][0]
    );
}

#[tokio::test]
async fn client_headers_reach_the_backend() {
    let ctx = setup().await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/echo-headers", ctx.inginx))
        .bearer_auth(&ctx.key)
        .header("x-title", "my-app")
        .header("user-agent", "probe/1.0")
        .json(&serde_json::json!({"model":"m"}))
        .send()
        .await
        .unwrap();
    let seen: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(seen["x-title"], "my-app");
    assert_eq!(seen["user-agent"], "probe/1.0");
    // The client's inginx key is never handed to the backend.
    assert!(seen.get("authorization").is_none(), "{seen}");
}

#[tokio::test]
async fn stalled_stream_is_abandoned_and_logged() {
    let ctx = setup_with(|st| {
        st.upstream_stream_idle = Some(std::time::Duration::from_millis(300));
    })
    .await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/stall", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({"model":"m","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200); // headers already went out
                                    // The body ends early rather than hanging for the upstream's 60s.
    let body = tokio::time::timeout(std::time::Duration::from_secs(5), resp.text()).await;
    assert!(body.is_ok(), "stalled stream must not hang the client");

    wait_for_rows(&ctx.db, 1).await;
    let error: Option<String> =
        ctx.db.call(|c| Ok(c.query_row("SELECT error FROM requests", [], |r| r.get(0))?)).await.unwrap();
    assert!(error.unwrap_or_default().contains("stalled"), "the abandoned stream must say why");
}

#[tokio::test]
async fn usage_is_attributed_to_the_key_and_model() {
    let ctx = setup().await;
    for _ in 0..2 {
        reqwest::Client::new()
            .post(format!("http://{}/v1/chat/completions", ctx.inginx))
            .bearer_auth(&ctx.key)
            .json(&serde_json::json!({"model":"m","messages":[{"role":"user","content":"hi"}]}))
            .send()
            .await
            .unwrap();
    }
    wait_for_rows(&ctx.db, 2).await;
    let (key_id, model, reqs, prompt, completion): (i64, String, i64, i64, i64) = ctx
        .db
        .call(|c| {
            Ok(c.query_row(
                "SELECT key_id, model, SUM(n_requests), SUM(prompt_tokens),
                        SUM(completion_tokens)
                 FROM usage_hourly GROUP BY key_id, model",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )?)
        })
        .await
        .unwrap();
    assert!(key_id > 0);
    assert_eq!(model, "m");
    assert_eq!((reqs, prompt, completion), (2, 6, 4));
}

#[tokio::test]
async fn multipart_uploads_reach_the_backend_under_its_own_model_name() {
    // The alias is rewritten for JSON bodies; a transcription carries its
    // model in a form field, and that used to go upstream untouched — the
    // backend was asked for inginx's public alias and refused it.
    let ctx = setup().await;
    let form = reqwest::multipart::Form::new().text("model", "m").part(
        "file",
        reqwest::multipart::Part::bytes(vec![0u8, 159, 146, 150]).file_name("a.wav").mime_str("audio/wav").unwrap(),
    );
    let v: serde_json::Value = reqwest::Client::new()
        .post(format!("http://{}/v1/audio/transcriptions", ctx.inginx))
        .bearer_auth(&ctx.key)
        .multipart(form)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["model_seen"], "m-upstream");
}

#[tokio::test]
async fn the_client_never_sees_the_backends_model_name() {
    let ctx = setup().await;
    // Buffered.
    let v: serde_json::Value = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({"model":"m","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v["model"], "m", "the alias, not m-upstream");

    // Streaming: every chunk, and the log still holds what the backend said.
    let body = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({"model":"m","stream":true,"messages":[]}))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!body.contains("m-upstream"), "leaked upstream name: {body}");
    assert!(body.contains("\"model\":\"m\""), "{body}");
    assert!(body.contains("data: [DONE]"), "framing must survive: {body}");
    assert!(body.contains("\"content\":\"llo\""), "chunks must survive: {body}");

    wait_for_rows(&ctx.db, 2).await;
    let ids: Vec<String> = ctx
        .db
        .call(|c| {
            let mut stmt = c.prepare("SELECT id FROM requests")?;
            let rows = stmt.query_map([], |r| r.get(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .unwrap();
    let mut logged_upstream = false;
    for id in ids {
        let resp = logstore::get_bodies(&ctx.db, &id).await.unwrap().unwrap().resp;
        if String::from_utf8_lossy(&resp).contains("m-upstream") {
            logged_upstream = true;
        }
    }
    assert!(logged_upstream, "the log is the record of what the backend actually said");
}

/// OpenAI Decisions format: routed by `model` alias like any OpenAI body,
/// metered from the upstream `usage.input_tokens`.
#[tokio::test]
async fn decisions_routed_by_model_and_metered() {
    let ctx = setup().await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/decisions", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({
            "model": "m",
            "input": "The package arrived broken and support never answered.",
            "questions": [{"type": "predicate", "question": "Is the customer unhappy?"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let v: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(v["model_seen"], "m-upstream", "alias rewritten upstream");
    assert_eq!(v["model"], "m", "response model mapped back to the alias");
    assert_eq!(v["answers"][0]["probability"], 0.93);
    wait_for_rows(&ctx.db, 1).await;
    let (endpoint, model, pt, ct, src): (String, String, i64, i64, String) = ctx
        .db
        .call(|c| {
            Ok(c.query_row(
                "SELECT endpoint, model, prompt_tokens, completion_tokens, usage_source FROM requests",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(endpoint, "/v1/decisions");
    assert_eq!(model, "m");
    assert_eq!((pt, ct), (11, 0));
    assert_eq!(src, "upstream");
}

#[tokio::test]
async fn decisions_respect_key_model_scope() {
    let ctx = setup().await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/decisions", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({"model": "ghost", "input": "x", "questions": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
    let v: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(v["error"]["code"], "model_not_found");
}

/// System One format: `model` is optional; without it the request goes to
/// the default backend and usage is estimated from the body.
#[tokio::test]
async fn systemone_without_model_goes_to_default_backend() {
    let ctx = setup().await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/systemone", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({
            "state": "WIN A FREE CRUISE!!! Click here now.",
            "questions": {"is_spam": {"type": "predicate", "question": "Is this spam?"}}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let v: serde_json::Value = resp.json().await.unwrap();
    assert!(v["model_seen"].is_null(), "no model injected");
    assert_eq!(v["answers"]["is_spam"]["probability"], 0.02);
    wait_for_rows(&ctx.db, 1).await;
    let (endpoint, pt, src): (String, i64, String) = ctx
        .db
        .call(|c| {
            Ok(c.query_row("SELECT endpoint, prompt_tokens, usage_source FROM requests", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?)
        })
        .await
        .unwrap();
    assert_eq!(endpoint, "/v1/systemone");
    assert!(pt > 0, "prompt tokens estimated from the request body");
    assert_eq!(src, "estimated");
}

#[tokio::test]
async fn systemone_with_model_alias_is_rewritten() {
    let ctx = setup().await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/systemone", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({"model": "m", "state": "hi", "questions": {}}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let v: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(v["model_seen"], "m-upstream");
}

/// A key granted exactly the given aliases.
async fn scoped_key(ctx: &Ctx, aliases: &[&str]) -> String {
    let models = registry::list_models(&ctx.db).await.unwrap();
    let ids: Vec<i64> = aliases.iter().map(|a| models.iter().find(|m| m.alias == *a).unwrap().id).collect();
    keys::create(&ctx.db, "scoped", false, &ids, None).await.unwrap()
}

async fn add_other_model(ctx: &Ctx) {
    let backends = registry::list_backends(&ctx.db).await.unwrap();
    registry::add_model(&ctx.db, backends[0].id, "other-upstream", "other").await.unwrap();
}

#[tokio::test]
async fn one_model_key_may_omit_model() {
    let ctx = setup().await;
    let key = scoped_key(&ctx, &["m"]).await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/systemone", ctx.inginx))
        .bearer_auth(&key)
        .json(&serde_json::json!({"state": "hi", "questions": {}}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let v: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(v["model_seen"], "m-upstream");
}

#[tokio::test]
async fn two_model_key_must_name_model() {
    let ctx = setup().await;
    add_other_model(&ctx).await;
    let key = scoped_key(&ctx, &["m", "other"]).await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", ctx.inginx))
        .bearer_auth(&key)
        .json(&serde_json::json!({"messages": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let v: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(v["error"]["code"], "missing_model");
}

#[tokio::test]
async fn scoped_key_cannot_use_passthrough_without_model() {
    let ctx = setup().await;
    let key = scoped_key(&ctx, &["m"]).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{}/v1/echo", ctx.inginx))
        .bearer_auth(&key)
        .header("content-type", "text/plain")
        .body("ping")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let v: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(v["error"]["code"], "invalid_body");

    let resp = client.get(format!("http://{}/v1/files", ctx.inginx)).bearer_auth(&key).send().await.unwrap();
    assert_eq!(resp.status(), 404);
    let v: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(v["error"]["code"], "model_not_found");
}

#[tokio::test]
async fn json_body_is_rewritten_whatever_its_content_type() {
    let ctx = setup().await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/echo", ctx.inginx))
        .bearer_auth(&ctx.key)
        .header("content-type", "text/plain")
        .body(r#"{"model":"m","input":"x"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    // The mock echoes the body it received.
    let text = resp.text().await.unwrap();
    assert!(text.contains(r#""model":"m-upstream""#), "{text}");
}

#[tokio::test]
async fn omitted_model_streams_under_the_alias() {
    let ctx = setup().await;
    let key = scoped_key(&ctx, &["m"]).await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", ctx.inginx))
        .bearer_auth(&key)
        .json(&serde_json::json!({"stream": true, "messages": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let text = resp.text().await.unwrap();
    let mut chunks = 0;
    for line in text.lines() {
        let Some(payload) = line.strip_prefix("data: ") else { continue };
        if payload == "[DONE]" {
            continue;
        }
        let v: serde_json::Value = serde_json::from_str(payload).unwrap();
        assert!(v.get("usage").is_none(), "injected usage chunk reached the client: {payload}");
        assert_eq!(v["model"], "m", "{payload}");
        chunks += 1;
    }
    assert_eq!(chunks, 3, "{text}");
    wait_for_rows(&ctx.db, 1).await;
    let src: String =
        ctx.db.call(|c| Ok(c.query_row("SELECT usage_source FROM requests", [], |r| r.get(0))?)).await.unwrap();
    assert_eq!(src, "upstream");
}

/// Sends a request line exactly as written: an HTTP client would resolve the
/// dot segments before they left the machine. Returns the status and the JSON
/// body, null if it is not JSON.
async fn raw_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    key: Option<&str>,
    body: &str,
) -> (u16, serde_json::Value) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    let auth = key.map(|k| format!("Authorization: Bearer {k}\r\n")).unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    let (head, body) = out.split_once("\r\n\r\n").unwrap();
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    (status, serde_json::from_str(body).unwrap_or_default())
}

async fn raw_post(addr: SocketAddr, path: &str, key: &str, body: &str) -> u16 {
    raw_request(addr, "POST", path, Some(key), body).await.0
}

/// A backend whose base URL has a path, as the README's `http://host/v1`
/// does. Dot segments must not climb out of it to routes beside it, such as
/// llama-swap's `/upstream/<model>/...` or `/unload`.
#[tokio::test]
async fn dot_segments_cannot_leave_the_backend_base_path() {
    let ctx = setup().await;
    let root = registry::list_backends(&ctx.db).await.unwrap()[0].base_url.clone();
    let nested = registry::add_backend(&ctx.db, "nested", &format!("{root}/nested"), None, false).await.unwrap();
    registry::add_model(&ctx.db, nested, "n-upstream", "n").await.unwrap();
    let key = scoped_key(&ctx, &["n"]).await;
    for path in ["/v1/../echo", "/v1/%2e%2e/echo", "/v1/.%2E/echo", "/v1/x/%2F../../echo", "/v1/%5c../echo"] {
        let status = raw_post(ctx.inginx, path, &key, r#"{"model":"n"}"#).await;
        assert_eq!(status, 400, "{path} must be refused, not forwarded to the backend's root");
    }
}

async fn key_id(db: &Db, plain: &str) -> i64 {
    let hash = keys::hash_key(plain);
    db.call(move |c| Ok(c.query_row("SELECT id FROM api_keys WHERE key_hash = ?1", [hash], |r| r.get(0))?))
        .await
        .unwrap()
}

async fn chat_status(ctx: &Ctx, key: &str, model: &str) -> u16 {
    reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", ctx.inginx))
        .bearer_auth(key)
        .timeout(std::time::Duration::from_secs(5))
        .json(&serde_json::json!({"model": model, "messages": []}))
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

/// Holds the main connection until the returned sender is dropped or sent to.
async fn hold_main_connection(db: &Db) -> (std::sync::mpsc::Sender<()>, tokio::task::JoinHandle<()>) {
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let (held_tx, held_rx) = tokio::sync::oneshot::channel::<()>();
    let db = db.clone();
    let h = tokio::spawn(async move {
        db.call(move |_| {
            let _ = held_tx.send(());
            let _ = rx.recv();
            Ok(())
        })
        .await
        .unwrap();
    });
    held_rx.await.unwrap();
    (tx, h)
}

#[tokio::test(flavor = "multi_thread")]
async fn auth_does_not_wait_on_the_main_connection() {
    let ctx = setup().await;
    let (release, h) = hold_main_connection(&ctx.db).await;
    assert_eq!(chat_status(&ctx, &ctx.key, "m").await, 200);
    release.send(()).unwrap();
    h.await.unwrap();
}

#[tokio::test]
async fn revocation_applies_to_the_next_request() {
    let ctx = setup().await;
    assert_eq!(chat_status(&ctx, &ctx.key, "m").await, 200);
    keys::revoke(&ctx.db, key_id(&ctx.db, &ctx.key).await).await.unwrap();
    assert_eq!(chat_status(&ctx, &ctx.key, "m").await, 401);
}

#[tokio::test]
async fn narrowing_a_grant_applies_to_the_next_request() {
    let ctx = setup().await;
    add_other_model(&ctx).await;
    let key = scoped_key(&ctx, &["m", "other"]).await;
    assert_eq!(chat_status(&ctx, &key, "m").await, 200);
    let other = registry::list_models(&ctx.db).await.unwrap().into_iter().find(|m| m.alias == "other").unwrap();
    keys::set_models(&ctx.db, key_id(&ctx.db, &key).await, false, &[other.id]).await.unwrap();
    assert_eq!(chat_status(&ctx, &key, "m").await, 404);
}

#[tokio::test]
async fn disabling_a_model_applies_to_the_next_request() {
    let ctx = setup().await;
    assert_eq!(chat_status(&ctx, &ctx.key, "m").await, 200);
    let m = registry::list_models(&ctx.db).await.unwrap().into_iter().find(|m| m.alias == "m").unwrap();
    registry::set_model_enabled(&ctx.db, m.id, false).await.unwrap();
    assert_eq!(chat_status(&ctx, &ctx.key, "m").await, 404);
}

#[tokio::test]
async fn unfiltered_and_cascading_deletes_reach_the_catalog() {
    let ctx = setup().await;
    add_other_model(&ctx).await;
    let key = scoped_key(&ctx, &["m"]).await;
    assert_eq!(chat_status(&ctx, &key, "m").await, 200);
    ctx.db.call(|c| Ok(c.execute("DELETE FROM key_models", [])?)).await.unwrap();
    assert_eq!(chat_status(&ctx, &key, "m").await, 404);

    assert_eq!(chat_status(&ctx, &ctx.key, "other").await, 200);
    let other = registry::list_models(&ctx.db).await.unwrap().into_iter().find(|m| m.alias == "other").unwrap();
    ctx.db.call(move |c| Ok(c.execute("DELETE FROM models WHERE id = ?1", [other.id])?)).await.unwrap();
    assert_eq!(chat_status(&ctx, &ctx.key, "other").await, 404);
}

#[tokio::test]
async fn failed_rebuild_after_a_write_fails_closed() {
    let ctx = setup().await;
    let b = keys::create(&ctx.db, "b", true, &[], None).await.unwrap();
    let a_id = key_id(&ctx.db, &ctx.key).await;
    ctx.db.fail_next_rebuild();
    assert!(keys::revoke(&ctx.db, a_id).await.is_err());

    let resp =
        reqwest::Client::new().get(format!("http://{}/v1/models", ctx.inginx)).bearer_auth(&b).send().await.unwrap();
    assert_eq!(resp.status(), 503);
    let v: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(v["error"]["code"], "catalog_unavailable");
    assert_eq!(v["error"]["message"], "The proxy's key and model list could not be refreshed; try again shortly.");

    ctx.db.reload_catalog().await.unwrap();
    assert_eq!(chat_status(&ctx, &b, "m").await, 200);
    assert_eq!(chat_status(&ctx, &ctx.key, "m").await, 401);
}

#[tokio::test]
async fn out_of_band_edits_are_picked_up() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.db");
    let db = Db::open(&path).unwrap();
    let plain = keys::create(&db, "k", true, &[], None).await.unwrap();
    let hash = keys::hash_key(&plain);
    inginx::db::spawn_catalog_reload(db.clone(), std::time::Duration::from_millis(50));
    let other = rusqlite::Connection::open(&path).unwrap();
    other.execute("UPDATE api_keys SET revoked_at = 1 WHERE key_hash = ?1", [&hash]).unwrap();
    for _ in 0..40 {
        if keys::authenticate(&db, &plain).await.unwrap().is_none() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("an out-of-band revocation was never picked up");
}

#[tokio::test]
async fn streamed_response_under_tiny_budget_keeps_its_row() {
    let ctx = setup_with(|st| st.log = logstore::spawn_writer_with(st.db.clone(), 1).0).await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({
            "model":"m","stream":true,
            "stream_options":{"include_usage":true},
            "messages":[{"role":"user","content":"hello"}]
        }))
        .send()
        .await
        .unwrap();
    assert!(resp.text().await.unwrap().contains("[DONE]"));
    wait_for_rows(&ctx.db, 1).await;
    let (dropped, ct): (i64, i64) = ctx
        .db
        .call(|c| {
            Ok(c.query_row("SELECT bodies_dropped, completion_tokens FROM requests", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?)
        })
        .await
        .unwrap();
    assert_eq!((dropped, ct), (1, 3));
}

#[tokio::test]
async fn rewritten_body_is_logged_as_sent() {
    let ctx = setup().await;
    let sent = r#"{"model":"m","messages":[{"role":"user","content":"exact bytes"}]}"#;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", ctx.inginx))
        .bearer_auth(&ctx.key)
        .header("content-type", "application/json")
        .body(sent)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    wait_for_rows(&ctx.db, 1).await;
    let id: String = ctx.db.call(|c| Ok(c.query_row("SELECT id FROM requests", [], |r| r.get(0))?)).await.unwrap();
    let b = logstore::get_bodies(&ctx.db, &id).await.unwrap().unwrap();
    assert_eq!(b.req, sent.as_bytes());
}

/// Run by hand: `cargo test --release --test integration load_keeps_every_usage_row -- --ignored`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn load_keeps_every_usage_row() {
    const BUDGET: usize = 8 * 1024 * 1024;
    let mut writer = None;
    let ctx = setup_with(|st| {
        let (w, _) = logstore::spawn_writer_with(st.db.clone(), BUDGET);
        writer = Some(w.clone());
        st.log = w;
    })
    .await;
    let writer = writer.unwrap();

    // The log connection is busy for the first two seconds of the burst.
    let held = ctx.db.clone();
    let holder = tokio::spawn(async move {
        held.call_log(|_| {
            std::thread::sleep(std::time::Duration::from_secs(2));
            Ok(())
        })
        .await
        .unwrap();
    });

    let client = reqwest::Client::new();
    // Under the mock backend's 2 MB default body limit.
    let pad = "x".repeat(1536 * 1024);
    let mut tasks = Vec::new();
    for i in 0..200 {
        let client = client.clone();
        let url = format!("http://{}", ctx.inginx);
        let key = ctx.key.clone();
        let pad = pad.clone();
        tasks.push(tokio::spawn(async move {
            let req = if i % 2 == 0 {
                client.post(format!("{url}/v1/chat/completions")).json(&serde_json::json!({
                    "model": "m", "stream": true, "messages": [{"role": "user", "content": "hi"}]
                }))
            } else {
                client.post(format!("{url}/v1/echo")).json(&serde_json::json!({"model": "m", "pad": pad}))
            };
            let resp = req.bearer_auth(&key).send().await.unwrap();
            assert_eq!(resp.status(), 200);
            resp.bytes().await.unwrap();
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    holder.await.unwrap();

    for _ in 0..1000 {
        let n: i64 =
            ctx.db.call(|c| Ok(c.query_row("SELECT count(*) FROM requests", [], |r| r.get(0))?)).await.unwrap();
        if n >= 200 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let (rows, usage): (i64, i64) = ctx
        .db
        .call(|c| {
            Ok((
                c.query_row("SELECT count(*) FROM requests", [], |r| r.get(0))?,
                c.query_row("SELECT sum(n_requests) FROM usage_hourly", [], |r| r.get(0))?,
            ))
        })
        .await
        .unwrap();
    assert_eq!((rows, usage), (200, 200));
    assert!(writer.max_reserved_bytes() <= BUDGET, "{}", writer.max_reserved_bytes());
}

fn request_id(resp: &reqwest::Response) -> String {
    resp.headers().get("x-request-id").expect("x-request-id").to_str().unwrap().to_string()
}

async fn row_exists(db: &Db, id: &str) -> bool {
    let id = id.to_string();
    for _ in 0..200 {
        let id = id.clone();
        let n: i64 = db
            .call(move |c| Ok(c.query_row("SELECT count(*) FROM requests WHERE id = ?1", [id], |r| r.get(0))?))
            .await
            .unwrap();
        if n == 1 {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    false
}

#[tokio::test]
async fn responses_carry_the_log_row_id() {
    let ctx = setup().await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({"model":"m","messages":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let id = request_id(&resp);
    assert_eq!(id.len(), 26, "a ULID: {id}");
    assert!(row_exists(&ctx.db, &id).await);
}

#[tokio::test]
async fn streamed_responses_carry_the_log_row_id() {
    let ctx = setup().await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({"model":"m","stream":true,"messages":[]}))
        .send()
        .await
        .unwrap();
    let id = request_id(&resp);
    resp.text().await.unwrap();
    assert!(row_exists(&ctx.db, &id).await);
}

#[tokio::test]
async fn rejected_requests_carry_an_id_too() {
    let ctx = setup().await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", ctx.inginx))
        .bearer_auth("sk_wrong")
        .json(&serde_json::json!({"model":"m"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
    let id = request_id(&resp);
    assert!(row_exists(&ctx.db, &id).await);
}

#[tokio::test]
async fn failed_upstream_requests_carry_the_log_row_id() {
    let ctx = setup().await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({"model":"nope"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
    assert_eq!(request_id(&resp).len(), 26);
}

#[tokio::test]
async fn backend_sees_the_same_request_id_and_client_ids_are_not_trusted() {
    let ctx = setup().await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/echo-headers", ctx.inginx))
        .bearer_auth(&ctx.key)
        .header("x-request-id", "client-chosen")
        .json(&serde_json::json!({"model":"m"}))
        .send()
        .await
        .unwrap();
    let id = request_id(&resp);
    assert_ne!(id, "client-chosen");
    let seen: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(seen["x-request-id"], id.as_str());
    assert!(row_exists(&ctx.db, &id).await);
}

fn main(max_concurrent: Option<u32>) -> QueueRules {
    QueueRules { max_concurrent, ..Default::default() }
}

async fn limit_backend(ctx: &Ctx, n: Option<u32>) {
    let b = registry::list_backends(&ctx.db).await.unwrap()[0].id;
    registry::save_queues(&ctx.db, b, BackendQueues { main: main(n), ..Default::default() }).await.unwrap();
}

async fn slow(ctx: &Ctx) -> reqwest::Response {
    slow_model(ctx, "m").await
}

async fn slow_model(ctx: &Ctx, model: &str) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("http://{}/v1/slow", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({"model":model}))
        .send()
        .await
        .unwrap()
}

async fn slow_hits(ctx: &Ctx) -> usize {
    let b = registry::list_backends(&ctx.db).await.unwrap().remove(0);
    reqwest::get(format!("{}/slow-hits", b.base_url)).await.unwrap().text().await.unwrap().parse().unwrap()
}

#[tokio::test]
async fn unlimited_backend_runs_requests_concurrently() {
    let ctx = setup().await;
    // The first request pays a one-off connection cost; time the pair after it.
    assert_eq!(slow(&ctx).await.status(), 200);
    let t = std::time::Instant::now();
    let (a, b) = tokio::join!(slow(&ctx), slow(&ctx));
    assert_eq!((a.status(), b.status()), (reqwest::StatusCode::OK, reqwest::StatusCode::OK));
    assert!(t.elapsed() < std::time::Duration::from_millis(550), "{:?}", t.elapsed());
}

#[tokio::test]
async fn limited_backend_serialises_requests() {
    let ctx = setup().await;
    limit_backend(&ctx, Some(1)).await;
    assert_eq!(slow(&ctx).await.status(), 200);
    let t = std::time::Instant::now();
    let (a, b) = tokio::join!(slow(&ctx), slow(&ctx));
    assert_eq!((a.status(), b.status()), (reqwest::StatusCode::OK, reqwest::StatusCode::OK));
    assert!(t.elapsed() >= std::time::Duration::from_millis(600), "{:?}", t.elapsed());
    wait_for_rows(&ctx.db, 3).await;
    let max_q: i64 = ctx
        .db
        .call(|c| Ok(c.query_row("SELECT max(coalesce(queue_ms, 0)) FROM requests", [], |r| r.get(0))?))
        .await
        .unwrap();
    assert!(max_q >= 250, "{max_q}");
}

#[tokio::test]
async fn client_gone_while_waiting_never_takes_a_slot() {
    let ctx = setup().await;
    limit_backend(&ctx, Some(1)).await;
    let first = slow(&ctx);
    let impatient = async {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        reqwest::Client::new()
            .post(format!("http://{}/v1/slow", ctx.inginx))
            .bearer_auth(&ctx.key)
            .timeout(std::time::Duration::from_millis(50))
            .json(&serde_json::json!({"model":"m"}))
            .send()
            .await
    };
    let (a, gone) = tokio::join!(first, impatient);
    assert_eq!(a.status(), 200);
    assert!(gone.is_err());
    assert_eq!(slow(&ctx).await.status(), 200);
    assert_eq!(slow_hits(&ctx).await, 2);
}

#[tokio::test]
async fn slot_released_after_upstream_error_and_abandoned_stream() {
    let ctx = setup_with(|st| st.upstream_timeout = Some(std::time::Duration::from_secs(1))).await;
    limit_backend(&ctx, Some(1)).await;
    let hung = reqwest::Client::new()
        .post(format!("http://{}/v1/hang", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({"model":"m"}))
        .send()
        .await
        .unwrap();
    assert_eq!(hung.status(), 504);

    let mut stream = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({"model":"m","stream":true,"messages":[]}))
        .send()
        .await
        .unwrap();
    let _ = stream.chunk().await.unwrap();
    drop(stream);

    let ok = tokio::time::timeout(std::time::Duration::from_secs(2), slow(&ctx)).await;
    assert_eq!(ok.expect("the slot came back").status(), 200);
}

#[tokio::test]
async fn queue_full_is_429_and_logged() {
    let ctx = setup_with(|st| {
        st.queues = inginx::queue::Queues::new(inginx::queue::QueueConfig { max_waiting: 0, ..Default::default() })
    })
    .await;
    limit_backend(&ctx, Some(1)).await;
    let (first, second) = tokio::join!(slow(&ctx), async {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        slow(&ctx).await
    });
    assert_eq!(first.status(), 200);
    assert_eq!(second.status(), 429);
    assert_eq!(second.headers()["retry-after"], "30");
    let id = request_id(&second);
    let v: serde_json::Value = second.json().await.unwrap();
    assert_eq!(v["error"]["code"], "queue_full");
    assert_eq!(v["error"]["message"], "Too many requests are waiting for this backend.");
    assert!(row_exists(&ctx.db, &id).await);
    assert_eq!(row_status(&ctx.db, &id).await, 429);
}

#[tokio::test]
async fn queue_groups_by_upstream_model() {
    let mut queues = None;
    let ctx = setup_with(|st| queues = Some(st.queues.clone())).await;
    limit_backend(&ctx, Some(1)).await;
    assert_eq!(slow(&ctx).await.status(), 200);
    let b = registry::list_backends(&ctx.db).await.unwrap()[0].id;
    registry::add_model(&ctx.db, b, "m-other", "other").await.unwrap();
    assert_eq!(slow_model(&ctx, "other").await.status(), 200);
    let load = queues.unwrap().load(QueueId { backend_id: b, queue_id: 0 });
    assert_eq!((load.switches[0].from.as_str(), load.switches[0].to.as_str()), ("m-upstream", "m-other"));
}

#[tokio::test]
async fn a_side_queue_runs_beside_the_main_one() {
    let ctx = setup().await;
    let b = registry::list_backends(&ctx.db).await.unwrap()[0].id;
    registry::add_model(&ctx.db, b, "side-upstream", "side").await.unwrap();
    registry::add_model(&ctx.db, b, "side-second-name", "side2").await.unwrap();
    limit_backend(&ctx, Some(1)).await;
    let queue_id = registry::add_queue(&ctx.db, b, "small").await.unwrap();
    let mut queues = (*ctx.db.catalog().unwrap().queues(b)).clone();
    let to =
        |queue_id, same_as: Option<&str>| ModelQueue { queue_id, same_as: same_as.map(Into::into), priority: false };
    queues.models.insert("side-upstream".into(), to(Some(queue_id), None));
    queues.models.insert("side-second-name".into(), to(None, Some("side-upstream")));
    registry::save_queues(&ctx.db, b, queues).await.unwrap();
    assert_eq!(slow(&ctx).await.status(), 200);

    let t = std::time::Instant::now();
    let (a, b) = tokio::join!(slow(&ctx), slow_model(&ctx, "side"));
    assert_eq!((a.status(), b.status()), (reqwest::StatusCode::OK, reqwest::StatusCode::OK));
    assert!(t.elapsed() < std::time::Duration::from_millis(550), "{:?}", t.elapsed());

    let t = std::time::Instant::now();
    tokio::join!(slow_model(&ctx, "side"), slow_model(&ctx, "side2"));
    assert!(t.elapsed() >= std::time::Duration::from_millis(600), "its own limit holds: {:?}", t.elapsed());
}

#[tokio::test]
async fn a_model_with_priority_goes_before_requests_waiting_longer() {
    let ctx = setup().await;
    let b = registry::list_backends(&ctx.db).await.unwrap()[0].id;
    registry::add_model(&ctx.db, b, "urgent-upstream", "urgent").await.unwrap();
    limit_backend(&ctx, Some(1)).await;
    let mut queues = (*ctx.db.catalog().unwrap().queues(b)).clone();
    queues.models.insert("urgent-upstream".into(), ModelQueue { priority: true, ..ModelQueue::default() });
    registry::save_queues(&ctx.db, b, queues).await.unwrap();

    let start = std::time::Instant::now();
    let after = |ms, model| {
        let ctx = &ctx;
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            assert_eq!(slow_model(ctx, model).await.status(), 200);
            start.elapsed()
        }
    };
    let (running, waiting, urgent) = tokio::join!(after(0, "m"), after(60, "m"), after(120, "urgent"));
    assert!(running < urgent && urgent < waiting, "{running:?} {urgent:?} {waiting:?}");
}

#[tokio::test]
async fn a_follow_up_to_a_priority_model_goes_before_another_model() {
    let ctx = setup().await;
    let b = registry::list_backends(&ctx.db).await.unwrap()[0].id;
    registry::add_model(&ctx.db, b, "urgent-upstream", "urgent").await.unwrap();
    limit_backend(&ctx, Some(1)).await;
    let mut queues = (*ctx.db.catalog().unwrap().queues(b)).clone();
    queues.models.insert("urgent-upstream".into(), ModelQueue { priority: true, ..ModelQueue::default() });
    registry::save_queues(&ctx.db, b, queues).await.unwrap();

    let start = std::time::Instant::now();
    let dialogue = async {
        for _ in 0..2 {
            assert_eq!(slow_model(&ctx, "urgent").await.status(), 200);
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        start.elapsed()
    };
    let other = async {
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        assert_eq!(slow_model(&ctx, "m").await.status(), 200);
        start.elapsed()
    };
    let (dialogue, other) = tokio::join!(dialogue, other);
    assert!(dialogue < other, "{dialogue:?} {other:?}");
}

#[tokio::test]
async fn queue_timeout_is_503_and_logged() {
    let ctx = setup_with(|st| {
        st.queues = inginx::queue::Queues::new(inginx::queue::QueueConfig {
            max_wait: Some(std::time::Duration::from_millis(100)),
            ..Default::default()
        })
    })
    .await;
    limit_backend(&ctx, Some(1)).await;
    let (first, second) = tokio::join!(slow(&ctx), async {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        slow(&ctx).await
    });
    assert_eq!(first.status(), 200);
    assert_eq!(second.status(), 503);
    assert_eq!(second.headers()["retry-after"], "30");
    let id = request_id(&second);
    let v: serde_json::Value = second.json().await.unwrap();
    assert_eq!(v["error"]["code"], "queue_timeout");
    assert_eq!(v["error"]["message"], "The backend is busy; the request waited too long in the queue.");
    assert!(row_exists(&ctx.db, &id).await);
    assert_eq!(row_status(&ctx.db, &id).await, 503);
}

async fn row_status(db: &Db, id: &str) -> i64 {
    let id = id.to_string();
    db.call(move |c| Ok(c.query_row("SELECT status FROM requests WHERE id = ?1", [id], |r| r.get(0))?)).await.unwrap()
}

/// What the recording backend was asked for.
#[derive(Clone, Debug)]
struct Hit {
    method: String,
    uri: String,
    body: String,
}

impl Hit {
    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap()
    }
}

/// llama-server's native stream: no `usage`, counts in the last event.
const NATIVE_SSE: &str = concat!(
    "data: {\"model\":\"m-upstream\",\"content\":\"Hi\",\"stop\":false}\n\n",
    "data: {\"model\":\"m-upstream\",\"content\":\"\",\"stop\":true,\"tokens_evaluated\":7,\"tokens_predicted\":2}\n\n",
);

/// A backend that answers every path and records what it was asked. Only
/// `/v1/models` is left out of the record: that is the sync, not a client.
#[derive(Clone)]
struct Recorder {
    hits: std::sync::Arc<std::sync::Mutex<Vec<Hit>>>,
    /// What `/v1/models` lists; `None` answers 500.
    listed: std::sync::Arc<std::sync::Mutex<Option<Vec<&'static str>>>>,
}

impl Recorder {
    async fn answer(self, method: axum::http::Method, uri: axum::http::Uri, body: String) -> axum::response::Response {
        use axum::response::IntoResponse;
        if uri.path() == "/v1/models" {
            return match &*self.listed.lock().unwrap() {
                Some(ids) => {
                    let data: Vec<_> = ids.iter().map(|id| serde_json::json!({"id": id})).collect();
                    axum::Json(serde_json::json!({"data": data})).into_response()
                }
                None => axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            };
        }
        let stream = body.contains("\"stream\":true");
        let uncounted = body.contains("\"uncounted\":true");
        self.hits.lock().unwrap().push(Hit { method: method.to_string(), uri: uri.to_string(), body });
        if stream {
            let events = if uncounted { "data: {\"tokens\":[1,2]}\n\n" } else { NATIVE_SSE };
            return ([("content-type", "text/event-stream")], events).into_response();
        }
        if uncounted {
            return axum::Json(serde_json::json!({"tokens": [1, 2]})).into_response();
        }
        axum::Json(serde_json::json!({
            "model": "m-upstream",
            "usage": {"prompt_tokens": 5, "completion_tokens": 1}
        }))
        .into_response()
    }

    /// The requests since the last call.
    fn take(&self) -> Vec<Hit> {
        std::mem::take(&mut *self.hits.lock().unwrap())
    }

    /// The one request since the last call.
    fn one(&self) -> Hit {
        let hits = self.take();
        assert_eq!(hits.len(), 1, "{hits:?}");
        hits[0].clone()
    }
}

const WHISPER: &str = "openai/whisper";

/// Models `m`, `other` and `openai/whisper` on a recording backend registered
/// with a `/v1` base URL. Only `m` uses the route mapping.
async fn setup_routes(merged: bool, tweak: impl FnOnce(&mut proxy::AppState)) -> (Ctx, Recorder) {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("t.db")).unwrap();
    std::mem::forget(dir);
    let backend = Recorder {
        hits: Default::default(),
        listed: std::sync::Arc::new(std::sync::Mutex::new(Some(vec![
            "m-upstream",
            "other-upstream",
            "org/whisper:q4",
        ]))),
    };
    let rec = backend.clone();
    let upstream =
        spawn_app(axum::Router::new().fallback(move |method, uri, body| rec.answer(method, uri, body))).await;
    let b = registry::add_backend(&db, "rec", &format!("http://{upstream}/v1"), None, true).await.unwrap();
    let m = registry::add_model(&db, b, "m-upstream", "m").await.unwrap();
    registry::add_model(&db, b, "other-upstream", "other").await.unwrap();
    registry::add_model(&db, b, "org/whisper:q4", WHISPER).await.unwrap();
    let map = routes::create_map(&db, "map").await.unwrap();
    for (exposed, path) in [
        ("/v1/systemone", "/systemone"),
        ("/sys1", "/systemone"),
        ("/api/*", "/x/*"),
        ("/upstream/m/chat", "/v1/chat/completions"),
    ] {
        routes::add_row(&db, map, exposed, path, None).await.unwrap();
    }
    registry::set_model_route_map(&db, m, Some(map)).await.unwrap();
    let key = keys::create(&db, "test", true, &[], None).await.unwrap();
    let mut state = proxy::AppState::for_test(db.clone(), logstore::spawn_writer(db.clone()), reqwest::Client::new());
    tweak(&mut state);
    let mut app = proxy::router(state.clone());
    if merged {
        app = app.merge(inginx::admin::router(state));
    }
    let inginx = spawn_app(app).await;
    (Ctx { db, inginx, key }, backend)
}

/// Asserts the status and, for a refusal, the error code ("" to skip it).
async fn expect(ctx: &Ctx, method: &str, path: &str, key: Option<&str>, body: &str, status: u16, code: &str) {
    let (got, v) = raw_request(ctx.inginx, method, path, key, body).await;
    assert_eq!(got, status, "{method} {path} {body}: {v}");
    if !code.is_empty() {
        assert_eq!(v["error"]["code"], code, "{method} {path} {body}: {v}");
    }
}

/// Endpoint, model, prompt tokens, completion tokens and usage source.
async fn usage_rows(db: &Db, n: i64) -> Vec<(String, String, i64, i64, String)> {
    wait_for_rows(db, n).await;
    db.call(|c| {
        let mut stmt = c.prepare(
            "SELECT endpoint, model, prompt_tokens, completion_tokens, usage_source FROM requests ORDER BY endpoint",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn root_routes_reach_backend_root() {
    let (ctx, backend) = setup_routes(false, |_| {}).await;
    // Spelled out rather than taken from the code under test.
    for path in [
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
    ] {
        expect(&ctx, "POST", path, Some(&ctx.key), r#"{"model":"m","content":"x"}"#, 200, "").await;
        let hit = backend.one();
        assert_eq!(hit.uri, path);
        assert_eq!(hit.json(), serde_json::json!({"model": "m-upstream", "content": "x"}));
    }

    // Native routes do not know `stream_options`; `/v1` still gets it.
    for (path, injected) in [("/infill", false), ("/v1/chat/completions", true)] {
        expect(&ctx, "POST", path, Some(&ctx.key), r#"{"model":"m","stream":true}"#, 200, "").await;
        assert_eq!(backend.one().json().get("stream_options").is_some(), injected, "{path}");
    }
}

#[tokio::test]
async fn upstream_route_by_path() {
    let (ctx, backend) = setup_routes(false, |_| {}).await;
    let scoped = scoped_key(&ctx, &["m"]).await;
    for key in [&ctx.key, &scoped] {
        expect(&ctx, "GET", "/upstream/m/props?a=b", Some(key), "", 200, "").await;
        let hit = backend.one();
        assert_eq!((hit.method.as_str(), hit.uri.as_str()), ("GET", "/upstream/m-upstream/props?a=b"));
    }
    expect(&ctx, "DELETE", "/upstream/m/slots/1", Some(&scoped), "", 200, "").await;
    assert_eq!(backend.one().method, "DELETE");

    // The body goes through byte for byte.
    let body = r#"{ "model": "m",  "stream":true }"#;
    expect(&ctx, "POST", "/upstream/m/v1/chat/completions", Some(&scoped), body, 200, "").await;
    let hit = backend.one();
    assert_eq!(hit.uri, "/upstream/m-upstream/v1/chat/completions");
    assert_eq!(hit.body, body);

    // An alias is matched by whole segments.
    expect(&ctx, "GET", "/upstream/mm/props", Some(&ctx.key), "", 404, "model_not_found").await;
    let without_m = scoped_key(&ctx, &["other"]).await;
    expect(&ctx, "GET", "/upstream/m/props", Some(&without_m), "", 404, "model_not_found").await;
    assert!(backend.take().is_empty());
}

#[tokio::test]
async fn upstream_alias_may_contain_a_slash() {
    let (ctx, backend) = setup_routes(false, |_| {}).await;
    let scoped = scoped_key(&ctx, &[WHISPER]).await;
    for key in [&ctx.key, &scoped] {
        expect(&ctx, "GET", "/upstream/openai/whisper/props", Some(key), "", 200, "").await;
        assert_eq!(backend.one().uri, "/upstream/org/whisper:q4/props");
    }

    // The longest alias the key may use wins.
    let b = registry::list_backends(&ctx.db).await.unwrap()[0].id;
    registry::add_model(&ctx.db, b, "short-upstream", "openai").await.unwrap();
    for key in [&ctx.key, &scoped] {
        expect(&ctx, "GET", "/upstream/openai/whisper/props", Some(key), "", 200, "").await;
        assert_eq!(backend.one().uri, "/upstream/org/whisper:q4/props");
    }
    expect(&ctx, "GET", "/upstream/openai/props", Some(&ctx.key), "", 200, "").await;
    assert_eq!(backend.one().uri, "/upstream/short-upstream/props");
    expect(&ctx, "GET", "/upstream/openai/props", Some(&scoped), "", 404, "model_not_found").await;
    assert!(backend.take().is_empty());
}

/// llama-swap may read `/upstream/org/whisper:q4/...` as a request to `org`.
#[tokio::test]
async fn a_scoped_key_gets_no_ambiguous_upstream_path() {
    let (ctx, backend) = setup_routes(false, |_| {}).await;
    let b = registry::list_backends(&ctx.db).await.unwrap()[0].id;
    let scoped = scoped_key(&ctx, &[WHISPER]).await;
    let map = routes::create_map(&ctx.db, "whisper").await.unwrap();
    routes::add_row(&ctx.db, map, "/whisper-props", "/upstream/{model}/props", None).await.unwrap();
    let whisper = registry::list_models(&ctx.db).await.unwrap().into_iter().find(|m| m.alias == WHISPER).unwrap();
    registry::set_model_route_map(&ctx.db, whisper.id, Some(map)).await.unwrap();
    let body = format!(r#"{{"model":"{WHISPER}"}}"#);
    let paths = ["/upstream/openai/whisper/props", "/whisper-props"];

    for (listed, status, code) in [
        (vec!["m-upstream", "org/whisper:q4"], 200, ""),
        (vec!["m-upstream", "org/whisper:q4", "org"], 404, "model_not_found"),
    ] {
        *backend.listed.lock().unwrap() = Some(listed);
        registry::sync_models(&ctx.db, b).await.unwrap();
        for path in paths {
            expect(&ctx, "POST", path, Some(&scoped), &body, status, code).await;
            assert_eq!(backend.take().len(), usize::from(status == 200), "{path}");
        }
    }
    // Elsewhere the body names the model, and an all-models key may use either.
    expect(&ctx, "POST", "/infill", Some(&scoped), &body, 200, "").await;
    expect(&ctx, "POST", paths[0], Some(&ctx.key), &body, 200, "").await;
}

#[tokio::test]
async fn mapping_applies_to_its_model_only() {
    let (ctx, backend) = setup_routes(false, |_| {}).await;
    let key = Some(ctx.key.as_str());
    for (path, model, seen) in [
        ("/v1/systemone?x=1", "m", "/systemone?x=1"),
        ("/v1/systemone?x=1", "other", "/v1/systemone?x=1"),
        ("/sys1", "m", "/systemone"),
        ("/api/a/b?x=1", "m", "/x/a/b?x=1"),
    ] {
        expect(&ctx, "POST", path, key, &format!(r#"{{"model":"{model}"}}"#), 200, "").await;
        let hit = backend.one();
        assert_eq!(hit.uri, seen, "{path} {model}");
        assert_eq!(hit.json()["model"], format!("{model}-upstream"));
    }
    // Without a model a /v1 path goes to the default backend unmapped.
    expect(&ctx, "POST", "/v1/systemone", key, "{}", 200, "").await;
    assert_eq!(backend.one().uri, "/v1/systemone");

    expect(&ctx, "POST", "/sys1", key, r#"{"model":"other"}"#, 404, "model_not_found").await;
    expect(&ctx, "POST", "/sys1", key, "{}", 400, "missing_model").await;
    expect(&ctx, "POST", "/sys1", key, "", 400, "missing_model").await;
    assert!(backend.take().is_empty());
}

#[tokio::test]
async fn one_backend_model_under_two_names_keeps_routes_and_grants_apart() {
    let (ctx, backend) = setup_routes(false, |_| {}).await;
    let b = registry::list_backends(&ctx.db).await.unwrap()[0].id;
    registry::sync_models(&ctx.db, b).await.unwrap();
    registry::add_manual_model(&ctx.db, b, "m-upstream", "plain", None).await.unwrap();
    let (m, plain) = (scoped_key(&ctx, &["m"]).await, scoped_key(&ctx, &["plain"]).await);

    expect(&ctx, "POST", "/infill", Some(&plain), r#"{"model":"plain"}"#, 200, "").await;
    assert_eq!(backend.one().json()["model"], "m-upstream");
    expect(&ctx, "POST", "/sys1", Some(&plain), r#"{"model":"plain"}"#, 404, "model_not_found").await;
    expect(&ctx, "POST", "/infill", Some(&plain), r#"{"model":"m"}"#, 404, "model_not_found").await;
    expect(&ctx, "POST", "/infill", Some(&m), r#"{"model":"plain"}"#, 404, "model_not_found").await;
    assert!(backend.take().is_empty());
}

#[tokio::test]
async fn control_routes_unreachable() {
    for merged in [false, true] {
        let (ctx, backend) = setup_routes(merged, |_| {}).await;
        for path in [
            "/unload",
            "/running",
            "/health",
            "/logs",
            "/ui",
            "/metrics",
            "/props",
            "/%75nload",
            "//unload",
            "/infill/../unload",
        ] {
            for method in ["GET", "POST"] {
                expect(&ctx, method, path, Some(&ctx.key), r#"{"model":"m"}"#, 404, "not_found").await;
            }
        }
        assert!(backend.take().is_empty());
    }
}

/// Broad `*` rows, and a backend URL without `/v1`.
#[tokio::test]
async fn mappings_and_bare_urls_cannot_pass_a_keys_models() {
    let (ctx, backend) = setup_routes(false, |_| {}).await;
    let scoped = scoped_key(&ctx, &["m"]).await;
    let map = routes::list_maps(&ctx.db).await.unwrap()[0].id;
    for (exposed, path) in [("/raw/*", "/*"), ("/up/*", "/upstream/*"), ("/stop", "/unload")] {
        routes::add_row(&ctx.db, map, exposed, path, None).await.unwrap();
    }
    // Spelled out by the operator, for the mapping's own model only.
    expect(&ctx, "POST", "/stop", Some(&scoped), r#"{"model":"m"}"#, 200, "").await;
    assert_eq!(backend.one().uri, "/unload");
    expect(&ctx, "POST", "/stop", Some(&ctx.key), r#"{"model":"other"}"#, 404, "model_not_found").await;
    for key in [&scoped, &ctx.key] {
        for path in ["/raw/unload", "/raw//unload", "/raw/api/models/unload", "/up/other-upstream/props"] {
            expect(&ctx, "POST", path, Some(key), r#"{"model":"m"}"#, 404, "not_found").await;
        }
    }
    ctx.db.call(|c| Ok(c.execute("UPDATE backends SET base_url = replace(base_url, '/v1', '')", [])?)).await.unwrap();
    for path in ["/v1/unload", "/v1/upstream/other-upstream/props"] {
        expect(&ctx, "POST", path, Some(&scoped), r#"{"model":"m"}"#, 404, "not_found").await;
    }
    assert!(backend.take().is_empty());
}

#[tokio::test]
async fn unknown_root_path_is_404_and_not_throttled() {
    for merged in [false, true] {
        let (ctx, backend) = setup_routes(merged, |_| {}).await;
        // More than the 20 failures that lock an address out.
        for _ in 0..30 {
            expect(&ctx, "GET", "/favicon.ico", None, "", 404, "").await;
        }
        assert!(backend.take().is_empty());
        expect(&ctx, "POST", "/infill", Some(&ctx.key), r#"{"model":"m"}"#, 200, "").await;
        expect(&ctx, "POST", "/sys1", Some(&ctx.key), r#"{"model":"m"}"#, 200, "").await;
        expect(&ctx, "GET", "/admin/login", None, "", if merged { 200 } else { 404 }, "").await;
    }
}

#[tokio::test]
async fn every_route_family_needs_a_key() {
    for merged in [false, true] {
        // Out of the way of the lockout, which would answer 429.
        let (ctx, backend) = setup_routes(merged, |st| {
            st.api_throttle =
                std::sync::Arc::new(inginx::ratelimit::LoginThrottle::new(1000, std::time::Duration::from_secs(60)));
            st.max_body_bytes = 1000;
        })
        .await;
        let big = format!(r#"{{"model":"m","x":"{}"}}"#, "y".repeat(2000));
        let mut paths = routes::BUILTIN_ROOT.to_vec();
        paths.extend([
            "/upstream/m/props",
            "/upstream/ghost/props",
            "/upstream/m/chat",
            "/upstream/%2e%2e/unload",
            "/v1/systemone",
            "/sys1",
            "/api/a",
        ]);
        for path in paths {
            for key in [None, Some("igx_wrong")] {
                // An oversized body is not even looked at.
                for body in ["", r#"{"model":"m"}"#, &big] {
                    expect(&ctx, "POST", path, key, body, 401, "invalid_api_key").await;
                }
                expect(&ctx, "GET", path, key, "", 401, "invalid_api_key").await;
            }
        }
        assert!(backend.take().is_empty());
    }
}

#[tokio::test]
async fn a_scoped_key_stays_in_scope_on_every_route_family() {
    let (ctx, backend) = setup_routes(false, |_| {}).await;
    // Both ways round: `m` has the mapping, `other` does not.
    let m = scoped_key(&ctx, &["m"]).await;
    let other = scoped_key(&ctx, &["other"]).await;
    let (names_m, names_other) = (r#"{"model":"m"}"#, r#"{"model":"other"}"#);

    let mut paths = routes::BUILTIN_ROOT.to_vec();
    paths.extend(["/v1/systemone", "/v1/rerank", "/sys1", "/api/a"]);
    for path in paths {
        expect(&ctx, "POST", path, Some(&m), names_other, 404, "model_not_found").await;
        expect(&ctx, "POST", path, Some(&other), names_m, 404, "model_not_found").await;
        // The backend's own name is not a way in either.
        expect(&ctx, "POST", path, Some(&m), r#"{"model":"other-upstream"}"#, 404, "model_not_found").await;
        expect(&ctx, "POST", path, Some(&m), "not json", 400, "invalid_body").await;
    }
    for path in ["/upstream/other/props", "/upstream/other-upstream/props", "/upstream/openai/whisper/props"] {
        expect(&ctx, "GET", path, Some(&m), "", 404, "model_not_found").await;
        expect(&ctx, "POST", path, Some(&m), names_m, 404, "model_not_found").await;
    }
    expect(&ctx, "POST", "/upstream/m/chat", Some(&other), names_other, 404, "model_not_found").await;
    assert!(backend.take().is_empty());

    // The answer does not tell whether the model exists.
    let (_, ungranted) = raw_request(ctx.inginx, "GET", "/upstream/other/props", Some(&m), "").await;
    let (_, unknown) = raw_request(ctx.inginx, "GET", "/upstream/ghost/props", Some(&m), "").await;
    assert_eq!(ungranted, unknown);

    // Of two `model` fields the one checked is the only one forwarded.
    expect(&ctx, "POST", "/infill", Some(&m), r#"{"model":"other","model":"m"}"#, 200, "").await;
    assert_eq!(backend.one().body, r#"{"model":"m-upstream"}"#);
    expect(&ctx, "POST", "/infill", Some(&m), r#"{"model":"m","model":"other"}"#, 404, "model_not_found").await;
    assert!(backend.take().is_empty());
}

#[tokio::test]
async fn a_scoped_key_cannot_name_a_model_in_the_query() {
    let (ctx, backend) = setup_routes(false, |_| {}).await;
    let m = scoped_key(&ctx, &["m"]).await;
    let body = r#"{"model":"m"}"#;
    for path in ["/infill", "/v1/rerank", "/v1/systemone", "/sys1", "/api/a", "/upstream/m/chat"] {
        for query in ["model=other-upstream", "x=1&model=other-upstream", "mod%65l=other-upstream", "x=1;model=a"] {
            expect(&ctx, "POST", &format!("{path}?{query}"), Some(&m), body, 400, "invalid_query").await;
        }
    }
    assert!(backend.take().is_empty());

    // The path decides on unmapped /upstream, and an all-models key has no
    // scope to leave.
    expect(&ctx, "GET", "/upstream/m/props?model=x", Some(&m), "", 200, "").await;
    assert_eq!(backend.one().uri, "/upstream/m-upstream/props?model=x");
    expect(&ctx, "POST", "/infill?model=x", Some(&ctx.key), body, 200, "").await;
    assert_eq!(backend.one().uri, "/infill?model=x");
}

/// The mapped backend path may route by body, which must then name the model
/// of the client's path.
#[tokio::test]
async fn mapped_upstream_path_overrides_the_body_model() {
    let (ctx, backend) = setup_routes(false, |_| {}).await;
    let m = scoped_key(&ctx, &["m"]).await;
    for body in [r#"{"model":"other-upstream"}"#, r#"{"model":"other"}"#, "{}"] {
        expect(&ctx, "POST", "/upstream/m/chat", Some(&m), body, 200, "").await;
        let hit = backend.one();
        assert_eq!(hit.uri, "/v1/chat/completions");
        assert_eq!(hit.body, r#"{"model":"m-upstream"}"#);
    }
    expect(&ctx, "POST", "/upstream/m/chat", Some(&m), "not json", 400, "invalid_body").await;
    assert!(backend.take().is_empty());
}

#[tokio::test]
async fn dot_segments_cannot_reach_control_routes() {
    let (ctx, backend) = setup_routes(false, |_| {}).await;
    let scoped = scoped_key(&ctx, &["m"]).await;
    for key in [&ctx.key, &scoped] {
        for path in [
            "/upstream/%2e%2e/unload",
            "/upstream/../unload",
            "/upstream/m/%2e%2e/%2e%2e/unload",
            "/upstream/m/../../unload",
            "/upstream/m/..%2funload",
            "/upstream/m/.%2E%2F..%2Funload",
            "/upstream/m/..%5cunload",
            "/api/%2e%2e/unload",
            "/api/../unload",
            "/api/m/%2e%2e/%2e%2e/unload",
            "/api/..%2funload",
            "/api/..%5cunload",
        ] {
            for method in ["GET", "POST"] {
                expect(&ctx, method, path, Some(key), r#"{"model":"m"}"#, 400, "invalid_path").await;
            }
        }
    }
    assert!(backend.take().is_empty());
}

#[tokio::test]
async fn suspended_model_is_gone_until_it_is_listed_again() {
    let (ctx, backend) = setup_routes(false, |_| {}).await;
    let b = registry::list_backends(&ctx.db).await.unwrap()[0].id;
    let scoped = scoped_key(&ctx, &["m"]).await;
    let requests = [
        ("/v1/chat/completions", r#"{"model":"m"}"#),
        ("/infill", r#"{"model":"m"}"#),
        ("/sys1", r#"{"model":"m"}"#),
        ("/upstream/m/props", ""),
    ];
    let listed = |v: serde_json::Value| -> Vec<String> {
        v["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap().to_string()).collect()
    };

    // No longer listed, then not answering.
    for (list, left) in [(Some(vec!["other-upstream", "org/whisper:q4"]), vec![WHISPER, "other"]), (None, vec![])] {
        *backend.listed.lock().unwrap() = list.clone();
        // Failures count from the second in a row.
        for _ in 0..2 {
            assert_eq!(registry::sync_models(&ctx.db, b).await.is_ok(), list.is_some());
        }
        let (_, v) = raw_request(ctx.inginx, "GET", "/v1/models", Some(&ctx.key), "").await;
        assert_eq!(listed(v), left);
        for key in [&ctx.key, &scoped] {
            for (path, body) in requests {
                expect(&ctx, "POST", path, Some(key), body, 404, "model_not_found").await;
            }
        }
        assert!(backend.take().is_empty());
    }

    // Back with its alias, grant and mapping.
    *backend.listed.lock().unwrap() = Some(vec!["m-upstream", "other-upstream", "org/whisper:q4"]);
    registry::sync_models(&ctx.db, b).await.unwrap();
    let (_, v) = raw_request(ctx.inginx, "GET", "/v1/models", Some(&scoped), "").await;
    assert_eq!(listed(v), ["m"]);
    for (path, body) in requests {
        expect(&ctx, "POST", path, Some(&scoped), body, 200, "").await;
    }
    let seen: Vec<String> = backend.take().into_iter().map(|h| h.uri).collect();
    assert_eq!(seen, ["/v1/chat/completions", "/infill", "/systemone", "/upstream/m-upstream/props"]);
}

#[tokio::test]
async fn upstream_answers_pass_unchanged_and_infill_gets_the_alias() {
    let (ctx, _backend) = setup_routes(false, |_| {}).await;
    let client = reqwest::Client::new();
    let post = |path: &str, stream: bool| {
        client
            .post(format!("http://{}{path}", ctx.inginx))
            .bearer_auth(&ctx.key)
            .json(&serde_json::json!({"model": "m", "stream": stream}))
            .send()
    };
    for (path, model) in [("/upstream/m/completion", "m-upstream"), ("/infill", "m")] {
        let v: serde_json::Value = post(path, false).await.unwrap().json().await.unwrap();
        assert_eq!(v["model"], model, "{path}");

        let text = post(path, true).await.unwrap().text().await.unwrap();
        let events: Vec<serde_json::Value> =
            text.lines().filter_map(|l| l.strip_prefix("data: ")).map(|p| serde_json::from_str(p).unwrap()).collect();
        assert_eq!(events.len(), 2, "{text}");
        assert!(events.iter().all(|e| e["model"] == model), "{path}: {text}");
        if path.starts_with("/upstream/") {
            assert_eq!(text, NATIVE_SSE);
        }
    }
}

#[tokio::test]
async fn rerank_and_systemone_metered() {
    let (ctx, _backend) = setup_routes(false, |_| {}).await;
    // `m` is mapped, `other` is not.
    expect(&ctx, "POST", "/v1/rerank", Some(&ctx.key), r#"{"model":"other"}"#, 200, "").await;
    expect(&ctx, "POST", "/v1/systemone", Some(&ctx.key), r#"{"model":"m"}"#, 200, "").await;
    let row = |endpoint: &str, model: &str| (endpoint.to_string(), model.to_string(), 5, 1, "upstream".to_string());
    assert_eq!(usage_rows(&ctx.db, 2).await, [row("/v1/rerank", "other"), row("/v1/systemone", "m")]);
}

#[tokio::test]
async fn text_only_routes_are_not_estimated() {
    let (ctx, _backend) = setup_routes(false, |_| {}).await;
    let paths = ["/apply-template", "/detokenize", "/tokenize", "/upstream/other/tokenize", "/v1/tokenize"];
    for stream in ["", r#","stream":true"#] {
        let body = format!(r#"{{"model":"other","content":"one two three","uncounted":true{stream}}}"#);
        for path in paths {
            expect(&ctx, "POST", path, Some(&ctx.key), &body, 200, "").await;
        }
        expect(&ctx, "POST", "/v1/zzz", Some(&ctx.key), &body, 200, "").await;
    }
    let mut rows = usage_rows(&ctx.db, 12).await;
    let estimated = rows.split_off(10);
    assert!(estimated.iter().all(|r| r.0 == "/v1/zzz" && r.2 > 0 && r.4 == "estimated"), "{estimated:?}");
    assert!(rows.iter().all(|r| (r.2, r.3, r.4.as_str()) == (0, 0, "none")), "{rows:?}");
}

#[tokio::test]
async fn native_completion_stream_is_metered() {
    let (ctx, backend) = setup_routes(false, |_| {}).await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/completion", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({"model": "m", "prompt": "a prompt", "stream": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let text = resp.text().await.unwrap();
    assert!(text.contains("\"tokens_predicted\":2"), "the last event reaches the client: {text}");
    assert!(backend.one().json().get("stream_options").is_none());
    assert_eq!(usage_rows(&ctx.db, 1).await, [("/completion".into(), "m".into(), 7, 2, "upstream".into())]);
}

#[tokio::test]
async fn body_limit_covers_the_new_routes() {
    for merged in [false, true] {
        let (ctx, backend) = setup_routes(merged, |st| st.max_body_bytes = 1000).await;
        let body = |pad: usize| format!(r#"{{"model":"m","x":"{}"}}"#, "y".repeat(pad));
        for path in ["/sys1", "/api/a", "/infill", "/upstream/m/completion"] {
            expect(&ctx, "POST", path, Some(&ctx.key), &body(2000), 413, "").await;
            assert!(backend.take().is_empty(), "{path}");
            expect(&ctx, "POST", path, Some(&ctx.key), &body(500), 200, "").await;
            backend.one();
        }
    }
}

/// `setup`, plus the GPU meter of the running proxy. The mock is backend 1.
async fn setup_metered() -> (Ctx, std::sync::Arc<inginx::gpu::GpuMeters>) {
    let mut gpu = None;
    let ctx = setup_with(|st| gpu = Some(st.gpu.clone())).await;
    (ctx, gpu.unwrap())
}

async fn wait_active(gpu: &std::sync::Arc<inginx::gpu::GpuMeters>, n: usize, what: &str) {
    for _ in 0..400 {
        if gpu.active(1) == n {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("{what}: {} requests metered, expected {n}", gpu.active(1));
}

fn post_v1(ctx: &Ctx, path: &str) -> reqwest::RequestBuilder {
    reqwest::Client::new()
        .post(format!("http://{}/v1/{path}", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({"model":"m","stream":true,"messages":[{"role":"user","content":"hello"}]}))
}

#[tokio::test]
async fn meter_is_released_after_finished_replies() {
    let (ctx, gpu) = setup_metered().await;
    for path in ["chat/completions", "decisions", "broken", "flaky"] {
        let resp = post_v1(&ctx, path).send().await.unwrap();
        let _ = resp.bytes().await.unwrap();
        wait_active(&gpu, 0, path).await;
    }
}

#[tokio::test]
async fn meter_is_released_when_the_client_leaves() {
    use futures_util::StreamExt;
    let (ctx, gpu) = setup_metered().await;
    // In the middle of a stream.
    let mut stream = post_v1(&ctx, "stall").send().await.unwrap().bytes_stream();
    stream.next().await.unwrap().unwrap();
    wait_active(&gpu, 1, "open stream").await;
    drop(stream);
    wait_active(&gpu, 0, "dropped stream").await;
    // Before the backend has answered at all.
    let waiting = tokio::spawn(post_v1(&ctx, "hang").send());
    wait_active(&gpu, 1, "unanswered request").await;
    waiting.abort();
    wait_active(&gpu, 0, "abandoned request").await;
}

#[tokio::test]
async fn tokenize_and_get_are_not_metered() {
    let (ctx, gpu) = setup_metered().await;
    let tokenize = tokio::spawn(post_v1(&ctx, "tokenize").send());
    let get = reqwest::Client::new()
        .get(format!("http://{}/v1/hang", ctx.inginx))
        .bearer_auth(&ctx.key)
        .json(&serde_json::json!({"model":"m"}))
        .send();
    let get = tokio::spawn(get);
    for _ in 0..30 {
        assert_eq!(gpu.active(1), 0);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(!tokenize.is_finished() && !get.is_finished());
    tokenize.abort();
    get.abort();
}

type GpuRow = (Option<i64>, Option<i64>, Option<i64>, Option<i64>);

/// (prompt, output, unsplit, first token) of the only logged request.
async fn gpu_row(ctx: &Ctx) -> GpuRow {
    wait_for_rows(&ctx.db, 1).await;
    ctx.db
        .call(|c| {
            Ok(c.query_row(
                "SELECT gpu_prompt_ms, gpu_output_ms, gpu_unsplit_ms, first_token_ms FROM requests",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn streamed_reply_stores_split_gpu_time() {
    let ctx = setup().await;
    let _ = post_v1(&ctx, "chat/completions").send().await.unwrap().bytes().await.unwrap();
    let (prompt, output, unsplit, first) = gpu_row(&ctx).await;
    assert!(prompt.unwrap() > 0 && output.unwrap() > 0, "{prompt:?} {output:?}");
    assert_eq!(unsplit, Some(0));
    assert!(first.unwrap() > 0);
}

#[tokio::test]
async fn failed_reply_stores_no_gpu_time() {
    let ctx = setup_with(|st| st.upstream_retry_on_5xx = false).await;
    assert_eq!(post_v1(&ctx, "broken").send().await.unwrap().status(), 502);
    assert_eq!(gpu_row(&ctx).await, (None, None, None, None));
}

/// A mapping row that converts OpenAI Decisions to System One.
#[tokio::test]
async fn decisions_converted_to_systemone() {
    use axum::{response::IntoResponse, routing::post, Json};
    let ctx = setup().await;
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
    let record = seen.clone();
    let upstream = spawn_app(axum::Router::new().route(
        "/v1/systemone",
        post(move |Json(b): Json<serde_json::Value>| async move {
            let state = b["state"].as_str().unwrap_or("").to_string();
            record.lock().unwrap().push(b);
            match state.as_str() {
                "fail" => {
                    let error = serde_json::json!({"error": {"message": "too long", "code": 400}});
                    (axum::http::StatusCode::BAD_REQUEST, Json(error)).into_response()
                }
                "silent" => Json(serde_json::json!({"answers": {}})).into_response(),
                _ => Json(serde_json::json!({
                    "model": "/models/d.gguf",
                    "answers": {"spam": {"type": "noul", "noul": 0.02}},
                    "usage": {"input_tokens": 11, "output_tokens": 0}
                }))
                .into_response(),
            }
        }),
    ))
    .await;
    let b = registry::add_backend(&ctx.db, "d", &format!("http://{upstream}/v1"), None, false).await.unwrap();
    let m = registry::add_model(&ctx.db, b, "d-upstream", "d").await.unwrap();
    let map = routes::create_map(&ctx.db, "decisions").await.unwrap();
    let convert = Some(inginx::convert::Conversion::DecisionsToSystemOne);
    routes::add_row(&ctx.db, map, "/v1/decisions", "/v1/systemone", convert).await.unwrap();
    registry::set_model_route_map(&ctx.db, m, Some(map)).await.unwrap();
    let key = scoped_key(&ctx, &["d"]).await;

    let ask = |input: &str| {
        serde_json::json!({
            "model": "d", "input": input,
            "questions": [{"type": "predicate", "name": "spam", "instructions": "Is this spam?"}],
        })
        .to_string()
    };
    let path = "/v1/decisions";
    let (status, v) = raw_request(ctx.inginx, "POST", path, Some(&key), &ask("hi")).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["model"], "d");
    assert_eq!(v["answers"], serde_json::json!([{"type": "predicate", "name": "spam", "probability": 0.02}]));
    assert_eq!(v["usage"]["total_tokens"], 11);
    assert_eq!(
        seen.lock().unwrap().remove(0),
        serde_json::json!({
            "model": "d-upstream", "state": "hi",
            "questions": {"spam": {"type": "noul", "instructions": "Is this spam?"}},
        })
    );
    assert_eq!(usage_rows(&ctx.db, 1).await, [(path.into(), "d".into(), 11, 0, "upstream".into())]);

    // Refused before the backend is asked.
    expect(&ctx, "POST", path, Some(&key), r#"{"model":"d","input":"hi"}"#, 400, "invalid_body").await;
    assert!(seen.lock().unwrap().is_empty());

    // The backend's own errors pass; an answer that misses a question does not.
    let (status, v) = raw_request(ctx.inginx, "POST", path, Some(&key), &ask("fail")).await;
    assert_eq!((status, &v["error"]["message"]), (400, &serde_json::json!("too long")));
    expect(&ctx, "POST", path, Some(&key), &ask("silent"), 502, "upstream_error").await;
    wait_for_rows(&ctx.db, 3).await;
    let failed: i64 = ctx
        .db
        .call(|c| Ok(c.query_row("SELECT count(*) FROM requests WHERE status = 502", [], |r| r.get(0))?))
        .await
        .unwrap();
    assert_eq!(failed, 1);
}

/// Speaks the Messages API like Anthropic's: refuses what that refuses and
/// records each request with its headers.
async fn spawn_anthropic(
) -> (SocketAddr, std::sync::Arc<std::sync::Mutex<Vec<(axum::http::HeaderMap, serde_json::Value)>>>) {
    use axum::{extract::Query, http::HeaderMap, response::IntoResponse, routing::get, routing::post, Json};
    use serde_json::{json, Value};
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = seen.clone();
    let messages = move |headers: HeaderMap, Json(b): Json<Value>| async move {
        let fail = |status: u16, kind: &str, message: &str| {
            let error = json!({"type": "error", "error": {"type": kind, "message": message}, "request_id": "req_1"});
            (axum::http::StatusCode::from_u16(status).unwrap(), Json(error)).into_response()
        };
        if headers.get("x-api-key").is_none_or(|k| k != "sk-ant") || headers.contains_key("authorization") {
            return fail(401, "authentication_error", "invalid x-api-key");
        }
        if !headers.contains_key("anthropic-version") || !b["max_tokens"].is_u64() || !b["stream_options"].is_null() {
            return fail(400, "invalid_request_error", "malformed");
        }
        record.lock().unwrap().push((headers, b.clone()));
        if b["messages"][0]["content"][0]["text"] == "overload" {
            return fail(529, "overloaded_error", "Overloaded");
        }
        let start = json!({"input_tokens": 10, "cache_read_input_tokens": 300, "cache_creation_input_tokens": 5,
            "cache_creation": {"ephemeral_5m_input_tokens": 3, "ephemeral_1h_input_tokens": 2}, "output_tokens": 1});
        let message = |content: Value, usage: Value| {
            json!({"id": "msg_1", "type": "message", "role": "assistant", "model": b["model"], "content": content,
                   "stop_reason": "end_turn", "usage": usage})
        };
        if b["stream"] != true {
            let usage = json!({"input_tokens": 10, "cache_read_input_tokens": 300, "output_tokens": 4});
            return Json(message(json!([{"type": "text", "text": "Hello"}]), usage)).into_response();
        }
        let events = [
            json!({"type": "message_start", "message": message(json!([]), start)}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Hel"}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "lo"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 4}}),
            json!({"type": "message_stop"}),
        ];
        let body: String =
            events.iter().map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())).collect();
        ([("content-type", "text/event-stream; charset=utf-8")], body).into_response()
    };
    let models = |headers: HeaderMap, Query(q): Query<std::collections::HashMap<String, String>>| async move {
        if headers.get("x-api-key").is_none_or(|k| k != "sk-ant") || !headers.contains_key("anthropic-version") {
            return axum::http::StatusCode::UNAUTHORIZED.into_response();
        }
        let all = (0..30).map(|i| json!({"type": "model", "id": format!("claude-{i}")}));
        let limit = q.get("limit").and_then(|l| l.parse().ok()).unwrap_or(20);
        Json(json!({"data": all.take(limit).collect::<Vec<_>>(), "has_more": limit < 30})).into_response()
    };
    let app = axum::Router::new()
        .route("/v1/messages", post(messages))
        .route("/v1/messages/count_tokens", post(|| async { Json(json!({"input_tokens": 99})) }))
        .route("/v1/models", get(models));
    (spawn_app(app).await, seen)
}

#[tokio::test]
async fn anthropic_backend_serves_both_formats() {
    use serde_json::{json, Value};
    let ctx = setup().await;
    let (upstream, seen) = spawn_anthropic().await;
    let url = format!("http://{upstream}");
    let api = registry::Api::Anthropic;
    let b = registry::add_backend_as(&ctx.db, api, "claude", &url, Some("sk-ant".into()), false).await.unwrap();
    assert_eq!(registry::sync_models(&ctx.db, b).await.unwrap().added.len(), 30);
    let model = registry::resolve(&ctx.db, "claude-3").await.unwrap().unwrap().0;
    registry::set_model_alias(&ctx.db, model.id, "smart").await.unwrap();
    let key = scoped_key(&ctx, &["smart"]).await;

    // Translated, buffered.
    let ask = |text: &str| json!({"model": "smart", "cache_control": {"type": "ephemeral"}, "messages": [{"role": "user", "content": text}]});
    let chat = "/v1/chat/completions";
    let (status, v) = raw_request(ctx.inginx, "POST", chat, Some(&key), &ask("hi").to_string()).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!((&v["model"], &v["choices"][0]["message"]["content"]), (&json!("smart"), &json!("Hello")));
    let (headers, body) = seen.lock().unwrap().remove(0);
    assert_eq!(body["cache_control"], json!({"type": "ephemeral"}));
    assert_eq!((&body["model"], headers["anthropic-version"].to_str().unwrap()), (&json!("claude-3"), "2026-10-21"));

    // The backend's error reaches the client; a request that can't be translated doesn't reach the backend.
    let (status, v) = raw_request(ctx.inginx, "POST", chat, Some(&key), &ask("overload").to_string()).await;
    assert_eq!((status, &v["error"]["message"]), (529, &json!("Overloaded")));
    let mut two = ask("hi");
    two["n"] = 2.into();
    expect(&ctx, "POST", chat, Some(&key), &two.to_string(), 400, "invalid_body").await;
    seen.lock().unwrap().clear();

    // Translated, streamed. The usage chunk comes only if asked for.
    let client = reqwest::Client::new();
    for (options, usage_events) in [(json!(null), 0), (json!({"include_usage": true}), 1)] {
        let mut body = ask("hi");
        body["stream"] = true.into();
        body["stream_options"] = options;
        let resp =
            client.post(format!("http://{}{chat}", ctx.inginx)).bearer_auth(&key).json(&body).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        let text = resp.text().await.unwrap();
        assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
        let events: Vec<Value> =
            text.lines().filter_map(|l| serde_json::from_str(l.strip_prefix("data: ")?).ok()).collect();
        assert!(events.iter().all(|e| e["object"] == "chat.completion.chunk" && e["model"] == "smart"), "{text}");
        let said: String = events.iter().filter_map(|e| e["choices"][0]["delta"]["content"].as_str()).collect();
        assert_eq!(said, "Hello");
        assert_eq!(events.iter().filter(|e| e["usage"].is_object()).count(), usage_events, "{text}");
    }

    // Anthropic's own format, with the key where its clients put it.
    let messages = format!("http://{}/v1/messages", ctx.inginx);
    let native = json!({"model": "smart", "max_tokens": 9, "stream": true,
                        "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}]});
    let req = client.post(&messages).header("x-api-key", &key).header("anthropic-version", "2023-06-01").json(&native);
    let resp = req.send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let text = resp.text().await.unwrap();
    assert!(text.starts_with("event: message_start\n") && text.contains(r#""model":"smart""#), "{text}");
    let (headers, body) = seen.lock().unwrap().pop().unwrap();
    assert_eq!(headers["anthropic-version"], "2023-06-01");
    assert_eq!((&body["model"], &body["max_tokens"]), (&json!("claude-3"), &json!(9)));
    let (status, v) =
        raw_request(ctx.inginx, "POST", "/v1/messages/count_tokens", Some(&key), &native.to_string()).await;
    assert_eq!((status, &v["input_tokens"]), (200, &json!(99)));

    let up = |path: &str, input, output| (path.to_string(), "smart".to_string(), input, output, "upstream".to_string());
    let rows = usage_rows(&ctx.db, 6).await;
    assert_eq!(rows[0], up(chat, 310, 4));
    assert_eq!(rows[2..5], [up(chat, 315, 4), up(chat, 315, 4), up("/v1/messages", 315, 4)]);
    assert_eq!((rows[5].2, rows[5].4.as_str()), (0, "none"), "counting tokens uses none");
    for (table, prefix) in [("requests", ""), ("usage_hourly", "cmp_")] {
        let sql = format!("SELECT SUM({prefix}cache_write_tokens), SUM({prefix}cache_write_1h_tokens) FROM {table}");
        let written: (i64, i64) =
            ctx.db.call(move |c| Ok(c.query_row(&sql, [], |r| Ok((r.get(0)?, r.get(1)?)))?)).await.unwrap();
        assert_eq!(written, (15, 6), "{table}: three streams");
    }
}

/// A key sent as `x-api-key` is inginx's own and stays here.
#[tokio::test]
async fn x_api_key_is_accepted_and_not_forwarded() {
    let ctx = setup().await;
    let url = format!("http://{}/v1/echo-headers", ctx.inginx);
    let body = serde_json::json!({"model": "m"});
    for both in [false, true] {
        let mut req = reqwest::Client::new().post(&url).header("x-api-key", &ctx.key).json(&body);
        if both {
            req = req.bearer_auth(&ctx.key);
        }
        let resp = req.send().await.unwrap();
        assert_eq!(resp.status(), 200);
        let seen = resp.text().await.unwrap();
        assert!(seen.starts_with('{') && !seen.contains(&ctx.key), "{seen}");
    }
    let resp = reqwest::Client::new().post(&url).header("x-api-key", "sk_wrong").json(&body).send().await.unwrap();
    assert_eq!(resp.status(), 401);
}
