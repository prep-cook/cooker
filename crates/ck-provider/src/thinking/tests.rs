//! Replays every thinking call Go's own test suites made (internal/thinking/...,
//! internal/translator/..., executor/helps and the test/ E2E matrix at 6fecc6e),
//! recorded with Go's outputs. Each record carries the
//! registry lookups Go performed during that call, so the replay sees the same model
//! capabilities (including the test-registered models) without a registry.

use std::cell::RefCell;

use crate::registry::ThinkingSupport;
use serde_json::Value;

use super::apply::run;
use super::*;

mod levels;

type LookupTable = Vec<(String, String, Option<ModelCaps>)>;

thread_local! {
    static LOOKUPS: RefCell<Option<LookupTable>> = const { RefCell::new(None) };
    static MISSED: RefCell<Vec<(String, String)>> = const { RefCell::new(Vec::new()) };
}

pub(crate) fn lookup_override(model: &str, provider: &str) -> Option<Option<ModelCaps>> {
    LOOKUPS.with(|l| {
        let table = l.borrow();
        let table = table.as_ref()?;
        match table.iter().find(|(m, p, _)| m == model && p == provider) {
            Some((_, _, info)) => Some(info.clone()),
            None => {
                MISSED.with(|m| m.borrow_mut().push((model.into(), provider.into())));
                Some(None)
            }
        }
    })
}

pub(crate) fn caps(v: &Value) -> Option<ModelCaps> {
    if v.is_null() {
        return None;
    }
    let thinking = v.get("thinking").filter(|t| !t.is_null()).map(|t| ThinkingSupport {
        min: t["min"].as_i64().unwrap(),
        max: t["max"].as_i64().unwrap(),
        zero_allowed: t["zero_allowed"].as_bool().unwrap(),
        dynamic_allowed: t["dynamic_allowed"].as_bool().unwrap(),
        disable_type: t.get("disable_type").and_then(Value::as_str).unwrap_or_default().into(),
        levels: t["levels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l.as_str().unwrap().to_owned())
            .collect(),
    });
    Some(ModelCaps {
        id: v["id"].as_str().unwrap().into(),
        kind: v["type"].as_str().unwrap().into(),
        thinking,
        user_defined: v["user_defined"].as_bool().unwrap(),
        // Go records no flag; only a suffix on a declared config model reads it.
        explicit_thinking: false,
        support_configuration_update: v["support_configuration_update"].as_bool().unwrap(),
        max_completion_tokens: v["max_completion_tokens"].as_i64().unwrap(),
    })
}

fn config(v: &Value) -> Config {
    Config {
        mode: match v["mode"].as_str().unwrap() {
            "budget" => Mode::Budget,
            "level" => Mode::Level,
            "none" => Mode::None,
            "auto" => Mode::Auto,
            m => panic!("{m}"),
        },
        budget: v["budget"].as_i64().unwrap(),
        level: v["level"].as_str().unwrap().into(),
    }
}

fn config_json(c: &Config) -> Value {
    serde_json::json!({"mode": c.mode.as_str(), "budget": c.budget, "level": c.level})
}

fn summary(v: &Value) -> SummaryConfig {
    SummaryConfig {
        mode: match v["mode"].as_str().unwrap() {
            "unspecified" => SummaryMode::Unspecified,
            "disabled" => SummaryMode::Disabled,
            "enabled" => SummaryMode::Enabled,
            m => panic!("{m}"),
        },
        detail: v["detail"].as_str().unwrap().into(),
    }
}

fn summary_json(s: &SummaryConfig) -> Value {
    let mode = match s.mode {
        SummaryMode::Unspecified => "unspecified",
        SummaryMode::Disabled => "disabled",
        SummaryMode::Enabled => "enabled",
    };
    serde_json::json!({"mode": mode, "detail": s.detail})
}

fn err_json(e: &Error) -> Value {
    serde_json::json!({"message": e.message, "code": e.code.map_or("", |c| c.as_str())})
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_else(|| panic!("expected string: {v}"))
}

fn b(v: &Value) -> Vec<u8> {
    crate::recorded_bytes(v)
}

fn enc(bytes: &[u8]) -> Value {
    crate::recorded_value(bytes)
}

fn recorded_request<'a>(input: &'a Value, resolved: Option<Option<&'a ModelCaps>>) -> RequestThinking<'a> {
    RequestThinking {
        payload: None,
        original: None,
        model: s(&input["model"]),
        from: s(&input["from"]),
        to: s(&input["to"]),
        provider: s(&input["provider"]),
        resolved,
        has_request_transformer: false,
        updates_changed: input["updates_changed"].as_bool().unwrap(),
    }
}

fn replay_thinking(input: &Value) -> Value {
    let info = caps(&input["info"]);
    let resolved = input["resolved"].as_bool().unwrap().then_some(info.as_ref());
    match run(
        b(&input["body"]),
        Some(&b(&input["source"])),
        &recorded_request(input, resolved),
        summary(&input["summary"]),
    ) {
        Ok(body) => serde_json::json!({"body": enc(&body), "err": null}),
        Err(e) => serde_json::json!({"err": err_json(&e)}),
    }
}

/// Runs one thinking record; `None` when the record is not a thinking call.
fn replay(fn_name: &str, input: &Value) -> Option<Value> {
    let out = match fn_name {
        "apply_thinking" => replay_thinking(input),
        "validate_config" => {
            let info = caps(&input["info"]);
            match validate_config(
                config(&input["config"]),
                info.as_ref(),
                s(&input["from"]),
                s(&input["to"]),
                input["from_suffix"].as_bool().unwrap(),
            ) {
                Ok(c) => serde_json::json!({"config": config_json(&c), "err": null}),
                Err(e) => serde_json::json!({"config": null, "err": err_json(&e)}),
            }
        }
        "extract_summary" => summary_json(&extract_summary_config(&b(&input["body"]), s(&input["format"]))),
        "extract_explicit_summary" => summary_json(&extract_explicit_summary_config(
            &b(&input["body"]),
            s(&input["format"]),
        )),
        "extract_translated_summary" => summary_json(&extract_translated_summary_config(
            &b(&input["body"]),
            s(&input["from"]),
            s(&input["to"]),
        )),
        "apply_summary" => {
            let info = caps(&input["info"]);
            enc(&summary::apply_summary_config_for_provider(
                b(&input["body"]),
                s(&input["format"]),
                s(&input["model"]),
                s(&input["provider"]),
                info.as_ref(),
                summary(&input["config"]),
            ))
        }
        "extract_reasoning_effort" => Value::String(extract_reasoning_effort(
            &b(&input["body"]),
            s(&input["provider"]),
            s(&input["model"]),
        )),
        "extract_translated_reasoning_effort" => Value::String(extract_translated_reasoning_effort(
            &b(&input["body"]),
            s(&input["provider"]),
        )),
        "strip_thinking" => enc(&strip_thinking_config(b(&input["body"]), s(&input["provider"]))),
        "parse_suffix" => {
            let r = parse_suffix(s(input));
            serde_json::json!({"model_name": r.model_name, "has_suffix": r.has_suffix, "raw_suffix": r.raw_suffix})
        }
        "applier" => {
            let info = caps(&input["info"]);
            match super::providers::applier(s(&input["provider"])).expect("registered applier")(
                b(&input["body"]),
                &config(&input["config"]),
                info.as_ref(),
            ) {
                Ok(body) => serde_json::json!({"body": enc(&body), "err": null}),
                Err(e) => serde_json::json!({"err": e.message}),
            }
        }
        "translated_summary" => summary_json(&translated_request_summary_config(
            &b(&input["body"]),
            &b(&input["current"]),
            &b(&input["original"]),
            s(&input["model"]),
            s(&input["from"]),
            s(&input["to"]),
            input["has_request_transformer"].as_bool().unwrap(),
        )),
        _ => return None,
    };
    Some(out)
}

#[test]
fn replays_every_go_thinking_call() {
    let ran = replay_all(crate::go_calls().map(str::to_owned), "calls");
    assert!(ran["apply_thinking"] > 300, "{ran:?}");
    assert!(ran["applier"] > 200 && ran["validate_config"] > 200, "{ran:?}");
}

/// Every applier over modes x capabilities x body shapes, and the resolved pipeline over
/// source x target x capability x suffix.
#[test]
fn replays_go_thinking_matrix() {
    use std::io::BufRead;
    let gz = include_bytes!("../../tests/fixtures/go_thinking_matrix.jsonl.gz");
    let lines = std::io::BufReader::new(flate2::read::GzDecoder::new(&gz[..])).lines();
    let ran = replay_all(lines.map(Result::unwrap), "matrix");
    assert_eq!(ran["applier"], 17868, "{ran:?}");
    assert_eq!(ran["apply_thinking"], 8064, "{ran:?}");
}

/// Runs `f` with the model lookups `record` recorded.
fn with_lookups<T>(record: &Value, f: impl FnOnce() -> T) -> T {
    let table = record["lookups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            (
                s(&l["model"]).to_owned(),
                s(&l["provider"]).to_owned(),
                caps(&l["info"]),
            )
        })
        .collect();
    LOOKUPS.with(|l| *l.borrow_mut() = Some(table));
    MISSED.with(|m| m.borrow_mut().clear());
    let out = f();
    LOOKUPS.with(|l| *l.borrow_mut() = None);
    out
}

/// Every recorded pipeline call with its body as its own source: `run` reads the source before
/// it edits the body, so naming the body (`None`) gives what borrowing a copy gives.
#[test]
fn the_body_as_its_own_source_matches_a_copy() {
    use std::io::BufRead;
    let gz = include_bytes!("../../tests/fixtures/go_thinking_matrix.jsonl.gz");
    let matrix = std::io::BufReader::new(flate2::read::GzDecoder::new(&gz[..])).lines();
    let mut compared = 0;
    for line in crate::go_calls().map(str::to_owned).chain(matrix.map(Result::unwrap)) {
        let record: Value = serde_json::from_str(&line).unwrap();
        if record["fn"] != "apply_thinking" {
            continue;
        }
        let input = &record["in"];
        let (body, info) = (b(&input["body"]), caps(&input["info"]));
        let resolved = input["resolved"].as_bool().unwrap().then_some(info.as_ref());
        let think = |source: Option<&[u8]>| {
            with_lookups(&record, || {
                run(
                    body.clone(),
                    source,
                    &recorded_request(input, resolved),
                    summary(&input["summary"]),
                )
            })
        };
        assert_eq!(think(None), think(Some(&body)), "{input}");
        compared += 1;
    }
    assert!(compared > 8_000, "{compared}");
}

/// A body the thinking leaves as is comes back in the same allocation, with nothing copied: no
/// thinking config, and a summary for a model without thinking but no effort to strip.
#[test]
fn an_unchanged_body_is_handed_back() {
    let thinking = ModelCaps {
        id: "gpt-5".into(),
        kind: "openai".into(),
        thinking: Some(ThinkingSupport {
            levels: vec!["low".into(), "high".into()],
            ..Default::default()
        }),
        ..Default::default()
    };
    let plain = ModelCaps {
        thinking: None,
        ..thinking.clone()
    };
    let text = "x".repeat(200_000);
    for (info, extra) in [(&thinking, ""), (&plain, r#","reasoning":{"summary":"auto"}"#)] {
        let body = format!(
            r#"{{"model":"gpt-5","input":[{{"type":"message","role":"user","content":"{text}"}}],"stream":true{extra}}}"#
        )
        .into_bytes();
        let (address, len) = (body.as_ptr(), body.len());
        let request = RequestThinking {
            payload: None,
            original: None,
            model: "gpt-5",
            from: "codex",
            to: "codex",
            provider: "meta",
            resolved: Some(Some(info)),
            has_request_transformer: false,
            updates_changed: false,
        };
        let before = crate::alloc_count::bytes();
        let out = apply_request_thinking(&request, body).unwrap();
        let spent = crate::alloc_count::bytes() - before;
        assert_eq!((out.as_ptr(), out.len()), (address, len), "{extra}");
        assert!(
            spent < len / 20,
            "{extra}: {spent} bytes allocated for a {len}-byte body"
        );
    }
}

fn replay_all(lines: impl Iterator<Item = String>, suite: &str) -> std::collections::BTreeMap<String, usize> {
    // The 2026-11-15 owner ruling replaces these Go effort outcomes, not their inputs.
    let snapping: Value = serde_json::from_str(include_str!("../../tests/fixtures/thinking_level_snap.json")).unwrap();
    let mut ran = std::collections::BTreeMap::<String, usize>::new();
    let mut failures = Vec::new();
    for (index, line) in lines.enumerate() {
        let line = line.as_str();
        let record: Value = serde_json::from_str(line).unwrap();
        let fn_name = s(&record["fn"]).to_owned();
        let got = with_lookups(&record, || replay(&fn_name, &record["in"]));
        let Some(got) = got else { continue };
        *ran.entry(fn_name.clone()).or_default() += 1;
        let mut want = snapping[suite].get(index.to_string()).unwrap_or(&record["out"]).clone();
        if fn_name == "apply_thinking" {
            let target = s(&record["in"]["to"]);
            let model = s(&record["in"]["model"]);
            if !want["err"].is_null() {
                want.as_object_mut().unwrap().remove("body");
            } else if model.ends_with("(bogus)") {
                omit_legacy_effort(&mut want, target, None);
            } else if model.ends_with("(auto)") && matches!(target, "openai" | "codex" | "xai") {
                omit_legacy_effort(&mut want, target, Some("auto"));
            }
        }
        let missed = MISSED.with(|m| m.borrow().clone());
        if got != want || !missed.is_empty() {
            failures.push(format!(
                "{index}: {fn_name}\n  in:   {}\n  want: {want}\n  got:  {got}\n  unrecorded lookups: {missed:?}",
                record["in"]
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} thinking records differ from Go:\n{}",
        failures.len(),
        ran.values().sum::<usize>(),
        failures.join("\n")
    );
    ran
}

// The recorded unknown suffix kept the body effort. It now leaves the model's default.
fn omit_legacy_effort(want: &mut Value, target: &str, effort: Option<&str>) {
    let (path, parent) = match target {
        "codex" | "openai-response" | "xai" => ("reasoning.effort", "reasoning"),
        "openai" => ("reasoning_effort", ""),
        "claude" => ("output_config.effort", "output_config"),
        "gemini" => ("generationConfig.thinkingConfig.thinkingLevel", ""),
        "kimi" => ("thinking.effort", ""),
        _ => return,
    };
    let mut body = b(&want["body"]);
    if effort.is_some_and(|effort| json::get(&body, path).str() != effort) {
        return;
    }
    if json::delete(&mut body, path) && !parent.is_empty() && json::get(&body, parent).raw() == b"{}" {
        json::delete(&mut body, parent);
    }
    want["body"] = enc(&body);
}

/// The Kimi thread's Go-derived ApplyRequestThinking vectors
/// (tests/device_fixtures/kimi/vectors.json), against the pinned catalog.
#[test]
fn kimi_thread_request_vectors() {
    let vectors: Vec<Value> =
        serde_json::from_str(include_str!("../../tests/device_fixtures/kimi/vectors.json")).unwrap();
    let mut count = 0;
    for v in vectors.iter().filter(|v| v["fn"] == "thinking") {
        let input = s(&v["in"]).as_bytes();
        let (from, to) = (s(&v["from"]), s(&v["to"]));
        // Go's registry: only the Codex target registers translators from these formats.
        let has_request_transformer = to == "codex" && matches!(from, "openai" | "openai-response");
        // The same request with its payload and original borrowed, and named as the body.
        for source in [Some(input), None] {
            let request = RequestThinking {
                payload: source,
                original: source,
                model: s(&v["model"]),
                from,
                to,
                provider: "kimi",
                resolved: None,
                has_request_transformer,
                updates_changed: false,
            };
            let got = apply_request_thinking(&request, input.to_vec());
            match v["err"].as_str() {
                Some(want) => assert_eq!(got.unwrap_err().message, want, "{v}"),
                None => assert_eq!(got.unwrap(), s(&v["out"]).as_bytes(), "{v}"),
            }
        }
        count += 1;
    }
    assert_eq!(count, 16);
}
