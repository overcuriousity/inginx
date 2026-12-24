//! The scheduling decision, as a pure function of what is waiting and running.

use super::Rules;
use std::collections::HashMap;

/// A request waiting for a slot.
#[derive(Debug, Clone)]
pub struct Waiting {
    pub seq: u64,
    pub key_id: i64,
    /// The backend's model name; `""` for a request that names none.
    pub model: String,
    pub arrived_ms: u64,
}

pub struct Snapshot<'a> {
    pub waiting: &'a [Waiting],
    pub rules: &'a Rules,
    /// Running requests per model.
    pub running: &'a HashMap<String, usize>,
    /// Models the backend probably still holds. A guess from what was sent to
    /// it: it decides who goes first, never whether a request may run.
    pub loaded: &'a [String],
    /// Compute time per key within the fairness window.
    pub usage_ms: &'a HashMap<i64, u64>,
    /// When each model last lost its place to another.
    pub lost_at_ms: &'a HashMap<String, u64>,
    pub now_ms: u64,
    /// How long a model's oldest request may wait before it forces a switch.
    pub deadline_ms: u64,
    /// When the last request of a model that costs something ended.
    pub last_done_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    /// The request to dispatch now.
    Run(u64),
    /// Nothing yet, but time alone changes that: decide again at this time.
    WaitUntil(u64),
    /// Nothing until a request arrives or ends.
    Nothing,
}

impl Snapshot<'_> {
    fn running(&self, model: &str) -> usize {
        self.running.get(model).copied().unwrap_or(0)
    }

    /// Whether the running models, `model` and `reserved` fit side by side.
    fn fits(&self, model: &str, reserved: Option<&str>) -> bool {
        let mut models: Vec<&str> = self.running.iter().filter(|(_, n)| **n > 0).map(|(m, _)| m.as_str()).collect();
        for m in [Some(model), reserved].into_iter().flatten() {
            if !models.contains(&m) {
                models.push(m);
            }
        }
        models.iter().map(|m| self.rules.cost(m)).fold(0, u64::saturating_add) <= self.rules.capacity()
    }

    /// Whether loading `model` pushes out another.
    fn swaps(&self, model: &str) -> bool {
        let loaded = self.loaded.iter().map(|m| self.rules.cost(m)).fold(0, u64::saturating_add);
        loaded.saturating_add(self.rules.cost(model)) > self.rules.capacity()
    }

    /// When the wait of `oldest`, the oldest request of its model, forces a
    /// switch. The clock starts when it arrived, or when its model last lost
    /// its place if that is later: a model that just took over keeps it for a
    /// deadline, so two backlogs never swap models on every request.
    fn due_ms(&self, oldest: &Waiting) -> u64 {
        let since = oldest.arrived_ms.max(self.lost_at_ms.get(&oldest.model).copied().unwrap_or(0));
        since.saturating_add(self.deadline_ms)
    }

    fn is_loaded(&self, model: &str) -> bool {
        self.loaded.iter().any(|m| m == model) || self.running(model) > 0
    }

    /// Each model's oldest waiting request, without models that cost nothing.
    fn oldest(&self) -> HashMap<&str, &Waiting> {
        let mut oldest: HashMap<&str, &Waiting> = HashMap::new();
        for w in self.waiting.iter().filter(|w| self.rules.cost(&w.model) > 0) {
            let e = oldest.entry(w.model.as_str()).or_insert(w);
            if (w.arrived_ms, w.seq) < (e.arrived_ms, e.seq) {
                *e = w;
            }
        }
        oldest
    }

    /// The model whose wait forces a switch next, and when.
    pub fn next_switch(&self) -> Option<(String, u64)> {
        self.oldest()
            .into_iter()
            .filter(|(m, _)| !self.is_loaded(m))
            .map(|(m, w)| (self.due_ms(w), w.seq, m))
            .min()
            .map(|(due, _, m)| (m.to_string(), due))
    }

    /// The key with the least recent compute time goes first, then arrival
    /// order. Age does not override this: under overload every request is old,
    /// and a key with a backlog would take the backend. A heavy key is not
    /// starved either: its usage ages out of the window.
    fn fairest<'w>(&self, waiting: impl Iterator<Item = &'w Waiting>) -> Option<u64> {
        waiting.min_by_key(|w| (self.usage_ms.get(&w.key_id).copied().unwrap_or(0), w.arrived_ms, w.seq)).map(|w| w.seq)
    }
}

/// Decides what the backend does next.
///
/// The order keeps model swaps rare: requests for loaded models go first, then
/// a model that can be loaded without pushing out another, and last the one
/// waiting longest. Before that last step the backend may stay idle for a
/// moment, see `Rules::linger_ms`. Once a model that is not loaded has waited a
/// deadline, it goes next, and nothing starts that would keep it from fitting.
///
/// A backend that may run several requests at once runs different models
/// together only if they fit side by side.
///
/// Models that cost nothing run beside all this, bound only by their own limit.
pub fn pick(s: &Snapshot) -> Pick {
    let has_place = |m: &str| s.running(m) < s.rules.model_limit(m);

    let auxiliary = s.waiting.iter().filter(|w| s.rules.cost(&w.model) == 0 && has_place(&w.model));
    if let Some(seq) = s.fairest(auxiliary) {
        return Pick::Run(seq);
    }

    let running: usize = s.running.iter().filter(|(m, _)| s.rules.cost(m) > 0).map(|(_, n)| n).sum();
    if running >= s.rules.limit() {
        return Pick::Nothing;
    }

    let oldest = s.oldest();
    let longest = |filter: &dyn Fn(&str) -> bool| {
        oldest.iter().filter(|(m, _)| filter(m)).min_by_key(|(_, w)| (w.arrived_ms, w.seq)).map(|(m, _)| *m)
    };
    let run = |model: &str| s.fairest(s.waiting.iter().filter(|w| w.model == model)).map_or(Pick::Nothing, Pick::Run);

    let overdue = longest(&|m| !s.is_loaded(m) && s.now_ms > s.due_ms(oldest[m]));
    if let Some(m) = overdue.filter(|m| s.fits(m, None)) {
        return run(m);
    }

    let may_run = |m: &str| has_place(m) && s.fits(m, overdue);
    let loaded = s.waiting.iter().filter(|w| oldest.contains_key(w.model.as_str()) && s.is_loaded(&w.model));
    if let Some(seq) = s.fairest(loaded.filter(|w| may_run(&w.model))) {
        return Pick::Run(seq);
    }
    if let Some(m) = longest(&|m| may_run(m) && !s.swaps(m)) {
        return run(m);
    }
    let Some(m) = longest(&may_run) else { return Pick::Nothing };
    match s.last_done_ms.map(|done| done + s.rules.linger_ms()).filter(|until| s.now_ms < *until) {
        // Whichever comes first: the end of the pause or of someone's patience.
        Some(until) => Pick::WaitUntil(s.next_switch().map_or(until, |(_, due)| until.min(due + 1))),
        None => run(m),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::ModelRule;

    impl Pick {
        fn seq(self) -> Option<u64> {
            match self {
                Pick::Run(seq) => Some(seq),
                _ => None,
            }
        }
    }

    fn w(seq: u64, key_id: i64, model: &str, arrived_ms: u64) -> Waiting {
        Waiting { seq, key_id, model: model.into(), arrived_ms }
    }

    struct S {
        waiting: Vec<Waiting>,
        hot: Option<&'static str>,
        running_model: Option<&'static str>,
        running: usize,
        limit: usize,
        usage: HashMap<i64, u64>,
        lost_at: HashMap<String, u64>,
        now: u64,
    }

    impl S {
        fn new(waiting: Vec<Waiting>, hot: Option<&'static str>, now: u64) -> S {
            S {
                waiting,
                hot,
                running_model: None,
                running: 0,
                limit: 1,
                usage: HashMap::new(),
                lost_at: HashMap::new(),
                now,
            }
        }
        fn pick(&self) -> Option<u64> {
            pick(&Snapshot {
                waiting: &self.waiting,
                rules: &Rules::limit_only(self.limit as u32),
                running: &self.running_model.map(|m| (m.to_string(), self.running)).into_iter().collect(),
                loaded: &self.hot.map(str::to_string).into_iter().collect::<Vec<_>>(),
                usage_ms: &self.usage,
                lost_at_ms: &self.lost_at,
                now_ms: self.now,
                deadline_ms: 30_000,
                last_done_ms: None,
            })
            .seq()
        }
    }

    #[test]
    fn stays_on_the_hot_model() {
        assert_eq!(S::new(vec![w(1, 1, "B", 0), w(2, 1, "A", 5)], Some("A"), 10).pick(), Some(2));
    }

    #[test]
    fn switches_when_another_model_is_overdue() {
        assert_eq!(S::new(vec![w(1, 1, "B", 0), w(2, 1, "A", 40_000)], Some("A"), 40_001).pick(), Some(1));
    }

    #[test]
    fn first_in_line_is_the_oldest_not_the_fairest() {
        // B's oldest request (key 1) makes B overdue, though key 2's request
        // for B is recent; within B, the fairer key then goes first.
        let mut s = S::new(vec![w(1, 1, "B", 0), w(2, 2, "B", 20_000), w(3, 3, "A", 25_000)], Some("A"), 31_000);
        s.usage.insert(1, 9_000);
        assert_eq!(s.pick(), Some(2));
    }

    #[test]
    fn idle_hot_model_takes_longest_waiting() {
        assert_eq!(S::new(vec![w(1, 1, "C", 5), w(2, 1, "B", 1)], Some("A"), 10).pick(), Some(2));
    }

    #[test]
    fn least_compute_time_goes_first() {
        let mut s = S::new(vec![w(1, 1, "A", 0), w(2, 2, "A", 1)], Some("A"), 2);
        s.usage.insert(1, 10_000);
        s.usage.insert(2, 1_000);
        assert_eq!(s.pick(), Some(2));
    }

    #[test]
    fn heavy_backlog_does_not_starve_a_light_key() {
        // Everything is long overdue: key 1 queued a backlog, key 2 one request.
        let mut waiting: Vec<Waiting> = (0..50).map(|i| w(i, 1, "A", i)).collect();
        waiting.push(w(100, 2, "A", 1_000));
        let mut s = S::new(waiting, Some("A"), 120_000);
        s.usage.insert(1, 10_000);
        assert_eq!(s.pick(), Some(100));
    }

    #[test]
    fn a_new_hot_model_keeps_the_gpu_for_a_deadline() {
        // Both backlogs are overdue; B just took over from A at 100 s.
        let mut s = S::new(vec![w(1, 1, "A", 0), w(2, 1, "B", 10)], Some("B"), 110_000);
        s.lost_at.insert("A".into(), 100_000);
        assert_eq!(s.pick(), Some(2), "B keeps the GPU");
        s.now = 131_000;
        assert_eq!(s.pick(), Some(1), "A gets it back after the deadline");
    }

    #[test]
    fn drains_before_switching() {
        let mut s = S::new(vec![w(1, 1, "B", 0)], Some("A"), 10);
        s.running_model = Some("A");
        s.running = 1;
        s.limit = 2;
        assert_eq!(s.pick(), None);
        s.now = 40_000;
        assert_eq!(s.pick(), None);
    }

    #[test]
    fn no_new_hot_requests_once_a_switch_is_due() {
        let mut s = S::new(vec![w(1, 1, "B", 0), w(2, 1, "A", 39_990)], Some("A"), 40_000);
        s.running_model = Some("A");
        s.running = 1;
        s.limit = 2;
        assert_eq!(s.pick(), None);
    }

    #[test]
    fn full_backend_waits() {
        let mut s = S::new(vec![w(1, 1, "A", 0)], Some("A"), 1);
        s.running_model = Some("A");
        s.running = 1;
        assert_eq!(s.pick(), None);
    }

    #[test]
    fn cold_start_picks_oldest() {
        assert_eq!(S::new(vec![w(1, 1, "B", 3), w(2, 1, "A", 1)], None, 5).pick(), Some(2));
    }

    #[test]
    fn within_a_key_arrival_order_holds() {
        assert_eq!(S::new(vec![w(2, 1, "A", 4), w(1, 1, "A", 2)], Some("A"), 5).pick(), Some(1));
    }

    /// Capacity 10: big 7, small 2, tiny 1, odd 6, cpu 0. `unknown` has no cost.
    struct Shared {
        rules: Rules,
        waiting: Vec<Waiting>,
        running: Vec<(&'static str, usize)>,
        loaded: Vec<&'static str>,
        usage: HashMap<i64, u64>,
        now: u64,
        last_done: Option<u64>,
    }

    impl Shared {
        fn new(waiting: Vec<Waiting>, running: &[(&'static str, usize)], loaded: &[&'static str]) -> Shared {
            let models = [("big", 7), ("small", 2), ("tiny", 1), ("odd", 6), ("cpu", 0)]
                .map(|(m, cost)| (m.to_string(), ModelRule { cost: Some(cost), max_concurrent: Some(1) }));
            Shared {
                rules: Rules { max_concurrent: Some(8), capacity: Some(10), models: models.into(), ..Rules::default() },
                waiting,
                running: running.to_vec(),
                loaded: loaded.to_vec(),
                usage: HashMap::new(),
                now: 100,
                last_done: None,
            }
        }
        fn pick(&self) -> Option<u64> {
            self.decide().seq()
        }
        fn decide(&self) -> Pick {
            pick(&Snapshot {
                waiting: &self.waiting,
                rules: &self.rules,
                running: &self.running.iter().map(|(m, n)| (m.to_string(), *n)).collect(),
                loaded: &self.loaded.iter().map(|m| m.to_string()).collect::<Vec<_>>(),
                usage_ms: &self.usage,
                lost_at_ms: &HashMap::new(),
                now_ms: self.now,
                deadline_ms: 30_000,
                last_done_ms: self.last_done,
            })
        }
    }

    #[test]
    fn a_model_that_fits_runs_beside_the_running_one() {
        let s = Shared::new(vec![w(1, 1, "small", 0)], &[("big", 1)], &["big", "small"]);
        assert_eq!(s.pick(), Some(1));
        let s = Shared::new(vec![w(1, 1, "odd", 0)], &[("big", 1)], &["big"]);
        assert_eq!(s.pick(), None, "7 + 6 is more than 10");
    }

    #[test]
    fn a_full_model_waits_and_others_pass_it() {
        let s = Shared::new(vec![w(1, 1, "big", 0), w(2, 1, "small", 5)], &[("big", 1)], &["big", "small"]);
        assert_eq!(s.pick(), Some(2));
    }

    #[test]
    fn loaded_models_go_before_an_older_request() {
        let s = Shared::new(vec![w(1, 1, "odd", 0), w(2, 1, "small", 50)], &[], &["big", "small"]);
        assert_eq!(s.pick(), Some(2));
    }

    #[test]
    fn a_model_that_pushes_out_none_goes_before_a_swap() {
        let mut s = Shared::new(vec![w(1, 1, "odd", 0), w(2, 1, "small", 50)], &[], &["big"]);
        assert_eq!(s.pick(), Some(2), "7 + 2 fit, 7 + 6 do not");
        s.now = 40_000;
        assert_eq!(s.pick(), Some(1), "but not past the deadline");
    }

    #[test]
    fn a_pause_before_a_swap_lets_a_follow_up_come_first() {
        let mut s = Shared::new(vec![w(1, 1, "odd", 0)], &[], &["big"]);
        s.last_done = Some(100);
        s.rules.linger_ms = Some(0);
        assert_eq!(s.decide(), Pick::Run(1), "0 turns it off");
        s.rules.linger_ms = Some(2_000);
        assert_eq!(s.decide(), Pick::WaitUntil(2_100));
        s.now = 2_100;
        assert_eq!(s.decide(), Pick::Run(1));

        s.now = 500;
        s.waiting = vec![w(1, 1, "small", 0)];
        assert_eq!(s.decide(), Pick::Run(1), "small pushes out none");

        s.waiting = vec![w(1, 1, "odd", 0)];
        s.last_done = Some(29_500);
        s.now = 29_600;
        assert_eq!(s.decide(), Pick::WaitUntil(30_001), "the pause never outlasts the deadline");
        s.now = 30_001;
        assert_eq!(s.decide(), Pick::Run(1));
    }

    #[test]
    fn one_request_at_a_time_holds_for_models_that_fit_together() {
        let mut s = Shared::new(vec![w(1, 1, "small", 0)], &[("big", 1)], &["big", "small"]);
        s.rules.max_concurrent = Some(1);
        assert_eq!(s.pick(), None);
    }

    #[test]
    fn an_overdue_model_keeps_its_way_clear() {
        let waiting = vec![w(1, 1, "odd", 0), w(2, 1, "small", 39_000), w(3, 1, "big", 39_000)];
        let mut s = Shared::new(waiting, &[("tiny", 1)], &["big", "small", "tiny"]);
        s.now = 40_000;
        assert_eq!(s.pick(), Some(1), "it fits beside tiny");
        s.running = vec![("big", 1)];
        assert_eq!(s.pick(), None, "small would hold up odd: 7 + 2 + 6");
        s.running = vec![];
        s.rules.models.get_mut("odd").unwrap().cost = Some(8);
        s.running = vec![("small", 1), ("tiny", 1)];
        assert_eq!(s.pick(), None, "neither big nor a second small may start");
    }

    #[test]
    fn a_model_that_costs_nothing_never_waits_for_the_others() {
        let mut s = Shared::new(vec![w(1, 1, "odd", 0), w(2, 1, "cpu", 39_000)], &[("big", 1)], &["big"]);
        s.now = 40_000;
        s.rules.max_concurrent = Some(1);
        assert_eq!(s.pick(), Some(2));
        s.running.push(("cpu", 1));
        assert_eq!(s.pick(), None, "its own limit still counts");
    }

    #[test]
    fn a_running_auxiliary_model_takes_no_place() {
        let mut s = Shared::new(vec![w(1, 1, "big", 0)], &[("cpu", 1)], &[]);
        s.rules.max_concurrent = Some(1);
        assert_eq!(s.pick(), Some(1));
    }

    #[test]
    fn a_model_without_a_cost_runs_alone() {
        assert_eq!(Shared::new(vec![w(1, 1, "unknown", 0)], &[("tiny", 1)], &["tiny"]).pick(), None);
        assert_eq!(Shared::new(vec![w(1, 1, "tiny", 0)], &[("unknown", 1)], &["unknown"]).pick(), None);
        assert_eq!(Shared::new(vec![w(1, 1, "unknown", 0)], &[], &["tiny"]).pick(), Some(1));
    }

    #[test]
    fn the_backend_limit_counts_all_models() {
        let mut s = Shared::new(vec![w(1, 1, "small", 0)], &[("big", 1), ("tiny", 1)], &["big", "tiny", "small"]);
        s.rules.max_concurrent = Some(2);
        assert_eq!(s.pick(), None);
    }

    #[test]
    fn fairness_spans_the_loaded_models() {
        let mut s = Shared::new(vec![w(1, 1, "big", 0), w(2, 2, "small", 5)], &[], &["big", "small"]);
        s.usage.insert(1, 10_000);
        assert_eq!(s.pick(), Some(2));
    }

    /// The decision before models had costs, kept to show that a backend with
    /// only a concurrency limit is scheduled as it was then.
    fn pick_one_model_at_a_time(s: &S) -> Option<u64> {
        if s.running >= s.limit {
            return None;
        }
        let current = if s.running > 0 { s.running_model } else { s.hot };
        let overdue = |w: &Waiting| {
            let since = w.arrived_ms.max(s.lost_at.get(&w.model).copied().unwrap_or(0));
            s.now.saturating_sub(since) > 30_000
        };
        let mut oldest: HashMap<&str, &Waiting> = HashMap::new();
        for w in &s.waiting {
            let e = oldest.entry(w.model.as_str()).or_insert(w);
            if (w.arrived_ms, w.seq) < (e.arrived_ms, e.seq) {
                *e = w;
            }
        }
        let longest = |filter: &dyn Fn(&str) -> bool| {
            oldest.iter().filter(|(m, _)| filter(m)).min_by_key(|(_, w)| (w.arrived_ms, w.seq)).map(|(m, _)| *m)
        };
        let target = longest(&|m| Some(m) != current && oldest.get(m).is_some_and(|w| overdue(w)))
            .or_else(|| current.filter(|c| oldest.contains_key(c)))
            .or_else(|| longest(&|_| true))?;
        if Some(target) != current && s.running > 0 {
            return None;
        }
        s.waiting
            .iter()
            .filter(|w| w.model == target)
            .min_by_key(|w| (s.usage.get(&w.key_id).copied().unwrap_or(0), w.arrived_ms, w.seq))
            .map(|w| w.seq)
    }

    #[test]
    fn with_only_a_limit_nothing_changes() {
        // A small generator: the same cases on every run.
        let mut state = 7u64;
        let mut next = |n: u64| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) % n
        };
        let names = ["A", "B", "C"];
        let mut dispatched = 0;
        for _ in 0..20_000 {
            let now = 100_000;
            let waiting =
                (0..next(6)).map(|seq| w(seq, next(3) as i64, names[next(3) as usize], now - next(60_000))).collect();
            let hot = (next(5) > 0).then(|| names[next(3) as usize]);
            let mut s = S::new(waiting, hot, now);
            s.limit = 1 + next(3) as usize;
            if hot.is_some() {
                s.running = next(s.limit as u64 + 1) as usize;
                s.running_model = hot.filter(|_| s.running > 0);
            }
            for m in names {
                if next(3) == 0 {
                    s.lost_at.insert(m.into(), now - next(60_000));
                }
            }
            for key in 0..3 {
                s.usage.insert(key, next(3) * 1_000);
            }
            let before = pick_one_model_at_a_time(&s);
            assert_eq!(s.pick(), before, "{:?} hot {hot:?} running {} of {}", s.waiting, s.running, s.limit);
            dispatched += before.is_some() as usize;
        }
        assert!(dispatched > 1_000, "the cases must not all be idle");
    }
}
