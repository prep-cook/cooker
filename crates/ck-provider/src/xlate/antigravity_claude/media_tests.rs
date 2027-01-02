use super::convert;
use serde_json::{Value, json};

fn request(content: Value) -> Result<Vec<u8>, crate::xlate::Error> {
    let raw = json!({"messages":[{"role":"user","content":content}]});
    convert("gemini-3-flash", raw.to_string().as_bytes())
}

fn assert_turn(content: Value, parts: Value) {
    let out = request(content).unwrap();
    let got: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(got["request"]["contents"], json!([{"role":"user","parts":parts}]));
}

#[test]
fn ag_media_messages_text_documents_keep_position_and_metadata() {
    assert_turn(
        json!([
            {"type":"text","text":"Before"},
            {"type":"document","context":"Context","title":"Title",
             "source":{"type":"text","media_type":"text/plain","data":"Line 1\nLine 2"}},
            {"type":"document","source":{"type":"text","media_type":"text/plain","data":"No metadata"}},
            {"type":"text","text":"After"}
        ]),
        json!([{"text":"Before"},{"text":"Title"},{"text":"Context"},{"text":"Line 1\nLine 2"},
               {"text":"No metadata"},{"text":"After"}]),
    );
}

#[test]
fn ag_media_messages_content_documents_keep_text_and_image_order() {
    assert_turn(
        json!([
            {"type":"document","source":{"type":"content","content":"String document"}},
            {"type":"document","source":{"type":"content","content":[
                {"type":"text","text":"Before"},
                {"type":"image","source":{"type":"base64","media_type":"image/png","data":"AA=="}},
                {"type":"image","source":{"type":"url","url":"https://images.example.invalid/b.jpg"}},
                {"type":"text","text":"After"}
            ]}}
        ]),
        json!([{"text":"String document"},{"text":"Before"},
               {"inlineData":{"mimeType":"image/png","data":"AA=="}},
               {"file_data":{"mime_type":"image/jpeg","file_uri":"https://images.example.invalid/b.jpg"}},
               {"text":"After"}]),
    );
}

#[test]
fn ag_media_messages_addresses_keep_an_attachment_only_turn_alive() {
    assert_turn(
        json!([
            {"type":"image","source":{"type":"url","url":"https://images.example.invalid/render","media_type":"image/webp"}},
            {"type":"document","source":{"type":"url","url":"http://docs.example.invalid/a.pdf"}},
            {"type":"document","source":{"type":"url","url":"https://docs.example.invalid/download","media_type":"application/pdf"}},
            {"type":"container_upload","file_id":"file-1"}
        ]),
        json!([
            {"file_data":{"mime_type":"image/webp","file_uri":"https://images.example.invalid/render"}},
            {"file_data":{"mime_type":"application/pdf","file_uri":"http://docs.example.invalid/a.pdf"}},
            {"file_data":{"mime_type":"application/pdf","file_uri":"https://docs.example.invalid/download"}}
        ]),
    );
}

#[test]
fn ag_media_messages_tool_result_addresses_go_in_parts() {
    let text_doc = json!({"type":"document","source":{"type":"text","media_type":"text/plain","data":"Result"}});
    assert_turn(
        json!([{"type":"tool_result","tool_use_id":"lookup","content":[
            {"type":"image","source":{"type":"url","url":"https://images.example.invalid/render"}},
            text_doc,
            {"type":"document","source":{"type":"url","url":"https://docs.example.invalid/a.pdf"}}
        ]}]),
        json!([{"functionResponse":{"id":"lookup","name":"lookup","response":{"result":text_doc},"parts":[
            {"file_data":{"mime_type":"image/png","file_uri":"https://images.example.invalid/render"}},
            {"file_data":{"mime_type":"application/pdf","file_uri":"https://docs.example.invalid/a.pdf"}}
        ]}}]),
    );
}

#[test]
fn ag_media_messages_refuses_an_emptied_turn() {
    for (block, kind) in [
        (
            json!({"type":"image","source":{"type":"url","url":"ftp://images.example.invalid/a.png"}}),
            "image",
        ),
        (
            json!({"type":"document","source":{"type":"text","media_type":"text/plain","data":"  "}}),
            "document",
        ),
        (
            json!({"type":"document","source":{"type":"content","content":[]}}),
            "document",
        ),
        (
            json!({"type":"document","source":{"type":"file","file_id":"file-1"}}),
            "document",
        ),
        (
            json!({"type":"container_upload","file_id":"file-1"}),
            "container_upload",
        ),
    ] {
        let err = request(json!([{"type":"text","text":"  "},block])).unwrap_err();
        assert_eq!(err.0, format!("unsupported content part: {kind}"));
    }
}
