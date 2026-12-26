use super::*;
use futures_util::StreamExt as _;

/// A warm-up needs no model, so no judge is asked for one. Over HTTP it is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_router_answers_a_warm_up_without_its_judge() {
    let mock = Mock::start(vec![]);
    let mut service = setup(&mock, "");
    service.limit(CLIENT_KEY, 100);
    service.start();
    let mut ws = wreq::Client::new()
        .websocket(format!("ws://127.0.0.1:{}/v1/responses", service.port))
        .header("authorization", format!("Bearer {CLIENT_KEY}"))
        .send()
        .await
        .unwrap()
        .into_websocket()
        .await
        .unwrap();
    let create = json!({"type":"response.create","model":"smart","input":"hello","generate":false});
    ws.send(wreq::ws::message::Message::text(create.to_string()))
        .await
        .unwrap();
    for kind in ["response.created", "response.completed"] {
        let frame = tokio::time::timeout(WAIT, ws.next()).await.unwrap().unwrap().unwrap();
        let frame: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert_eq!(frame["type"], kind, "{frame}");
    }
    drop(ws);
    let body = r#"{"model":"smart","input":"hello","generate":false}"#;
    let refused = http::post_to(service.port, "/v1/responses", Some(CLIENT_KEY), &[], body);
    assert_eq!(refused.status, 400, "{}", refused.body);
    assert_eq!(json_body(&refused)["error"]["param"], "generate");
    assert!(service.terminate().success());
    assert!(mock.seen().is_empty());
    assert_eq!(
        service.lines("demo route="),
        Vec::<String>::new(),
        "no attempt is recorded"
    );
    assert_eq!(service.remaining(), 100);
}
