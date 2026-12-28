use crate::db::{now, Db};
use crate::keys::ApiKey;
use crate::logstore::{LogRecord, LogWriter};
use crate::queue::QueueId;
use crate::ratelimit::{client_ip, LoginThrottle, PeerAddr};
use crate::routes::{self, Plan, PlanInput};
use crate::tunnel::Peers;
use crate::{anthropic, keys, metering, registry, route};
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Extension, Request, State},
    handler::Handler,
    http::{header, HeaderMap, Method, StatusCode, Uri},
    middleware::{from_fn_with_state, Next},
    response::{IntoResponse, Response},
    routing::{any, get},
    Json, Router,
};
use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

#[derive(Clone)]
pub struct AppState {
    pub db: Db,
    pub log: LogWriter,
    pub http: reqwest::Client,
    pub login_throttle: Arc<LoginThrottle>,
    /// Largest request body the proxy will buffer. Carried on the state so the
    /// admin router, which shares the state, can leave its own small default
    /// in place — this ceiling is for the proxy alone.
    pub max_body_bytes: usize,
    /// Whether to believe `X-Real-IP` / `X-Forwarded-For` / `X-Forwarded-Proto`
    /// from a fronting reverse proxy. See `config::Config::trust_proxy_headers`.
    pub trust_proxy_headers: bool,
    /// Ceiling on the wait for upstream response headers. `None` disables it.
    /// Without one, a backend that accepts the connection and then goes quiet
    /// holds the request open forever and — because the log record is written
    /// only once the response is in hand — leaves nothing in the log.
    pub upstream_timeout: Option<std::time::Duration>,
    /// Ceiling on the gap between two bytes of a streaming response.
    pub upstream_stream_idle: Option<std::time::Duration>,
    /// Retry once when a non-streaming request comes back 502/503. A model
    /// swapper answers that way while it is starting a model.
    pub upstream_retry_on_5xx: bool,
    /// Brute-force wall for `/v1` API-key authentication, keyed on the client
    /// address exactly as the admin login's is.
    pub api_throttle: Arc<LoginThrottle>,
    /// Queues for backends with a concurrency limit.
    pub queues: Arc<crate::queue::Queues>,
    /// GPU time of the requests now running, per backend.
    pub gpu: Arc<crate::gpu::GpuMeters>,
    /// Like `http`, but never negotiates HTTP/2, which has no `Upgrade`.
    pub http_upgrade: reqwest::Client,
    /// The open WebSocket connections.
    pub tunnels: Arc<crate::tunnel::Tunnels>,
}

impl AppState {
    /// Builds an `AppState` with the security knobs at their production
    /// defaults, so a test names only the three things it varies. Not behind
    /// `#[cfg(test)]` because the integration tests are a separate crate.
    #[doc(hidden)]
    pub fn for_test(db: Db, log: LogWriter, http: reqwest::Client) -> Self {
        Self {
            db,
            log,
            http_upgrade: http.clone(),
            http,
            login_throttle: Arc::new(LoginThrottle::new(5, std::time::Duration::from_secs(300))),
            max_body_bytes: 32 * 1024 * 1024,
            trust_proxy_headers: false,
            upstream_timeout: Some(std::time::Duration::from_secs(300)),
            upstream_stream_idle: Some(std::time::Duration::from_secs(120)),
            upstream_retry_on_5xx: true,
            api_throttle: Arc::new(LoginThrottle::new(20, std::time::Duration::from_secs(300))),
            queues: crate::queue::Queues::new(crate::queue::QueueConfig::default()),
            gpu: Arc::default(),
            tunnels: Arc::default(),
        }
    }
}

pub fn router(state: AppState) -> Router {
    let limit = state.max_body_bytes;
    let auth = from_fn_with_state(state.clone(), require_api_key);
    let mut router = Router::new()
        .route("/v1/models", get(models_handler))
        .route("/v1/{*path}", any(proxy_handler))
        .route("/upstream/{*rest}", any(proxy_handler));
    for path in routes::BUILTIN_ROOT {
        router = router.route(path, any(proxy_handler));
    }
    router
        // The order matters. `from_fn` middleware runs before the handler's
        // own extractors, so the key is checked while the request body is
        // still a stream on the wire — an unauthenticated caller is turned
        // away before a single byte of a body is buffered. The body limit is
        // the backstop for everyone who *is* authenticated.
        .route_layer(auth.clone())
        // Mapped paths change at runtime, so they are matched here. The last
        // layer runs first: an unknown path is a 404 without an auth attempt.
        .fallback(proxy_handler.layer(auth).layer(from_fn_with_state(state.clone(), require_mapped_path)))
        .layer(DefaultBodyLimit::max(limit))
        // Outermost, so every response carries an id, 401s included.
        .layer(axum::middleware::from_fn(assign_request_id))
        .with_state(state)
}

/// Lets a request through if some mapping exposes its path.
async fn require_mapped_path(State(st): State<AppState>, req: Request, next: Next) -> Response {
    match st.db.catalog() {
        Ok(cat) if cat.is_exposed(req.uri().path()) => next.run(req).await,
        Ok(_) => path_not_found(),
        Err(e) => lookup_failed(&e),
    }
}

fn path_not_found() -> Response {
    openai_error(StatusCode::NOT_FOUND, "Unknown request path", "not_found")
}

fn refused(r: route::Refusal) -> Response {
    openai_error(r.status, &r.message, r.code)
}

pub const REQUEST_ID: &str = "x-request-id";

/// The id of a request's log row, assigned when it arrives.
#[derive(Clone, Debug)]
pub struct RequestId(pub String);

/// Gives the request an id and returns it as `x-request-id`, so a client
/// reporting a problem can name the exact log row. Requests turned away
/// before they are forwarded (a 404 for an unknown model) carry one too, but
/// leave no row.
async fn assign_request_id(mut req: Request, next: Next) -> Response {
    let id = ulid::Ulid::generate().to_string();
    req.extensions_mut().insert(RequestId(id.clone()));
    let mut resp = next.run(req).await;
    if let Ok(v) = header::HeaderValue::from_str(&id) {
        resp.headers_mut().insert(REQUEST_ID, v);
    }
    resp
}

/// Pulls the bearer token, authenticates it, and stashes the resolved key for
/// the handler — all before the body is read. A miss returns the OpenAI-shaped
/// 401 here rather than deep in a handler that would first have paid to buffer
/// the body. See the note in `router` for why this is a layer and not a step
/// inside `proxy_handler`.
async fn require_api_key(State(st): State<AppState>, mut req: Request, next: Next) -> Response {
    // A write reached the database but not the in-memory catalog: the old
    // snapshot might still let a revoked key in, so nobody is let in.
    if let Err(e) = st.db.catalog() {
        return lookup_failed(&e);
    }
    let ip = client_ip(
        req.headers(),
        PeerAddr(req.extensions().get::<axum::extract::ConnectInfo<std::net::SocketAddr>>().map(|ci| ci.0)),
        st.trust_proxy_headers,
    );
    // A locked-out address is turned away before the hash comparison and
    // before anything is written to the log, so a guesser can neither spend
    // our CPU nor flood the request log by hammering the endpoint.
    if let Some(left) = st.api_throttle.check(ip) {
        return openai_error(
            StatusCode::TOO_MANY_REQUESTS,
            &format!("Too many failed authentication attempts. Try again in {}s.", left.as_secs().max(1)),
            "rate_limit_exceeded",
        );
    }
    let endpoint = req.uri().path().to_string();
    let req_headers = headers_json(req.headers());
    let request_id = req.extensions().get::<RequestId>().map(|r| r.0.clone()).unwrap_or_default();
    let Some(token) = client_key(req.headers()) else {
        st.api_throttle.on_failure(ip);
        log_auth_failure(&st, request_id, endpoint, req_headers, "missing API key");
        return openai_error(StatusCode::UNAUTHORIZED, "Missing API key", "invalid_api_key");
    };
    match keys::authenticate(&st.db, token).await {
        Ok(Some(key)) => {
            st.api_throttle.on_success(ip);
            req.extensions_mut().insert(key);
            next.run(req).await
        }
        Ok(None) => {
            st.api_throttle.on_failure(ip);
            log_auth_failure(&st, request_id, endpoint, req_headers, "invalid API key");
            openai_error(StatusCode::UNAUTHORIZED, "Invalid API key", "invalid_api_key")
        }
        Err(e) => {
            tracing::error!("auth failure: {e}");
            lookup_failed(&e)
        }
    }
}

/// Writes the log row for a rejected request. Rejections used to return from
/// the middleware without touching the log at all, which made credential
/// stuffing against `/v1` invisible in the GUI — the one thing an operator
/// most wants to see. The body is deliberately absent: the layer runs before
/// it is read, so an unauthenticated caller still cannot make us buffer one.
fn log_auth_failure(st: &AppState, request_id: String, endpoint: String, req_headers: String, error: &str) {
    st.log.send_rejected(LogRecord {
        id: request_id,
        ts: now(),
        key_id: None,
        model: None,
        backend_id: None,
        upstream_name: None,
        endpoint,
        status: 401,
        latency_ms: 0,
        ttfb_ms: None,
        usage: metering::Usage::default(),
        usage_source: "none",
        error: Some(error.to_string()),
        req_headers,
        resp_headers: "{}".into(),
        req_body: Bytes::new(),
        resp_body: Bytes::new(),
        queue_ms: None,
        gpu: None,
    });
}

/// 503 while the catalog is stale, 500 for anything else.
fn lookup_failed(e: &anyhow::Error) -> Response {
    if e.is::<crate::db::CatalogUnavailable>() {
        return openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "The proxy's key and model list could not be refreshed; try again shortly.",
            "catalog_unavailable",
        );
    }
    openai_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error", "internal")
}

pub fn openai_error(status: StatusCode, msg: &str, code: &str) -> Response {
    let err_type = if status.is_client_error() { "invalid_request_error" } else { "api_error" };
    (
        status,
        Json(serde_json::json!({
            "error": {"message": msg, "type": err_type, "code": code}
        })),
    )
        .into_response()
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers.get(header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ")
}

const X_API_KEY: &str = "x-api-key";

/// The client's inginx key. Anthropic's clients may send it as `x-api-key`.
fn client_key(headers: &HeaderMap) -> Option<&str> {
    bearer(headers).or_else(|| headers.get(X_API_KEY)?.to_str().ok())
}

/// True for a header whose value is a secret we must never write to the log
/// store. `Authorization` was the only name redacted before, on the
/// assumption that it is the only place a credential rides — but a client can
/// authenticate to an upstream with `X-Api-Key`, carry a session in `Cookie`,
/// or invent a header for a token, and every one of those was landing in the
/// database in cleartext and rendering in the log viewer. Match by shape
/// rather than by an exhaustive list: any name that says key, token, secret,
/// auth, cookie, session or password is redacted, which catches the vendor
/// headers we have not thought of as well as the ones we have. Browsers can
/// send a token for a WebSocket only as a subprotocol, hence `protocol`.
fn is_sensitive_header(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    const NEEDLES: [&str; 9] =
        ["authorization", "cookie", "key", "token", "secret", "auth", "session", "password", "websocket-protocol"];
    NEEDLES.iter().any(|needle| n.contains(needle))
}

/// Serializes headers as a JSON object, redacting the value of any header that
/// looks like it carries a credential. See `is_sensitive_header`.
fn headers_json(headers: &HeaderMap) -> String {
    let map: serde_json::Map<String, serde_json::Value> = headers
        .iter()
        .map(|(k, v)| {
            let val = if is_sensitive_header(k.as_str()) {
                "***redacted***".to_string()
            } else {
                v.to_str().unwrap_or("<binary>").to_string()
            };
            (k.to_string(), serde_json::Value::String(val))
        })
        .collect();
    serde_json::Value::Object(map).to_string()
}

fn resp_headers_json(headers: &reqwest::header::HeaderMap) -> String {
    let map: serde_json::Map<String, serde_json::Value> = headers
        .iter()
        .map(|(k, v)| {
            // An upstream's `Set-Cookie` is as much a credential as the
            // request's `Authorization`; redact the response side by the same
            // rule.
            let val = if is_sensitive_header(k.as_str()) {
                "***redacted***".to_string()
            } else {
                v.to_str().unwrap_or("<binary>").to_string()
            };
            (k.to_string(), serde_json::Value::String(val))
        })
        .collect();
    serde_json::Value::Object(map).to_string()
}

async fn models_handler(State(st): State<AppState>, Extension(key): Extension<ApiKey>) -> Response {
    match registry::models_for_key(&st.db, &key).await {
        Ok(models) => Json(serde_json::json!({
            "object": "list",
            // `created` is required by stricter clients (some LangChain and
            // LibreChat builds refuse a model entry without it). Rows written
            // before the column existed carry 0, which is a valid timestamp.
            "data": models.iter().map(|m| serde_json::json!({
                "id": m.alias, "object": "model", "owned_by": "inginx",
                "created": m.created_at
            })).collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(e) => {
            tracing::error!("models query failed: {e}");
            lookup_failed(&e)
        }
    }
}

/// Headers that belong to this connection rather than to the request, plus the
/// two we always set ourselves. `Authorization` is dropped because the client's
/// inginx key means nothing upstream — the backend's own key, if any, is added
/// after this loop — and `Accept-Encoding` because a compressed upstream body
/// would defeat both the usage extraction and the log store.
fn is_hop_by_hop(name: &str) -> bool {
    const DENY: [&str; 13] = [
        "authorization",
        "accept-encoding",
        "connection",
        "content-length",
        "cookie",
        "host",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ];
    let n = name.to_ascii_lowercase();
    DENY.contains(&n.as_str())
}

/// Why a request never produced a response. The two cases want different
/// status codes: a backend we could not reach is a 502, a backend that took
/// the request and went quiet is a 504 — and telling them apart in the log is
/// the difference between "the GPU box is down" and "the model would not load".
pub(crate) enum UpstreamError {
    Timeout(u64),
    Transport(String),
}

impl UpstreamError {
    fn status(&self) -> StatusCode {
        match self {
            UpstreamError::Timeout(_) => StatusCode::GATEWAY_TIMEOUT,
            UpstreamError::Transport(_) => StatusCode::BAD_GATEWAY,
        }
    }
    fn code(&self) -> &'static str {
        match self {
            UpstreamError::Timeout(_) => "upstream_timeout",
            UpstreamError::Transport(_) => "upstream_unreachable",
        }
    }
    fn message(&self) -> String {
        match self {
            UpstreamError::Timeout(s) => {
                format!("Upstream backend did not respond within {s}s")
            }
            UpstreamError::Transport(e) => format!("Upstream backend unreachable: {e}"),
        }
    }
}

/// Sends one attempt, bounded by `timeout` if there is one. The timeout covers
/// the wait for response *headers*; the body has its own.
async fn send_upstream(
    req: reqwest::RequestBuilder,
    timeout: Option<std::time::Duration>,
) -> Result<reqwest::Response, UpstreamError> {
    match timeout {
        Some(d) => tokio::time::timeout(d, req.send())
            .await
            .map_err(|_| UpstreamError::Timeout(d.as_secs()))?
            .map_err(|e| UpstreamError::Transport(e.to_string())),
        None => req.send().await.map_err(|e| UpstreamError::Transport(e.to_string())),
    }
}

/// True when a request body is text we can meaningfully count tokens in. A
/// multipart upload (audio, images) is not, and neither is anything that is
/// not valid UTF-8 — see the `usage_source = "none"` path in `proxy_handler`.
fn is_countable_body(content_type: &str) -> bool {
    let ct = content_type.to_ascii_lowercase();
    !ct.starts_with("multipart/")
        && !ct.starts_with("audio/")
        && !ct.starts_with("image/")
        && !ct.starts_with("video/")
        && !ct.starts_with("application/octet-stream")
}

/// True when the body already carries an OpenAI-shaped `error` object, in
/// which case it is passed through untouched.
fn looks_like_openai_error(body: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("error").cloned())
        .map(|e| e.is_object() || e.is_string())
        .unwrap_or(false)
}

/// Wraps a non-OpenAI upstream failure body in the shape every client parses,
/// keeping the upstream's own words as the message. Long bodies (an HTML error
/// page, say) are truncated — the full text is in the request log.
fn normalized_upstream_error(status: reqwest::StatusCode, body: &[u8]) -> Response {
    const MAX: usize = 2048;
    let text = String::from_utf8_lossy(body);
    let text = text.trim();
    let mut msg = if text.is_empty() {
        format!("Upstream backend returned {status}")
    } else if text.len() > MAX {
        format!("{}…", &text[..text.floor_char_boundary(MAX)])
    } else {
        text.to_string()
    };
    if msg.len() > MAX + 8 {
        msg.truncate(MAX);
    }
    let status = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    openai_error(status, &msg, "upstream_error")
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Maps the backend's model name in a response back to the alias the client
/// asked for. Returns `None` when there is nothing to change.
///
/// inginx rewrites the model on the way in; without this the way out still
/// named the backend — a chat completion answered `"model":
/// "unsloth/Qwen3.5-9B-GGUF:q5_k_m"` to a client that asked for
/// `gpgpu/qwen3-5`. That leaks the operator's file layout and quantization
/// choices to every caller, and clients that check the response model against
/// the request see a mismatch. Only a value equal to the upstream name is
/// replaced, so an unrelated `model` field is left alone.
pub(crate) fn rewrite_model_json(body: &[u8], upstream: &str, alias: &str) -> Option<Vec<u8>> {
    if upstream == alias {
        return None;
    }
    let mut v: serde_json::Value = serde_json::from_slice(body).ok()?;
    if !replace_model_value(&mut v, upstream, alias) {
        return None;
    }
    serde_json::to_vec(&v).ok()
}

/// Replaces `model` at the top level, in `message` (the start of an Anthropic
/// stream) and one level into a `data` array (where embeddings and image
/// responses put theirs). Reports whether anything
/// changed.
fn replace_model_value(v: &mut serde_json::Value, upstream: &str, alias: &str) -> bool {
    let mut changed = false;
    let mut set = |obj: &mut serde_json::Value| {
        if obj.get("model").and_then(|m| m.as_str()) == Some(upstream) {
            obj["model"] = serde_json::Value::String(alias.to_string());
            changed = true;
        }
    };
    set(v);
    if let Some(message) = v.get_mut("message") {
        set(message);
    }
    if let Some(items) = v.get_mut("data").and_then(|d| d.as_array_mut()) {
        for item in items {
            if item.get("model").and_then(|m| m.as_str()) == Some(upstream) {
                item["model"] = serde_json::Value::String(alias.to_string());
                changed = true;
            }
        }
    }
    changed
}

/// The same substitution inside one SSE event. The event's framing — the
/// `data:` prefix, any other fields, the blank-line terminator — is preserved
/// byte for byte; only the JSON payload of a `data:` line is re-serialized,
/// and only when it actually names the upstream model.
pub(crate) fn rewrite_model_sse(event: &[u8], upstream: &str, alias: &str) -> Option<Vec<u8>> {
    if upstream == alias || find_bytes(event, upstream.as_bytes()).is_none() {
        return None;
    }
    let text = std::str::from_utf8(event).ok()?;
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let terminator = &line[trimmed.len()..];
        match trimmed.strip_prefix("data:") {
            Some(payload) if payload.trim() != "[DONE]" => {
                let mut renamed = None;
                if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(payload.trim()) {
                    if replace_model_value(&mut v, upstream, alias) {
                        renamed = Some(v.to_string());
                    }
                }
                match renamed {
                    Some(json) => {
                        changed = true;
                        out.push_str("data: ");
                        out.push_str(&json);
                        out.push_str(terminator);
                    }
                    None => out.push_str(line),
                }
            }
            _ => out.push_str(line),
        }
    }
    changed.then(|| out.into_bytes())
}

/// False for a path that would not stay where it was put when joined onto a
/// base URL: a `.` or `..` segment, plain or percent-encoded, or a segment
/// that decodes to contain `/` or `\` (which URL parsers treat as `/`).
pub(crate) fn path_is_safe(path: &str) -> bool {
    path.split('/').all(|segment| match urlencoding::decode(segment) {
        Ok(decoded) => decoded != "." && decoded != ".." && !decoded.contains(['/', '\\']),
        Err(_) => false,
    })
}

/// Whether the route only converts text: no model evaluates a token, so the
/// request's size says nothing about usage.
fn is_text_only_route(endpoint: &str, upstream_rest: Option<&str>) -> bool {
    if upstream_rest.is_none() && endpoint == "/v1/messages/count_tokens" {
        return true;
    }
    let served = upstream_rest.is_some() || endpoint.starts_with("/v1/") || routes::BUILTIN_ROOT.contains(&endpoint);
    let last = upstream_rest.unwrap_or(endpoint).rsplit('/').next();
    served && matches!(last, Some("tokenize" | "detokenize" | "apply-template"))
}

/// One answer for every model a path may not name, naming none.
fn path_model_not_found() -> Response {
    openai_error(
        StatusCode::NOT_FOUND,
        "The model in the request path does not exist or you do not have access to it.",
        "model_not_found",
    )
}

/// Whether the client asks to turn this connection into a WebSocket.
fn is_websocket_upgrade(method: &Method, headers: &HeaderMap) -> bool {
    let has = |name, token: &str| {
        headers
            .get_all(name)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .any(|t| t.trim().eq_ignore_ascii_case(token))
    };
    method == Method::GET && has(header::CONNECTION, "upgrade") && has(header::UPGRADE, "websocket")
}

/// Serves every route but `/v1/models`: `/v1/...`, llama-server's root routes,
/// `/upstream/<model>/...` and mapped paths.
pub async fn proxy_handler(
    State(st): State<AppState>,
    (Extension(key), Extension(request_id)): (Extension<ApiKey>, Extension<RequestId>),
    method: Method,
    uri: Uri,
    on_upgrade: Option<Extension<hyper::upgrade::OnUpgrade>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let on_upgrade = on_upgrade.map(|Extension(u)| u).filter(|_| is_websocket_upgrade(&method, &headers));
    // A WebSocket request has no use for a body, which could name another
    // model than the query.
    let body = if on_upgrade.is_some() { Bytes::new() } else { body };
    let endpoint = uri.path().to_string();
    let started = Instant::now();

    // 1. Authenticate — done in `require_api_key` before the body was read;
    //    the resolved key arrives as an extension.

    // A dot segment, or a slash smuggled in percent-encoded, would be
    // resolved when the path is appended to the backend's base URL, and
    // climb out of it: `/v1/%2e%2e/unload` reaches llama-swap's own routes.
    if !path_is_safe(&endpoint) {
        return openai_error(StatusCode::BAD_REQUEST, "Invalid request path", "invalid_path");
    }

    // 2. Decide where the request goes. Scope rules live in `route`, which
    //    reads the body once: the model checked is the model forwarded.
    let cat = match st.db.catalog() {
        Ok(cat) => cat,
        Err(e) => return lookup_failed(&e),
    };
    let content_type = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let mut upstream_rest = None;
    let mut query = uri.query().map(String::from);
    let by_query = match (&on_upgrade, &query) {
        (Some(_), Some(q)) if !endpoint.starts_with("/upstream/") => match route::route_query(&st.db, &key, q).await {
            Ok(r) => r,
            Err(e) => return lookup_failed(&e),
        },
        _ => None,
    };
    let query_checked = by_query.is_some();
    let routed = match (by_query, endpoint.strip_prefix("/upstream/")) {
        (Some(r), _) => Ok(r.map(|(target, q)| {
            query = Some(q);
            target
        })),
        (None, Some(path)) => {
            let Some((alias, rest)) = cat.split_alias(&key, path) else {
                return path_model_not_found();
            };
            upstream_rest = Some(rest);
            route::route_named(&st.db, &key, alias, &body).await
        }
        (None, None) => {
            // Anthropic's format always reports usage and has no option for it.
            let inject_usage = endpoint.starts_with("/v1/") && endpoint != MESSAGES;
            route::route(&st.db, &key, &content_type, &body, inject_usage).await
        }
    };
    let target = match routed {
        Ok(Ok(t)) => t,
        Ok(Err(refusal)) => return refused(refusal),
        Err(e) => {
            tracing::error!("routing failed: {e}");
            return lookup_failed(&e);
        }
    };
    let route::Target {
        model_id,
        alias: model_alias,
        upstream_model,
        route_map_id,
        backend,
        body: mut upstream_body,
        usage_injected,
    } = target;

    let rows = route_map_id.and_then(|id| cat.route_rows(id));
    let is_upstream = upstream_rest.is_some();
    let row = rows.and_then(|rows| routes::match_rows(rows, &endpoint)).map(|(row, _)| row);
    let mapped = row.is_some();
    // Below `/upstream/<model>/` the backend goes by the path. Anywhere else
    // it goes by the body or the query, which must not name another model.
    if mapped || !is_upstream {
        if !key.all_models && !query_checked && query.as_deref().is_some_and(route::query_names_model) {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "This key must name the model in the request body, not in the query string.",
                "invalid_query",
            );
        }
        if let (true, Some(model)) = (is_upstream, &upstream_model) {
            upstream_body = match route::name_model(&key, &content_type, &body, model) {
                Ok(Ok(b)) => b,
                Ok(Err(refusal)) => return refused(refusal),
                Err(e) => return lookup_failed(&e),
            };
        }
    }
    let speaks_anthropic = backend.api == registry::Api::Anthropic;
    let translate = speaks_anthropic && !mapped && method == Method::POST && endpoint == "/v1/chat/completions";
    let plan = routes::plan(&PlanInput {
        base_url: &backend.base_url,
        path: if translate { MESSAGES } else { &endpoint },
        query: query.as_deref(),
        upstream_model: upstream_model.as_deref(),
        upstream_rest,
        rows,
        exposed_elsewhere: cat.is_exposed(&endpoint),
    });
    let url = match plan {
        Plan::Url(url) => url,
        Plan::NotThisModel => return refused(route::not_found(model_alias.as_deref().unwrap_or(""))),
        Plan::MissingModel => {
            return openai_error(StatusCode::BAD_REQUEST, "you must provide a model parameter", "missing_model")
        }
        Plan::NotServed => return path_not_found(),
        Plan::UnsafePath => return openai_error(StatusCode::BAD_REQUEST, "Invalid request path", "invalid_path"),
    };

    // Checked on the backend's URL, so mapped paths are covered too.
    if !key.all_models
        && model_id.is_some_and(|id| cat.has_ambiguous_path(id))
        && url[routes::backend_root(&backend.base_url).len()..].starts_with("/upstream/")
    {
        return path_model_not_found();
    }

    let mut pending = None;
    if let Some(conversion) = row.and_then(|row| row.convert) {
        match conversion.request(&upstream_body) {
            Ok((converted, p)) => {
                upstream_body = converted.into();
                pending = Some(p);
            }
            Err(message) => return openai_error(StatusCode::BAD_REQUEST, &message, "invalid_body"),
        }
    }

    let mut chat = None;
    if translate {
        match anthropic::request(&upstream_body, now()) {
            Ok((converted, c)) => {
                upstream_body = converted.into();
                chat = Some(c);
            }
            Err(message) => return openai_error(StatusCode::BAD_REQUEST, &message, "invalid_body"),
        }
    }

    // 3. Forward
    let http = if on_upgrade.is_some() { &st.http_upgrade } else { &st.http };
    let mut req = http.request(method.clone(), &url).body(upstream_body.clone());
    // Forward the client's headers except the ones that belong to this hop or
    // that we set ourselves. Only `Content-Type` and `Accept` used to survive,
    // which silently dropped `User-Agent`, `OpenAI-Beta`, `X-Title` and the
    // rest — headers some backends route or meter on.
    for (name, value) in headers.iter() {
        // Our id replaces any the client sent: it names the log row, so it
        // has to be unique, and a client-chosen one need not be.
        if is_hop_by_hop(name.as_str()) || name == REQUEST_ID {
            continue;
        }
        // The client's inginx key, or one that would compete with the backend's.
        if name == X_API_KEY
            && (speaks_anthropic || client_key(&headers).is_some_and(|k| k.as_bytes() == value.as_bytes()))
        {
            continue;
        }
        // The version of the body inginx writes is not the client's to choose.
        if translate && name == ANTHROPIC_VERSION {
            continue;
        }
        req = req.header(name, value);
    }
    if speaks_anthropic && (translate || !headers.contains_key(ANTHROPIC_VERSION)) {
        req = req.header(ANTHROPIC_VERSION, anthropic::VERSION);
    }
    req = backend.authorize(req);
    req = req.header(REQUEST_ID, &request_id.0);
    if on_upgrade.is_some() {
        req = req.header(header::CONNECTION, "Upgrade").header(header::UPGRADE, "websocket");
    }

    let req_headers = headers_json(&headers);
    let mut log_base = LogBase {
        estimate_usage: !is_text_only_route(&endpoint, upstream_rest),
        id: request_id.0,
        key_id: Some(key.id),
        model: model_alias,
        backend_id: backend.id,
        upstream_name: upstream_model.clone(),
        endpoint,
        req_headers,
        req_body: body,
        started,
        queue_ms: None,
        slot: None,
        gpu: None,
    };

    // A queue with a concurrency limit is waited in. A WebSocket stays out of
    // it: it can last for hours, and requests made for it would wait for its
    // slot forever.
    let queues = cat.queues(backend.id);
    let route = queues.route(upstream_model.as_deref().unwrap_or(""));
    let priority = queues.has_priority(upstream_model.as_deref().unwrap_or(""));
    let (queue_id, rules) = queues.queue_for(route);
    if rules.max_concurrent.is_some() && on_upgrade.is_none() {
        let waited = Instant::now();
        let id = QueueId { backend_id: backend.id, queue_id };
        let got = st.queues.acquire(id, rules, key.id, route, upstream_body.len(), priority).await;
        log_base.queue_ms = Some(waited.elapsed().as_millis() as u32);
        match got {
            Ok(slot) => log_base.slot = Some(slot),
            Err(refusal) => {
                let (status, message, code) = match refusal {
                    crate::queue::QueueRefusal::Full => {
                        (StatusCode::TOO_MANY_REQUESTS, "Too many requests are waiting for this backend.", "queue_full")
                    }
                    crate::queue::QueueRefusal::TimedOut => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "The backend is busy; the request waited too long in the queue.",
                        "queue_timeout",
                    ),
                };
                log_failure(&st, log_base, status.as_u16(), message.to_string());
                let mut resp = openai_error(status, message, code);
                resp.headers_mut().insert(header::RETRY_AFTER, header::HeaderValue::from_static("30"));
                return resp;
            }
        }
    }

    // Metered from here: the queue is behind it, the backend's work begins.
    // Text-only routes and plain GETs don't use the GPU.
    let metered = model_id.is_some() && log_base.estimate_usage && method == Method::POST;
    let start_gpu = || metered.then(|| st.gpu.start(backend.id));
    log_base.gpu = start_gpu();

    // Keep a second copy of the request for the swap-in-progress retry below.
    // `try_clone` returns None for a streaming body; ours is always in memory.
    let retry = st.upstream_retry_on_5xx.then(|| req.try_clone()).flatten();

    let mut upstream_resp = match send_upstream(req, st.upstream_timeout).await {
        Ok(r) => r,
        Err(e) => {
            let resp = openai_error(e.status(), &e.message(), e.code());
            let status = e.status().as_u16();
            log_failure(&st, log_base, status, e.message());
            return resp;
        }
    };

    // A model swapper answers 502/503 while it brings a model up. The first
    // request paid for the swap; the second usually lands on a running model.
    // Only safe here because nothing has reached the client yet.
    if let Some(retry_req) = retry {
        if matches!(upstream_resp.status().as_u16(), 502 | 503) {
            tracing::info!(
                status = upstream_resp.status().as_u16(),
                endpoint = %log_base.endpoint,
                "upstream refused, retrying once"
            );
            log_base.gpu = None;
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            log_base.gpu = start_gpu();
            if let Ok(second) = send_upstream(retry_req, st.upstream_timeout).await {
                upstream_resp = second;
            }
        }
    }

    if let (Some(client), StatusCode::SWITCHING_PROTOCOLS) = (on_upgrade, upstream_resp.status()) {
        let peers = Peers {
            backend_id: backend.id,
            key_id: key.id,
            model: log_base.model.clone(),
            endpoint: log_base.endpoint.clone(),
        };
        return tunnel_response(st, log_base, peers, client, upstream_resp);
    }

    let status = upstream_resp.status();
    let resp_headers = resp_headers_json(upstream_resp.headers());
    let resp_content_type = upstream_resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    if resp_content_type.starts_with("text/event-stream") {
        // Same mapping as the buffered path, applied per SSE event.
        let rename = match (&upstream_model, &log_base.model) {
            (Some(up), Some(alias)) if up != alias && !is_upstream => Some((up.clone(), alias.clone())),
            _ => None,
        };
        return stream_response(
            st,
            log_base,
            upstream_resp,
            StreamCtx {
                status,
                resp_headers,
                resp_content_type,
                usage_injected,
                rename,
                translate: chat.map(anthropic::Chat::stream),
            },
        );
    }

    // 4. Buffered response
    let ttfb_ms = started.elapsed().as_millis() as u32;
    let read_body = async {
        match st.upstream_timeout {
            Some(d) => tokio::time::timeout(d, upstream_resp.bytes())
                .await
                .map_err(|_| UpstreamError::Timeout(d.as_secs()))?
                .map_err(|e| UpstreamError::Transport(e.to_string())),
            None => upstream_resp.bytes().await.map_err(|e| UpstreamError::Transport(e.to_string())),
        }
    };
    let resp_body = match read_body.await {
        Ok(b) => b,
        Err(e) => {
            let resp = openai_error(e.status(), &e.message(), e.code());
            let code = e.status().as_u16();
            log_failure(&st, log_base, code, e.message());
            return resp;
        }
    };

    let shares = log_base.gpu.take().filter(|_| status.is_success()).map(crate::gpu::GpuGuard::finish);
    let (usage, usage_source) = match metering::extract_usage_json(&resp_body) {
        Some(u) => (u, "upstream"),
        // Estimating from the request body only means anything when that body
        // is text. A transcription upload is a blob of audio; running it
        // through the estimator booked a 50 MB file as twelve million prompt
        // tokens. Nothing is a better number than a made-up one.
        None if log_base.estimate_usage && is_countable_body(&content_type) => (
            metering::Usage { prompt_tokens: metering::estimate_body_tokens(&log_base.req_body), ..Default::default() },
            "estimated",
        ),
        None => (metering::Usage::default(), "none"),
    };
    let gpu =
        shares.map(|s| crate::gpu::Measured::new(s, metering::extract_timings_json(&resp_body), usage, usage_source));

    let converted = match (pending, chat) {
        _ if !status.is_success() => None,
        (Some(p), _) => Some(p.response(&resp_body)),
        (None, chat) => chat.map(|c| c.response(&resp_body)),
    };
    let unconvertible = matches!(converted, Some(None));
    let client_status = if unconvertible { StatusCode::BAD_GATEWAY } else { status };

    st.log.send(LogRecord {
        id: log_base.id.clone(),
        ts: now(),
        key_id: log_base.key_id,
        model: log_base.model.clone(),
        backend_id: Some(log_base.backend_id),
        upstream_name: log_base.upstream_name.clone(),
        endpoint: log_base.endpoint.clone(),
        status: client_status.as_u16(),
        latency_ms: started.elapsed().as_millis() as u32,
        ttfb_ms: Some(ttfb_ms),
        usage,
        usage_source,
        error: if unconvertible {
            Some(UNCONVERTIBLE.into())
        } else {
            (!status.is_success()).then(|| format!("upstream status {status}"))
        },
        req_headers: log_base.req_headers,
        resp_headers,
        req_body: log_base.req_body,
        resp_body: resp_body.clone(),
        queue_ms: log_base.queue_ms,
        gpu,
    });

    let resp_body = match converted {
        Some(Some(body)) => Bytes::from(body),
        Some(None) => return openai_error(client_status, UNCONVERTIBLE, "upstream_error"),
        None => resp_body,
    };

    // An upstream failure is passed through with its status, but clients parse
    // `{"error": {...}}` and nothing else: llama-swap's plain-text 502 reached
    // callers as an unhandled exception rather than a message. Reshape it,
    // keeping the original text as the message — and note that the log above
    // already holds the untouched body. `/upstream` answers pass as they are.
    let client_body = if status.is_success() || is_upstream || looks_like_openai_error(&resp_body) {
        // The log above holds the upstream's own words; the client gets the
        // name it asked for.
        match (&upstream_model, &log_base.model) {
            (Some(up), Some(alias)) if !is_upstream && resp_content_type.starts_with("application/json") => {
                rewrite_model_json(&resp_body, up, alias).map(Bytes::from).unwrap_or(resp_body)
            }
            _ => resp_body,
        }
    } else {
        return normalized_upstream_error(status, &resp_body);
    };

    let mut builder = Response::builder().status(status.as_u16());
    if !resp_content_type.is_empty() {
        builder = builder.header(header::CONTENT_TYPE, &resp_content_type);
    }
    builder
        .body(axum::body::Body::from(client_body))
        .unwrap_or_else(|_| openai_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error", "internal"))
}

const MESSAGES: &str = "/v1/messages";
const ANTHROPIC_VERSION: &str = "anthropic-version";

const UNCONVERTIBLE: &str = "The backend's answer could not be converted to the format of this path.";

/// Passes the backend's `101` on and connects both sides. The log row is
/// written when the connection ends.
fn tunnel_response(
    st: AppState,
    base: LogBase,
    peers: Peers,
    client: hyper::upgrade::OnUpgrade,
    upstream: reqwest::Response,
) -> Response {
    let ttfb_ms = Some(base.started.elapsed().as_millis() as u32);
    let resp_headers = resp_headers_json(upstream.headers());
    let mut resp = StatusCode::SWITCHING_PROTOCOLS.into_response();
    let out = resp.headers_mut();
    for (name, value) in upstream.headers() {
        if name.as_str().starts_with("sec-websocket-") {
            out.append(name.clone(), value.clone());
        }
    }
    out.insert(header::CONNECTION, header::HeaderValue::from_static("Upgrade"));
    out.insert(header::UPGRADE, header::HeaderValue::from_static("websocket"));

    // Registered before the client hears of it, so a shutdown can't miss it.
    let tunnel = st.tunnels.register(peers);
    tokio::spawn(async move {
        let client =
            async { client.await.map(hyper_util::rt::TokioIo::new).map_err(|e| format!("connection lost: {e}")) };
        let backend = async { upstream.upgrade().await.map_err(|e| format!("connection lost: {e}")) };
        let ended = tunnel.run(client, backend, st.upstream_stream_idle).await;
        st.log.send(LogRecord {
            id: base.id,
            ts: now(),
            key_id: base.key_id,
            model: base.model,
            backend_id: Some(base.backend_id),
            upstream_name: base.upstream_name,
            endpoint: base.endpoint,
            status: StatusCode::SWITCHING_PROTOCOLS.as_u16(),
            latency_ms: base.started.elapsed().as_millis() as u32,
            ttfb_ms,
            usage: metering::Usage::default(),
            usage_source: "none",
            error: ended.err(),
            req_headers: base.req_headers,
            resp_headers,
            req_body: Bytes::new(),
            resp_body: Bytes::new(),
            queue_ms: None,
            gpu: None,
        });
        // Only now: shutdown closes the log once no connection is listed.
        drop(tunnel);
    });
    resp
}

pub(crate) struct LogBase {
    /// The log row's id, also returned to the client and sent upstream as
    /// `x-request-id`.
    pub id: String,
    pub key_id: Option<i64>,
    pub model: Option<String>,
    pub backend_id: i64,
    pub upstream_name: Option<String>,
    pub endpoint: String,
    pub req_headers: String,
    pub req_body: Bytes,
    pub started: Instant,
    /// Time spent in the backend's queue; `None` when it has no limit.
    pub queue_ms: Option<u32>,
    /// The backend slot. It goes when the log base does: once the response
    /// is finished, logged or abandoned.
    pub slot: Option<crate::queue::Slot>,
    /// Running while the backend works on this request; `None` if it isn't
    /// metered. Dropped with the log base, like the slot.
    pub gpu: Option<crate::gpu::GpuGuard>,
    /// Whether usage may be estimated when the response has no counts.
    pub estimate_usage: bool,
}

fn log_failure(st: &AppState, base: LogBase, status: u16, error: String) {
    st.log.send(LogRecord {
        id: base.id,
        ts: now(),
        key_id: base.key_id,
        model: base.model,
        backend_id: Some(base.backend_id),
        upstream_name: base.upstream_name,
        endpoint: base.endpoint,
        status,
        latency_ms: base.started.elapsed().as_millis() as u32,
        ttfb_ms: None,
        usage: metering::Usage::default(),
        usage_source: if base.estimate_usage { "estimated" } else { "none" },
        error: Some(error),
        req_headers: base.req_headers,
        resp_headers: "{}".into(),
        req_body: base.req_body,
        resp_body: Bytes::new(),
        queue_ms: base.queue_ms,
        gpu: None,
    });
}

/// Streams the upstream SSE response to the client while capturing every byte
/// for logging. When the usage chunk was injected by inginx (the client did
/// not ask for it), that chunk is filtered out of the client stream. Logging
/// happens in the tee's Drop, which fires on natural end AND client
/// disconnect.
/// Everything the streaming path needs to know about the response it is
/// about to tee, gathered so the function keeps one argument per idea.
pub(crate) struct StreamCtx {
    pub status: reqwest::StatusCode,
    pub resp_headers: String,
    pub resp_content_type: String,
    /// The client did not ask for a usage chunk, so the one inginx requested
    /// is filtered back out.
    pub usage_injected: bool,
    /// `(upstream name, alias)` when they differ.
    pub rename: Option<(String, String)>,
    /// Turns the backend's events into those of the client's format.
    pub translate: Option<anthropic::ChatStream>,
}

fn stream_response(st: AppState, base: LogBase, upstream: reqwest::Response, ctx: StreamCtx) -> Response {
    let StreamCtx { status, resp_headers, resp_content_type, usage_injected, rename, translate } = ctx;
    use futures_util::StreamExt;
    let idle = st.upstream_stream_idle;
    let tee = StreamTee {
        inner: upstream.bytes_stream().boxed(),
        idle,
        idle_timer: idle.map(|d| Box::pin(tokio::time::sleep(d))),
        st,
        base: Some(base),
        status: status.as_u16(),
        resp_headers,
        filter: usage_injected,
        rename,
        translate,
        pending: Vec::new(),
        capture: Vec::new(),
        token_scan: Some(0),
        ttfb_ms: None,
        completed: false,
    };
    Response::builder()
        .status(status.as_u16())
        .header(header::CONTENT_TYPE, resp_content_type)
        .body(axum::body::Body::from_stream(tee))
        .unwrap_or_else(|_| openai_error(StatusCode::INTERNAL_SERVER_ERROR, "internal error", "internal"))
}

struct StreamTee {
    inner: futures_util::stream::BoxStream<'static, reqwest::Result<Bytes>>,
    /// How long the stream may go silent before it is abandoned. A stalled
    /// upstream otherwise holds the connection — and the log record, which is
    /// written when the stream ends — open indefinitely.
    idle: Option<std::time::Duration>,
    idle_timer: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
    st: AppState,
    base: Option<LogBase>,
    status: u16,
    resp_headers: String,
    filter: bool,
    /// `(upstream name, alias)` when the two differ: every `data:` payload
    /// naming the backend's model is rewritten to the alias on its way out.
    rename: Option<(String, String)>,
    translate: Option<anthropic::ChatStream>,
    pending: Vec<u8>,
    capture: Vec<u8>,
    /// Where in `capture` to go on looking for the first token; `None` once found.
    token_scan: Option<usize>,
    ttfb_ms: Option<u32>,
    completed: bool,
}

/// Finds the end of the first complete SSE event in `buf` (delimiter
/// included), handling both `\n\n` and `\r\n\r\n`.
fn event_boundary(buf: &[u8]) -> Option<usize> {
    let lf = buf.windows(2).position(|w| w == b"\n\n").map(|i| i + 2);
    let crlf = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4);
    match (lf, crlf) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// True for the injected final chunk: carries `usage` with no choices content.
fn is_usage_only_event(event: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(event) else {
        return false;
    };
    for line in text.lines() {
        let Some(payload) = line.strip_prefix("data:") else {
            continue;
        };
        let payload = payload.trim();
        if payload == "[DONE]" {
            return false;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(payload) {
            let has_usage = v.get("usage").map(|u| u.is_object()).unwrap_or(false);
            let choices_empty = v.get("choices").and_then(|c| c.as_array()).map(|a| a.is_empty()).unwrap_or(true);
            return has_usage && choices_empty;
        }
    }
    false
}

impl futures_util::Stream for StreamTee {
    // `poll` on the idle timer needs `Future` in scope.

    type Item = std::io::Result<Bytes>;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        use std::task::Poll;
        let this = self.get_mut();
        loop {
            match this.inner.as_mut().poll_next(cx) {
                Poll::Pending => {
                    let (Some(timer), Some(idle)) = (this.idle_timer.as_mut(), this.idle) else {
                        return Poll::Pending;
                    };
                    match timer.as_mut().poll(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(()) => {
                            this.completed = true;
                            let msg = format!("upstream stream stalled for {}s", idle.as_secs());
                            this.finish_with_error(msg.clone());
                            return Poll::Ready(Some(Err(std::io::Error::other(msg))));
                        }
                    }
                }
                Poll::Ready(None) => {
                    this.completed = true;
                    // flush whatever incomplete tail remains
                    let tail = std::mem::take(&mut this.pending);
                    let tail = if this.translate.is_some() { this.client_events(tail) } else { tail };
                    match this.translate.as_ref().and_then(anthropic::ChatStream::failure) {
                        Some(error) => this.finish_with_error(error),
                        None => this.finish(),
                    }
                    if tail.is_empty() {
                        return Poll::Ready(None);
                    }
                    return Poll::Ready(Some(Ok(Bytes::from(tail))));
                }
                Poll::Ready(Some(Err(e))) => {
                    this.completed = true;
                    this.finish_with_error(format!("upstream stream error: {e}"));
                    return Poll::Ready(Some(Err(std::io::Error::other(e))));
                }
                Poll::Ready(Some(Ok(chunk))) => {
                    // A byte arrived: the stream is alive, so the clock restarts.
                    if let (Some(timer), Some(idle)) = (this.idle_timer.as_mut(), this.idle) {
                        timer.as_mut().reset(tokio::time::Instant::now() + idle);
                    }
                    if this.ttfb_ms.is_none() {
                        if let Some(base) = &this.base {
                            this.ttfb_ms = Some(base.started.elapsed().as_millis() as u32);
                        }
                    }
                    // `capture` is the upstream's own bytes, before any
                    // filtering or renaming: the log stays the record of what
                    // the backend actually said.
                    this.capture.extend_from_slice(&chunk);
                    this.watch_first_token();
                    // A chunk needs assembling into events only when
                    // something downstream inspects them.
                    if !this.filter && this.rename.is_none() && this.translate.is_none() {
                        return Poll::Ready(Some(Ok(chunk)));
                    }
                    this.pending.extend_from_slice(&chunk);
                    let mut out = Vec::new();
                    while let Some(end) = event_boundary(&this.pending) {
                        let event: Vec<u8> = this.pending.drain(..end).collect();
                        out.extend(this.client_events(event));
                    }
                    if !out.is_empty() {
                        return Poll::Ready(Some(Ok(Bytes::from(out))));
                    }
                    // nothing to emit yet; poll upstream again
                }
            }
        }
    }
}

impl StreamTee {
    /// What the client gets for one event of the backend.
    fn client_events(&mut self, event: Vec<u8>) -> Vec<u8> {
        let events = match &mut self.translate {
            Some(t) => t.event(&event),
            None => vec![event],
        };
        let mut out = Vec::new();
        for event in events {
            if self.filter && is_usage_only_event(&event) {
                continue;
            }
            let renamed = self.rename.as_ref().and_then(|(up, alias)| rewrite_model_sse(&event, up, alias));
            out.extend(renamed.unwrap_or(event));
        }
        out
    }

    /// Tells the meter when the first event with generated output is in.
    fn watch_first_token(&mut self) {
        let Some(gpu) = self.base.as_mut().and_then(|b| b.gpu.as_mut()) else { return };
        while let Some(from) = self.token_scan {
            let Some(len) = event_boundary(&self.capture[from..]) else { return };
            if metering::event_has_token(&self.capture[from..from + len]) {
                gpu.first_token();
                self.token_scan = None;
            } else {
                self.token_scan = Some(from + len);
            }
        }
    }

    fn build_record(&mut self, error: Option<String>) -> Option<LogRecord> {
        let mut base = self.base.take()?;
        let shares = base.gpu.take().filter(|_| (200..300).contains(&self.status)).map(crate::gpu::GpuGuard::finish);
        let (usage, usage_source) = match metering::extract_usage_sse(&self.capture) {
            Some(u) => (u, "upstream"),
            None if !base.estimate_usage => (metering::Usage::default(), "none"),
            None => (
                metering::Usage {
                    prompt_tokens: metering::estimate_body_tokens(&base.req_body),
                    completion_tokens: metering::estimate_body_tokens(&self.capture),
                    ..Default::default()
                },
                "estimated",
            ),
        };
        let gpu = shares
            .map(|s| crate::gpu::Measured::new(s, metering::extract_timings_sse(&self.capture), usage, usage_source));
        Some(LogRecord {
            id: base.id.clone(),
            ts: now(),
            key_id: base.key_id,
            model: base.model,
            backend_id: Some(base.backend_id),
            upstream_name: base.upstream_name,
            endpoint: base.endpoint,
            status: self.status,
            latency_ms: base.started.elapsed().as_millis() as u32,
            ttfb_ms: self.ttfb_ms,
            usage,
            usage_source,
            error,
            req_headers: base.req_headers,
            resp_headers: std::mem::take(&mut self.resp_headers),
            req_body: base.req_body,
            resp_body: Bytes::from(std::mem::take(&mut self.capture)),
            queue_ms: base.queue_ms,
            gpu,
        })
    }

    fn finish(&mut self) {
        if let Some(rec) = self.build_record(None) {
            self.st.log.send(rec);
        }
    }

    fn finish_with_error(&mut self, error: String) {
        if let Some(rec) = self.build_record(Some(error)) {
            self.st.log.send(rec);
        }
    }
}

impl Drop for StreamTee {
    fn drop(&mut self) {
        if self.base.is_some() {
            let error = (!self.completed).then(|| "client_disconnected".to_string());
            if let Some(rec) = self.build_record(error) {
                self.st.log.send(rec);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dot_segments_and_encoded_slashes_are_unsafe() {
        for p in ["/v1/../x", "/v1/./x", "/v1/%2e%2e/x", "/v1/.%2E/x", "/v1/a%2Fb", "/v1/a%5cb", "/v1/a\\b"] {
            assert!(!path_is_safe(p), "{p}");
        }
        for p in ["/v1/chat/completions", "/v1/models/", "/v1/files/file-abc.jsonl", "/v1/x..y"] {
            assert!(path_is_safe(p), "{p}");
        }
    }

    #[test]
    fn hop_by_hop_headers_are_not_forwarded() {
        for name in ["authorization", "Accept-Encoding", "connection", "content-length", "host", "cookie"] {
            assert!(is_hop_by_hop(name), "{name} should be dropped");
        }
        for name in ["content-type", "accept", "user-agent", "openai-beta", "x-title"] {
            assert!(!is_hop_by_hop(name), "{name} should be forwarded");
        }
    }

    #[test]
    fn binary_uploads_are_not_token_counted() {
        assert!(!is_countable_body("multipart/form-data; boundary=x"));
        assert!(!is_countable_body("audio/mpeg"));
        assert!(is_countable_body("application/json"));
        assert!(is_countable_body(""));
    }

    #[test]
    fn text_only_routes() {
        for (endpoint, rest) in [
            ("/tokenize", None),
            ("/detokenize", None),
            ("/apply-template", None),
            ("/v1/tokenize", None),
            ("/v1/messages/count_tokens", None),
            ("/upstream/m/tokenize", Some("tokenize")),
            ("/upstream/m/v1/detokenize", Some("v1/detokenize")),
        ] {
            assert!(is_text_only_route(endpoint, rest), "{endpoint}");
        }
        for (endpoint, rest) in [
            ("/completion", None),
            ("/v1/tokenizer", None),
            ("/mapped/tokenize", None),
            // Here it is the model's name.
            ("/upstream/tokenize", Some("")),
        ] {
            assert!(!is_text_only_route(endpoint, rest), "{endpoint}");
        }
    }

    #[test]
    fn upstream_error_bodies_are_reshaped() {
        assert!(looks_like_openai_error(br#"{"error":{"message":"nope","type":"invalid_request_error"}}"#));
        assert!(!looks_like_openai_error(b"unable to start process: process was already starting"));
        assert!(!looks_like_openai_error(b"{\"detail\":\"nope\"}"));
    }

    #[tokio::test]
    async fn plain_text_upstream_failure_reaches_the_client_as_json() {
        let resp = normalized_upstream_error(
            reqwest::StatusCode::BAD_GATEWAY,
            b"unable to start process: process was already starting but wound up in state stopped",
        );
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["error"]["code"], "upstream_error");
        assert!(v["error"]["message"].as_str().unwrap().contains("wound up in state stopped"));
    }

    #[test]
    fn response_model_is_mapped_back_to_the_alias() {
        let body = br#"{"model":"unsloth/Qwen3.5-9B-GGUF:q5_k_m","choices":[]}"#;
        let out = rewrite_model_json(body, "unsloth/Qwen3.5-9B-GGUF:q5_k_m", "gpgpu/qwen3-5").unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["model"], "gpgpu/qwen3-5");
        // An unrelated value is left alone, and so is a body that never
        // mentions the backend's name.
        assert!(rewrite_model_json(br#"{"model":"something-else"}"#, "up", "alias").is_none());
        assert!(rewrite_model_json(b"not json", "up", "alias").is_none());
        assert!(rewrite_model_json(br#"{"model":"same"}"#, "same", "same").is_none());
    }

    #[test]
    fn embeddings_data_entries_are_mapped_too() {
        let body = br#"{"object":"list","data":[{"model":"bge-up","embedding":[]}]}"#;
        let out = rewrite_model_json(body, "bge-up", "gpgpu/bge").unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["data"][0]["model"], "gpgpu/bge");
    }

    #[test]
    fn sse_events_are_renamed_without_losing_framing() {
        let event = b"data: {\"model\":\"up-name\",\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n";
        let out = rewrite_model_sse(event, "up-name", "alias").unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("data: "), "{text}");
        assert!(text.ends_with("\n\n"), "{text:?}");
        assert!(text.contains("\"model\":\"alias\""), "{text}");
        assert!(text.contains("\"content\":\"hi\""), "content must survive: {text}");
        // The terminator event and anything not naming the model are
        // untouched, so the cheap path stays cheap.
        assert!(rewrite_model_sse(b"data: [DONE]\n\n", "up-name", "alias").is_none());
        assert!(rewrite_model_sse(b"data: {\"choices\":[]}\n\n", "up-name", "alias").is_none());
    }

    #[test]
    fn sensitive_headers_are_redacted() {
        for name in [
            "authorization",
            "Authorization",
            "Cookie",
            "X-Api-Key",
            "x-secret-token",
            "proxy-authorization",
            "x-session-id",
        ] {
            assert!(is_sensitive_header(name), "{name} should be redacted");
        }
        for name in ["content-type", "accept", "user-agent", "x-request-id"] {
            assert!(!is_sensitive_header(name), "{name} should be kept");
        }

        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, "Bearer igx_secret".parse().unwrap());
        h.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        h.insert("x-api-key", "sk-live-123".parse().unwrap());
        let json = headers_json(&h);
        assert!(!json.contains("igx_secret"), "auth value leaked: {json}");
        assert!(!json.contains("sk-live-123"), "api key leaked: {json}");
        assert!(json.contains("***redacted***"));
        assert!(json.contains("application/json"), "safe header dropped");
    }
}
