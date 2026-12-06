//! Source: crates/ck-exec/src/kimi/tests/wire.rs@546ca49d and device fixtures.
use crate::common::{assert_same_request, deliver, executors, fixture, fixture_exchange, replies, try_run_with};
use crate::support::upstream::{Reply, StreamUpstream};
use crate::support::{Exchange, Streams, identity};
use ck_provider::Executors;
use ck_provider::codec::{BodyMode, Operation, event::Direction};
use ck_provider::exec::ExecError;
use serde_json::Value;

async fn turn(
    executors: &Executors,
    exchange: &Exchange,
    operation: Operation,
    body: &[u8],
    mode: BodyMode,
) -> Result<(String, Option<u64>), ExecError> {
    let streams = Streams::new();
    let (started, _request) = try_run_with(executors, &streams, exchange, "anthropic", operation, body, 7).await;
    let (started, id) = started.unwrap();
    let mut started = started?;
    started.producer.await.unwrap()?;
    let (usage, _) = ck_provider::usage_snapshot::read(started.stream.allocator(), streams.reader(id)).await;
    let egress = ck_translate::anthropic::egress::Egress::new(
        &mut started.stream,
        identity(Direction::Response),
        operation,
        mode,
        |_| {},
    )
    .unwrap();
    let downstream = deliver(egress, &mut started.stream, streams.reader(id)).await;
    Ok((downstream, usage.attempt().and_then(|usage| usage.total_tokens)))
}

#[tokio::test]
async fn kimi_count_matches_the_upstream_fixture() {
    let fx = fixture("claude-count-tokens-upstream");
    let upstream = StreamUpstream::start(replies(&fx)).await;
    let exchange = fixture_exchange(&upstream, &fx);
    let client = fx["request"]["body"].as_str().unwrap();
    let (response, usage) = turn(
        &executors(),
        &exchange,
        Operation::CountTokens,
        client.as_bytes(),
        BodyMode::Buffered,
    )
    .await
    .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&response).unwrap(),
        serde_json::from_str::<Value>(fx["downstream"]["body"].as_str().unwrap()).unwrap()
    );
    assert!(usage.is_none());
    assert_same_request(
        "claude-count-tokens-upstream",
        &fx["upstream"][0],
        &upstream.captured()[0],
    );
}

#[tokio::test]
async fn kimi_messages_replay_the_recorded_tool_turns_through_the_contract() {
    let fx = fixture("claude-replay-sequence");
    let steps = fx["request"]["steps"].as_array().unwrap();
    let upstream = StreamUpstream::start(steps.iter().map(|step| {
        let response = &step["response"];
        let contents = if step["stream"] == true {
            "text/event-stream"
        } else {
            "application/json"
        };
        Reply::status(
            response["status"].as_u64().unwrap() as u16,
            contents,
            response["body"].as_str().unwrap().to_owned(),
        )
    }))
    .await;
    let exec = executors();
    for (idx, step) in steps.iter().enumerate() {
        let model = step["model"].as_str().unwrap();
        let mut exchange = crate::common::exchange(&upstream, model);
        exchange.credential = crate::common::credential(&format!("{}/coding", upstream.url()), &fx["credential"]);
        exchange.caller.principal = fx["request"]["api_key"].as_str().unwrap().into();
        exchange.headers.insert(
            "x-claude-code-session-id",
            fx["request"]["session"].as_str().unwrap().parse().unwrap(),
        );
        let body = step["body"].as_str().unwrap().as_bytes();
        let streamed = step["stream"] == true;
        let mode = if streamed {
            BodyMode::Streaming
        } else {
            BodyMode::Buffered
        };
        let answer = turn(&exec, &exchange, Operation::Generate, body, mode).await;
        if step["response"]["status"] == 400 {
            assert_eq!(answer.err().unwrap().status, 400);
        } else {
            let (response, _) = answer.unwrap_or_else(|e| panic!("step {idx}: {e:?}"));
            if streamed {
                assert!(response.contains("event: message_stop"));
                assert!(response.contains(&format!("\"model\":\"{model}\"")), "{response}");
            } else {
                assert_eq!(serde_json::from_str::<Value>(&response).unwrap()["model"], model);
            }
        }
        let sent = upstream.captured();
        assert_same_request(
            &format!("claude-replay-sequence step {idx}"),
            &fx["upstream"][idx],
            &sent[idx],
        );
    }
}

#[tokio::test]
async fn kimi_replay_is_bound_to_both_caller_and_credential() {
    let fx = fixture("claude-replay-sequence");
    let steps = fx["request"]["steps"].as_array().unwrap();
    let seed = steps[0]["response"]["body"].as_str().unwrap().to_owned();
    let follow = steps[1]["response"]["body"].as_str().unwrap().to_owned();
    let upstream = StreamUpstream::start([
        Reply::json(seed),
        Reply::json(follow.clone()),
        Reply::json(follow.clone()),
        Reply::json(follow),
    ])
    .await;
    let exec = executors();
    let mut exchange = crate::common::exchange(&upstream, "kimi-k3");
    exchange.session = Some("shared-execution-session".into());
    let caller = exchange.caller.clone();
    let key = exchange.credential.id.clone();
    let mode = BodyMode::Buffered;
    let body = |index: usize| steps[index]["body"].as_str().unwrap().as_bytes();
    turn(&exec, &exchange, Operation::Generate, body(0), mode)
        .await
        .unwrap();
    exchange.credential.id.push_str("-different");
    turn(&exec, &exchange, Operation::Generate, body(1), mode)
        .await
        .unwrap();
    exchange.credential.id = key;
    exchange.caller.principal = "not-the-owner".into();
    turn(&exec, &exchange, Operation::Generate, body(1), mode)
        .await
        .unwrap();
    exchange.caller = caller;
    turn(&exec, &exchange, Operation::Generate, body(1), mode)
        .await
        .unwrap();
    let captured = upstream.captured();
    let restored = |index: usize| String::from_utf8_lossy(&captured[index].body).contains("\"signature\"");
    assert!(!restored(1));
    assert!(!restored(2));
    assert!(restored(3));
}

#[tokio::test]
async fn kimi_stream_reads_usage_and_completion_the_same_way_as_claude() {
    let begin = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"k3\",\"content\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"ok\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    );
    let delta = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":0,\"output_tokens\":4}}\n\n";
    let stop = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    let upstream = StreamUpstream::start([
        Reply::sse(format!("{begin}{delta}{stop}")),
        Reply::sse(format!("{begin}{stop}")),
        Reply::sse(begin),
    ])
    .await;
    let exchange = crate::common::exchange(&upstream, "kimi-k3");
    let exec = executors();
    let body = br#"{"model":"kimi-k3","stream":true,"max_tokens":64,"messages":[{"role":"user","content":"hi"}]}"#;
    for total in [9, 7] {
        let (text, usage) = turn(&exec, &exchange, Operation::Generate, body, BodyMode::Streaming)
            .await
            .unwrap();
        assert_eq!(usage, Some(total));
        assert!(text.contains("event: message_stop"));
    }
    assert_eq!(
        turn(&exec, &exchange, Operation::Generate, body, BodyMode::Streaming)
            .await
            .err()
            .unwrap()
            .status,
        502
    );
}

#[tokio::test]
async fn gemini_counts_also_use_kimis_claude_token_endpoint() {
    let fx = fixture("claude-count-tokens-upstream");
    let upstream = StreamUpstream::start(replies(&fx)).await;
    let exchange = fixture_exchange(&upstream, &fx);
    let streams = Streams::new();
    let (start, _request) = try_run_with(
        &executors(),
        &streams,
        &exchange,
        "gemini",
        Operation::CountTokens,
        br#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
        7,
    )
    .await;
    let (start, id) = start.unwrap();
    let mut start = start.unwrap();
    start.producer.await.unwrap().unwrap();
    let egress = ck_translate::gemini::egress::Egress::new(
        &mut start.stream,
        identity(Direction::Response),
        Operation::CountTokens,
        BodyMode::Buffered,
        |_| {},
    )
    .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&deliver(egress, &mut start.stream, streams.reader(id)).await).unwrap(),
        serde_json::json!({"totalTokens":9})
    );
    assert_eq!(
        upstream.captured()[0].path,
        fx["upstream"][0]["target"].as_str().unwrap()
    );
}
