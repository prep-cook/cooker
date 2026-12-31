//! A client that leaves once its upstream ended, before the attempt settled.

use super::*;
use crate::runtime::credential_store::AttemptStats;

const OVERLOADED: &str =
    "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";
/// An answer that is not streamed, whole.
pub(super) const WHOLE_CHAT: &str = concat!(
    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: 228\r\n\r\n",
    r#"{"id":"c","object":"chat.completion","created":1,"model":"up-model","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}"#,
);

/// Holds the finalizer once its upstream ended, closes the client, then lets it settle. The
/// attempt's usage record, the credential's results and the tokens charged.
async fn leaves_before_settlement(
    service: Service,
    upstream: &Held,
    client: TcpStream,
) -> (serde_json::Value, AttemptStats, u64) {
    let (ready, held) = tokio::sync::oneshot::channel();
    let (settle, release) = tokio::sync::oneshot::channel();
    *service.rt.before_settlement.lock().unwrap() = Some(crate::testing::DispatchGate { ready, release });
    upstream.finish.notify_one();
    tokio::time::timeout(WAIT, held).await.unwrap().unwrap();
    drop(client);
    // The server reads the end of the connection and drops the request.
    tokio::time::sleep(Duration::from_millis(200)).await;
    settle.send(()).unwrap();
    tokio::time::timeout(WAIT, async {
        while !service.rt.tasks.is_empty() || service.rt.control.request_ids().live() != 0 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    let records = service.rt.usage_queue().pop_oldest(10);
    assert_eq!(records.len(), 1);
    let stats = service.rt.store.stats();
    service.server.abort();
    service.writer.shutdown().await.unwrap();
    (
        serde_json::from_slice(&records[0]).unwrap(),
        stats,
        service.counts.used("key-2"),
    )
}

#[tokio::test]
async fn a_failure_stands_when_the_client_leaves_before_its_settlement() {
    // Before anything reached the client, and in the middle of the answer.
    for (key, begun) in [(PLAIN, false), (PLAIN, true), (METERED, false), (METERED, true)] {
        let label = format!("{key}, begun {begun}");
        let opening = if begun { MESSAGES.opening } else { "" };
        let mut upstream = held(Some(opening), OVERLOADED).await;
        let service = service(&MESSAGES, &upstream).await;
        let body = streaming(MESSAGES.body, true);
        let mut client = service.send(key, "/v1/messages", "", &body).await;
        tokio::time::timeout(WAIT, upstream.asked.recv())
            .await
            .unwrap()
            .unwrap();
        if begun {
            read_until(&mut client, "hi").await;
        }

        let (record, stats, charged) = leaves_before_settlement(service, &upstream, client).await;
        assert_eq!(record["failed"], true, "{label}: {record}");
        assert_eq!(record["fail"]["status_code"], 529, "{label}: the upstream's status");
        assert_eq!((stats.failure, stats.cancelled), (1, 0), "{label}");
        let tokens = if begun { MESSAGES.reported } else { 0 };
        let recorded = record["tokens"]["total_tokens"].as_u64().unwrap_or(0);
        assert_eq!(recorded, tokens, "{label}");
        assert_eq!(charged, if key == METERED { tokens } else { 0 }, "{label}");
    }
}

/// The answer succeeded, but the client left before any of it was its own: no result, as for
/// any client that leaves.
#[tokio::test]
async fn a_client_that_leaves_an_unsent_answer_gives_its_account_no_result() {
    let mut upstream = held(None, WHOLE_CHAT).await;
    let service = service(&CHAT, &upstream).await;
    let client = service.send(PLAIN, "/v1/chat/completions", "", CHAT.body).await;
    tokio::time::timeout(WAIT, upstream.asked.recv())
        .await
        .unwrap()
        .unwrap();

    let (record, stats, _) = leaves_before_settlement(service, &upstream, client).await;
    assert_eq!(record["failed"], false, "{record}");
    assert_eq!((stats.success, stats.failure, stats.cancelled), (0, 0, 1));
}
