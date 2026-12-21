//! A strict reading of `multipart/form-data`, enough to find, rewrite or add
//! one form field.
//!
//! The model of an upload is a scope decision, so inginx must read the same
//! field the backend's form parser will. A byte scan for `name="model"` does
//! not: it matches a `filename="model"`, misses `name=model`, and stops at
//! the first of two `model` parts. This parser frames parts by the boundary
//! and reads each part's `Content-Disposition` name the way form parsers do:
//! parameter names case-insensitively, quoted or not, `name*` included.

use std::ops::Range;

pub struct Form {
    boundary: String,
    /// Where the first delimiter starts; anything before it is preamble.
    first: usize,
    parts: Vec<Part>,
}

struct Part {
    names: Vec<String>,
    value: Range<usize>,
}

/// What a form holds under one field name.
pub enum Field {
    Absent,
    One(String),
    /// More than one part answers to the name; backends disagree on which
    /// one wins, so the caller must not pick.
    Ambiguous,
}

fn boundary(content_type: &str) -> Option<String> {
    let (mime, params) = content_type.split_once(';')?;
    if !mime.trim().to_ascii_lowercase().starts_with("multipart/") {
        return None;
    }
    split_params(params)
        .into_iter()
        .filter_map(|p| p.split_once('=').map(|(k, v)| (k.trim().to_ascii_lowercase(), unquote(v.trim()))))
        .find(|(k, _)| k == "boundary")
        .map(|(_, v)| v)
        .filter(|b| !b.is_empty())
}

/// Splits on `;` outside double quotes, so a `filename="a;name=model"` stays
/// one parameter.
fn split_params(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut quoted, mut escaped) = (false, false);
    for c in s.chars() {
        match c {
            _ if escaped => {
                escaped = false;
                cur.push(c);
            }
            '\\' if quoted => {
                escaped = true;
                cur.push(c);
            }
            '"' => {
                quoted = !quoted;
                cur.push(c);
            }
            ';' if !quoted => out.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out
}

fn unquote(v: &str) -> String {
    match v.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
        Some(inner) => {
            let mut out = String::with_capacity(inner.len());
            let mut chars = inner.chars();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => out.extend(chars.next()),
                    c => out.push(c),
                }
            }
            out
        }
        None => v.to_string(),
    }
}

/// Every name a part's headers give it: `name` and `name*` (RFC 5987
/// `charset'lang'value`, percent-encoded).
fn part_names(headers: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(headers);
    let Some(disposition) = text.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.trim().eq_ignore_ascii_case("content-disposition").then(|| v.trim().to_string())
    }) else {
        return Vec::new();
    };
    split_params(&disposition)
        .into_iter()
        .skip(1)
        .filter_map(|p| {
            let (k, v) = p.split_once('=')?;
            match k.trim().to_ascii_lowercase().as_str() {
                "name" => Some(unquote(v.trim())),
                "name*" => {
                    let raw = unquote(v.trim());
                    let encoded = raw.rsplit('\'').next().unwrap_or(&raw).to_string();
                    Some(urlencoding::decode(&encoded).map(|c| c.into_owned()).unwrap_or(encoded))
                }
                _ => None,
            }
        })
        .collect()
}

fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    haystack.get(from..)?.windows(needle.len()).position(|w| w == needle).map(|i| i + from)
}

/// The next delimiter that starts a line, at or after `from`.
fn next_delimiter(body: &[u8], delim: &[u8], from: usize) -> Option<usize> {
    let mut at = from;
    loop {
        let pos = find(body, delim, at)?;
        if pos == 0 || body[pos - 1] == b'\n' {
            return Some(pos);
        }
        at = pos + 1;
    }
}

/// Frames a body by its boundary. `None` when the content type names no
/// boundary or the body does not frame cleanly up to the closing delimiter.
pub fn parse(body: &[u8], content_type: &str) -> Option<Form> {
    let boundary = boundary(content_type)?;
    let delim = format!("--{boundary}").into_bytes();
    let first = next_delimiter(body, &delim, 0)?;
    let mut parts = Vec::new();
    let mut at = first;
    loop {
        let mut cursor = at + delim.len();
        if body.get(cursor..cursor + 2) == Some(b"--") {
            return Some(Form { boundary, first, parts });
        }
        while matches!(body.get(cursor), Some(b' ' | b'\t')) {
            cursor += 1;
        }
        cursor += match body.get(cursor..)? {
            [b'\r', b'\n', ..] => 2,
            [b'\n', ..] => 1,
            _ => return None,
        };
        let (head_end, value_start) = match body.get(cursor..)? {
            // No headers at all: the blank line is right here.
            [b'\r', b'\n', ..] => (cursor, cursor + 2),
            [b'\n', ..] => (cursor, cursor + 1),
            _ => match (find(body, b"\r\n\r\n", cursor), find(body, b"\n\n", cursor)) {
                (Some(c), Some(l)) if l < c => (l, l + 2),
                (Some(c), _) => (c, c + 4),
                (None, Some(l)) => (l, l + 2),
                (None, None) => return None,
            },
        };
        let headers = &body[cursor..head_end];
        let next = next_delimiter(body, &delim, value_start)?;
        let value_end =
            if body[..next].ends_with(b"\r\n") { next - 2 } else { next.saturating_sub(1) }.max(value_start);
        if headers.windows(delim.len()).any(|w| w == delim.as_slice()) {
            return None;
        }
        parts.push(Part { names: part_names(headers), value: value_start..value_end });
        at = next;
    }
}

impl Form {
    fn matching(&self, field: &str) -> Vec<&Part> {
        self.parts.iter().filter(|p| p.names.iter().any(|n| n.eq_ignore_ascii_case(field))).collect()
    }

    /// The field's value, trimmed, as text.
    pub fn field(&self, body: &[u8], field: &str) -> Field {
        match self.matching(field).as_slice() {
            [] => Field::Absent,
            [part] => Field::One(String::from_utf8_lossy(&body[part.value.clone()]).trim().to_string()),
            _ => Field::Ambiguous,
        }
    }

    /// The body with the field set to `value`: rewritten in place when one
    /// part holds it, added as the first part when none does. `None` when
    /// the field is ambiguous.
    pub fn set(&self, body: &[u8], field: &str, value: &str) -> Option<Vec<u8>> {
        let (at, end, insert) = match self.matching(field).as_slice() {
            [] => {
                let part = format!(
                    "--{}\r\nContent-Disposition: form-data; name=\"{field}\"\r\n\r\n{value}\r\n",
                    self.boundary
                );
                (self.first, self.first, part)
            }
            [part] => (part.value.start, part.value.end, value.to_string()),
            _ => return None,
        };
        let mut out = Vec::with_capacity(body.len() + insert.len());
        out.extend_from_slice(&body[..at]);
        out.extend_from_slice(insert.as_bytes());
        out.extend_from_slice(&body[end..]);
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CT: &str = "multipart/form-data; boundary=BOUND";
    const UPLOAD: &[u8] = b"--BOUND\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ngpgpu/whisper\r\n--BOUND\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\nContent-Type: audio/wav\r\n\r\nRIFF\x00\xff\r\n--BOUND--\r\n";

    fn one(form: &Form, body: &[u8], field: &str) -> Option<String> {
        match form.field(body, field) {
            Field::One(v) => Some(v),
            _ => None,
        }
    }

    #[test]
    fn reads_and_rewrites_a_transcription_upload() {
        let form = parse(UPLOAD, CT).unwrap();
        assert_eq!(one(&form, UPLOAD, "model").as_deref(), Some("gpgpu/whisper"));
        let out = form.set(UPLOAD, "model", "whisper").unwrap();
        assert!(String::from_utf8_lossy(&out).contains("\r\n\r\nwhisper\r\n--BOUND"));
        assert!(out.windows(6).any(|w| w == b"RIFF\x00\xff"), "binary part survives");
        let again = parse(&out, CT).unwrap();
        assert_eq!(one(&again, &out, "model").as_deref(), Some("whisper"));
    }

    #[test]
    fn inserts_a_missing_field_with_a_quoted_boundary() {
        let body = b"--x y\r\nContent-Disposition: form-data; name=\"file\"\r\n\r\ndata\r\n--x y--\r\n";
        let ct = "multipart/form-data; boundary=\"x y\"";
        let form = parse(body, ct).unwrap();
        assert!(matches!(form.field(body, "model"), Field::Absent));
        let out = form.set(body, "model", "m").unwrap();
        assert!(out.starts_with(b"--x y\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nm\r\n"));
        assert!(out.ends_with(body));
        let again = parse(&out, ct).unwrap();
        assert_eq!(one(&again, &out, "model").as_deref(), Some("m"));
    }

    #[test]
    fn filename_is_not_a_name_and_quoted_semicolons_do_not_split() {
        let body = b"--B\r\nContent-Disposition: form-data; name=\"f\"; filename=\"model\"\r\n\r\na\r\n--B\r\nContent-Disposition: form-data; name=\"g\"; filename=\"x;name=model\"\r\n\r\nb\r\n--B--\r\n";
        let form = parse(body, "multipart/form-data; boundary=B").unwrap();
        assert!(matches!(form.field(body, "model"), Field::Absent));
    }

    #[test]
    fn name_star_and_lf_line_endings() {
        let body = b"--B\nContent-Disposition: form-data; name*=utf-8''mod%65l\n\nv\n--B--\n";
        let form = parse(body, "multipart/form-data; boundary=B").unwrap();
        assert_eq!(one(&form, body, "model").as_deref(), Some("v"));
    }

    #[test]
    fn unframed_bodies_do_not_parse() {
        assert!(parse(b"no delimiter here", CT).is_none());
        assert!(parse(b"--BOUND\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nm", CT).is_none());
        assert!(parse(UPLOAD, "multipart/form-data").is_none(), "no boundary");
        assert!(parse(UPLOAD, "application/json; boundary=BOUND").is_none());
    }
}
