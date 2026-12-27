//! The recorded Interactions responses (`non_stream` bodies, `stream` events) of the I-class
//! goldens through the Interactions response ingress and the client's egress, compared with
//! Go's client output by meaning: each side reduces to the text, reasoning, calls, signatures,
//! finish and usage it carries (`summary`), with generated ids and times masked.

#[path = "response/summary.rs"]
mod summary;

use self::summary::summary;
use super::{FILES, diff, lease_bytes};
use ck_provider::codec::event::{Direction, Identity, LocalId};
use ck_provider::codec::interactions::response::Ingress;
use ck_provider::codec::{BodyMode, Operation, ResponseEgress, ResponseIngress};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::task::Poll;

const LIMIT: u64 = 1 << 22;

fn identity() -> Identity {
    Identity {
        request_id: LocalId::new("request").unwrap(),
        stream_id: LocalId::new("stream").unwrap(),
        attempt: 1,
        direction: Direction::Response,
    }
}

/// The response fixtures of `path`, with their client.
fn fixtures(path: &str) -> Vec<(&'static str, String, Value)> {
    let mut out = vec![];
    for &(client, raw) in FILES {
        let all: Value = serde_json::from_str(raw).unwrap();
        for (n, f) in all["fixtures"].as_array().unwrap().iter().enumerate() {
            if f["path"] == path {
                out.push((
                    client,
                    format!("{client}:{}:{n}", f["name"].as_str().unwrap()),
                    f.clone(),
                ));
            }
        }
    }
    out
}

/// The cases of `path`, with whether each runs as a stream.
fn cases(path: &str) -> Vec<(&'static str, String, Value, bool)> {
    fixtures(path)
        .into_iter()
        .map(|(c, id, f)| (c, id, f, path == "stream"))
        .collect()
}

/// The SSE bytes of a recorded stream: each recorded line or frame is one event. Go also read
/// a bare JSON line as an event payload; such a line becomes `data:` here.
fn sse_bytes(lines: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    for line in lines {
        let line = line.as_str().unwrap_or("");
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('{') {
            out.extend_from_slice(b"data: ");
        }
        out.extend_from_slice(trimmed.as_bytes());
        out.extend_from_slice(b"\n\n");
    }
    out
}

/// What our side gave for one fixture.
enum Ours {
    /// The ingress refused the upstream response.
    Refused(String),
    /// The client body or events, as JSON values.
    Output(Vec<Value>),
}

/// The upstream response through the Interactions ingress and the client egress.
fn run(client: &str, stream: bool, input: &[u8]) -> Ours {
    let streams = super::Streams::new();
    let mut writer = streams.request();
    let mode = if stream {
        BodyMode::Streaming
    } else {
        BodyMode::Buffered
    };
    let mut reader = streams.reader(writer.id());
    let mut ingress = Ingress::new(&mut writer, identity(), Operation::Generate, mode, LIMIT).unwrap();
    let result = ingress
        .advance(&mut writer, input)
        .and_then(|()| ingress.finish(&mut writer));
    let refused = result.err().map(|e| e.to_string());
    let mut out = Vec::new();
    macro_rules! drain {
        ($egress:expr) => {{
            let mut egress = $egress;
            let mut failed = None;
            while let Poll::Ready(Some(ck_stream::Read::Record(lease))) = reader.try_next() {
                if let Err(e) = egress.advance(&mut writer, lease, |part| {
                    out.extend_from_slice(&lease_bytes(&part));
                    Ok(())
                }) {
                    failed = Some(format!("egress: {e}"));
                    break;
                }
            }
            if failed.is_none()
                && let Err(e) = egress.finish()
            {
                failed = Some(format!("egress finish: {e}"));
            }
            failed
        }};
    }
    let failed = match client {
        "openai" => drain!(
            ck_translate::chat::egress::Egress::new(&mut writer, identity(), Operation::Generate, mode, true, |_| {})
                .unwrap()
        ),
        "claude" => drain!(
            ck_translate::anthropic::egress::Egress::new(&mut writer, identity(), Operation::Generate, mode, |_| {})
                .unwrap()
        ),
        "gemini" => drain!(
            ck_translate::gemini::egress::Egress::new(&mut writer, identity(), Operation::Generate, mode, |_| {})
                .unwrap()
        ),
        other => panic!("no client {other}"),
    };
    if let Some(e) = refused {
        return Ours::Refused(e);
    }
    if let Some(e) = failed {
        return Ours::Refused(e);
    }
    Ours::Output(values(&out))
}

/// JSON values in client output: a whole body, or the `data:` payloads of SSE frames.
fn values(raw: &[u8]) -> Vec<Value> {
    let text = String::from_utf8_lossy(raw);
    if let Ok(v) = serde_json::from_str::<Value>(text.trim()) {
        return vec![v];
    }
    let mut out = vec![];
    for line in text.lines() {
        if let Some(data) = line.strip_prefix("data:")
            && let Ok(v) = serde_json::from_str::<Value>(data.trim())
        {
            out.push(v);
        }
    }
    out
}

/// Go's recorded client output for a fixture, as JSON values.
fn go_values(fixture: &Value) -> Vec<Value> {
    let mut out = vec![];
    for group in fixture["outputs"].as_array().into_iter().flatten() {
        for item in group.as_array().into_iter().flatten() {
            out.extend(values(item.as_str().unwrap_or("").as_bytes()));
        }
    }
    out
}

thread_local! {
    /// The upstream input of the fixture being summarized: an id it names is the upstream's,
    /// any other id is generated (Go's clock-based fallbacks, our stream-derived ones).
    static INPUT: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// Every I-class response fixture through the Interactions ingress and the client egress,
/// classified; the summary and the differing cases go to `$CK_REPORT_RESPONSE` when set.
#[test]
fn response_goldens_through_the_interactions_ingress() {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut report = String::new();
    let mut differing = vec![];
    for path in ["non_stream", "stream"] {
        for (client, id, f, stream) in cases(path) {
            let input = if stream {
                sse_bytes(f["lines"].as_array().map(Vec::as_slice).unwrap_or(&[]))
            } else {
                f["input"].as_str().unwrap_or("").as_bytes().to_vec()
            };
            INPUT.with(|i| *i.borrow_mut() = String::from_utf8_lossy(&input).into_owned());
            let go = go_values(&f);
            let class = match run(client, stream, &input) {
                Ours::Refused(e) if go.is_empty() => {
                    let _ = e;
                    "both_empty".to_owned()
                }
                Ours::Refused(e) => {
                    differing.push(id.clone());
                    report.push_str(&format!(
                        "REFUSED {path} {id}: {e}\n  IN {}\n",
                        String::from_utf8_lossy(&input)
                    ));
                    "refused".to_owned()
                }
                Ours::Output(ours) => {
                    let (mut a, b) = (summary(client, &ours), summary(client, &go));
                    // Go showed the request's model when the interaction named none; the codec
                    // shows the upstream's model only (the client egress knows no request model).
                    if a.get("model") == Some(&json!("")) && b.get("model") == Some(&f["model"]) {
                        a["model"] = f["model"].clone();
                    }
                    let mut paths = vec![];
                    diff(&a, &b, "", &mut paths);
                    if paths.is_empty() {
                        "equal".to_owned()
                    } else {
                        differing.push(id.clone());
                        report.push_str(&format!(
                            "DIFF {path} {id}\n  {}\n  OURS {a}\n  GO   {b}\n  IN {}\n",
                            paths.join("\n  "),
                            String::from_utf8_lossy(&input)
                        ));
                        "differs".to_owned()
                    }
                }
            };
            *counts.entry(format!("{path} {client} {class}")).or_default() += 1;
        }
    }
    let summary: String = counts.iter().map(|(k, v)| format!("{k}: {v}\n")).collect();
    if let Ok(file) = std::env::var("CK_REPORT_RESPONSE") {
        std::fs::write(file, format!("{summary}\n{report}")).unwrap();
    }
    assert_eq!(summary.trim(), RESPONSE_SUMMARY, "{report}");
    for id in &differing {
        assert!(
            ACCEPTED_RESPONSE_DIFFERENCES
                .iter()
                .any(|(name, _)| id.starts_with(name)),
            "{id}\n{report}"
        );
    }
}

/// Every response class per client; `differs` and `refused` cases are each listed below.
const RESPONSE_SUMMARY: &str = "non_stream claude differs: 2\n\
non_stream claude equal: 36\n\
non_stream claude refused: 12\n\
non_stream gemini differs: 3\n\
non_stream gemini equal: 7\n\
non_stream gemini refused: 2\n\
non_stream openai differs: 2\n\
non_stream openai equal: 20\n\
non_stream openai refused: 8\n\
stream claude differs: 4\n\
stream claude equal: 15\n\
stream claude refused: 3\n\
stream gemini differs: 2\n\
stream gemini equal: 9\n\
stream gemini refused: 1\n\
stream openai differs: 5\n\
stream openai equal: 18\n\
stream openai refused: 2";

/// Reasons the response cases below differ from Go's client output.
const NOT_JSON: &str = "the upstream body is not JSON (some Go unit tests fed SSE lines to the non-stream \
     converter): Go rendered its empty message template; the codec fails the attempt (502)";
const TRUNCATED: &str = "the stream ends without `interaction.completed`/`finish`: Go stopped where the \
     input stopped; the codec fails the attempt as truncated";
const ARGUMENTS: &str = "call arguments that are not JSON (or JSON cut short): Go wrote `{}` or the raw \
     text; the Anthropic and Gemini client egress fail on them, as for every other upstream codec";
const SIGNATURE: &str = "Go put the Gemini thought signature on the Claude `tool_use` block; Anthropic has \
     no carrier for a foreign signature (docs/INTERNAL-STREAM.md §3.7), and the Interactions request \
     side never sent Claude signatures back";
const UNKNOWN_COUNTS: &str = "Go's templates wrote 0 for unreported counts and derived totals from them; the \
     canonical usage keeps an unreported count unknown (docs/INTERNAL-STREAM.md §3.5)";
const INCLUSIVE_OUTPUT: &str = "Interactions counts thought tokens apart from the output; the canonical output \
     includes them, so Chat `completion_tokens` includes reasoning (as OpenAI defines it and as Go's \
     Gemini pair read `candidatesTokenCount`); Go's Chat pair left them out";
const CHAT_TEXT: &str = "Go's Chat pair dropped the message text when the interaction also had calls and \
     read only `arguments`; the codec keeps the text and reads `args` too, as Go's Claude and Gemini \
     pairs did (and counts output inclusively)";
const NO_ID: &str = "the interaction names no id: Go invented `response_<clock>`; the Gemini egress writes \
     no `responseId` it was not given";
const MALFORMED: &str = "malformed event sequences (a `[DONE]` before `finish`, repeated completions, a step \
     started twice, deltas for steps never started, white-space text, an error after the start): the \
     codec keeps one step open at a time, ends at the first completion or failure, and keeps \
     white-space text; Go's three pairs each handled these differently";

/// Response cases whose meaning differs from Go's, with the reason each is accepted.
const ACCEPTED_RESPONSE_DIFFERENCES: &[(&str, &str)] = &[
    (
        "openai:TestConvertInteractionsResponseToOpenAI_ContentFilterFinishReason:literal",
        NOT_JSON,
    ),
    (
        "claude:TestConvertInteractionsResponseToClaude_IncompleteMaxTokens:literal",
        NOT_JSON,
    ),
    (
        "claude:TestConvertInteractionsResponseToClaude_PreservesCacheReadUsage:literal",
        NOT_JSON,
    ),
    ("openai:interactions-up/non-stream/3:", NOT_JSON),
    ("claude:interactions-up/non-stream/3:", NOT_JSON),
    ("gemini:interactions-up/non-stream/3:", NOT_JSON),
    ("openai:interactions-openai/non-stream/4:", NOT_JSON),
    ("claude:interactions-claude/non-stream/3:", NOT_JSON),
    ("openai:interactions-up/non-stream/0:", CHAT_TEXT),
    ("openai:interactions-openai/non-stream/0:", CHAT_TEXT),
    ("claude:interactions-up/non-stream/0:", ARGUMENTS),
    ("gemini:interactions-up/non-stream/0:", ARGUMENTS),
    ("claude:interactions-claude/non-stream/0:", ARGUMENTS),
    ("claude:interactions-claude/blocks:", ARGUMENTS),
    ("claude:interactions-up/basic:", ARGUMENTS),
    ("gemini:interactions-up/basic:", ARGUMENTS),
    ("claude:TestConvertInteractionsResponseToClaudeNonStream:261", SIGNATURE),
    (
        "claude:TestConvertInteractionsResponseToClaudeStreamToolCall:2",
        SIGNATURE,
    ),
    ("gemini:interactions-up/non-stream/1:", UNKNOWN_COUNTS),
    ("gemini:interactions-up/sse-shaped:", UNKNOWN_COUNTS),
    ("gemini:interactions-up/non-stream/2:", NO_ID),
    ("gemini:interactions-up/non-stream/5:", NO_ID),
    (
        "openai:TestConvertInteractionsResponseToOpenAIStreamFinishMetadataUsage:",
        INCLUSIVE_OUTPUT,
    ),
    ("openai:interactions-up/sse-shaped:", INCLUSIVE_OUTPUT),
    (
        "openai:TestConvertInteractionsResponseToOpenAIStream_PreservesEnvironmentID:",
        TRUNCATED,
    ),
    ("claude:interactions-claude/framing:", TRUNCATED),
    ("openai:interactions-up/basic:", MALFORMED),
    ("openai:interactions-openai/tools:", MALFORMED),
    ("gemini:interactions-up/usage-forms:", MALFORMED),
    ("claude:interactions-claude/error:", MALFORMED),
    ("claude:interactions-up/sse-shaped:", MALFORMED),
];

/// The `external_` the request side put before a sandbox tool's name comes off again, however
/// many the client's own name already had; another name keeps its own.
#[test]
fn an_antigravity_call_name_loses_one_external_prefix() {
    let long = "external_".repeat(40) + "read_file";
    for (sent, returned) in [
        (format!("external_{long}"), long.clone()),
        ("external_search".to_owned(), "external_search".to_owned()),
        ("read_file".to_owned(), "read_file".to_owned()),
    ] {
        let body = json!({"id":"int_1","model":"antigravity-preview","status":"completed",
            "steps":[{"type":"function_call","id":"c1","name":sent,"arguments":{}}]});
        let Ours::Output(values) = run("openai", false, &serde_json::to_vec(&body).unwrap()) else {
            panic!("the ingress refused {body}");
        };
        let name = &values[0]["choices"][0]["message"]["tool_calls"][0]["function"]["name"];
        assert_eq!(name, &json!(returned), "{}", values[0]);
    }
}

/// The text of a Chat client's stream for upstream SSE `events`.
fn chat_stream_text(events: &[&str]) -> String {
    let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
    let Ours::Output(values) = run("openai", true, body.as_bytes()) else {
        panic!("the ingress refused {body}");
    };
    values
        .iter()
        .filter_map(|v| v["choices"][0]["delta"]["content"].as_str())
        .collect()
}

const COMPLETED: &str = r#"{"event_type":"interaction.completed","interaction":{"id":"int_1","status":"completed"}}"#;

/// A text delta that is only white space is kept (Go's Chat and Claude pairs kept it), and
/// `content.text` is read as `text` (Go's Gemini pair read both).
#[test]
fn stream_text_keeps_white_space_and_reads_content_text() {
    let space = r#"{"event_type":"step.delta","index":0,"delta":{"type":"text","text":" "}}"#;
    let hi = r#"{"event_type":"step.delta","index":0,"delta":{"type":"text","text":"hi"}}"#;
    assert_eq!(chat_stream_text(&[hi, space, hi, COMPLETED]), "hi hi");
    let nested = r#"{"event_type":"step.delta","index":0,"delta":{"type":"text","content":{"text":"there"}}}"#;
    assert_eq!(chat_stream_text(&[hi, nested, COMPLETED]), "hithere");
}
