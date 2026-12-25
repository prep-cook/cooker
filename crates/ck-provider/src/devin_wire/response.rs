//! Parsing response frames and trailers.

use super::*;

/// `DevinToolCallDelta`: one streamed tool-call chunk (response field 6).
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ToolCallDelta {
    pub id: Vec<u8>,
    pub name: Vec<u8>,
    pub arguments: Vec<u8>,
    pub invalid_json: Vec<u8>,
    pub invalid_json_error: Vec<u8>,
    pub is_custom: bool,
}

/// `DevinUsage` (response field 7).
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Usage {
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub cached_tokens: i64,
    pub cache_write_tokens: i64,
    pub status_code: u64,
    pub request_id: Vec<u8>,
    pub model_name: Vec<u8>,
    pub headers: BTreeMap<Vec<u8>, Vec<u8>>,
}

/// `DevinFrameResult`.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Frame {
    pub output_id: Vec<u8>,
    pub timestamp: u64,
    pub content: Vec<u8>,
    pub delta_tokens: u64,
    pub stop_reason: u64,
    pub tool_calls: Vec<ToolCallDelta>,
    pub thinking: Vec<u8>,
    pub signature: Vec<u8>,
    pub signature_type: Vec<u8>,
    pub latency: f64,
    pub message_id: Vec<u8>,
    pub usage: Option<Usage>,
    pub dimension_groups: Vec<Vec<u8>>,
    pub unknown_fields: Vec<i64>,
}

/// `ParseDevinFrame`. On error the partly filled result is returned with it (Go's
/// callers skip the frame).
pub(crate) fn parse_frame(payload: &[u8]) -> (Frame, Option<String>) {
    let mut res = Frame::default();
    let error = parse_frame_into(payload, &mut res).err();
    (res, error)
}

fn parse_frame_into(payload: &[u8], res: &mut Frame) -> Result<(), String> {
    let mut pos = 0;
    let at = |what: &str, pos: usize, e: pb::Error| format!("consume {what} error at offset {pos}: {e}");
    let mut text: Vec<u8> = Vec::new();
    let mut thinking: Vec<u8> = Vec::new();
    let finish = |res: &mut Frame, text: Vec<u8>, thinking: Vec<u8>| {
        res.content = text;
        res.thinking = thinking;
    };
    while pos < payload.len() {
        let (num, wire, n) = match pb::consume_tag(&payload[pos..]) {
            Ok(t) => t,
            Err(e) => {
                finish(res, text, thinking);
                return Err(at("tag", pos, e));
            }
        };
        pos += n;
        match wire {
            pb::VARINT => {
                let (v, n) = match pb::consume_varint(&payload[pos..]) {
                    Ok(v) => v,
                    Err(e) => {
                        finish(res, text, thinking);
                        return Err(at("varint", pos, e));
                    }
                };
                pos += n;
                match num {
                    2 => res.timestamp = v,
                    4 => res.delta_tokens = v,
                    5 => res.stop_reason = v,
                    _ => {}
                }
            }
            pb::FIXED64 => {
                let (v, n) = match pb::consume_fixed64(&payload[pos..]) {
                    Ok(v) => v,
                    Err(e) => {
                        finish(res, text, thinking);
                        return Err(at("fixed64", pos, e));
                    }
                };
                pos += n;
                if num == 12 {
                    res.latency = f64::from_bits(v);
                }
            }
            pb::FIXED32 => match pb::consume_fixed32(&payload[pos..]) {
                Ok((_, n)) => pos += n,
                Err(e) => {
                    finish(res, text, thinking);
                    return Err(at("fixed32", pos, e));
                }
            },
            pb::BYTES => {
                let (val, n) = match pb::consume_bytes(&payload[pos..]) {
                    Ok(v) => v,
                    Err(e) => {
                        finish(res, text, thinking);
                        return Err(at("bytes", pos, e));
                    }
                };
                pos += n;
                match num {
                    1 => res.output_id = val.to_vec(),
                    2 => res.timestamp = parse_timestamp(val),
                    3 => text.extend_from_slice(val),
                    6 => {
                        if let Ok(tc) = parse_tool_call_delta(val) {
                            res.tool_calls.push(tc);
                        }
                    }
                    7 => res.usage = Some(parse_usage(val)),
                    9 => thinking.extend_from_slice(val),
                    10 => res.signature.extend_from_slice(val),
                    17 => res.message_id = val.to_vec(),
                    21 => res.signature_type = val.to_vec(),
                    28 => res.dimension_groups.push(val.to_vec()),
                    _ => res.unknown_fields.push(num),
                }
            }
            _ => {
                finish(res, text, thinking);
                return Err(format!("unsupported wire type {wire} at offset {pos}"));
            }
        }
    }
    finish(res, text, thinking);
    Ok(())
}

fn parse_tool_call_delta(data: &[u8]) -> Result<ToolCallDelta, pb::Error> {
    let mut tc = ToolCallDelta::default();
    let mut pos = 0;
    while pos < data.len() {
        let (num, wire, n) = pb::consume_tag(&data[pos..])?;
        pos += n;
        match wire {
            pb::VARINT => {
                let (v, n) = pb::consume_varint(&data[pos..])?;
                pos += n;
                if num == 6 {
                    tc.is_custom = v != 0;
                }
            }
            pb::BYTES => {
                let (val, n) = pb::consume_bytes(&data[pos..])?;
                pos += n;
                let val = val.to_vec();
                match num {
                    1 => tc.id = val,
                    2 => tc.name = val,
                    3 => tc.arguments = val,
                    4 => tc.invalid_json = val,
                    5 => tc.invalid_json_error = val,
                    _ => {}
                }
            }
            _ => pos += pb::consume_field_value(num, wire, &data[pos..])?,
        }
    }
    Ok(tc)
}

/// `parseDevinTimestamp`: subfield 1 (seconds) of a Timestamp message.
fn parse_timestamp(data: &[u8]) -> u64 {
    let mut pos = 0;
    let mut secs = 0;
    while pos < data.len() {
        let Ok((num, wire, n)) = pb::consume_tag(&data[pos..]) else {
            break;
        };
        pos += n;
        if wire != pb::VARINT {
            break;
        }
        let Ok((v, n)) = pb::consume_varint(&data[pos..]) else {
            break;
        };
        pos += n;
        if num == 1 {
            secs = v;
        }
    }
    secs
}

/// `parseDevinHeaderField`: a (name, value) submessage; empty on a parse error.
fn parse_header_field(data: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let (mut key, mut val) = (Vec::new(), Vec::new());
    let mut pos = 0;
    while pos < data.len() {
        let Ok((num, wire, n)) = pb::consume_tag(&data[pos..]) else {
            break;
        };
        pos += n;
        if wire == pb::BYTES {
            let Ok((b, n)) = pb::consume_bytes(&data[pos..]) else {
                return (key, val);
            };
            pos += n;
            match num {
                1 => key = b.to_vec(),
                2 => val = b.to_vec(),
                _ => {}
            }
        } else {
            let Ok(n) = pb::consume_field_value(num, wire, &data[pos..]) else {
                return (key, val);
            };
            pos += n;
        }
    }
    (key, val)
}

fn printable_ascii(b: &[u8]) -> bool {
    b.iter().all(|c| (32..=126).contains(c))
}

/// `parseDevinUsageField`.
fn parse_usage(data: &[u8]) -> Usage {
    let mut u = Usage::default();
    let mut pos = 0;
    while pos < data.len() {
        let Ok((num, wire, n)) = pb::consume_tag(&data[pos..]) else {
            break;
        };
        pos += n;
        match wire {
            pb::VARINT => {
                let Ok((v, n)) = pb::consume_varint(&data[pos..]) else {
                    return u;
                };
                pos += n;
                match num {
                    2 => u.prompt_tokens = u.prompt_tokens.wrapping_add(v as i64),
                    3 => u.completion_tokens = v as i64,
                    4 => u.cache_write_tokens = u.cache_write_tokens.wrapping_add(v as i64),
                    5 => u.cached_tokens = v as i64,
                    6 => u.status_code = v,
                    _ => {}
                }
            }
            pb::BYTES => {
                let Ok((val, n)) = pb::consume_bytes(&data[pos..]) else {
                    return u;
                };
                pos += n;
                match num {
                    8 => {
                        let (k, v) = parse_header_field(val);
                        if !k.is_empty() {
                            let is_request_id =
                                k.eq_ignore_ascii_case(b"x-request-id") || k.eq_ignore_ascii_case(b"request-id");
                            if is_request_id && !v.is_empty() {
                                u.request_id.clone_from(&v);
                            }
                            u.headers.insert(k, v);
                        } else if !val.is_empty() && printable_ascii(val) && u.request_id.is_empty() {
                            u.request_id = val.to_vec();
                        }
                    }
                    9 => u.model_name = val.to_vec(),
                    _ => {}
                }
            }
            pb::FIXED64 => match pb::consume_fixed64(&data[pos..]) {
                Ok((_, n)) => pos += n,
                Err(_) => return u,
            },
            pb::FIXED32 => match pb::consume_fixed32(&data[pos..]) {
                Ok((_, n)) => pos += n,
                Err(_) => return u,
            },
            _ => match pb::consume_field_value(num, wire, &data[pos..]) {
                Ok(n) => pos += n,
                Err(_) => return u,
            },
        }
    }
    u
}

/// Go's `int64(float32)` on amd64: truncation, and the integer indefinite value for
/// NaN and out-of-range values.
fn go_int64(v: f32) -> i64 {
    let v = f64::from(v);
    if v.is_nan() || v >= 9_223_372_036_854_775_808.0 || v < -9_223_372_036_854_775_808.0 {
        return i64::MIN;
    }
    v as i64
}

/// Iterates the length-delimited fields of `data` (non-bytes fields skipped); stops at
/// the first parse error.
fn bytes_fields<'a>(data: &'a [u8], mut f: impl FnMut(i64, &'a [u8])) {
    let mut pos = 0;
    while pos < data.len() {
        let Ok((num, wire, n)) = pb::consume_tag(&data[pos..]) else {
            return;
        };
        pos += n;
        if wire != pb::BYTES {
            let Ok(n) = pb::consume_field_value(num, wire, &data[pos..]) else {
                return;
            };
            pos += n;
            continue;
        }
        let Ok((b, n)) = pb::consume_bytes(&data[pos..]) else {
            return;
        };
        pos += n;
        f(num, b);
    }
}

/// `ParseDevinResponseDimensionGroups`: the "Token Usage" group's input, output and
/// cached-input counts.
pub(crate) fn parse_dimension_groups(groups: &[Vec<u8>]) -> Option<(i64, i64, i64)> {
    let (mut prompt, mut completion, mut cached, mut found) = (0, 0, 0, false);
    for group in groups {
        if group.is_empty() {
            continue;
        }
        let mut g: &[u8] = group;
        if let Ok((28, pb::BYTES, n)) = pb::consume_tag(g)
            && let Ok((inner, _)) = pb::consume_bytes(&g[n..])
        {
            g = inner;
        }
        let mut title: &[u8] = b"";
        let mut metrics: Vec<(Vec<u8>, f32)> = Vec::new();
        bytes_fields(g, |num, b| match num {
            1 => title = b,
            2 => {
                let (mut key, mut value) = (Vec::new(), 0f32);
                bytes_fields(b, |num, mb| match num {
                    5 => key = mb.to_vec(),
                    4 => {
                        let mut pos = 0;
                        while pos < mb.len() {
                            let Ok((dnum, dwire, n)) = pb::consume_tag(&mb[pos..]) else {
                                break;
                            };
                            pos += n;
                            if dwire == pb::FIXED32 {
                                let Ok((v, n)) = pb::consume_fixed32(&mb[pos..]) else {
                                    break;
                                };
                                pos += n;
                                if dnum == 2 {
                                    value = f32::from_bits(v);
                                }
                            } else {
                                let Ok(n) = pb::consume_field_value(dnum, dwire, &mb[pos..]) else {
                                    break;
                                };
                                pos += n;
                            }
                        }
                    }
                    _ => {}
                });
                if !key.is_empty() {
                    metrics.push((key, value));
                }
            }
            _ => {}
        });
        if String::from_utf8_lossy(title).go_eq_fold("Token Usage") {
            for (key, value) in &metrics {
                match key.as_slice() {
                    b"input_tokens" => {
                        prompt = go_int64(*value);
                        found = true;
                    }
                    b"output_tokens" => {
                        completion = go_int64(*value);
                        found = true;
                    }
                    b"cached_input_tokens" => {
                        cached = go_int64(*value);
                        found = true;
                    }
                    _ => {}
                }
            }
            if found {
                return Some((prompt, completion, cached));
            }
        }
    }
    found.then_some((prompt, completion, cached))
}

/// A JSON string token as Go's `encoding/json` decodes it (a lone surrogate or an
/// invalid UTF-8 byte becomes U+FFFD; a `\u` pair is joined only when valid).
fn go_json_string(value: &crate::json::Res<'_>) -> String {
    crate::json::go_unquote(value.raw()).unwrap_or_default()
}

/// `json.Unmarshal` of an EOS trailer into Go's `{Error *struct{Code, Message string}}`:
/// field names match case-insensitively (Go's fold), duplicates decode in order into the
/// same struct, and any type mismatch makes the whole decode an error (`None`).
fn decode_trailer(payload: &[u8]) -> Option<(String, String)> {
    use crate::json::{self as gj, Kind};
    if !gj::std_valid(payload) {
        return None;
    }
    let root = gj::parse(payload);
    if root.kind == Kind::Null {
        return None;
    }
    if !root.is_object() {
        return None;
    }
    let mut type_error = false;
    let mut error: Option<(String, String)> = None;
    root.each(|key, value| {
        if !key.str().go_eq_fold("error") {
            return true;
        }
        match value.kind {
            Kind::Null => error = None,
            Kind::Json if value.is_object() => {
                let fields = error.get_or_insert_with(Default::default);
                value.each(|k, v| {
                    let target = if k.str().go_eq_fold("code") {
                        &mut fields.0
                    } else if k.str().go_eq_fold("message") {
                        &mut fields.1
                    } else {
                        return true;
                    };
                    match v.kind {
                        Kind::String => *target = go_json_string(&v),
                        Kind::Null => {}
                        _ => type_error = true,
                    }
                    true
                });
            }
            _ => type_error = true,
        }
        true
    });
    if type_error {
        return None;
    }
    error
}

/// `ParseDevinTrailerError`: the HTTP status and message of an EOS trailer error;
/// `None` for a clean end.
pub(crate) fn parse_trailer_error(payload: &[u8]) -> Option<(u16, String)> {
    let trimmed = crate::gostr::trim_space(payload);
    if trimmed.is_empty() || trimmed == b"{}" {
        return None;
    }
    let (code, message) = decode_trailer(trimmed)?;
    let code_lower = code.go_lower();
    let msg = message.go_lower();
    let status = match code_lower.as_str() {
        "invalid_argument" if msg.contains("internal error") => 502,
        "invalid_argument" => 400,
        "internal" => 502,
        "unauthenticated" => 401,
        "permission_denied" if msg.contains("high demand") => 429,
        "permission_denied" => 403,
        "resource_exhausted" => 429,
        "unavailable" => 503,
        "canceled" => 499,
        "deadline_exceeded" => 504,
        "failed_precondition"
            if ["quota", "credit", "acu", "exhausted", "limit"]
                .iter()
                .any(|w| msg.contains(w)) =>
        {
            429
        }
        "failed_precondition" => 400,
        _ => 502,
    };
    Some((status, format!("devin upstream error ({code}): {message}")))
}

/// Go `utf8.FullRune`.
fn full_rune(p: &[u8]) -> bool {
    let Some(&first) = p.first() else {
        return false;
    };
    let (size, lo, hi) = match first {
        0x00..=0x7F | 0x80..=0xC1 | 0xF5..=0xFF => return true,
        0xC2..=0xDF => (2, 0x80, 0xBF),
        0xE0 => (3, 0xA0, 0xBF),
        0xE1..=0xEC | 0xEE..=0xEF => (3, 0x80, 0xBF),
        0xED => (3, 0x80, 0x9F),
        0xF0 => (4, 0x90, 0xBF),
        0xF1..=0xF3 => (4, 0x80, 0xBF),
        0xF4 => (4, 0x80, 0x8F),
    };
    if p.len() >= size {
        return true;
    }
    if p.len() > 1 && (p[1] < lo || hi < p[1]) {
        return true;
    }
    p.len() > 2 && !(0x80..=0xBF).contains(&p[2])
}

/// `UTF8SplitBuffer`: holds back an incomplete trailing UTF-8 sequence; complete invalid
/// bytes pass through.
#[derive(Default)]
pub(crate) struct Utf8Split {
    remainder: Vec<u8>,
}

impl Utf8Split {
    pub(crate) fn feed(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut combined = std::mem::take(&mut self.remainder);
        combined.extend_from_slice(chunk);
        let mut valid = 0;
        while valid < combined.len() {
            match crate::json::decode_rune(&combined[valid..]) {
                (None, 1) => {
                    let tail = &combined[valid..];
                    if tail.len() < 4 && !full_rune(tail) {
                        break;
                    }
                    valid += 1;
                }
                (_, size) => valid += size.max(1),
            }
        }
        self.remainder = combined.split_off(valid);
        combined
    }
}
