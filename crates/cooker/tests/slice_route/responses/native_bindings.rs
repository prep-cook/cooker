//! Unseeded target and branch isolation through the mounted public Responses route.
use super::*;
use base64::Engine;

fn stored(model: &str, id: &str, answer: &str, reasoning: Option<&str>) -> Value {
    let mut value: Value = serde_json::from_str(NATIVE).expect("native fixture");
    value["model"] = model.into();
    value["id"] = id.into();
    value["store"] = true.into();
    value["output"][0]["content"][0]["text"] = answer.into();
    if let Some(reasoning) = reasoning {
        value["output"].as_array_mut().unwrap().push(serde_json::json!({
            "type":"reasoning", "id":"rs_example",
            "summary":[{"type":"summary_text", "text":"synthetic-y-reasoning-summary"}],
            "encrypted_content":reasoning
        }));
    }
    value
}

fn reply(mut value: Value, tokens: u64) -> Reply {
    value["usage"]["output_tokens"] = (tokens - 2).into();
    value["usage"]["total_tokens"] = tokens.into();
    Reply::Json(200, value.to_string())
}

fn echo(mut value: Value, parent: &str) -> Value {
    value["previous_response_id"] = parent.into();
    value
}

fn with_targets(x: &Mock, y: &Mock) -> Service {
    start_with_responses(
        &upstreams(&[
            entry("x", x, &[KEY_A], &[("model-a", Some("fast"))], &[]),
            entry("y", y, &[KEY_B], &[("model-b", Some("other"))], &[]),
        ]),
        "",
    )
}

fn wire(call: &mock::Seen) -> Value {
    serde_json::from_str(&call.body).expect("valid synthetic upstream request")
}

#[track_caller]
fn local_id(response: &Response, private_ids: &[&str]) -> String {
    assert_eq!(response.status, 200);
    assert_eq!(
        private_ids.iter().position(|id| response.body.contains(id)),
        None,
        "public response contains a private fixture ID (index only)"
    );
    let value: Value = serde_json::from_str(&response.body).expect("valid public response");
    value["id"].as_str().expect("local revision").to_owned()
}

fn follows(model: &str, parent: &str, input: &str) -> String {
    serde_json::json!({"model":model, "input":input, "previous_response_id":parent}).to_string()
}

fn check_usage(service: &mut Service, private_ids: &[&str], reported: &[u64]) {
    let used = super::super::management_http::request(
        service.port,
        "POST",
        "/admin/v0/usage/queue/drain?count=10",
        "localhost",
        &[("Authorization", &format!("Bearer {MANAGEMENT_KEY}"))],
    );
    assert_eq!(used.status, 200);
    assert!(private_ids.iter().all(|id| !used.body.contains(id)));
    let records: Vec<Value> = serde_json::from_value(used.json()["records"].take()).expect("valid usage records");
    let mut tokens: Vec<_> = records
        .iter()
        .filter_map(|v| v["tokens"]["total_tokens"].as_u64())
        .filter(|&total| total != 0)
        .collect();
    tokens.sort_unstable();
    assert_eq!(tokens, reported);
    assert!(service.terminate().success());
    let log = service.log();
    assert!(
        private_ids
            .iter()
            .chain([&KEY_A, &KEY_B])
            .all(|marker| !log.contains(marker))
    );
    assert_eq!(service.remaining(), 100 - reported.iter().sum::<u64>());
}

fn check_target(call: &mock::Seen, credential: &str, model: &str) -> Value {
    assert_eq!(call.path, RESPONSES_PATH);
    assert!(call.auth.as_deref() == Some(format!("Bearer {credential}").as_str()));
    let body = wire(call);
    assert_eq!(body["model"], model);
    body
}

#[test]
fn store_refusal_without_a_sent_reference_preserves_the_other_targets_binding() {
    let x_id = "resp_store_refusal_x_private";
    let x_child = "resp_store_refusal_x_child_private";
    let private_ids = [x_id, x_child, "resp_upstream_private"];
    let x = Mock::start(vec![
        reply(stored("model-a", x_id, "answer", None), 6),
        reply(echo(stored("model-a", x_child, "answer x", None), x_id), 7),
    ]);
    let y = Mock::start(vec![
        Reply::Json(
            400,
            r#"{"error":{"type":"invalid_request_error","code":"unsupported_parameter","param":"store"}}"#.into(),
        ),
        Reply::Json(200, NATIVE.into()),
    ]);
    let mut service = with_targets(&x, &y);
    let root = local_id(&post(&service, FIRST), &private_ids);
    local_id(&post(&service, &follows("other", &root, "after root")), &private_ids);
    let y_calls = y.seen();
    assert_eq!(y_calls.len(), 2, "Y gets just the full send and its precommit repair");
    for (index, call) in y_calls.iter().enumerate() {
        let body = check_target(call, KEY_B, "model-b");
        assert!(private_ids.iter().all(|id| !call.body.contains(id)));
        assert!(body.get("previous_response_id").is_none());
        assert_eq!(body.get("store").and_then(Value::as_bool), (index == 0).then_some(true));
        let input = body["input"].to_string();
        assert!(
            ["first", "answer", "after root"]
                .iter()
                .all(|text| input.contains(text))
        );
    }
    local_id(&post(&service, &follows("fast", &root, "after root")), &private_ids);
    let x_calls = x.seen();
    assert_eq!(x_calls.len(), 2);
    assert_eq!(check_target(&x_calls[0], KEY_A, "model-a")["store"], true);
    let continued = check_target(&x_calls[1], KEY_A, "model-a");
    check_usage(&mut service, &private_ids, &[5, 6, 7]);
    assert!(
        continued["previous_response_id"].as_str() == Some(x_id),
        "Y's store-only refusal removed the unsent X binding"
    );
    assert!(!continued["input"].to_string().contains("first"));
}

#[test]
fn envelope_miss_keeps_the_binding_but_a_sent_reference_refusal_invalidates_it() {
    let root_ref = "resp_envelope_root_private";
    let mismatch_ref = "resp_envelope_mismatch_private";
    let repair_ref = "resp_envelope_repair_private";
    let new_ref = "resp_envelope_next_private";
    let private_ids = [root_ref, mismatch_ref, repair_ref, new_ref];
    let x = Mock::start(vec![
        reply(stored("model-a", root_ref, "answer", None), 5),
        reply(stored("model-a", mismatch_ref, "different envelope", None), 6),
        Reply::Json(
            400,
            r#"{"error":{"type":"invalid_request_error","code":"previous_response_not_found","param":"previous_response_id"}}"#.into(),
        ),
        reply(stored("model-a", repair_ref, "repair", None), 7),
        reply(stored("model-a", new_ref, "fresh full response", None), 8),
    ]);
    let mut service = start_with_responses(&upstreams(&[up_a(&x)]), "");
    let root = local_id(&post(&service, FIRST), &private_ids);
    let follow = follows("fast", &root, "new input");
    let mut mismatch: Value = serde_json::from_str(&follow).expect("fixture request");
    mismatch["instructions"] = "changed envelope".into();
    local_id(&post(&service, &mismatch.to_string()), &private_ids);
    let mismatched_calls = x.seen();
    assert_eq!(mismatched_calls.len(), 2);
    let full = check_target(&mismatched_calls[1], KEY_A, "model-a");
    assert!(
        full.get("previous_response_id").is_none(),
        "an incompatible envelope must send full history"
    );
    assert_eq!(full["instructions"], "changed envelope");

    local_id(&post(&service, &follow), &private_ids);
    let repaired_calls = x.seen();
    assert_eq!(repaired_calls.len(), 4);
    let sent = check_target(&repaired_calls[2], KEY_A, "model-a");
    assert!(sent["previous_response_id"].as_str() == Some(root_ref));
    local_id(&post(&service, &follow), &private_ids);
    let calls = x.seen();
    assert_eq!(calls.len(), 5);
    for (index, call) in [(1, &calls[1]), (3, &calls[3]), (4, &calls[4])] {
        let full = check_target(call, KEY_A, "model-a");
        assert!(
            full.get("previous_response_id").is_none(),
            "full send {index} must not send the reference"
        );
        assert_eq!(full["store"].as_bool(), (index != 3).then_some(true));
        assert!(private_ids.iter().all(|id| !call.body.contains(id)));
        let input = full["input"].to_string();
        assert!(["first", "answer", "new input"].iter().all(|text| input.contains(text)));
    }
    check_usage(&mut service, &private_ids, &[5, 6, 7, 8]);
}

#[test]
fn unseeded_native_references_stay_with_their_producing_target_and_revision() {
    let root_x = "resp_branch_root_x_private";
    let child_y = "resp_branch_child_y_private";
    let delta_y = "resp_branch_delta_y_private";
    let switch_x = "resp_branch_switch_x_private";
    let delta_x = "resp_branch_delta_x_private";
    let full_y = "resp_branch_full_y_private";
    let private_ids = [root_x, child_y, delta_y, switch_x, delta_x, full_y];
    // A structurally valid but unsigned Fernet-shaped fixture makes it through the
    // adapter's syntax check. It is not a real provider credential or signature.
    let mut signature = [0_u8; 73];
    signature[0] = 0x80;
    signature[30] = 0x5a;
    let y_reason = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(signature);
    let x = Mock::start(vec![
        reply(stored("model-a", root_x, "answer x", None), 5),
        reply(stored("model-a", switch_x, "switched to x", None), 7),
        reply(echo(stored("model-a", delta_x, "delta x answer", None), root_x), 9),
    ]);
    let y = Mock::start(vec![
        reply(stored("model-b", child_y, "answer y", Some(&y_reason)), 6),
        reply(echo(stored("model-b", delta_y, "delta y answer", None), child_y), 8),
        reply(stored("model-b", full_y, "full y answer", None), 10),
    ]);
    let mut service = with_targets(&x, &y);
    let root = local_id(&post(&service, FIRST), &private_ids);
    let foreign = http::post_to(
        service.port,
        RESPONSES_PATH,
        Some(UNINITIALIZED_KEY),
        &[],
        &follows("other", &root, "foreign"),
    );
    assert_eq!(foreign.status, 400);
    assert!(private_ids.iter().all(|id| !foreign.body.contains(id)));
    assert!(y.seen().is_empty());
    let child = local_id(&post(&service, &follows("other", &root, "start y")), &private_ids);
    let response = post(&service, &follows("other", &child, "continue y"));
    assert!(
        wire(&y.seen()[1])["previous_response_id"].as_str() == Some(child_y),
        "Y did not send its stored child reference"
    );
    let y_delta = local_id(&response, &private_ids);
    let from_child = local_id(&post(&service, &follows("fast", &child, "switch x")), &private_ids);
    let from_root = local_id(&post(&service, &follows("fast", &root, "continue x")), &private_ids);
    let y_full = local_id(
        &post(&service, &follows("other", &y_delta, "after y delta")),
        &private_ids,
    );
    assert_eq!(
        [root, child, y_delta, from_child, from_root, y_full]
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len(),
        6
    );

    check_branch_wires(&x, &y, &private_ids, [root_x, child_y], &y_reason);
    check_usage(&mut service, &private_ids, &[5, 6, 7, 8, 9, 10]);
}

fn check_branch_wires(x: &Mock, y: &Mock, private_ids: &[&str], [root_x, child_y]: [&str; 2], y_reason: &str) {
    let x_calls = x.seen();
    let y_calls = y.seen();
    assert_eq!(x_calls.len(), 3);
    assert_eq!(y_calls.len(), 3);
    let x_wire = x_calls
        .iter()
        .map(|call| check_target(call, KEY_A, "model-a"))
        .collect::<Vec<_>>();
    let y_wire = y_calls
        .iter()
        .map(|call| check_target(call, KEY_B, "model-b"))
        .collect::<Vec<_>>();
    for (call, body, markers) in [
        (&y_calls[0], &y_wire[0], &(["first", "answer x", "start y"][..])),
        (
            &x_calls[1],
            &x_wire[1],
            &(["first", "answer x", "start y", "answer y", "switch x"][..]),
        ),
        (
            &y_calls[2],
            &y_wire[2],
            &(["first", "answer y", "continue y", "delta y answer", "after y delta"][..]),
        ),
    ] {
        assert_eq!(body["store"], true);
        assert!(body.get("previous_response_id").is_none());
        assert!(private_ids.iter().all(|id| !call.body.contains(id)));
        let input = body["input"].to_string();
        assert!(markers.iter().all(|marker| input.contains(marker)));
    }
    assert!(!x_calls[1].body.contains(y_reason));
    assert!(!x_calls[1].body.contains("synthetic-y-reasoning-summary"));
    // The same-target full expansion must still carry its own reasoning; absence in
    // the foreign body above is not an artefact of an unused fixture field.
    assert!(y_calls[2].body.contains(y_reason));
    assert!(y_calls[2].body.contains("synthetic-y-reasoning-summary"));
    for (body, expected, delta) in [(&x_wire[2], root_x, "continue x"), (&y_wire[1], child_y, "continue y")] {
        assert!(body["previous_response_id"].as_str() == Some(expected));
        assert!(
            private_ids
                .iter()
                .filter(|id| **id != expected)
                .all(|id| !body.to_string().contains(id))
        );
        let input = body["input"].as_array().expect("delta array");
        assert_eq!(input.len(), 1);
        assert!(input[0].to_string().contains(delta));
    }
}
