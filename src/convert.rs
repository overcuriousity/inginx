//! Body conversions a mapping row can ask for, between two public API formats.
//! Pure: no database, no requests.

use serde_json::{json, Map, Value};
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conversion {
    /// The client speaks OpenAI Decisions, the backend System One.
    DecisionsToSystemOne,
}

impl Conversion {
    pub const ALL: &[Conversion] = &[Conversion::DecisionsToSystemOne];

    /// Stored in the database and sent by the admin form.
    pub fn id(self) -> &'static str {
        match self {
            Conversion::DecisionsToSystemOne => "decisions-systemone",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Conversion::DecisionsToSystemOne => "OpenAI Decisions → System One",
        }
    }

    pub fn from_id(id: &str) -> Option<Conversion> {
        Self::ALL.iter().copied().find(|c| c.id() == id)
    }

    /// The body for the backend, and what turns its answer back. The error is
    /// shown to the client.
    pub fn request(self, body: &[u8]) -> Result<(Vec<u8>, Pending), String> {
        let v: Value = serde_json::from_slice(body).map_err(|_| "The request body must be JSON.")?;
        match self {
            Conversion::DecisionsToSystemOne => decisions_request(&v),
        }
    }
}

/// What a converted request asked, to convert its answer back.
#[derive(Debug)]
pub struct Pending {
    model: Value,
    /// In the client's order.
    questions: Vec<Question>,
}

#[derive(Debug)]
struct Question {
    /// Key in System One's `questions` and `answers`.
    id: String,
    /// The client's `name`, or null.
    name: Value,
    kind: Kind,
}

#[derive(Debug)]
enum Kind {
    Predicate,
    /// System One's option key and the client's value, a string or a boolean.
    Choice(Vec<(String, Value)>),
    /// The labels, lowest level first.
    Score(Vec<String>),
}

fn decisions_request(v: &Value) -> Result<(Vec<u8>, Pending), String> {
    let list = v["questions"].as_array().filter(|q| !q.is_empty()).ok_or("`questions` must be a non-empty array.")?;
    let names: HashSet<&str> = list.iter().filter_map(|q| q["name"].as_str()).collect();
    let mut questions = Map::new();
    let mut pending = Vec::with_capacity(list.len());
    for (i, q) in list.iter().enumerate() {
        let at = |e: String| format!("`questions[{i}]`: {e}");
        // Some models read the key, so the client's name is kept if it can be one.
        let id = match q["name"].as_str() {
            Some(name) if !name.is_empty() && !questions.contains_key(name) => name.to_string(),
            _ => free_id(i, &names),
        };
        let (kind, question) = question(q).map_err(at)?;
        questions.insert(id.clone(), question);
        pending.push(Question { id, name: q["name"].clone(), kind });
    }

    // Only these fields: some System One servers refuse any other.
    let mut out = Map::new();
    if let Some(model) = v.get("model") {
        out.insert("model".into(), model.clone());
    }
    out.insert("state".into(), state(&v["input"])?);
    out.insert("questions".into(), Value::Object(questions));
    Ok((Value::Object(out).to_string().into_bytes(), Pending { model: v["model"].clone(), questions: pending }))
}

/// An id for question `i` that no question has as its name.
fn free_id(i: usize, names: &HashSet<&str>) -> String {
    let mut id = format!("q{i}");
    while names.contains(id.as_str()) {
        id.push('_');
    }
    id
}

fn question(q: &Value) -> Result<(Kind, Value), String> {
    let instructions = match &q["instructions"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().map(part_text).collect::<Result<Vec<_>, _>>()?.join("\n"),
        _ => return Err("`instructions` must be a string or an array of parts.".into()),
    };
    match q["type"].as_str() {
        Some("predicate") => Ok((Kind::Predicate, json!({"type": "noul", "instructions": instructions}))),
        Some("choice") => {
            let choices = q["choices"].as_array().ok_or("`choices` must be an array.")?;
            let mut criteria = Map::new();
            let mut options = Vec::with_capacity(choices.len());
            for choice in choices {
                let value = &choice["value"];
                let key = match value {
                    Value::String(s) => s.clone(),
                    Value::Bool(b) => b.to_string(),
                    _ => return Err("the `value` of a choice must be a string or a boolean.".into()),
                };
                // Also `true` beside `"true"`, which System One cannot tell apart.
                if criteria.insert(key.clone(), choice["description"].clone()).is_some() {
                    return Err(format!("the choice `{key}` is there twice."));
                }
                options.push((key, value.clone()));
            }
            let question = json!({"type": "choice", "instructions": instructions, "criteria": criteria});
            Ok((Kind::Choice(options), question))
        }
        Some("score") => {
            let levels = q["levels"].as_array().ok_or("`levels` must be an array.")?;
            let mut criteria = Vec::with_capacity(levels.len());
            let mut labels = Vec::with_capacity(levels.len());
            for level in levels {
                let label = level["label"].as_str().ok_or("the `label` of a level must be a string.")?;
                criteria.push(match level["description"].as_str() {
                    Some(description) => format!("{label}: {description}"),
                    None => label.to_string(),
                });
                labels.push(label.to_string());
            }
            let question = json!({"type": "score", "instructions": instructions, "criteria": criteria});
            Ok((Kind::Score(labels), question))
        }
        _ => Err("`type` must be `predicate`, `choice` or `score`.".into()),
    }
}

/// `input` as System One's `state`. Messages stay an array; System One servers
/// that read images take them from `image_url` parts of a message's `content`.
fn state(input: &Value) -> Result<Value, String> {
    let items = match input {
        Value::String(_) => return Ok(input.clone()),
        Value::Array(items) => items,
        _ => return Err("`input` must be a string or an array.".into()),
    };
    let mut items = items.clone();
    for item in &mut items {
        for field in ["content", "output"] {
            let Some(Value::Array(parts)) = item.get_mut(field) else { continue };
            for part in parts {
                *part = match (field, &part["type"], &part["image_url"]) {
                    ("content", Value::String(t), Value::String(url)) if t == "input_image" => {
                        json!({"type": "image_url", "image_url": {"url": url}})
                    }
                    _ => json!({"type": "text", "text": part_text(part)?}),
                };
            }
        }
    }
    Ok(Value::Array(items))
}

fn part_text(part: &Value) -> Result<String, String> {
    let text = |field: &str| part[field].as_str().map(String::from);
    let found = match part["type"].as_str() {
        Some("input_text" | "output_text") => text("text"),
        Some("refusal") => text("refusal"),
        Some("input_json") => part.get("data").map(Value::to_string),
        Some("input_image") => {
            return Err("images are only supported in the `content` of an input message.".into());
        }
        _ => None,
    };
    found.ok_or_else(|| "a content part is malformed or of an unknown type.".into())
}

impl Pending {
    /// The backend's answer in the format the client asked in, or `None` if it
    /// does not answer every question.
    pub fn response(&self, body: &[u8]) -> Option<Vec<u8>> {
        let v: Value = serde_json::from_slice(body).ok()?;
        let answers =
            self.questions.iter().map(|q| q.answer(v.get("answers")?.get(&q.id)?)).collect::<Option<Vec<_>>>()?;
        // llama-server names the model by its file path, so the request's name is used.
        let mut out = json!({"model": self.model, "answers": answers});
        if let Some(usage) = v.get("usage").filter(|u| u.is_object()) {
            let count = |field: &str| usage[field].as_u64().unwrap_or(0);
            let (input, output) = (count("input_tokens"), count("output_tokens"));
            // System One has no details; OpenAI's SDKs require the fields.
            out["usage"] = json!({
                "input_tokens": input,
                "input_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 0},
                "output_tokens": output,
                "output_tokens_details": {"reasoning_tokens": 0},
                "total_tokens": input + output,
            });
        }
        serde_json::to_vec(&out).ok()
    }
}

impl Question {
    fn answer(&self, a: &Value) -> Option<Value> {
        let number = |v: &Value| v.is_number().then(|| v.clone());
        let probability = |key: &str| number(&a["probabilities"][key]);
        Some(match &self.kind {
            Kind::Predicate => json!({"type": "predicate", "name": self.name, "probability": number(&a["noul"])?}),
            Kind::Choice(options) => {
                let chosen = a["choice"].as_str()?;
                let (_, choice) = options.iter().find(|(key, _)| key == chosen)?;
                let probabilities = options
                    .iter()
                    .map(|(key, value)| Some(json!({"value": value, "probability": probability(key)?})))
                    .collect::<Option<Vec<_>>>()?;
                json!({
                    "type": "choice", "name": self.name, "choice": choice,
                    "confidence": number(&a["confidence"])?, "probabilities": probabilities,
                })
            }
            Kind::Score(labels) => {
                // Both formats count levels from 0.
                let probabilities = labels
                    .iter()
                    .enumerate()
                    .map(|(i, label)| {
                        Some(json!({"label": label, "value": i, "probability": probability(&i.to_string())?}))
                    })
                    .collect::<Option<Vec<_>>>()?;
                json!({
                    "type": "score", "name": self.name, "score": number(&a["score"])?,
                    "confidence": number(&a["confidence"])?, "probabilities": probabilities,
                })
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(v: Value) -> Result<(Value, Pending), String> {
        let (body, pending) = Conversion::DecisionsToSystemOne.request(v.to_string().as_bytes())?;
        Ok((serde_json::from_slice(&body).unwrap(), pending))
    }

    fn predicate(name: &str) -> Value {
        json!({"type": "predicate", "name": name, "instructions": "?"})
    }

    #[test]
    fn every_question_type_both_ways() {
        let (sent, pending) = request(json!({
            "model": "m",
            "input": "I was charged twice.",
            "safety_identifier": "u1",
            "questions": [
                {"type": "score", "name": "urgency", "instructions": "How urgent?",
                 "levels": [{"label": "low", "description": "can wait"}, {"label": "high"}]},
                {"type": "predicate", "name": "angry", "instructions": "Angry?"},
                {"type": "choice", "name": "team", "instructions": "Which team?",
                 "choices": [{"value": "billing", "description": "money"}, {"value": false}]},
            ],
        }))
        .unwrap();
        assert_eq!(
            sent,
            json!({
                "model": "m",
                "state": "I was charged twice.",
                "questions": {
                    "urgency": {"type": "score", "instructions": "How urgent?", "criteria": ["low: can wait", "high"]},
                    "angry": {"type": "noul", "instructions": "Angry?"},
                    "team": {"type": "choice", "instructions": "Which team?",
                             "criteria": {"billing": "money", "false": null}},
                },
            })
        );

        let answer = pending
            .response(
                json!({
                    "model": "/models/m.gguf",
                    "answers": {
                        "angry": {"type": "noul", "noul": 0.63},
                        "team": {"type": "choice", "choice": "false", "confidence": 0.8,
                                 "probabilities": {"false": 0.9, "billing": 0.1}},
                        "urgency": {"type": "score", "score": 0.75, "confidence": 0.5,
                                    "legend": {"0": "low: can wait", "1": "high"},
                                    "probabilities": {"0": 0.25, "1": 0.75}},
                    },
                    "usage": {"input_tokens": 239, "output_tokens": 0},
                })
                .to_string()
                .as_bytes(),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&answer).unwrap(),
            json!({
                "model": "m",
                "answers": [
                    {"type": "score", "name": "urgency", "score": 0.75, "confidence": 0.5, "probabilities": [
                        {"label": "low", "value": 0, "probability": 0.25},
                        {"label": "high", "value": 1, "probability": 0.75},
                    ]},
                    {"type": "predicate", "name": "angry", "probability": 0.63},
                    {"type": "choice", "name": "team", "choice": false, "confidence": 0.8, "probabilities": [
                        {"value": "billing", "probability": 0.1},
                        {"value": false, "probability": 0.9},
                    ]},
                ],
                "usage": {
                    "input_tokens": 239, "input_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 0},
                    "output_tokens": 0, "output_tokens_details": {"reasoning_tokens": 0},
                    "total_tokens": 239,
                },
            })
        );
    }

    #[test]
    fn unnamed_and_repeated_names_keep_their_own_answers() {
        let unnamed = json!({"type": "predicate", "instructions": "?"});
        let (sent, pending) =
            request(json!({"input": "x", "questions": [unnamed, predicate("q0"), predicate("a"), predicate("a")]}))
                .unwrap();
        let ids: Vec<&String> = sent["questions"].as_object().unwrap().keys().collect();
        assert_eq!(ids, ["q0_", "q0", "a", "q3"]);

        let answers = json!({"q0_": {"noul": 0.0}, "q0": {"noul": 0.1}, "a": {"noul": 0.2}, "q3": {"noul": 0.3}});
        let out = pending.response(json!({"answers": answers}).to_string().as_bytes()).unwrap();
        let out: Value = serde_json::from_slice(&out).unwrap();
        let got: Vec<_> =
            out["answers"].as_array().unwrap().iter().map(|a| (a["name"].clone(), a["probability"].clone())).collect();
        assert_eq!(
            got,
            [(Value::Null, json!(0.0)), (json!("q0"), json!(0.1)), (json!("a"), json!(0.2)), (json!("a"), json!(0.3))]
        );
        assert!(out.get("usage").is_none());
    }

    #[test]
    fn messages_and_parts_become_state() {
        let (sent, _) = request(json!({
            "input": [
                {"role": "user", "content": "plain"},
                {"role": "user", "content": [
                    {"type": "input_text", "text": "look"},
                    {"type": "input_json", "data": {"a": 1}},
                    {"type": "input_image", "image_url": "data:image/png;base64,AA", "detail": "low"},
                ]},
                {"type": "function_call_output", "call_id": "c", "output": [{"type": "input_text", "text": "done"}]},
            ],
            "questions": [{"type": "predicate", "instructions": [
                {"type": "input_text", "text": "Is it"}, {"type": "input_json", "data": {"b": 2}},
            ]}],
        }))
        .unwrap();
        assert_eq!(
            sent["state"],
            json!([
                {"role": "user", "content": "plain"},
                {"role": "user", "content": [
                    {"type": "text", "text": "look"},
                    {"type": "text", "text": "{\"a\":1}"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AA"}},
                ]},
                {"type": "function_call_output", "call_id": "c", "output": [{"type": "text", "text": "done"}]},
            ])
        );
        assert_eq!(sent["questions"]["q0"]["instructions"], "Is it\n{\"b\":2}");
    }

    #[test]
    fn what_system_one_cannot_express_is_refused() {
        let image = json!({"type": "input_image", "image_url": "data:image/png;base64,AA"});
        let one = json!([predicate("a")]);
        for (body, reason) in [
            (json!([1]), "`questions`"),
            (json!({"input": "x", "questions": []}), "`questions`"),
            (json!({"questions": one}), "`input`"),
            (json!({"input": "x", "questions": [1]}), "`questions[0]`"),
            (json!({"input": "x", "questions": [{"type": "essay", "instructions": "?"}]}), "`type`"),
            (json!({"input": "x", "questions": [{"type": "predicate", "instructions": [image]}]}), "images"),
            (json!({"input": [{"type": "function_call_output", "output": [image]}], "questions": one}), "images"),
            (
                json!({"input": "x", "questions": [{"type": "choice", "instructions": "?",
                       "choices": [{"value": true}, {"value": "true"}]}]}),
                "twice",
            ),
        ] {
            let error = request(body.clone()).unwrap_err();
            assert!(error.contains(reason), "{body}: {error}");
        }
        assert!(Conversion::DecisionsToSystemOne.request(b"no json").is_err());
    }

    #[test]
    fn an_incomplete_answer_is_none() {
        let (_, pending) = request(json!({"input": "x", "questions": [predicate("a")]})).unwrap();
        for body in ["", "{}", r#"{"answers":{}}"#, r#"{"answers":{"a":{"noul":null}}}"#, r#"{"answers":[]}"#] {
            assert!(pending.response(body.as_bytes()).is_none(), "{body}");
        }
    }
}
