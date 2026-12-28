use crate::db::{now, Db};
use crate::metering::Usage;
use crate::toolcalls::{self, Extracted};
use anyhow::Result;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;

#[derive(Debug, Clone)]
pub struct LogRecord {
    pub id: String,
    pub ts: i64,
    pub key_id: Option<i64>,
    pub model: Option<String>,
    /// The backend it was routed to, and the backend's name for the model.
    pub backend_id: Option<i64>,
    pub upstream_name: Option<String>,
    pub endpoint: String,
    pub status: u16,
    pub latency_ms: u32,
    pub ttfb_ms: Option<u32>,
    pub usage: Usage,
    pub usage_source: &'static str,
    pub error: Option<String>,
    pub req_headers: String,
    pub resp_headers: String,
    pub req_body: bytes::Bytes,
    pub resp_body: bytes::Bytes,
    /// Time spent waiting for a backend's concurrency limit; `None` when the
    /// backend has none.
    pub queue_ms: Option<u32>,
    /// `None` when not measured: no model, a failed request, no GPU work.
    pub gpu: Option<crate::gpu::Measured>,
}

/// Bodies above this many queued bytes are dropped; see `Config::log_queue_max_bytes`.
pub const DEFAULT_QUEUE_MAX_BYTES: usize = 256 * 1024 * 1024;
const BATCH: usize = 64;
const REJECTED_QUEUE: usize = 10_000;
const LEAN_ALARM: usize = 100_000;

/// Sends request records to the writer. Never blocks and never fails the
/// request: a record with a valid key always gets its row and usage, at worst
/// without its bodies; a rejected (401) record may be dropped under a flood.
#[derive(Clone)]
pub struct LogWriter(Arc<Shared>);

struct Senders {
    /// Records with bodies, admitted against the byte budget.
    full: mpsc::UnboundedSender<(LogRecord, usize)>,
    /// Records whose bodies didn't fit. Never drops.
    lean: mpsc::UnboundedSender<LogRecord>,
    /// 401s, bounded so unauthenticated callers can't grow memory.
    rejected: mpsc::Sender<LogRecord>,
}

struct Shared {
    senders: std::sync::RwLock<Option<Senders>>,
    budget: usize,
    reserved: AtomicUsize,
    /// High-water mark of `reserved`, for the load test.
    max_reserved: AtomicUsize,
    lean_len: AtomicUsize,
    lean_alarm: AtomicBool,
    rejected_dropped: AtomicU64,
    last_drop_warn: AtomicI64,
    /// Records accepted and not yet written or given up.
    queued: AtomicUsize,
}

impl Shared {
    fn release(&self, bytes: usize) {
        self.reserved.fetch_sub(bytes, Ordering::SeqCst);
    }

    /// Reserves `bytes` of the body budget, if they fit.
    fn reserve(&self, bytes: usize) -> bool {
        self.reserved
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |cur| cur.checked_add(bytes).filter(|n| *n <= self.budget))
            .map(|prev| self.max_reserved.fetch_max(prev + bytes, Ordering::SeqCst))
            .is_ok()
    }
}

impl LogWriter {
    pub fn send(&self, mut rec: LogRecord) {
        let sh = &self.0;
        let guard = sh.senders.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(tx) = guard.as_ref() else {
            tracing::warn!("log writer closed, dropping record {}", rec.id);
            return;
        };
        let bytes = rec.req_body.len() + rec.resp_body.len();
        if sh.reserve(bytes) {
            match tx.full.send((rec, bytes)) {
                Ok(()) => {
                    sh.queued.fetch_add(1, Ordering::SeqCst);
                    return;
                }
                Err(e) => {
                    sh.release(bytes);
                    rec = e.0 .0;
                }
            }
        }
        rec.req_body = Default::default();
        rec.resp_body = Default::default();
        let n = sh.lean_len.fetch_add(1, Ordering::SeqCst) + 1;
        if n > LEAN_ALARM && !sh.lean_alarm.swap(true, Ordering::SeqCst) {
            tracing::error!("log writer is {n} records behind; bodies are being dropped, usage is kept");
        }
        if tx.lean.send(rec).is_ok() {
            sh.queued.fetch_add(1, Ordering::SeqCst);
        } else {
            sh.lean_len.fetch_sub(1, Ordering::SeqCst);
            tracing::error!("log writer stopped, a usage record was lost");
        }
    }

    /// For requests turned away before a key was found. Dropped, and counted,
    /// once 10 000 are waiting.
    pub fn send_rejected(&self, rec: LogRecord) {
        let sh = &self.0;
        let guard = sh.senders.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(tx) = guard.as_ref() else { return };
        if tx.rejected.try_send(rec).is_ok() {
            sh.queued.fetch_add(1, Ordering::SeqCst);
        } else {
            let n = sh.rejected_dropped.fetch_add(1, Ordering::SeqCst) + 1;
            let t = now();
            let last = sh.last_drop_warn.load(Ordering::SeqCst);
            if t - last >= 60 && sh.last_drop_warn.compare_exchange(last, t, Ordering::SeqCst, Ordering::SeqCst).is_ok()
            {
                tracing::warn!("rejected-request log is full; {n} rejected requests not logged so far");
            }
        }
    }

    /// Stops accepting records. The writer finishes what is queued and exits;
    /// `LogDrain::finish` waits for that.
    pub fn close(&self) {
        self.0.senders.write().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    }

    /// The most body bytes ever queued at once. For the load test.
    #[doc(hidden)]
    pub fn max_reserved_bytes(&self) -> usize {
        self.0.max_reserved.load(Ordering::SeqCst)
    }

    /// How many rejected-request records were dropped because their queue was full.
    pub fn rejected_dropped(&self) -> u64 {
        self.0.rejected_dropped.load(Ordering::SeqCst)
    }
}

/// The writer task, for waiting on it at shutdown.
pub struct LogDrain {
    handle: tokio::task::JoinHandle<()>,
    shared: Arc<Shared>,
}

impl LogDrain {
    /// Waits up to `timeout` for the writer to write everything queued, after
    /// `LogWriter::close`. Returns how many records were left unwritten.
    pub async fn finish(self, timeout: std::time::Duration) -> usize {
        let _ = tokio::time::timeout(timeout, self.handle).await;
        self.shared.queued.load(Ordering::SeqCst)
    }
}

pub(crate) fn compress(data: &[u8]) -> Vec<u8> {
    zstd::encode_all(data, 3).unwrap_or_else(|_| data.to_vec())
}

/// A record ready to write: bodies compressed and tool calls extracted, so
/// the connection is held only for the inserts.
pub(crate) struct Prepared {
    /// The record with its bodies already moved into `req_z` / `resp_z`.
    rec: LogRecord,
    req_z: Vec<u8>,
    resp_z: Vec<u8>,
    tools: Extracted,
    bodies_dropped: bool,
}

/// A record id that makes `prepare` panic, for testing the writer's fallback.
#[cfg(test)]
pub(crate) const PANIC_ON_PREPARE: &str = "panic-on-prepare";

/// CPU work only; run it off the async threads.
pub(crate) fn prepare(mut rec: LogRecord, bodies_dropped: bool) -> Prepared {
    #[cfg(test)]
    if rec.id == PANIC_ON_PREPARE && !bodies_dropped {
        panic!("simulated failure while preparing a log record");
    }
    let tools = if bodies_dropped { Extracted::default() } else { toolcalls::extract(&rec) };
    let req_z = compress(&rec.req_body);
    let resp_z = compress(&rec.resp_body);
    rec.req_body = Default::default();
    rec.resp_body = Default::default();
    Prepared { rec, req_z, resp_z, tools, bodies_dropped }
}

/// `prepare`, but a record whose bodies can't be prepared (a panic in
/// compression or tool-call parsing) is still written, without them, so its
/// row and usage survive.
fn prepare_or_lean(rec: LogRecord, bodies_dropped: bool) -> Prepared {
    let shell = LogRecord { req_body: Default::default(), resp_body: Default::default(), ..rec.clone() };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| prepare(rec, bodies_dropped))) {
        Ok(p) => p,
        Err(_) => {
            tracing::error!("log record {} could not be prepared; writing it without bodies", shell.id);
            prepare(shell, true)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteOutcome {
    Written,
    /// Failed on its own for a reason of its own; logged and given up.
    Discarded,
    /// Failed because of the database, not the record: try again later.
    Retry,
}

/// Errors that say the database is busy or unwritable right now, rather than
/// that the record is bad.
pub(crate) fn is_retryable(e: &anyhow::Error) -> bool {
    use rusqlite::ErrorCode::*;
    match e.downcast_ref::<rusqlite::Error>() {
        Some(rusqlite::Error::SqliteFailure(f, _)) => {
            matches!(f.code, DatabaseBusy | DatabaseLocked | DiskFull | ReadOnly | SystemIoFailure | CannotOpen)
        }
        _ => false,
    }
}

fn insert_parts(
    tx: &mut rusqlite::Transaction,
    rec: &LogRecord,
    req_z: &[u8],
    resp_z: &[u8],
    tools: &Extracted,
    bodies_dropped: bool,
) -> Result<()> {
    tx.execute(
        "INSERT INTO requests (id, ts, key_id, model, endpoint, status, latency_ms, ttfb_ms,
            prompt_tokens, completion_tokens, usage_source, error, req_headers, resp_headers,
            req_body, resp_body, bodies_dropped, queue_ms,
            gpu_prompt_ms, gpu_output_ms, gpu_unsplit_ms, first_token_ms, gen_ms,
            backend_id, upstream_name, cached_tokens, cache_write_tokens, cache_write_1h_tokens)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28)",
        rusqlite::params![
            rec.id,
            rec.ts,
            rec.key_id,
            rec.model,
            rec.endpoint,
            rec.status,
            rec.latency_ms,
            rec.ttfb_ms,
            rec.usage.prompt_tokens,
            rec.usage.completion_tokens,
            rec.usage_source,
            rec.error,
            rec.req_headers,
            rec.resp_headers,
            req_z,
            resp_z,
            bodies_dropped as i64,
            rec.queue_ms,
            rec.gpu.map(|g| g.prompt_ms),
            rec.gpu.map(|g| g.output_ms),
            rec.gpu.map(|g| g.unsplit_ms),
            rec.gpu.and_then(|g| g.first_token_ms),
            rec.gpu.and_then(|g| g.gen_ms),
            rec.backend_id,
            rec.upstream_name,
            rec.usage.cached_tokens,
            rec.usage.cache_write_tokens,
            rec.usage.cache_write_1h_tokens,
        ],
    )?;
    let hour = rec.ts - rec.ts % 3600;
    // Each group of sums takes a request whole or not at all, so a price is
    // always the time and the tokens of the same requests.
    let gpu = rec.gpu.unwrap_or_default();
    let (prompt, completion) = (rec.usage.prompt_tokens, rec.usage.completion_tokens);
    let exact = rec.gpu.is_some() && crate::gpu::comparable(rec.usage, rec.usage_source);
    let split = exact && gpu.is_split();
    let gen_ms = gpu.gen_ms.filter(|ms| exact && *ms > 0 && completion > 0);
    let only = |cond: bool, v: u32| if cond { v } else { 0 };
    // An alias has one backend at a time. If it moves to another one, the rest
    // of that hour stays with the first: a backend in the primary key would
    // leave older versions, after a downgrade, unable to write the table.
    tx.execute(
        "INSERT INTO usage_hourly (key_id, model, hour, n_requests, prompt_tokens, completion_tokens, n_errors,
            gpu_ms, cmp_gpu_ms, cmp_prompt_tokens, cmp_completion_tokens, split_prompt_ms, split_output_ms,
            split_prompt_tokens, split_completion_tokens, first_token_sum_ms, first_token_n, gen_sum_ms, gen_tokens,
            backend_id, upstream_name, cmp_cached_tokens, cmp_cache_write_tokens, cmp_cache_write_1h_tokens)
         VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21,
            ?22, ?23)
         ON CONFLICT(key_id, model, hour) DO UPDATE SET
            n_requests = n_requests + 1,
            prompt_tokens = prompt_tokens + excluded.prompt_tokens,
            completion_tokens = completion_tokens + excluded.completion_tokens,
            n_errors = n_errors + excluded.n_errors,
            gpu_ms = gpu_ms + excluded.gpu_ms,
            cmp_gpu_ms = cmp_gpu_ms + excluded.cmp_gpu_ms,
            cmp_prompt_tokens = cmp_prompt_tokens + excluded.cmp_prompt_tokens,
            cmp_completion_tokens = cmp_completion_tokens + excluded.cmp_completion_tokens,
            split_prompt_ms = split_prompt_ms + excluded.split_prompt_ms,
            split_output_ms = split_output_ms + excluded.split_output_ms,
            split_prompt_tokens = split_prompt_tokens + excluded.split_prompt_tokens,
            split_completion_tokens = split_completion_tokens + excluded.split_completion_tokens,
            first_token_sum_ms = first_token_sum_ms + excluded.first_token_sum_ms,
            first_token_n = first_token_n + excluded.first_token_n,
            gen_sum_ms = gen_sum_ms + excluded.gen_sum_ms,
            gen_tokens = gen_tokens + excluded.gen_tokens,
            backend_id = COALESCE(backend_id, excluded.backend_id),
            upstream_name = COALESCE(upstream_name, excluded.upstream_name),
            cmp_cached_tokens = cmp_cached_tokens + excluded.cmp_cached_tokens,
            cmp_cache_write_tokens = cmp_cache_write_tokens + excluded.cmp_cache_write_tokens,
            cmp_cache_write_1h_tokens = cmp_cache_write_1h_tokens + excluded.cmp_cache_write_1h_tokens",
        rusqlite::params![
            rec.key_id.unwrap_or(-1),
            rec.model.as_deref().unwrap_or(""),
            hour,
            rec.usage.prompt_tokens,
            rec.usage.completion_tokens,
            (rec.status >= 400) as i64,
            gpu.total_ms(),
            only(exact, gpu.total_ms()),
            only(exact, prompt),
            only(exact, completion),
            only(split, gpu.prompt_ms),
            only(split, gpu.output_ms),
            only(split, prompt),
            only(split, completion),
            gpu.first_token_ms.unwrap_or(0),
            gpu.first_token_ms.is_some() as i64,
            gen_ms.unwrap_or(0),
            only(gen_ms.is_some(), completion),
            rec.backend_id,
            rec.upstream_name,
            only(exact, rec.usage.cached_tokens),
            only(exact, rec.usage.cache_write_tokens),
            only(exact, rec.usage.cache_write_1h_tokens),
        ],
    )?;
    // Under a savepoint so a tool-call failure rolls back only itself: the
    // request row and its usage are the record, tool calls are a reading of it.
    {
        let mut sp = tx.savepoint()?;
        match toolcalls::store(&sp, rec, tools) {
            Ok(()) => sp.commit()?,
            Err(e) => {
                tracing::warn!("tool-call extraction for {} skipped: {e}", rec.id);
                sp.rollback()?;
            }
        }
    }
    Ok(())
}

/// Writes one record in its own transaction. For tests.
#[cfg(test)]
pub(crate) fn insert_record(c: &mut rusqlite::Connection, rec: &LogRecord, tools: &Extracted) -> Result<()> {
    let mut tx = c.transaction()?;
    insert_parts(&mut tx, rec, &compress(&rec.req_body), &compress(&rec.resp_body), tools, false)?;
    tx.commit()?;
    Ok(())
}

fn write_all(c: &mut rusqlite::Connection, batch: &[Prepared]) -> Result<()> {
    let mut tx = c.transaction()?;
    for p in batch {
        insert_parts(&mut tx, &p.rec, &p.req_z, &p.resp_z, &p.tools, p.bodies_dropped)?;
    }
    tx.commit()?;
    Ok(())
}

/// Writes a batch in one transaction. If that fails, each record is written
/// in its own, so one bad record cannot cost the others their usage rows.
pub(crate) fn write_batch(c: &mut rusqlite::Connection, batch: &[Prepared]) -> Vec<WriteOutcome> {
    if batch.len() > 1 && write_all(c, batch).is_ok() {
        return vec![WriteOutcome::Written; batch.len()];
    }
    batch
        .iter()
        .map(|p| match write_all(c, std::slice::from_ref(p)) {
            Ok(()) => WriteOutcome::Written,
            Err(e) if is_retryable(&e) => {
                tracing::warn!("log write for {} will be retried: {e}", p.rec.id);
                WriteOutcome::Retry
            }
            Err(e) => {
                tracing::error!("log record {} discarded: {e}", p.rec.id);
                WriteOutcome::Discarded
            }
        })
        .collect()
}

pub fn spawn_writer(db: Db) -> LogWriter {
    spawn_writer_with(db, DEFAULT_QUEUE_MAX_BYTES).0
}

struct Receivers {
    full: mpsc::UnboundedReceiver<(LogRecord, usize)>,
    lean: mpsc::UnboundedReceiver<LogRecord>,
    rejected: mpsc::Receiver<LogRecord>,
}

/// (record, bodies dropped, reserved bytes)
type Item = (LogRecord, bool, usize);

impl Receivers {
    /// Waits for one record, then takes whatever else is ready, up to a batch.
    /// `None` once every queue is closed and empty.
    async fn next_batch(&mut self, sh: &Shared) -> Option<Vec<Item>> {
        let first = tokio::select! {
            Some(r) = self.lean.recv() => { sh.lean_len.fetch_sub(1, Ordering::SeqCst); (r, true, 0) }
            Some((r, n)) = self.full.recv() => (r, false, n),
            Some(r) = self.rejected.recv() => (r, false, 0),
            else => return None,
        };
        let mut out = vec![first];
        while out.len() < BATCH {
            if let Ok(r) = self.lean.try_recv() {
                sh.lean_len.fetch_sub(1, Ordering::SeqCst);
                out.push((r, true, 0));
            } else if let Ok((r, n)) = self.full.try_recv() {
                out.push((r, false, n));
            } else if let Ok(r) = self.rejected.try_recv() {
                out.push((r, false, 0));
            } else {
                break;
            }
        }
        if sh.lean_len.load(Ordering::SeqCst) <= LEAN_ALARM {
            sh.lean_alarm.store(false, Ordering::SeqCst);
        }
        Some(out)
    }
}

pub fn spawn_writer_with(db: Db, max_queue_bytes: usize) -> (LogWriter, LogDrain) {
    let (full_tx, full) = mpsc::unbounded_channel();
    let (lean_tx, lean) = mpsc::unbounded_channel();
    let (rejected_tx, rejected) = mpsc::channel(REJECTED_QUEUE);
    let shared = Arc::new(Shared {
        senders: std::sync::RwLock::new(Some(Senders { full: full_tx, lean: lean_tx, rejected: rejected_tx })),
        budget: max_queue_bytes,
        reserved: AtomicUsize::new(0),
        max_reserved: AtomicUsize::new(0),
        lean_len: AtomicUsize::new(0),
        lean_alarm: AtomicBool::new(false),
        rejected_dropped: AtomicU64::new(0),
        last_drop_warn: AtomicI64::new(0),
        queued: AtomicUsize::new(0),
    });
    let sh = shared.clone();
    let mut rx = Receivers { full, lean, rejected };
    let handle = tokio::spawn(async move {
        // Records the database refused for a reason of its own (busy, disk
        // full): kept, with their reserved bytes, and retried before new ones.
        let mut pending: Vec<(Prepared, usize)> = Vec::new();
        let mut backoff = std::time::Duration::from_secs(1);
        loop {
            if pending.is_empty() {
                let Some(items) = rx.next_batch(&sh).await else { break };
                let n_items = items.len();
                let n_bytes: usize = items.iter().map(|i| i.2).sum();
                // Compressed and parsed before the connection is taken.
                match tokio::task::spawn_blocking(move || {
                    items.into_iter().map(|(r, dropped, n)| (prepare_or_lean(r, dropped), n)).collect::<Vec<_>>()
                })
                .await
                {
                    Ok(p) => pending = p,
                    Err(e) => {
                        tracing::error!("log preparation failed: {e}");
                        sh.queued.fetch_sub(n_items, Ordering::SeqCst);
                        sh.release(n_bytes);
                        continue;
                    }
                }
            }
            let (batch, reserved): (Vec<Prepared>, Vec<usize>) = std::mem::take(&mut pending).into_iter().unzip();
            let res = db
                .call_log(move |c| {
                    let out = write_batch(c, &batch);
                    Ok((batch, out))
                })
                .await;
            let (batch, outcomes) = match res {
                Ok(r) => r,
                Err(e) => {
                    // The blocking task itself failed; its records are gone.
                    tracing::error!("log writer failed: {e}");
                    reserved.iter().for_each(|n| sh.release(*n));
                    sh.queued.fetch_sub(reserved.len(), Ordering::SeqCst);
                    continue;
                }
            };
            for ((p, n), o) in batch.into_iter().zip(reserved).zip(outcomes) {
                match o {
                    WriteOutcome::Retry => pending.push((p, n)),
                    WriteOutcome::Written | WriteOutcome::Discarded => {
                        sh.release(n);
                        sh.queued.fetch_sub(1, Ordering::SeqCst);
                    }
                }
            }
            if pending.is_empty() {
                backoff = std::time::Duration::from_secs(1);
            } else {
                tracing::error!("{} log records could not be written; retrying in {:?}", pending.len(), backoff);
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(std::time::Duration::from_secs(30));
            }
        }
    });
    (LogWriter(shared.clone()), LogDrain { handle, shared })
}

/// Bytes of the database in use. Deleting rows frees pages inside the file for
/// reuse but never shrinks it, so the file size cannot show that a prune worked.
pub fn used_bytes(c: &rusqlite::Connection) -> Result<i64> {
    Ok(c.query_row(
        "SELECT (page_count - freelist_count) * page_size
         FROM pragma_page_count(), pragma_freelist_count(), pragma_page_size()",
        [],
        |r| r.get(0),
    )?)
}

/// Deletes request rows older than `max_age_secs`, then oldest-first until the
/// data in the DB fits `max_db_bytes`. Returns rows deleted.
///
/// The hourly usage rollup has its own, separate age limit. It used to share
/// the request cutoff, which meant a week of body retention also threw away
/// every statistic older than a week — and the rollup is a few dozen bytes an
/// hour, so there is no reason for it to go when the payloads do.
/// `usage_max_age_secs` of `None` keeps it forever.
pub async fn prune(
    db: &Db,
    max_age_secs: Option<i64>,
    max_db_bytes: Option<i64>,
    usage_max_age_secs: Option<i64>,
) -> Result<u64> {
    db.call_log(move |c| {
        let mut deleted = 0u64;
        if let Some(age) = max_age_secs {
            let cutoff = now() - age;
            deleted += c.execute("DELETE FROM requests WHERE ts < ?1", [cutoff])? as u64;
            // Tool calls carry payload (arguments, results) and go with it.
            c.execute("DELETE FROM tool_calls WHERE ts < ?1", [cutoff])?;
        }
        if let Some(age) = usage_max_age_secs {
            c.execute("DELETE FROM usage_hourly WHERE hour < ?1", [now() - age])?;
            c.execute("DELETE FROM tool_usage_hourly WHERE hour < ?1", [now() - age])?;
        }
        if let Some(max_bytes) = max_db_bytes {
            loop {
                if used_bytes(c)? <= max_bytes {
                    break;
                }
                // The same 200 requests' tool calls first, by primary-key
                // prefix, rather than an orphan sweep over the whole table
                // on every batch.
                c.execute(
                    "DELETE FROM tool_calls WHERE request_id IN
                       (SELECT id FROM requests ORDER BY ts ASC LIMIT 200)",
                    [],
                )?;
                let n = c.execute(
                    "DELETE FROM requests WHERE id IN
                       (SELECT id FROM requests ORDER BY ts ASC LIMIT 200)",
                    [],
                )?;
                if n == 0 {
                    break;
                }
                deleted += n as u64;
            }
        }
        Ok(deleted)
    })
    .await
}

pub async fn get_setting(db: &Db, key: &str) -> Result<Option<String>> {
    let key = key.to_string();
    db.call(move |c| {
        let v = c.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| r.get(0)).map(Some).or_else(
            |e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                e => Err(e),
            },
        )?;
        Ok(v)
    })
    .await
}

pub async fn set_setting(db: &Db, key: &str, value: &str) -> Result<()> {
    let key = key.to_string();
    let value = value.to_string();
    db.call(move |c| {
        c.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![key, value],
        )?;
        Ok(())
    })
    .await
}

pub fn spawn_pruner(db: Db) {
    tokio::spawn(async move {
        loop {
            // Expired sessions are already refused at lookup, but a dead row
            // is still a row: sweep them so the table tracks live sessions
            // rather than every login since the database was made.
            let _ = db
                .call(|c| {
                    c.execute("DELETE FROM sessions WHERE expires_at < ?1", [now()])?;
                    Ok(())
                })
                .await;
            let max_age =
                get_setting(&db, "retention_max_age_secs").await.ok().flatten().and_then(|v| v.parse::<i64>().ok());
            let max_bytes =
                get_setting(&db, "retention_max_db_bytes").await.ok().flatten().and_then(|v| v.parse::<i64>().ok());
            let usage_max_age = get_setting(&db, "retention_usage_max_age_secs")
                .await
                .ok()
                .flatten()
                .and_then(|v| v.parse::<i64>().ok());
            if max_age.is_some() || max_bytes.is_some() || usage_max_age.is_some() {
                match prune(&db, max_age, max_bytes, usage_max_age).await {
                    Ok(n) if n > 0 => tracing::info!("retention pruned {n} request records"),
                    Ok(_) => {}
                    Err(e) => tracing::error!("retention pruning failed: {e}"),
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
        }
    });
}

/// A log row's bodies, decompressed.
#[derive(Debug, Default)]
pub struct Bodies {
    pub req: Vec<u8>,
    pub resp: Vec<u8>,
    /// The writer was too far behind to keep them; see `LogWriter::send`.
    pub dropped: bool,
}

/// Returns the decompressed bodies for a log row.
pub async fn get_bodies(db: &Db, id: &str) -> Result<Option<Bodies>> {
    let id = id.to_string();
    db.call(move |c| {
        let row = c
            .query_row("SELECT req_body, resp_body, bodies_dropped FROM requests WHERE id = ?1", [id], |r| {
                Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?, r.get::<_, i64>(2)? != 0))
            })
            .map(Some)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                e => Err(e),
            })?;
        Ok(row.map(|(rq, rs, dropped)| Bodies {
            req: zstd::decode_all(&rq[..]).unwrap_or(rq),
            resp: zstd::decode_all(&rs[..]).unwrap_or(rs),
            dropped,
        }))
    })
    .await
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::keys::testdb;
    use serde_json::json;

    fn rec(ts: i64) -> LogRecord {
        LogRecord {
            gpu: None,
            queue_ms: None,
            backend_id: None,
            upstream_name: None,
            id: ulid::Ulid::generate().to_string(),
            ts,
            key_id: Some(1),
            model: Some("m".into()),
            endpoint: "/v1/chat/completions".into(),
            status: 200,
            latency_ms: 50,
            ttfb_ms: Some(10),
            usage: Usage { prompt_tokens: 5, completion_tokens: 7, ..Default::default() },
            usage_source: "upstream",
            error: None,
            req_headers: "{}".into(),
            resp_headers: "{}".into(),
            req_body: b"request-payload".to_vec().into(),
            resp_body: b"response-payload".to_vec().into(),
        }
    }

    async fn count(db: &Db) -> i64 {
        db.call(|c| Ok(c.query_row("SELECT count(*) FROM requests", [], |r| r.get(0))?)).await.unwrap()
    }

    /// A chat-completions record whose bodies are the given JSON.
    pub(crate) fn chat_rec(
        id: &str,
        ts: i64,
        key: i64,
        status: u16,
        req: serde_json::Value,
        resp: serde_json::Value,
    ) -> LogRecord {
        LogRecord {
            id: id.into(),
            key_id: Some(key),
            endpoint: "/v1/chat/completions".into(),
            status,
            req_body: req.to_string().into_bytes().into(),
            resp_body: resp.to_string().into_bytes().into(),
            ..rec(ts)
        }
    }

    pub(crate) async fn log(db: &Db, r: LogRecord) {
        let x = toolcalls::extract(&r);
        db.call(move |c| insert_record(c, &r, &x)).await.unwrap();
    }

    pub(crate) fn emits(calls: &[(&str, &str)]) -> serde_json::Value {
        let tcs: Vec<_> = calls
            .iter()
            .map(|(id, t)| json!({"id": id, "type": "function", "function": {"name": t, "arguments": "{}"}}))
            .collect();
        json!({"choices": [{"message": {"tool_calls": tcs}}]})
    }

    /// A request carrying the assistant turn that issued `calls` and one tool
    /// message per `(id, content)`.
    pub(crate) fn answers(calls: &[(&str, &str)], results: &[(&str, &str)]) -> serde_json::Value {
        let mut messages = vec![json!({"role": "user", "content": "go"})];
        messages.push(emits(calls)["choices"][0]["message"].clone());
        messages[1]["role"] = json!("assistant");
        for (id, content) in results {
            messages.push(json!({"role": "tool", "tool_call_id": id, "content": content}));
        }
        json!({"messages": messages})
    }

    /// (request_id, result, result_request_id, result_status) per stored call.
    async fn stored(db: &Db) -> Vec<(String, Option<String>, Option<String>, Option<u16>)> {
        db.call(|c| {
            let mut st = c.prepare(
                "SELECT request_id, result, result_request_id, result_status
                 FROM tool_calls ORDER BY ts, request_id",
            )?;
            let rows = st
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<Vec<u8>>>(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows
                .into_iter()
                .map(|(id, res, rid, rs)| {
                    let res = res.map(|b| String::from_utf8(zstd::decode_all(&b[..]).unwrap()).unwrap());
                    (id, res, rid, rs)
                })
                .collect())
        })
        .await
        .unwrap()
    }

    async fn scalar(db: &Db, sql: &'static str) -> i64 {
        db.call(move |c| Ok(c.query_row(sql, [], |r| r.get(0))?)).await.unwrap()
    }

    fn measured(p: u32, o: u32, u: u32, first: Option<u32>, gen: Option<u32>) -> Option<crate::gpu::Measured> {
        Some(crate::gpu::Measured { prompt_ms: p, output_ms: o, unsplit_ms: u, first_token_ms: first, gen_ms: gen })
    }

    #[tokio::test]
    async fn rollup_sums_gpu_time_by_kind() {
        let db = testdb().await;
        let t = 7200;
        let usage = |prompt_tokens, completion_tokens| Usage { prompt_tokens, completion_tokens, ..Default::default() };
        let exact = LogRecord { usage: usage(10, 20), gpu: measured(100, 300, 50, Some(80), Some(300)), ..rec(t) };
        let id = exact.id.clone();
        log(&db, exact).await;
        log(&db, LogRecord { usage: usage(5, 5), gpu: measured(0, 0, 200, None, None), ..rec(t) }).await;
        log(
            &db,
            LogRecord {
                usage: usage(9, 900),
                usage_source: "estimated",
                gpu: measured(10, 90, 0, None, Some(90)),
                ..rec(t)
            },
        )
        .await;
        log(&db, rec(t)).await;
        for (col, want) in [
            ("n_requests", 4),
            ("gpu_ms", 750),
            ("cmp_gpu_ms", 650),
            ("cmp_prompt_tokens", 15),
            ("cmp_completion_tokens", 25),
            ("split_prompt_ms", 100),
            ("split_output_ms", 300),
            ("split_prompt_tokens", 10),
            ("split_completion_tokens", 20),
            ("first_token_sum_ms", 80),
            ("first_token_n", 1),
            ("gen_sum_ms", 300),
            ("gen_tokens", 20),
        ] {
            let sql = format!("SELECT SUM({col}) FROM usage_hourly");
            let got: i64 = db.call(move |c| Ok(c.query_row(&sql, [], |r| r.get(0))?)).await.unwrap();
            assert_eq!(got, want, "{col}");
        }
        let row: (u32, u32, u32, u32, u32) = db
            .call(move |c| {
                Ok(c.query_row(
                    "SELECT gpu_prompt_ms, gpu_output_ms, gpu_unsplit_ms, first_token_ms, gen_ms
                     FROM requests WHERE id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )?)
            })
            .await
            .unwrap();
        assert_eq!(row, (100, 300, 50, 80, 300));
        assert_eq!(scalar(&db, "SELECT count(*) FROM requests WHERE gpu_unsplit_ms IS NULL").await, 1);
    }

    #[tokio::test]
    async fn call_then_result_is_matched() {
        let db = testdb().await;
        let t = now();
        log(&db, chat_rec("A", t, 1, 200, json!({"messages": []}), emits(&[("c1", "t")]))).await;
        log(&db, chat_rec("B", t + 1, 1, 200, answers(&[("c1", "t")], &[("c1", "out")]), json!({}))).await;
        assert_eq!(stored(&db).await, vec![("A".into(), Some("out".into()), Some("B".into()), Some(200))]);
        assert_eq!(scalar(&db, "SELECT SUM(n_calls) FROM tool_usage_hourly").await, 1);
    }

    #[tokio::test]
    async fn resent_history_does_not_overwrite() {
        let db = testdb().await;
        let t = now();
        log(&db, chat_rec("A", t, 1, 200, json!({"messages": []}), emits(&[("c1", "t")]))).await;
        log(&db, chat_rec("B", t + 1, 1, 200, answers(&[("c1", "t")], &[("c1", "out")]), json!({}))).await;
        log(&db, chat_rec("C", t + 2, 1, 200, answers(&[("c1", "t")], &[("c1", "changed")]), json!({}))).await;
        let s = stored(&db).await;
        assert_eq!(s[0].1.as_deref(), Some("out"));
        assert_eq!(s[0].2.as_deref(), Some("B"));
    }

    #[tokio::test]
    async fn reused_ids_pick_newest_open_call() {
        let db = testdb().await;
        let t = now();
        log(&db, chat_rec("A", t, 1, 200, json!({"messages": []}), emits(&[("call_0", "t")]))).await;
        log(
            &db,
            chat_rec(
                "B",
                t + 1,
                1,
                200,
                answers(&[("call_0", "t")], &[("call_0", "first")]),
                emits(&[("call_0", "t")]),
            ),
        )
        .await;
        // C resends the old turn and answers the new call, both under `call_0`.
        let mut c_req = answers(&[("call_0", "t")], &[("call_0", "first")]);
        let msgs = c_req["messages"].as_array_mut().unwrap();
        msgs.push(json!({"role": "assistant", "tool_calls": [{"id": "call_0", "function": {"name": "t", "arguments": "{}"}}]}));
        msgs.push(json!({"role": "tool", "tool_call_id": "call_0", "content": "second"}));
        log(&db, chat_rec("C", t + 2, 1, 200, c_req, json!({}))).await;
        let s = stored(&db).await;
        assert_eq!((s[0].0.as_str(), s[0].1.as_deref()), ("A", Some("first")));
        assert_eq!((s[1].0.as_str(), s[1].1.as_deref()), ("B", Some("second")));
    }

    #[tokio::test]
    async fn dangling_call_does_not_absorb_resent_results() {
        let db = testdb().await;
        let t = now();
        // A's call is never answered; B..D are another conversation on the
        // same key, with the backend reusing `call_0` every turn.
        log(&db, chat_rec("A", t, 1, 200, json!({"messages": []}), emits(&[("call_0", "t")]))).await;
        log(&db, chat_rec("B", t + 1, 1, 200, json!({"messages": []}), emits(&[("call_0", "t")]))).await;
        log(
            &db,
            chat_rec("C", t + 2, 1, 200, answers(&[("call_0", "t")], &[("call_0", "x")]), emits(&[("call_0", "t")])),
        )
        .await;
        let mut d_req = answers(&[("call_0", "t")], &[("call_0", "x")]);
        let msgs = d_req["messages"].as_array_mut().unwrap();
        msgs.push(json!({"role": "assistant", "tool_calls": [{"id": "call_0", "function": {"name": "t", "arguments": "{}"}}]}));
        msgs.push(json!({"role": "tool", "tool_call_id": "call_0", "content": "y"}));
        log(&db, chat_rec("D", t + 3, 1, 200, d_req, json!({}))).await;
        let s = stored(&db).await;
        assert_eq!((s[0].0.as_str(), s[0].1.as_deref()), ("A", None), "dangling call stays open");
        assert_eq!((s[1].0.as_str(), s[1].1.as_deref()), ("B", Some("x")));
        assert_eq!((s[2].0.as_str(), s[2].1.as_deref()), ("C", Some("y")));
    }

    #[tokio::test]
    async fn other_key_cannot_match() {
        let db = testdb().await;
        let t = now();
        log(&db, chat_rec("A", t, 1, 200, json!({"messages": []}), emits(&[("c1", "t")]))).await;
        log(&db, chat_rec("B", t + 1, 2, 200, answers(&[("c1", "t")], &[("c1", "out")]), json!({}))).await;
        assert_eq!(stored(&db).await[0].1, None);
    }

    #[tokio::test]
    async fn failed_request_result_recorded() {
        let db = testdb().await;
        let t = now();
        log(&db, chat_rec("A", t, 1, 200, json!({"messages": []}), emits(&[("c1", "t")]))).await;
        log(&db, chat_rec("B", t + 1, 1, 400, answers(&[("c1", "t")], &[("c1", "huge")]), json!({"error": {}}))).await;
        let s = stored(&db).await;
        assert_eq!((s[0].1.as_deref(), s[0].3), (Some("huge"), Some(400)));
    }

    #[tokio::test]
    async fn garbage_bodies_still_log() {
        let db = testdb().await;
        let mut r = chat_rec("A", now(), 1, 200, json!({}), json!({}));
        r.req_body = b"not json".to_vec().into();
        log(&db, r).await;
        log(&db, chat_rec("B", now(), 1, 200, json!({"messages": 5}), json!({"choices": 5}))).await;
        assert_eq!(count(&db).await, 2);
        assert_eq!(scalar(&db, "SELECT SUM(n_requests) FROM usage_hourly").await, 2);
        assert_eq!(scalar(&db, "SELECT count(*) FROM tool_calls").await, 0);
    }

    #[tokio::test]
    async fn store_failure_keeps_log_row() {
        let db = testdb().await;
        db.call(|c| Ok(c.execute_batch("DROP TABLE tool_calls")?)).await.unwrap();
        log(&db, chat_rec("A", now(), 1, 200, json!({"messages": []}), emits(&[("c1", "t")]))).await;
        assert_eq!(count(&db).await, 1);
        assert_eq!(scalar(&db, "SELECT SUM(n_requests) FROM usage_hourly").await, 1);
    }

    #[tokio::test]
    async fn age_prune_covers_tool_calls() {
        let db = testdb().await;
        let old = now() - 30 * 86_400;
        log(&db, chat_rec("A", old, 1, 200, json!({"messages": []}), emits(&[("c1", "t")]))).await;
        log(&db, chat_rec("B", now(), 1, 200, json!({"messages": []}), emits(&[("c2", "t")]))).await;
        prune(&db, Some(7 * 86_400), None, None).await.unwrap();
        assert_eq!(scalar(&db, "SELECT count(*) FROM tool_calls").await, 1);
        assert_eq!(scalar(&db, "SELECT count(*) FROM tool_usage_hourly").await, 2);
        prune(&db, None, None, Some(7 * 86_400)).await.unwrap();
        assert_eq!(scalar(&db, "SELECT count(*) FROM tool_usage_hourly").await, 1);
    }

    #[tokio::test]
    async fn size_prune_keeps_what_fits() {
        let db = testdb().await;
        db.call(|c| {
            Ok(c.execute_batch(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000)
                 INSERT INTO requests (id, ts, endpoint, status, latency_ms, usage_source, req_body)
                 SELECT printf('%04d', i), i, '/v1/x', 200, 1, 'none', randomblob(8000) FROM n",
            )?)
        })
        .await
        .unwrap();
        let cap = db.call(|c| used_bytes(c)).await.unwrap() / 2;

        assert_eq!(prune(&db, None, Some(cap), None).await.unwrap(), 600);
        assert_eq!(scalar(&db, "SELECT min(ts) FROM requests").await, 601);
        assert!(db.call(|c| used_bytes(c)).await.unwrap() <= cap);
        assert_eq!(prune(&db, None, Some(cap), None).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn size_prune_drops_orphans() {
        let db = testdb().await;
        let t = now();
        log(&db, chat_rec("A", t, 1, 200, json!({"messages": []}), emits(&[("c1", "t")]))).await;
        prune(&db, None, Some(1), None).await.unwrap();
        assert_eq!(count(&db).await, 0);
        assert_eq!(scalar(&db, "SELECT count(*) FROM tool_calls").await, 0);
        // A late answer to the pruned call finds nothing and breaks nothing.
        log(&db, chat_rec("B", t + 1, 1, 200, answers(&[("c1", "t")], &[("c1", "out")]), json!({}))).await;
        assert_eq!(count(&db).await, 1);
        assert_eq!(scalar(&db, "SELECT count(*) FROM tool_calls").await, 0);
    }

    #[tokio::test]
    async fn statistics_outlive_pruned_payloads() {
        let db = testdb().await;
        let old = now() - 30 * 86_400;
        db.call(move |c| insert_record(c, &rec(old), &Extracted::default())).await.unwrap();
        db.call(|c| insert_record(c, &rec(now()), &Extracted::default())).await.unwrap();

        // A week of payload retention, no limit on the rollup.
        prune(&db, Some(7 * 86_400), None, None).await.unwrap();
        assert_eq!(count(&db).await, 1, "the old payload is gone");
        let hours: i64 =
            db.call(|c| Ok(c.query_row("SELECT count(*) FROM usage_hourly", [], |r| r.get(0))?)).await.unwrap();
        assert_eq!(hours, 2, "both hours of statistics survive");

        // Given its own limit, the rollup is pruned too.
        prune(&db, None, None, Some(7 * 86_400)).await.unwrap();
        let hours: i64 =
            db.call(|c| Ok(c.query_row("SELECT count(*) FROM usage_hourly", [], |r| r.get(0))?)).await.unwrap();
        assert_eq!(hours, 1);
    }

    #[tokio::test]
    async fn write_rollup_and_roundtrip() {
        let db = testdb().await;
        let w = spawn_writer(db.clone());
        w.send(rec(now()));
        for _ in 0..100 {
            if count(&db).await == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(count(&db).await, 1);
        let (pt, n): (i64, i64) = db
            .call(|c| {
                Ok(c.query_row("SELECT prompt_tokens, n_requests FROM usage_hourly", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?)
            })
            .await
            .unwrap();
        assert_eq!((pt, n), (5, 1));
        let id: String = db.call(|c| Ok(c.query_row("SELECT id FROM requests", [], |r| r.get(0))?)).await.unwrap();
        let b = get_bodies(&db, &id).await.unwrap().unwrap();
        assert_eq!(b.req, b"request-payload");
        assert_eq!(b.resp, b"response-payload");
    }

    #[tokio::test]
    async fn a_bad_record_does_not_sink_its_batch() {
        let db = testdb().await;
        let t = now();
        let batch: Vec<Prepared> = vec![
            prepare(LogRecord { id: "A".into(), ..rec(t) }, false),
            prepare(LogRecord { id: "A".into(), ..rec(t) }, false),
            prepare(LogRecord { id: "B".into(), ..rec(t) }, false),
        ];
        let out = db.call_log(move |c| Ok(write_batch(c, &batch))).await.unwrap();
        assert_eq!(out, vec![WriteOutcome::Written, WriteOutcome::Discarded, WriteOutcome::Written]);
        assert_eq!(count(&db).await, 2);
        assert_eq!(scalar(&db, "SELECT sum(n_requests) FROM usage_hourly").await, 2);
    }

    #[test]
    fn busy_and_disk_errors_are_retryable() {
        use rusqlite::ffi;
        let e = |code| anyhow::Error::from(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None));
        assert!(is_retryable(&e(ffi::SQLITE_BUSY)));
        assert!(is_retryable(&e(ffi::SQLITE_FULL)));
        assert!(!is_retryable(&e(ffi::SQLITE_CONSTRAINT)));
    }

    #[tokio::test]
    async fn log_writes_do_not_hold_the_main_connection() {
        let db = testdb().await;
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let (held_tx, held_rx) = tokio::sync::oneshot::channel::<()>();
        let holder = db.clone();
        let h = tokio::spawn(async move {
            holder
                .call(move |_| {
                    let _ = held_tx.send(());
                    let _ = rx.recv();
                    Ok(())
                })
                .await
                .unwrap();
        });
        held_rx.await.unwrap();
        let r = rec(now());
        let x = Extracted::default();
        let write = db.call_log(move |c| insert_record(c, &r, &x));
        tokio::time::timeout(std::time::Duration::from_secs(2), write).await.expect("log write waited").unwrap();
        tx.send(()).unwrap();
        h.await.unwrap();
        assert_eq!(count(&db).await, 1);
    }

    async fn wait_rows(db: &Db, n: i64) {
        for _ in 0..500 {
            if count(db).await >= n {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for {n} rows, have {}", count(db).await);
    }

    #[tokio::test]
    async fn overload_keeps_usage() {
        let db = testdb().await;
        let (w, _drain) = spawn_writer_with(db.clone(), 1);
        for _ in 0..20 {
            w.send(rec(now()));
        }
        wait_rows(&db, 20).await;
        assert_eq!(scalar(&db, "SELECT count(*) FROM requests WHERE bodies_dropped = 1").await, 20);
        assert_eq!(scalar(&db, "SELECT sum(prompt_tokens) FROM usage_hourly").await, 20 * 5);
        let id: String = db.call(|c| Ok(c.query_row("SELECT id FROM requests", [], |r| r.get(0))?)).await.unwrap();
        let b = get_bodies(&db, &id).await.unwrap().unwrap();
        assert!(b.req.is_empty() && b.resp.is_empty() && b.dropped);
    }

    #[tokio::test]
    async fn bodies_within_budget_are_kept() {
        let db = testdb().await;
        let (w, _drain) = spawn_writer_with(db.clone(), 256 * 1024 * 1024);
        w.send(rec(now()));
        wait_rows(&db, 1).await;
        assert_eq!(scalar(&db, "SELECT bodies_dropped FROM requests").await, 0);
        let id: String = db.call(|c| Ok(c.query_row("SELECT id FROM requests", [], |r| r.get(0))?)).await.unwrap();
        let b = get_bodies(&db, &id).await.unwrap().unwrap();
        assert_eq!(b.req, b"request-payload");
    }

    #[tokio::test]
    async fn rejected_flood_is_capped_and_real_usage_survives() {
        let db = testdb().await;
        let (w, _drain) = spawn_writer_with(db.clone(), 256 * 1024 * 1024);
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let (held_tx, held_rx) = tokio::sync::oneshot::channel::<()>();
        let holder = db.clone();
        let h = tokio::spawn(async move {
            holder
                .call_log(move |_| {
                    let _ = held_tx.send(());
                    let _ = rx.recv();
                    Ok(())
                })
                .await
                .unwrap();
        });
        held_rx.await.unwrap();
        for _ in 0..10_100 {
            w.send_rejected(LogRecord { key_id: None, status: 401, ..rec(now()) });
        }
        w.send(LogRecord { id: "KEYED".into(), ..rec(now()) });
        tx.send(()).unwrap();
        h.await.unwrap();
        let mut last = -1;
        for _ in 0..500 {
            let n = count(&db).await;
            let keyed = scalar(&db, "SELECT count(*) FROM requests WHERE id = 'KEYED'").await;
            if keyed == 1 && n == last {
                break;
            }
            last = n;
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(w.rejected_dropped() >= 1);
        assert!(scalar(&db, "SELECT count(*) FROM requests WHERE status = 401").await <= 10_000 + 64);
        assert_eq!(scalar(&db, "SELECT count(*) FROM requests WHERE id = 'KEYED'").await, 1);
    }

    /// Holds the log connection until the returned sender fires or drops.
    async fn hold_log(db: &Db) -> (std::sync::mpsc::Sender<()>, tokio::task::JoinHandle<()>) {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let (held_tx, held_rx) = tokio::sync::oneshot::channel::<()>();
        let holder = db.clone();
        let h = tokio::spawn(async move {
            holder
                .call_log(move |_| {
                    let _ = held_tx.send(());
                    let _ = rx.recv();
                    Ok(())
                })
                .await
                .unwrap();
        });
        held_rx.await.unwrap();
        (tx, h)
    }

    #[tokio::test]
    async fn shutdown_drains_the_queues() {
        let db = testdb().await;
        let (w, drain) = spawn_writer_with(db.clone(), DEFAULT_QUEUE_MAX_BYTES);
        let (release, h) = hold_log(&db).await;
        for _ in 0..100 {
            w.send(rec(now()));
        }
        w.close();
        release.send(()).unwrap();
        h.await.unwrap();
        assert_eq!(drain.finish(std::time::Duration::from_secs(5)).await, 0);
        assert_eq!(count(&db).await, 100);
    }

    #[tokio::test]
    async fn shutdown_with_an_empty_queue_is_immediate() {
        let db = testdb().await;
        let (w, drain) = spawn_writer_with(db.clone(), DEFAULT_QUEUE_MAX_BYTES);
        w.close();
        let t = std::time::Instant::now();
        assert_eq!(drain.finish(std::time::Duration::from_secs(30)).await, 0);
        assert!(t.elapsed() < std::time::Duration::from_secs(1));
    }

    #[tokio::test]
    async fn shutdown_reports_what_it_could_not_write() {
        let db = testdb().await;
        let (w, drain) = spawn_writer_with(db.clone(), DEFAULT_QUEUE_MAX_BYTES);
        let (release, h) = hold_log(&db).await;
        for _ in 0..10 {
            w.send(rec(now()));
        }
        w.close();
        assert!(drain.finish(std::time::Duration::from_millis(200)).await > 0);
        release.send(()).unwrap();
        h.await.unwrap();
    }

    #[tokio::test]
    async fn a_record_that_fails_to_prepare_keeps_its_usage_and_budget() {
        let db = testdb().await;
        let (w, _drain) = spawn_writer_with(db.clone(), DEFAULT_QUEUE_MAX_BYTES);
        w.send(LogRecord { id: PANIC_ON_PREPARE.into(), ..rec(now()) });
        w.send(rec(now()));
        wait_rows(&db, 2).await;
        assert_eq!(scalar(&db, "SELECT bodies_dropped FROM requests WHERE id = 'panic-on-prepare'").await, 1);
        assert_eq!(scalar(&db, "SELECT sum(n_requests) FROM usage_hourly").await, 2);
        for _ in 0..100 {
            if w.0.reserved.load(Ordering::SeqCst) == 0 {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("reserved bytes leaked: {}", w.0.reserved.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn prune_by_age() {
        let db = testdb().await;
        for _ in 0..3 {
            let r = rec(now() - 100_000);
            db.call(move |c| insert_record(c, &r, &Extracted::default())).await.unwrap();
        }
        let fresh = rec(now());
        db.call(move |c| insert_record(c, &fresh, &Extracted::default())).await.unwrap();
        let n = prune(&db, Some(86_400), None, None).await.unwrap();
        assert_eq!(n, 3);
        assert_eq!(count(&db).await, 1);
    }

    #[tokio::test]
    async fn settings_roundtrip() {
        let db = testdb().await;
        assert!(get_setting(&db, "x").await.unwrap().is_none());
        set_setting(&db, "x", "42").await.unwrap();
        assert_eq!(get_setting(&db, "x").await.unwrap().unwrap(), "42");
    }
}
