//! The live queues.

use super::{pick, BackendQueues, Ledger, Occupied, QueueRules, Reason, Snapshot, Waiting};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::{oneshot, watch};
use tokio::time::Instant;

#[derive(Debug, Clone)]
pub struct QueueConfig {
    pub switch_deadline: Duration,
    /// `None`: a request waits as long as its client does.
    pub max_wait: Option<Duration>,
    pub fairness_window: Duration,
    /// How long one key may occupy a queue while another waits.
    pub key_turn: Duration,
    /// How long a free slot is held for the route of a priority request that
    /// just ended.
    pub hold: Duration,
    /// The longest wait of a request that a hold may prolong. It keeps a
    /// steady stream of priority requests with short gaps from shutting out
    /// the others.
    pub hold_max_wait: Duration,
    /// Waiting requests per queue.
    pub max_waiting: usize,
    /// Request bodies held by waiting requests, across all queues.
    pub max_waiting_bytes: usize,
}

impl Default for QueueConfig {
    fn default() -> Self {
        QueueConfig {
            switch_deadline: Duration::from_secs(30),
            max_wait: None,
            fairness_window: Duration::from_secs(300),
            key_turn: Duration::from_secs(60),
            hold: Duration::from_secs(3),
            hold_max_wait: Duration::from_secs(120),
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

/// One queue of a backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct QueueId {
    pub backend_id: i64,
    /// 0: the main queue.
    pub queue_id: i64,
}

/// What the GUI shows for a queue.
#[derive(Debug, Clone, Default)]
pub struct QueueLoad {
    pub running: Vec<Running>,
    /// In the order they are expected to run.
    pub waiting: Vec<WaitingGroup>,
    /// The route that ends the current series next, and in how long at the
    /// latest.
    pub next_switch: Option<(String, Duration)>,
    /// The route the free slot is held for while others wait, and for how long
    /// at most.
    pub held: Option<(String, Duration)>,
    /// Switches between routes since the start of inginx.
    pub switch_count: u64,
    /// The latest of them, newest first.
    pub switches: Vec<Switch>,
    /// A number below `COLOURS` for each route above, the same in all queues
    /// of the backend. Missing when more routes than that are busy at once.
    pub colours: HashMap<String, usize>,
}

/// Colours the GUI has for routes.
pub const COLOURS: usize = 8;

/// Which route has which colour. A route keeps its colour until all are taken
/// and another busy route needs one.
#[derive(Default)]
struct Colours {
    /// The route and when it was last shown.
    slots: [Option<(String, u64)>; COLOURS],
}

impl Colours {
    fn get(&mut self, route: &str, now: u64, busy: impl Fn(&str) -> bool) -> Option<usize> {
        let has = |s: &Option<(String, u64)>| s.as_ref().is_some_and(|(r, _)| r == route);
        let i = self.slots.iter().position(has).or_else(|| {
            let free = |s: &Option<(String, u64)>| s.as_ref().is_none_or(|(r, _)| !busy(r));
            (0..COLOURS).filter(|i| free(&self.slots[*i])).min_by_key(|i| self.slots[*i].as_ref().map(|s| s.1))
        })?;
        self.slots[i] = Some((route.to_string(), now));
        Some(i)
    }
}

#[derive(Debug, Clone)]
pub struct Running {
    pub route: String,
    pub key_id: i64,
    pub elapsed: Duration,
}

/// The waiting requests of one key for one route, those with priority apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingGroup {
    pub route: String,
    pub key_id: i64,
    pub priority: bool,
    pub count: usize,
    pub longest: Duration,
}

/// The end of one route's series and the start of another's.
#[derive(Debug, Clone)]
pub struct Switch {
    /// Unix seconds.
    pub at: i64,
    pub from: String,
    pub to: String,
    pub reason: Reason,
}

/// Waiting requests put in order for the GUI; the others follow by age.
const ORDERED: usize = 40;

const SWITCHES_KEPT: usize = 10;

/// Routes remembered for their turn. Clients can name any model, so there may
/// be more; the one served longest ago is forgotten.
const ROUTES_KEPT: usize = 256;

struct Waiter {
    tx: oneshot::Sender<Slot>,
    /// Body bytes counted against `max_waiting_bytes`; 0 until it waits.
    bytes: usize,
}

/// A request that holds a slot.
struct Active {
    seq: u64,
    key_id: i64,
    route: String,
    priority: bool,
    started_ms: u64,
}

#[derive(Default)]
struct Queue {
    rules: QueueRules,
    active: Vec<Active>,
    /// The route of the current series and when it began.
    series: Option<(String, u64)>,
    /// When the last request with priority of the current series ended.
    priority_ended_ms: Option<u64>,
    /// When a task will call `schedule` because a hold ends.
    wake_ms: Option<u64>,
    /// Routes in the order of their last series, the latest last.
    served: Vec<String>,
    waiting: Vec<Waiting>,
    waiters: HashMap<u64, Waiter>,
    ledger: Ledger,
    occupied: Occupied,
    switch_count: u64,
    /// Newest first.
    switches: VecDeque<Switch>,
}

impl Queue {
    /// Calls `f` with the state `pick` decides on.
    fn with_snapshot<R>(
        &mut self,
        cfg: &QueueConfig,
        now: u64,
        occupied: Occupied,
        f: impl FnOnce(&Snapshot) -> R,
    ) -> R {
        let ms =
            |secs: Option<u32>, default: Duration| secs.map_or(default.as_millis() as u64, |s| u64::from(s) * 1000);
        let hold_ms = ms(self.rules.hold_secs, cfg.hold);
        f(&Snapshot {
            waiting: &self.waiting,
            series: self.series.as_ref().map(|(route, began)| (route.as_str(), *began)),
            served: &self.served,
            running: self.active.len(),
            limit: self.rules.max_concurrent.map_or(usize::MAX, |n| n.max(1) as usize),
            usage_ms: &self.ledger.usage(now, cfg.fairness_window.as_millis() as u64),
            occupied,
            now_ms: now,
            deadline_ms: ms(self.rules.switch_secs, cfg.switch_deadline),
            key_turn_ms: ms(self.rules.key_turn_secs, cfg.key_turn),
            hold_until_ms: self.priority_ended_ms.map(|at| at.saturating_add(hold_ms)),
            hold_max_wait_ms: cfg.hold_max_wait.as_millis() as u64,
        })
    }

    /// The waiting request to start now. Without a limit nothing waits.
    fn next(&mut self, cfg: &QueueConfig, now: u64) -> Option<(u64, Reason)> {
        if self.rules.max_concurrent.is_none() {
            return self.waiting.first().map(|w| (w.seq, Reason::Series));
        }
        let occupied = self.occupied;
        self.with_snapshot(cfg, now, occupied, pick)
    }

    /// When the slot stops being held, if a request waits for that.
    fn held_until(&mut self, cfg: &QueueConfig, now: u64) -> Option<u64> {
        self.rules.max_concurrent?;
        let occupied = self.occupied;
        self.with_snapshot(cfg, now, occupied, |s| s.held_until())
    }

    /// Notes that a request for `route` starts.
    fn enter_series(&mut self, route: &str, reason: Reason, now: u64) {
        if self.series.as_ref().is_some_and(|(r, _)| r == route) {
            return;
        }
        self.priority_ended_ms = None;
        self.served.retain(|r| r != route);
        self.served.push(route.to_string());
        if self.served.len() > ROUTES_KEPT {
            self.served.remove(0);
        }
        if let Some((from, _)) = self.series.replace((route.to_string(), now)) {
            self.switch_count += 1;
            self.switches.push_front(Switch { at: crate::db::now(), from, to: route.to_string(), reason });
            self.switches.truncate(SWITCHES_KEPT);
        }
    }

    fn finish(&mut self, seq: u64, now: u64) {
        let Some(i) = self.active.iter().position(|a| a.seq == seq) else { return };
        let done = self.active.swap_remove(i);
        let ms = now - done.started_ms;
        self.ledger.record(done.key_id, now, ms);
        if self.occupied.key_id != done.key_id {
            self.occupied = Occupied { key_id: done.key_id, ms: 0 };
        }
        self.occupied.ms += ms;
        if done.priority {
            self.priority_ended_ms = Some(now);
        }
    }

    fn load(&mut self, cfg: &QueueConfig, now: u64) -> QueueLoad {
        let since = |ms: u64| Duration::from_millis(now.saturating_sub(ms));
        let running = self
            .active
            .iter()
            .map(|a| Running { route: a.route.clone(), key_id: a.key_id, elapsed: since(a.started_ms) })
            .collect();
        // As if the running request ended now.
        let occupied = self.active.first().map_or(self.occupied, |a| {
            let before = if a.key_id == self.occupied.key_id { self.occupied.ms } else { 0 };
            Occupied { key_id: a.key_id, ms: before + now.saturating_sub(a.started_ms) }
        });
        let (order, next_switch) = self.with_snapshot(cfg, now, occupied, |s| (s.order(ORDERED), s.next_switch()));
        let place = |w: &Waiting| order.iter().position(|seq| *seq == w.seq).unwrap_or(ORDERED);
        let mut ordered: Vec<&Waiting> = self.waiting.iter().collect();
        ordered.sort_by_key(|w| (place(w), w.arrived_ms));
        let mut waiting: Vec<WaitingGroup> = Vec::new();
        for w in ordered {
            let longest = since(w.arrived_ms);
            match waiting.iter_mut().find(|g| (&g.route, g.key_id, g.priority) == (&w.route, w.key_id, w.priority)) {
                Some(g) => {
                    g.count += 1;
                    g.longest = g.longest.max(longest);
                }
                None => waiting.push(WaitingGroup {
                    route: w.route.clone(),
                    key_id: w.key_id,
                    priority: w.priority,
                    count: 1,
                    longest,
                }),
            }
        }
        let left = |at: u64| Duration::from_millis(at.saturating_sub(now));
        let next_switch = next_switch.map(|(route, at)| (route, left(at)));
        let held = self.held_until(cfg, now).map(left);
        let held = self.series.as_ref().map(|(route, _)| route.clone()).zip(held);
        QueueLoad {
            running,
            waiting,
            next_switch,
            held,
            switch_count: self.switch_count,
            switches: self.switches.iter().cloned().collect(),
            colours: HashMap::new(),
        }
    }
}

#[derive(Default)]
struct Inner {
    queues: HashMap<QueueId, Queue>,
    /// By backend.
    colours: HashMap<i64, Colours>,
    next_seq: u64,
    waiting_bytes: usize,
}

pub struct Queues {
    cfg: QueueConfig,
    inner: Mutex<Inner>,
    epoch: Instant,
    changed: watch::Sender<()>,
    closing: watch::Sender<bool>,
}

/// Tells when a queue changed.
pub struct Changes {
    changed: watch::Receiver<()>,
    closing: watch::Receiver<bool>,
}

/// The most often `Changes` reports.
const CHANGES_EVERY: Duration = Duration::from_millis(200);

impl Changes {
    /// Waits for a change, at most `max`. `None` once inginx shuts down.
    pub async fn next(&mut self, max: Duration) -> Option<()> {
        tokio::select! {
            _ = self.closing.wait_for(|closing| *closing) => None,
            _ = async {
                tokio::time::sleep(CHANGES_EVERY).await;
                let _ = tokio::time::timeout(max, self.changed.changed()).await;
            } => Some(()),
        }
    }
}

/// The right to have one request running from a queue. Dropping it, on any
/// path, frees the slot, books the compute time and starts the next request.
pub struct Slot {
    queues: Arc<Queues>,
    id: QueueId,
    seq: u64,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let q = self.queues.clone();
        let undelivered = {
            let mut inner = q.lock();
            let now = q.now_ms();
            if let Some(b) = inner.queues.get_mut(&self.id) {
                b.finish(self.seq, now);
            }
            q.schedule(&mut inner, self.id)
        };
        // Slots whose client went away are dropped outside the lock: their
        // own drop takes it.
        drop(undelivered);
    }
}

/// Removes a waiter whose client gave up, or that timed out.
struct WaitGuard {
    queues: Arc<Queues>,
    /// Not the queue: `set_rules` may move the request to another.
    backend_id: i64,
    seq: u64,
}

impl Drop for WaitGuard {
    fn drop(&mut self) {
        let q = self.queues.clone();
        let undelivered = {
            let mut inner = q.lock();
            // A request that left may have been the one holding up a switch.
            match q.remove_waiter(&mut inner, self.backend_id, self.seq) {
                Some(id) => q.schedule(&mut inner, id),
                None => Vec::new(),
            }
        };
        drop(undelivered);
    }
}

impl Queues {
    pub fn new(cfg: QueueConfig) -> Arc<Queues> {
        Arc::new(Queues {
            cfg,
            inner: Mutex::default(),
            epoch: Instant::now(),
            changed: watch::Sender::new(()),
            closing: watch::Sender::new(false),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    /// Returns the queue the request waited in.
    fn remove_waiter(&self, inner: &mut Inner, backend_id: i64, seq: u64) -> Option<QueueId> {
        let (id, b) =
            inner.queues.iter_mut().find(|(id, b)| id.backend_id == backend_id && b.waiters.contains_key(&seq))?;
        let w = b.waiters.remove(&seq)?;
        b.waiting.retain(|x| x.seq != seq);
        inner.waiting_bytes -= w.bytes;
        Some(*id)
    }

    /// Every change to a queue ends here. Dispatches whatever `pick` allows.
    /// Returns the slots whose waiter was already gone, for the caller to drop
    /// once the lock is released.
    fn schedule(self: &Arc<Self>, inner: &mut Inner, id: QueueId) -> Vec<Slot> {
        self.changed.send_replace(());
        let mut undelivered = Vec::new();
        let now = self.now_ms();
        while let Some(b) = inner.queues.get_mut(&id) {
            let Some((seq, reason)) = b.next(&self.cfg, now) else { break };
            match self.dispatch(inner, id, seq, reason, now) {
                Some(Err(slot)) => undelivered.push(slot),
                Some(Ok(())) => {}
                None => break,
            }
        }
        self.wake_after_hold(inner, id, now);
        undelivered
    }

    /// Nothing else calls `schedule` when a hold ends.
    fn wake_after_hold(self: &Arc<Self>, inner: &mut Inner, id: QueueId, now: u64) {
        let Some(b) = inner.queues.get_mut(&id) else { return };
        let Some(at) = b.held_until(&self.cfg, now).filter(|at| b.wake_ms != Some(*at)) else { return };
        // A slot may be dropped while the runtime shuts down.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        b.wake_ms = Some(at);
        let q = self.clone();
        runtime.spawn(async move {
            tokio::time::sleep_until(q.epoch + Duration::from_millis(at)).await;
            let undelivered = q.schedule(&mut q.lock(), id);
            drop(undelivered);
        });
    }

    /// Hands waiter `seq` its slot. `Some(Err(slot))` when its client is
    /// gone; the caller drops that slot once the lock is released.
    fn dispatch(
        self: &Arc<Self>,
        inner: &mut Inner,
        id: QueueId,
        seq: u64,
        reason: Reason,
        now: u64,
    ) -> Option<Result<(), Slot>> {
        let b = inner.queues.get_mut(&id)?;
        let pos = b.waiting.iter().position(|w| w.seq == seq)?;
        let w = b.waiting.remove(pos);
        let waiter = b.waiters.remove(&seq)?;
        b.active.push(Active { seq, key_id: w.key_id, route: w.route.clone(), priority: w.priority, started_ms: now });
        b.enter_series(&w.route, reason, now);
        inner.waiting_bytes -= waiter.bytes;
        let slot = Slot { queues: self.clone(), id, seq };
        Some(waiter.tx.send(slot))
    }

    /// Waits for a slot in queue `id`, which follows `rules` (the latest ones
    /// passed win). Requests with the same `route` form a series. `body_bytes`
    /// counts against the waiting-bytes budget only if the request has to wait.
    /// With `priority` it goes before all requests without.
    pub async fn acquire(
        self: &Arc<Self>,
        id: QueueId,
        rules: QueueRules,
        key_id: i64,
        route: &str,
        body_bytes: usize,
        priority: bool,
    ) -> Result<Slot, QueueRefusal> {
        let (tx, rx) = oneshot::channel();
        let (seq, undelivered) = {
            let mut inner = self.lock();
            let seq = inner.next_seq;
            inner.next_seq += 1;
            let now = self.now_ms();
            let b = inner.queues.entry(id).or_default();
            b.rules = rules;
            b.waiting.push(Waiting { seq, key_id, route: route.to_string(), arrived_ms: now, priority });
            b.waiters.insert(seq, Waiter { tx, bytes: 0 });
            let undelivered = self.schedule(&mut inner, id);
            // Still waiting: now the caps apply.
            let waits = inner.queues.get(&id).is_some_and(|b| b.waiters.contains_key(&seq));
            if waits {
                let others = inner.queues.get(&id).map_or(0, |b| b.waiting.len() - 1);
                if others >= self.cfg.max_waiting || inner.waiting_bytes + body_bytes > self.cfg.max_waiting_bytes {
                    self.remove_waiter(&mut inner, id.backend_id, seq);
                    drop(inner);
                    drop(undelivered);
                    return Err(QueueRefusal::Full);
                }
                inner.waiting_bytes += body_bytes;
                if let Some(w) = inner.queues.get_mut(&id).and_then(|b| b.waiters.get_mut(&seq)) {
                    w.bytes = body_bytes;
                }
            }
            (seq, undelivered)
        };
        drop(undelivered);
        let guard = WaitGuard { queues: self.clone(), backend_id: id.backend_id, seq };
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

    /// Applies changed settings of a backend. Waiting requests whose route has
    /// another queue now, or whose queue is gone, move there and keep their
    /// waiting time and the priority they came with. Running ones are left
    /// alone.
    pub fn set_rules(self: &Arc<Self>, backend_id: i64, queues: &BackendQueues) {
        let undelivered: Vec<Slot> = {
            let mut inner = self.lock();
            let mut moved = Vec::new();
            for (_, b) in inner.queues.iter_mut().filter(|(id, _)| id.backend_id == backend_id) {
                for mut w in std::mem::take(&mut b.waiting) {
                    w.route = queues.route(&w.route).to_string();
                    moved.extend(b.waiters.remove(&w.seq).map(|waiter| (w, waiter)));
                }
            }
            inner.queues.retain(|id, b| {
                id.backend_id != backend_id || !b.active.is_empty() || queues.all().any(|q| q.0 == id.queue_id)
            });
            for (queue_id, _, rules) in queues.all() {
                inner.queues.entry(QueueId { backend_id, queue_id }).or_default().rules = rules;
            }
            for (w, waiter) in moved {
                let (queue_id, _) = queues.queue_for(&w.route);
                let b = inner.queues.entry(QueueId { backend_id, queue_id }).or_default();
                b.waiters.insert(w.seq, waiter);
                b.waiting.push(w);
            }
            queues
                .all()
                .flat_map(|(queue_id, ..)| self.schedule(&mut inner, QueueId { backend_id, queue_id }))
                .collect()
        };
        drop(undelivered);
    }

    /// The times used where a queue sets none.
    pub fn config(&self) -> &QueueConfig {
        &self.cfg
    }

    /// Empty for a queue no request has used yet.
    pub fn load(&self, id: QueueId) -> QueueLoad {
        let now = self.now_ms();
        let mut inner = self.lock();
        let Inner { queues, colours, .. } = &mut *inner;
        let Some(mut load) = queues.get_mut(&id).map(|q| q.load(&self.cfg, now)) else { return QueueLoad::default() };
        let busy = |route: &str| {
            queues
                .iter()
                .filter(|(q, _)| q.backend_id == id.backend_id)
                .any(|(_, q)| q.active.iter().any(|a| a.route == route) || q.waiting.iter().any(|w| w.route == route))
        };
        let colours = colours.entry(id.backend_id).or_default();
        let held = load.held.iter().map(|(route, _)| route);
        for route in held.chain(load.running.iter().map(|r| &r.route)).chain(load.waiting.iter().map(|g| &g.route)) {
            if let Some(colour) = colours.get(route, now, busy) {
                load.colours.insert(route.clone(), colour);
            }
        }
        load
    }

    pub fn changes(&self) -> Changes {
        Changes { changed: self.changed.subscribe(), closing: self.closing.subscribe() }
    }

    /// Ends all `Changes`: a page that follows them would hold up a shutdown.
    pub fn close_changes(&self) {
        self.closing.send_replace(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::{ModelQueue, SideQueue};
    use std::time::Duration;
    use tokio::sync::mpsc;

    const Q: QueueId = QueueId { backend_id: 1, queue_id: 0 };

    fn limit(n: u32) -> QueueRules {
        QueueRules::limit(n)
    }

    fn backend(main: QueueRules) -> BackendQueues {
        BackendQueues { main, ..BackendQueues::default() }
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
            let slot = q.acquire(Q, limit(max), key, model, 0, false).await.unwrap();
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
    async fn the_series_runs_next() {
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
        let held = q.acquire(Q, limit(1), 1, "A", 0, false).await.unwrap();
        let q2 = q.clone();
        let gone = tokio::spawn(async move {
            let _ = q2.acquire(Q, limit(1), 2, "A", 5, false).await;
        });
        settle().await;
        assert_eq!(q.load(Q).waiting.len(), 1);
        gone.abort();
        settle().await;
        assert_eq!(q.load(Q).waiting.len(), 0);
        drop(held);
        let again = tokio::time::timeout(Duration::from_secs(1), q.acquire(Q, limit(1), 3, "A", 0, false)).await;
        assert!(again.unwrap().is_ok());
    }

    #[tokio::test]
    async fn slot_granted_to_a_gone_client_is_released() {
        let q = queues(|_| {});
        let held = q.acquire(Q, limit(1), 1, "A", 0, false).await.unwrap();
        let q2 = q.clone();
        let gone = tokio::spawn(async move {
            let _ = q2.acquire(Q, limit(1), 2, "A", 0, false).await;
        });
        settle().await;
        // The grant and the client going away race: drop the slot and abort
        // the waiter together.
        drop(held);
        gone.abort();
        let third = tokio::time::timeout(Duration::from_secs(1), q.acquire(Q, limit(1), 3, "A", 0, false)).await;
        let third = third.unwrap().unwrap();
        assert_eq!(q.load(Q).running.len(), 1);
        drop(third);
    }

    #[tokio::test]
    async fn wait_cap_times_out() {
        let q = queues(|c| c.max_wait = Some(Duration::from_millis(100)));
        let _held = q.acquire(Q, limit(1), 1, "A", 0, false).await.unwrap();
        assert!(matches!(q.acquire(Q, limit(1), 2, "A", 0, false).await, Err(QueueRefusal::TimedOut)));
        assert_eq!(q.load(Q).waiting.len(), 0);
    }

    #[tokio::test]
    async fn full_by_count() {
        let q = queues(|c| c.max_waiting = 1);
        let _held = q.acquire(Q, limit(1), 1, "A", 0, false).await.unwrap();
        let q2 = q.clone();
        let _w = tokio::spawn(async move {
            let _ = q2.acquire(Q, limit(1), 2, "A", 0, false).await;
        });
        settle().await;
        assert!(matches!(q.acquire(Q, limit(1), 3, "A", 0, false).await, Err(QueueRefusal::Full)));
    }

    #[tokio::test]
    async fn full_by_bytes() {
        let q = queues(|c| c.max_waiting_bytes = 10);
        let _held = q.acquire(Q, limit(1), 1, "A", 0, false).await.unwrap();
        assert!(matches!(q.acquire(Q, limit(1), 2, "A", 11, false).await, Err(QueueRefusal::Full)));
    }

    #[tokio::test]
    async fn oversized_body_with_a_free_slot_is_served() {
        let q = queues(|c| c.max_waiting_bytes = 10);
        assert!(q.acquire(Q, limit(1), 1, "A", 11, false).await.is_ok());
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
            let _slot = q2.acquire(Q, limit(1), 1, "A", 0, false).await.unwrap();
            panic!("handler blew up");
        });
        assert!(h.await.is_err());
        let next = tokio::time::timeout(Duration::from_secs(1), q.acquire(Q, limit(1), 2, "A", 0, false)).await;
        assert!(next.unwrap().is_ok());
    }

    #[tokio::test]
    async fn usage_is_recorded_on_release() {
        let q = queues(|_| {});
        let s = q.acquire(Q, limit(1), 1, "A", 0, false).await.unwrap();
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
        q.set_rules(1, &BackendQueues::default());
        settle().await;
        let mut got = vec![rx.try_recv().unwrap(), rx.try_recv().unwrap()];
        got.sort();
        assert_eq!(got, ["w2", "w3"]);
        assert_eq!(q.load(Q).waiting.len(), 0);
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
        q.set_rules(1, &backend(limit(2)));
        settle().await;
        assert_eq!(rx.try_recv().unwrap(), "w2");
    }

    #[tokio::test(start_paused = true)]
    async fn the_load_tells_what_runs_waits_and_switches() {
        let q = queues(|_| {});
        let rules = QueueRules { switch_secs: Some(10), ..limit(1) };
        let held = q.acquire(Q, rules, 7, "a", 0, false).await.unwrap();
        let mut waiting = Vec::new();
        for (key, route) in [(8, "b"), (8, "b"), (9, "a")] {
            let q = q.clone();
            waiting.push(tokio::spawn(async move { q.acquire(Q, rules, key, route, 0, false).await }));
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let load = q.load(Q);
        assert_eq!((load.running[0].route.as_str(), load.running[0].key_id), ("a", 7));
        assert_eq!(load.running[0].elapsed, Duration::from_secs(3));
        let group = |route: &str, key_id, count, secs| WaitingGroup {
            route: route.into(),
            key_id,
            priority: false,
            count,
            longest: Duration::from_secs(secs),
        };
        assert_eq!(load.waiting, [group("a", 9, 1, 1), group("b", 8, 2, 3)], "the series goes on first");
        assert_eq!(load.next_switch, Some(("b".into(), Duration::from_secs(7))));

        tokio::time::sleep(Duration::from_secs(8)).await;
        assert_eq!(q.load(Q).next_switch, Some(("b".into(), Duration::ZERO)), "a running request is not cut off");
        assert_eq!(q.load(Q).waiting[0].route, "b", "its turn has come");
        assert_eq!(q.load(Q).switch_count, 0);
        drop(held);
        let _b = waiting.remove(0).await.unwrap().unwrap();
        let load = q.load(Q);
        assert_eq!((load.switch_count, load.switches[0].reason), (1, Reason::Timeout));
        assert_eq!((load.switches[0].from.as_str(), load.switches[0].to.as_str()), ("a", "b"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_answer_hands_the_next_slot_to_another_key() {
        let q = queues(|c| c.switch_deadline = Duration::from_secs(3600));
        let held = q.acquire(Q, limit(1), 1, "a", 0, false).await.unwrap();
        tokio::time::sleep(Duration::from_secs(60)).await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut release = Vec::new();
        for (key, route, label) in [(1, "a", "a1"), (1, "a", "a2"), (2, "b", "b1"), (2, "b", "b2")] {
            release.push(waiter(&q, 1, key, route, label, tx.clone()));
            settle().await;
        }
        drop(held);
        settle().await;
        assert_eq!(rx.try_recv().unwrap(), "b1");
        assert_eq!(q.load(Q).switches[0].reason, Reason::KeyTurn);
        release.remove(2).0.send(()).unwrap();
        settle().await;
        assert_eq!(rx.try_recv().unwrap(), "b2", "its own series goes on: one turn, not one request");
    }

    /// Seconds until a request for "b" starts that came with a request for "a"
    /// running, when each answer to "a" takes 10 s and `follow_ups` more
    /// requests for it come 1 s after the last answer.
    async fn wait_behind_a_dialogue(q: &Arc<Queues>, rules: QueueRules, priority: bool, follow_ups: usize) -> u64 {
        let first = q.acquire(Q, rules, 1, "a", 0, priority).await.unwrap();
        let began = Instant::now();
        let other = tokio::spawn({
            let q = q.clone();
            async move {
                let _slot = q.acquire(Q, rules, 2, "b", 0, false).await.unwrap();
                began.elapsed().as_secs()
            }
        });
        tokio::time::sleep(Duration::from_secs(10)).await;
        drop(first);
        for _ in 0..follow_ups {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let slot = q.acquire(Q, rules, 1, "a", 0, priority).await.unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
            drop(slot);
        }
        other.await.unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_follow_up_to_a_priority_request_comes_first() {
        let q = queues(|_| {});
        assert_eq!(wait_behind_a_dialogue(&q, limit(1), true, 2).await, 10 + 2 * 11 + 3);
        assert_eq!(q.load(Q).switch_count, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_is_held_without_priority_or_at_zero_seconds() {
        assert_eq!(wait_behind_a_dialogue(&queues(|_| {}), limit(1), false, 1).await, 10);
        let off = QueueRules { hold_secs: Some(0), ..limit(1) };
        assert_eq!(wait_behind_a_dialogue(&queues(|_| {}), off, true, 1).await, 10);
    }

    #[tokio::test(start_paused = true)]
    async fn holds_do_not_shut_others_out() {
        let q = queues(|_| {});
        // The answers end after 10, 21, ... 120 s; the first gap past the cap.
        assert_eq!(wait_behind_a_dialogue(&q, limit(1), true, 30).await, 120);
        let q = queues(|c| c.hold_max_wait = Duration::from_secs(11));
        let rules = QueueRules { hold_secs: Some(600), ..limit(1) };
        assert_eq!(wait_behind_a_dialogue(&q, rules, true, 0).await, 11, "it ends in the middle of a hold");
    }

    #[tokio::test(start_paused = true)]
    async fn load_shows_the_hold() {
        let q = queues(|_| {});
        drop(q.acquire(Q, limit(1), 1, "a", 0, true).await.unwrap());
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(q.load(Q).held, None, "nobody waits");
        let q2 = q.clone();
        let other = tokio::spawn(async move { q2.acquire(Q, limit(1), 2, "b", 0, false).await });
        tokio::time::sleep(Duration::from_millis(500)).await;
        let load = q.load(Q);
        let left = Duration::from_millis(1500);
        assert_eq!((load.held, load.next_switch), (Some(("a".into(), left)), Some(("b".into(), left))));
        assert!(load.colours.contains_key("a"));
        assert_eq!(load.waiting.len(), 1);

        q.set_rules(1, &backend(QueueRules { hold_secs: Some(0), ..limit(1) }));
        let _slot = tokio::time::timeout(Duration::from_millis(1), other).await.expect("at once").unwrap().unwrap();
        assert_eq!(q.load(Q).held, None);
    }

    #[tokio::test]
    async fn a_route_keeps_its_colour_until_another_needs_it() {
        let q = queues(|_| {});
        let run = async |route: &str| q.acquire(Q, limit(100), 1, route, 0, false).await.unwrap();
        let first = run("m0").await;
        let colour = q.load(Q).colours["m0"];
        drop(first);
        drop(run("m1").await);
        let again = run("m0").await;
        assert_eq!(q.load(Q).colours["m0"], colour);
        drop(again);

        let mut colours = Colours::default();
        let got: Vec<_> = (0..=COLOURS).map(|i| colours.get(&format!("m{i}"), i as u64, |_| true)).collect();
        assert_eq!(got[..COLOURS], (0..COLOURS).map(Some).collect::<Vec<_>>());
        assert_eq!(got[COLOURS], None, "all are busy");
        assert_eq!(colours.get("m8", 9, |r| r == "m0"), Some(1), "the idle one shown longest ago gives way");
        assert_eq!(colours.get("m0", 10, |_| true), Some(0));
    }

    #[tokio::test(start_paused = true)]
    async fn changes_are_reported_until_the_end() {
        let q = queues(|_| {});
        let max = Duration::from_secs(10);
        let mut changes = q.changes();
        let began = Instant::now();
        assert!(changes.next(max).await.is_some());
        assert!(began.elapsed() >= max, "nothing happened");

        let slot = q.acquire(Q, limit(1), 1, "a", 0, false).await.unwrap();
        let began = Instant::now();
        assert!(changes.next(max).await.is_some());
        assert!(began.elapsed() < Duration::from_secs(1), "a new request is a change");
        drop(slot);
        let began = Instant::now();
        assert!(changes.next(max).await.is_some());
        assert!(began.elapsed() < Duration::from_secs(1), "a free slot is a change");
        q.close_changes();
        assert!(changes.next(max).await.is_none());
    }

    #[tokio::test]
    async fn priority_goes_next_but_cuts_nothing_off() {
        let q = queues(|_| {});
        let held = q.acquire(Q, limit(1), 1, "a", 0, false).await.unwrap();
        let mut waiting = Vec::new();
        for (route, priority) in [("a", false), ("b", true)] {
            let q = q.clone();
            waiting.push(tokio::spawn(async move { q.acquire(Q, limit(1), 1, route, 0, priority).await }));
            settle().await;
        }
        let load = q.load(Q);
        assert_eq!((load.running.len(), load.running[0].route.as_str()), (1, "a"));
        assert_eq!(load.waiting.iter().map(|g| g.priority).collect::<Vec<_>>(), [true, false]);
        assert_eq!(load.next_switch, Some(("b".into(), Duration::ZERO)));
        drop(held);
        let b = waiting.pop().unwrap().await.unwrap().unwrap();
        let load = q.load(Q);
        assert_eq!((load.running[0].route.as_str(), load.switches[0].reason), ("b", Reason::Priority));
        drop(b);
        assert!(waiting.pop().unwrap().await.unwrap().is_ok(), "the others go on after it");
    }

    #[tokio::test]
    async fn queues_of_a_backend_run_beside_each_other() {
        let q = queues(|_| {});
        let side = QueueId { queue_id: 5, ..Q };
        let _main = q.acquire(Q, limit(1), 1, "a", 0, false).await.unwrap();
        let _side = q.acquire(side, limit(1), 1, "b", 0, false).await.unwrap();
        let q2 = q.clone();
        let waiting = tokio::spawn(async move { q2.acquire(side, limit(1), 1, "b", 0, false).await.is_ok() });
        settle().await;
        assert_eq!((q.load(Q).waiting.len(), q.load(side).waiting.len()), (0, 1));
        waiting.abort();
    }

    /// Main queue and side queue 5, each for one request, with `b` in the side
    /// queue.
    fn with_side() -> BackendQueues {
        let side = SideQueue { id: 5, name: "side".into(), rules: limit(1) };
        let b = ModelQueue { queue_id: Some(5), ..ModelQueue::default() };
        BackendQueues { main: limit(1), side: vec![side], models: [("b".to_string(), b)].into() }
    }

    #[tokio::test(start_paused = true)]
    async fn requests_of_a_deleted_queue_wait_their_turn_in_the_main_queue() {
        let q = queues(|_| {});
        let side = QueueId { queue_id: 5, ..Q };
        q.set_rules(1, &with_side());
        let main_held = q.acquire(Q, limit(1), 1, "a", 0, false).await.unwrap();
        let side_held = q.acquire(side, limit(1), 1, "b", 0, false).await.unwrap();
        let mut waiting: Vec<_> = (0..3)
            .map(|_| {
                let q = q.clone();
                tokio::spawn(async move { q.acquire(side, limit(1), 1, "b", 7, false).await })
            })
            .collect();
        tokio::time::sleep(Duration::from_secs(5)).await;

        q.set_rules(1, &backend(limit(1)));
        let load = q.load(Q);
        assert_eq!((load.running.len(), load.waiting[0].count), (1, 3), "none starts");
        assert_eq!(load.waiting[0].longest, Duration::from_secs(5), "they keep their waiting time");
        drop(side_held);
        settle().await;
        assert_eq!(q.load(Q).waiting[0].count, 3, "the end of the old queue starts none");

        waiting.pop().unwrap().abort();
        settle().await;
        assert_eq!(q.load(Q).waiting[0].count, 2, "a client can still give up");
        drop(main_held);
        for w in waiting {
            let slot = w.await.unwrap().unwrap();
            assert_eq!(q.load(Q).running.len(), 1, "one at a time");
            drop(slot);
        }
        assert_eq!(q.lock().waiting_bytes, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_requests_follow_their_route_to_another_queue() {
        let q = queues(|_| {});
        let side = QueueId { queue_id: 5, ..Q };
        let _main_held = q.acquire(Q, limit(1), 1, "a", 0, false).await.unwrap();
        let mut waiting: Vec<_> = (0..2)
            .map(|_| {
                let q = q.clone();
                tokio::spawn(async move { q.acquire(Q, limit(1), 1, "b", 0, false).await })
            })
            .collect();
        settle().await;
        q.set_rules(1, &with_side());
        assert_eq!((q.load(side).running.len(), q.load(side).waiting[0].count), (1, 1));
        assert!(q.load(Q).waiting.is_empty());
        drop(waiting.remove(0).await.unwrap().unwrap());
        assert!(waiting.remove(0).await.unwrap().is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_lowered_limit_starts_none_until_enough_have_ended() {
        let q = queues(|_| {});
        let mut held = Vec::new();
        for _ in 0..3 {
            held.push(q.acquire(Q, limit(3), 1, "a", 0, false).await.unwrap());
        }
        let q2 = q.clone();
        let waiting = tokio::spawn(async move { q2.acquire(Q, limit(3), 1, "a", 0, false).await.is_ok() });
        settle().await;
        q.set_rules(1, &backend(limit(1)));
        for left in [2, 1] {
            drop(held.pop());
            settle().await;
            assert_eq!((q.load(Q).running.len(), q.load(Q).waiting.len()), (left, 1));
        }
        drop(held);
        assert!(waiting.await.unwrap());
    }
}
