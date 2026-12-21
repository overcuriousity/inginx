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
    /// When each model last lost the GPU to another.
    pub lost_at_ms: &'a HashMap<String, u64>,
    pub now_ms: u64,
    /// How long a model's oldest request may wait before it forces a switch,
    /// and how long any request may wait before age beats usage.
    pub deadline_ms: u64,
}

/// The request to dispatch now, or `None` to keep waiting.
///
/// Stays on the hot model while it has work, unless another model is overdue:
/// its oldest request has waited a deadline, counted from when it last lost
/// the GPU if that is later. Then switches to the model waiting longest, but
/// only once the running requests have finished, so two models never share
/// the GPU. Within a model, the key with the least recent compute time goes
/// first.
pub fn pick(s: &Snapshot) -> Option<u64> {
    if s.running >= s.limit {
        return None;
    }
    let current = if s.running > 0 { s.running_model } else { s.hot };
    // A model's switch clock starts at its oldest request, or when it last
    // lost the GPU if that is later: a model that just took over keeps it for
    // a deadline, so two backlogs never swap models on every request.
    let overdue = |w: &Waiting| {
        let since = w.arrived_ms.max(s.lost_at_ms.get(&w.model).copied().unwrap_or(0));
        s.now_ms.saturating_sub(since) > s.deadline_ms
    };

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

    // Within the model, the key with the least recent compute time, then
    // arrival order. Age does not override this: under overload every request
    // is old, and a key with a backlog would take the GPU. A heavy key is not
    // starved either: its usage ages out of the window.
    s.waiting
        .iter()
        .filter(|w| w.model == target)
        .min_by_key(|w| (s.usage_ms.get(&w.key_id).copied().unwrap_or(0), w.arrived_ms, w.seq))
        .map(|w| w.seq)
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
                hot: self.hot,
                running_model: self.running_model,
                running: self.running,
                limit: self.limit,
                usage_ms: &self.usage,
                lost_at_ms: &self.lost_at,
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
}
