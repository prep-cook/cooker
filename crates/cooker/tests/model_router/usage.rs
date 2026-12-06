use super::{Reply, assert_graded_chat_charge, json};

#[test]
fn model_router_chat_charges_choice_total_with_empty_root_usage() {
    assert_graded_chat_charge(Reply::Json(
        200,
        json!({"id":"private-judge-id","object":"chat.completion","created":1,
            "choices":[{"index":0,"message":{"role":"assistant","content":"4"},
                "finish_reason":"stop","usage":{"total_tokens":4}}],"usage":{}})
        .to_string(),
    ));
}
