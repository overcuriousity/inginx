//! The scheduling decision, as a pure function of what is waiting and running.

use std::collections::HashMap;

/// A request waiting for a slot.
#[derive(Debug, Clone)]
pub struct Waiting {
    pub seq: u64,
    pub key_id: i64,
    /// `""` for a request that names no model.
    pub route: String,
    pub arrived_ms: u64,
    /// Goes before every request without it.
    pub priority: bool,
}

/// The time one key has had the queue without another key in between.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Occupied {
    pub key_id: i64,
    pub ms: u64,
}

pub struct Snapshot<'a> {
    pub waiting: &'a [Waiting],
    /// The route of the current series and when it began.
    pub series: Option<(&'a str, u64)>,
    /// Routes in the order of their last series, the latest last.
    pub served: &'a [String],
    /// Running requests; all belong to the current series.
    pub running: usize,
    pub limit: usize,
    /// Time per key over the fairness window.
    pub usage_ms: &'a HashMap<i64, u64>,
    pub occupied: Occupied,
    pub now_ms: u64,
    /// How long a request may wait for another route's series.
    pub deadline_ms: u64,
    /// How long one key may occupy the queue while another waits.
    pub key_turn_ms: u64,
    /// Until when the slot is held for the current series, because a request
    /// with priority ended.
    pub hold_until_ms: Option<u64>,
    /// A request for another route that has waited this long is held back no
    /// more.
    pub hold_max_wait_ms: u64,
}

/// Why a request was chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// It continues the series, or is the first.
    Series,
    /// The series had no request left.
    Empty,
    /// A request for another route had waited a deadline.
    Timeout,
    /// Another key had occupied the queue for too long.
    KeyTurn,
    /// A request with priority went before the series.
    Priority,
}

impl Snapshot<'_> {
    fn usage(&self, w: &Waiting) -> u64 {
        self.usage_ms.get(&w.key_id).copied().unwrap_or(0)
    }

    /// Round robin: of the routes that `eligible` requests wait for, the one
    /// whose last series is longest ago.
    fn next_route(&self, eligible: impl Fn(&Waiting) -> bool) -> Option<&str> {
        self.waiting
            .iter()
            .filter(|w| eligible(w))
            .min_by_key(|w| (self.served.iter().position(|r| *r == w.route).map_or(0, |i| i + 1), w.arrived_ms, w.seq))
            .map(|w| w.route.as_str())
    }

    /// The least recently busy key goes first, then arrival order. Age does
    /// not override this: under overload every request is old, and a key with
    /// a backlog would take the queue.
    fn next_on(&self, route: &str, eligible: impl Fn(&Waiting) -> bool) -> Option<&Waiting> {
        self.waiting
            .iter()
            .filter(|w| w.route == route && eligible(w))
            .min_by_key(|w| (self.usage(w), w.arrived_ms, w.seq))
    }

    fn outside_series(&self, w: &Waiting) -> bool {
        self.series.is_some_and(|(route, _)| w.route != route)
    }

    /// When the wait for another route ends the series. The clock starts when
    /// the request arrived, or with the series if that is later.
    fn timeout_ms(&self) -> Option<u64> {
        let (_, began) = self.series?;
        let first = self.waiting.iter().filter(|w| self.outside_series(w)).map(|w| w.arrived_ms).min()?;
        Some(first.max(began).saturating_add(self.deadline_ms))
    }

    /// The request of another key than the one that occupies the queue, of the
    /// least recently busy key.
    fn next_of_another_key(&self) -> Option<&Waiting> {
        let other = |w: &Waiting| w.key_id != self.occupied.key_id;
        let key = self.waiting.iter().filter(|w| other(w)).min_by_key(|w| (self.usage(w), w.arrived_ms, w.seq))?.key_id;
        let of_key = |w: &Waiting| w.key_id == key;
        // Its request for the current route, if it has one, saves a switch.
        self.series
            .and_then(|(route, _)| self.next_on(route, of_key))
            .or_else(|| self.next_route(of_key).and_then(|route| self.next_on(route, of_key)))
    }

    /// The waiting requests with priority, if others wait too.
    fn ahead(&self) -> Option<Vec<Waiting>> {
        let ahead: Vec<Waiting> = self.waiting.iter().filter(|w| w.priority).cloned().collect();
        (!ahead.is_empty() && ahead.len() < self.waiting.len()).then_some(ahead)
    }

    /// Until when the free slot waits for a follow-up to the series, if that
    /// holds a request back.
    pub fn held_until(&self) -> Option<u64> {
        let until = self.hold_until_ms.filter(|_| self.running == 0)?;
        if self.waiting.iter().any(|w| w.priority || !self.outside_series(w)) {
            return None;
        }
        let longest = self.waiting.iter().map(|w| w.arrived_ms).min()?;
        Some(until.min(longest.saturating_add(self.hold_max_wait_ms))).filter(|at| *at > self.now_ms)
    }

    /// The next `n` requests in the order they would run if no other came and
    /// each took no time.
    pub fn order(&self, n: usize) -> Vec<u64> {
        let mut waiting = self.waiting.to_vec();
        let mut series = self.series.map(|(route, began)| (route.to_string(), began));
        let mut served = self.served.to_vec();
        let mut occupied = self.occupied;
        let mut order = Vec::new();
        while order.len() < n {
            let next = pick(&Snapshot {
                waiting: &waiting,
                series: series.as_ref().map(|(route, began)| (route.as_str(), *began)),
                served: &served,
                running: 0,
                occupied,
                hold_until_ms: None,
                ..*self
            });
            let Some(i) = next.and_then(|(seq, _)| waiting.iter().position(|w| w.seq == seq)) else { break };
            let w = waiting.remove(i);
            order.push(w.seq);
            if occupied.key_id != w.key_id {
                occupied = Occupied { key_id: w.key_id, ms: 0 };
            }
            if series.as_ref().is_none_or(|(route, _)| *route != w.route) {
                served.retain(|r| *r != w.route);
                served.push(w.route.clone());
                series = Some((w.route, self.now_ms));
            }
        }
        order
    }

    /// The route that ends the current series next, and when at the latest.
    pub fn next_switch(&self) -> Option<(String, u64)> {
        if let Some(until) = self.held_until() {
            let (seq, _) = pick(&Snapshot { hold_until_ms: None, now_ms: until, ..*self })?;
            return self.waiting.iter().find(|w| w.seq == seq).map(|w| (w.route.clone(), until));
        }
        if let Some(ahead) = self.ahead() {
            let (seq, _) = pick(&Snapshot { waiting: &ahead, running: 0, ..*self })?;
            let next = ahead.iter().find(|w| w.seq == seq)?;
            if self.outside_series(next) {
                return Some((next.route.clone(), self.now_ms));
            }
        }
        let timeout = self.timeout_ms().zip(self.next_route(|w| self.outside_series(w)));
        let turn = self.next_of_another_key().filter(|w| self.outside_series(w)).map(|w| {
            let left = self.key_turn_ms.saturating_sub(self.occupied.ms);
            (self.now_ms.saturating_add(left), w.route.as_str())
        });
        timeout.into_iter().chain(turn).min_by_key(|(at, _)| *at).map(|(at, route)| (route.to_string(), at))
    }
}

/// The request to dispatch now, or `None` to keep waiting.
///
/// Requests for one route run as a series until none is left or a request for
/// another route has waited a deadline; then the routes with waiting requests
/// take turns. Within a route, the least recently busy key goes first. A key
/// that has occupied the queue for too long hands the next slot to another key,
/// also if that ends the series.
///
/// Requests with priority go before all others, under the same rules among
/// themselves. They too wait for the running requests. When one ends, the slot
/// is held for a moment for the next request of its route, which a client often
/// sends only once it has the answer.
///
/// A series ends only once its running requests have finished, so requests for
/// two routes never run together.
pub fn pick(s: &Snapshot) -> Option<(u64, Reason)> {
    if s.running >= s.limit || s.held_until().is_some() {
        return None;
    }
    if let Some(ahead) = s.ahead() {
        let (seq, reason) = pick(&Snapshot { waiting: &ahead, ..*s })?;
        let cuts_in = reason != Reason::Series && s.waiting.iter().any(|w| !s.outside_series(w));
        return Some((seq, if cuts_in { Reason::Priority } else { reason }));
    }
    let current = s.series.map(|(route, _)| route);
    let timed_out = s.timeout_ms().is_some_and(|at| s.now_ms > at);
    let (route, reason) = if timed_out {
        (s.next_route(|w| s.outside_series(w))?, Reason::Timeout)
    } else if let Some(route) = current.filter(|r| s.waiting.iter().any(|w| w.route == **r)) {
        (route, Reason::Series)
    } else {
        (s.next_route(|_| true)?, if current.is_some() { Reason::Empty } else { Reason::Series })
    };
    let mut chosen = (s.next_on(route, |_| true)?, reason);

    if chosen.0.key_id == s.occupied.key_id && s.occupied.ms >= s.key_turn_ms {
        if let Some(w) = s.next_of_another_key() {
            chosen = (w, if s.outside_series(w) { Reason::KeyTurn } else { Reason::Series });
        }
    }
    let (w, reason) = chosen;
    (s.running == 0 || !s.outside_series(w)).then_some((w.seq, reason))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(seq: u64, key_id: i64, route: &str, arrived_ms: u64) -> Waiting {
        Waiting { seq, key_id, route: route.into(), arrived_ms, priority: false }
    }

    fn first(seq: u64, key_id: i64, route: &str, arrived_ms: u64) -> Waiting {
        Waiting { priority: true, ..w(seq, key_id, route, arrived_ms) }
    }

    struct S {
        waiting: Vec<Waiting>,
        series: Option<(&'static str, u64)>,
        served: Vec<&'static str>,
        running: usize,
        limit: usize,
        usage: HashMap<i64, u64>,
        occupied: Occupied,
        now: u64,
        hold_until: Option<u64>,
    }

    impl S {
        fn new(waiting: Vec<Waiting>, route: Option<&'static str>, now: u64) -> S {
            S {
                waiting,
                series: route.map(|r| (r, 0)),
                served: route.into_iter().collect(),
                running: 0,
                limit: 1,
                usage: HashMap::new(),
                occupied: Occupied::default(),
                now,
                hold_until: None,
            }
        }
        fn with<R>(&self, f: impl Fn(&Snapshot) -> R) -> R {
            f(&Snapshot {
                waiting: &self.waiting,
                series: self.series,
                served: &self.served.iter().map(|r| r.to_string()).collect::<Vec<_>>(),
                running: self.running,
                limit: self.limit,
                usage_ms: &self.usage,
                occupied: self.occupied,
                now_ms: self.now,
                deadline_ms: 30_000,
                key_turn_ms: 60_000,
                hold_until_ms: self.hold_until,
                hold_max_wait_ms: 120_000,
            })
        }
        fn pick(&self) -> Option<(u64, Reason)> {
            self.with(pick)
        }
        fn next_switch(&self) -> Option<(String, u64)> {
            self.with(|s| s.next_switch())
        }
    }

    #[test]
    fn a_series_goes_on_past_an_older_request() {
        let s = S::new(vec![w(1, 1, "B", 0), w(2, 1, "A", 5)], Some("A"), 10);
        assert_eq!(s.pick(), Some((2, Reason::Series)));
    }

    #[test]
    fn a_series_without_requests_ends_at_once() {
        assert_eq!(S::new(vec![w(1, 1, "B", 5)], Some("A"), 5).pick(), Some((1, Reason::Empty)));
    }

    #[test]
    fn a_timeout_ends_the_series() {
        let mut s = S::new(vec![w(1, 1, "B", 0), w(2, 1, "A", 0)], Some("A"), 30_000);
        assert_eq!(s.pick(), Some((2, Reason::Series)));
        s.now = 30_001;
        assert_eq!(s.pick(), Some((1, Reason::Timeout)));
    }

    #[test]
    fn a_new_series_gets_a_full_deadline() {
        // B's requests are old, but A took over only at 100 s.
        let mut s = S::new(vec![w(1, 1, "B", 0), w(2, 1, "A", 10)], Some("A"), 110_000);
        s.series = Some(("A", 100_000));
        assert_eq!(s.pick(), Some((2, Reason::Series)));
        s.now = 130_001;
        assert_eq!(s.pick(), Some((1, Reason::Timeout)));
    }

    #[test]
    fn routes_take_turns() {
        // C waits longest, but it had its turn after B.
        let mut s = S::new(vec![w(1, 1, "C", 0), w(2, 1, "B", 9)], Some("A"), 10);
        s.served = vec!["B", "C", "A"];
        assert_eq!(s.pick(), Some((2, Reason::Empty)));
        s.waiting.push(w(3, 1, "new", 10));
        assert_eq!(s.pick(), Some((3, Reason::Empty)), "a route without a turn yet goes first");
    }

    #[test]
    fn a_timeout_hands_over_to_the_next_route_in_turn() {
        let mut s = S::new(vec![w(1, 1, "C", 0), w(2, 1, "B", 20_000), w(3, 1, "A", 1)], Some("A"), 31_000);
        s.served = vec!["B", "C", "A"];
        assert_eq!(s.pick(), Some((2, Reason::Timeout)));
    }

    #[test]
    fn the_first_request_starts_a_series() {
        assert_eq!(S::new(vec![w(1, 1, "B", 3), w(2, 1, "A", 1)], None, 5).pick(), Some((2, Reason::Series)));
        assert_eq!(S::new(vec![], Some("A"), 5).pick(), None);
    }

    #[test]
    fn the_least_busy_key_goes_first_within_a_route() {
        let mut waiting: Vec<Waiting> = (0..50).map(|i| w(i, 1, "A", i)).collect();
        waiting.push(w(100, 2, "A", 1_000));
        let mut s = S::new(waiting, Some("A"), 120_000);
        s.usage.insert(1, 10_000);
        assert_eq!(s.pick(), Some((100, Reason::Series)));
        s.usage.insert(2, 10_000);
        assert_eq!(s.pick(), Some((0, Reason::Series)), "then by arrival");
    }

    #[test]
    fn a_key_that_occupied_the_queue_hands_over() {
        let mut s = S::new(vec![w(1, 1, "A", 0), w(2, 2, "B", 100)], Some("A"), 200);
        s.occupied = Occupied { key_id: 1, ms: 59_999 };
        assert_eq!(s.pick(), Some((1, Reason::Series)));
        s.occupied.ms = 60_000;
        assert_eq!(s.pick(), Some((2, Reason::KeyTurn)));
        s.waiting[1].key_id = 1;
        assert_eq!(s.pick(), Some((1, Reason::Series)), "with no other key waiting it goes on");
    }

    #[test]
    fn a_key_turn_stays_on_the_route_if_it_can() {
        let mut s = S::new(vec![w(1, 1, "A", 0), w(2, 2, "B", 100), w(3, 2, "A", 150)], Some("A"), 200);
        s.occupied = Occupied { key_id: 1, ms: 60_000 };
        s.usage.insert(2, 90_000);
        assert_eq!(s.pick(), Some((3, Reason::Series)));
    }

    #[test]
    fn a_series_ends_only_after_its_running_requests() {
        let mut s = S::new(vec![w(1, 1, "B", 0), w(2, 1, "A", 5)], Some("A"), 10);
        s.running = 1;
        assert_eq!(s.pick(), None, "full");
        s.limit = 2;
        assert_eq!(s.pick(), Some((2, Reason::Series)));
        s.now = 40_000;
        assert_eq!(s.pick(), None, "no new ones once a switch is due");
        s.now = 10;
        s.occupied = Occupied { key_id: 1, ms: 60_000 };
        s.waiting[0].key_id = 2;
        assert_eq!(s.pick(), None);
        s.running = 0;
        assert_eq!(s.pick(), Some((1, Reason::KeyTurn)));
    }

    #[test]
    fn priority_goes_before_the_series_and_older_requests() {
        let mut s = S::new(vec![w(1, 1, "A", 0), w(2, 1, "B", 0), first(3, 1, "C", 9)], Some("A"), 40_000);
        assert_eq!(s.next_switch(), Some(("C".into(), 40_000)));
        assert_eq!(s.pick(), Some((3, Reason::Priority)));
        s.now = 20_000;
        s.waiting.push(first(4, 1, "A", 10));
        assert_eq!(s.pick(), Some((4, Reason::Series)), "among them the series goes on");
        s.waiting = vec![w(2, 1, "B", 0), first(3, 1, "C", 9)];
        assert_eq!(s.pick(), Some((3, Reason::Empty)), "no series was cut short");
    }

    #[test]
    fn priority_goes_before_another_keys_turn() {
        let mut s = S::new(vec![first(1, 1, "A", 0), w(2, 2, "A", 0)], Some("A"), 200);
        s.occupied = Occupied { key_id: 1, ms: 60_000 };
        assert_eq!(s.pick(), Some((1, Reason::Series)));
        s.waiting.push(first(3, 2, "A", 5));
        assert_eq!(s.pick(), Some((3, Reason::Series)), "keys with priority take turns");
    }

    #[test]
    fn priority_waits_for_running_requests() {
        let mut s = S::new(vec![w(1, 1, "A", 0), first(2, 1, "B", 5)], Some("A"), 10);
        s.running = 1;
        assert_eq!(s.pick(), None, "full");
        s.limit = 2;
        assert_eq!(s.pick(), None, "no new one of the series starts either");
        s.waiting[1].route = "A".into();
        assert_eq!(s.pick(), Some((2, Reason::Series)));
    }

    #[test]
    fn the_next_switch_is_the_earlier_of_timeout_and_key_turn() {
        let mut s = S::new(vec![w(1, 1, "B", 5_000)], Some("A"), 10_000);
        assert_eq!(s.next_switch(), Some(("B".into(), 35_000)));
        s.waiting.push(w(2, 2, "C", 6_000));
        s.occupied = Occupied { key_id: 1, ms: 50_000 };
        assert_eq!(s.next_switch(), Some(("C".into(), 20_000)));
        s.waiting = vec![w(1, 1, "A", 0)];
        assert_eq!(s.next_switch(), None);
    }

    #[test]
    fn a_held_slot_waits_for_the_series_or_priority() {
        let mut s = S::new(vec![w(1, 1, "B", 40_000)], Some("A"), 100_000);
        s.occupied = Occupied { key_id: 1, ms: 90_000 };
        s.hold_until = Some(103_000);
        assert_eq!(s.pick(), None, "neither the timeout nor the key's turn ends it");
        assert_eq!(s.next_switch(), Some(("B".into(), 103_000)));
        s.waiting.push(w(2, 2, "A", 100_000));
        assert_eq!(s.with(|s| s.held_until()), None, "a request of the series can go");
        s.waiting[1] = first(2, 2, "C", 100_000);
        assert_eq!(s.pick(), Some((2, Reason::Empty)), "priority goes at once, whatever the route");
        s.waiting.pop();
        s.now = 103_000;
        assert_eq!(s.pick(), Some((1, Reason::Timeout)));
    }

    #[test]
    fn a_request_is_held_back_only_so_long() {
        let mut s = S::new(vec![w(1, 1, "B", 0), w(2, 1, "B", 110_000)], Some("A"), 119_000);
        s.hold_until = Some(122_000);
        assert_eq!(s.with(|s| s.held_until()), Some(120_000));
        s.now = 120_000;
        assert_eq!(s.pick(), Some((1, Reason::Timeout)));
    }

    #[test]
    fn the_order_follows_the_rules() {
        let mut waiting = vec![w(1, 1, "a", 0), w(2, 1, "b", 0), w(3, 1, "a", 0), first(4, 1, "c", 5)];
        let usage_ms = HashMap::new();
        let served = ["a".to_string()];
        let order = |waiting: &[Waiting], n| {
            Snapshot {
                waiting,
                series: Some(("a", 0)),
                served: &served,
                running: 1,
                limit: 1,
                usage_ms: &usage_ms,
                occupied: Occupied::default(),
                now_ms: 10,
                deadline_ms: 1_000,
                key_turn_ms: 1_000,
                hold_until_ms: Some(500),
                hold_max_wait_ms: 1_000,
            }
            .order(n)
        };
        assert_eq!(order(&waiting, 9), [4, 2, 1, 3], "priority ends the series of a, so b has its turn");
        assert_eq!(order(&waiting, 2), [4, 2]);
        waiting.pop();
        assert_eq!(order(&waiting, 9), [1, 3, 2]);
    }
}
