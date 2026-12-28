//! What inference costs, by the backend that served it: electricity (GPU time
//! × rated power × price per kWh), a price per token, or nothing per request.
//! Only times and tokens are stored, so new rates apply to old requests too.
//! There is no currency: costs are added up, so every price has to be in the
//! same one.

use crate::db::Db;
use crate::logstore::{get_setting, set_setting};
use anyhow::Result;
use std::collections::HashMap;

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
}

/// Prices per million tokens.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TokenPrices {
    pub input: f64,
    /// Input from the provider's prompt cache. `None`: as other input.
    pub cached: Option<f64>,
    /// Input written to that cache. `None`: as other input.
    pub cache_write: Option<f64>,
    /// Input written to be kept for an hour. `None`: as `cache_write`.
    pub cache_write_1h: Option<f64>,
    pub output: f64,
}

/// What token prices are charged for.
#[derive(Debug, Clone, Copy, Default)]
pub struct Tokens {
    pub input: i64,
    /// The parts of `input` read from and written to the prompt cache.
    pub cached: i64,
    pub written: i64,
    /// The part of `written` kept for an hour.
    pub written_1h: i64,
    pub output: i64,
}

impl TokenPrices {
    pub fn cost(&self, t: Tokens) -> f64 {
        let write = self.cache_write.unwrap_or(self.input);
        let parts = [
            (t.input - t.cached - t.written, self.input),
            (t.cached, self.cached.unwrap_or(self.input)),
            (t.written - t.written_1h, write),
            (t.written_1h, self.cache_write_1h.unwrap_or(write)),
            (t.output, self.output),
        ];
        parts.iter().map(|(n, price)| *n as f64 * price).sum::<f64>() / 1e6
    }
}

/// How the requests of a backend are charged.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum Pricing {
    #[default]
    Electricity,
    Tokens(TokenPrices),
    /// Paid whether it is used or not, so a request adds nothing.
    Flat,
}

/// The values of `backends.cost_type`.
pub const ELECTRICITY: &str = "electricity";
pub const TOKENS: &str = "tokens";
pub const FLAT: &str = "flat";

/// Everything a cost is calculated from.
#[derive(Debug, Clone, Default)]
pub struct Costs {
    pub rates: Rates,
    /// With the backend's token prices, which are kept under any type.
    backends: HashMap<i64, (Pricing, Option<TokenPrices>)>,
    /// Prices of single models, by backend and the backend's name for them.
    models: HashMap<i64, HashMap<String, TokenPrices>>,
}

impl Costs {
    pub async fn load(db: &Db) -> Result<Costs> {
        let rates = rates(db).await?;
        db.call(move |c| {
            let prices = |r: &rusqlite::Row| -> rusqlite::Result<Option<TokenPrices>> {
                Ok(match (r.get("price_input")?, r.get("price_output")?) {
                    (Some(input), Some(output)) => Some(TokenPrices {
                        input,
                        cached: r.get("price_cached")?,
                        cache_write: r.get("price_cache_write")?,
                        cache_write_1h: r.get("price_cache_write_1h")?,
                        output,
                    }),
                    _ => None,
                })
            };
            let backends = c
                .prepare("SELECT * FROM backends")?
                .query_map([], |r| {
                    let saved = prices(r)?;
                    let pricing = match (r.get::<_, String>("cost_type")?.as_str(), saved) {
                        (TOKENS, Some(p)) => Pricing::Tokens(p),
                        (FLAT, _) => Pricing::Flat,
                        _ => Pricing::Electricity,
                    };
                    Ok((r.get("id")?, (pricing, saved)))
                })?
                .collect::<rusqlite::Result<_>>()?;
            let mut models: HashMap<i64, HashMap<String, TokenPrices>> = HashMap::new();
            let mut stmt = c.prepare("SELECT * FROM model_prices")?;
            for row in stmt.query_map([], |r| Ok((r.get("backend_id")?, r.get("upstream_name")?, prices(r)?)))? {
                if let (backend, model, Some(p)) = row? {
                    models.entry(backend).or_default().insert(model, p);
                }
            }
            Ok(Costs { rates, backends, models })
        })
        .await
    }

    pub fn backend(&self, id: i64) -> Pricing {
        self.backends.get(&id).map(|b| b.0).unwrap_or_default()
    }

    /// The backend's token prices, also while another type is chosen.
    pub fn saved_prices(&self, id: i64) -> Option<TokenPrices> {
        self.backends.get(&id)?.1
    }

    pub fn model_prices(&self, backend_id: i64) -> HashMap<String, TokenPrices> {
        self.models.get(&backend_id).cloned().unwrap_or_default()
    }

    /// How a request to this backend and model is charged. An unknown backend
    /// counts as electricity, as all did before there was a choice.
    pub fn pricing(&self, backend_id: Option<i64>, model: Option<&str>) -> Pricing {
        let Some(id) = backend_id else { return Pricing::Electricity };
        match self.backend(id) {
            Pricing::Tokens(default) => {
                let own = model.and_then(|m| self.models.get(&id)?.get(m));
                Pricing::Tokens(own.copied().unwrap_or(default))
            }
            other => other,
        }
    }

    pub fn only_electricity(&self) -> bool {
        self.backends.values().all(|b| b.0 == Pricing::Electricity)
    }
}

/// Saves how a backend is charged. Token prices outlast a change to another
/// type; `models` replaces the prices of all its models.
pub async fn save_pricing(
    db: &Db,
    backend_id: i64,
    pricing: Pricing,
    models: HashMap<String, TokenPrices>,
) -> Result<()> {
    db.call(move |c| {
        let tx = c.transaction()?;
        let n = match pricing {
            Pricing::Electricity | Pricing::Flat => {
                let name = if pricing == Pricing::Flat { FLAT } else { ELECTRICITY };
                tx.execute("UPDATE backends SET cost_type = ?1 WHERE id = ?2", rusqlite::params![name, backend_id])?
            }
            Pricing::Tokens(p) => {
                tx.execute("DELETE FROM model_prices WHERE backend_id = ?1", [backend_id])?;
                for (model, p) in &models {
                    tx.execute(
                        "INSERT INTO model_prices (backend_id, upstream_name, price_input, price_cached,
                            price_cache_write, price_cache_write_1h, price_output)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                        rusqlite::params![
                            backend_id,
                            model,
                            p.input,
                            p.cached,
                            p.cache_write,
                            p.cache_write_1h,
                            p.output
                        ],
                    )?;
                }
                tx.execute(
                    "UPDATE backends SET cost_type = ?1, price_input = ?2, price_cached = ?3, price_cache_write = ?4,
                        price_cache_write_1h = ?5, price_output = ?6
                     WHERE id = ?7",
                    rusqlite::params![TOKENS, p.input, p.cached, p.cache_write, p.cache_write_1h, p.output, backend_id],
                )?
            }
        };
        anyhow::ensure!(n > 0, "backend does not exist");
        tx.commit()?;
        Ok(())
    })
    .await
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
    }

    #[test]
    fn each_part_of_the_input_has_its_own_price() {
        let near = |got: f64, want: f64| assert!((got - want).abs() < 1e-9, "{got} {want}");
        let p = TokenPrices {
            input: 2.0,
            cached: Some(0.5),
            cache_write: Some(2.5),
            cache_write_1h: Some(4.0),
            output: 10.0,
        };
        let t = Tokens { input: 1_000_000, cached: 400_000, written: 300_000, written_1h: 100_000, output: 100_000 };
        near(p.cost(t), 0.6 + 0.2 + 0.5 + 0.4 + 1.0);
        near(TokenPrices { cache_write_1h: None, ..p }.cost(t), 0.6 + 0.2 + 0.75 + 1.0);
        near(TokenPrices { cached: None, cache_write: None, cache_write_1h: None, ..p }.cost(t), 2.0 + 1.0);
    }

    #[tokio::test]
    async fn pricing_by_backend_and_model() {
        let db = crate::keys::testdb().await;
        let b = crate::registry::add_backend(&db, "cloud", "http://x", None, false).await.unwrap();
        let load = || async { Costs::load(&db).await.unwrap() };
        assert_eq!(load().await.pricing(Some(b), Some("m")), Pricing::Electricity);
        assert!(load().await.only_electricity());

        let default = TokenPrices { input: 1.0, output: 2.0, ..Default::default() };
        let own = TokenPrices {
            input: 3.0,
            cached: Some(0.0),
            cache_write: Some(5.0),
            cache_write_1h: Some(6.0),
            output: 4.0,
        };
        save_pricing(&db, b, Pricing::Tokens(default), [("big".to_string(), own)].into()).await.unwrap();
        let costs = load().await;
        assert_eq!(costs.pricing(Some(b), Some("big")), Pricing::Tokens(own));
        assert_eq!(costs.pricing(Some(b), Some("m")), Pricing::Tokens(default));
        assert_eq!(costs.pricing(None, Some("big")), Pricing::Electricity);
        assert!(!costs.only_electricity());

        save_pricing(&db, b, Pricing::Flat, HashMap::new()).await.unwrap();
        let costs = load().await;
        assert_eq!(costs.pricing(Some(b), Some("big")), Pricing::Flat);
        assert_eq!(costs.saved_prices(b), Some(default), "prices are kept for a change back");
        assert_eq!(costs.model_prices(b).len(), 1);
        assert!(save_pricing(&db, b + 1, Pricing::Flat, HashMap::new()).await.is_err());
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
