//! Native xAI deferred Chat uses one caller-bound job through the execution contract.
#[path = "support/attempt_quota.rs"]
mod attempt_quota;
mod support;

use ck_provider::Executors;
use ck_provider::codec::event::Direction;
use ck_provider::codec::{ClientCapability, Media, Operation, ResponseEgress};
use ck_provider::exec::{ExecError, FailureScope};
use ck_stream::Read;
use ck_translate::chat::{deferred_response, request::deferred::Ingress};
use support::upstream::{Captured, Reply, StreamUpstream};
use support::{Exchange, Streams, credential, fence, identity};

const CREATE: &[u8] = br#"{"model": "client-grok", "messages":[{"role":"user","content":"hi"}],"deferred":true}"#;
const POLL: &[u8] = br#"{"request_id":"chat/one"}"#;
const ACCEPTED: &str = "{ \"request_id\" : \"chat/one\", \"usage\": {\"total_tokens\":50} }\n";
const COMPLETE: &str = " \n{\"id\":\"chat/one\",\"model\":\"grok\",\"choices\":[{\"index\":0,\"message\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":\"stop\"}], \"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5},\"extra\":true}\n";
const WITHOUT_USAGE: &str = r#"{"choices":[], "usage":null}"#;
const INVALID: &str = r#"{"usage":{"total_tokens":50},"choices":{}}"#;
const MODEL: &str = "grok-4";

fn executors() -> Executors {
    Executors {
        claude: ck_provider::claude::ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
        codex: Default::default(),
        devices: Default::default(),
        openai: Default::default(),
        google: Default::default(),
    }
}

fn exchange(upstream: &StreamUpstream, media: Media) -> Exchange {
    let route = if media == Media::ChatDeferredCreate {
        "/v1/chat/completions"
    } else {
        "/v1/chat/deferred-completion/{request_id}"
    };
    Exchange::new(
        credential("xai", &format!("{}/v1", upstream.url()), "sk-test"),
        MODEL,
        route,
    )
}

struct Completed {
    status: u16,
    body: Vec<u8>,
    usage: Option<u64>,
    usd_ticks: Option<u64>,
}

async fn run(executors: &Executors, exchange: &Exchange, media: Media, body: &[u8]) -> Result<Completed, ExecError> {
    run_with(&Streams::new(), executors, exchange, media, body).await
}

async fn run_with(
    streams: &Streams,
    executors: &Executors,
    exchange: &Exchange,
    media: Media,
    body: &[u8],
) -> Result<Completed, ExecError> {
    let operation = Operation::Media(media);
    let mut upload = streams.request();
    let response = streams.response(&upload);
    let readers = streams.readers(response.id());
    let mut ingress = Ingress::new(
        &mut upload,
        &streams.store,
        identity(Direction::Request),
        operation,
        1 << 20,
    )
    .unwrap();
    fence(&mut ingress, &mut upload, body, 7, &ClientCapability).unwrap();
    let client = ingress.into_request().unwrap();
    let attempt = exchange.attempt();
    let request = executors.refence(&attempt, client.view()).unwrap();
    let mut request = exchange.request_with(request, body);
    let mut started = executors
        .start(&attempt, &mut request, &mut upload, response, readers)
        .await?;
    started.producer.await.unwrap()?;
    let id = started.stream.id();
    let (usage, _) = ck_provider::usage_snapshot::read(started.stream.allocator(), streams.reader(id)).await;
    let mut egress = deferred_response(&started.stream, None);
    let mut reader = streams.reader(id);
    let mut body = Vec::new();
    while let Some(Read::Record(lease)) = reader.next().await {
        egress
            .advance(&mut started.stream, lease, |bytes| {
                let mut offset = 0;
                while offset < bytes.len() {
                    let chunk = bytes.chunk(offset)?;
                    body.extend_from_slice(chunk);
                    offset += chunk.len();
                }
                Ok(())
            })
            .unwrap();
    }
    egress.finish().unwrap();
    let usage = usage.attempt();
    let usd_ticks = usage.and_then(|usage| {
        usage.dimensions.iter().find_map(|(name, value)| match (*name, value) {
            ("cost_in_usd_ticks", ck_provider::usage_snapshot::Dimension::Count(value)) => Some(*value),
            _ => None,
        })
    });
    Ok(Completed {
        status: started.status,
        body,
        usage: usage.and_then(|u| u.total_tokens),
        usd_ticks,
    })
}

async fn assert_retrieve_binding(upstream: &StreamUpstream, executors: &Executors, poll: &Exchange) {
    let mut wrong = exchange(upstream, Media::ChatDeferredRetrieve);
    wrong.caller.principal = "another-client".into();
    assert!(executors.chat_binding(&wrong.caller, "chat/one").is_none());
    assert_eq!(
        run(executors, &wrong, Media::ChatDeferredRetrieve, POLL)
            .await
            .err()
            .unwrap()
            .status,
        404
    );
    wrong.caller = poll.caller.clone();
    wrong.credential.id = "another-credential".into();
    assert_eq!(
        run(executors, &wrong, Media::ChatDeferredRetrieve, POLL)
            .await
            .err()
            .unwrap()
            .status,
        404
    );
    wrong.credential.id = poll.credential.id.clone();
    wrong.model = "wrong-model".into();
    assert_eq!(
        run(executors, &wrong, Media::ChatDeferredRetrieve, POLL)
            .await
            .err()
            .unwrap()
            .status,
        404
    );
    assert_eq!(upstream.requests(), 1);
}

fn assert_deferred_wire_requests(sent: &[Captured]) {
    assert_eq!(sent.len(), 7);
    assert_eq!(
        (sent[0].method.as_str(), sent[0].path.as_str()),
        ("POST", "/v1/chat/completions")
    );
    assert_eq!(sent[0].header("Authorization"), Some("Bearer sk-test"));
    assert_eq!(
        sent[0].body,
        b"{\"model\": \"grok-4\", \"messages\":[{\"role\":\"user\",\"content\":\"hi\"}],\"deferred\":true}"
    );
    for poll in &sent[1..] {
        assert_eq!(
            (poll.method.as_str(), poll.path.as_str()),
            ("GET", "/v1/chat/deferred-completion/chat%2Fone")
        );
        assert!(poll.body.is_empty());
    }
}

#[tokio::test]
async fn deferred_chat_publishes_only_one_charge_and_keeps_all_wire_bytes() {
    let upstream = StreamUpstream::start([
        Reply::status(201, "application/json", ACCEPTED),
        Reply::status(202, "application/json", r#"{"usage":{"total_tokens":70}}"#),
        Reply::json(WITHOUT_USAGE),
        Reply::json(INVALID),
        Reply::json(COMPLETE).cut_after(COMPLETE.len() - 3),
        Reply::json(COMPLETE).byte_at_a_time(),
        Reply::json(COMPLETE),
    ])
    .await;
    let executors = executors();
    let (quota, writer) = attempt_quota::limited_to_100().await;
    let admission = quota.admit("demo").unwrap().unwrap();
    let settle = |usage| {
        let mut scope = admission.scope();
        scope.observe(ck_quota::Usage {
            total: usage,
            input: None,
            output: None,
        });
        quota.settle(&mut scope).unwrap().used
    };
    let create = exchange(&upstream, Media::ChatDeferredCreate);
    let created = run(&executors, &create, Media::ChatDeferredCreate, CREATE)
        .await
        .unwrap();
    assert_eq!(
        (created.status, created.body.as_slice(), created.usage),
        (200, ACCEPTED.as_bytes(), None)
    );
    assert_eq!(settle(created.usage), 0);
    let binding = executors.chat_binding(&create.caller, "chat/one").unwrap();
    assert_eq!(
        (binding.credential.as_str(), binding.model.as_str()),
        (create.credential.id.as_str(), MODEL)
    );

    let poll = exchange(&upstream, Media::ChatDeferredRetrieve);
    assert_retrieve_binding(&upstream, &executors, &poll).await;

    let pending = run(&executors, &poll, Media::ChatDeferredRetrieve, POLL).await.unwrap();
    assert_eq!(
        (pending.status, pending.body.as_slice(), pending.usage),
        (202, &b""[..], None)
    );
    assert_eq!(settle(pending.usage), 0);
    let unreported = run(&executors, &poll, Media::ChatDeferredRetrieve, POLL).await.unwrap();
    assert_eq!(
        (unreported.body.as_slice(), unreported.usage),
        (WITHOUT_USAGE.as_bytes(), None)
    );
    let failed = run(&executors, &poll, Media::ChatDeferredRetrieve, POLL)
        .await
        .err()
        .unwrap();
    assert_eq!((failed.status, failed.scope), (502, FailureScope::Request));
    let cut = run(&executors, &poll, Media::ChatDeferredRetrieve, POLL)
        .await
        .err()
        .unwrap();
    assert_eq!(cut.scope, FailureScope::Request);

    let (a, b) = tokio::join!(
        run(&executors, &poll, Media::ChatDeferredRetrieve, POLL),
        run(&executors, &poll, Media::ChatDeferredRetrieve, POLL)
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    for result in [&a, &b] {
        assert_eq!((result.status, result.body.as_slice()), (200, COMPLETE.as_bytes()));
        settle(result.usage);
    }
    assert!(matches!((a.usage, b.usage), (Some(5), None) | (None, Some(5))));
    assert_eq!(quota.standing("demo").unwrap().used, 5);
    writer.shutdown().await.unwrap();

    let sent = upstream.captured();
    assert_deferred_wire_requests(&sent);
}

#[tokio::test]
async fn deferred_chat_counts_token_aliases_but_does_not_convert_cost_to_tokens() {
    let aliases = r#"{"choices":[], "usage":{"input_tokens":8,"output_tokens":2}}"#;
    let cost = r#"{"choices":[], "usage":{"cost_in_usd_ticks":9}}"#;
    for (wire, expected) in [(aliases, (Some(10), None)), (cost, (None, Some(9)))] {
        let upstream = StreamUpstream::start([Reply::json(ACCEPTED), Reply::json(wire), Reply::json(wire)]).await;
        let exec = executors();
        let create = exchange(&upstream, Media::ChatDeferredCreate);
        let poll = exchange(&upstream, Media::ChatDeferredRetrieve);
        run(&exec, &create, Media::ChatDeferredCreate, CREATE).await.unwrap();
        let first = run(&exec, &poll, Media::ChatDeferredRetrieve, POLL).await.unwrap();
        let repeat = run(&exec, &poll, Media::ChatDeferredRetrieve, POLL).await.unwrap();
        assert_eq!((first.usage, first.usd_ticks), expected);
        assert_eq!((repeat.usage, repeat.usd_ticks), (None, None));
        assert_eq!(first.body, wire.as_bytes());
        assert_eq!(repeat.body, first.body);
    }
}

/// Reasoning tokens alone are no usage to charge: the poll that reports the total still charges.
#[tokio::test]
async fn a_poll_that_reports_only_reasoning_leaves_the_charge_to_a_later_one() {
    for usage in [
        r#"{"reasoning_tokens":1}"#,
        r#"{"completion_tokens_details":{"reasoning_tokens":1}}"#,
    ] {
        let upstream = StreamUpstream::start([
            Reply::json(ACCEPTED),
            Reply::json(format!(r#"{{"choices":[],"usage":{usage}}}"#)),
            Reply::json(r#"{"choices":[],"usage":{"total_tokens":7}}"#),
        ])
        .await;
        let exec = executors();
        let create = exchange(&upstream, Media::ChatDeferredCreate);
        let poll = exchange(&upstream, Media::ChatDeferredRetrieve);
        run(&exec, &create, Media::ChatDeferredCreate, CREATE).await.unwrap();
        let first = run(&exec, &poll, Media::ChatDeferredRetrieve, POLL).await.unwrap();
        let second = run(&exec, &poll, Media::ChatDeferredRetrieve, POLL).await.unwrap();
        assert_eq!((first.usage, second.usage), (None, Some(7)), "{usage}");
    }
}

#[tokio::test]
async fn a_failed_usage_publish_does_not_claim_the_job() {
    let oversized = serde_json::json!({"choices":[],"usage":{"total_tokens":5,"extra":"x".repeat(60_000)}});
    let upstream = StreamUpstream::start([
        Reply::json(ACCEPTED),
        Reply::json(oversized.to_string()),
        Reply::json(COMPLETE),
    ])
    .await;
    let executors = executors();
    let create = exchange(&upstream, Media::ChatDeferredCreate);
    let poll = exchange(&upstream, Media::ChatDeferredRetrieve);
    run(&executors, &create, Media::ChatDeferredCreate, CREATE)
        .await
        .unwrap();
    // Wire body spans two bounded data records; the single larger usage record cannot fit.
    let limited = Streams::with_event_bytes(52_000);
    // The codec reaches its usage record, but ck-stream cannot publish it within this event budget.
    assert_eq!(
        run_with(&limited, &executors, &poll, Media::ChatDeferredRetrieve, POLL)
            .await
            .err()
            .unwrap()
            .status,
        500
    );
    assert_eq!(
        run(&executors, &poll, Media::ChatDeferredRetrieve, POLL)
            .await
            .unwrap()
            .usage,
        Some(5)
    );
    assert_eq!(upstream.requests(), 3);
}

#[tokio::test]
async fn an_already_sent_deferred_create_that_times_out_is_not_retryable() {
    let upstream =
        StreamUpstream::start([Reply::json(ACCEPTED).first_byte_after(std::time::Duration::from_secs(3))]).await;
    let executors = executors();
    let mut ex = exchange(&upstream, Media::ChatDeferredCreate);
    ex.cfg = ck_config::Config::parse(
        "requests: {upstream-timeouts: {header-seconds: 2, idle-seconds: 1, total-seconds: 5}}",
    )
    .unwrap();
    let error = run(&executors, &ex, Media::ChatDeferredCreate, CREATE)
        .await
        .err()
        .unwrap();
    assert_eq!((error.status, error.scope), (504, FailureScope::Request));
    assert_eq!(upstream.requests(), 1);
    assert!(executors.chat_binding(&ex.caller, "chat/one").is_none());
}

#[tokio::test]
async fn deferred_chat_rejects_streaming_or_removed_deferred_after_the_payload_rules() {
    let upstream = StreamUpstream::start([]).await;
    let executors = executors();
    let mut ex = exchange(&upstream, Media::ChatDeferredCreate);
    for rule in ["stream: true", "deferred: false"] {
        ex.cfg = ck_config::Config::parse(&format!("requests:\n  payload:\n    override:\n      - models: [{{name: '*', protocol: openai}}]\n        params: {{{rule}}}\n")).unwrap();
        let err = run(&executors, &ex, Media::ChatDeferredCreate, CREATE)
            .await
            .err()
            .unwrap();
        assert_eq!((err.status, err.scope), (400, FailureScope::Request));
        assert!(String::from_utf8_lossy(&err.body).contains("must keep deferred:true"));
    }
    assert_eq!(upstream.requests(), 0);
}

#[tokio::test]
async fn a_poll_the_upstream_fails_is_this_requests_failure() {
    let upstream = StreamUpstream::start([
        Reply::json(ACCEPTED),
        Reply::status(500, "application/json", r#"{"error":"broken"}"#),
    ])
    .await;
    let executors = executors();
    let mut create = exchange(&upstream, Media::ChatDeferredCreate);
    create.model = format!("{MODEL}(low)");
    run(&executors, &create, Media::ChatDeferredCreate, CREATE)
        .await
        .unwrap();
    let sent: serde_json::Value = serde_json::from_slice(&upstream.captured()[0].body).unwrap();
    assert_eq!(sent["model"], MODEL, "the thinking suffix stays here");
    let mut poll = exchange(&upstream, Media::ChatDeferredRetrieve);
    poll.model.clone_from(&create.model);
    let failed = run(&executors, &poll, Media::ChatDeferredRetrieve, POLL)
        .await
        .err()
        .unwrap();
    assert_eq!((failed.status, failed.scope), (500, FailureScope::Request));
    assert_eq!(upstream.requests(), 2);
}

#[tokio::test]
async fn deferred_chat_refuses_an_oauth_login_before_it_sends() {
    let upstream = StreamUpstream::start([]).await;
    let mut create = exchange(&upstream, Media::ChatDeferredCreate);
    create.credential.attributes.remove("api_key");
    create.credential.metadata.insert("auth_kind".into(), "oauth".into());
    create.credential.metadata.insert("access_token".into(), "login".into());
    let refused = run(&executors(), &create, Media::ChatDeferredCreate, CREATE)
        .await
        .err()
        .unwrap();
    assert_eq!((refused.status, refused.scope), (400, FailureScope::Request));
    assert_eq!(upstream.requests(), 0);
}
