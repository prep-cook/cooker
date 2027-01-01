//! A target that once confirmed a reference serves overlapping conversations.

use super::*;

#[test]
fn a_confirmed_target_takes_references_of_overlapping_conversations() {
    fn stored(id: &str, previous: Option<&str>) -> String {
        let mut answer = stored_native_fixture();
        answer["id"] = id.into();
        if let Some(previous) = previous {
            answer["previous_response_id"] = previous.into();
        }
        answer.to_string()
    }
    let mock = Mock::start(vec![
        Reply::Json(200, stored("resp_a1_private", None)),
        Reply::Json(200, stored("resp_b1_private", None)),
        Reply::Json(200, stored("resp_a2_private", Some("resp_a1_private"))),
    ]);
    let mut service = start_with_responses(&upstreams(&[up_a(&mock)]), "");
    let follow = |reply: &Response| {
        serde_json::json!({"model":"fast","input":"next","previous_response_id":reply.json()["id"]}).to_string()
    };
    let a1 = post(&service, FIRST);
    let b1 = post(&service, r#"{"model":"fast","input":"other branch"}"#);
    let a2 = post(&service, &follow(&a1));
    assert_eq!((a1.status, b1.status, a2.status), (200, 200, 200), "{}", a2.body);
    mock.shared
        .respond
        .set(
            |request| match upstream_body(request)["previous_response_id"].as_str() {
                Some("resp_b1_private") => Reply::HeldJson(200, stored("resp_b2_private", Some("resp_b1_private"))),
                Some("resp_a1_private") => Reply::Json(200, stored("resp_a3_private", Some("resp_a1_private"))),
                _ => Reply::Json(400, "{}".into()),
            },
        )
        .unwrap();
    let (b2, a3) = thread::scope(|scope| {
        let held = scope.spawn(|| post(&service, &follow(&b1)));
        mock.wait_for_requests(4);
        // Only a turn sent with its full history can be named, so this one branches off the first.
        let a3 = post(&service, &follow(&a1));
        mock.release();
        (held.join().unwrap(), a3)
    });
    assert_eq!((b2.status, a3.status), (200, 200), "{} {}", b2.body, a3.body);
    let sends: Vec<Value> = mock.seen().iter().map(upstream_body).collect();
    let references: Vec<Option<&str>> = sends.iter().map(|sent| sent["previous_response_id"].as_str()).collect();
    assert_eq!(
        references,
        [
            None,
            None,
            Some("resp_a1_private"),
            Some("resp_b1_private"),
            Some("resp_a1_private")
        ]
    );
    assert!(sends.iter().all(|sent| sent["store"] == true), "{sends:?}");
    assert_eq!(service.remaining(), 75);
    assert!(service.terminate().success());
}
