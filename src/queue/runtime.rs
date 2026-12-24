//! The live queues: one per backend with queue settings.

use super::{pick, Ledger, Pick, Rules, Snapshot, Waiting};
use std::collections::{HashMap, VecDeque};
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
    pub running: Vec<Running>,
    /// Waiting requests per model with the longest wait, longest first.
    pub waiting: Vec<(String, usize, Duration)>,
    /// Models the backend probably still holds, the last used first.
    pub loaded: Vec<String>,
    /// The model whose wait forces a switch next, and in how long.
    pub next_switch: Option<(String, Duration)>,
    /// Swaps since the start of inginx.
    pub swap_count: u64,
    /// The latest of them, newest first.
    pub swaps: Vec<Swap>,
}

#[derive(Debug, Clone)]
pub struct Running {
    pub model: String,
    pub key_id: i64,
    pub elapsed: Duration,
    /// The model costs nothing, so it runs beside the queue.
    pub auxiliary: bool,
}

/// A model sent to the backend that pushed out others, as far as inginx knows.
#[derive(Debug, Clone)]
pub struct Swap {
    /// Unix seconds.
    pub at: i64,
    pub model: String,
    pub displaced: Vec<String>,
    /// It had waited past the deadline while the displaced models still had
    /// requests waiting. Otherwise they had none left.
    pub forced: bool,
}

const SWAPS_KEPT: usize = 10;

struct Waiter {
    tx: oneshot::Sender<Slot>,
    /// Body bytes counted against `max_waiting_bytes`; 0 until it waits.
    bytes: usize,
}

/// A request that holds a slot.
struct Active {
    seq: u64,
    key_id: i64,
    model: String,
    started_ms: u64,
}

#[derive(Default)]
struct BackendQueue {
    rules: Arc<Rules>,
    active: Vec<Active>,
    /// Models the backend probably still holds, the last used first. Together
    /// they fit its capacity, and every running model that costs something is
    /// among them.
    loaded: Vec<String>,
    waiting: Vec<Waiting>,
    waiters: HashMap<u64, Waiter>,
    ledger: Ledger,
    /// When each model last lost its place to another; see `pick`.
    lost_at: HashMap<String, u64>,
    /// When the last request of a model that costs something ended.
    last_done: Option<u64>,
    /// When a timer will decide again.
    wake_at: Option<u64>,
    swap_count: u64,
    /// Newest first.
    swaps: VecDeque<Swap>,
}

impl BackendQueue {
    /// Running requests per model.
    fn running(&self) -> HashMap<String, usize> {
        let mut running = HashMap::new();
        for a in &self.active {
            *running.entry(a.model.clone()).or_insert(0) += 1;
        }
        running
    }

    fn deadline_ms(&self, cfg: &QueueConfig) -> u64 {
        self.rules.switch_secs.map_or(cfg.switch_deadline.as_millis() as u64, |s| u64::from(s) * 1000)
    }

    /// Calls `f` with the state `pick` decides on.
    fn with_snapshot<R>(&mut self, cfg: &QueueConfig, now: u64, f: impl FnOnce(&Snapshot) -> R) -> R {
        f(&Snapshot {
            waiting: &self.waiting,
            rules: &self.rules,
            running: &self.running(),
            loaded: &self.loaded,
            usage_ms: &self.ledger.usage(now, cfg.fairness_window.as_millis() as u64),
            lost_at_ms: &self.lost_at,
            now_ms: now,
            deadline_ms: self.deadline_ms(cfg),
            last_done_ms: self.last_done,
        })
    }

    /// Notes that `model` was sent a request, which may have pushed out others.
    fn touch(&mut self, model: &str, now: u64) {
        if self.rules.cost(model) > 0 {
            self.loaded.retain(|m| m != model);
            self.loaded.insert(0, model.to_string());
        }
        let displaced = self.forget_displaced(now);
        if displaced.is_empty() {
            return;
        }
        self.swap_count += 1;
        let forced = self.waiting.iter().any(|w| displaced.contains(&w.model));
        self.swaps.push_front(Swap { at: crate::db::now(), model: model.to_string(), displaced, forced });
        self.swaps.truncate(SWAPS_KEPT);
    }

    /// Drops the models from `loaded` that no longer fit, the last used stay.
    /// Returns the dropped ones.
    fn forget_displaced(&mut self, now: u64) -> Vec<String> {
        let running = self.running();
        let is_running = |m: &String| running.contains_key(m);
        let mut used: u64 = running.keys().map(|m| self.rules.cost(m)).fold(0, u64::saturating_add);
        let (kept, lost): (Vec<String>, Vec<String>) = std::mem::take(&mut self.loaded).into_iter().partition(|m| {
            let cost = self.rules.cost(m);
            if is_running(m) {
                return true;
            }
            let fits = cost > 0 && used.saturating_add(cost) <= self.rules.capacity();
            if fits {
                used += cost;
            }
            fits
        });
        self.loaded = kept;
        self.lost_at.extend(lost.iter().map(|m| (m.clone(), now)));
        lost
    }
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
    seq: u64,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let q = self.queues.clone();
        let undelivered = {
            let mut inner = q.lock();
            let now = q.now_ms();
            if let Some(b) = inner.backends.get_mut(&self.backend_id) {
                if let Some(i) = b.active.iter().position(|a| a.seq == self.seq) {
                    let done = b.active.swap_remove(i);
                    if b.rules.cost(&done.model) > 0 {
                        b.ledger.record(done.key_id, now, now - done.started_ms);
                        b.last_done = Some(now);
                    }
                }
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
            let seq = match b.with_snapshot(&self.cfg, now, pick) {
                Pick::Run(seq) => seq,
                Pick::WaitUntil(at) => {
                    self.wake_at(b, backend_id, at);
                    break;
                }
                Pick::Nothing => break,
            };
            match self.dispatch(inner, backend_id, seq, now) {
                Some(Err(slot)) => undelivered.push(slot),
                Some(Ok(())) => {}
                None => break,
            }
        }
        undelivered
    }

    /// Decides again at `at`, unless a timer for that time already runs.
    fn wake_at(self: &Arc<Self>, b: &mut BackendQueue, backend_id: i64, at: u64) {
        if b.wake_at == Some(at) {
            return;
        }
        b.wake_at = Some(at);
        let queues = Arc::downgrade(self);
        let when = self.epoch + Duration::from_millis(at);
        tokio::spawn(async move {
            tokio::time::sleep_until(when).await;
            let Some(q) = queues.upgrade() else { return };
            let undelivered = {
                let mut inner = q.lock();
                match inner.backends.get_mut(&backend_id) {
                    Some(b) if b.wake_at == Some(at) => b.wake_at = None,
                    // Another timer took over.
                    _ => return,
                }
                q.schedule(&mut inner, backend_id)
            };
            drop(undelivered);
        });
    }

    /// Hands waiter `seq` its slot. `Some(Err(slot))` when its client is
    /// gone; the caller drops that slot once the lock is released.
    fn dispatch(self: &Arc<Self>, inner: &mut Inner, backend_id: i64, seq: u64, now: u64) -> Option<Result<(), Slot>> {
        let b = inner.backends.get_mut(&backend_id)?;
        let pos = b.waiting.iter().position(|w| w.seq == seq)?;
        let w = b.waiting.remove(pos);
        let waiter = b.waiters.remove(&seq)?;
        b.active.push(Active { seq, key_id: w.key_id, model: w.model.clone(), started_ms: now });
        b.touch(&w.model, now);
        inner.waiting_bytes -= waiter.bytes;
        let slot = Slot { queues: self.clone(), backend_id, seq };
        Some(waiter.tx.send(slot))
    }

    /// Waits for a slot on `backend_id`, which runs what `rules` allow (the
    /// latest ones passed win). `model` is the backend's model
    /// name; `body_bytes` counts against the waiting-bytes budget only if the
    /// request has to wait.
    pub async fn acquire(
        self: &Arc<Self>,
        backend_id: i64,
        rules: &Arc<Rules>,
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
            if b.rules != *rules {
                b.rules = rules.clone();
                b.forget_displaced(now);
            }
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

    /// Applies changed settings to the requests already waiting.
    pub fn set_rules(self: &Arc<Self>, backend_id: i64, rules: Arc<Rules>) {
        let undelivered = {
            let mut inner = self.lock();
            let now = self.now_ms();
            let Some(b) = inner.backends.get_mut(&backend_id) else { return };
            b.rules = rules;
            b.forget_displaced(now);
            self.schedule(&mut inner, backend_id)
        };
        drop(undelivered);
    }

    pub fn default_switch_secs(&self) -> u64 {
        self.cfg.switch_deadline.as_secs()
    }

    pub fn loads(&self) -> Vec<BackendLoad> {
        let mut inner = self.lock();
        let now = self.now_ms();
        let mut out: Vec<BackendLoad> = inner
            .backends
            .iter_mut()
            .map(|(id, b)| {
                let since = |ms: u64| Duration::from_millis(now.saturating_sub(ms));
                let mut waiting: HashMap<&str, (usize, u64)> = HashMap::new();
                for w in &b.waiting {
                    let e = waiting.entry(&w.model).or_insert((0, w.arrived_ms));
                    *e = (e.0 + 1, e.1.min(w.arrived_ms));
                }
                let mut waiting: Vec<_> =
                    waiting.into_iter().map(|(m, (n, oldest))| (m.to_string(), n, since(oldest))).collect();
                waiting.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
                let running = b.active.iter().map(|a| Running {
                    model: a.model.clone(),
                    key_id: a.key_id,
                    elapsed: since(a.started_ms),
                    auxiliary: b.rules.cost(&a.model) == 0,
                });
                BackendLoad {
                    backend_id: *id,
                    running: running.collect(),
                    waiting,
                    loaded: b.loaded.clone(),
                    next_switch: b
                        .with_snapshot(&self.cfg, now, |s| s.next_switch())
                        .map(|(m, due)| (m, Duration::from_millis(due.saturating_sub(now)))),
                    swap_count: b.swap_count,
                    swaps: b.swaps.iter().cloned().collect(),
                }
            })
            .collect();
        out.sort_by_key(|l| l.backend_id);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::ModelRule;
    use std::time::Duration;
    use tokio::sync::mpsc;

    fn limit(n: u32) -> Arc<Rules> {
        Arc::new(Rules { linger_ms: Some(0), ..Rules::limit_only(n) })
    }

    fn queues(f: impl FnOnce(&mut QueueConfig)) -> Arc<Queues> {
        let mut cfg = QueueConfig::default();
        f(&mut cfg);
        Queues::new(cfg)
    }

    /// Starts an acquire in the background. It reports `label` on `done` once
    /// it holds a slot, then holds it until `release` fires.
    fn waiter(
        q: &Arc<Queues>,
        max: u32,
        key: i64,
        model: &'static str,
        label: &'static str,
        done: mpsc::UnboundedSender<&'static str>,
    ) -> (tokio::sync::oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let q = q.clone();
        let h = tokio::spawn(async move {
            let slot = q.acquire(1, &limit(max), key, model, 0).await.unwrap();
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
        let held = q.acquire(1, &limit(1), 1, "A", 0).await.unwrap();
        let q2 = q.clone();
        let gone = tokio::spawn(async move {
            let _ = q2.acquire(1, &limit(1), 2, "A", 5).await;
        });
        settle().await;
        assert_eq!(q.loads()[0].waiting.len(), 1);
        gone.abort();
        settle().await;
        assert_eq!(q.loads()[0].waiting.len(), 0);
        drop(held);
        let again = tokio::time::timeout(Duration::from_secs(1), q.acquire(1, &limit(1), 3, "A", 0)).await;
        assert!(again.unwrap().is_ok());
    }

    #[tokio::test]
    async fn slot_granted_to_a_gone_client_is_released() {
        let q = queues(|_| {});
        let held = q.acquire(1, &limit(1), 1, "A", 0).await.unwrap();
        let q2 = q.clone();
        let gone = tokio::spawn(async move {
            let _ = q2.acquire(1, &limit(1), 2, "A", 0).await;
        });
        settle().await;
        // The grant and the client going away race: drop the slot and abort
        // the waiter together.
        drop(held);
        gone.abort();
        let third = tokio::time::timeout(Duration::from_secs(1), q.acquire(1, &limit(1), 3, "A", 0)).await;
        let third = third.unwrap().unwrap();
        assert_eq!(q.loads()[0].running.len(), 1);
        drop(third);
    }

    #[tokio::test]
    async fn wait_cap_times_out() {
        let q = queues(|c| c.max_wait = Some(Duration::from_millis(100)));
        let _held = q.acquire(1, &limit(1), 1, "A", 0).await.unwrap();
        assert!(matches!(q.acquire(1, &limit(1), 2, "A", 0).await, Err(QueueRefusal::TimedOut)));
        assert_eq!(q.loads()[0].waiting.len(), 0);
    }

    #[tokio::test]
    async fn full_by_count() {
        let q = queues(|c| c.max_waiting = 1);
        let _held = q.acquire(1, &limit(1), 1, "A", 0).await.unwrap();
        let q2 = q.clone();
        let _w = tokio::spawn(async move {
            let _ = q2.acquire(1, &limit(1), 2, "A", 0).await;
        });
        settle().await;
        assert!(matches!(q.acquire(1, &limit(1), 3, "A", 0).await, Err(QueueRefusal::Full)));
    }

    #[tokio::test]
    async fn full_by_bytes() {
        let q = queues(|c| c.max_waiting_bytes = 10);
        let _held = q.acquire(1, &limit(1), 1, "A", 0).await.unwrap();
        assert!(matches!(q.acquire(1, &limit(1), 2, "A", 11).await, Err(QueueRefusal::Full)));
    }

    #[tokio::test]
    async fn oversized_body_with_a_free_slot_is_served() {
        let q = queues(|c| c.max_waiting_bytes = 10);
        assert!(q.acquire(1, &limit(1), 1, "A", 11).await.is_ok());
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
            let _slot = q2.acquire(1, &limit(1), 1, "A", 0).await.unwrap();
            panic!("handler blew up");
        });
        assert!(h.await.is_err());
        let next = tokio::time::timeout(Duration::from_secs(1), q.acquire(1, &limit(1), 2, "A", 0)).await;
        assert!(next.unwrap().is_ok());
    }

    #[tokio::test]
    async fn usage_is_recorded_on_release() {
        let q = queues(|_| {});
        let s = q.acquire(1, &limit(1), 1, "A", 0).await.unwrap();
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
        q.set_rules(1, Arc::default());
        settle().await;
        let mut got = vec![rx.try_recv().unwrap(), rx.try_recv().unwrap()];
        got.sort();
        assert_eq!(got, ["w2", "w3"]);
        assert_eq!(q.loads()[0].waiting.len(), 0);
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
        q.set_rules(1, limit(2));
        settle().await;
        assert_eq!(rx.try_recv().unwrap(), "w2");
    }

    /// `a` and `b` fill the backend alone, `c` costs nothing.
    fn timed(switch_secs: u32, linger_ms: u32) -> Arc<Rules> {
        let c = ModelRule { cost: Some(0), max_concurrent: None };
        Arc::new(Rules {
            max_concurrent: Some(1),
            switch_secs: Some(switch_secs),
            linger_ms: Some(linger_ms),
            models: [("c".to_string(), c)].into(),
            ..Rules::default()
        })
    }

    #[tokio::test(start_paused = true)]
    async fn a_follow_up_within_the_pause_saves_two_swaps() {
        let q = queues(|_| {});
        let rules = timed(30, 2_000);
        let first = q.acquire(1, &rules, 1, "a", 0).await.unwrap();
        let (q2, r2) = (q.clone(), rules.clone());
        let other = tokio::spawn(async move { drop(q2.acquire(1, &r2, 2, "b", 0).await.unwrap()) });
        settle().await;
        drop(first);
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        drop(q.acquire(1, &rules, 1, "a", 0).await.unwrap());
        assert!(!other.is_finished());
        assert_eq!(q.loads()[0].swap_count, 0);

        let paused = Instant::now();
        other.await.unwrap();
        assert_eq!(paused.elapsed().as_millis(), 2_000, "the timer starts it without another request");
        let load = &q.loads()[0];
        assert_eq!((load.swap_count, load.swaps[0].forced), (1, false));
        assert_eq!((load.swaps[0].model.as_str(), load.swaps[0].displaced.join(",")), ("b", "a".into()));
    }

    #[tokio::test(start_paused = true)]
    async fn the_load_tells_what_runs_waits_and_switches() {
        let q = queues(|_| {});
        let rules = timed(10, 0);
        let held = q.acquire(1, &rules, 7, "a", 0).await.unwrap();
        let _beside = q.acquire(1, &rules, 8, "c", 0).await.unwrap();
        let mut waiting = Vec::new();
        for model in ["b", "b", "a"] {
            let (q, rules) = (q.clone(), rules.clone());
            waiting.push(tokio::spawn(async move { q.acquire(1, &rules, 9, model, 0).await }));
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let load = q.loads().remove(0);
        let running: Vec<_> = load.running.iter().map(|r| (r.model.as_str(), r.key_id, r.auxiliary)).collect();
        assert_eq!(running, [("a", 7, false), ("c", 8, true)]);
        assert_eq!(load.waiting[0], ("b".into(), 2, Duration::from_secs(3)));
        assert_eq!(load.waiting[1], ("a".into(), 1, Duration::from_secs(1)));
        assert_eq!(load.next_switch, Some(("b".into(), Duration::from_secs(7))));

        tokio::time::sleep(Duration::from_secs(8)).await;
        assert_eq!(q.loads()[0].next_switch, Some(("b".into(), Duration::ZERO)), "a running request is not cut off");
        drop(held);
        let _b = waiting.remove(0).await.unwrap().unwrap();
        assert!(q.loads()[0].swaps[0].forced, "a still had a request waiting");
    }
}
