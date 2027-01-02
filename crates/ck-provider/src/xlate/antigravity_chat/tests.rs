use super::*;

const RESULT: &str = "functionResponse.response.result";

/// An assistant turn whose `calls` calls all have the ID `a`, and the response to it.
fn repeated_turn(calls: usize, response: &str) -> String {
    let call = r#"{"id":"a","type":"function","function":{"name":"f","arguments":"{}"}}"#;
    format!(
        r#"{{"role":"assistant","tool_calls":[{}]}},{{"role":"tool","tool_call_id":"a","content":"{response}"}}"#,
        vec![call; calls].join(",")
    )
}

/// Calls that repeat one ID take suffixes in order, and its response answers each of them.
#[test]
fn repeated_tool_call_ids_take_suffixes_and_the_same_response() {
    const CALLS: usize = 100_000;
    let body = format!(r#"{{"messages":[{}]}}"#, repeated_turn(CALLS, "r"));
    let out = convert("gemini-3-flash", body.as_bytes()).unwrap();
    let contents = gj::get(&out, "request.contents").array();
    let calls = contents[0].get("parts").array();
    assert_eq!(calls.len(), CALLS);
    assert_eq!(calls[0].get("functionCall.id").str(), "a");
    assert_eq!(calls[1].get("functionCall.id").str(), "a_1");
    assert_eq!(
        calls[CALLS - 1].get("functionCall.id").str(),
        format!("a_{}", CALLS - 1)
    );
    let responses = contents[1].get("parts").array();
    assert_eq!(responses.len(), CALLS);
    assert!(responses.iter().all(|part| part.get(RESULT).str() == "r"));
}

/// The first answer to an ID is free; the copies of all turns share one limit.
#[test]
fn copies_of_a_large_response_are_refused_past_the_limit() {
    const RESPONSE: usize = 1 << 20;
    const REFUSED: &str = "repeated tool call ids copy too many tool response bytes";
    let response = "x".repeat(RESPONSE);
    let convert_turns = |turns: &[usize]| {
        let turns: Vec<String> = turns.iter().map(|&calls| repeated_turn(calls, &response)).collect();
        let body = format!(r#"{{"messages":[{}]}}"#, turns.join(","));
        convert("gemini-3-flash", body.as_bytes())
    };
    // Each copy is a little over 1 MiB, so 31 fit.
    let out = convert_turns(&[32]).unwrap();
    let responses = gj::get(&out, "request.contents.1.parts").array();
    assert_eq!(responses.len(), 32);
    assert!(responses.iter().all(|part| part.get(RESULT).bytes().len() == RESPONSE));
    let refused = Err(Error(REFUSED.into()));
    assert_eq!(convert_turns(&[33]), refused);
    assert_eq!(convert_turns(&[17, 17]), refused);
    assert_eq!(convert_turns(&[20_000]), refused);
}

/// A suffix a client already used is skipped, for that ID and for the next repeat.
#[test]
fn a_suffix_already_taken_is_skipped() {
    let call = |id: &str| format!(r#"{{"id":"{id}","type":"function","function":{{"name":"f","arguments":"{{}}"}}}}"#);
    let calls = ["a_1", "a", "a", "a_3", "a", "a"].map(call).join(",");
    let body = format!(r#"{{"messages":[{{"role":"assistant","tool_calls":[{calls}]}}]}}"#);
    let out = convert("gemini-3-flash", body.as_bytes()).unwrap();
    let ids: Vec<String> = gj::get(&out, "request.contents.0.parts")
        .array()
        .iter()
        .map(|part| part.get("functionCall.id").str().into_owned())
        .collect();
    assert_eq!(ids, ["a_1", "a", "a_2", "a_3", "a_4", "a_5"]);
}

#[test]
fn ag_media_chat_addresses_are_file_parts() {
    let body = br#"{"messages":[{"role":"user","content":[
        {"type":"image_url","image_url":{"url":"https://images.example.invalid/photo.JPG?size=2"}},
        {"type":"image_url","image_url":{"url":"http://images.example.invalid/view"}},
        {"type":"file","file":{"file_data":"https://docs.example.invalid/report.pdf"}},
        {"type":"file","file":{"file_id":"file-1"}}
    ]}]}"#;
    let out = convert("gemini-3-flash", body).unwrap();
    assert_eq!(
        gj::get(&out, "request.contents.0.parts").raw.as_ref(),
        br#"[{"file_data":{"mime_type":"image/jpeg","file_uri":"https://images.example.invalid/photo.JPG?size=2"}},{"file_data":{"mime_type":"image/png","file_uri":"http://images.example.invalid/view"}},{"file_data":{"mime_type":"application/pdf","file_uri":"https://docs.example.invalid/report.pdf"}}]"#
    );
}
