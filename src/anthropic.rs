//! OpenAI Chat Completions for backends that speak the Anthropic Messages
//! API: the request, the answer and the event stream. Pure: no database, no
//! requests.

use crate::metering;
use serde_json::{json, Map, Value};

/// Sent as `anthropic-version` unless the client chose one.
pub const VERSION: &str = "2026-10-21";

/// The Messages API requires `max_tokens`, Chat Completions does not.
const DEFAULT_MAX_TOKENS: u64 = 32_000;

const CACHE: &str = "cache_control";

/// Role and content blocks.
type Turn = (&'static str, Vec<Value>);

/// What is needed to turn an answer back.
#[derive(Debug, Clone)]
pub struct Chat {
    /// As the request named it. The answer may name a dated version instead.
    model: Value,
    include_usage: bool,
    created: i64,
}

/// A Chat Completions request as a Messages request. The error is shown to
/// the client.
pub fn request(body: &[u8], created: i64) -> Result<(Vec<u8>, Chat), String> {
    let v: Value = serde_json::from_slice(body).map_err(|_| "The request body must be JSON.")?;
    if v["n"].as_u64().is_some_and(|n| n != 1) {
        return Err("`n` must be 1: this backend gives one answer per request.".into());
    }
    if [&v["functions"], &v["function_call"]].iter().any(|f| !f.is_null()) {
        return Err("`functions` and `function_call` are not supported; use `tools` and `tool_choice`.".into());
    }

    let (mut system, mut turns) = messages(&v["messages"])?;
    let list = v["tools"].as_array().map(Vec::as_slice).unwrap_or_default();
    let mut tools = list.iter().map(tool).collect::<Result<Vec<_>, _>>()?;
    let blocks = || tools.iter().chain(&system).chain(turns.iter().flat_map(|(_, blocks)| blocks));
    if !blocks().any(|b| b.get(CACHE).is_some()) {
        mark_for_caching(&mut tools, &mut system, &mut turns);
    }
    let messages: Vec<Value> =
        turns.into_iter().map(|(role, blocks)| json!({"role": role, "content": blocks})).collect();
    let mut out = Map::new();
    if let Some(model) = v.get("model") {
        out.insert("model".into(), model.clone());
    }
    let limit = [&v["max_completion_tokens"], &v["max_tokens"]].into_iter().find(|n| !n.is_null());
    out.insert("max_tokens".into(), limit.cloned().unwrap_or(DEFAULT_MAX_TOKENS.into()));
    if !system.is_empty() {
        out.insert("system".into(), system.into());
    }
    out.insert("messages".into(), messages.into());
    if !tools.is_empty() {
        out.insert("tools".into(), tools.into());
        if let Some(choice) = tool_choice(&v["tool_choice"], &v["parallel_tool_calls"])? {
            out.insert("tool_choice".into(), choice);
        }
    }
    let stop: Vec<&Value> = match &v["stop"] {
        Value::Array(list) => list.iter().collect(),
        Value::Null => Vec::new(),
        one => vec![one],
    };
    // The API refuses blank ones.
    let stop: Vec<&Value> = stop.into_iter().filter(|s| s.as_str().is_none_or(|s| !s.trim().is_empty())).collect();
    if !stop.is_empty() {
        out.insert("stop_sequences".into(), json!(stop));
    }
    let output = output_config(&v)?;
    if !output.is_empty() {
        out.insert("output_config".into(), output.into());
    }
    // Not an OpenAI field: lets a client that knows the backend choose.
    if v["thinking"].is_object() {
        out.insert("thinking".into(), v["thinking"].clone());
    }
    if v["stream"] == true {
        out.insert("stream".into(), true.into());
    }
    let chat = Chat { model: v["model"].clone(), include_usage: v["stream_options"]["include_usage"] == true, created };
    Ok((Value::Object(out).to_string().into_bytes(), chat))
}

/// OpenAI caches prompts unasked, this API only up to a mark, of which it
/// takes four. Tools and system get one each, so that one survives a change of
/// what follows. The conversation has one at its end, for the next request,
/// and one where the previous request ended: the API looks only 20 blocks back
/// from a mark for what it has cached.
fn mark_for_caching(tools: &mut [Value], system: &mut [Value], turns: &mut [Turn]) {
    let ends = turns.iter_mut().rev().step_by(2).take(2).map(|(_, blocks)| blocks.last_mut());
    for block in [tools.last_mut(), system.last_mut()].into_iter().chain(ends).flatten() {
        block[CACHE] = json!({"type": "ephemeral"});
    }
}

/// The system blocks and the turns.
fn messages(list: &Value) -> Result<(Vec<Value>, Vec<Turn>), String> {
    let list = list.as_array().ok_or("`messages` must be an array.")?;
    let mut system = Vec::new();
    let mut turns: Vec<Turn> = Vec::new();
    for (i, m) in list.iter().enumerate() {
        let at = |e: String| format!("`messages[{i}]`: {e}");
        let (role, blocks) = match m["role"].as_str() {
            Some("system" | "developer") => {
                system.extend(content(&m["content"]).map_err(at)?);
                continue;
            }
            Some("user") => ("user", content(&m["content"]).map_err(at)?),
            Some("assistant") => {
                let mut blocks = content(&m["content"]).map_err(at)?;
                for call in m["tool_calls"].as_array().into_iter().flatten() {
                    blocks.push(tool_use(call).map_err(at)?);
                }
                ("assistant", blocks)
            }
            Some("tool") => {
                let id = m["tool_call_id"].as_str().ok_or_else(|| at("`tool_call_id` is missing.".into()))?;
                let mut result = content(&m["content"]).map_err(at)?;
                let marks: Vec<Value> =
                    result.iter_mut().filter_map(|b| b.as_object_mut()?.shift_remove(CACHE)).collect();
                let mut block = json!({"type": "tool_result", "tool_use_id": tool_id(id), "content": result});
                if let Some(mark) = marks.into_iter().next_back() {
                    block[CACHE] = mark;
                }
                ("user", vec![block])
            }
            _ => return Err(at("`role` must be system, developer, user, assistant or tool.".into())),
        };
        if blocks.is_empty() {
            continue;
        }
        // All results of one turn's calls have to be in one message.
        match turns.last_mut() {
            Some((last, all)) if *last == role => all.extend(blocks),
            _ => turns.push((role, blocks)),
        }
    }
    Ok((system, turns))
}

/// A message's `content` as blocks, without blank text, which the API refuses.
fn content(content: &Value) -> Result<Vec<Value>, String> {
    let parts = match content {
        Value::Null => return Ok(Vec::new()),
        Value::String(s) => return Ok(text(s).into_iter().collect()),
        Value::Array(parts) => parts,
        _ => return Err("`content` must be a string or an array of parts.".into()),
    };
    let mut blocks = Vec::with_capacity(parts.len());
    for part in parts {
        let before = blocks.len();
        match part["type"].as_str() {
            Some("text") => blocks.extend(text(part["text"].as_str().ok_or("a text part has no `text`.")?)),
            Some("refusal") => blocks.extend(text(part["refusal"].as_str().unwrap_or_default())),
            Some("image_url") => {
                let url = part["image_url"]["url"].as_str().ok_or("an image part has no `image_url.url`.")?;
                let source = match data_url(url) {
                    Some((media_type, data)) => json!({"type": "base64", "media_type": media_type, "data": data}),
                    None if url.starts_with("data:") => return Err("an image's data URL must be base64.".into()),
                    None => json!({"type": "url", "url": url}),
                };
                blocks.push(json!({"type": "image", "source": source}));
            }
            Some("file") => {
                let Some(("application/pdf", data)) = part["file"]["file_data"].as_str().and_then(data_url) else {
                    return Err("a file must be a PDF, sent in `file_data` as a base64 data URL.".into());
                };
                let source = json!({"type": "base64", "media_type": "application/pdf", "data": data});
                blocks.push(json!({"type": "document", "source": source}));
            }
            other => {
                return Err(format!("this backend does not take content parts of type `{}`.", other.unwrap_or("?")))
            }
        }
        if let Some(block) = blocks.get_mut(before) {
            keep_mark(part, block);
        }
    }
    Ok(blocks)
}

/// Not an OpenAI field: a client that knows the backend sets its own marks.
fn keep_mark(from: &Value, to: &mut Value) {
    if from[CACHE].is_object() {
        to[CACHE] = from[CACHE].clone();
    }
}

fn text(s: &str) -> Option<Value> {
    (!s.trim().is_empty()).then(|| json!({"type": "text", "text": s}))
}

/// Media type and payload of a base64 `data:` URL.
fn data_url(url: &str) -> Option<(&str, &str)> {
    let (head, data) = url.strip_prefix("data:")?.split_once(',')?;
    Some((head.strip_suffix(";base64")?.split(';').next()?, data))
}

/// A chat may hold calls another provider's model made, whose ids can have
/// characters this API refuses.
fn tool_id(id: &str) -> String {
    id.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') { c } else { '_' }).collect()
}

fn tool_use(call: &Value) -> Result<Value, String> {
    let (Some(id), Some(name)) = (call["id"].as_str(), call["function"]["name"].as_str()) else {
        return Err("a tool call needs an `id` and a `function.name`.".into());
    };
    let arguments = call["function"]["arguments"].as_str().unwrap_or_default();
    let input = match serde_json::from_str::<Value>(arguments) {
        Ok(v) if v.is_object() => v,
        _ if arguments.trim().is_empty() => json!({}),
        // Models do write broken arguments. Refusing them would end the chat.
        _ => json!({"arguments": arguments}),
    };
    Ok(json!({"type": "tool_use", "id": tool_id(id), "name": name, "input": input}))
}

fn tool(t: &Value) -> Result<Value, String> {
    let f = &t["function"];
    let (Some("function"), Some(name)) = (t["type"].as_str(), f["name"].as_str()) else {
        return Err("`tools` may hold only functions with a name.".into());
    };
    let mut schema = f["parameters"].as_object().cloned().unwrap_or_default();
    schema.entry("type").or_insert("object".into());
    let mut out = json!({"name": name, "input_schema": schema});
    if f["description"].is_string() {
        out["description"] = f["description"].clone();
    }
    keep_mark(t, &mut out);
    Ok(out)
}

fn tool_choice(choice: &Value, parallel: &Value) -> Result<Option<Value>, String> {
    let mut out = match (choice.as_str(), choice["function"]["name"].as_str()) {
        (Some("none"), _) => return Ok(Some(json!({"type": "none"}))),
        (Some("required"), _) => json!({"type": "any"}),
        (_, Some(name)) => json!({"type": "tool", "name": name}),
        (Some("auto"), _) => json!({"type": "auto"}),
        _ if choice.is_null() && parallel == false => json!({"type": "auto"}),
        _ if choice.is_null() => return Ok(None),
        _ => return Err("`tool_choice` must be auto, none, required or a named function.".into()),
    };
    if parallel == false {
        out["disable_parallel_tool_use"] = true.into();
    }
    Ok(Some(out))
}

fn output_config(v: &Value) -> Result<Map<String, Value>, String> {
    let mut out = Map::new();
    match v["reasoning_effort"].as_str() {
        // Most models here cannot turn it off.
        Some("none" | "minimal") => drop(out.insert("effort".into(), "low".into())),
        Some(effort) => drop(out.insert("effort".into(), effort.into())),
        None => {}
    }
    let format = &v["response_format"];
    match format["type"].as_str() {
        Some("json_schema") => {
            let format = json!({"type": "json_schema", "schema": format["json_schema"]["schema"]});
            out.insert("format".into(), format);
        }
        Some("text") => {}
        None if format.is_null() => {}
        _ => return Err("`response_format` must be `json_schema` or `text`: this backend has no other.".into()),
    }
    Ok(out)
}

fn finish_reason(stop_reason: &Value) -> &'static str {
    match stop_reason.as_str() {
        Some("tool_use") => "tool_calls",
        // The last one: the answer does not match the schema that was asked for.
        Some("max_tokens" | "model_context_window_exceeded" | "schema_enforcement_failed") => "length",
        Some("refusal") => "content_filter",
        _ => "stop",
    }
}

fn usage(u: &Value) -> Value {
    let u = metering::usage_from_object(u).unwrap_or_default();
    json!({
        "prompt_tokens": u.prompt_tokens,
        "completion_tokens": u.completion_tokens,
        "total_tokens": u.prompt_tokens.saturating_add(u.completion_tokens),
        "prompt_tokens_details": {"cached_tokens": u.cached_tokens},
    })
}

impl Chat {
    /// The answer as a chat completion, or `None` if it is no message.
    pub fn response(&self, body: &[u8]) -> Option<Vec<u8>> {
        let v: Value = serde_json::from_slice(body).ok()?;
        let (mut text, mut thinking, mut calls) = (String::new(), String::new(), Vec::new());
        for block in v["content"].as_array()? {
            match block["type"].as_str() {
                Some("text") => text.push_str(block["text"].as_str()?),
                Some("thinking") => thinking.push_str(block["thinking"].as_str().unwrap_or_default()),
                Some("tool_use") => calls.push(json!({
                    "id": block["id"], "type": "function",
                    "function": {"name": block["name"], "arguments": block["input"].to_string()},
                })),
                _ => {}
            }
        }
        let content = if text.is_empty() && !calls.is_empty() { Value::Null } else { text.into() };
        let mut message = json!({"role": "assistant", "content": content});
        if !thinking.is_empty() {
            message["reasoning_content"] = thinking.into();
        }
        if !calls.is_empty() {
            message["tool_calls"] = calls.into();
        }
        let choice = json!({
            "index": 0, "message": message, "logprobs": null, "finish_reason": finish_reason(&v["stop_reason"]),
        });
        let out = json!({
            "id": v["id"], "object": "chat.completion", "created": self.created, "model": self.model,
            "choices": [choice], "usage": usage(&v["usage"]),
        });
        serde_json::to_vec(&out).ok()
    }

    pub fn stream(self) -> ChatStream {
        ChatStream {
            chat: self,
            id: Value::Null,
            usage: json!({}),
            calls: 0,
            open: None,
            pieces: false,
            end: End::Missing,
        }
    }
}

/// An answer that is still coming in, event by event.
pub struct ChatStream {
    chat: Chat,
    id: Value,
    usage: Value,
    /// Tool calls started so far.
    calls: usize,
    /// The input a tool call now being written started with.
    open: Option<Value>,
    /// Whether pieces of that call's input came since.
    pieces: bool,
    end: End,
}

enum End {
    Missing,
    Complete,
    Failed(String),
}

impl ChatStream {
    /// The events for the client that one event of the backend becomes.
    pub fn event(&mut self, event: &[u8]) -> Vec<Vec<u8>> {
        let text = String::from_utf8_lossy(event);
        let data: String = text.lines().filter_map(|l| l.strip_prefix("data:")).collect();
        let Ok(v) = serde_json::from_str::<Value>(data.trim()) else { return Vec::new() };
        match v["type"].as_str() {
            Some("message_start") => {
                self.id = v["message"]["id"].clone();
                metering::merge_usage(&mut self.usage, &v["message"]["usage"]);
                vec![self.delta(json!({"role": "assistant", "content": ""}))]
            }
            Some("content_block_start") => {
                let block = &v["content_block"];
                match block["type"].as_str() {
                    Some("tool_use") => {
                        self.open = Some(block["input"].clone());
                        self.pieces = false;
                        self.calls += 1;
                        let function = json!({"name": block["name"], "arguments": ""});
                        vec![self.call(json!({"id": block["id"], "type": "function", "function": function}))]
                    }
                    Some("text") => self.filled("content", &block["text"]),
                    _ => Vec::new(),
                }
            }
            Some("content_block_delta") => {
                let d = &v["delta"];
                match d["type"].as_str() {
                    Some("text_delta") => self.filled("content", &d["text"]),
                    Some("thinking_delta") => self.filled("reasoning_content", &d["thinking"]),
                    Some("input_json_delta") if self.open.is_some() => match d["partial_json"].as_str() {
                        Some(piece) if !piece.is_empty() => {
                            self.pieces = true;
                            vec![self.call(json!({"function": {"arguments": piece}}))]
                        }
                        _ => Vec::new(),
                    },
                    _ => Vec::new(),
                }
            }
            // A call without arguments has no pieces, but clients parse them.
            Some("content_block_stop") => match self.open.take().filter(|_| !self.pieces) {
                Some(input) => {
                    let input = if input.is_object() { input.to_string() } else { "{}".into() };
                    vec![self.call(json!({"function": {"arguments": input}}))]
                }
                None => Vec::new(),
            },
            Some("message_delta") => {
                metering::merge_usage(&mut self.usage, &v["usage"]);
                match &v["delta"]["stop_reason"] {
                    Value::Null => Vec::new(),
                    reason => vec![self.chunk(json!([{
                        "index": 0, "delta": {}, "logprobs": null, "finish_reason": finish_reason(reason),
                    }]))],
                }
            }
            Some("message_stop") => {
                self.end = End::Complete;
                let mut out = Vec::new();
                if self.chat.include_usage {
                    let mut last = self.envelope(json!([]));
                    last["usage"] = usage(&self.usage);
                    out.push(sse(&last));
                }
                out.push(b"data: [DONE]\n\n".to_vec());
                out
            }
            Some("error") => {
                let error = &v["error"];
                let message = error["message"].as_str().unwrap_or("unknown error");
                self.end = End::Failed(format!("upstream error in the stream: {message}"));
                vec![sse(&json!({"error": {"message": message, "type": error["type"], "code": error["type"]}}))]
            }
            // Thinking can be silent for minutes. A comment keeps proxies
            // from closing the connection.
            Some("ping") => vec![b": ping\n\n".to_vec()],
            _ => Vec::new(),
        }
    }

    /// Why the stream is no complete answer, once it has ended.
    pub fn failure(&self) -> Option<String> {
        match &self.end {
            End::Complete => None,
            End::Missing => Some("the backend's stream ended before its answer was complete".into()),
            End::Failed(message) => Some(message.clone()),
        }
    }

    fn filled(&self, field: &str, text: &Value) -> Vec<Vec<u8>> {
        match text.as_str() {
            Some(s) if !s.is_empty() => vec![self.delta(json!({field: s}))],
            _ => Vec::new(),
        }
    }

    /// A piece of the newest tool call.
    fn call(&self, mut piece: Value) -> Vec<u8> {
        piece["index"] = (self.calls.saturating_sub(1)).into();
        self.delta(json!({"tool_calls": [piece]}))
    }

    fn delta(&self, delta: Value) -> Vec<u8> {
        self.chunk(json!([{"index": 0, "delta": delta, "logprobs": null, "finish_reason": null}]))
    }

    fn chunk(&self, choices: Value) -> Vec<u8> {
        sse(&self.envelope(choices))
    }

    fn envelope(&self, choices: Value) -> Value {
        json!({
            "id": self.id, "object": "chat.completion.chunk", "created": self.chat.created,
            "model": self.chat.model, "choices": choices,
        })
    }
}

fn sse(v: &Value) -> Vec<u8> {
    format!("data: {v}\n\n").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convert(body: Value) -> Result<Value, String> {
        request(body.to_string().as_bytes(), 7).map(|(sent, _)| serde_json::from_slice(&sent).unwrap())
    }

    fn chat(include_usage: bool) -> Chat {
        Chat { model: json!("claude-up"), include_usage, created: 7 }
    }

    /// The JSON of the events a stream becomes; `[DONE]` as a string.
    fn stream(chat: Chat, events: &[Value]) -> (Vec<Value>, Option<String>) {
        let mut s = chat.stream();
        let out =
            events.iter().flat_map(|e| s.event(format!("event: x\ndata: {e}\n\n").as_bytes())).collect::<Vec<_>>();
        let payload = |e: Vec<u8>| {
            let e = String::from_utf8(e).unwrap();
            let e = e.strip_suffix("\n\n").unwrap();
            e.strip_prefix("data: ").map(|p| serde_json::from_str(p).unwrap_or(json!(p))).unwrap_or(json!(e))
        };
        (out.into_iter().map(payload).collect(), s.failure())
    }

    #[test]
    fn a_whole_conversation_is_converted() {
        let sent = convert(json!({
            "model": "claude-up", "stream": true, "stream_options": {"include_usage": true},
            "temperature": 0.3, "top_p": 0.9, "seed": 1, "user": "someone",
            "max_completion_tokens": 500, "stop": ["END", "\n"], "reasoning_effort": "minimal",
            "tools": [
                {"type": "function", "function": {"name": "weather", "description": "Looks it up", "strict": true,
                    "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}}},
                {"type": "function", "function": {"name": "now"}},
            ],
            "tool_choice": "required", "parallel_tool_calls": false,
            "response_format": {"type": "json_schema", "json_schema": {"name": "x", "schema": {"type": "object"}}},
            "messages": [
                {"role": "system", "content": "Be brief."},
                {"role": "user", "content": [
                    {"type": "text", "text": "Look"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AA==", "detail": "low"}},
                    {"type": "image_url", "image_url": {"url": "https://example.com/a.png"}},
                    {"type": "file", "file": {"filename": "a.pdf", "file_data": "data:application/pdf;base64,BB=="}},
                ]},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "functions.weather:0", "type": "function",
                     "function": {"name": "weather", "arguments": "{\"city\":\"Ulm\"}"}},
                    {"id": "call_2", "type": "function", "function": {"name": "now", "arguments": ""}},
                ]},
                {"role": "tool", "tool_call_id": "functions.weather:0", "content": "sunny"},
                {"role": "tool", "tool_call_id": "call_2", "content": ""},
                {"role": "user", "content": "And?"},
            ],
        }))
        .unwrap();
        let mark = json!({"type": "ephemeral"});
        assert_eq!(
            sent,
            json!({
                "model": "claude-up", "max_tokens": 500, "stream": true, "stop_sequences": ["END"],
                "system": [{"type": "text", "text": "Be brief.", "cache_control": mark}],
                "tools": [
                    {"name": "weather", "description": "Looks it up",
                     "input_schema": {"type": "object", "properties": {"city": {"type": "string"}}}},
                    {"name": "now", "input_schema": {"type": "object"}, "cache_control": mark},
                ],
                "tool_choice": {"type": "any", "disable_parallel_tool_use": true},
                "output_config": {"effort": "low", "format": {"type": "json_schema", "schema": {"type": "object"}}},
                "messages": [
                    {"role": "user", "content": [
                        {"type": "text", "text": "Look"},
                        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA=="}},
                        {"type": "image", "source": {"type": "url", "url": "https://example.com/a.png"}},
                        {"type": "document",
                         "source": {"type": "base64", "media_type": "application/pdf", "data": "BB=="},
                         "cache_control": mark},
                    ]},
                    {"role": "assistant", "content": [
                        {"type": "tool_use", "id": "functions_weather_0", "name": "weather", "input": {"city": "Ulm"}},
                        {"type": "tool_use", "id": "call_2", "name": "now", "input": {}},
                    ]},
                    {"role": "user", "content": [
                        {"type": "tool_result", "tool_use_id": "functions_weather_0",
                         "content": [{"type": "text", "text": "sunny"}]},
                        {"type": "tool_result", "tool_use_id": "call_2", "content": []},
                        {"type": "text", "text": "And?", "cache_control": mark},
                    ]},
                ],
            })
        );
    }

    #[test]
    fn little_is_sent_for_a_plain_request() {
        let sent = convert(json!({"model": "m", "stop": null, "tools": [], "tool_choice": "auto",
            "response_format": {"type": "text"}, "messages": [
            {"role": "user", "content": "hi"}, {"role": "assistant", "content": " "}]}))
        .unwrap();
        let text = json!({"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}});
        assert_eq!(sent, json!({"model": "m", "max_tokens": 32000, "messages": [{"role": "user", "content": [text]}]}));
    }

    #[test]
    fn marks_of_the_client_replace_the_automatic_ones() {
        let mark = json!({"type": "ephemeral", "ttl": "1h"});
        let sent = convert(json!({"model": "m", "messages": [
            {"role": "system", "content": [{"type": "text", "text": "Long", "cache_control": mark}]},
            {"role": "user", "content": "hi"},
            {"role": "tool", "tool_call_id": "c", "content": [{"type": "text", "text": "r", "cache_control": mark}]},
        ]}))
        .unwrap();
        assert_eq!(sent["system"][0]["cache_control"], mark);
        assert_eq!(
            sent["messages"][0]["content"],
            json!([
                {"type": "text", "text": "hi"},
                {"type": "tool_result", "tool_use_id": "c", "content": [{"type": "text", "text": "r"}],
                 "cache_control": mark},
            ])
        );
    }

    #[test]
    fn the_end_of_the_previous_request_is_marked_too() {
        let turn = |role: &str, text: &str| json!({"role": role, "content": text});
        let sent = convert(json!({"model": "m", "messages": [
            turn("user", "1"), turn("assistant", "2"), turn("user", "3"), turn("assistant", "4"), turn("user", "5"),
        ]}))
        .unwrap();
        let marked = |m: &Value| m["content"][0]["cache_control"].is_object();
        let marked: Vec<bool> = sent["messages"].as_array().unwrap().iter().map(marked).collect();
        assert_eq!(marked, [false, false, true, false, true]);
    }

    #[test]
    fn broken_arguments_of_an_earlier_call_are_kept() {
        let call = json!({"id": "c", "type": "function", "function": {"name": "f", "arguments": "{\"a\":"}});
        assert_eq!(tool_use(&call).unwrap()["input"], json!({"arguments": "{\"a\":"}));
    }

    #[test]
    fn what_the_backend_cannot_do_is_refused() {
        let with = |field: &str, value: Value| {
            let mut v = json!({"model": "m", "messages": [{"role": "user", "content": "hi"}]});
            v[field] = value;
            v
        };
        let part = |part: Value| with("messages", json!([{"role": "user", "content": [part]}]));
        for (body, reason) in [
            (json!([1]), "`messages`"),
            (with("n", json!(2)), "`n`"),
            (with("functions", json!([])), "`tools`"),
            (with("messages", json!([{"role": "robot"}])), "`role`"),
            (with("messages", json!([{"role": "tool", "content": "x"}])), "`tool_call_id`"),
            (with("tools", json!([{"type": "web_search"}])), "`tools`"),
            (with("response_format", json!({"type": "json_object"})), "`response_format`"),
            (part(json!({"type": "input_audio"})), "`input_audio`"),
            (part(json!({"type": "image_url", "image_url": {"url": "data:image/png,x"}})), "base64"),
            (part(json!({"type": "file", "file": {"file_id": "f"}})), "PDF"),
        ] {
            let error = convert(body.clone()).unwrap_err();
            assert!(error.contains(reason), "{body}: {error}");
        }
        assert!(request(b"no json", 0).is_err());
    }

    #[test]
    fn an_answer_is_converted() {
        let body = json!({
            "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-up-20260101",
            "stop_reason": "tool_use", "content": [
                {"type": "thinking", "thinking": "Hm.", "signature": "s"},
                {"type": "text", "text": "One moment."},
                {"type": "tool_use", "id": "toolu_1", "name": "weather", "input": {"city": "Ulm"}},
            ],
            "usage": {"input_tokens": 10, "cache_read_input_tokens": 300, "cache_creation_input_tokens": 0,
                      "output_tokens": 5},
        });
        let out = chat(false).response(body.to_string().as_bytes()).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&out).unwrap(),
            json!({
                "id": "msg_1", "object": "chat.completion", "created": 7, "model": "claude-up",
                "choices": [{"index": 0, "logprobs": null, "finish_reason": "tool_calls", "message": {
                    "role": "assistant", "content": "One moment.", "reasoning_content": "Hm.",
                    "tool_calls": [{"id": "toolu_1", "type": "function",
                                    "function": {"name": "weather", "arguments": "{\"city\":\"Ulm\"}"}}],
                }}],
                "usage": {"prompt_tokens": 310, "completion_tokens": 5, "total_tokens": 315,
                          "prompt_tokens_details": {"cached_tokens": 300}},
            })
        );
        assert!(chat(false).response(b"{}").is_none());
        for (reason, want) in [
            ("end_turn", "stop"),
            ("stop_sequence", "stop"),
            ("max_tokens", "length"),
            ("model_context_window_exceeded", "length"),
            ("refusal", "content_filter"),
        ] {
            assert_eq!(finish_reason(&json!(reason)), want);
        }
    }

    #[test]
    fn a_stream_is_converted() {
        let start = |i: u32, block: Value| json!({"type": "content_block_start", "index": i, "content_block": block});
        let delta = |i: u32, delta: Value| json!({"type": "content_block_delta", "index": i, "delta": delta});
        let stop = |i: u32| json!({"type": "content_block_stop", "index": i});
        let (out, failure) = stream(
            chat(true),
            &[
                json!({"type": "message_start", "message": {"id": "msg_1", "model": "claude-up-20260101",
                       "usage": {"input_tokens": 10, "cache_read_input_tokens": 300, "output_tokens": 1}}}),
                start(0, json!({"type": "thinking", "thinking": ""})),
                json!({"type": "ping"}),
                delta(0, json!({"type": "thinking_delta", "thinking": "Hm."})),
                delta(0, json!({"type": "signature_delta", "signature": "s"})),
                stop(0),
                start(1, json!({"type": "text", "text": ""})),
                delta(1, json!({"type": "text_delta", "text": "Hi"})),
                stop(1),
                start(2, json!({"type": "tool_use", "id": "toolu_1", "name": "weather", "input": {}})),
                delta(2, json!({"type": "input_json_delta", "partial_json": ""})),
                delta(2, json!({"type": "input_json_delta", "partial_json": "{\"city\":"})),
                delta(2, json!({"type": "input_json_delta", "partial_json": "\"Ulm\"}"})),
                stop(2),
                start(3, json!({"type": "tool_use", "id": "toolu_2", "name": "now", "input": {}})),
                stop(3),
                json!({"type": "something_new"}),
                json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 15}}),
                json!({"type": "message_stop"}),
            ],
        );
        assert_eq!(failure, None);
        let deltas: Vec<&Value> =
            out.iter().filter(|e| e["choices"][0].is_object()).map(|e| &e["choices"][0]["delta"]).collect();
        let call = |index: u32, rest: Value| {
            let mut call = rest;
            call["index"] = index.into();
            json!({"tool_calls": [call]})
        };
        let named =
            |id: &str, name: &str| json!({"id": id, "type": "function", "function": {"name": name, "arguments": ""}});
        let piece = |arguments: &str| json!({"function": {"arguments": arguments}});
        assert_eq!(
            deltas,
            [
                &json!({"role": "assistant", "content": ""}),
                &json!({"reasoning_content": "Hm."}),
                &json!({"content": "Hi"}),
                &call(0, named("toolu_1", "weather")),
                &call(0, piece("{\"city\":")),
                &call(0, piece("\"Ulm\"}")),
                &call(1, named("toolu_2", "now")),
                &call(1, piece("{}")),
                &json!({}),
            ]
        );
        assert_eq!(out[1], ": ping");
        let [.., finish, usage, done] = &out[..] else { panic!("{out:?}") };
        assert_eq!(finish["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!((&usage["choices"], &usage["usage"]["total_tokens"]), (&json!([]), &json!(325)));
        assert_eq!(usage["usage"]["prompt_tokens_details"]["cached_tokens"], 300);
        assert_eq!(done, "[DONE]");
        assert!(out.iter().filter(|e| e.is_object()).all(|e| e["id"] == "msg_1" && e["model"] == "claude-up"));
    }

    #[test]
    fn a_broken_stream_is_told_from_a_complete_one() {
        let overloaded = json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}});
        let (out, failure) = stream(chat(false), &[overloaded]);
        assert_eq!(out[0]["error"]["message"], "Overloaded");
        assert!(failure.unwrap().contains("Overloaded"));
        assert!(stream(chat(false), &[]).1.unwrap().contains("ended before"));
        assert_eq!(stream(chat(false), &[json!({"type": "message_stop"})]), (vec![json!("[DONE]")], None));
    }
}
