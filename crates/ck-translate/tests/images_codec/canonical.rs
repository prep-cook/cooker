//! Canonical image translation across providers and occurrence-level metadata.

use super::*;

// (name, wire, body mode, body, delivery, expected client JSON)
type DeliveryCase = (&'static str, Wire, BodyMode, Vec<u8>, Delivery, Value);

pub(super) fn assert_client_delivery() {
    let first = image(100);
    let second = image(70_000);
    let xai_usage = json!({"cost_in_usd_ticks":700000000i64,"input_tokens":10,"output_tokens":20});
    let (f, s) = (b64(&first), b64(&second));
    let expected_pair = json!({"created":1700000000,"background":"opaque","output_format":"png","quality":"high",
        "size":"1024x1024","usage":USAGE(),
        "data":[{"revised_prompt":"a cat","b64_json":f},{"b64_json":s}]});
    let mut cases = buffered_delivery_cases(&f, &xai_usage);
    cases.extend(streamed_pair_cases(&f, &s, expected_pair));
    cases.extend(optional_metadata_cases());
    cases.extend(codex_creation_cases());
    for (label, wire, mode, body, delivery, expected) in cases {
        let mut whole: Option<(Vec<u8>, Vec<u8>)> = None;
        for chunk in [body.len(), 1] {
            let started = ck_provider::codec::unix_now();
            let mut result = run(wire, mode, &body, chunk, Format::Json, delivery);
            result.ingress.as_ref().unwrap_or_else(|e| panic!("{label}: {e}"));
            result.egress.as_ref().unwrap_or_else(|e| panic!("{label}: {e}"));
            result.canonical = timeless(&result.canonical, started);
            result.client = timeless(&result.client, started);
            assert_eq!(client_json(&result), expected, "{label}");
            match &whole {
                None => whole = Some((result.canonical, result.client)),
                Some((canonical, client)) => {
                    assert_eq!(&result.canonical, canonical, "{label}: one-byte feed differs");
                    assert_eq!(&result.client, client, "{label}: one-byte feed differs at egress");
                }
            }
        }
    }
}

fn buffered_delivery_cases(f: &str, xai_usage: &Value) -> Vec<DeliveryCase> {
    vec![
        (
            "OpenAI buffered base64 with unknown members",
            Wire::OpenAi,
            BodyMode::Buffered,
            serde_json::to_vec_pretty(
                &json!({"created":1700000001,"size":"1024x1024","usage":USAGE(),"future":{"k":[1]},
                "data":[{"b64_json":f,"revised_prompt":"a cat","extra":null}]}),
            )
            .unwrap(),
            Delivery::Base64,
            json!({"created":1700000001,"size":"1024x1024","usage":USAGE(),"future":{"k":[1]},
                "data":[{"revised_prompt":"a cat","b64_json":f,"extra":null}]}),
        ),
        (
            "OpenAI buffered URL",
            Wire::OpenAi,
            BodyMode::Buffered,
            serde_json::to_vec(&json!({"created":5,"data":[{"url":"https://example.invalid/a.png"}]})).unwrap(),
            Delivery::Url,
            json!({"created":5,"data":[{"url":"https://example.invalid/a.png"}]}),
        ),
        (
            "base64 delivered as a data URL",
            Wire::OpenAi,
            BodyMode::Buffered,
            serde_json::to_vec(&json!({"created":5,"output_format":"webp","data":[{"b64_json":"AAEC"}]})).unwrap(),
            Delivery::Url,
            json!({"created":5,"output_format":"webp","data":[{"url":"data:image/webp;base64,AAEC"}]}),
        ),
        (
            "xAI buffered with cost usage",
            Wire::Xai,
            BodyMode::Buffered,
            serde_json::to_vec(
                &json!({"data":[{"b64_json":f,"mime_type":"image/jpeg","storage_error":null}],"usage":xai_usage}),
            )
            .unwrap(),
            Delivery::Base64,
            json!({"created":0,"usage":xai_usage,"data":[{"b64_json":f,"mime_type":"image/jpeg","storage_error":null}]}),
        ),
    ]
}

fn streamed_pair_cases(f: &str, s: &str, expected_pair: Value) -> Vec<DeliveryCase> {
    vec![
        (
            "OpenAI SSE with previews and repeated usage",
            Wire::OpenAi,
            BodyMode::Streaming,
            sse(&[
                json!({"type":"image_generation.partial_image","partial_image_index":0,"b64_json":"AAEC","created_at":1700000000,"size":"1024x1024"}),
                json!({"type":"image_generation.completed","b64_json":f,"created_at":1700000000,"size":"1024x1024","quality":"high",
                    "background":"opaque","output_format":"png","usage":USAGE()}),
                json!({"type":"image_generation.completed","b64_json":s,"created_at":1700000000,"size":"1024x1024","quality":"high",
                    "background":"opaque","output_format":"png","usage":USAGE()}),
            ]),
            Delivery::Base64,
            json!({"created":1700000000,"background":"opaque","output_format":"png","quality":"high","size":"1024x1024",
                "usage":USAGE(),"data":[{"b64_json":f},{"b64_json":s}]}),
        ),
        (
            "Codex tool events",
            Wire::Codex,
            BodyMode::Streaming,
            codex_events(f, s),
            Delivery::Base64,
            expected_pair,
        ),
    ]
}

fn codex_events(first_b64: &str, second_b64: &str) -> Vec<u8> {
    sse(&[
        json!({"type":"response.created","response":{"created_at":1700000000}}),
        json!({"type":"response.in_progress","response":{}}),
        json!({"type":"response.image_generation_call.partial_image","partial_image_index":0,
            "partial_image_b64":"AAEC","output_format":"png"}),
        json!({"type":"response.output_item.done","item":{"id":"ig_1","type":"image_generation_call","status":"completed",
            "result":first_b64,"revised_prompt":"a cat","output_format":"png","size":"1024x1024","quality":"high","background":"opaque"}}),
        json!({"type":"response.output_item.done","item":{"id":"ig_2","type":"image_generation_call","status":"completed",
            "result":second_b64,"output_format":"png","size":"1024x1024","quality":"high","background":"opaque"}}),
        json!({"type":"response.completed","response":{"created_at":1700000000,
            "usage":{"input_tokens":5,"output_tokens":6,"total_tokens":11},
            "tool_usage":{"image_gen":USAGE()},"tools":[{"type":"image_generation","model":"gpt-image-2"}]}}),
    ])
}

fn optional_metadata_cases() -> Vec<DeliveryCase> {
    vec![
        // Null optional members are absent, as in the Images and xAI references (`url`,
        // `b64_json`, `revised_prompt`, `mime_type` and `created` are nullable).
        (
            "null optional members",
            Wire::Xai,
            BodyMode::Buffered,
            serde_json::to_vec(&json!({"created":null,"data":[{"url":"https://x/a.png","revised_prompt":null,
                "b64_json":null}]}))
            .unwrap(),
            Delivery::Url,
            json!({"created":0,"data":[{"url":"https://x/a.png"}]}),
        ),
        (
            "base64 without a media type is a data URL without one",
            Wire::Xai,
            BodyMode::Buffered,
            serde_json::to_vec(&json!({"created":1,"data":[{"b64_json":"AAEC"}]})).unwrap(),
            Delivery::Url,
            json!({"created":1,"data":[{"url":"data:;base64,AAEC"}]}),
        ),
        (
            "URL results keep the response settings",
            Wire::Xai,
            BodyMode::Buffered,
            serde_json::to_vec(&json!({"created":5,"size":"1024x1024","quality":"high","output_format":"png",
                "data":[{"url":"https://x/a.png","mime_type":"image/jpeg"}]}))
            .unwrap(),
            Delivery::Url,
            json!({"created":5,"output_format":"png","quality":"high","size":"1024x1024",
                "data":[{"url":"https://x/a.png","mime_type":"image/jpeg"}]}),
        ),
        (
            "settings come from the first result that has them",
            Wire::OpenAi,
            BodyMode::Buffered,
            serde_json::to_vec(&json!({"created":5,"data":[{"b64_json":"AAEC"},
                {"url":"https://x/a.png","size":"1024x1024"},{"url":"https://x/b.png","size":"512x512"}]}))
            .unwrap(),
            Delivery::Url,
            json!({"created":5,"size":"1024x1024",
                "data":[{"url":"data:;base64,AAEC"},{"url":"https://x/a.png"},{"url":"https://x/b.png"}]}),
        ),
        (
            "unknown members of a streamed image reach a client of the same protocol",
            Wire::OpenAi,
            BodyMode::Streaming,
            b"id: 42\nretry: 7\n: keep\nevent: image_generation.completed\ndata: {\"type\":\"image_generation.completed\",\"b64_json\":\"AAEC\",\"future\":1}\n\n".to_vec(),
            Delivery::Base64,
            json!({"created":0,"data":[{"b64_json":"AAEC","future":1}]}),
        ),
        (
            "xAI media type reaches a data URL",
            Wire::Xai,
            BodyMode::Buffered,
            serde_json::to_vec(&json!({"created":1,"data":[{"b64_json":"AAEC","mime_type":"image/jpeg"}]})).unwrap(),
            Delivery::Url,
            json!({"created":1,"data":[{"url":"data:image/jpeg;base64,AAEC","mime_type":"image/jpeg"}]}),
        ),
    ]
}

fn codex_creation_cases() -> Vec<DeliveryCase> {
    vec![
        (
            "Codex creation time from the first event, and a call without a result yet",
            Wire::Codex,
            BodyMode::Streaming,
            sse(&[
                json!({"type":"response.created","response":{"created_at":1700000003}}),
                json!({"type":"response.output_item.done","item":{"type":"image_generation_call","result":null}}),
                json!({"type":"response.output_item.done","item":{"type":"image_generation_call","result":"AAEC"}}),
                json!({"type":"response.completed","response":{}}),
            ]),
            Delivery::Base64,
            json!({"created":1700000003,"data":[{"b64_json":"AAEC"}]}),
        ),
        (
            "a later creation time reaches the client",
            Wire::Codex,
            BodyMode::Streaming,
            sse(&[
                json!({"type":"response.image_generation_call.partial_image","partial_image_index":0,"partial_image_b64":"AAEC"}),
                json!({"type":"response.output_item.done","item":{"type":"image_generation_call","result":"AAEC"}}),
                json!({"type":"response.completed","response":{"created_at":1700000009}}),
            ]),
            Delivery::Base64,
            json!({"created":1700000009,"data":[{"b64_json":"AAEC"}]}),
        ),
    ]
}

type SourceRecord = (&'static str, &'static str, &'static str, Value);
type SourceCase = (&'static str, Wire, Vec<(&'static str, Value)>, Vec<SourceRecord>);

pub(super) fn assert_source_metadata() {
    // Source metadata and opaque members stay attached to the image occurrence, even when
    // Codex delays results until the usage-bearing completion event.
    let mut cases = result_source_cases();
    cases.extend(preview_and_completion_source_cases());
    for (label, wire, events, expected) in cases {
        let comment = "keep".repeat(4_000);
        let mut body = Vec::new();
        for (id, event) in events {
            body.extend_from_slice(format!("id: {id}\nretry: 7\n: {comment}\n").as_bytes());
            body.extend(sse(&[event]));
        }
        for chunk in [body.len(), 1] {
            let result = run(wire, BodyMode::Streaming, &body, chunk, Format::Json, Delivery::Base64);
            result.ingress.as_ref().unwrap_or_else(|e| panic!("{label}: {e}"));
            result.egress.as_ref().unwrap_or_else(|e| panic!("{label}: {e}"));
            let actual: Vec<_> = records(&result.canonical)
                .into_iter()
                .filter(|(name, value)| {
                    name == "x_ck.operation"
                        || (name == "x_ck.media.start" && !value["attributes"]["partial_image_index"].is_null())
                })
                .map(|(name, value)| (name, value["x_ck"]["source"].clone(), value["x_ck"]["original"].clone()))
                .collect();
            let protocol = if wire == Wire::Codex { "codex" } else { "openai-images" };
            let expected_records: Vec<_> = expected
                .iter()
                .map(|(name, id, event, original)| {
                    (
                        name.to_string(),
                        if id.is_empty() {
                            Value::Null
                        } else {
                            json!({"protocol":protocol,"sse":[
                                {"name":"id","value":id,"comment":false},
                                {"name":"retry","value":"7","comment":false},
                                {"name":"","value":comment,"comment":true},
                                {"name":"event","value":event,"comment":false}
                            ]})
                        },
                        original.clone(),
                    )
                })
                .collect();
            assert_eq!(actual, expected_records, "{label}, chunk {chunk}");
            let expected_drops: Vec<_> = expected
                .iter()
                .flat_map(|(_, id, _, original)| {
                    (!id.is_empty())
                        .then_some("SSE id, retry and comment fields")
                        .into_iter()
                        .chain(std::iter::repeat_n(
                            "members of another protocol",
                            if wire == Wire::Codex {
                                original.as_array().map_or(0, Vec::len)
                            } else {
                                0
                            },
                        ))
                })
                .collect();
            assert_eq!(result.dropped, expected_drops, "{label}, chunk {chunk}");
        }
    }
}

fn result_source_cases() -> Vec<SourceCase> {
    vec![
        (
            "OpenAI result",
            Wire::OpenAi,
            vec![(
                "42",
                json!({"type":"image_generation.completed","b64_json":"AAEC","future":1}),
            )],
            vec![(
                "x_ck.operation",
                "42",
                "image_generation.completed",
                json!([{"protocol":"openai-images","pointer":"/future","value":1}]),
            )],
        ),
        (
            "Codex delayed results",
            Wire::Codex,
            vec![
                (
                    "42",
                    json!({"type":"response.output_item.done","future":{"nested":[1,null]},
                    "item":{"type":"image_generation_call","result":"AAEC","item/extra~":{"v":2}}}),
                ),
                (
                    "43",
                    json!({"type":"response.output_item.done","future":3,
                    "item":{"type":"image_generation_call","result":"QUJD","item_extra":4}}),
                ),
                ("99", json!({"type":"response.completed","response":{}})),
            ],
            vec![
                (
                    "x_ck.operation",
                    "42",
                    "response.output_item.done",
                    json!([
                        {"protocol":"codex","pointer":"/future","value":{"nested":[1,null]}},
                        {"protocol":"codex","pointer":"/item/item~1extra~0","value":{"v":2}}
                    ]),
                ),
                (
                    "x_ck.operation",
                    "43",
                    "response.output_item.done",
                    json!([
                        {"protocol":"codex","pointer":"/future","value":3},
                        {"protocol":"codex","pointer":"/item/item_extra","value":4}
                    ]),
                ),
            ],
        ),
    ]
}

fn preview_and_completion_source_cases() -> Vec<SourceCase> {
    vec![
        (
            "Codex preview",
            Wire::Codex,
            vec![
                (
                    "9",
                    json!({"type":"response.image_generation_call.partial_image",
                    "partial_image_b64":"QUJD","future":{"nested":[1,null]}}),
                ),
                (
                    "42",
                    json!({"type":"response.output_item.done",
                    "item":{"type":"image_generation_call","result":"AAEC"}}),
                ),
                ("99", json!({"type":"response.completed","response":{}})),
            ],
            vec![
                (
                    "x_ck.media.start",
                    "9",
                    "response.image_generation_call.partial_image",
                    json!([
                        {"protocol":"codex","pointer":"/future","value":{"nested":[1,null]}}
                    ]),
                ),
                ("x_ck.operation", "42", "response.output_item.done", Value::Null),
            ],
        ),
        (
            "Codex completion output",
            Wire::Codex,
            vec![(
                "99",
                json!({"type":"response.completed","response":{"output":[
                    {"type":"message"},
                    {"type":"image_generation_call","result":"AAEC","item_extra":{"v":2}}
                ]}}),
            )],
            vec![(
                "x_ck.operation",
                "99",
                "response.completed",
                json!([
                    {"protocol":"codex","pointer":"/response/output/1/item_extra","value":{"v":2}}
                ]),
            )],
        ),
        (
            "Codex completion shares source fields across many images",
            Wire::Codex,
            vec![(
                "99",
                json!({"type":"response.completed","response":{"output":
                    vec![json!({"type":"image_generation_call","result":"AAEC"}); 50]
                }}),
            )],
            std::iter::once(("x_ck.operation", "99", "response.completed", Value::Null))
                .chain(std::iter::repeat_n(("x_ck.operation", "", "", Value::Null), 49))
                .collect(),
        ),
    ]
}

pub(super) fn assert_preview_field_drops() {
    // A preview has no `image.result`: its media carries the SSE record. A bare event name is the
    // grammar's own and reports nothing, an `id` alone does.
    for (wire, dropped) in [
        (
            &b"id: 9\nevent: image_generation.partial_image\ndata: {\"type\":\"image_generation.partial_image\",\"b64_json\":\"AAEC\"}\n\n\
                event: image_generation.completed\ndata: {\"type\":\"image_generation.completed\",\"b64_json\":\"AAEC\"}\n\n"[..],
            vec!["SSE id, retry and comment fields"],
        ),
        (
            &b"event: image_generation.completed\ndata: {\"type\":\"image_generation.completed\",\"b64_json\":\"AAEC\"}\n\n"[..],
            vec![],
        ),
    ] {
        let result = run(Wire::OpenAi, BodyMode::Streaming, wire, 3, Format::Json, Delivery::Base64);
        result.egress.as_ref().unwrap();
        assert_eq!(result.dropped, dropped);
        if !dropped.is_empty() {
            let start = records(&result.canonical)
                .into_iter()
                .find(|(name, _)| name == "x_ck.media.start")
                .unwrap()
                .1;
            assert_eq!(start["x_ck"]["source"]["sse"][0]["name"], "id");
        }
    }
}

pub(super) fn assert_xai_storage_members() {
    // xAI's Images API extends OpenAI's on the same endpoints, so its members reach the client
    // (X19): the media type, the stored file and a storage failure of each image.
    let xai =
        br#"{"data":[{"b64_json":"AAEC","mime_type":"image/png","file_output":{"file_id":"f1"},"storage_error":null},
        {"url":"https://x/b.png","mime_type":"image/webp","storage_error":"upload failed"}],"future":1}"#;
    let started = ck_provider::codec::unix_now();
    let mut result = run(Wire::Xai, BodyMode::Buffered, xai, 7, Format::Json, Delivery::Base64);
    result.egress.as_ref().unwrap();
    result.client = timeless(&result.client, started);
    assert_eq!(
        client_json(&result),
        json!({"created":0,"future":1,"data":[
            {"b64_json":"AAEC","mime_type":"image/png","file_output":{"file_id":"f1"},"storage_error":null},
            {"url":"https://x/b.png","mime_type":"image/webp","storage_error":"upload failed"}]})
    );
    assert!(result.dropped.is_empty(), "{:?}", result.dropped);
}
