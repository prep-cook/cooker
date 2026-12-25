use super::*;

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

#[test]
fn the_judge_record_names_the_session_of_its_own_messages() {
    let mock = Mock::start(vec![completion("judge", "0", 2, 1), completion("serving", "ok", 7, 3)]);
    let mut service = setup(
        &mock,
        "management: {secret-key: dummy-router-management}\nobservability: {usage: {usage-statistics-enabled: true}}\n",
    );
    service.start();
    let reply = chat(&service, LEGACY_KEY, "smart");
    assert_eq!(reply.status, 200, "{}", reply.body);
    let path = "/admin/v0/usage/queue/drain?count=10";
    let reply = http::post_to(service.port, path, Some("dummy-router-management"), &[], "");
    let records = json_body(&reply);
    let records = records["records"].as_array().unwrap();
    assert_eq!(records.len(), 2, "{records:?}");
    let judge = records.iter().find(|r| r["model"] == "up-judge").unwrap();
    assert_eq!(judge["session_source"], "derived", "{records:?}");
    let served = records.iter().find(|r| r["model"] != "up-judge").unwrap();
    assert_ne!(judge["session_id"], served["session_id"], "{records:?}");
}
