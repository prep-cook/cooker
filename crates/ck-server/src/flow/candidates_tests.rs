use super::stream_upstream::{Reply, StreamUpstream};
use super::*;
use tokio::io::AsyncWriteExt;

#[tokio::test]
async fn pool_reports_earliest_cooldown() {
    let limited = Reply::status(429, "application/json", BOOM);
    let upstream = StreamUpstream::start([
        limited.clone().header("retry-after", "120"),
        limited.header("retry-after", "60"),
    ])
    .await;
    let (rt, addr, server) = serving(&format!(
        "api-keys:
  openai-compatibility:
    - name: mock
      base-url: '{}/v1'
      keys: [{{api-key: fake-key}}]
      models: [{{name: a, alias: up-model}}, {{name: b, alias: up-model}}]",
        upstream.url()
    ))
    .await;
    for fresh in [false, true] {
        let mut client = admitted(&rt, addr).await;
        client.write_all(&BODY.as_bytes()[10..]).await.unwrap();
        let answer = response_text(&mut client).await;
        assert!(answer.starts_with("HTTP/1.1 429 "), "{answer}");
        if fresh {
            assert!(answer.contains("model_cooldown"), "{answer}");
            let seconds: u64 = crate::testing::http::header(&answer, "retry-after")
                .unwrap()
                .parse()
                .unwrap();
            assert!((50..=60).contains(&seconds), "{answer}");
        }
    }
    assert_eq!(upstream.requests(), 2);
    server.abort();
}
