use super::*;

#[tokio::test]
async fn an_incomplete_buffered_antigravity_answer_is_charged_once() {
    assert_buffered_failure_charge(false).await;
}

#[tokio::test]
async fn a_buffered_antigravity_read_error_is_charged_once() {
    assert_buffered_failure_charge(true).await;
}

async fn assert_buffered_failure_charge(cut: bool) {
    let (gateway, mut upstream) = start(Kind::Antigravity).await;
    let (path, mut body) = Client::Claude.request("claude-sonnet-4-6");
    body["stream"] = false.into();
    let mut client = gateway.send(METERED, &path, &body).await;
    upstream.asked("buffered Messages").await;
    upstream.send(&Part::Head).await;
    // A finish reason in the cut case keeps a missing finish from causing the failure.
    let partial = gemini(Some("partial"), cut, None);
    let input = json!({"usageMetadata": {"promptTokenCount": 5, "toolUsePromptTokenCount": 1}});
    let output = json!({"usageMetadata": {"candidatesTokenCount": 1, "totalTokenCount": 7}});
    for event in [partial, input, output] {
        upstream
            .send(&Part::Data(Kind::Antigravity.event(&event, "buffered-incomplete")))
            .await;
    }
    if !cut {
        upstream.end().await;
    }
    drop(upstream);
    let response = response_text(&mut client).await;
    let status = if cut { "500" } else { "502" };
    assert_eq!(response.split_whitespace().nth(1), Some(status), "{response}");
    assert!(!response.contains("partial"), "{response}");
    tokio::time::timeout(WAIT, async {
        while gateway.rt.control.request_ids().live() != 0 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the failed attempt did not settle");
    gateway.server.abort();
    let charges = gateway.rt.control.quota().revisions().live - gateway.revision;
    gateway.writer.shutdown().await.unwrap();
    assert_eq!(gateway.counts.used("key-2"), 7);
    assert_eq!(charges, 1);
}
