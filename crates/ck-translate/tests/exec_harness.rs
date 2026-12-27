mod support;
use ck_provider::codec::{Operation, chat::request::ChatCapability, event::Direction};
use ck_stream::Terminal;
use std::time::Duration;
use support::{Streams, fence, identity};

const REQUEST: &[u8] = br#"{"model":"client-model","stream":true,"messages":[{"role":"user","content":"hi"}]}"#;

#[tokio::test]
async fn fence_refuses_a_truncated_request() {
    let streams = Streams::new();
    let mut writer = streams.request();
    let mut ingress = ck_translate::chat::request::Ingress::new(
        &mut writer,
        &streams.store,
        identity(Direction::Request),
        Operation::Generate,
        1 << 20,
    )
    .unwrap();
    assert!(
        fence(
            &mut ingress,
            &mut writer,
            &REQUEST[..REQUEST.len() - 1],
            7,
            &ChatCapability
        )
        .is_err()
    );
}

#[tokio::test]
async fn streams_read_published_records_under_the_manual_clock() {
    let streams = Streams::new();
    let mut writer = streams.request();
    let start = writer.now();
    streams.advance(Duration::from_millis(250));
    assert_eq!(writer.now() - start, Duration::from_millis(250));

    let mut stalled = streams.reader(writer.id());
    writer.append(b"event: one\n\n").unwrap();
    writer.append(b"event: two\n\n").unwrap();
    let published = streams.published(writer.id());
    assert_eq!(published.records.len(), 2);
    assert_eq!(published.terminal, None);

    let id = writer.id();
    let reading = tokio::spawn(async move {
        let streams = streams;
        let published = streams.read_to_end(id).await;
        (streams, published)
    });
    tokio::task::yield_now().await;
    writer.finish(Terminal::Done);
    let (streams, published) = reading.await.unwrap();
    assert_eq!(published.bytes(), b"event: one\n\nevent: two\n\n");
    assert_eq!(published.terminal, Some(Terminal::Done));
    assert!(
        stalled.try_next().is_ready(),
        "an unread reader still sees every record"
    );
    drop(stalled);
    drop(writer);
    drop(streams);
}
