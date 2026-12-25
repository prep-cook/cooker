//! Image JSON request encoding, refusals and multipart data URL validation.

use super::*;
use ck_provider::codec::images::{Decoder, Mode};

fn decode(
    mapped: &mut Mapped,
    mode: Mode,
    raw: &[u8],
    chunk: usize,
) -> Result<ck_provider::codec::document::Document, u16> {
    let mut decoder = Decoder::new(&mut mapped.writer, mode, raw.len() as u64).map_err(|e| e.status())?;
    for part in raw.chunks(chunk) {
        decoder.advance(&mut mapped.writer, part).map_err(|e| e.status())?;
    }
    decoder.finish(&mut mapped.writer).map_err(|e| e.status())
}

fn destination(label: &str) -> Destination<'static> {
    match label {
        "openai" => Destination::OpenAi,
        "xai" => Destination::Xai,
        "codex" => Destination::Codex("gpt-5.4-mini"),
        "openai form" => Destination::OpenAiForm("cooker-images-boundary-0123456789abcdef"),
        other => panic!("destination {other}"),
    }
}

const PNG: &str = "data:image/png;base64,AAEC";

// (mode, wire request, destination, expected upstream body or the refusal)
type EncodingCase = (Mode, Value, &'static str, Result<Value, ()>);

#[test]
fn image_requests_encode_for_each_destination_or_are_refused() {
    let edit = json!({"model":"gpt-image-2","prompt":"hat","images":[{"image_url":PNG},{"file_id":"file-1"}],
        "mask":{"image_url":PNG},"input_fidelity":"high","size":"auto"});
    let mut cases = native_and_reference_cases(&edit);
    cases.extend(geometry_and_nullable_cases());
    cases.extend(edit_mask_and_codex_cases(&edit));
    cases.extend(deferred_encoding_cases());
    assert_encoded_cases(cases);
}

fn codex_tool(action: &str, extra: Value) -> Value {
    let mut tool = json!({"type":"image_generation","action":action,"model":"gpt-image-2"});
    tool.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    tool
}

fn codex(tool: Value, content: Vec<Value>) -> Value {
    json!({
        "instructions":"","stream":true,"reasoning":{"effort":"medium","summary":"auto"},
        "parallel_tool_calls":true,"include":["reasoning.encrypted_content"],"model":"gpt-5.4-mini",
        "store":false,"tool_choice":{"type":"image_generation"},"tools":[tool],
        "input":[{"type":"message","role":"user","content":content}]
    })
}

fn native_and_reference_cases(edit: &Value) -> Vec<EncodingCase> {
    let generation = json!({"model":"gpt-image-2","prompt":"a cat","n":1,"size":"1024x1024","quality":"high",
        "background":"opaque","output_format":"webp","output_compression":80,"moderation":"low",
        "partial_images":2,"stream":true,"response_format":"b64_json","user":"u","future":{"a/b":[null,1]},
        "x_ck":{"seq":9}});
    let single = json!({"prompt":"hat","images":[{"image_url":PNG}],"response_format":"url"});
    let xai = json!({"model":"grok-imagine","prompt":"a cat","n":2,"response_format":"url","aspect_ratio":"16:9","resolution":"2k"});
    vec![
        (Mode::Generate, generation.clone(), "openai", Ok(generation.clone())),
        (Mode::Edit, edit.clone(), "openai", Ok(edit.clone())),
        (Mode::Generate, xai.clone(), "xai", Ok(xai.clone())),
        (Mode::Generate, xai.clone(), "openai", Err(())),
        (Mode::Generate, generation.clone(), "xai", Err(())),
        (
            Mode::Edit,
            single.clone(),
            "xai",
            Ok(json!({"prompt":"hat","response_format":"url","image":{"type":"image_url","url":PNG}})),
        ),
        (
            Mode::Edit,
            json!({"prompt":"hat","images":[{"image_url":PNG},{"file_id":"f","image_url":null}]}),
            "xai",
            Ok(
                json!({"prompt":"hat","response_format":"b64_json","images":[{"type":"image_url","url":PNG},{"file_id":"f"}]}),
            ),
        ),
        (
            Mode::Edit,
            json!({"prompt":"hat","image":{"url":"https://x/a.png","type":"image_url"}}),
            "openai",
            Ok(json!({"prompt":"hat","images":[{"image_url":"https://x/a.png","type":"image_url"}]})),
        ),
        (
            Mode::Edit,
            json!({"prompt":"hat","images":[{"file_id":"f","image_url":null},{"url":"https://x/b.png"}]}),
            "openai",
            Ok(json!({"prompt":"hat","images":[{"file_id":"f"},{"image_url":"https://x/b.png"}]})),
        ),
        (
            Mode::Edit,
            json!({"prompt":"hat","image":{"url":"https://x/a.png"}}),
            "xai",
            Ok(
                json!({"prompt":"hat","response_format":"b64_json","image":{"type":"image_url","url":"https://x/a.png"}}),
            ),
        ),
        (
            Mode::Edit,
            json!({"prompt":"hat","images":[{"url":"https://x/a.png"}]}),
            "codex",
            Ok(codex(
                codex_tool("edit", json!({})),
                vec![
                    json!({"type":"input_text","text":"hat"}),
                    json!({"type":"input_image","image_url":"https://x/a.png"}),
                ],
            )),
        ),
    ]
}

fn geometry_and_nullable_cases() -> Vec<EncodingCase> {
    vec![
        // xAI: `stream` only selects the client's delivery, `user` is a documented xAI member; a
        // generation names its format, ratio and resolution as the old path did.
        (
            Mode::Generate,
            json!({"model":"grok-imagine-image","prompt":"a cat","stream":true,"user":"u"}),
            "xai",
            Ok(
                json!({"model":"grok-imagine-image","prompt":"a cat","response_format":"b64_json","aspect_ratio":"1:1",
                "resolution":"1k","user":"u"}),
            ),
        ),
        // xAI keeps every documented ratio and resolution (X17), reads an OpenAI `size` as the ratio
        // and resolution it names, and refuses what it does not document.
        (
            Mode::Generate,
            json!({"prompt":"p","aspect_ratio":"19.5:9","resolution":"1.5k"}),
            "xai",
            Ok(json!({"prompt":"p","response_format":"b64_json","aspect_ratio":"19.5:9","resolution":"1.5k"})),
        ),
        (
            Mode::Generate,
            json!({"prompt":"p","size":"2048x2048","response_format":"URL"}),
            "xai",
            Ok(json!({"prompt":"p","response_format":"url","aspect_ratio":"1:1","resolution":"2k"})),
        ),
        (
            Mode::Edit,
            json!({"prompt":"p","size":"1792x1024","image":{"url":"https://x/a.png"}}),
            "xai",
            Ok(json!({"prompt":"p","response_format":"b64_json","aspect_ratio":"16:9",
                "image":{"type":"image_url","url":"https://x/a.png"}})),
        ),
        (
            Mode::Generate,
            json!({"prompt":"p","size":"1920x1080"}),
            "xai",
            Ok(json!({"prompt":"p","response_format":"b64_json","aspect_ratio":"16:9","resolution":"2k"})),
        ),
        (
            Mode::Edit,
            json!({"prompt":"p","size":"1080x1920","image":{"url":"https://x/a.png"}}),
            "xai",
            Ok(
                json!({"prompt":"p","response_format":"b64_json","aspect_ratio":"9:16","resolution":"2k",
                "image":{"type":"image_url","url":"https://x/a.png"}}),
            ),
        ),
        (
            Mode::Generate,
            json!({"prompt":"p","aspect_ratio":"7:3"}),
            "xai",
            Err(()),
        ),
        (Mode::Generate, json!({"prompt":"p","resolution":"4k"}), "xai", Err(())),
        // Nullable members are absent (OpenAI `n`, `model`, `size`, `quality`; xAI `n`, `model`).
        (
            Mode::Generate,
            json!({"model":null,"prompt":"p","n":null,"stream":null,"size":null,"quality":null}),
            "openai",
            Ok(json!({"prompt":"p"})),
        ),
    ]
}

fn edit_mask_and_codex_cases(edit: &Value) -> Vec<EncodingCase> {
    vec![
        (Mode::Edit, edit.clone(), "xai", Err(())),
        (
            Mode::Generate,
            json!({"prompt":"a cat","quality":"low","stream":true,"partial_images":1,"future":1}),
            "codex",
            Ok(codex(
                codex_tool("generate", json!({"quality":"low","partial_images":1})),
                vec![json!({"type":"input_text","text":"a cat"})],
            )),
        ),
        (
            Mode::Edit,
            edit.clone(),
            "codex",
            Ok(codex(
                codex_tool(
                    "edit",
                    json!({"size":"auto","input_fidelity":"high","input_image_mask":{"image_url":PNG}}),
                ),
                vec![
                    json!({"type":"input_text","text":"hat"}),
                    json!({"type":"input_image","image_url":PNG}),
                    json!({"type":"input_image","file_id":"file-1"}),
                ],
            )),
        ),
        (Mode::Generate, json!({"prompt":"x","n":2}), "codex", Err(())),
        (Mode::Generate, json!({"prompt":"x","style":"vivid"}), "codex", Err(())),
        (
            Mode::Generate,
            json!({"prompt":"x","input_fidelity":"high"}),
            "codex",
            Err(()),
        ),
    ]
}

fn deferred_encoding_cases() -> Vec<EncodingCase> {
    let mut cases = vec![
        // xAI deferred generation and storage (X16): the three controls follow `user` as sent, a
        // deferred job answers with URLs only, and `deferred: false` is the ordinary request.
        (
            Mode::Generate,
            json!({"prompt":"p","user":"u","deferred":true,"storage_options":{"bucket":"b","path":"p/"},
                "output":{"upload_urls":["https://u/1"]}}),
            "xai",
            Ok(
                json!({"prompt":"p","response_format":"url","aspect_ratio":"1:1","resolution":"1k","user":"u",
                "deferred":true,"storage_options":{"bucket":"b","path":"p/"},"output":{"upload_urls":["https://u/1"]}}),
            ),
        ),
        (
            Mode::Generate,
            json!({"prompt":"p","deferred":true,"response_format":"b64_json"}),
            "xai",
            Err(()),
        ),
        (
            Mode::Generate,
            json!({"prompt":"p","deferred":false,"stream":true}),
            "xai",
            Ok(
                json!({"prompt":"p","response_format":"b64_json","aspect_ratio":"1:1","resolution":"1k","deferred":false}),
            ),
        ),
    ];
    // Every other destination refuses each of them, nothing sent.
    for control in [
        json!({"deferred":true}),
        json!({"deferred":false}),
        json!({"storage_options":{"bucket":"b"}}),
        json!({"output":{"upload_urls":["https://u/1"]}}),
    ] {
        for label in ["openai", "openai form", "codex"] {
            let mut wire = json!({"prompt":"p"});
            wire.as_object_mut()
                .unwrap()
                .extend(control.as_object().unwrap().clone());
            cases.push((Mode::Generate, wire, label, Err(())));
        }
    }
    cases
}

fn assert_encoded_cases(cases: Vec<EncodingCase>) {
    for (mode, wire, label, expected) in cases {
        let raw = serde_json::to_vec_pretty(&wire).unwrap();
        for chunk in [1, raw.len()] {
            let mut mapped = Mapped::new();
            let doc = decode(&mut mapped, mode, &raw, chunk).unwrap();
            let result = ck_provider::codec::images::encode(&mut mapped.writer, &doc, destination(label));
            match &expected {
                Ok(expected) => {
                    let body: Value = serde_json::from_slice(&bytes(&result.unwrap())).unwrap();
                    assert_eq!(&body, expected, "{label} {wire}");
                }
                Err(()) => {
                    let error = result.err().unwrap_or_else(|| panic!("{label} accepted {wire}"));
                    assert!(matches!(error.error, Error::Unsupported), "{label} {wire}");
                    assert_eq!(error.status(), 400);
                }
            }
        }
    }
}

#[test]
fn image_request_rejections_produce_no_upstream_body() {
    assert_json_request_statuses();
    assert_form_data_url_statuses();
    let raw = br#"{"prompt":"p"}"#;
    let mut mapped = Mapped::new();
    let mut decoder = Decoder::new(&mut mapped.writer, Mode::Generate, raw.len() as u64 - 1).unwrap();
    let error = decoder.advance(&mut mapped.writer, raw).err().unwrap();
    assert_eq!(error.status(), 413);
    assert!(decoder.advance(&mut mapped.writer, b" ").is_err());
    assert!(decoder.finish(&mut mapped.writer).is_err());
}

fn assert_json_request_statuses() {
    let cases: &[(Mode, &str, u16)] = &[
        (Mode::Generate, r#"[]"#, 400),
        (Mode::Generate, r#"{}"#, 400),
        (Mode::Generate, r#"{"prompt":""}"#, 400),
        (Mode::Generate, r#"{"prompt":"p","n":0}"#, 400),
        (Mode::Generate, r#"{"prompt":"p","n":-1}"#, 400),
        (Mode::Generate, r#"{"prompt":"p","size":1024}"#, 400),
        (Mode::Generate, r#"{"prompt":"p","stream":"true"}"#, 400),
        (Mode::Generate, r#"{"prompt":"p","deferred":true,"stream":true}"#, 400),
        (Mode::Generate, r#"{"prompt":"p","deferred":"true"}"#, 400),
        (Mode::Generate, r#"{"prompt":"p","storage_options":"b"}"#, 400),
        (Mode::Generate, r#"{"prompt":"p","output":["https://u/1"]}"#, 400),
        (Mode::Generate, r#"{"prompt":"p","partial_images":-1}"#, 400),
        (Mode::Generate, r#"{"prompt":"p","images":[{"image_url":"u"}]}"#, 400),
        (Mode::Generate, r#"{"prompt":"p","prompt":"q"}"#, 400),
        (Mode::Generate, r#"{"prompt":"unfinished"#, 400),
        (Mode::Edit, r#"{"prompt":"p"}"#, 400),
        (Mode::Edit, r#"{"prompt":"p","images":[]}"#, 400),
        (Mode::Edit, r#"{"prompt":"p","images":[{}]}"#, 400),
        (Mode::Edit, r#"{"prompt":"p","images":{"image_url":"u"}}"#, 400),
        (Mode::Edit, r#"{"prompt":"p","image":[{"image_url":"u"}]}"#, 400),
        (
            Mode::Edit,
            r#"{"prompt":"p","image":{"image_url":"u"},"mask":"m"}"#,
            400,
        ),
        (Mode::Edit, r#"{"prompt":"p","image":{"image_url":"u"}}"#, 200),
        // Official shapes only: xAI `image`/`images` are objects of `url`/`image_url`/`file_id`,
        // `n` an integer; bare strings, nested `image_url` objects and `2.0` are not documented.
        (Mode::Generate, r#"{"prompt":null}"#, 400),
        (Mode::Generate, r#"{"prompt":"p","n":2.0}"#, 400),
        (
            Mode::Generate,
            r#"{"prompt":"p","n":null,"model":null,"stream":null}"#,
            200,
        ),
        (Mode::Edit, r#"{"prompt":"p","image":"https://x/a.png"}"#, 400),
        (Mode::Edit, r#"{"prompt":"p","images":["https://x/a.png"]}"#, 400),
        (
            Mode::Edit,
            r#"{"prompt":"p","images":[{"image_url":{"url":"u"}}]}"#,
            400,
        ),
        (
            Mode::Edit,
            r#"{"prompt":"p","image":{"url":"u"},"images":[{"url":"v"}]}"#,
            400,
        ),
        (
            Mode::Edit,
            r#"{"prompt":"p","images":[{"file_id":null,"image_url":"u"}]}"#,
            200,
        ),
        (Mode::Edit, r#"{"prompt":"p","images":[{"file_id":null}]}"#, 400),
        // A reference names one address (`url` or `image_url`, not both) or one file id.
        (
            Mode::Edit,
            r#"{"prompt":"p","images":[{"url":"u","image_url":"v"}]}"#,
            400,
        ),
        (
            Mode::Edit,
            r#"{"prompt":"p","images":[{"url":"u","file_id":"f"}]}"#,
            400,
        ),
    ];
    for &(mode, raw, status) in cases {
        for chunk in [1, raw.len()] {
            let mut mapped = Mapped::new();
            let got = decode(&mut mapped, mode, raw.as_bytes(), chunk)
                .map(|_| 200)
                .unwrap_or_else(|s| s);
            assert_eq!(got, status, "{raw}");
        }
    }
}

fn assert_form_data_url_statuses() {
    // A data URL becomes a form file only when it is one complete base64 payload: padding ends
    // it, and a media type and the `;base64` marker are present.
    for (reference, status) in [
        (json!({"image_url":"data:image/png;base64,AAEC"}), 200),
        (json!({"url":"data:image/png;base64,AAEC","filename":null}), 200),
        (json!({"image_url":"data:image/png;base64,AAA="}), 200),
        (json!({"image_url":"data:image/png;base64,AA==AAEC"}), 400),
        (json!({"image_url":"data:image/png;base64,AAE"}), 400),
        (json!({"image_url":"data:image/png,AAEC"}), 400),
        (json!({"image_url":"https://x/a.png"}), 400),
        (json!({"file_id":"f"}), 400),
    ] {
        let url = reference.to_string();
        let raw = serde_json::to_vec(&json!({"prompt":"p","images":[reference]})).unwrap();
        let mut mapped = Mapped::new();
        let doc = decode(&mut mapped, Mode::Edit, &raw, raw.len()).unwrap();
        let got = ck_provider::codec::images::encode(
            &mut mapped.writer,
            &doc,
            Destination::OpenAiForm("b".repeat(32).as_str()),
        )
        .map(|_| 200)
        .unwrap_or_else(|e| e.status());
        assert_eq!(got, status, "{url}");
    }
}
