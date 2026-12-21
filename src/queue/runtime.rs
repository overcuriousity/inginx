//! The live queues: one per backend with a concurrency limit.

use super::{pick, Ledger, Snapshot, Waiting};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::Instant;

#[derive(Debug, Clone)]
pub struct QueueConfig {
    pub switch_deadline: Duration,
    /// `None`: a request waits as long as its client does.
    pub max_wait: Option<Duration>,
    pub fairness_window: Duration,
    /// Waiting requests per backend.
    pub max_waiting: usize,
    /// Request bodies held by waiting requests, across all backends.
    pub max_waiting_bytes: usize,
}

impl Default for QueueConfig {
    fn default() -> Self {
        QueueConfig {
            switch_deadline: Duration::from_secs(30),
            max_wait: None,
            fairness_window: Duration::from_secs(300),
            max_waiting: 256,
            max_waiting_bytes: 1024 * 1024 * 1024,
        }
    }
}

#[derive(Debug)]
pub enum QueueRefusal {
    /// Too many requests, or too many body bytes, already waiting.
    Full,
    /// Waited past `max_wait`.
    TimedOut,
}

/// What the GUI shows for a backend.
#[derive(Debug, Clone)]
pub struct BackendLoad {
    pub backend_id: i64,
    pub limit: usize,
    pub running: usize,
    pub waiting: usize,
    pub hot: Option<String>,
}

struct Waiter {
    tx: oneshot::Sender<Slot>,
    /// Body bytes counted against `max_waiting_bytes`; 0 until it waits.
    bytes: usize,
}

#[derive(Default)]
struct BackendQueue {
    limit: usize,
    running: usize,
    /// All running requests share one model; see `pick`.
    running_model: Option<String>,
    hot: Option<String>,
    waiting: Vec<Waiting>,
    waiters: HashMap<u64, Waiter>,
    ledger: Ledger,
    /// When each model last lost the GPU to another; see `pick`.
    lost_at: HashMap<String, u64>,
}

#[derive(Default)]
struct Inner {
    backends: HashMap<i64, BackendQueue>,
    next_seq: u64,
    waiting_bytes: usize,
}

pub struct Queues {
    cfg: QueueConfig,
    inner: Mutex<Inner>,
    epoch: Instant,
}

/// The right to have one request running on a backend. Dropping it, on any
/// path, frees the slot, books the compute time and starts the next request.
pub struct Slot {
    queues: Arc<Queues>,
    backend_id: i64,
    key_id: i64,
    started: Instant,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let q = self.queues.clone();
        let undelivered = {
            let mut inner = q.lock();
            let now = q.now_ms();
            if let Some(b) = inner.backends.get_mut(&self.backend_id) {
                b.running = b.running.saturating_sub(1);
                if b.running == 0 {
                    b.running_model = None;
                }
                b.ledger.record(self.key_id, now, self.started.elapsed().as_millis() as u64);
            }
            q.schedule(&mut inner, self.backend_id)
        };
        // Slots whose client went away are dropped outside the lock: their
        // own drop takes it.
        drop(undelivered);
    }
}

/// Removes a waiter whose client gave up, or that timed out.
struct WaitGuard {
    queues: Arc<Queues>,
    backend_id: i64,
    seq: u64,
}

impl Drop for WaitGuard {
    fn drop(&mut self) {
        let q = self.queues.clone();
        let undelivered = {
            let mut inner = q.lock();
            let removed = q.remove_waiter(&mut inner, self.backend_id, self.seq);
            // A request that left may have been the one holding up a switch.
            if removed {
                q.schedule(&mut inner, self.backend_id)
            } else {
                Vec::new()
            }
        };
        drop(undelivered);
    }
}

impl Queues {
    pub fn new(cfg: QueueConfig) -> Arc<Queues> {
        Arc::new(Queues { cfg, inner: Mutex::new(Inner::default()), epoch: Instant::now() })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    fn remove_waiter(&self, inner: &mut Inner, backend_id: i64, seq: u64) -> bool {
        let Some(b) = inner.backends.get_mut(&backend_id) else { return false };
        let Some(w) = b.waiters.remove(&seq) else { return false };
        b.waiting.retain(|x| x.seq != seq);
        inner.waiting_bytes -= w.bytes;
        true
    }

    /// Dispatches whatever `pick` allows. Returns the slots whose waiter was
    /// already gone, for the caller to drop once the lock is released.
    fn schedule(self: &Arc<Self>, inner: &mut Inner, backend_id: i64) -> Vec<Slot> {
        let mut undelivered = Vec::new();
        let now = self.now_ms();
        while let Some(b) = inner.backends.get_mut(&backend_id) {
            let usage = b.ledger.usage(now, self.cfg.fairness_window.as_millis() as u64);
            let chosen = pick(&Snapshot {
                waiting: &b.waiting,
                hot: b.hot.as_deref(),
                running_model: b.running_model.as_deref(),
                running: b.running,
                limit: b.limit,
                usage_ms: &usage,
                lost_at_ms: &b.lost_at,
                now_ms: now,
                deadline_ms: self.cfg.switch_deadline.as_millis() as u64,
            });
            let Some(seq) = chosen else { break };
            match self.dispatch(inner, backend_id, seq, now) {
                Some(Err(slot)) => undelivered.push(slot),
                Some(Ok(())) => {}
                None => break,
            }
        }
        undelivered
    }

    /// Hands waiter `seq` its slot. `Some(Err(slot))` when its client is
    /// gone; the caller drops that slot once the lock is released.
    fn dispatch(self: &Arc<Self>, inner: &mut Inner, backend_id: i64, seq: u64, now: u64) -> Option<Result<(), Slot>> {
        let b = inner.backends.get_mut(&backend_id)?;
        let pos = b.waiting.iter().position(|w| w.seq == seq)?;
        let w = b.waiting.remove(pos);
        let waiter = b.waiters.remove(&seq)?;
        b.running += 1;
        b.running_model = Some(w.model.clone());
        if let Some(prev) = b.hot.take().filter(|h| *h != w.model) {
            b.lost_at.insert(prev, now);
        }
        b.hot = Some(w.model);
        inner.waiting_bytes -= waiter.bytes;
        let slot = Slot { queues: self.clone(), backend_id, key_id: w.key_id, started: Instant::now() };
        Some(waiter.tx.send(slot))
    }

    /// Waits for a slot on `backend_id`, which allows `limit` requests at
    /// once (the latest value passed wins). `model` is the backend's model
    /// name; `body_bytes` counts against the waiting-bytes budget only if the
    /// request has to wait.
    pub async fn acquire(
        self: &Arc<Self>,
        backend_id: i64,
        limit: usize,
        key_id: i64,
        model: &str,
        body_bytes: usize,
    ) -> Result<Slot, QueueRefusal> {
        let (tx, rx) = oneshot::channel();
        let (seq, undelivered) = {
            let mut inner = self.lock();
            let seq = inner.next_seq;
            inner.next_seq += 1;
            let now = self.now_ms();
            let b = inner.backends.entry(backend_id).or_default();
            b.limit = limit.max(1);
            b.waiting.push(Waiting { seq, key_id, model: model.to_string(), arrived_ms: now });
            b.waiters.insert(seq, Waiter { tx, bytes: 0 });
            let undelivered = self.schedule(&mut inner, backend_id);
            // Still waiting: now the caps apply.
            let waits = inner.backends.get(&backend_id).is_some_and(|b| b.waiters.contains_key(&seq));
            if waits {
                let others = inner.backends.get(&backend_id).map_or(0, |b| b.waiting.len() - 1);
                if others >= self.cfg.max_waiting || inner.waiting_bytes + body_bytes > self.cfg.max_waiting_bytes {
                    self.remove_waiter(&mut inner, backend_id, seq);
                    drop(inner);
                    drop(undelivered);
                    return Err(QueueRefusal::Full);
                }
                inner.waiting_bytes += body_bytes;
                if let Some(w) = inner.backends.get_mut(&backend_id).and_then(|b| b.waiters.get_mut(&seq)) {
                    w.bytes = body_bytes;
                }
            }
            (seq, undelivered)
        };
        drop(undelivered);
        let guard = WaitGuard { queues: self.clone(), backend_id, seq };
        let res = match self.cfg.max_wait {
            Some(d) => match tokio::time::timeout(d, rx).await {
                Ok(r) => r.map_err(|_| QueueRefusal::TimedOut),
                Err(_) => Err(QueueRefusal::TimedOut),
            },
            None => rx.await.map_err(|_| QueueRefusal::TimedOut),
        };
        drop(guard);
        res
    }

    /// Applies a changed limit to the requests already waiting. `None` means
    /// no queue: every waiter goes now, whatever its model.
    pub fn set_limit(self: &Arc<Self>, backend_id: i64, limit: Option<u32>) {
        let undelivered = {
            let mut inner = self.lock();
            let Some(b) = inner.backends.get_mut(&backend_id) else { return };
            match limit {
                Some(n) => {
                    b.limit = (n as usize).max(1);
                    self.schedule(&mut inner, backend_id)
                }
                None => {
                    b.limit = usize::MAX;
                    let mut seqs: Vec<(u64, u64)> = b.waiting.iter().map(|w| (w.arrived_ms, w.seq)).collect();
                    seqs.sort_unstable();
                    let now = self.now_ms();
                    seqs.into_iter()
                        .filter_map(|(_, seq)| self.dispatch(&mut inner, backend_id, seq, now))
                        .filter_map(Result::err)
                        .collect()
                }
            }
        };
        drop(undelivered);
    }

    pub fn loads(&self) -> Vec<BackendLoad> {
        let inner = self.lock();
        let mut out: Vec<BackendLoad> = inner
            .backends
            .iter()
            .map(|(id, b)| BackendLoad {
                backend_id: *id,
                limit: b.limit,
                running: b.running,
                waiting: b.waiting.len(),
                hot: b.hot.clone(),
            })
            .collect();
        out.sort_by_key(|l| l.backend_id);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::sync::mpsc;

    fn queues(f: impl FnOnce(&mut QueueConfig)) -> Arc<Queues> {
        let mut cfg = QueueConfig::default();
        f(&mut cfg);
        Queues::new(cfg)
    }

    /// Starts an acquire in the background. It reports `label` on `done` once
    /// it holds a slot, then holds it until `release` fires.
    fn waiter(
        q: &Arc<Queues>,
        limit: usize,
        key: i64,
        model: &'static str,
        label: &'static str,
        done: mpsc::UnboundedSender<&'static str>,
    ) -> (tokio::sync::oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let q = q.clone();
        let h = tokio::spawn(async move {
            let slot = q.acquire(1, limit, key, model, 0).await.unwrap();
            done.send(label).unwrap();
            let _ = released.await;
            drop(slot);
        });
        (release, h)
    }

    async fn settle() {
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    #[tokio::test]
    async fn serialises_at_limit_one() {
        let q = queues(|_| {});
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (r1, _h1) = waiter(&q, 1, 1, "A", "first", tx.clone());
        settle().await;
        let (r2, h2) = waiter(&q, 1, 1, "A", "second", tx.clone());
        settle().await;
        assert_eq!(rx.try_recv().unwrap(), "first");
        assert!(rx.try_recv().is_err(), "second must wait");
        r1.send(()).unwrap();
        settle().await;
        assert_eq!(rx.try_recv().unwrap(), "second");
        r2.send(()).unwrap();
        h2.await.unwrap();
    }

    #[tokio::test]
    async fn hot_model_runs_next() {
        let q = queues(|_| {});
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (r1, _h1) = waiter(&q, 1, 1, "A", "a1", tx.clone());
        settle().await;
        let (rb, _hb) = waiter(&q, 1, 2, "B", "b", tx.clone());
        settle().await;
        let (ra, _ha) = waiter(&q, 1, 3, "A", "a2", tx.clone());
        settle().await;
        assert_eq!(rx.try_recv().unwrap(), "a1");
        r1.send(()).unwrap();
        settle().await;
        assert_eq!(rx.try_recv().unwrap(), "a2");
        ra.send(()).unwrap();
        settle().await;
        assert_eq!(rx.try_recv().unwrap(), "b");
        rb.send(()).unwrap();
    }

    #[tokio::test]
    async fn cancelled_waiter_leaves_the_queue() {
        let q = queues(|_| {});
        let held = q.acquire(1, 1, 1, "A", 0).await.unwrap();
        let q2 = q.clone();
        let gone = tokio::spawn(async move {
            let _ = q2.acquire(1, 1, 2, "A", 5).await;
        });
        settle().await;
        assert_eq!(q.loads()[0].waiting, 1);
        gone.abort();
        settle().await;
        assert_eq!(q.loads()[0].waiting, 0);
        drop(held);
        let again = tokio::time::timeout(Duration::from_secs(1), q.acquire(1, 1, 3, "A", 0)).await;
        assert!(again.unwrap().is_ok());
    }

    #[tokio::test]
    async fn slot_granted_to_a_gone_client_is_released() {
        let q = queues(|_| {});
        let held = q.acquire(1, 1, 1, "A", 0).await.unwrap();
        let q2 = q.clone();
        let gone = tokio::spawn(async move {
            let _ = q2.acquire(1, 1, 2, "A", 0).await;
        });
        settle().await;
        // The grant and the client going away race: drop the slot and abort
        // the waiter together.
        drop(held);
        gone.abort();
        let third = tokio::time::timeout(Duration::from_secs(1), q.acquire(1, 1, 3, "A", 0)).await;
        let third = third.unwrap().unwrap();
        assert_eq!(q.loads()[0].running, 1);
        drop(third);
    }

    #[tokio::test]
    async fn wait_cap_times_out() {
        let q = queues(|c| c.max_wait = Some(Duration::from_millis(100)));
        let _held = q.acquire(1, 1, 1, "A", 0).await.unwrap();
        assert!(matches!(q.acquire(1, 1, 2, "A", 0).await, Err(QueueRefusal::TimedOut)));
        assert_eq!(q.loads()[0].waiting, 0);
    }

    #[tokio::test]
    async fn full_by_count() {
        let q = queues(|c| c.max_waiting = 1);
        let _held = q.acquire(1, 1, 1, "A", 0).await.unwrap();
        let q2 = q.clone();
        let _w = tokio::spawn(async move {
            let _ = q2.acquire(1, 1, 2, "A", 0).await;
        });
        settle().await;
        assert!(matches!(q.acquire(1, 1, 3, "A", 0).await, Err(QueueRefusal::Full)));
    }

    #[tokio::test]
    async fn full_by_bytes() {
        let q = queues(|c| c.max_waiting_bytes = 10);
        let _held = q.acquire(1, 1, 1, "A", 0).await.unwrap();
        assert!(matches!(q.acquire(1, 1, 2, "A", 11).await, Err(QueueRefusal::Full)));
    }

    #[tokio::test]
    async fn oversized_body_with_a_free_slot_is_served() {
        let q = queues(|c| c.max_waiting_bytes = 10);
        assert!(q.acquire(1, 1, 1, "A", 11).await.is_ok());
    }

    #[tokio::test]
    async fn changed_or_cleared_limit_does_not_strand_waiters() {
        let q = queues(|_| {});
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (r1, _h1) = waiter(&q, 1, 1, "A", "w1", tx.clone());
        settle().await;
        let (r2, _h2) = waiter(&q, 1, 2, "A", "w2", tx.clone());
        let (r3, _h3) = waiter(&q, 1, 3, "A", "w3", tx.clone());
        settle().await;
        assert_eq!(rx.try_recv().unwrap(), "w1");
        assert!(rx.try_recv().is_err());
        // A raised limit arrives with the next request.
        let (r4, _h4) = waiter(&q, 2, 4, "A", "w4", tx.clone());
        settle().await;
        assert!(rx.try_recv().is_ok(), "the raised limit lets one more run");
        for r in [r1, r2, r3, r4] {
            let _ = r.send(());
            settle().await;
        }
        // w1 and the one the raised limit let in were already received.
        let mut got = 2;
        while rx.try_recv().is_ok() {
            got += 1;
        }
        assert_eq!(got, 4, "every waiter was served");
    }

    #[tokio::test]
    async fn panic_releases_the_slot() {
        let q = queues(|_| {});
        let q2 = q.clone();
        let h = tokio::spawn(async move {
            let _slot = q2.acquire(1, 1, 1, "A", 0).await.unwrap();
            panic!("handler blew up");
        });
        assert!(h.await.is_err());
        let next = tokio::time::timeout(Duration::from_secs(1), q.acquire(1, 1, 2, "A", 0)).await;
        assert!(next.unwrap().is_ok());
    }

    #[tokio::test]
    async fn usage_is_recorded_on_release() {
        let q = queues(|_| {});
        let s = q.acquire(1, 1, 1, "A", 0).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(s);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (r0, _h0) = waiter(&q, 1, 9, "A", "holder", tx.clone());
        settle().await;
        let (r1, _h1) = waiter(&q, 1, 1, "A", "heavy", tx.clone());
        settle().await;
        let (r2, _h2) = waiter(&q, 1, 2, "A", "light", tx.clone());
        settle().await;
        assert_eq!(rx.try_recv().unwrap(), "holder");
        r0.send(()).unwrap();
        settle().await;
        assert_eq!(rx.try_recv().unwrap(), "light");
        r2.send(()).unwrap();
        r1.send(()).ok();
    }

    #[tokio::test]
    async fn cleared_limit_releases_every_waiter() {
        let q = queues(|_| {});
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_r1, _h1) = waiter(&q, 1, 1, "A", "w1", tx.clone());
        settle().await;
        let (_r2, _h2) = waiter(&q, 1, 2, "A", "w2", tx.clone());
        let (_r3, _h3) = waiter(&q, 1, 3, "B", "w3", tx.clone());
        settle().await;
        assert_eq!(rx.try_recv().unwrap(), "w1");
        q.set_limit(1, None);
        settle().await;
        let mut got = vec![rx.try_recv().unwrap(), rx.try_recv().unwrap()];
        got.sort();
        assert_eq!(got, ["w2", "w3"]);
        assert_eq!(q.loads()[0].waiting, 0);
    }

    #[tokio::test]
    async fn raised_limit_applies_at_once() {
        let q = queues(|_| {});
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_r1, _h1) = waiter(&q, 1, 1, "A", "w1", tx.clone());
        settle().await;
        let (_r2, _h2) = waiter(&q, 1, 2, "A", "w2", tx.clone());
        settle().await;
        assert_eq!(rx.try_recv().unwrap(), "w1");
        assert!(rx.try_recv().is_err());
        q.set_limit(1, Some(2));
        settle().await;
        assert_eq!(rx.try_recv().unwrap(), "w2");
    }
}
