//! WebSocket connections through the proxy, over raw sockets: inginx passes
//! the frames on unread, so any bytes do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use inginx::queue::{BackendQueues, QueueRules};
use inginx::{db::Db, keys, logstore, proxy, registry};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

type Heads = Arc<Mutex<Vec<String>>>;

async fn read_head(s: &mut TcpStream) -> String {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(s.read_u8().await.unwrap());
    }
    String::from_utf8(head).unwrap()
}

/// Accepts upgrades and echoes every byte until it reads `bye`. Refuses
/// `/v1/refused`, and answers other requests after 300 ms.
async fn backend() -> (SocketAddr, Heads) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let heads = Heads::default();
    let seen = heads.clone();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = listener.accept().await.unwrap();
            let seen = seen.clone();
            tokio::spawn(async move {
                let head = read_head(&mut s).await;
                seen.lock().unwrap().push(head.clone());
                if head.contains("/v1/refused") {
                    s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 7\r\n\r\nno such").await.unwrap();
                    return;
                }
                if !head.to_ascii_lowercase().contains("upgrade: websocket") {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}").await.unwrap();
                    return;
                }
                s.write_all(
                    b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                      Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\nSec-WebSocket-Protocol: realtime\r\n\r\nhello",
                )
                .await
                .unwrap();
                let mut buf = [0; 1024];
                while let Ok(n @ 1..) = s.read(&mut buf).await {
                    if &buf[..n] == b"bye" {
                        return;
                    }
                    s.write_all(&buf[..n]).await.unwrap();
                }
            });
        }
    });
    (addr, heads)
}

struct Ctx {
    db: Db,
    state: proxy::AppState,
    addr: SocketAddr,
    key: String,
    backend: i64,
    heads: Heads,
}

/// Models `m` and `other` on one backend, and a key for all models.
async fn setup(tweak: impl FnOnce(&mut proxy::AppState)) -> Ctx {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("t.db")).unwrap();
    std::mem::forget(dir);
    let (upstream, heads) = backend().await;
    let backend = registry::add_backend(&db, "b", &format!("http://{upstream}/v1"), None, true).await.unwrap();
    registry::add_model(&db, backend, "org/m up", "m").await.unwrap();
    registry::add_model(&db, backend, "other-up", "other").await.unwrap();
    let key = keys::create(&db, "test", true, &[], None).await.unwrap();
    let mut state = proxy::AppState::for_test(db.clone(), logstore::spawn_writer(db.clone()), reqwest::Client::new());
    tweak(&mut state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = proxy::router(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Ctx { db, state, addr, key, backend, heads }
}

/// Sends an upgrade request and returns the socket and the response head.
async fn open_with(ctx: &Ctx, key: &str, path: &str, extra: &str) -> (TcpStream, String) {
    let mut s = TcpStream::connect(ctx.addr).await.unwrap();
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {key}\r\nConnection: keep-alive, Upgrade\r\n\
         Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{extra}\r\n"
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let head = read_head(&mut s).await;
    (s, head)
}

async fn open(ctx: &Ctx, path: &str) -> TcpStream {
    let (mut s, head) = open_with(ctx, &ctx.key, path, "").await;
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    assert_eq!(read_n(&mut s, 5).await, b"hello");
    s
}

async fn read_n(s: &mut TcpStream, n: usize) -> Vec<u8> {
    let mut buf = vec![0; n];
    tokio::time::timeout(Duration::from_secs(5), s.read_exact(&mut buf)).await.expect("bytes in time").unwrap();
    buf
}

async fn echo(s: &mut TcpStream, bytes: &[u8]) {
    s.write_all(bytes).await.unwrap();
    assert_eq!(read_n(s, bytes.len()).await, bytes);
}

async fn closed(s: &mut TcpStream) {
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut rest)).await.expect("closed in time").unwrap();
    assert!(rest.is_empty(), "{rest:?}");
}

#[derive(Debug)]
struct Row {
    model: Option<String>,
    endpoint: String,
    status: i64,
    latency_ms: i64,
    error: Option<String>,
    req_headers: String,
    usage: (i64, i64, String),
    body_bytes: usize,
}

async fn rows(ctx: &Ctx, n: usize) -> Vec<Row> {
    for _ in 0..300 {
        let rows: Vec<Row> = ctx
            .db
            .call(|c| {
                let mut stmt = c.prepare(
                    "SELECT model, endpoint, status, latency_ms, error, req_headers, prompt_tokens,
                            completion_tokens, usage_source, req_body, resp_body FROM requests ORDER BY id",
                )?;
                let rows = stmt.query_map([], |r| {
                    let len =
                        |i| Ok::<_, rusqlite::Error>(zstd::decode_all(&r.get::<_, Vec<u8>>(i)?[..]).unwrap().len());
                    Ok(Row {
                        model: r.get(0)?,
                        endpoint: r.get(1)?,
                        status: r.get(2)?,
                        latency_ms: r.get(3)?,
                        error: r.get(4)?,
                        req_headers: r.get(5)?,
                        usage: (r.get(6)?, r.get(7)?, r.get(8)?),
                        body_bytes: len(9)? + len(10)?,
                    })
                })?;
                Ok(rows.collect::<rusqlite::Result<_>>()?)
            })
            .await
            .unwrap();
        if rows.len() >= n {
            assert_eq!(rows.len(), n, "{rows:?}");
            return rows;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {n} log rows");
}

#[tokio::test]
async fn bytes_pass_both_ways_and_leave_one_row_without_contents() {
    let ctx = setup(|_| {}).await;
    let (mut s, head) =
        open_with(&ctx, &ctx.key, "/v1/realtime?x=1&model=m", "Sec-WebSocket-Protocol: realtime, my-token\r\n").await;
    let head = head.to_ascii_lowercase();
    assert!(head.starts_with("http/1.1 101"), "{head}");
    for line in [
        "upgrade: websocket",
        "connection: upgrade",
        "sec-websocket-accept: s3pplmbitxaq9kygzzhzrbk+xoo=",
        "sec-websocket-protocol: realtime",
        "x-request-id: ",
    ] {
        assert!(head.contains(line), "{line}: {head}");
    }
    assert_eq!(read_n(&mut s, 5).await, b"hello");
    echo(&mut s, &[0x81, 0x85, 0, 255, 7]).await;
    echo(&mut s, &vec![7; 100_000]).await;

    let sent = ctx.heads.lock().unwrap()[0].clone();
    assert!(sent.starts_with("GET /v1/realtime?x=1&model=org%2Fm%20up HTTP/1.1"), "{sent}");
    let lower = sent.to_ascii_lowercase();
    assert!(lower.contains("connection: upgrade\r\n") && lower.contains("upgrade: websocket\r\n"), "{sent}");
    assert!(lower.contains("sec-websocket-key: dghlihnhbxbszsbub25jzq=="), "{sent}");
    assert!(!lower.contains("authorization"), "the client's key stays here: {sent}");

    s.write_all(b"bye").await.unwrap();
    closed(&mut s).await;
    let row = rows(&ctx, 1).await.remove(0);
    assert_eq!((row.model.as_deref(), row.endpoint.as_str(), row.status), (Some("m"), "/v1/realtime", 101));
    assert_eq!((row.error, row.body_bytes), (None, 0));
    assert_eq!(row.usage, (0, 0, "none".into()));
    assert!(!row.req_headers.contains("my-token"), "{}", row.req_headers);
}

#[tokio::test]
async fn a_connection_and_the_queue_leave_each_other_alone() {
    let ctx = setup(|_| {}).await;
    let one = QueueRules { max_concurrent: Some(1), ..Default::default() };
    registry::save_queues(&ctx.db, ctx.backend, BackendQueues { main: one, ..Default::default() }).await.unwrap();
    let chat = || {
        let req = reqwest::Client::new()
            .post(format!("http://{}/v1/chat/completions", ctx.addr))
            .bearer_auth(&ctx.key)
            .json(&serde_json::json!({"model": "other"}));
        tokio::spawn(async move { req.send().await.unwrap().status().as_u16() })
    };
    let running = chat();
    while ctx.heads.lock().unwrap().is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let mut s = open(&ctx, "/v1/realtime?model=m").await;
    assert!(!running.is_finished(), "the connection did not wait for the running request");
    assert_eq!(running.await.unwrap(), 200);
    let second = tokio::time::timeout(Duration::from_secs(3), chat()).await;
    assert_eq!(second.expect("the open connection holds no slot").unwrap(), 200);
    echo(&mut s, b"still here").await;
}

#[tokio::test]
async fn only_silence_ends_a_connection() {
    let ctx = setup(|st| {
        st.upstream_timeout = Some(Duration::from_millis(300));
        st.upstream_stream_idle = Some(Duration::from_millis(600));
    })
    .await;
    let mut s = open(&ctx, "/v1/realtime?model=m").await;
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_millis(150)).await;
        echo(&mut s, b"ping").await;
    }
    closed(&mut s).await;
    let row = rows(&ctx, 1).await.remove(0);
    assert!(row.latency_ms >= 1500, "{row:?}");
    assert!(row.error.as_deref().is_some_and(|e| e.contains("no traffic")), "{row:?}");
}

#[tokio::test]
async fn a_client_that_leaves_ends_the_connection() {
    let ctx = setup(|_| {}).await;
    drop(open(&ctx, "/v1/realtime?model=m").await);
    assert_eq!(rows(&ctx, 1).await[0].status, 101);
    assert!(ctx.state.tunnels.open().is_empty());
}

#[tokio::test]
async fn a_restricted_key_reaches_only_its_models() {
    let ctx = setup(|_| {}).await;
    let m = ctx.db.catalog().unwrap().resolve("m").unwrap().0.id;
    let scoped = keys::create(&ctx.db, "scoped", false, &[m], None).await.unwrap();
    for (query, status, code) in [
        ("?model=other", 404, "model_not_found"),
        ("?model=other-up", 404, "model_not_found"),
        ("", 404, "model_not_found"),
        ("?model=m&model=other-up", 400, "invalid_query"),
        ("?mod%65l=other-up&model=m", 400, "invalid_query"),
        ("?x=1;model=other-up&model=m", 400, "invalid_query"),
        ("?model", 404, "model_not_found"),
    ] {
        let (mut s, head) = open_with(&ctx, &scoped, &format!("/v1/realtime{query}"), "Connection: close\r\n").await;
        let mut body = String::new();
        s.read_to_string(&mut body).await.unwrap();
        assert!(head.starts_with(&format!("HTTP/1.1 {status}")), "{query}: {head}");
        assert!(body.contains(code), "{query}: {body}");
    }
    let (_, head) = open_with(&ctx, "wrong", "/v1/realtime?model=m", "").await;
    assert!(head.starts_with("HTTP/1.1 401"), "{head}");
    assert!(ctx.heads.lock().unwrap().is_empty(), "nothing reached the backend");

    let (_, head) = open_with(&ctx, &scoped, "/v1/realtime?mod%65l=m", "").await;
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    let (_, head) = open_with(&ctx, &scoped, "/upstream/m/realtime", "").await;
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    let heads = ctx.heads.lock().unwrap();
    assert!(heads[0].starts_with("GET /v1/realtime?mod%65l=org%2Fm%20up "), "{heads:?}");
    assert!(heads[1].starts_with("GET /upstream/org/m%20up/realtime "), "{heads:?}");
}

/// A body beside the query could name another model.
#[tokio::test]
async fn a_body_on_the_upgrade_request_is_not_forwarded() {
    let ctx = setup(|_| {}).await;
    let extra = "Content-Type: application/json\r\nContent-Length: 17\r\n\r\n{\"model\":\"other\"}";
    let (_, head) = open_with(&ctx, &ctx.key, "/v1/realtime?model=m", extra).await;
    assert!(head.starts_with("HTTP/1.1"), "{head}");
    for head in ctx.heads.lock().unwrap().iter() {
        assert!(!head.to_ascii_lowercase().contains("content-length: 17"), "{head}");
    }
}

#[tokio::test]
async fn a_refused_upgrade_is_an_ordinary_error() {
    let ctx = setup(|_| {}).await;
    let (mut s, head) = open_with(&ctx, &ctx.key, "/v1/refused?model=m", "").await;
    assert!(head.starts_with("HTTP/1.1 404"), "{head}");
    let mut buf = [0; 512];
    let n = s.read(&mut buf).await.unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).contains("no such"));
    assert_eq!(rows(&ctx, 1).await[0].status, 404);
}

#[tokio::test]
async fn open_connections_are_listed_and_end_at_shutdown() {
    let ctx = setup(|_| {}).await;
    let mut s = open(&ctx, "/v1/realtime?model=m").await;
    echo(&mut s, b"1234").await;
    let open = ctx.state.tunnels.open();
    assert_eq!(open.len(), 1);
    assert_eq!((open[0].model.as_deref(), open[0].backend_id), (Some("m"), ctx.backend));
    assert_eq!((open[0].to_backend, open[0].to_client), (4, 9));

    ctx.state.tunnels.close(Duration::from_secs(5)).await;
    assert!(ctx.state.tunnels.open().is_empty());
    closed(&mut s).await;
    let row = rows(&ctx, 1).await.remove(0);
    assert!(row.error.as_deref().is_some_and(|e| e.contains("shut down")), "{row:?}");
}
