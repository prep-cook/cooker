//! What Go sent and returned against what Rust did.

use super::compare::Failure;
use super::upstream::Seen;
use super::*;
use crate::exec::ExecResponse;
use std::collections::HashSet;

type Headers = BTreeMap<String, Vec<String>>;
/// Rust's headers, Go's headers, Rust's body, Go's body.
pub(super) type Sent = (Headers, Headers, String, String);

/// Go's result, or the refusal Rust owes for a count no tokenizer can give.
pub(super) fn go_outcome(
    record: &Value,
    kind: &str,
    offline: bool,
    result: &Result<ExecResponse, ExecError>,
) -> Outcome {
    let recorded = &record["result"];
    let go = if kind == "execute_stream" && recorded["error"].is_null() {
        let chunks = record["exchanges"]["chunks"].as_array().cloned().unwrap_or_default();
        let payload: Vec<u8> = chunks.iter().flat_map(|c| bytes(&c["payload"])).collect();
        Outcome {
            payload: text(&payload),
            error: chunks.iter().find_map(|c| go_error(&c["error"])),
        }
    } else {
        Outcome {
            payload: text(&bytes(&recorded["payload"])),
            error: go_error(&recorded["error"]),
        }
    };
    // No local tokenizer (owner decision): a count Go answered (or whose input its local counter
    // rejected) without an upstream request may be the refusal of `pipeline::local_count_refused`.
    let refused = matches!(result, Err(error) if crate::pipeline::refused_local_count(error));
    if kind == "count_tokens" && offline && refused {
        Outcome {
            payload: String::new(),
            error: Some(rust_error(&crate::pipeline::local_count_refused(), None)),
        }
    } else {
        go
    }
}

/// Rust's result, its stream read to the end.
pub(super) async fn rust_outcome(
    result: Result<ExecResponse, ExecError>,
    go_error: Option<&Failure>,
    chat: bool,
) -> Outcome {
    match result {
        Err(error) => Outcome {
            payload: String::new(),
            error: Some(rust_error(&error, go_error)),
        },
        Ok(response) => match response.body {
            ResponseBody::Buffered(body) => Outcome {
                payload: text(&body),
                error: None,
            },
            ResponseBody::Stream(mut events) => {
                let (mut payload, mut error) = (Vec::new(), None);
                while let Some(event) = events.next().await {
                    match event {
                        Ok(chunk) => payload.extend_from_slice(&chunk),
                        Err(e) => {
                            error = Some(rust_error(&e, go_error));
                            break;
                        }
                    }
                }
                let payload = text(&payload);
                Outcome {
                    payload: if chat { unframe_chat(&payload) } else { payload },
                    error,
                }
            }
        },
    }
}

/// Each exchange as both sides sent it: headers Go's executor set (the transport adds
/// Host, Content-Length, Accept-Encoding and its default User-Agent), then the body.
pub(super) fn sent_exchanges(
    test: &str,
    record: &Value,
    api_key_identity: bool,
    seen: &[Seen],
    exchanges: &[Value],
    diffs: &mut Vec<String>,
) -> Vec<Sent> {
    // The default User-Agent names the build: CLIProxyAPI/dev in Go's test binary.
    let version = regex::Regex::new(r"^CLIProxyAPI/\S+").unwrap();
    let mut sent: Vec<Sent> = Vec::new();
    for (i, (rust, go)) in seen.iter().zip(exchanges).enumerate() {
        line_diff(i, rust, go, diffs);
        let (got, want) = compared_headers(rust, go, &version, api_key_identity);
        let (rust_body, go_body) = compared_bodies(test, record, i, rust, go, diffs);
        sent.push((got, want, rust_body, go_body));
    }
    sent
}

/// The method and target of one exchange.
fn line_diff(i: usize, rust: &Seen, go: &Value, diffs: &mut Vec<String>) {
    let url = url::Url::parse(go["url"].as_str().unwrap_or_default()).unwrap();
    let go_target = match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_owned(),
    };
    if rust.method != go["method"].as_str().unwrap_or_default() || rust.target != go_target {
        diffs.push(format!(
            "exchange {i}: {} {} vs go {} {go_target}",
            rust.method, rust.target, go["method"]
        ));
    }
}

fn compared_headers(rust: &Seen, go: &Value, version: &regex::Regex, api_key_identity: bool) -> (Headers, Headers) {
    let transport = ["host", "content-length", "accept-encoding", "user-agent", "connection"];
    let value = |v: &str| version.replace(v, "CLIProxyAPI/<version>").into_owned();
    let mut want = Headers::new();
    for (k, v) in header_pairs(&go["headers"]) {
        want.entry(k.go_lower()).or_default().push(value(&v));
    }
    if api_key_identity {
        want.insert("user-agent".into(), vec!["cooker".into()]);
    }
    let mut got = Headers::new();
    for (k, v) in &rust.headers {
        let k = k.go_lower();
        if want.contains_key(&k) || !transport.contains(&k.as_str()) {
            got.entry(k).or_default().push(value(v));
        }
    }
    // Random per request in both implementations.
    let random = "x-client-request-id";
    if want.contains_key(random) && got.contains_key(random) {
        want.remove(random);
        got.remove(random);
    }
    (got, want)
}

/// Both bodies of one exchange, without the differences cooker intends.
fn compared_bodies(
    test: &str,
    record: &Value,
    i: usize,
    rust: &Seen,
    go: &Value,
    diffs: &mut Vec<String>,
) -> (String, String) {
    let source = format(record["options"]["source_format"].as_str().unwrap_or_default());
    let payload = bytes(&record["request"]["payload"]);
    let mut go_body = without_guessed_max_tokens(source, &payload, &text(&bytes(&go["body"])));
    if RELOCATES_API_KEY_SYSTEM.contains(&test) {
        go_body = super::super::tests::with_relocated_system(&go_body);
    }
    // The identity breakpoint must last as long as the probe's explicit hour.
    if test == "TestClaudeExecutor_ProbeStripsCaller1hTTLAndBetas" {
        go_body = crate::rawjson::set_str(&go_body, "system.1.cache_control.ttl", "1h");
        go_body = crate::rawjson::set_str(&go_body, "messages.0.content.1.cache_control.ttl", "1h");
    }
    let mut rust_body = text(&rust.body);
    let ruled = record["config"]
        .as_str()
        .is_some_and(|c| c.contains("max_tokens: 16384"));
    if PAYLOAD_DEFAULT_MAX_TOKENS.contains(&test) && ruled && guesses_max_tokens(source, &payload) {
        let mut body = rust_body.into_bytes();
        if crate::json::get(&body, "max_tokens").int() != 16384 {
            diffs.push(format!(
                "exchange {i}: the payload default rule's max_tokens is missing"
            ));
        }
        crate::json::delete(&mut body, "max_tokens");
        rust_body = String::from_utf8(body).expect("a sent body is UTF-8");
    }
    (rust_body, go_body)
}

/// Identifiers to keep verbatim: the recorded inputs (config, credential, request,
/// upstream replies) and whatever both implementations produced.
fn kept_ids(record: &Value, exchanges: &[Value], sent: &[Sent], rust: &Outcome, go: &Outcome) -> HashSet<String> {
    let mut inputs = record.clone();
    if let Some(object) = inputs.as_object_mut() {
        object.remove("result");
        object.remove("exchanges");
    }
    let replies: Vec<String> = exchanges
        .iter()
        .flat_map(|e| [e["response_headers"].to_string(), text(&bytes(&e["response_body"]))])
        .collect();
    let outputs = |outcome: &Outcome, side: fn(&Sent) -> (&Headers, &String)| {
        let mut texts = vec![outcome.payload.clone()];
        texts.extend(outcome.error.iter().map(|e| e.message.clone()));
        for exchange in sent {
            let (headers, body) = side(exchange);
            texts.extend(headers.values().flatten().cloned());
            texts.push(body.clone());
        }
        ids(texts.iter().map(String::as_str))
    };
    let rust_ids = outputs(rust, |(got, _, body, _)| (got, body));
    let go_ids = outputs(go, |(_, want, _, body)| (want, body));
    let input_text = inputs.to_string();
    let mut keep = ids(std::iter::once(input_text.as_str()).chain(replies.iter().map(String::as_str)));
    keep.extend(rust_ids.intersection(&go_ids).cloned());
    keep
}

/// Compares the results, then each exchange's headers and body, with identifiers masked in
/// order of appearance.
pub(super) fn compare_masked(
    test: &str,
    record: &Value,
    exchanges: &[Value],
    sent: &[Sent],
    (rust, go): (Outcome, Outcome),
    diffs: &mut Vec<String>,
) {
    let keep = kept_ids(record, exchanges, sent, &rust, &go);
    let (mut rust_mask, mut go_mask) = (Masker::new(&keep), Masker::new(&keep));
    let (rust, go) = (rust.masked(&mut rust_mask), go.masked(&mut go_mask));
    if rust != go {
        diffs.push(format!("result:\n   rust: {rust:?}\n     go: {go:?}"));
    }
    for (i, (got, want, rust_body, go_body)) in sent.iter().enumerate() {
        header_diff(i, (got, &mut rust_mask), (want, &mut go_mask), diffs);
        let (rust_body, go_body) = (rust_mask.apply(rust_body), go_mask.apply(go_body));
        body_diff(test, i, &rust_body, &go_body, diffs);
    }
}

fn header_diff(
    i: usize,
    (got, rust_mask): (&Headers, &mut Masker<'_>),
    (want, go_mask): (&Headers, &mut Masker<'_>),
    diffs: &mut Vec<String>,
) {
    let mask = |headers: &Headers, masker: &mut Masker<'_>| -> Headers {
        headers
            .iter()
            .map(|(k, vs)| (k.clone(), vs.iter().map(|v| masker.apply(v)).collect()))
            .collect()
    };
    let (got, want) = (mask(got, rust_mask), mask(want, go_mask));
    if got != want {
        let only_rust: Vec<_> = got.iter().filter(|(k, v)| want.get(*k) != Some(v)).collect();
        let only_go: Vec<_> = want.iter().filter(|(k, v)| got.get(*k) != Some(v)).collect();
        diffs.push(
            format!("exchange {i} headers:\n   rust: {only_rust:?}\n     go: {only_go:?}").replace("sk-ant-", "<sk>-"),
        );
    }
}

fn body_diff(test: &str, i: usize, rust_body: &str, go_body: &str, diffs: &mut Vec<String>) {
    let as_json = |b: &str| serde_json::from_str::<Value>(b).ok();
    let same = rust_body == go_body
        || (GO_MAP_ORDER.contains(&test) && as_json(rust_body).is_some() && as_json(rust_body) == as_json(go_body));
    if !same {
        diffs.push(format!("exchange {i} body:\n   rust: {rust_body}\n     go: {go_body}"));
    }
}
