use serde_json::Value;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    /// The part of `prompt_tokens` the backend read from its prompt cache.
    pub cached_tokens: u32,
    /// The part of `prompt_tokens` it wrote to that cache.
    pub cache_write_tokens: u32,
    /// The part of `cache_write_tokens` that is kept for an hour, which
    /// Anthropic charges more for than its usual five minutes.
    pub cache_write_1h_tokens: u32,
}

/// The `usage` object of OpenAI's APIs or Anthropic's.
pub(crate) fn usage_from_object(u: &Value) -> Option<Usage> {
    let prompt = u.get("prompt_tokens").or_else(|| u.get("input_tokens")).and_then(Value::as_u64);
    let completion = u.get("completion_tokens").or_else(|| u.get("output_tokens")).and_then(Value::as_u64);
    let mut usage = usage_from_counts(prompt, completion)?;
    let anthropic = ["cache_read_input_tokens", "cache_creation_input_tokens"].map(|k| &u[k]);
    // Some gateways put these beside `prompt_tokens`, which includes them.
    if u.get("prompt_tokens").is_none() && anthropic.iter().any(|n| n.is_u64()) {
        let [read, written] = anthropic.map(count);
        usage.prompt_tokens = usage.prompt_tokens.saturating_add(read).saturating_add(written);
        usage.cached_tokens = read;
        usage.cache_write_tokens = written;
    } else {
        usage.cached_tokens = cached_from_object(u).min(usage.prompt_tokens);
        usage.cache_write_tokens = written_from_object(u).min(usage.prompt_tokens - usage.cached_tokens);
    }
    let hour = count(&u["cache_creation"]["ephemeral_1h_input_tokens"]);
    usage.cache_write_1h_tokens = hour.min(usage.cache_write_tokens);
    Some(usage)
}

/// Anthropic streams `usage` twice: the later one has the final counts, but
/// may leave out those that did not change.
pub(crate) fn merge_usage(usage: &mut Value, later: &Value) {
    for (key, value) in later.as_object().into_iter().flatten().filter(|(_, v)| !v.is_null()) {
        usage[key] = value.clone();
    }
}

fn message_start_usage(text: &str) -> Option<Value> {
    let payload = text.lines().filter_map(|l| l.strip_prefix("data:")).find(|p| p.contains("\"message_start\""))?;
    let v: Value = serde_json::from_str(payload.trim()).ok()?;
    v["message"].get("usage").filter(|u| u.is_object()).cloned()
}

/// OpenAI's two APIs nest the count under `*_tokens_details`; other providers
/// put it beside the token counts.
fn cached_from_object(u: &Value) -> u32 {
    let nested = ["prompt_tokens_details", "input_tokens_details"].map(|k| &u[k]["cached_tokens"]);
    let flat = ["cached_tokens", "prompt_cache_hit_tokens"].map(|k| &u[k]);
    nested.into_iter().chain(flat).find(|n| n.is_u64()).map_or(0, count)
}

fn written_from_object(u: &Value) -> u32 {
    let nested = ["prompt_tokens_details", "input_tokens_details"].map(|k| &u[k]["cache_write_tokens"]);
    let flat = &u["cache_creation_input_tokens"];
    nested.into_iter().chain([flat]).find(|n| n.is_u64()).map_or(0, count)
}

fn count(n: &Value) -> u32 {
    u32::try_from(n.as_u64().unwrap_or(0)).unwrap_or(u32::MAX)
}

/// llama-server's native counts. The top-level pair comes first: `prompt_n`
/// leaves out prompt tokens served from the cache.
fn usage_from_native(v: &Value) -> Option<Usage> {
    let count = |o: &Value, key: &str| o.get(key).and_then(Value::as_u64);
    usage_from_counts(count(v, "tokens_evaluated"), count(v, "tokens_predicted")).or_else(|| {
        let t = v.get("timings")?;
        usage_from_counts(count(t, "prompt_n"), count(t, "predicted_n"))
    })
}

fn usage_from_counts(prompt: Option<u64>, completion: Option<u64>) -> Option<Usage> {
    if prompt.is_none() && completion.is_none() {
        return None;
    }
    Some(Usage {
        prompt_tokens: prompt.unwrap_or(0) as u32,
        completion_tokens: completion.unwrap_or(0) as u32,
        ..Default::default()
    })
}

pub fn extract_usage_json(body: &[u8]) -> Option<Usage> {
    let v: Value = serde_json::from_slice(body).ok()?;
    match v.get("usage").filter(|u| u.is_object()) {
        Some(u) => usage_from_object(u),
        None => usage_from_native(&v),
    }
}

/// Scans SSE `data:` payloads from the end for a chunk carrying `usage`.
/// Without one anywhere, the last chunk with native counts is used.
pub fn extract_usage_sse(raw: &[u8]) -> Option<Usage> {
    let text = std::str::from_utf8(raw).ok()?;
    let mut native = None;
    for line in text.lines().rev() {
        let Some(payload) = line.strip_prefix("data:") else {
            continue;
        };
        let payload = payload.trim();
        if payload == "[DONE]" || payload.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(payload) {
            match v.get("usage").filter(|u| u.is_object()) {
                Some(u) => {
                    let mut whole = Value::Null;
                    if v["type"] == "message_delta" {
                        whole = message_start_usage(text).unwrap_or_default();
                    }
                    merge_usage(&mut whole, u);
                    if let Some(u) = usage_from_object(&whole) {
                        return Some(u);
                    }
                }
                None => native = native.or_else(|| usage_from_native(&v)),
            }
        }
    }
    native
}

/// llama-server's own measurement of a request.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Timings {
    pub prompt_ms: f64,
    pub predicted_ms: f64,
}

fn timings_from(v: &Value) -> Option<Timings> {
    let t = v.get("timings")?;
    Some(Timings { prompt_ms: t.get("prompt_ms")?.as_f64()?, predicted_ms: t.get("predicted_ms")?.as_f64()? })
}

pub fn extract_timings_json(body: &[u8]) -> Option<Timings> {
    timings_from(&serde_json::from_slice(body).ok()?)
}

/// The timings of the last SSE event that carries them.
pub fn extract_timings_sse(raw: &[u8]) -> Option<Timings> {
    let text = std::str::from_utf8(raw).ok()?;
    let payloads = text.lines().rev().filter_map(|l| l.strip_prefix("data:"));
    payloads.filter(|p| p.contains("\"timings\"")).find_map(|p| timings_from(&serde_json::from_str(p.trim()).ok()?))
}

/// Whether an SSE event carries generated output, as opposed to a role, usage
/// or status message.
pub fn event_has_token(event: &[u8]) -> bool {
    let filled = |v: &Value| v.as_str().is_some_and(|s| !s.is_empty());
    let Ok(text) = std::str::from_utf8(event) else { return false };
    text.lines().filter_map(|l| l.strip_prefix("data:")).any(|p| {
        let Ok(v) = serde_json::from_str::<Value>(p.trim()) else { return false };
        let in_choice = |c: &Value| {
            let d = &c["delta"];
            filled(&c["text"])
                || ["content", "reasoning_content", "reasoning"].iter().any(|k| filled(&d[*k]))
                || d["tool_calls"].as_array().is_some_and(|a| !a.is_empty())
        };
        v["choices"].as_array().is_some_and(|a| a.iter().any(in_choice))
            || filled(&v["content"])
            || (v["type"].as_str().is_some_and(|t| t.ends_with(".delta")) && filled(&v["delta"]))
            || (v["type"] == "content_block_delta"
                && ["text", "thinking", "partial_json"].iter().any(|k| filled(&v["delta"][*k])))
    })
}

/// Rewrites `model` to the upstream name and, for streaming requests, injects
/// `stream_options.include_usage` when the client did not ask for it.
/// Returns the (possibly rewritten) body and whether usage was injected.
pub fn prepare_upstream_body(body: &[u8], upstream_model: Option<&str>) -> (Vec<u8>, bool) {
    let Ok(mut v) = serde_json::from_slice::<Value>(body) else {
        return (body.to_vec(), false);
    };
    let (changed, injected) = prepare_upstream_json(&mut v, upstream_model);
    if changed {
        (serde_json::to_vec(&v).unwrap_or_else(|_| body.to_vec()), injected)
    } else {
        (body.to_vec(), injected)
    }
}

/// `prepare_upstream_body` on a body that is already parsed. Returns whether
/// anything changed and whether usage was injected. A value that is not an
/// object is left alone.
pub fn prepare_upstream_json(v: &mut Value, upstream_model: Option<&str>) -> (bool, bool) {
    if !v.is_object() {
        return (false, false);
    }
    let mut changed = false;
    if let Some(up) = upstream_model {
        if v.get("model").and_then(Value::as_str) != Some(up) {
            v["model"] = Value::String(up.to_string());
            changed = true;
        }
    }
    let mut injected = false;
    if v.get("stream").and_then(Value::as_bool) == Some(true) {
        let already =
            v.get("stream_options").and_then(|o| o.get("include_usage")).and_then(Value::as_bool) == Some(true);
        // Indexing into a `stream_options` that is a string or a number
        // panics; such a request is the client's to get wrong, so it goes
        // upstream untouched and usage is estimated.
        let mergeable = v.get("stream_options").is_none_or(|o| o.is_object() || o.is_null());
        if !already && mergeable {
            v["stream_options"]["include_usage"] = Value::Bool(true);
            injected = true;
            changed = true;
        }
    }
    (changed, injected)
}

static TOKENIZER: std::sync::OnceLock<Option<tokenizers::Tokenizer>> = std::sync::OnceLock::new();

fn tokenizer() -> Option<&'static tokenizers::Tokenizer> {
    TOKENIZER
        .get_or_init(|| {
            let compressed = include_bytes!("../assets/qwen3-tokenizer.json.zst");
            let json = zstd::decode_all(&compressed[..]).ok()?;
            match tokenizers::Tokenizer::from_bytes(&json) {
                Ok(t) => Some(t),
                Err(e) => {
                    tracing::warn!("failed to load fallback tokenizer: {e}");
                    None
                }
            }
        })
        .as_ref()
}

/// Token count of `text` using the bundled Qwen3 tokenizer; `len/4` if the
/// tokenizer is unavailable.
pub fn estimate_tokens(text: &str) -> u32 {
    match tokenizer().and_then(|t| t.encode(text, false).ok()) {
        Some(enc) => enc.len() as u32,
        None => (text.len() / 4).max(1) as u32,
    }
}

/// Estimates tokens for an arbitrary body: JSON → tokens of all string leaves;
/// other UTF-8 → tokens of the text; binary → 0, because guessing from the
/// byte count of an audio upload is worse than admitting we do not know.
pub fn estimate_body_tokens(body: &[u8]) -> u32 {
    if body.is_empty() {
        return 0;
    }
    if let Ok(v) = serde_json::from_slice::<Value>(body) {
        let mut text = String::new();
        collect_strings(&v, &mut text);
        return estimate_tokens(&text);
    }
    // A body that is not text is not something we can count. The old
    // `len / 4` guess turned an audio upload into millions of phantom prompt
    // tokens; the caller records `usage_source = "none"` instead.
    match std::str::from_utf8(body) {
        Ok(s) => estimate_tokens(s),
        Err(_) => 0,
    }
}

fn collect_strings(v: &Value, out: &mut String) {
    match v {
        Value::String(s) => {
            out.push_str(s);
            out.push('\n');
        }
        Value::Array(a) => a.iter().for_each(|x| collect_strings(x, out)),
        Value::Object(o) => o.values().for_each(|x| collect_strings(x, out)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bundled tokenizer must load: if it does not, metering silently
    /// falls back to `len/4`, which a dependency upgrade could cause unseen.
    /// The counts pin its behaviour, lookahead pre-tokenizer regex included.
    #[test]
    fn bundled_tokenizer_loads_and_counts() {
        assert!(tokenizer().is_some(), "bundled Qwen3 tokenizer failed to load");
        assert_eq!(estimate_tokens("Hello, world!"), 4);
        assert_eq!(estimate_tokens("  leading spaces\n\nand  trailing   "), 8);
        assert_eq!(estimate_tokens("Grüße, 你好 🦀 fn main() {}"), 13);
    }

    #[test]
    fn estimates_are_sane() {
        let n = estimate_tokens("The quick brown fox jumps over the lazy dog.");
        assert!((8..=14).contains(&n), "got {n}");
        // Binary is not counted at all — see the note on estimate_body_tokens.
        assert_eq!(estimate_body_tokens(&[0u8, 159, 146, 150]), 0);
        let j = estimate_body_tokens(br#"{"messages":[{"role":"user","content":"hello world"}]}"#);
        assert!(j >= 2, "got {j}");
    }

    #[test]
    fn usage_from_chat_json() {
        let b = br#"{"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":34}}"#;
        let u = extract_usage_json(b).unwrap();
        assert_eq!((u.prompt_tokens, u.completion_tokens), (12, 34));
    }

    #[test]
    fn cached_prompt_tokens_in_every_spelling() {
        let cached = |extra: &str| {
            let b = format!(r#"{{"usage":{{"prompt_tokens":10,"completion_tokens":1,{extra}}}}}"#);
            extract_usage_json(b.as_bytes()).unwrap().cached_tokens
        };
        assert_eq!(cached(r#""prompt_tokens_details":{"cached_tokens":7}"#), 7);
        assert_eq!(cached(r#""input_tokens_details":{"cached_tokens":6}"#), 6);
        assert_eq!(cached(r#""cached_tokens":5"#), 5);
        assert_eq!(cached(r#""prompt_cache_hit_tokens":4"#), 4);
        assert_eq!(cached(r#""prompt_tokens_details":null"#), 0);
        assert_eq!(cached(r#""cached_tokens":99"#), 10, "never more than the prompt");
    }

    #[test]
    fn anthropic_input_includes_the_cached_part() {
        let b = br#"{"usage":{"input_tokens":10,"cache_creation_input_tokens":20,"cache_read_input_tokens":300,"output_tokens":4,
            "cache_creation":{"ephemeral_5m_input_tokens":15,"ephemeral_1h_input_tokens":5}}}"#;
        let want = Usage {
            prompt_tokens: 330,
            completion_tokens: 4,
            cached_tokens: 300,
            cache_write_tokens: 20,
            cache_write_1h_tokens: 5,
        };
        assert_eq!(extract_usage_json(b), Some(want));

        // A gateway that reports both ways has them in `prompt_tokens`.
        let b = br#"{"usage":{"prompt_tokens":330,"completion_tokens":4,"cache_read_input_tokens":300}}"#;
        assert_eq!(extract_usage_json(b).unwrap().prompt_tokens, 330);

        let b =
            br#"{"usage":{"prompt_tokens":330,"prompt_tokens_details":{"cached_tokens":300,"cache_write_tokens":20}}}"#;
        assert_eq!(extract_usage_json(b).unwrap().cache_write_tokens, 20);
    }

    #[test]
    fn anthropic_stream_usage_is_put_together() {
        let start = r#"{"type":"message_start","message":{"usage":{"input_tokens":10,"cache_read_input_tokens":300,"output_tokens":1}}}"#;
        let stream = |delta: &str| {
            format!("event: message_start\ndata: {start}\n\nevent: message_delta\ndata: {{\"type\":\"message_delta\",\"usage\":{delta}}}\n\n")
        };
        let want = Some(Usage { prompt_tokens: 310, completion_tokens: 15, cached_tokens: 300, ..Default::default() });
        assert_eq!(extract_usage_sse(stream(r#"{"output_tokens":15}"#).as_bytes()), want);
        let full = r#"{"input_tokens":10,"cache_read_input_tokens":300,"output_tokens":15,"server_tool_use":null}"#;
        assert_eq!(extract_usage_sse(stream(full).as_bytes()), want);
    }

    #[test]
    fn usage_from_embeddings_json() {
        let b = br#"{"data":[],"usage":{"prompt_tokens":7,"total_tokens":7}}"#;
        assert_eq!(extract_usage_json(b).unwrap().prompt_tokens, 7);
    }

    #[test]
    fn usage_absent() {
        assert!(extract_usage_json(br#"{"choices":[]}"#).is_none());
        assert!(extract_usage_json(b"not json").is_none());
    }

    #[test]
    fn usage_from_sse_final_chunk() {
        let raw = b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":9}}\n\ndata: [DONE]\n\n";
        let u = extract_usage_sse(raw).unwrap();
        assert_eq!((u.prompt_tokens, u.completion_tokens), (5, 9));
    }

    #[test]
    fn sse_without_usage() {
        let raw = b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: [DONE]\n\n";
        assert!(extract_usage_sse(raw).is_none());
    }

    #[test]
    fn inject_include_usage_and_rewrite_model() {
        let b = br#"{"model":"qwen3-8b","stream":true,"messages":[]}"#;
        let (out, injected) = prepare_upstream_body(b, Some("qwen3-8b-q4"));
        assert!(injected);
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["model"], "qwen3-8b-q4");
        assert_eq!(v["stream_options"]["include_usage"], true);
    }

    /// A rewritten body must keep the client's key order: tool schemas are
    /// rendered into the prompt as written, so a reorder changes what the
    /// model sees. Needs serde_json's `preserve_order` feature.
    #[test]
    fn rewrite_keeps_key_order() {
        let b = br#"{"stream":true,"model":"a","tools":[{"type":"function","function":{"parameters":{"properties":{"zeta":{},"alpha":{}}}}}]}"#;
        let (out, _) = prepare_upstream_body(b, Some("b"));
        let out = String::from_utf8(out).unwrap();
        assert!(out.starts_with(r#"{"stream":true,"model":"b","tools":"#));
        assert!(out.find("zeta").unwrap() < out.find("alpha").unwrap());
    }

    #[test]
    fn no_injection_when_client_asked() {
        let b = br#"{"model":"m","stream":true,"stream_options":{"include_usage":true}}"#;
        let (_, injected) = prepare_upstream_body(b, None);
        assert!(!injected);
    }

    #[test]
    fn non_object_stream_options_does_not_panic() {
        let b = br#"{"model":"m","stream":true,"stream_options":"x"}"#;
        let (out, injected) = prepare_upstream_body(b, None);
        assert!(!injected, "nothing to merge usage into");
        assert_eq!(out, b.to_vec());
    }

    #[test]
    fn non_stream_untouched() {
        let b = br#"{"model":"m","messages":[]}"#;
        let (out, injected) = prepare_upstream_body(b, None);
        assert_eq!(out, b.to_vec());
        assert!(!injected);
    }

    #[test]
    fn non_json_untouched() {
        let b = b"\x00\x01binary";
        let (out, injected) = prepare_upstream_body(b, Some("x"));
        assert_eq!(out, b.to_vec());
        assert!(!injected);
    }

    fn counts(u: Option<Usage>) -> Option<(u32, u32)> {
        u.map(|u| (u.prompt_tokens, u.completion_tokens))
    }

    #[test]
    fn usage_from_native_completion() {
        let b = br#"{"content":"x","tokens_evaluated":12,"tokens_predicted":5}"#;
        assert_eq!(counts(extract_usage_json(b)), Some((12, 5)));
    }

    #[test]
    fn usage_from_native_timings() {
        let b = br#"{"timings":{"prompt_n":7,"predicted_n":3}}"#;
        assert_eq!(counts(extract_usage_json(b)), Some((7, 3)));
    }

    #[test]
    fn usage_object_wins_over_native() {
        let b = br#"{"usage":{"prompt_tokens":1,"completion_tokens":2},"tokens_evaluated":12,"tokens_predicted":5}"#;
        assert_eq!(counts(extract_usage_json(b)), Some((1, 2)));
    }

    #[test]
    fn native_usage_from_last_sse_event() {
        let raw =
            b"data: {\"content\":\"a\"}\n\ndata: {\"stop\":true,\"tokens_evaluated\":4,\"tokens_predicted\":9}\n\n";
        assert_eq!(counts(extract_usage_sse(raw)), Some((4, 9)));
    }

    #[test]
    fn earlier_sse_usage_wins_over_later_native_counts() {
        let raw = b"data: {\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2}}\n\ndata: {\"tokens_evaluated\":4,\"tokens_predicted\":9}\n\ndata: [DONE]\n\n";
        assert_eq!(counts(extract_usage_sse(raw)), Some((1, 2)));
    }

    #[test]
    fn timings_from_json_and_the_last_sse_event() {
        let t = Some(Timings { prompt_ms: 12.5, predicted_ms: 40.0 });
        let body = r#"{"timings":{"prompt_ms":12.5,"predicted_ms":40.0}}"#;
        assert_eq!(extract_timings_json(body.as_bytes()), t);
        let sse = format!("data: {{\"choices\":[]}}\n\ndata: {body}\n\ndata: [DONE]\n\n");
        assert_eq!(extract_timings_sse(sse.as_bytes()), t);
        assert_eq!(extract_timings_json(br#"{"timings":{"prompt_ms":12.5}}"#), None);
        assert_eq!(extract_timings_sse(b"data: {\"choices\":[]}\n\n"), None);
    }

    #[test]
    fn token_events_are_told_from_the_rest() {
        for e in [
            r#"{"choices":[{"delta":{"content":"H"}}]}"#,
            r#"{"choices":[{"delta":{"reasoning_content":"H"}}]}"#,
            r#"{"choices":[{"delta":{"reasoning":"H"}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0}]}}]}"#,
            r#"{"choices":[{"text":"H"}]}"#,
            r#"{"content":"H","stop":false}"#,
            r#"{"type":"response.output_text.delta","delta":"H"}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"H"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"H"}}"#,
        ] {
            assert!(event_has_token(format!("data: {e}\n\n").as_bytes()), "{e}");
        }
        for e in [
            r#"{"choices":[{"delta":{"role":"assistant","content":null}}]}"#,
            r#"{"choices":[{"delta":{"content":"","tool_calls":[]}}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":1}}"#,
            r#"{"type":"response.created","delta":"H"}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"x"}}"#,
            "[DONE]",
            "{broken",
        ] {
            assert!(!event_has_token(format!("data: {e}\n\n").as_bytes()), "{e}");
        }
    }
}
