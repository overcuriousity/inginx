//! What inference costs in electricity: GPU time × rated power × price per
//! kWh. Only the time is stored, so new rates apply to old requests too.
//! There is no currency: a cost is in whatever the price per kWh is in.

use crate::db::Db;
use crate::logstore::{get_setting, set_setting};
use anyhow::Result;

/// An RX 6800 XT (gfx1030).
pub const DEFAULT_WATTS: f64 = 250.0;
/// Average for German households in 2026, according to the BDEW.
pub const DEFAULT_PRICE_KWH: f64 = 0.37;

const WATTS: &str = "gpu_watts";
const PRICE_KWH: &str = "electricity_price_kwh";

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rates {
    pub watts: f64,
    pub price_kwh: f64,
}

impl Default for Rates {
    fn default() -> Self {
        Rates { watts: DEFAULT_WATTS, price_kwh: DEFAULT_PRICE_KWH }
    }
}

impl Rates {
    pub fn cost(&self, gpu_ms: i64) -> f64 {
        gpu_ms as f64 / 3_600_000.0 * self.watts / 1000.0 * self.price_kwh
    }

    /// Cost per million tokens; `None` when there is nothing to divide.
    pub fn per_million(&self, gpu_ms: i64, tokens: i64) -> Option<f64> {
        (gpu_ms > 0 && tokens > 0).then(|| self.cost(gpu_ms) / tokens as f64 * 1e6)
    }
}

/// The saved rates, with the default for what is unset or unreadable.
pub async fn rates(db: &Db) -> Result<Rates> {
    let d = Rates::default();
    let read = |v: Option<String>| v.as_deref().and_then(parse_number).filter(|n| *n > 0.0);
    Ok(Rates {
        watts: read(get_setting(db, WATTS).await?).unwrap_or(d.watts),
        price_kwh: read(get_setting(db, PRICE_KWH).await?).unwrap_or(d.price_kwh),
    })
}

pub async fn save_rates(db: &Db, r: Rates) -> Result<()> {
    set_setting(db, WATTS, &r.watts.to_string()).await?;
    set_setting(db, PRICE_KWH, &r.price_kwh.to_string()).await
}

/// A number of zero or more, with a decimal comma or point.
pub fn parse_number(s: &str) -> Option<f64> {
    s.trim().replace(',', ".").parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0)
}

/// Two decimals, or as many as two significant digits take.
pub fn fmt_cost(v: f64) -> String {
    if v <= 0.0 {
        return "0".into();
    }
    let decimals = (1.0 - v.log10().floor()).max(2.0) as usize;
    format!("{v:.decimals$}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cost_of_time_and_tokens() {
        let r = Rates::default();
        assert!((r.cost(3_600_000) - 0.0925).abs() < 1e-12);
        // A million tokens at 30 tokens/s.
        assert!((r.per_million(33_333_333, 1_000_000).unwrap() - 0.86).abs() < 0.005);
        assert_eq!(r.per_million(1000, 0), None);
        assert_eq!(r.per_million(0, 1000), None);
    }

    #[test]
    fn numbers_with_comma_or_point() {
        for s in ["0,37", " 0.37 "] {
            assert_eq!(parse_number(s), Some(0.37), "{s}");
        }
        assert_eq!(parse_number("0"), Some(0.0));
        for s in ["", "-1", "NaN", "inf", "1.234,5", "abc"] {
            assert_eq!(parse_number(s), None, "{s}");
        }
    }

    #[test]
    fn small_costs_keep_two_digits() {
        for (v, want) in
            [(0.0, "0"), (12.3456, "12.35"), (0.8564, "0.86"), (0.0000257, "0.000026"), (0.10, "0.10"), (0.999, "1.00")]
        {
            assert_eq!(fmt_cost(v), want);
        }
    }

    #[tokio::test]
    async fn unreadable_settings_fall_back_to_the_defaults() {
        let db = crate::keys::testdb().await;
        assert_eq!(rates(&db).await.unwrap(), Rates { watts: 250.0, price_kwh: 0.37 });
        set_setting(&db, WATTS, "lots").await.unwrap();
        set_setting(&db, PRICE_KWH, "0.3").await.unwrap();
        assert_eq!(rates(&db).await.unwrap(), Rates { watts: 250.0, price_kwh: 0.3 });
    }
}
