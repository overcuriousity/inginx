//! Compute time each key used on a backend, over a sliding window.

use std::collections::{HashMap, VecDeque};

#[derive(Default)]
pub struct Ledger {
    /// `(end_ms, key_id, dur_ms)`, oldest first.
    entries: VecDeque<(u64, i64, u64)>,
}

impl Ledger {
    pub fn record(&mut self, key_id: i64, end_ms: u64, dur_ms: u64) {
        self.entries.push_back((end_ms, key_id, dur_ms));
    }

    /// Compute time per key for slots that ended within the window. Older
    /// entries are dropped.
    pub fn usage(&mut self, now_ms: u64, window_ms: u64) -> HashMap<i64, u64> {
        let from = now_ms.saturating_sub(window_ms);
        while self.entries.front().is_some_and(|e| e.0 <= from) {
            self.entries.pop_front();
        }
        let mut out = HashMap::new();
        for (_, k, d) in &self.entries {
            *out.entry(*k).or_insert(0) += d;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_sums_within_the_window_and_forgets_older() {
        let mut l = Ledger::default();
        l.record(1, 100, 50);
        l.record(1, 5_000, 20);
        let u = l.usage(5_100, 1_000);
        assert_eq!(u.get(&1), Some(&20));
        assert_eq!(u.len(), 1);
    }
}
