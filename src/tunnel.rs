//! Open WebSocket connections: passes their bytes on without reading them and
//! keeps the list the admin GUI shows.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;
use tokio::time::Instant;

/// Who a connection belongs to and where it goes.
#[derive(Debug, Clone)]
pub struct Peers {
    pub backend_id: i64,
    pub key_id: i64,
    pub model: Option<String>,
    pub endpoint: String,
}

struct Traffic {
    opened: Instant,
    to_backend: AtomicU64,
    to_client: AtomicU64,
    /// When bytes last passed, in milliseconds since `opened`.
    last_ms: AtomicU64,
}

impl Traffic {
    fn passed(&self, counter: &AtomicU64, bytes: usize) {
        counter.fetch_add(bytes as u64, Ordering::Relaxed);
        self.last_ms.store(self.opened.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    fn last(&self) -> Instant {
        self.opened + Duration::from_millis(self.last_ms.load(Ordering::Relaxed))
    }

    async fn silent_for(&self, limit: Option<Duration>) {
        let Some(limit) = limit else { return std::future::pending().await };
        while self.last().elapsed() < limit {
            tokio::time::sleep_until(self.last() + limit).await;
        }
    }
}

/// An open connection as the GUI shows it.
#[derive(Debug, Clone)]
pub struct OpenTunnel {
    pub peers: Peers,
    pub open_for: Duration,
    pub silent_for: Duration,
    pub to_backend: u64,
    pub to_client: u64,
}

impl std::ops::Deref for OpenTunnel {
    type Target = Peers;
    fn deref(&self) -> &Peers {
        &self.peers
    }
}

type Open = BTreeMap<u64, (Peers, Arc<Traffic>)>;

pub struct Tunnels {
    open: Mutex<Open>,
    next_id: AtomicU64,
    closing: watch::Sender<bool>,
    /// How many are open, for `close` to wait on.
    count: watch::Sender<usize>,
}

impl Default for Tunnels {
    fn default() -> Self {
        Tunnels {
            open: Mutex::default(),
            next_id: AtomicU64::new(0),
            closing: watch::Sender::new(false),
            count: watch::Sender::new(0),
        }
    }
}

impl Tunnels {
    fn lock(&self) -> MutexGuard<'_, Open> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Lists a connection until the returned guard is dropped.
    pub fn register(self: &Arc<Self>, peers: Peers) -> Tunnel {
        let traffic = Arc::new(Traffic {
            opened: Instant::now(),
            to_backend: AtomicU64::new(0),
            to_client: AtomicU64::new(0),
            last_ms: AtomicU64::new(0),
        });
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut open = self.lock();
        open.insert(id, (peers, traffic.clone()));
        self.count.send_replace(open.len());
        Tunnel { tunnels: self.clone(), id, traffic }
    }

    /// The open connections, oldest first.
    pub fn open(&self) -> Vec<OpenTunnel> {
        self.lock()
            .values()
            .map(|(peers, t)| OpenTunnel {
                peers: peers.clone(),
                open_for: t.opened.elapsed(),
                silent_for: t.last().elapsed(),
                to_backend: t.to_backend.load(Ordering::Relaxed),
                to_client: t.to_client.load(Ordering::Relaxed),
            })
            .collect()
    }

    /// Ends every connection and waits up to `timeout` until their log rows
    /// are sent. The server's own shutdown doesn't wait for them.
    pub async fn close(&self, timeout: Duration) {
        self.closing.send_replace(true);
        let _ = tokio::time::timeout(timeout, self.count.subscribe().wait_for(|n| *n == 0)).await;
    }
}

pub struct Tunnel {
    tunnels: Arc<Tunnels>,
    id: u64,
    traffic: Arc<Traffic>,
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        let mut open = self.tunnels.lock();
        open.remove(&self.id);
        self.tunnels.count.send_replace(open.len());
    }
}

impl Tunnel {
    /// Passes bytes both ways until one side closes, nothing has passed for
    /// `idle`, or inginx shuts down. The error says why it ended otherwise
    /// than by a side closing.
    pub async fn run<C, B>(
        &self,
        client: impl Future<Output = Result<C, String>>,
        backend: impl Future<Output = Result<B, String>>,
        idle: Option<Duration>,
    ) -> Result<(), String>
    where
        C: AsyncRead + AsyncWrite,
        B: AsyncRead + AsyncWrite,
    {
        let t = &*self.traffic;
        let mut closing = self.tunnels.closing.subscribe();
        let relay = async {
            let (client, backend) = tokio::try_join!(client, backend)?;
            let (mut from_client, mut to_client) = tokio::io::split(client);
            let (mut from_backend, mut to_backend) = tokio::io::split(backend);
            // A WebSocket has no use for a connection open in one direction.
            let ended = tokio::select! {
                r = pump(&mut from_client, &mut to_backend, |n| t.passed(&t.to_backend, n)) => r,
                r = pump(&mut from_backend, &mut to_client, |n| t.passed(&t.to_client, n)) => r,
            };
            let goodbye = async { tokio::join!(to_client.shutdown(), to_backend.shutdown()) };
            let _ = tokio::time::timeout(Duration::from_secs(1), goodbye).await;
            ended.map_err(|e| format!("connection lost: {e}"))
        };
        tokio::select! {
            r = relay => r,
            () = t.silent_for(idle) => Err(format!("no traffic for {}s", idle.unwrap_or_default().as_secs())),
            _ = closing.wait_for(|c| *c) => Err("inginx shut down".into()),
        }
    }
}

/// Copies until `from` ends.
async fn pump(
    from: &mut (impl AsyncRead + Unpin),
    to: &mut (impl AsyncWrite + Unpin),
    passed: impl Fn(usize),
) -> std::io::Result<()> {
    let mut buf = vec![0; 16 * 1024];
    loop {
        let n = match from.read(&mut buf).await {
            Ok(0) => return Ok(()),
            // TLS closed without a goodbye.
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            r => r?,
        };
        to.write_all(&buf[..n]).await?;
        to.flush().await?;
        passed(n);
    }
}
