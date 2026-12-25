//! Response output items shared by both response forms.

use super::*;

pub(super) fn message_item(id: &[u8], text: &[u8], status: &str, annotations: &[Vec<u8>]) -> Vec<u8> {
    let mut item = br#"{"id":"","type":"message","status":"completed","content":[{"type":"output_text","annotations":[],"logprobs":[],"text":""}],"role":"assistant"}"#.to_vec();
    gj::set_str(&mut item, "id", id);
    gj::set_str(&mut item, "status", status);
    gj::set_str(&mut item, "content.0.text", text);
    if !annotations.is_empty() {
        gj::set_raw(&mut item, "content.0.annotations", gj::join(annotations));
    }
    item
}

/// buildOpenAIResponsesToolSearchCallItem: a completed call whose arguments are not a JSON
/// object is incomplete.
pub(super) fn tool_search_call_item(call_id: &[u8], status: &str, args: &[u8]) -> Vec<u8> {
    let args = trim_space(args);
    let object = gj::valid(args) && gj::parse(args).is_object();
    let status = if status == "completed" && !object {
        "incomplete"
    } else {
        status
    };
    let mut item =
        br#"{"id":"","type":"tool_search_call","status":"","execution":"client","call_id":"","arguments":{}}"#.to_vec();
    gj::set_str(&mut item, "id", [&b"ts_"[..], call_id].concat());
    gj::set_str(&mut item, "status", status);
    gj::set_str(&mut item, "call_id", call_id);
    if object {
        gj::set_raw(&mut item, "arguments", args);
    }
    item
}

pub(super) fn tool_search_call_event(name: &str, seq: i64, output_index: i64, item: &[u8]) -> Vec<u8> {
    let mut payload = br#"{"type":"","sequence_number":0,"output_index":0,"item":{}}"#.to_vec();
    gj::set_str(&mut payload, "type", name);
    gj::set_int(&mut payload, "sequence_number", seq);
    gj::set_int(&mut payload, "output_index", output_index);
    gj::set_raw(&mut payload, "item", item);
    event(name, &payload)
}

pub(super) fn custom_call_item(call_id: &[u8], input: &[u8], name: &[u8], namespace: &[u8]) -> Vec<u8> {
    let mut item =
        br#"{"id":"","type":"custom_tool_call","status":"completed","input":"","call_id":"","name":""}"#.to_vec();
    gj::set_str(&mut item, "id", [&b"ctc_"[..], call_id].concat());
    gj::set_str(&mut item, "input", input);
    gj::set_str(&mut item, "call_id", call_id);
    set_identity(&mut item, name, namespace, "");
    item
}

pub(super) fn function_call_item(call_id: &[u8], args: &[u8], name: &[u8], namespace: &[u8]) -> Vec<u8> {
    let mut item =
        br#"{"id":"","type":"function_call","status":"completed","arguments":"","call_id":"","name":""}"#.to_vec();
    gj::set_str(&mut item, "id", [&b"fc_"[..], call_id].concat());
    gj::set_str_no_html(&mut item, "arguments", args);
    gj::set_str(&mut item, "call_id", call_id);
    set_identity(&mut item, name, namespace, "");
    item
}
