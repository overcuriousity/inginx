//! Usage statistics over the hourly rollup.
//!
//! Every request adds a row to `usage_hourly` keyed by (key, model, hour), so
//! every question the dashboard and the key pages ask — tokens per hour, per
//! day, per week, split by key or by model — is a `GROUP BY` over one small
//! table. The rollup is written by `logstore::write_batch`; nothing here
//! touches the request bodies, which is why a year of statistics survives a
//! retention policy that keeps only a week of payloads.

use crate::cost::{Costs, Pricing, Rates, Tokens};
use crate::db::{now, Db};
use anyhow::Result;
use serde::Deserialize;
use std::collections::BTreeMap;

/// A window of time and the bucket the series is drawn at. Hours are the
/// storage granularity, so every bucket is a whole number of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    /// The `range=` value in a URL.
    pub key: &'static str,
    /// What the selector calls it.
    pub label: &'static str,
    /// How far back the window reaches, in seconds. `None` is all of history.
    pub span_secs: Option<i64>,
    /// Bucket width in seconds: 3600 hourly, 86 400 daily, 604 800 weekly.
    pub bucket_secs: i64,
}

/// The selector, in the order it is rendered. A year is bucketed by week
/// rather than by day because 365 points of daily data is a smear at chart
/// width, and by month would put an unequal number of days in each column.
pub const RANGES: [Range; 6] = [
    Range { key: "24h", label: "24 hours", span_secs: Some(86_400), bucket_secs: 3600 },
    Range { key: "7d", label: "7 days", span_secs: Some(7 * 86_400), bucket_secs: 3600 },
    Range { key: "30d", label: "30 days", span_secs: Some(30 * 86_400), bucket_secs: 86_400 },
    Range { key: "90d", label: "90 days", span_secs: Some(90 * 86_400), bucket_secs: 86_400 },
    Range { key: "1y", label: "1 year", span_secs: Some(365 * 86_400), bucket_secs: 7 * 86_400 },
    Range { key: "all", label: "All time", span_secs: None, bucket_secs: 7 * 86_400 },
];

/// The default window: long enough to show a working week, short enough to
/// still be hourly.
pub const DEFAULT_RANGE: &str = "7d";

pub fn range(key: Option<&str>) -> Range {
    let key = key.unwrap_or(DEFAULT_RANGE);
    RANGES.iter().find(|r| r.key == key).copied().unwrap_or(RANGES[1])
}

impl Range {
    /// The first bucket boundary in the window. `all` starts at the oldest
    /// hour on record, so an empty database yields an empty series rather
    /// than a sweep from 1970.
    pub async fn since(&self, db: &Db) -> Result<i64> {
        let start = match self.span_secs {
            Some(span) => now() - span,
            None => {
                let oldest: Option<i64> =
                    db.call(|c| Ok(c.query_row("SELECT MIN(hour) FROM usage_hourly", [], |r| r.get(0))?)).await?;
                match oldest {
                    Some(h) => h,
                    None => now(),
                }
            }
        };
        Ok(start - start.rem_euclid(self.bucket_secs))
    }
}

/// A filter form sends `key=` for "any".
pub fn empty_as_none<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    match Option::<String>::deserialize(d)?.as_deref().map(str::trim) {
        None | Some("") => Ok(None),
        Some(s) => s.parse().map(Some).map_err(serde::de::Error::custom),
    }
}

/// What a series or a table is narrowed to. Both are optional and combine:
/// one key, one model, or one key's use of one model.
#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub key_id: Option<i64>,
    pub model: Option<String>,
}

impl Filter {
    /// The `AND …` tail of a WHERE clause. `prefix` qualifies the columns for
    /// statements that join (`"u."`), and is empty for those that do not —
    /// only the column names take it, never the parameter names.
    pub(crate) fn sql(&self, prefix: &str) -> String {
        let mut s = String::new();
        if self.key_id.is_some() {
            s.push_str(&format!(" AND {prefix}key_id = :key_id"));
        }
        if self.model.is_some() {
            s.push_str(&format!(" AND {prefix}model = :model"));
        }
        s
    }

    /// The named parameters matching `sql()`. Owned and `Send`, because they
    /// are carried into the blocking database closure.
    pub(crate) fn bind(&self, since: i64) -> Vec<(&'static str, Box<dyn rusqlite::ToSql + Send>)> {
        let mut v: Vec<(&'static str, Box<dyn rusqlite::ToSql + Send>)> = vec![(":since", Box::new(since))];
        if let Some(k) = self.key_id {
            v.push((":key_id", Box::new(k)));
        }
        if let Some(m) = &self.model {
            v.push((":model", Box::new(m.clone())));
        }
        v
    }
}

/// GPU time and speed, summed: the columns of `usage_hourly` by the same
/// names. Electricity prices use `split_` and `cmp_` sums only, where time and tokens
/// belong to the same requests.
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct Perf {
    pub gpu_ms: i64,
    pub cmp_gpu_ms: i64,
    pub cmp_prompt_tokens: i64,
    pub cmp_completion_tokens: i64,
    pub split_prompt_ms: i64,
    pub split_output_ms: i64,
    pub split_prompt_tokens: i64,
    pub split_completion_tokens: i64,
    pub first_token_sum_ms: i64,
    pub first_token_n: i64,
    pub gen_sum_ms: i64,
    pub gen_tokens: i64,
    pub cmp_cached_tokens: i64,
    pub cmp_cache_write_tokens: i64,
    pub cmp_cache_write_1h_tokens: i64,
}

/// Selects the sums `Perf::from_row` reads.
const PERF_SUMS: &str = "COALESCE(SUM(gpu_ms), 0), COALESCE(SUM(cmp_gpu_ms), 0), COALESCE(SUM(cmp_prompt_tokens), 0),
    COALESCE(SUM(cmp_completion_tokens), 0), COALESCE(SUM(split_prompt_ms), 0), COALESCE(SUM(split_output_ms), 0),
    COALESCE(SUM(split_prompt_tokens), 0), COALESCE(SUM(split_completion_tokens), 0), COALESCE(SUM(first_token_sum_ms), 0),
    COALESCE(SUM(first_token_n), 0), COALESCE(SUM(gen_sum_ms), 0), COALESCE(SUM(gen_tokens), 0),
    COALESCE(SUM(cmp_cached_tokens), 0), COALESCE(SUM(cmp_cache_write_tokens), 0),
    COALESCE(SUM(cmp_cache_write_1h_tokens), 0)";

impl Perf {
    /// Reads `PERF_SUMS`, which start at column `at`.
    fn from_row(r: &rusqlite::Row, at: usize) -> rusqlite::Result<Perf> {
        Ok(Perf {
            gpu_ms: r.get(at)?,
            cmp_gpu_ms: r.get(at + 1)?,
            cmp_prompt_tokens: r.get(at + 2)?,
            cmp_completion_tokens: r.get(at + 3)?,
            split_prompt_ms: r.get(at + 4)?,
            split_output_ms: r.get(at + 5)?,
            split_prompt_tokens: r.get(at + 6)?,
            split_completion_tokens: r.get(at + 7)?,
            first_token_sum_ms: r.get(at + 8)?,
            first_token_n: r.get(at + 9)?,
            gen_sum_ms: r.get(at + 10)?,
            gen_tokens: r.get(at + 11)?,
            cmp_cached_tokens: r.get(at + 12)?,
            cmp_cache_write_tokens: r.get(at + 13)?,
            cmp_cache_write_1h_tokens: r.get(at + 14)?,
        })
    }

    pub fn tokens_per_sec(&self) -> Option<f64> {
        (self.gen_sum_ms > 0).then(|| self.gen_tokens as f64 * 1000.0 / self.gen_sum_ms as f64)
    }

    /// The average time to the first token.
    pub fn first_token_ms(&self) -> Option<i64> {
        (self.first_token_n > 0).then(|| self.first_token_sum_ms / self.first_token_n)
    }

    fn add(&mut self, o: &Perf) {
        self.gpu_ms += o.gpu_ms;
        self.cmp_gpu_ms += o.cmp_gpu_ms;
        self.cmp_prompt_tokens += o.cmp_prompt_tokens;
        self.cmp_completion_tokens += o.cmp_completion_tokens;
        self.split_prompt_ms += o.split_prompt_ms;
        self.split_output_ms += o.split_output_ms;
        self.split_prompt_tokens += o.split_prompt_tokens;
        self.split_completion_tokens += o.split_completion_tokens;
        self.first_token_sum_ms += o.first_token_sum_ms;
        self.first_token_n += o.first_token_n;
        self.gen_sum_ms += o.gen_sum_ms;
        self.gen_tokens += o.gen_tokens;
        self.cmp_cached_tokens += o.cmp_cached_tokens;
        self.cmp_cache_write_tokens += o.cmp_cache_write_tokens;
        self.cmp_cache_write_1h_tokens += o.cmp_cache_write_1h_tokens;
    }
}

/// A cost and the tokens it was paid for.
#[derive(Debug, Clone, Copy, Default)]
struct Share {
    cost: f64,
    tokens: i64,
}

impl Share {
    fn add(&mut self, o: Share) {
        self.cost += o.cost;
        self.tokens += o.tokens;
    }

    fn per_million(&self) -> Option<f64> {
        (self.tokens > 0).then(|| self.cost / self.tokens as f64 * 1e6)
    }
}

/// What requests cost, each charged the way of its backend.
#[derive(Debug, Clone, Copy, Default)]
pub struct Spend {
    /// GPU time on backends charged by electricity.
    pub gpu_ms: i64,
    cost: f64,
    /// Whether any request could be charged.
    known: bool,
    input: Share,
    output: Share,
    mixed: Share,
}

impl Spend {
    /// `perf` must be of one backend and model.
    fn new(perf: &Perf, pricing: Pricing, rates: &Rates) -> Spend {
        let p = perf;
        let (prompt, completion) = (p.cmp_prompt_tokens, p.cmp_completion_tokens);
        match pricing {
            Pricing::Electricity => {
                let share = |ms: i64, tokens: i64| match ms > 0 && tokens > 0 {
                    true => Share { cost: rates.cost(ms), tokens },
                    false => Share::default(),
                };
                Spend {
                    gpu_ms: p.gpu_ms,
                    cost: rates.cost(p.gpu_ms),
                    known: p.gpu_ms > 0,
                    input: share(p.split_prompt_ms, p.split_prompt_tokens),
                    output: share(p.split_output_ms, p.split_completion_tokens),
                    mixed: share(p.cmp_gpu_ms, prompt + completion),
                }
            }
            Pricing::Tokens(t) => {
                let all_input = Tokens {
                    input: prompt,
                    cached: p.cmp_cached_tokens,
                    written: p.cmp_cache_write_tokens,
                    written_1h: p.cmp_cache_write_1h_tokens,
                    output: 0,
                };
                let input = Share { cost: t.cost(all_input), tokens: prompt };
                let output =
                    Share { cost: t.cost(Tokens { output: completion, ..Default::default() }), tokens: completion };
                let mut mixed = input;
                mixed.add(output);
                Spend { gpu_ms: 0, cost: mixed.cost, known: mixed.tokens > 0, input, output, mixed }
            }
            Pricing::Flat => Spend { known: p.gpu_ms > 0, ..Spend::default() },
        }
    }

    fn add(&mut self, o: &Spend) {
        self.gpu_ms += o.gpu_ms;
        self.cost += o.cost;
        self.known |= o.known;
        self.input.add(o.input);
        self.output.add(o.output);
        self.mixed.add(o.mixed);
    }

    pub fn cost(&self) -> Option<f64> {
        self.known.then_some(self.cost)
    }

    /// Cost per million input tokens.
    pub fn price_in(&self) -> Option<f64> {
        self.input.per_million()
    }

    /// Cost per million output tokens.
    pub fn price_out(&self) -> Option<f64> {
        self.output.per_million()
    }

    /// Cost per million tokens of either kind.
    pub fn price_combined(&self) -> Option<f64> {
        self.mixed.per_million()
    }
}

/// A time series, one array per measure — the shape uPlot wants, and the
/// shape `/admin/api/stats` returns.
#[derive(Debug, Default, serde::Serialize)]
pub struct Series {
    /// Bucket start, unix seconds.
    pub buckets: Vec<i64>,
    pub requests: Vec<i64>,
    pub prompt_tokens: Vec<i64>,
    pub completion_tokens: Vec<i64>,
    pub errors: Vec<i64>,
    pub cost: Vec<f64>,
    /// Echoed back so a client knows what it is drawing.
    pub bucket_secs: i64,
}

/// What a group of the rollup is called, and its number: a key's id or an hour.
type Group = (Option<String>, Option<i64>);

/// Totals and cost per group. `group` is SQL for the two columns of `Group`,
/// over `usage_hourly u` and its key `k`. The sums are taken per backend and
/// model first, because each can be charged differently.
async fn grouped(
    db: &Db,
    since: i64,
    filter: &Filter,
    costs: &Costs,
    group: &str,
) -> Result<BTreeMap<Group, (Totals, Spend)>> {
    let binds = filter.bind(since);
    let sql = format!(
        "SELECT {group}, COALESCE(u.backend_id, m.backend_id), COALESCE(u.upstream_name, m.upstream_name),
                SUM(u.n_requests), SUM(u.prompt_tokens), SUM(u.completion_tokens), SUM(u.n_errors), {PERF_SUMS}
         FROM usage_hourly u
         LEFT JOIN models m ON m.alias = u.model
         LEFT JOIN api_keys k ON k.id = u.key_id
         WHERE u.hour >= :since{} GROUP BY 1, 2, 3, 4",
        filter.sql("u.")
    );
    let rows: Vec<(Group, Option<i64>, Option<String>, Totals)> = db
        .call(move |c| {
            let mut stmt = c.prepare(&sql)?;
            let params: Vec<(&str, &dyn rusqlite::ToSql)> =
                binds.iter().map(|(name, value)| (*name, value.as_ref() as &dyn rusqlite::ToSql)).collect();
            let rows = stmt.query_map(params.as_slice(), |r| {
                let totals = Totals {
                    requests: r.get(4)?,
                    prompt_tokens: r.get(5)?,
                    completion_tokens: r.get(6)?,
                    errors: r.get(7)?,
                    perf: Perf::from_row(r, 8)?,
                };
                Ok(((r.get(0)?, r.get(1)?), r.get(2)?, r.get(3)?, totals))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await?;
    let mut out: BTreeMap<Group, (Totals, Spend)> = BTreeMap::new();
    for (group, backend, model, totals) in rows {
        let (sum, spend) = out.entry(group).or_default();
        sum.add(&totals);
        spend.add(&Spend::new(&totals.perf, costs.pricing(backend, model.as_deref()), &costs.rates));
    }
    Ok(out)
}

/// Buckets with no traffic are emitted as zeroes rather than skipped: a gap in
/// a line chart reads as missing data, and "nobody called" is not missing.
pub async fn series(db: &Db, r: Range, filter: &Filter, costs: &Costs) -> Result<Series> {
    let since = r.since(db).await?;
    let bucket = r.bucket_secs;
    let groups = grouped(db, since, filter, costs, &format!("NULL, u.hour - (u.hour % {bucket})")).await?;
    let mut s = Series { bucket_secs: bucket, ..Default::default() };
    let end = now();
    let mut b = since;
    while b <= end {
        let (t, spend) = groups.get(&(None, Some(b))).copied().unwrap_or_default();
        s.buckets.push(b);
        s.requests.push(t.requests);
        s.prompt_tokens.push(t.prompt_tokens);
        s.completion_tokens.push(t.completion_tokens);
        s.errors.push(t.errors);
        s.cost.push(spend.cost().unwrap_or(0.0));
        b += bucket;
    }
    Ok(s)
}

/// One row of a leaderboard: a model, or a key, with its totals.
#[derive(Debug, Clone)]
pub struct Row {
    /// Model alias or key name.
    pub name: String,
    /// Key id, when the row is a key — the link target.
    pub id: Option<i64>,
    pub requests: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub errors: i64,
    pub perf: Perf,
    pub spend: Spend,
}

impl Row {
    pub fn total_tokens(&self) -> i64 {
        self.prompt_tokens + self.completion_tokens
    }
}

/// What a breakdown groups by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum By {
    Model,
    Key,
}

/// Totals per model or per key over the window, busiest first. `limit` of 0
/// means every row.
pub async fn breakdown(db: &Db, r: Range, filter: &Filter, by: By, limit: usize, costs: &Costs) -> Result<Vec<Row>> {
    let group = match by {
        By::Model => "COALESCE(NULLIF(u.model, ''), '(none)'), NULL",
        // `key_id = -1` is the rollup's placeholder for traffic that carried
        // no valid key — a rejected request. It has no page to link to, which
        // `id` being NULL says.
        By::Key => {
            "COALESCE(k.name, CASE WHEN u.key_id < 0 THEN '(no key)' ELSE '(deleted key)' END),
             CASE WHEN u.key_id < 0 THEN NULL ELSE u.key_id END"
        }
    };
    let groups = grouped(db, r.since(db).await?, filter, costs, group).await?;
    let mut rows: Vec<Row> = groups
        .into_iter()
        .map(|((name, id), (t, spend))| Row {
            name: name.unwrap_or_default(),
            id,
            requests: t.requests,
            prompt_tokens: t.prompt_tokens,
            completion_tokens: t.completion_tokens,
            errors: t.errors,
            perf: t.perf,
            spend,
        })
        .collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.requests));
    if limit > 0 {
        rows.truncate(limit);
    }
    Ok(rows)
}

/// The single-number totals above a chart.
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct Totals {
    pub requests: i64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub errors: i64,
    pub perf: Perf,
}

impl Totals {
    pub fn total_tokens(&self) -> i64 {
        self.prompt_tokens + self.completion_tokens
    }

    fn add(&mut self, o: &Totals) {
        self.requests += o.requests;
        self.prompt_tokens += o.prompt_tokens;
        self.completion_tokens += o.completion_tokens;
        self.errors += o.errors;
        self.perf.add(&o.perf);
    }
}

pub async fn totals(db: &Db, r: Range, filter: &Filter, costs: &Costs) -> Result<(Totals, Spend)> {
    let groups = grouped(db, r.since(db).await?, filter, costs, "NULL, NULL").await?;
    Ok(groups.into_values().next().unwrap_or_default())
}

/// Per-key totals for the keys table, all of history, in one query rather
/// than one per row.
pub async fn totals_by_key(db: &Db) -> Result<std::collections::HashMap<i64, Totals>> {
    db.call(|c| {
        let mut stmt = c.prepare(&format!(
            "SELECT key_id, SUM(n_requests), SUM(prompt_tokens), SUM(completion_tokens),
                    SUM(n_errors), {PERF_SUMS}
             FROM usage_hourly GROUP BY key_id",
        ))?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                Totals {
                    requests: r.get(1)?,
                    prompt_tokens: r.get(2)?,
                    completion_tokens: r.get(3)?,
                    errors: r.get(4)?,
                    perf: Perf::from_row(r, 5)?,
                },
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<std::collections::HashMap<_, _>>>()?)
    })
    .await
}

/// A duration to about two digits.
pub fn fmt_duration(ms: i64) -> String {
    let s = ms as f64 / 1000.0;
    match ms {
        ..1_000 => format!("{ms} ms"),
        1_000..10_000 => format!("{s:.1} s"),
        10_000..60_000 => format!("{s:.0} s"),
        60_000..3_600_000 => format!("{:.0} min", s / 60.0),
        _ => format!("{:.1} h", s / 3600.0),
    }
}

/// Thousands separators, because a token count is read for its magnitude and
/// `1483920` does not give it up at a glance.
pub fn fmt_count(n: i64) -> String {
    let neg = n < 0;
    let digits = n.abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(' ');
        }
        out.push(ch);
    }
    if neg {
        format!("-{out}")
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::testdb;

    async fn seed(db: &Db, key_id: i64, model: &str, hour: i64, prompt: i64, completion: i64) {
        let model = model.to_string();
        db.call(move |c| {
            c.execute(
                "INSERT INTO usage_hourly (key_id, model, hour, n_requests, prompt_tokens,
                                           completion_tokens, n_errors)
                 VALUES (?1, ?2, ?3, 1, ?4, ?5, 0)
                 ON CONFLICT(key_id, model, hour) DO UPDATE SET
                    n_requests = n_requests + 1,
                    prompt_tokens = prompt_tokens + excluded.prompt_tokens,
                    completion_tokens = completion_tokens + excluded.completion_tokens",
                rusqlite::params![key_id, model, hour, prompt, completion],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    }

    fn this_hour() -> i64 {
        now() - now() % 3600
    }

    #[tokio::test]
    async fn series_fills_empty_buckets() {
        let db = testdb().await;
        seed(&db, 1, "m", this_hour(), 10, 5).await;
        let s = series(&db, range(Some("24h")), &Filter::default(), &Costs::default()).await.unwrap();
        assert_eq!(s.bucket_secs, 3600);
        // 24 hours of hourly buckets, whether or not anything happened in them.
        assert!(s.buckets.len() >= 24, "got {}", s.buckets.len());
        assert_eq!(s.prompt_tokens.iter().sum::<i64>(), 10);
        assert_eq!(s.completion_tokens.iter().sum::<i64>(), 5);
        assert_eq!(s.requests.iter().sum::<i64>(), 1);
    }

    #[tokio::test]
    async fn daily_buckets_merge_hours() {
        let db = testdb().await;
        let h = this_hour();
        seed(&db, 1, "m", h, 10, 0).await;
        seed(&db, 1, "m", h - 3600, 7, 0).await;
        let s = series(&db, range(Some("30d")), &Filter::default(), &Costs::default()).await.unwrap();
        assert_eq!(s.bucket_secs, 86_400);
        assert_eq!(s.prompt_tokens.iter().sum::<i64>(), 17);
    }

    #[tokio::test]
    async fn filters_narrow_to_one_key_and_model() {
        let db = testdb().await;
        let h = this_hour();
        seed(&db, 1, "a", h, 10, 1).await;
        seed(&db, 2, "a", h, 100, 1).await;
        seed(&db, 1, "b", h, 1000, 1).await;

        let only_key = Filter { key_id: Some(1), model: None };
        let (t, _) = totals(&db, range(Some("24h")), &only_key, &Costs::default()).await.unwrap();
        assert_eq!(t.prompt_tokens, 1010);

        let key_and_model = Filter { key_id: Some(1), model: Some("a".into()) };
        let (t, _) = totals(&db, range(Some("24h")), &key_and_model, &Costs::default()).await.unwrap();
        assert_eq!(t.prompt_tokens, 10);
    }

    #[tokio::test]
    async fn breakdown_by_model_and_by_key() {
        let db = testdb().await;
        let h = this_hour();
        seed(&db, 1, "a", h, 10, 1).await;
        seed(&db, 1, "a", h, 10, 1).await;
        seed(&db, 1, "b", h, 1, 1).await;

        let rows =
            breakdown(&db, range(Some("24h")), &Filter::default(), By::Model, 0, &Costs::default()).await.unwrap();
        assert_eq!(rows[0].name, "a");
        assert_eq!(rows[0].requests, 2);
        assert_eq!(rows[0].total_tokens(), 22);

        let per_key =
            breakdown(&db, range(Some("24h")), &Filter { key_id: Some(1), model: None }, By::Key, 0, &Costs::default())
                .await
                .unwrap();
        assert_eq!(per_key.len(), 1);
        assert_eq!(per_key[0].requests, 3);
    }

    #[tokio::test]
    async fn totals_by_key_covers_every_key() {
        let db = testdb().await;
        let h = this_hour();
        seed(&db, 1, "a", h, 10, 1).await;
        seed(&db, 2, "a", h, 3, 1).await;
        let map = totals_by_key(&db).await.unwrap();
        assert_eq!(map[&1].total_tokens(), 11);
        assert_eq!(map[&2].total_tokens(), 4);
    }

    async fn set_gpu(db: &Db, model: &'static str, gpu_ms: i64) {
        db.call(move |c| Ok(c.execute("UPDATE usage_hourly SET gpu_ms = ?1 WHERE model = ?2", (gpu_ms, model))?))
            .await
            .unwrap();
    }

    #[test]
    fn perf_formulas() {
        let r = Rates::default();
        let p = Perf {
            split_prompt_ms: 3_600_000,
            split_prompt_tokens: 1_000_000,
            split_output_ms: 7_200_000,
            split_completion_tokens: 1_000_000,
            cmp_gpu_ms: 3_600_000,
            cmp_prompt_tokens: 400_000,
            cmp_completion_tokens: 100_000,
            first_token_sum_ms: 900,
            first_token_n: 3,
            gen_sum_ms: 500,
            gen_tokens: 20,
            ..Default::default()
        };
        let near = |got: Option<f64>, want: f64| assert!((got.unwrap() - want).abs() < 1e-9, "{got:?} {want}");
        let s = Spend::new(&p, Pricing::Electricity, &r);
        near(s.price_in(), 0.0925);
        near(s.price_out(), 0.185);
        near(s.price_combined(), 0.185);
        near(p.tokens_per_sec(), 40.0);
        assert_eq!(p.first_token_ms(), Some(300));

        let none = Perf::default();
        let s = Spend::new(&none, Pricing::Electricity, &r);
        assert!(s.price_in().is_none() && s.price_out().is_none() && s.price_combined().is_none());
        assert!(s.cost().is_none());
        assert!(none.tokens_per_sec().is_none() && none.first_token_ms().is_none());
    }

    #[tokio::test]
    async fn gpu_time_reaches_every_query() {
        let db = testdb().await;
        seed(&db, 1, "a", this_hour(), 10, 1).await;
        set_gpu(&db, "a", 3_600_000).await;
        let (r, f, costs) = (range(Some("24h")), Filter::default(), Costs::default());
        assert_eq!(totals(&db, r, &f, &costs).await.unwrap().1.gpu_ms, 3_600_000);
        for by in [By::Model, By::Key] {
            assert_eq!(breakdown(&db, r, &f, by, 0, &costs).await.unwrap()[0].spend.gpu_ms, 3_600_000);
        }
        assert_eq!(totals_by_key(&db).await.unwrap()[&1].perf.gpu_ms, 3_600_000);
        let s = series(&db, r, &f, &costs).await.unwrap();
        assert_eq!(s.cost.len(), s.buckets.len());
        assert!((s.cost.iter().sum::<f64>() - 0.0925).abs() < 1e-9);
        assert_eq!(s.cost.iter().filter(|c| **c > 0.0).count(), 1);
    }

    #[tokio::test]
    async fn each_backend_is_charged_its_own_way() {
        use crate::cost::{save_pricing, TokenPrices};
        let db = testdb().await;
        let add = |name: &'static str| crate::registry::add_backend(&db, name, "http://x", None, false);
        let (local, api, plan) = (add("local").await.unwrap(), add("api").await.unwrap(), add("plan").await.unwrap());
        for (model, backend) in [("own", Some(local)), ("cheap", Some(api)), ("big", Some(api)), ("sub", Some(plan))] {
            seed(&db, 1, model, this_hour(), 1_000_000, 500_000).await;
            db.call(move |c| {
                Ok(c.execute(
                    "UPDATE usage_hourly SET backend_id = ?1, upstream_name = 'up/' || model, gpu_ms = 3600000,
                        cmp_gpu_ms = 3600000, cmp_prompt_tokens = 1000000, cmp_completion_tokens = 500000,
                        cmp_cached_tokens = 400000, cmp_cache_write_tokens = 200000,
                        cmp_cache_write_1h_tokens = 100000 WHERE model = ?2",
                    rusqlite::params![backend, model],
                )?)
            })
            .await
            .unwrap();
        }
        let default = TokenPrices {
            input: 1.0,
            cached: Some(0.5),
            cache_write: Some(1.0),
            cache_write_1h: Some(2.0),
            output: 2.0,
        };
        let big = TokenPrices { input: 10.0, output: 20.0, ..Default::default() };
        save_pricing(&db, api, Pricing::Tokens(default), [("up/big".to_string(), big)].into()).await.unwrap();
        save_pricing(&db, plan, Pricing::Flat, Default::default()).await.unwrap();

        let costs = Costs::load(&db).await.unwrap();
        let (r, f) = (range(Some("24h")), Filter::default());
        let rows = breakdown(&db, r, &f, By::Model, 0, &costs).await.unwrap();
        let spend = |name: &str| rows.iter().find(|r| r.name == name).unwrap().spend;
        let near = |got: Option<f64>, want: f64| assert!((got.unwrap() - want).abs() < 1e-9, "{got:?} {want}");
        near(spend("own").cost(), 0.0925);
        near(spend("cheap").cost(), 0.4 + 0.2 + 0.1 + 0.2 + 1.0);
        near(spend("cheap").price_in(), 0.9);
        near(spend("cheap").price_out(), 2.0);
        near(spend("cheap").price_combined(), 1.9 / 1.5);
        near(spend("big").cost(), 20.0);
        near(spend("sub").cost(), 0.0);
        assert!(spend("sub").price_in().is_none());
        assert_eq!((spend("own").gpu_ms, spend("cheap").gpu_ms, spend("sub").gpu_ms), (3_600_000, 0, 0));

        let total = 0.0925 + 1.9 + 20.0;
        let (t, s) = totals(&db, r, &f, &costs).await.unwrap();
        assert_eq!((t.requests, s.gpu_ms), (4, 3_600_000));
        near(s.cost(), total);
        let by_key = breakdown(&db, r, &f, By::Key, 0, &costs).await.unwrap();
        assert_eq!(by_key.len(), 1);
        near(by_key[0].spend.cost(), total);
        near(Some(series(&db, r, &f, &costs).await.unwrap().cost.iter().sum()), total);
    }

    #[tokio::test]
    async fn usage_without_a_backend_goes_by_its_alias() {
        let db = testdb().await;
        let b = crate::registry::add_backend(&db, "plan", "http://x", None, false).await.unwrap();
        crate::registry::add_model(&db, b, "up/a", "a").await.unwrap();
        crate::cost::save_pricing(&db, b, Pricing::Flat, Default::default()).await.unwrap();
        for model in ["a", "gone"] {
            seed(&db, 1, model, this_hour(), 10, 1).await;
            set_gpu(&db, model, 3_600_000).await;
        }
        let costs = Costs::load(&db).await.unwrap();
        let (_, s) = totals(&db, range(Some("24h")), &Filter::default(), &costs).await.unwrap();
        assert_eq!(s.gpu_ms, 3_600_000, "only the alias that no longer exists counts as electricity");
    }

    #[test]
    fn durations_are_short() {
        for (ms, want) in
            [(0, "0 ms"), (850, "850 ms"), (1400, "1.4 s"), (42_000, "42 s"), (720_000, "12 min"), (7_560_000, "2.1 h")]
        {
            assert_eq!(fmt_duration(ms), want);
        }
    }

    #[test]
    fn counts_are_grouped() {
        assert_eq!(fmt_count(0), "0");
        assert_eq!(fmt_count(999), "999");
        assert_eq!(fmt_count(1_483_920), "1 483 920");
    }
}
