//! Tool calls and their results, read out of chat traffic in OpenAI's format or
//! Anthropic's.

use crate::logstore::{compress, LogRecord};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Call {
    pub call_id: String,
    pub tool: String,
    pub arguments: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ToolResult {
    pub call_id: String,
    pub tool: String,
    pub content: String,
}

#[derive(Debug, Default)]
pub struct Extracted {
    pub calls: Vec<Call>,
    pub results: Vec<ToolResult>,
}

/// Every tool call the model made in one response, buffered JSON or SSE.
///
/// A stream sends each call in pieces: `id` and `function.name` in an early
/// fragment, `arguments` spread over many. Fragments are keyed by
/// `(choice index, tool_call index)` and their arguments concatenated in
/// arrival order. Arguments stay the exact string the model produced, valid
/// JSON or not.
///
/// A missing or repeated id would make the call unmatchable at best and
/// mismatched at worst, so it is replaced by `inginx-<request_id>-<n>`,
/// which no client will ever send back.
///
/// Anthropic's `tool_use` blocks are read too. They have no choices, and the
/// block's index takes the place of the call's.
pub fn calls_from_response(resp_body: &[u8], request_id: &str) -> Vec<Call> {
    let mut parts: BTreeMap<(u64, u64), Call> = BTreeMap::new();
    let mut absorb = |choice: u64, tc_index: u64, tc: &Value| {
        let entry = parts.entry((choice, tc_index)).or_default();
        if entry.call_id.is_empty() {
            if let Some(id) = tc.get("id").and_then(Value::as_str) {
                entry.call_id = id.to_string();
            }
        }
        let function = tc.get("function");
        if entry.tool.is_empty() {
            if let Some(name) = function.and_then(|f| f.get("name")).and_then(Value::as_str) {
                entry.tool = name.to_string();
            }
        }
        if let Some(args) = function.and_then(|f| f.get("arguments")).and_then(Value::as_str) {
            entry.arguments.push_str(args);
        }
    };
    let mut visit = |v: &Value, field: &str| {
        let call = |b: &Value, arguments: String| json!({"id": b["id"], "function": {"name": b["name"], "arguments": arguments}});
        let index = v["index"].as_u64().unwrap_or(0);
        match v["type"].as_str() {
            Some("message") => {
                for (i, b) in v["content"].as_array().into_iter().flatten().enumerate() {
                    if b["type"] == "tool_use" {
                        absorb(0, i as u64, &call(b, b["input"].to_string()));
                    }
                }
            }
            // The input follows in pieces.
            Some("content_block_start") if v["content_block"]["type"] == "tool_use" => {
                absorb(0, index, &call(&v["content_block"], String::new()));
            }
            Some("content_block_delta") if v["delta"]["type"] == "input_json_delta" => {
                absorb(0, index, &json!({"function": {"arguments": v["delta"]["partial_json"]}}));
            }
            _ => {}
        }
        for (ci, choice) in v.get("choices").and_then(Value::as_array).into_iter().flatten().enumerate() {
            let choice_index = choice.get("index").and_then(Value::as_u64).unwrap_or(ci as u64);
            let calls = choice.get(field).and_then(|m| m.get("tool_calls")).and_then(Value::as_array);
            for (ti, tc) in calls.into_iter().flatten().enumerate() {
                let tc_index = tc.get("index").and_then(Value::as_u64).unwrap_or(ti as u64);
                absorb(choice_index, tc_index, tc);
            }
        }
    };
    // A buffered body is one JSON document. Anything else is read as SSE,
    // line by line: a stream may open with a `: keep-alive` comment or carry
    // `event:` lines, and a capture cut short by a disconnect can end in the
    // middle of a character — the complete events before it still count.
    if let Ok(v) = serde_json::from_slice::<Value>(resp_body) {
        visit(&v, "message");
    } else {
        for line in String::from_utf8_lossy(resp_body).lines() {
            let Some(payload) = line.strip_prefix("data:") else {
                continue;
            };
            if let Ok(v) = serde_json::from_str::<Value>(payload.trim()) {
                visit(&v, "delta");
            }
        }
    }

    let mut seen = HashSet::new();
    parts
        .into_values()
        .filter(|c| !c.tool.is_empty())
        .enumerate()
        .map(|(n, mut c)| {
            if c.call_id.is_empty() || !seen.insert(c.call_id.clone()) {
                c.call_id = format!("inginx-{request_id}-{n}");
            }
            c
        })
        .collect()
}

/// The tool results that are new in one request.
///
/// The client resends the whole conversation every turn, so only the tool
/// messages after the last assistant message are new; every earlier one was
/// already sent in a previous request and matching it again could only
/// attach it to the wrong call. That last assistant message is the one that
/// issued the calls, and it names the tool. A tool message whose id it did
/// not issue is ignored.
pub fn results_from_request(req_body: &[u8]) -> Vec<ToolResult> {
    let Ok(v) = serde_json::from_slice::<Value>(req_body) else {
        return Vec::new();
    };
    let Some(messages) = v.get("messages").and_then(Value::as_array) else {
        return Vec::new();
    };
    let Some(last) = messages.iter().rposition(|m| m.get("role").and_then(Value::as_str) == Some("assistant")) else {
        return Vec::new();
    };
    let mut issued: HashMap<&str, &str> = HashMap::new();
    for tc in messages[last].get("tool_calls").and_then(Value::as_array).into_iter().flatten() {
        let id = tc.get("id").and_then(Value::as_str);
        let name = tc.get("function").and_then(|f| f.get("name")).and_then(Value::as_str);
        if let (Some(id), Some(name)) = (id, name) {
            issued.insert(id, name);
        }
    }
    for b in blocks(&messages[last], "tool_use") {
        if let (Some(id), Some(name)) = (b["id"].as_str(), b["name"].as_str()) {
            issued.insert(id, name);
        }
    }
    let in_blocks = messages[last + 1..].iter().flat_map(|m| blocks(m, "tool_result"));
    let in_blocks = in_blocks.map(|b| (b["tool_use_id"].as_str(), b.get("content")));
    messages[last + 1..]
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("tool"))
        .map(|m| (m["tool_call_id"].as_str(), m.get("content")))
        .chain(in_blocks)
        .filter_map(|(id, content)| {
            let id = id?;
            let tool = issued.get(id)?;
            let content = match content {
                Some(Value::String(s)) => s.clone(),
                None | Some(Value::Null) => String::new(),
                Some(other) => other.to_string(),
            };
            Some(ToolResult { call_id: id.to_string(), tool: tool.to_string(), content })
        })
        .collect()
}

/// The blocks of one type in an Anthropic message.
fn blocks<'a>(message: &'a Value, kind: &'a str) -> impl Iterator<Item = &'a Value> {
    message["content"].as_array().into_iter().flatten().filter(move |b| b["type"] == kind)
}

/// Writes one request's calls and fills in the results it carries.
///
/// Each result goes to the newest still-open call with the same key, id and
/// tool that an *earlier* request emitted — a request cannot answer its own
/// response, which matters when a backend reuses ids (`call_0` every turn).
pub fn store(c: &rusqlite::Connection, rec: &LogRecord, x: &Extracted) -> anyhow::Result<()> {
    let hour = rec.ts - rec.ts % 3600;
    for call in &x.calls {
        c.execute(
            "INSERT OR IGNORE INTO tool_calls (request_id, call_id, ts, key_id, model, tool, arguments)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![
                rec.id,
                call.call_id,
                rec.ts,
                rec.key_id,
                rec.model,
                call.tool,
                compress(call.arguments.as_bytes()),
            ],
        )?;
        c.execute(
            "INSERT INTO tool_usage_hourly (key_id, model, tool, hour, n_calls)
             VALUES (?1, ?2, ?3, ?4, 1)
             ON CONFLICT(key_id, model, tool, hour) DO UPDATE SET n_calls = n_calls + 1",
            rusqlite::params![rec.key_id.unwrap_or(-1), rec.model.as_deref().unwrap_or(""), call.tool, hour,],
        )?;
    }
    for result in &x.results {
        c.execute(
            "UPDATE tool_calls SET result = ?1, result_ts = ?2, result_request_id = ?3, result_status = ?4
             WHERE rowid = (
               SELECT rowid FROM tool_calls
               WHERE key_id IS ?5 AND call_id = ?6 AND tool = ?7 AND result IS NULL
                 AND ts <= ?2 AND request_id != ?3
               ORDER BY ts DESC, rowid DESC LIMIT 1)",
            rusqlite::params![
                compress(result.content.as_bytes()),
                rec.ts,
                rec.id,
                rec.status,
                rec.key_id,
                result.call_id,
                result.tool,
            ],
        )?;
    }
    Ok(())
}

/// What one logged request contributes. Only chat completions and Anthropic
/// messages carry tool calls. Calls are taken from successful responses only, but results are
/// read from any request: a tool output that made the next turn fail is the
/// most interesting result of all.
pub fn extract(rec: &LogRecord) -> Extracted {
    if !["/chat/completions", "/v1/messages"].iter().any(|path| rec.endpoint.ends_with(path)) {
        return Extracted::default();
    }
    let calls =
        if (200..300).contains(&rec.status) { calls_from_response(&rec.resp_body, &rec.id) } else { Vec::new() };
    Extracted { calls, results: results_from_request(&rec.req_body) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metering::Usage;

    #[test]
    fn anthropic_calls_and_results() {
        let body = json!({"type": "message", "content": [
            {"type": "text", "text": "Let me look."},
            {"type": "tool_use", "id": "toolu_1", "name": "weather", "input": {"city": "Ulm"}},
        ]});
        assert_eq!(
            calls_from_response(body.to_string().as_bytes(), "r"),
            [call("toolu_1", "weather", r#"{"city":"Ulm"}"#)]
        );

        let stream = sse(&[
            json!({"type": "content_block_start", "index": 1,
                   "content_block": {"type": "tool_use", "id": "toolu_1", "name": "weather", "input": {}}}),
            json!({"type": "content_block_delta", "index": 1,
                   "delta": {"type": "input_json_delta", "partial_json": "{\"city\":"}}),
            json!({"type": "content_block_delta", "index": 1,
                   "delta": {"type": "input_json_delta", "partial_json": "\"Ulm\"}"}}),
        ]);
        assert_eq!(calls_from_response(&stream, "r"), [call("toolu_1", "weather", r#"{"city":"Ulm"}"#)]);

        let request = json!({"messages": [
            {"role": "user", "content": "Weather?"},
            {"role": "assistant", "content": body["content"]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": "sunny"},
                {"type": "tool_result", "tool_use_id": "other", "content": "ignored"},
            ]},
        ]});
        let want = ToolResult { call_id: "toolu_1".into(), tool: "weather".into(), content: "sunny".into() };
        assert_eq!(results_from_request(request.to_string().as_bytes()), [want]);
    }

    fn call(id: &str, tool: &str, args: &str) -> Call {
        Call { call_id: id.into(), tool: tool.into(), arguments: args.into() }
    }

    fn sse(events: &[serde_json::Value]) -> Vec<u8> {
        let mut out = String::new();
        for e in events {
            out.push_str(&format!("data: {e}\n\n"));
        }
        out.push_str("data: [DONE]\n\n");
        out.into_bytes()
    }

    fn delta(index: u64, tc: serde_json::Value) -> serde_json::Value {
        let mut tc = tc;
        tc["index"] = json!(index);
        json!({"choices":[{"index":0,"delta":{"tool_calls":[tc]}}]})
    }

    #[test]
    fn buffered_single_call() {
        let body = br#"{"choices":[{"message":{"tool_calls":[{"id":"c1","type":"function","function":{"name":"get_weather","arguments":"{\"city\":\"Bonn\"}"}}]}}]}"#;
        assert_eq!(calls_from_response(body, "R"), vec![call("c1", "get_weather", r#"{"city":"Bonn"}"#)]);
    }

    #[test]
    fn buffered_parallel_calls() {
        let body = json!({"choices":[{"message":{"tool_calls":[
            {"id":"a","function":{"name":"read","arguments":"{}"}},
            {"id":"b","function":{"name":"write","arguments":"{\"x\":1}"}}
        ]}}]})
        .to_string();
        assert_eq!(
            calls_from_response(body.as_bytes(), "R"),
            vec![call("a", "read", "{}"), call("b", "write", r#"{"x":1}"#)]
        );
    }

    #[test]
    fn stream_parallel_interleaved() {
        let body = sse(&[
            delta(0, json!({"id":"a","function":{"name":"read","arguments":""}})),
            delta(1, json!({"id":"b","function":{"name":"write","arguments":"{\"p"}})),
            delta(0, json!({"function":{"arguments":"{\"f\":1"}})),
            delta(1, json!({"function":{"arguments":"\":2}"}})),
            delta(0, json!({"function":{"arguments":"}"}})),
        ]);
        assert_eq!(
            calls_from_response(&body, "R"),
            vec![call("a", "read", r#"{"f":1}"#), call("b", "write", r#"{"p":2}"#)]
        );
    }

    #[test]
    fn invalid_json_arguments_kept_verbatim() {
        let body = json!({"choices":[{"message":{"tool_calls":[
            {"id":"a","function":{"name":"t","arguments":"{oops"}}
        ]}}]})
        .to_string();
        assert_eq!(calls_from_response(body.as_bytes(), "R")[0].arguments, "{oops");
    }

    #[test]
    fn missing_and_duplicate_ids_synthesized() {
        let body = json!({"choices":[{"message":{"tool_calls":[
            {"id":"","function":{"name":"t","arguments":"{}"}},
            {"id":"x","function":{"name":"t","arguments":"{}"}},
            {"id":"x","function":{"name":"t","arguments":"{}"}}
        ]}}]})
        .to_string();
        let ids: Vec<String> = calls_from_response(body.as_bytes(), "R").into_iter().map(|c| c.call_id).collect();
        assert_eq!(ids, vec!["inginx-R-0", "x", "inginx-R-2"]);
    }

    #[test]
    fn no_tool_calls() {
        let plain = br#"{"choices":[{"message":{"content":"hello"}}]}"#;
        assert!(calls_from_response(plain, "R").is_empty());
        assert!(calls_from_response(b"", "R").is_empty());
        assert!(calls_from_response(b"not json", "R").is_empty());
        let text_stream = sse(&[json!({"choices":[{"delta":{"content":"hi"}}]})]);
        assert!(calls_from_response(&text_stream, "R").is_empty());
    }

    #[test]
    fn stream_survives_cut_and_comments() {
        let mut body = b": keep-alive\n\n".to_vec();
        body.extend(sse(&[delta(0, json!({"id":"a","function":{"name":"read","arguments":"{}"}}))]));
        body.truncate(body.len() - "data: [DONE]\n\n".len());
        // The capture ends mid-way through a multibyte character.
        body.extend_from_slice("data: {\"choices\":[{\"delta\":{\"content\":\"ü".as_bytes());
        body.pop();
        assert_eq!(calls_from_response(&body, "R"), vec![call("a", "read", "{}")]);
    }

    #[test]
    fn only_trailing_tool_block_counts() {
        let body = json!({"messages":[
            {"role":"assistant","tool_calls":[{"id":"old","function":{"name":"t","arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"old","content":"already sent"},
            {"role":"assistant","tool_calls":[{"id":"new","function":{"name":"u","arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"new","content":"fresh"}
        ]})
        .to_string();
        assert_eq!(
            results_from_request(body.as_bytes()),
            vec![ToolResult { call_id: "new".into(), tool: "u".into(), content: "fresh".into() }]
        );
    }

    #[test]
    fn results_need_assistant_sibling() {
        let body = json!({"messages":[
            {"role":"user","content":"go"},
            {"role":"assistant","tool_calls":[{"id":"c1","type":"function","function":{"name":"t","arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"c1","content":"ok"},
            {"role":"tool","tool_call_id":"zz","content":"orphan"}
        ]})
        .to_string();
        assert_eq!(
            results_from_request(body.as_bytes()),
            vec![ToolResult { call_id: "c1".into(), tool: "t".into(), content: "ok".into() }]
        );
    }

    #[test]
    fn result_content_shapes() {
        let body = json!({"messages":[
            {"role":"assistant","tool_calls":[
                {"id":"a","function":{"name":"t","arguments":"{}"}},
                {"id":"b","function":{"name":"t","arguments":"{}"}}
            ]},
            {"role":"tool","tool_call_id":"a","content":[{"type":"text","text":"hi"}]},
            {"role":"tool","tool_call_id":"b","content":null}
        ]})
        .to_string();
        let r = results_from_request(body.as_bytes());
        assert_eq!(r[0].content, r#"[{"type":"text","text":"hi"}]"#);
        assert_eq!(r[1].content, "");
        assert!(results_from_request(b"not json").is_empty());
        assert!(results_from_request(br#"{"messages":5}"#).is_empty());
    }

    fn rec(endpoint: &str, status: u16) -> LogRecord {
        LogRecord {
            gpu: None,
            queue_ms: None,
            backend_id: None,
            upstream_name: None,
            id: "R".into(),
            ts: 0,
            key_id: Some(1),
            model: Some("m".into()),
            endpoint: endpoint.into(),
            status,
            latency_ms: 0,
            ttfb_ms: None,
            usage: Usage::default(),
            usage_source: "upstream",
            error: None,
            req_headers: "{}".into(),
            resp_headers: "{}".into(),
            req_body: json!({"messages":[
                {"role":"assistant","tool_calls":[{"id":"old","function":{"name":"t","arguments":"{}"}}]},
                {"role":"tool","tool_call_id":"old","content":"r"}
            ]})
            .to_string()
            .into_bytes()
            .into(),
            resp_body: json!({"choices":[{"message":{"tool_calls":[
                {"id":"new","function":{"name":"t","arguments":"{}"}}
            ]}}]})
            .to_string()
            .into_bytes()
            .into(),
        }
    }

    #[test]
    fn extract_rules() {
        let ok = extract(&rec("/v1/chat/completions", 200));
        assert_eq!((ok.calls.len(), ok.results.len()), (1, 1));
        let failed = extract(&rec("/v1/chat/completions", 400));
        assert_eq!((failed.calls.len(), failed.results.len()), (0, 1));
        let other = extract(&rec("/v1/embeddings", 200));
        assert_eq!((other.calls.len(), other.results.len()), (0, 0));
    }
}
