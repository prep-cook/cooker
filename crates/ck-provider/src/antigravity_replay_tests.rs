//! Differential tests against `tests/fixtures/antigravity_replay_go.json`: every call
//! Go's own reasoning replay tests (and their randomized differentials) make to the
//! replay entry points, recorded with Go's results.
//! Expected values come only from Go.

use crate::exec::Operation;
use bytes::Bytes;
use serde_json::Value;

use super::*;

fn fixture() -> &'static Value {
    static PARSED: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    PARSED.get_or_init(|| serde_json::from_str(include_str!("../tests/fixtures/antigravity_replay_go.json")).unwrap())
}

fn records(kind: &str) -> &'static [Value] {
    fixture()[kind].as_array().unwrap()
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn strings(v: &Value) -> Vec<Vec<u8>> {
    v.as_array()
        .into_iter()
        .flatten()
        .map(|item| s(item).as_bytes().to_vec())
        .collect()
}

/// The ExecRequest a Go (req, opts) pair maps to: `body` is `req.Payload`,
/// `original_body` is `opts.OriginalRequest`.
fn request(r: &Value) -> ExecRequest {
    let mut headers = HeaderMap::new();
    for (name, values) in r["headers"].as_object().into_iter().flatten() {
        let name = http::HeaderName::from_bytes(name.as_bytes()).unwrap();
        for value in values.as_array().unwrap() {
            headers.append(name.clone(), s(value).parse().unwrap());
        }
    }
    let optional = |v: &Value| Some(s(v).to_owned()).filter(|v| !v.is_empty());
    ExecRequest {
        operation: Operation::Generate,
        source_format: Format::parse(s(&r["source"])).unwrap_or(Format::Gemini),
        response_format: Format::Gemini,
        requested_model: s(&r["model"]).to_owned(),
        model: s(&r["model"]).to_owned(),
        original_body: Bytes::from(s(&r["original"]).to_owned()),
        body: Bytes::from(s(&r["body"]).to_owned()),
        stream: false,
        alt: None,
        session: None,
        execution_session: optional(&r["execution"]),
        derived_session: optional(&r["derived"]),
        resolved_model: None,
        usage: Default::default(),
        request_path: String::new(),
        headers,
    }
}

/// Go falls back to a random session ID for a payload without a session ID or user text.
fn random_session(payload: &[u8]) -> bool {
    let contents = gj::get(payload, "request.contents");
    let explicit = ["sessionId", "session_id", "request.sessionId", "request.session_id"]
        .iter()
        .any(|path| !text(&gj::get(payload, path)).is_empty());
    !explicit
        && (!contents.is_array()
            || !contents
                .array()
                .iter()
                .any(|c| *c.get("role").bytes() == *b"user" && !c.get("parts.0.text").bytes().is_empty()))
}

#[test]
fn scopes_match_go() {
    let mut ran = 0;
    for r in records("scope") {
        let req = request(&r["request"]);
        let payload = s(&r["request"]["payload"]).as_bytes();
        let got = scope_from_request(&req, s(&r["request"]["model"]), payload).session;
        let want = s(&r["session"]);
        if got != want
            && want.starts_with("session:")
            && got.starts_with("session:")
            && random_session(payload)
            && random_session(&req.body)
        {
            continue;
        }
        assert_eq!(got, want, "{}: session key", s(&r["test"]));
        ran += 1;
    }
    assert!(ran >= 60, "fixture lost scope cases: {ran}");
}

#[test]
fn apply_matches_go() {
    let (mut ran, mut changed) = (0, 0);
    for r in records("apply") {
        let payload = s(&r["payload"]).as_bytes();
        let schemas: Schemas = r["schemas"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(name, schema)| {
                let value = GoValue::parse_f64(serde_json::to_string(schema).unwrap().as_bytes()).unwrap();
                (name.as_bytes().to_vec(), value)
            })
            .collect();
        let got = apply_items(payload, &strings(&r["items"]), &schemas);
        let want_changed = r["changed"].as_bool().unwrap();
        let test = s(&r["test"]);
        assert_eq!(got.is_some(), want_changed, "{test}: changed");
        let got = got.unwrap_or_else(|| payload.to_vec());
        assert_eq!(String::from_utf8_lossy(&got), s(&r["out"]), "{test}: payload");
        ran += 1;
        changed += usize::from(want_changed);
    }
    assert!(
        ran >= 400 && changed >= 100,
        "fixture lost apply cases: {ran} ({changed} changed)"
    );
}

#[test]
fn prepare_matches_go() {
    let mut ran = 0;
    for r in records("prepare") {
        let test = s(&r["test"]);
        let model = s(&r["request"]["model"]);
        let session = s(&r["session"]);
        if !model.trim().is_empty() && !session.trim().is_empty() {
            cache::replay_delete_if_unchanged(model, session, &ReplaySnapshot::default());
            let ledger = strings(&r["ledger"]);
            if !ledger.is_empty() {
                assert!(cache::replay_put(model, session, &ledger), "{test}: seed ledger");
            }
        }
        let req = request(&r["request"]);
        let payload = s(&r["request"]["payload"]).as_bytes().to_vec();
        match prepare(&req, model, payload) {
            Ok((out, scope)) => {
                assert_eq!(s(&r["error"]), "", "{test}: Go failed");
                assert_eq!(String::from_utf8_lossy(&out), s(&r["out"]), "{test}: payload");
                assert_eq!(scope.session, session, "{test}: session");
            }
            Err(error) => assert_eq!(error, s(&r["error"]), "{test}: error"),
        }
        ran += 1;
    }
    assert!(ran >= 55, "fixture lost prepare cases: {ran}");
}

#[test]
fn accumulator_matches_go() {
    let scope = Scope {
        model: "gemini-3-flash".into(),
        session: "accumulator-test".into(),
        snapshot: ReplaySnapshot::default(),
    };
    let mut ran = 0;
    for r in records("accumulator") {
        let test = s(&r["test"]);
        let mut acc = Accumulator::new(&scope, s(&r["request"]).as_bytes()).unwrap();
        for payload in r["observed"].as_array().unwrap() {
            acc.observe(s(payload).as_bytes());
        }
        if !acc.overflow {
            acc.flush_all();
        }
        assert_eq!(acc.overflow, r["overflow"].as_bool().unwrap(), "{test}: overflow");
        assert_eq!(acc.terminal, r["terminal"].as_bool().unwrap(), "{test}: terminal");
        let items: Vec<String> = acc
            .items
            .iter()
            .map(|i| String::from_utf8_lossy(i).into_owned())
            .collect();
        let want: Vec<String> = strings(&r["items"])
            .into_iter()
            .map(|i| String::from_utf8(i).unwrap())
            .collect();
        assert_eq!(items, want, "{test}: items");
        ran += 1;
    }
    assert!(ran >= 25, "fixture lost accumulator cases: {ran}");
}

#[test]
fn invalid_signature_400_clears_the_entry_it_read() {
    // TestAntigravityReasoningReplayClearsOnInvalidSignature400, on the in-process store.
    let (model, session) = ("gemini-3-flash", "responses:clear-on-400");
    let item =
        br#"{"type":"thought_signature","thoughtSignature":"sig-aaaaaaaaaaaaaaaa","contentIndex":1,"partIndex":0}"#;
    let read = |snapshot: &mut ReplaySnapshot| {
        let (items, next) = cache::replay_get_with_snapshot(model, session);
        *snapshot = next;
        items
    };
    for (status, body, cleared) in [
        (429, &br#"{"error":"thought_signature"}"#[..], false),
        (400, &br#"{"error":"bad request"}"#[..], false),
        (400, &br#"{"error":{"message":"Invalid ThoughtSignature"}}"#[..], true),
    ] {
        assert!(cache::replay_put(model, session, &[item.to_vec()]));
        let mut snapshot = ReplaySnapshot::default();
        assert!(read(&mut snapshot).is_some());
        let scope = Scope {
            model: model.into(),
            session: session.into(),
            snapshot,
        };
        clear_on_invalid_signature(&scope, status, body);
        assert_eq!(
            read(&mut ReplaySnapshot::default()).is_none(),
            cleared,
            "{status} {body:?}"
        );
    }
}

/// A system prompt at encoding/json's depth limit hashes on a 2 MiB stack, with its
/// `cache_control` markers removed at every level.
#[test]
fn system_lane_handles_the_depth_limit() {
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(|| {
            let deep = |level: &str| format!(r#"{{"system":{}1{}}}"#, level.repeat(4_999), "}]".repeat(4_999));
            let marked = system_lane(deep(r#"[{"cache_control":{"type":"ephemeral"},"t":"#).as_bytes());
            let plain = system_lane(deep(r#"[{"t":"#).as_bytes());
            assert_eq!(marked.len(), 32);
            assert_eq!(marked, plain);
            assert_ne!(plain, system_lane(deep(r#"[{"u":"#).as_bytes()));
        })
        .unwrap()
        .join()
        .unwrap();
}

const SIGNATURE: &str = "sig-aaaaaaaaaaaaaaaa";

fn contents(contents: &str) -> Vec<u8> {
    format!(r#"{{"request":{{"contents":[{contents}]}}}}"#).into_bytes()
}

#[test]
fn server_tools_do_not_supply_replay_signatures() {
    for kind in ["toolCall", "toolResponse", "tool_call", "tool_response"] {
        let history = |part: &str| contents(&format!(r#"{{"role":"model","parts":[{{"text":"note"}},{part}]}}"#));
        let signed = history(&format!(r#"{{"{kind}":{{}},"thoughtSignature":"{SIGNATURE}"}}"#));
        assert!(Index::new(&signed).items_from_request().unwrap().is_empty(), "{kind}");
    }
}

#[test]
fn server_tools_do_not_match_replay_signatures() {
    let item = signature_item(0, 1, SIGNATURE.as_bytes(), "text", &text_hash("text", b"tool"));
    for kind in ["toolCall", "toolResponse", "tool_call", "tool_response"] {
        let target = contents(&format!(
            r#"{{"role":"model","parts":[{{"text":"note"}},{{"{kind}":{{}},"text":"tool"}}]}}"#
        ));
        assert!(
            apply_items(&target, std::slice::from_ref(&item), &Schemas::new()).is_none(),
            "{kind}"
        );
    }
}

/// `turns` tool rounds, each a call under the ID `id` gives it and its response.
fn tool_history(turns: usize, id: impl Fn(usize) -> Vec<u8>, signed: bool) -> Vec<u8> {
    let output = "o".repeat(4096);
    let rounds: Vec<String> = (0..turns)
        .map(|i| {
            let id = String::from_utf8(id(i)).unwrap();
            let signature = if signed {
                format!(r#","thoughtSignature":"{SIGNATURE}{i}""#)
            } else {
                String::new()
            };
            format!(
                r#"{{"role":"model","parts":[{{"functionCall":{{"name":"f","id":"{id}","args":{{"i":{i}}}}}{signature}}}]}},{{"role":"user","parts":[{{"functionResponse":{{"id":"{id}","name":"f","response":{{"output":"{output}"}}}}}}]}}"#
            )
        })
        .collect();
    contents(&rounds.join(","))
}

/// Every item changes the history the next item's context hash covers, so each restore is
/// only found when the one index is current after all those before it.
#[test]
fn a_long_history_is_restored_through_one_index() {
    let native_id = |i: usize| format!("c{i}").into_bytes();
    let client_id = |i: usize| tool_use_id(&native_id(i), b"f", format!(r#"{{"i":{i}}}"#).as_bytes());
    let native = tool_history(2000, native_id, true);
    let items = Index::new(&native).items_from_request().unwrap();
    assert_eq!(items.len(), 2000);
    let restored = apply_items(&tool_history(2000, client_id, false), &items, &Schemas::new()).unwrap();
    assert!(restored == native);
}

/// One signature carried by very many parts leaves all of them in one rewrite.
#[test]
fn a_signature_on_many_parts_moves_in_one_pass() {
    let item = signature_item(0, 0, SIGNATURE.as_bytes(), "text", &text_hash("text", b"target"));
    let history = |first: &str, other: &str| {
        let others = format!(r#",{{"text":"p"{other}}}"#).repeat(50_000);
        contents(&format!(
            r#"{{"role":"model","parts":[{{"text":"target"{first}}}{others}]}}"#
        ))
    };
    let signed = format!(r#","thoughtSignature":"{SIGNATURE}""#);
    let restored = apply_items(&history("", &signed), &[item], &Schemas::new()).unwrap();
    assert!(restored == history(&signed, ""));
}

/// Very many responses under one call ID take the native ID in one rewrite.
#[test]
fn many_responses_take_the_native_id_in_one_pass() {
    let call = br#"{"name":"f","id":"c1","args":{}}"#;
    let item = call_item(0, 0, 0, &gj::parse(call), SIGNATURE.as_bytes()).unwrap();
    let history = |id: &[u8], signature: &str| {
        let id = String::from_utf8_lossy(id);
        let response = format!(r#"{{"functionResponse":{{"id":"{id}","name":"f","response":{{}}}}}}"#);
        let responses = vec![response; 20_000].join(",");
        contents(&format!(
            r#"{{"role":"model","parts":[{{"functionCall":{{"name":"f","id":"{id}","args":{{}}}}{signature}}}]}},{{"role":"user","parts":[{responses}]}}"#
        ))
    };
    let client = history(&tool_use_id(b"c1", b"f", b"{}"), "");
    let restored = apply_items(&client, &[item], &Schemas::new()).unwrap();
    assert!(restored == history(b"c1", &format!(r#","thoughtSignature":"{SIGNATURE}""#)));
}

/// Parallel calls whose results, each with an image, share one content: every restored ID
/// touches its own result, so the request stays far within the work bound.
#[test]
fn parallel_image_results_are_restored_within_the_work_bound() {
    const CALLS: usize = 128;
    let image = "A".repeat(128 << 10);
    let history = |id: &dyn Fn(usize) -> Vec<u8>, signature: &str| {
        let id = |i| String::from_utf8(id(i)).unwrap();
        let calls: Vec<String> = (0..CALLS)
            .map(|i| {
                let signature = if i == 0 { signature } else { "" };
                format!(
                    r#"{{"functionCall":{{"name":"f","id":"{}","args":{{"i":{i}}}}}{signature}}}"#,
                    id(i)
                )
            })
            .collect();
        let results: Vec<String> = (0..CALLS)
            .map(|i| {
                format!(
                    r#"{{"functionResponse":{{"id":"{}","name":"f","response":{{}},"parts":[{{"inlineData":{{"mimeType":"image/png","data":"{image}"}}}}]}}}}"#,
                    id(i)
                )
            })
            .collect();
        contents(&format!(
            r#"{{"role":"model","parts":[{}]}},{{"role":"user","parts":[{}]}}"#,
            calls.join(","),
            results.join(",")
        ))
    };
    let native_id = |i: usize| format!("c{i}").into_bytes();
    let client_id = |i: usize| tool_use_id(&native_id(i), b"f", format!(r#"{{"i":{i}}}"#).as_bytes());
    let native = history(&native_id, &format!(r#","thoughtSignature":"{SIGNATURE}""#));
    let items = Index::new(&native).items_from_request().unwrap();
    assert_eq!(items.len(), CALLS);
    let restored = apply_items(&history(&client_id, ""), &items, &Schemas::new()).unwrap();
    assert!(restored == native);
}

/// Collecting a turn counts each repeated part once and stops just past the ledger's item
/// bound, which drops the turn.
#[test]
fn equal_signed_parts_are_counted_in_one_pass() {
    let part = format!(r#"{{"text":"{}","thoughtSignature":"{SIGNATURE}"}}"#, "t".repeat(2048));
    let turn = vec![part; MAX_REPLAY_ITEMS + 1000].join(",");
    let payload = contents(&format!(r#"{{"role":"model","parts":[{turn}]}}"#));
    let items = Index::new(&payload).items_from_request().unwrap();
    assert_eq!(items.len(), MAX_REPLAY_ITEMS + 1);
    let last = gj::get(&items[MAX_REPLAY_ITEMS], "targetOccurrence").int();
    assert_eq!(last, MAX_REPLAY_ITEMS as i64);
}

#[test]
fn replay_past_its_work_bound_is_refused() {
    let item = signature_item(0, 0, SIGNATURE.as_bytes(), "text", &text_hash("text", b"target"));
    let payload = contents(r#"{"role":"model","parts":[{"text":"target"}]}"#);
    let items = [item];
    let replay = |limit| replay_items(&payload, &items, &Schemas::new(), limit);
    assert!(replay(16).is_err());
    assert!(replay(MAX_REPLAY_WORK).unwrap().is_some());
}
