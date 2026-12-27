//! Replays Go-generated apply_patch Responses bridge vectors
//! (tests/fixtures/apply_patch_responses.json, from tests/reference/apply_patch.go):
//! every op's payloads and error text must match Go byte for byte.
use ck_provider::format::Format;
use ck_provider::xlate::apply_patch_responses::{Bridge, State, normalize_executor_request, normalize_request};
use serde_json::Value;

/// The generator stores each byte as one rune.
fn bytes(v: &Value) -> Vec<u8> {
    v.as_str()
        .unwrap_or_default()
        .chars()
        .map(|c| u8::try_from(c as u32).unwrap())
        .collect()
}

fn text(v: &[u8]) -> String {
    String::from_utf8_lossy(v).into_owned()
}

type Got = (Vec<Vec<u8>>, Option<String>);

fn run(s: &Value) -> (Vec<Got>, Option<String>) {
    let ops = s["ops"].as_array().unwrap();
    let mut results = vec![];
    let kind = s["kind"].as_str().unwrap();
    match kind {
        "bridge" => {
            let mut b = Bridge::new(&bytes(&s["request"]));
            for op in ops {
                let input = bytes(&op["in"]);
                results.push(match op["op"].as_str().unwrap() {
                    "transform" => b.transform(&input),
                    "finish" => (vec![], b.finish().err()),
                    "check_identity" => (vec![], b.check_identity(&input).err()),
                    "fail" => b.fail(&text(&input)),
                    other => panic!("op {other}"),
                });
            }
            (results, b.finish().err())
        }
        "state" => {
            let source = Format::parse(s["source"].as_str().unwrap()).unwrap();
            let mut st = State::new(source, &bytes(&s["original"]), &bytes(&s["declarations"]));
            for op in ops {
                let input = bytes(&op["in"]);
                results.push(match op["op"].as_str().unwrap() {
                    "add_dispatcher" => {
                        st.add_dispatcher(op["name"].as_str().unwrap(), op["namespace"].as_str().unwrap());
                        (vec![], None)
                    }
                    "transform" => st.transform(&input),
                    "stream" => st.stream(&input),
                    "finish" => (vec![], st.finish().err()),
                    "bridge_finish" => (vec![], st.bridge.finish().err()),
                    "finish_stream" => st.finish_stream(),
                    "remember_event" => {
                        st.remember_dispatcher_event(&input);
                        (vec![], None)
                    }
                    "remember_args" => {
                        st.remember_dispatcher_arguments(&input);
                        (vec![], None)
                    }
                    "active" => (vec![st.active().to_string().into_bytes()], None),
                    other => panic!("op {other}"),
                });
            }
            (results, st.bridge.finish().err())
        }
        "normalize" | "normalize_executor" => {
            let original = bytes(&s["original"]);
            for op in ops {
                let input = bytes(&op["in"]);
                let out = if kind == "normalize" {
                    normalize_request(&input)
                } else {
                    normalize_executor_request(&input, (!original.is_empty()).then_some(original.as_slice()))
                };
                results.push(match out {
                    Ok(out) => (vec![out], None),
                    Err(e) => (vec![], Some(e)),
                });
            }
            (results, None)
        }
        other => panic!("kind {other}"),
    }
}

#[test]
fn apply_patch_responses_match_go() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/apply_patch_responses.json");
    let scenarios: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert!(scenarios.len() > 100, "generator lost scenarios");
    let mut failures = vec![];
    let mut ops = 0;
    for s in &scenarios {
        let name = format!("{} {}", s["kind"].as_str().unwrap(), s["name"].as_str().unwrap());
        let (got, tool_error) = run(s);
        let want = s["results"].as_array().unwrap();
        assert_eq!(got.len(), want.len(), "{name}: result count");
        for (i, ((out, err), want)) in got.iter().zip(want).enumerate() {
            ops += 1;
            let want_out: Vec<Vec<u8>> = want["out"].as_array().unwrap().iter().map(bytes).collect();
            let want_err = want["err"].as_str().map(|_| text(&bytes(&want["err"])));
            if *out != want_out || *err != want_err {
                failures.push(format!(
                    "{name} op {i}:\n  got  {:?} {err:?}\n  want {:?} {want_err:?}",
                    out.iter().map(|o| text(o)).collect::<Vec<_>>(),
                    want_out.iter().map(|o| text(o)).collect::<Vec<_>>()
                ));
            }
        }
        // The recording omits calls that are still open when the scenario ends.
        let want_tool = match s["name"].as_str().unwrap() {
            "TestApplyPatchResponsesBridgeStagesAndFinish/incomplete"
            | "TestApplyPatchResponsesContinuationMixedNativeBytes" => {
                Some("incomplete apply_patch tool arguments received from upstream".into())
            }
            _ => s["tool_error"].as_str().map(|_| text(&bytes(&s["tool_error"]))),
        };
        if tool_error != want_tool {
            failures.push(format!("{name}: tool error {tool_error:?}, want {want_tool:?}"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {ops} ops differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// An event nested past the limit goes on as it came, as one that is not JSON does, instead of
/// overflowing the stack that copies its late name.
#[test]
fn a_deep_event_passes_through() {
    let request = br#"{"tools":[{"type":"custom","name":"apply_patch"}]}"#;
    let mut bridge = Bridge::new(request);
    let event = format!(
        r#"{{"type":"response.function_call_arguments.done","item_id":"i","output_index":0,"arguments":"{{}}","name":{}{}}}"#,
        "[".repeat(100_000),
        "]".repeat(100_000)
    );
    let (out, error) = bridge.transform(event.as_bytes());
    assert!(out == [event.into_bytes()] && error.is_none());
}
