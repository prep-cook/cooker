//! Image delivery, URL handling and framing across client forms.

use super::*;

fn now() -> u64 {
    ck_provider::codec::unix_now()
}

#[test]
fn streaming_clients_get_created_and_revised_prompt_from_buffered_and_streamed_results() {
    let data = image(40);
    let b = b64(&data);
    let buffered = serde_json::to_vec(&json!({"created":1700000002,"quality":"low","usage":USAGE(),
        "data":[{"b64_json":b,"revised_prompt":"revised"}]}))
    .unwrap();
    let streamed = sse(&[
        json!({"type":"image_generation.partial_image","partial_image_index":2,"b64_json":"AAEC","created_at":1700000002,"future":1}),
        json!({"type":"image_generation.completed","b64_json":b,"created_at":1700000002,"quality":"low","usage":USAGE()}),
    ]);
    let completed = json!({"type":"image_generation.completed","created_at":1700000002,"b64_json":b,"quality":"low","usage":USAGE()});
    for chunk in [buffered.len(), 1] {
        let result = run(
            Wire::OpenAi,
            BodyMode::Buffered,
            &buffered,
            chunk,
            Format::GenerationEvents,
            Delivery::Base64,
        );
        result.egress.as_ref().unwrap();
        let events = sse_events(&result.client);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "image_generation.completed");
        let mut expected = completed.clone();
        expected["revised_prompt"] = json!("revised");
        assert_eq!(
            events[0].1, expected,
            "L15: created and revised prompt reach emulated completed events"
        );
    }
    // No creation time at the source: the time the answer started is written.
    let started = now();
    let result = run(
        Wire::Xai,
        BodyMode::Buffered,
        &serde_json::to_vec(&json!({"data":[{"b64_json":"AAEC","revised_prompt":"r"}]})).unwrap(),
        3,
        Format::GenerationEvents,
        Delivery::Base64,
    );
    let events = sse_events(&result.client);
    let created = events[0].1["created_at"].as_u64().unwrap();
    assert!((started..=now()).contains(&created), "{created}");
    assert_eq!(
        events,
        vec![(
            "image_generation.completed".to_owned(),
            json!({"type":"image_generation.completed","created_at":created,"revised_prompt":"r","b64_json":"AAEC"})
        )]
    );
    for chunk in [streamed.len(), 1] {
        let result = run(
            Wire::OpenAi,
            BodyMode::Streaming,
            &streamed,
            chunk,
            Format::EditEvents,
            Delivery::Base64,
        );
        result.egress.as_ref().unwrap();
        let events = sse_events(&result.client);
        assert_eq!(
            events,
            vec![
                (
                    "image_edit.partial_image".to_owned(),
                    json!({"type":"image_edit.partial_image","partial_image_index":2,"created_at":1700000002,"b64_json":"AAEC","future":1})
                ),
                (
                    "image_edit.completed".to_owned(),
                    json!({"type":"image_edit.completed","created_at":1700000002,"b64_json":b,"quality":"low","usage":USAGE()})
                ),
            ]
        );
    }
}

#[test]
fn buffered_and_event_results_carry_the_same_image_bytes() {
    let data = image(200_000);
    let b = b64(&data);
    let buffered = serde_json::to_vec(&json!({"created":9,"output_format":"png","data":[{"b64_json":b}]})).unwrap();
    let streamed =
        sse(&[json!({"type":"image_generation.completed","b64_json":b,"created_at":9,"output_format":"png"})]);
    let from_buffered = run(
        Wire::OpenAi,
        BodyMode::Buffered,
        &buffered,
        4096,
        Format::Json,
        Delivery::Base64,
    );
    let from_events = run(
        Wire::OpenAi,
        BodyMode::Streaming,
        &streamed,
        4096,
        Format::Json,
        Delivery::Base64,
    );
    for result in [&from_buffered, &from_events] {
        result.ingress.as_ref().unwrap();
        result.egress.as_ref().unwrap();
        let json = client_json(result);
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(json["data"][0]["b64_json"].as_str().unwrap())
                .unwrap(),
            data
        );
    }
    assert_eq!(client_json(&from_buffered), client_json(&from_events));
    // The canonical media carries the exact bytes in records under the ceiling, after one start.
    let mut raw = Vec::new();
    let mut ids = std::collections::HashSet::new();
    for (name, record) in records(&from_events.canonical) {
        if name == "x_ck.data" {
            assert_eq!(record["offset"], raw.len());
            raw.extend(
                base64::engine::general_purpose::STANDARD
                    .decode(record["bytes"].as_str().unwrap())
                    .unwrap(),
            );
            ids.insert(record["x_ck"]["media_id"].as_str().unwrap().to_owned());
        }
    }
    assert_eq!(raw, data);
    assert_eq!(ids.len(), 1);
    assert_eq!(count(&from_events.canonical, "x_ck.media.end"), 1);
}

/// An OpenAI image event stream answered to a client that takes one JSON body.
fn streamed_json(input: &[u8], chunk: usize) -> Run {
    run(
        Wire::OpenAi,
        BodyMode::Streaming,
        input,
        chunk,
        Format::Json,
        Delivery::Base64,
    )
}

#[test]
fn urls_stay_urls_and_unknown_events_never_reach_the_client() {
    let url = serde_json::to_vec(&json!({"created":1,"data":[{"url":"https://example.invalid/a.png"}]})).unwrap();
    let result = run(
        Wire::OpenAi,
        BodyMode::Buffered,
        &url,
        5,
        Format::Json,
        Delivery::Base64,
    );
    result.ingress.unwrap();
    result.egress.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&result.client).unwrap();
    assert_eq!(body["data"], json!([{"url": "https://example.invalid/a.png"}]));

    let events = sse(&[
        json!({"type":"image_generation.future","x":1}),
        json!({"type":"image_generation.completed","b64_json":"AAEC"}),
    ]);
    let result = streamed_json(&events, 6);
    result.ingress.unwrap();
    result.egress.unwrap();
    assert_eq!(count(&result.canonical, "x_ck.opaque"), 1);
    let started = now();
    // `{name?, format, value}`, with the source's SSE fields in `X.source.sse`; text and
    // non-object data are opaque too, and a client never sees them.
    let wire = b"id: 7\nevent: image_generation.future\ndata: {\"type\":\"image_generation.future\",\"x\":1}\n\n\
        event: ping\ndata: hello\n\ndata: [1,2]\n\n\
        event: image_generation.completed\ndata: {\"type\":\"image_generation.completed\",\"b64_json\":\"AAEC\"}\n\n";
    let result = streamed_json(wire, 5);
    result.ingress.as_ref().unwrap();
    result.egress.as_ref().unwrap();
    let opaque: Vec<Value> = records(&result.canonical)
        .into_iter()
        .filter(|(name, _)| name == "x_ck.opaque")
        .map(|(_, record)| record)
        .collect();
    assert_eq!(opaque.len(), 3);
    assert_eq!(opaque[0]["name"], "image_generation.future");
    assert_eq!(opaque[0]["format"], "json");
    assert_eq!(opaque[0]["value"], json!({"type":"image_generation.future","x":1}));
    assert!(opaque[0].get("protocol").is_none());
    assert_eq!(opaque[0]["x_ck"]["source"]["sse"][0]["name"], "id");
    assert_eq!(
        (&opaque[1]["format"], &opaque[1]["value"]),
        (&json!("text"), &json!("hello"))
    );
    assert_eq!(
        (&opaque[2]["format"], &opaque[2]["value"]),
        (&json!("json"), &json!([1, 2]))
    );
    let body = client_json(&result);
    let created = body["created"].as_u64().unwrap();
    assert!(created >= started && created <= now(), "{created}");
    assert_eq!(body, json!({"created":created,"data":[{"b64_json":"AAEC"}]}));
    // Each event the client grammar cannot hold is reported without its content.
    assert_eq!(result.dropped, vec!["an event without an Images form"; 3]);
    assert_eq!(
        client_json(&streamed_json(&events, 6))["data"],
        json!([{"b64_json":"AAEC"}])
    );
}

#[test]
fn image_response_ingress_refuses_foreign_writers_and_unsupported_framings() {
    let mut mapped = Mapped::new();
    assert!(
        Ingress::new(
            &mut mapped.writer,
            identity(Direction::Request),
            Wire::OpenAi,
            BodyMode::Buffered,
            10
        )
        .is_err()
    );
    assert!(
        Ingress::new(
            &mut mapped.writer,
            identity(Direction::Response),
            Wire::Xai,
            BodyMode::Streaming,
            10
        )
        .is_err()
    );
    assert!(
        Ingress::new(
            &mut mapped.writer,
            identity(Direction::Response),
            Wire::Codex,
            BodyMode::Buffered,
            10
        )
        .is_err()
    );
    let mut other = Mapped::new();
    let mut ingress = Ingress::new(
        &mut mapped.writer,
        identity(Direction::Response),
        Wire::OpenAi,
        BodyMode::Buffered,
        10,
    )
    .unwrap();
    assert!(ingress.advance(&mut other.writer, b"{").is_err());
    assert!(matches!(
        ingress.advance(&mut mapped.writer, b"01234567890123"),
        Err(Error::EventTooLarge)
    ));
    assert!(matches!(ingress.advance(&mut mapped.writer, b"{"), Err(Error::Closed)));
}

#[test]
fn a_failed_codex_image_publishes_both_reports_before_its_error() {
    let response = json!({"tools":[{"type":"image_generation","model":"gpt-image-2"}],
        "usage":{"input_tokens":5,"output_tokens":6,"total_tokens":11},"tool_usage":{"image_gen":USAGE()}});
    let mut top_level = response.clone();
    top_level["type"] = json!("error");
    top_level["error"] = json!({"message":"m"});
    let finished = json!({"type":"response.output_item.done","item":{"type":"image_generation_call","result":"AAEC"}});
    for last in [
        json!({"type":"response.failed","response":response}),
        json!({"type":"response.incomplete","response":response}),
        json!({"type":"error","response":response}),
        top_level,
    ] {
        for events in [vec![last.clone()], vec![finished.clone(), last.clone()]] {
            let result = run(
                Wire::Codex,
                BodyMode::Streaming,
                &sse(&events),
                7,
                Format::GenerationEvents,
                Delivery::Base64,
            );
            assert!(result.ingress.is_err() && result.egress.is_err(), "{last}");
            assert!(result.client.is_empty(), "{last}");
            let records = records(&result.canonical);
            let names: Vec<_> = records.iter().map(|(name, _)| name.as_str()).collect();
            assert_eq!(
                names[names.len() - 3..],
                ["x_ck.usage", "x_ck.usage", "x_ck.error"],
                "{last}"
            );
            let [.., (_, model), (_, tool), _] = &records[..] else {
                unreachable!()
            };
            assert!(model.get("scope").is_none(), "{last}");
            assert_eq!(model["usage"]["total_tokens"], 11, "{last}");
            assert_eq!(tool["scope"], "tool:gpt-image-2", "{last}");
            assert_eq!(tool["usage"]["total_tokens"], USAGE()["total_tokens"], "{last}");
        }
    }
}

/// A later snapshot replaces an earlier one, so the last one published is what the stream is charged.
#[test]
fn the_largest_usage_report_of_an_image_stream_counts() {
    let total = |tokens: u64| json!({"input_tokens":1,"output_tokens":tokens - 1,"total_tokens":tokens});
    let parts = json!({"input_tokens":15,"output_tokens":25});
    for (case, reports, published) in [
        (
            "one total for each image",
            [total(30), total(30), total(30)],
            vec![total(30)],
        ),
        (
            "a total that grows, once without its sum",
            [total(30), parts.clone(), total(70)],
            vec![total(30), parts, total(70)],
        ),
        (
            "smaller ones after the largest",
            [total(70), total(30), total(40)],
            vec![total(70)],
        ),
    ] {
        let events = reports.map(|usage| json!({"type":"image_generation.completed","b64_json":"AAEC","usage":usage}));
        let result = run(
            Wire::OpenAi,
            BodyMode::Streaming,
            &sse(&events),
            4,
            Format::Json,
            Delivery::Url,
        );
        result.ingress.unwrap_or_else(|e| panic!("{case}: {e}"));
        let snapshots: Vec<_> = records(&result.canonical)
            .into_iter()
            .filter(|(name, _)| name == "x_ck.usage")
            .map(|(_, record)| record["usage"]["native"]["value"].clone())
            .collect();
        assert_eq!(snapshots, published, "{case}");
    }
}
