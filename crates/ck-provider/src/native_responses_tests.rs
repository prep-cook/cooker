use super::*;
use crate::codec::event::{Direction, Identity, LocalId};
use crate::credential::{Credential, Source};
use ck_config::Config;

#[test]
fn binding_key_covers_wire_target_and_shaped_envelope_not_learned_capability() {
    let cfg = Config::default();
    let credential = fixture_credential();
    let client_headers = http::HeaderMap::new();
    let attempt = |credential| fixture_attempt(credential, &cfg, &client_headers);
    let mut headers = GoHeaders::new();
    headers.set("Authorization", "Bearer synthetic-auth-one");
    headers.set("X-Fixture-Tenant", "tenant-one");
    let mut another_tenant = headers.clone();
    another_tenant.set("X-Fixture-Tenant", "tenant-two");
    let mut another_auth = headers.clone();
    another_auth.set("Authorization", "Bearer synthetic-auth-two");
    let rotated = Credential {
        revision: 2,
        ..credential.clone()
    };
    let other_account = Credential {
        id: "other-fixture-account".into(),
        ..credential.clone()
    };
    let body = br#"{"instructions":"fixture envelope","store":true,"input":["first"],"stream":false}"#;
    let endpoint = "http://localhost:1234/v1/responses";
    let provider = "wire-provider";
    let model = "wire-model";
    let key = |credential, endpoint, provider, model, headers, body| {
        binding_key(
            &attempt(credential),
            &Target {
                endpoint,
                headers,
                provider,
                model,
                entry_enabled: true,
                explicit_off: false,
            },
            headers,
            body,
        )
    };
    let baseline = key(&credential, endpoint, provider, model, &headers, body.as_slice());
    for changed in [
        key(&credential, endpoint, "other-provider", model, &headers, body),
        key(&other_account, endpoint, provider, model, &headers, body),
        key(
            &credential,
            "http://localhost:1235/v1/responses",
            provider,
            model,
            &headers,
            body,
        ),
        key(&credential, endpoint, provider, "another-wire-model", &headers, body),
        key(&rotated, endpoint, provider, model, &headers, body),
        key(&credential, endpoint, provider, model, &another_tenant, body),
        key(&credential, endpoint, provider, model, &another_auth, body),
    ] {
        assert!(changed.target != baseline.target);
    }
    let changed_envelope = key(
        &credential,
        endpoint,
        provider,
        model,
        &headers,
        br#"{"instructions":"new fixture envelope","store":true,"input":["first"],"stream":false}"#,
    );
    assert!(changed_envelope.target == baseline.target);
    assert!(changed_envelope.envelope != baseline.envelope);
    let harmless_changes = key(
        &credential,
        endpoint,
        provider,
        model,
        &headers,
        br#"{"stream":true,"input":["next"],"store":true,"instructions":"fixture envelope"}"#,
    );
    assert!(harmless_changes == baseline);
    let learned = |credential, headers| native_target(endpoint, &attempt(credential), headers, provider, model);
    assert!(learned(&credential, &headers) == learned(&rotated, &another_tenant));
}

fn fixture_credential() -> Credential {
    Credential {
        id: "fixture-account".into(),
        provider: "fixture-provider".into(),
        source: Source::Runtime,
        disabled: false,
        label: String::new(),
        attributes: Default::default(),
        metadata: Default::default(),
        group_prices: None,
        revision: 1,
    }
}

fn fixture_attempt<'a>(credential: &'a Credential, cfg: &'a Config, headers: &'a http::HeaderMap) -> Attempt<'a> {
    Attempt {
        credential,
        cfg,
        model: "routing-alias",
        headers,
        resolved_model: None,
        identity: Identity {
            request_id: LocalId::new("req_fixture").unwrap(),
            stream_id: LocalId::new("stream_fixture").unwrap(),
            attempt: 1,
            direction: Direction::Response,
        },
    }
}

fn observed_binding() -> Arc<NativeBinding> {
    Arc::new(NativeBinding {
        key: NativeBindingKey {
            target: [1; 32],
            envelope: [2; 32],
        },
        reference: "resp_fixture_parent_private".into(),
    })
}

#[test]
fn refusal_observes_only_the_reference_the_adapter_sent() {
    let sent = observed_binding();
    let attempt = NativeAttempt::default();
    let wire = Wire {
        sent: Some(sent.clone()),
        ..Wire::default()
    };
    let refused_reference = br#"{"error":{"type":"invalid_request_error","code":"previous_response_not_found"}}"#;
    assert!(wire.refused(Some(&attempt), 400, refused_reference));
    assert!(matches!(
        &*attempt.observation.lock().unwrap(),
        NativeObservation::Repair { missing_echo: false, rejected: Some(exact) } if Arc::ptr_eq(exact, &sent)
    ));
    let wire = Wire {
        stored_key: Some(sent.key),
        ..Wire::default()
    };
    let refused_store = br#"{"error":{"type":"invalid_request_error","code":"unsupported_parameter","param":"store"}}"#;
    assert!(wire.refused(Some(&attempt), 400, refused_store));
    assert!(matches!(
        &*attempt.observation.lock().unwrap(),
        NativeObservation::Repair {
            missing_echo: false,
            rejected: None
        }
    ));
}

#[test]
fn echo_mismatch_observes_the_exact_binding_on_both_response_framings() {
    let sent = observed_binding();
    for (mode, bytes) in [
        (codec::BodyMode::Buffered, br#"{"id":"resp_fixture_child","object":"response","model":"fixture","created_at":1,"status":"completed","store":true,"output":[],"previous_response_id":"wrong"}"#.as_slice()),
        (codec::BodyMode::Streaming, b"data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_fixture_child\",\"object\":\"response\",\"model\":\"fixture\",\"created_at\":1,\"status\":\"in_progress\",\"output\":[]}}\n\n"),
    ] {
        let wire = Wire { sent: Some(sent.clone()), ..Wire::default() };
        assert!(matches!(
            observe_fixture(wire, mode, bytes),
            NativeObservation::Repair { missing_echo: true, rejected: Some(exact) } if Arc::ptr_eq(&exact, &sent)
        ));
    }
}

#[test]
fn a_streamed_opening_echo_confirms_the_reference() {
    let sent = observed_binding();
    let event = serde_json::json!({"type":"response.created","response":{
        "id":"resp_fixture_child", "object":"response", "model":"fixture", "created_at":1,
        "status":"in_progress", "output":[], "previous_response_id":sent.reference.as_ref()
    }});
    let wire = Wire {
        sent: Some(sent),
        ..Wire::default()
    };
    let opening = format!("data: {event}\n\n");
    assert!(matches!(
        observe_fixture(wire, codec::BodyMode::Streaming, opening.as_bytes()),
        NativeObservation::Confirmed
    ));
}

#[test]
fn only_a_full_stored_completion_can_observe_a_new_binding() {
    let sent = observed_binding();
    let response = |child: &str| {
        serde_json::json!({
            "id": child, "object":"response", "model":"fixture", "created_at":1,
            "status":"completed", "store":true, "output":[], "previous_response_id":sent.reference.as_ref()
        })
        .to_string()
    };
    let answer = response("resp_fixture_child");
    let mode = codec::BodyMode::Buffered;
    let delta = Wire {
        sent: Some(sent.clone()),
        ..Wire::default()
    };
    assert!(matches!(
        observe_fixture(delta, mode, answer.as_bytes()),
        NativeObservation::Confirmed
    ));
    let full = || Wire {
        stored_key: Some(sent.key),
        ..Wire::default()
    };
    assert!(matches!(
        observe_fixture(full(), mode, answer.as_bytes()),
        NativeObservation::Stored(binding) if binding.key == sent.key && binding.reference.as_ref() == "resp_fixture_child"
    ));
    for invalid in [" \t".to_owned(), "α".repeat(513)] {
        assert!(matches!(
            observe_fixture(full(), mode, response(&invalid).as_bytes()),
            NativeObservation::None
        ));
    }
}

/// An answer cut short on the gateway's request still owes both reports of its last event.
#[test]
fn an_interrupted_answer_publishes_the_image_tools_usage() {
    let body: String = [
        serde_json::json!({"type":"response.created","response":{"id":"resp_1","object":"response",
            "model":"fixture","created_at":1,"status":"in_progress"}}),
        serde_json::json!({"type":"response.output_item.added","output_index":0,
            "item":{"id":"msg_1","type":"message","role":"assistant","content":[]}}),
        serde_json::json!({"type":"response.output_item.interrupted","item_id":"msg_1","output_index":0}),
        serde_json::json!({"type":"response.incomplete","response":{"id":"resp_1","object":"response",
            "model":"fixture","created_at":1,"status":"incomplete","output":[],"usage":{"total_tokens":11},
            "tools":[{"type":"image_generation","model":"painter"}],
            "tool_usage":{"image_gen":{"total_tokens":1106}}}}),
    ]
    .iter()
    .map(|event| format!("data: {event}\n\n"))
    .collect();
    let (_, records) = published_fixture(Wire::default(), codec::BodyMode::Streaming, body.as_bytes());
    assert_eq!(records.matches("event: x_ck.usage\n").count(), 2, "{records}");
    assert_eq!(records.matches("\"scope\":\"tool:painter\"").count(), 1, "{records}");
}

fn observe_fixture(wire: Wire, mode: codec::BodyMode, bytes: &[u8]) -> NativeObservation {
    published_fixture(wire, mode, bytes).0
}

/// What an answer of `bytes` lets cooker observe, and the records it publishes.
fn published_fixture(wire: Wire, mode: codec::BodyMode, bytes: &[u8]) -> (NativeObservation, String) {
    use codec::ResponseIngress;

    let directory = std::env::temp_dir().join(format!("ck-native-observation-{}", uuid::Uuid::new_v4()));
    let mut config = ck_stream::Config::new(directory.clone());
    config.pool_bytes = Some(32 * ck_stream::FRAME_BYTES);
    config.max_event_bytes = 4 * ck_stream::FRAME_BYTES;
    config.max_frames = Some(16);
    config.header_slots = 4;
    config.workers = 1;
    let store = ck_stream::Store::open(config).expect("private test store");
    let mut writer = store.create().expect("response stream");
    let attempt = NativeAttempt::default();
    let identity = fixture_attempt(&fixture_credential(), &Config::default(), &http::HeaderMap::new()).identity;
    let mut ingress =
        Ingress::new(&mut writer, identity, codec::Operation::Generate, mode, 8192).expect("native ingress");
    wire.observe(Some(&attempt), &mut ingress, mode == codec::BodyMode::Streaming);
    let result = ingress
        .advance(&mut writer, bytes)
        .and_then(|()| ingress.finish(&mut writer));
    if mode == codec::BodyMode::Buffered {
        assert!(result.is_ok(), "complete synthetic response");
    }
    let mut records = Vec::new();
    let mut reader = store.reader(writer.id(), 0).expect("record reader");
    while let std::task::Poll::Ready(Some(ck_stream::Read::Record(lease))) = reader.try_next() {
        lease
            .visit(|chunk| records.extend_from_slice(chunk))
            .expect("record bytes");
    }
    drop(reader);
    drop(ingress);
    drop(writer);
    drop(store);
    std::fs::remove_dir_all(directory).expect("clean up test store");
    let observation = std::mem::take(&mut *attempt.observation.lock().unwrap());
    (observation, String::from_utf8(records).expect("text records"))
}
