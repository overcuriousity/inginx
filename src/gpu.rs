//! GPU time per request, for the cost estimate.
//!
//! Each backend counts as one GPU. While several requests run on it, the time
//! that passes is divided equally among them, so a backend's requests never
//! add up to more than the time it was busy.

use crate::metering::{Timings, Usage};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Active {
    before_ms: f64,
    after_ms: f64,
    first_token: Option<Instant>,
}

struct Running {
    /// Up to when time has been handed out.
    last: Instant,
    active: HashMap<u64, Active>,
}

impl Running {
    /// Hands out the time since the last event.
    fn advance(&mut self, t: Instant) {
        let share = millis(t.saturating_duration_since(self.last)) / self.active.len().max(1) as f64;
        for a in self.active.values_mut() {
            if a.first_token.is_some() {
                a.after_ms += share;
            } else {
                a.before_ms += share;
            }
        }
        self.last = self.last.max(t);
    }
}

fn millis(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// The requests now running, per backend id.
#[derive(Default)]
pub struct GpuMeters {
    running: Mutex<HashMap<i64, Running>>,
    /// Never reused: a guard ends its request again when it is dropped.
    next_id: AtomicU64,
}

impl GpuMeters {
    fn lock(&self) -> MutexGuard<'_, HashMap<i64, Running>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Call when the request is sent to the backend.
    pub fn start(self: &Arc<Self>, backend_id: i64) -> GpuGuard {
        self.start_at(backend_id, Instant::now())
    }

    fn start_at(self: &Arc<Self>, backend_id: i64, t: Instant) -> GpuGuard {
        let mut map = self.lock();
        let run = map.entry(backend_id).or_insert_with(|| Running { last: t, active: HashMap::new() });
        run.advance(t);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        run.active.insert(id, Active::default());
        GpuGuard { meters: self.clone(), backend_id, id, started: t }
    }

    /// How many requests are being metered on a backend.
    #[doc(hidden)]
    pub fn active(&self, backend_id: i64) -> usize {
        self.lock().get(&backend_id).map_or(0, |r| r.active.len())
    }

    fn end(&self, backend_id: i64, id: u64, t: Instant) -> Option<Active> {
        let mut map = self.lock();
        let run = map.get_mut(&backend_id)?;
        run.advance(t);
        let out = run.active.remove(&id);
        if run.active.is_empty() {
            map.remove(&backend_id);
        }
        out
    }
}

/// One running request. Dropping it ends the request without a result.
pub struct GpuGuard {
    meters: Arc<GpuMeters>,
    backend_id: i64,
    id: u64,
    started: Instant,
}

impl GpuGuard {
    /// The first token arrived: from here on the time counts as output.
    pub fn first_token(&mut self) {
        self.first_token_at(Instant::now());
    }

    fn first_token_at(&mut self, t: Instant) {
        let mut map = self.meters.lock();
        let Some(run) = map.get_mut(&self.backend_id) else { return };
        run.advance(t);
        if let Some(a) = run.active.get_mut(&self.id) {
            a.first_token.get_or_insert(t);
        }
    }

    pub fn finish(self) -> Shares {
        self.finish_at(Instant::now())
    }

    fn finish_at(self, t: Instant) -> Shares {
        let Some(a) = self.meters.end(self.backend_id, self.id, t) else { return Shares::default() };
        Shares {
            before_ms: a.before_ms,
            after_ms: a.after_ms,
            first_token_ms: a.first_token.map(|f| millis(f.saturating_duration_since(self.started))),
            gen_ms: a.first_token.map(|f| millis(t.saturating_duration_since(f))),
        }
    }
}

impl Drop for GpuGuard {
    fn drop(&mut self) {
        // Nothing left to end after `finish`.
        self.meters.end(self.backend_id, self.id, Instant::now());
    }
}

/// What the meter saw of one request.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Shares {
    /// GPU time before and after the first token.
    pub before_ms: f64,
    pub after_ms: f64,
    /// Wall-clock time to the first token, and from there to the end.
    pub first_token_ms: Option<f64>,
    pub gen_ms: Option<f64>,
}

/// The GPU time of one request, as it is stored.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Measured {
    pub prompt_ms: u32,
    pub output_ms: u32,
    /// Counts in the cost, but belongs to neither side: loading a model, or a
    /// reply that does not say where its time went.
    pub unsplit_ms: u32,
    pub first_token_ms: Option<u32>,
    /// Wall-clock time spent generating.
    pub gen_ms: Option<u32>,
}

impl Measured {
    pub fn new(s: Shares, timings: Option<Timings>, usage: Usage, source: &str) -> Measured {
        let total = s.before_ms + s.after_ms;
        let timings = timings.filter(|t| {
            let sum = t.prompt_ms + t.predicted_ms;
            t.prompt_ms >= 0.0 && t.predicted_ms >= 0.0 && sum > 0.0 && sum.is_finite()
        });
        let (prompt, split) = if let Some(t) = timings {
            let sum = t.prompt_ms + t.predicted_ms;
            let f = (total / sum).min(1.0);
            (t.prompt_ms * f, sum * f)
        } else if comparable(usage, source) && usage.completion_tokens == 0 {
            (total, total)
        } else if s.first_token_ms.is_some() {
            (s.before_ms, total)
        } else {
            (0.0, 0.0)
        };
        // Rounded as running totals, so the parts add up to the whole.
        let (total, split) = (total.round() as u32, split.round() as u32);
        let prompt_ms = (prompt.round() as u32).min(split);
        Measured {
            prompt_ms,
            output_ms: split - prompt_ms,
            unsplit_ms: total.saturating_sub(split),
            first_token_ms: s.first_token_ms.map(|v| v.round() as u32),
            gen_ms: timings.map(|t| t.predicted_ms).or(s.gen_ms).map(|v| v.round() as u32),
        }
    }

    pub fn total_ms(&self) -> u32 {
        self.prompt_ms.saturating_add(self.output_ms).saturating_add(self.unsplit_ms)
    }

    pub fn is_split(&self) -> bool {
        self.prompt_ms > 0 || self.output_ms > 0
    }
}

/// Whether a request may feed prices per token and tokens per second: only
/// with the backend's own counts. inginx's estimate of a stream cut short
/// counts the event framing as tokens.
pub fn comparable(usage: Usage, source: &str) -> bool {
    source == "upstream" && (usage.prompt_tokens > 0 || usage.completion_tokens > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn meters() -> Arc<GpuMeters> {
        Arc::default()
    }

    #[test]
    fn alone_gets_all_its_time() {
        let (m, t0) = (meters(), Instant::now());
        let s = m.start_at(1, t0).finish_at(t0 + ms(1000));
        assert_eq!(s, Shares { before_ms: 1000.0, ..Default::default() });
    }

    #[test]
    fn overlap_is_halved() {
        let (m, t0) = (meters(), Instant::now());
        let a = m.start_at(1, t0);
        let b = m.start_at(1, t0 + ms(500));
        let (a, b) = (a.finish_at(t0 + ms(1000)), b.finish_at(t0 + ms(1500)));
        assert_eq!((a.before_ms, b.before_ms), (750.0, 750.0));
    }

    #[test]
    fn phase_change_splits_shares() {
        let (m, t0) = (meters(), Instant::now());
        let mut g = m.start_at(1, t0);
        g.first_token_at(t0 + ms(200));
        g.first_token_at(t0 + ms(600));
        let s = g.finish_at(t0 + ms(1000));
        assert_eq!(s, Shares { before_ms: 200.0, after_ms: 800.0, first_token_ms: Some(200.0), gen_ms: Some(800.0) });
    }

    #[test]
    fn dropped_guard_stops_sharing() {
        let (m, t0) = (meters(), Instant::now());
        let a = m.start_at(1, t0);
        let b = m.start_at(1, t0);
        drop(b);
        assert_eq!(m.active(1), 1);
        // Alone from (almost) t0 on: far more than half of a long interval.
        let s = a.finish_at(t0 + ms(100_000));
        assert!(s.before_ms > 99_000.0, "{s:?}");
        assert_eq!(m.active(1), 0);
        assert!(m.lock().is_empty());
    }

    #[test]
    fn a_finished_request_cannot_end_a_later_one() {
        let m = meters();
        let a = m.start(1);
        let id = a.id;
        a.finish();
        // The backend was idle in between; then A's guard is dropped.
        let _b = m.start(1);
        m.end(1, id, Instant::now());
        assert_eq!(m.active(1), 1);
    }

    #[test]
    fn backends_do_not_share() {
        let (m, t0) = (meters(), Instant::now());
        let (a, b) = (m.start_at(1, t0), m.start_at(2, t0));
        assert_eq!(a.finish_at(t0 + ms(1000)).before_ms, 1000.0);
        assert_eq!(b.finish_at(t0 + ms(1000)).before_ms, 1000.0);
    }

    fn usage(prompt_tokens: u32, completion_tokens: u32) -> Usage {
        Usage { prompt_tokens, completion_tokens, ..Default::default() }
    }

    fn parts(m: Measured) -> (u32, u32, u32) {
        (m.prompt_ms, m.output_ms, m.unsplit_ms)
    }

    fn unsplit(total: f64) -> Shares {
        Shares { before_ms: total, ..Default::default() }
    }

    fn timings(prompt_ms: f64, predicted_ms: f64) -> Option<Timings> {
        Some(Timings { prompt_ms, predicted_ms })
    }

    #[test]
    fn timings_split_and_leave_the_rest_unsplit() {
        let m = Measured::new(unsplit(1000.0), timings(100.0, 300.0), usage(5, 7), "upstream");
        assert_eq!(parts(m), (100, 300, 600));
        assert_eq!(m.gen_ms, Some(300));
        assert_eq!(m.total_ms(), 1000);
        assert!(m.is_split());
    }

    #[test]
    fn timings_scale_down_to_a_shared_request() {
        let m = Measured::new(unsplit(200.0), timings(100.0, 300.0), usage(5, 7), "upstream");
        assert_eq!(parts(m), (50, 150, 0));
        assert_eq!(m.gen_ms, Some(300));
    }

    #[test]
    fn no_completion_tokens_is_all_input_if_the_backend_says_so() {
        assert_eq!(parts(Measured::new(unsplit(1000.0), None, usage(8, 0), "upstream")), (1000, 0, 0));
        assert_eq!(parts(Measured::new(unsplit(1000.0), None, usage(8, 0), "estimated")), (0, 0, 1000));
    }

    #[test]
    fn first_token_splits_a_stream() {
        let s = Shares { before_ms: 200.0, after_ms: 800.0, first_token_ms: Some(210.0), gen_ms: Some(900.0) };
        let m = Measured::new(s, None, usage(5, 7), "upstream");
        assert_eq!(parts(m), (200, 800, 0));
        assert_eq!((m.first_token_ms, m.gen_ms), (Some(210), Some(900)));
    }

    #[test]
    fn without_a_first_token_nothing_is_guessed() {
        let m = Measured::new(unsplit(1000.0), None, usage(5, 7), "upstream");
        assert_eq!(parts(m), (0, 0, 1000));
        assert!(!m.is_split());
        assert_eq!(m.gen_ms, None);
    }

    #[test]
    fn nonsense_timings_are_ignored() {
        for t in [timings(0.0, 0.0), timings(-1.0, 5.0), timings(f64::NAN, 5.0), timings(1.0, f64::INFINITY)] {
            assert_eq!(parts(Measured::new(unsplit(1000.0), t, usage(5, 7), "upstream")), (0, 0, 1000), "{t:?}");
        }
    }

    #[test]
    fn rounding_keeps_the_total() {
        let m = Measured::new(unsplit(10.0), timings(1.0, 1.0 / 3.0), usage(5, 7), "upstream");
        assert_eq!(m.total_ms(), 10);
        let m = Measured::new(unsplit(3.0), timings(50.0, 50.0), usage(5, 7), "upstream");
        assert_eq!(m.total_ms(), 3);
    }

    #[test]
    fn only_exact_counts_are_comparable() {
        assert!(comparable(usage(1, 0), "upstream"));
        assert!(!comparable(usage(0, 0), "upstream"));
        assert!(!comparable(usage(5, 5), "estimated"));
        assert!(!comparable(usage(5, 5), "none"));
    }
}
