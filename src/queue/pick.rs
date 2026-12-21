//! The scheduling decision, as a pure function of what is waiting and running.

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
    /// The model last dispatched to the backend: the one in VRAM.
    pub hot: Option<&'a str>,
    /// The model of the requests running now, if any.
    pub running_model: Option<&'a str>,
    pub running: usize,
    pub limit: usize,
    /// Compute time per key over the fairness window.
    pub usage_ms: &'a HashMap<i64, u64>,
    pub now_ms: u64,
    /// How long a model's oldest request may wait before it forces a switch,
    /// and how long any request may wait before age beats usage.
    pub deadline_ms: u64,
}

/// The request to dispatch now, or `None` to keep waiting.
///
/// Stays on the hot model while it has work, unless another model's oldest
/// request is overdue; then switches to the model waiting longest, but only
/// once the running requests have finished, so two models never share the
/// GPU. Within a model, overdue requests go first, then the key with the
/// least recent compute time.
pub fn pick(s: &Snapshot) -> Option<u64> {
    if s.running >= s.limit {
        return None;
    }
    let current = if s.running > 0 { s.running_model } else { s.hot };
    let overdue = |w: &Waiting| s.now_ms.saturating_sub(w.arrived_ms) > s.deadline_ms;

    // Each model's oldest waiting request.
    let mut oldest: HashMap<&str, &Waiting> = HashMap::new();
    for w in s.waiting {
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

    let candidates = s.waiting.iter().filter(|w| w.model == target);
    let late = candidates.clone().filter(|w| overdue(w)).min_by_key(|w| (w.arrived_ms, w.seq));
    let chosen = late.or_else(|| {
        candidates.min_by_key(|w| (s.usage_ms.get(&w.key_id).copied().unwrap_or(0), w.arrived_ms, w.seq))
    })?;
    Some(chosen.seq)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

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
        now: u64,
    }

    impl S {
        fn new(waiting: Vec<Waiting>, hot: Option<&'static str>, now: u64) -> S {
            S { waiting, hot, running_model: None, running: 0, limit: 1, usage: HashMap::new(), now }
        }
        fn pick(&self) -> Option<u64> {
            pick(&Snapshot {
                waiting: &self.waiting,
                hot: self.hot,
                running_model: self.running_model,
                running: self.running,
                limit: self.limit,
                usage_ms: &self.usage,
                now_ms: self.now,
                deadline_ms: 30_000,
            })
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
        let mut s = S::new(vec![w(1, 1, "B", 0), w(2, 2, "B", 39_000), w(3, 3, "A", 39_500)], Some("A"), 31_000);
        s.usage.insert(1, 9_000);
        assert_eq!(s.pick(), Some(1));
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
    fn age_beats_usage() {
        let mut s = S::new(vec![w(1, 1, "A", 0), w(2, 2, "A", 31_000)], Some("A"), 31_001);
        s.usage.insert(1, 10_000);
        assert_eq!(s.pick(), Some(1));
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
}
