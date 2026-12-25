use super::*;

#[test]
fn audio_data_reaches_client_before_finish_with_one_lifetime() {
    let mut mapped = Mapped::new();
    let mut ingress = codec::chat::response::Ingress::new(
        &mut mapped.writer,
        &mapped.store,
        identity(Direction::Response),
        Operation::Generate,
        BodyMode::Streaming,
        1_000_000,
    )
    .unwrap();
    let mut reader = mapped.store.reader(mapped.writer.id(), 0).unwrap();
    let mut egress = ck_translate::chat::egress::Egress::new(
        &mut mapped.writer,
        identity(Direction::Response),
        Operation::Generate,
        BodyMode::Streaming,
        false,
        |_| {},
    )
    .unwrap();
    let mut output = Vec::new();
    for (index, audio) in [
        json!({"data":"AQID","transcript":"he"}),
        json!({"id":"late","data":"BA==","transcript":"llo","format":"wav"}),
    ]
    .iter()
    .enumerate()
    {
        let event = json!({"choices":[{"index":7,"delta":{"audio":audio}}]});
        ingress
            .advance(&mut mapped.writer, format!("data: {event}\n\n").as_bytes())
            .unwrap();
        while let Poll::Ready(Some(ck_stream::Read::Record(lease))) = reader.try_next() {
            egress
                .advance(&mut mapped.writer, lease, |lease| {
                    output.extend(crate::bytes(&lease));
                    Ok(())
                })
                .unwrap();
        }
        assert!(String::from_utf8_lossy(&output).contains(if index == 0 { "AQID" } else { "BA==" }));
        assert!(!String::from_utf8_lossy(&mapped.output(&mapped.writer)).contains("event: x_ck.media.end"));
    }
    ingress
        .advance(
            &mut mapped.writer,
            b"data: {\"choices\":[{\"index\":7,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        )
        .unwrap();
    ingress.finish(&mut mapped.writer).unwrap();
    let canonical = String::from_utf8(mapped.output(&mapped.writer)).unwrap();
    assert_eq!(canonical.matches("event: x_ck.media.start\n").count(), 1);
    assert_eq!(canonical.matches("event: x_ck.media.end\n").count(), 1);
    assert!(canonical.contains("\"offset\":3"));
    while let Poll::Ready(Some(ck_stream::Read::Record(lease))) = reader.try_next() {
        egress
            .advance(&mut mapped.writer, lease, |lease| {
                output.extend(crate::bytes(&lease));
                Ok(())
            })
            .unwrap();
    }
    egress.finish().unwrap();
    assert_eq!(String::from_utf8_lossy(&output).matches("AQID").count(), 1);
}

#[test]
fn sparse_interleaved_audio_binds_late_identity_and_exact_cumulative_positions() {
    use base64::Engine;
    let events = [
        json!({"choices":[{"index":7,"delta":{"audio":{"data":"AQ","transcript":"a"}}},{"index":3,"delta":{"audio":{"data":"BAUG","id":"same","format":"wav"}}}]}),
        json!({"choices":[{"index":3,"delta":{"audio":{"id":"same","format":"wav","expires_at":1}}},{"index":7,"delta":{"audio":{"data":"ID","id":"same","format":"wav","transcript":"b"}}}]}),
        json!({"choices":[{"index":7,"delta":{"audio":{"data":"Bw==","id":"same","format":"wav","expires_at":2}},"finish_reason":"stop"},{"index":3,"delta":{},"finish_reason":"stop"}]}),
    ];
    let wire = events.iter().map(|e| format!("data: {e}\n\n")).collect::<String>() + "data: [DONE]\n\n";
    for mode in [BodyMode::Streaming, BodyMode::Buffered] {
        let (output, canonical) = crate::response(wire.as_bytes(), BodyMode::Streaming, mode);
        let starts: Vec<_> = canonical.iter().filter(|e| e["encoding"] == "base64").collect();
        assert_eq!(starts.len(), 2);
        assert_ne!(starts[0]["x_ck"]["media_id"], starts[1]["x_ck"]["media_id"]);
        for (choice, expected, transcript) in [(7, vec![1, 2, 3, 7], "ab"), (3, vec![4, 5, 6], "")] {
            let start = starts.iter().find(|e| e["x_ck"]["choice_index"] == choice).unwrap();
            let id = &start["x_ck"]["media_id"];
            let records: Vec<_> = canonical.iter().filter(|e| &e["x_ck"]["media_id"] == id).collect();
            let mut bytes = Vec::new();
            for (index, data) in records.iter().filter(|e| e["bytes"].is_string()).enumerate() {
                assert_eq!(data["index"], index);
                assert_eq!(data["offset"], bytes.len());
                bytes.extend(
                    base64::engine::general_purpose::STANDARD
                        .decode(data["bytes"].as_str().unwrap())
                        .unwrap(),
                );
            }
            assert_eq!(bytes, expected);
            let ends: Vec<_> = records.iter().filter(|e| e["status"] == "completed").collect();
            assert_eq!(ends.len(), 1);
            assert_eq!(ends[0]["bytes"], expected.len());
            let projected: Vec<serde_json::Value> = if mode == BodyMode::Buffered {
                vec![serde_json::from_slice::<serde_json::Value>(&output).unwrap()]
            } else {
                String::from_utf8_lossy(&output)
                    .lines()
                    .filter_map(|l| l.strip_prefix("data: "))
                    .filter(|l| *l != "[DONE]")
                    .map(|l| serde_json::from_str(l).unwrap())
                    .collect()
            };
            let audio: Vec<_> = projected
                .iter()
                .flat_map(|v| v["choices"].as_array().unwrap())
                .filter(|c| c["index"] == choice)
                .filter_map(|c| c[if mode == BodyMode::Buffered { "message" } else { "delta" }].get("audio"))
                .collect();
            let bytes: Vec<u8> = audio
                .iter()
                .filter_map(|a| a["data"].as_str())
                .flat_map(|s| base64::engine::general_purpose::STANDARD.decode(s).unwrap())
                .collect();
            assert_eq!(bytes, expected);
            assert_eq!(
                audio
                    .iter()
                    .filter_map(|a| a["transcript"].as_str())
                    .collect::<String>(),
                transcript
            );
            assert!(audio.iter().any(|a| a["id"] == "same" && a["format"] == "wav"));
            assert!(audio.iter().any(|a| a["expires_at"] == if choice == 7 { 2 } else { 1 }));
        }
    }
}

#[test]
fn audio_contradictions_truncation_and_provider_errors_never_close_successfully() {
    for suffix in [
        "data: {\"choices\":[{\"index\":7,\"delta\":{\"audio\":{\"id\":\"other\"}}}]}\n\n",
        "data: {\"choices\":[{\"index\":7,\"delta\":{\"audio\":{\"format\":\"mp3\"}}}]}\n\n",
        "data: {\"choices\":[{\"index\":7,\"delta\":{\"audio\":{\"codec\":\"other\"}}}]}\n\n",
        "data: {\"choices\":[{\"index\":7,\"delta\":{\"audio\":{\"sample_rate\":48000}}}]}\n\n",
        "data: {\"choices\":[{\"index\":7,\"delta\":{\"audio\":{\"channels\":2}}}]}\n\n",
        "data: {\"choices\":[{\"index\":7,\"delta\":{\"audio\":{\"data\":\"AQ\"}},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"choices\":[]}",
        "data: {\"error\":{\"message\":\"secret-provider-detail\"}}\n\n",
        "event: error\ndata: {\"message\":\"secret-provider-detail\"}\n\n",
    ] {
        for mode in [BodyMode::Streaming, BodyMode::Buffered] {
            let mut mapped = Mapped::new();
            let mut ingress = codec::chat::response::Ingress::new(
                &mut mapped.writer,
                &mapped.store,
                identity(Direction::Response),
                Operation::Generate,
                BodyMode::Streaming,
                1_000_000,
            )
            .unwrap();
            ingress.advance(&mut mapped.writer, b"data: {\"choices\":[{\"index\":7,\"delta\":{\"audio\":{\"data\":\"AQID\",\"id\":\"a\",\"format\":\"wav\",\"codec\":\"pcm\",\"sample_rate\":24000,\"channels\":1}}}]}\n\n").unwrap();
            assert!(
                ingress
                    .advance(&mut mapped.writer, suffix.as_bytes())
                    .and_then(|()| ingress.finish(&mut mapped.writer))
                    .is_err()
            );
            let canonical = String::from_utf8(mapped.output(&mapped.writer)).unwrap();
            for name in ["media.end", "item.end", "done"] {
                assert!(!canonical.contains(&format!("event: x_ck.{name}\n")), "{suffix}");
            }
            assert_eq!(canonical.matches("event: x_ck.error\n").count(), 1);
            let mut reader = mapped.store.reader(mapped.writer.id(), 0).unwrap();
            let mut egress = ck_translate::chat::egress::Egress::new(
                &mut mapped.writer,
                identity(Direction::Response),
                Operation::Generate,
                mode,
                false,
                |_| {},
            )
            .unwrap();
            let mut output = Vec::new();
            while let Poll::Ready(Some(ck_stream::Read::Record(lease))) = reader.try_next() {
                egress
                    .advance(&mut mapped.writer, lease, |lease| {
                        output.extend(crate::bytes(&lease));
                        Ok(())
                    })
                    .unwrap();
            }
            egress.finish().unwrap();
            let text = String::from_utf8(output).unwrap();
            assert!(text.contains("\"error\""));
            assert!(!text.contains("[DONE]"));
            assert!(!text.contains("secret-provider-detail"));
            if mode == BodyMode::Buffered {
                assert!(
                    serde_json::from_str::<serde_json::Value>(&text)
                        .unwrap()
                        .get("choices")
                        .is_none()
                );
            }
        }
    }
}
