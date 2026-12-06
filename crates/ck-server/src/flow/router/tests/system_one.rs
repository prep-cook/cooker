use super::*;
use crate::{flow::router::REPLY_LIMIT, inference::model_router};
use stream_upstream::{Reply, StreamUpstream};

const SCORE: &str = r#"{"answers":{"difficulty":{"score":0.4}}}"#;

type Service = (
    Arc<Runtime>,
    std::net::SocketAddr,
    tokio::task::JoinHandle<std::io::Result<()>>,
);

async fn jev_service(answer: &StreamUpstream, judges: &[(&str, &str)], order: &str) -> Service {
    configured_jev_service(
        answer,
        judges,
        "zen/grade",
        "prefix: zen\n      models: [{name: jev-wire, alias: grade}]",
        &format!("order: [{order}]"),
    )
    .await
}

async fn configured_jev_service(
    answer: &StreamUpstream,
    judges: &[(&str, &str)],
    judge: &str,
    entry: &str,
    scope: &str,
) -> Service {
    let cache = std::env::temp_dir().join(format!("ck-jev-{}.json", uuid::Uuid::new_v4().simple()));
    let rows = [("cheap", 30, 0.1), ("mid", 40, 0.5), ("top", 70, 3.0)].map(|(name, index, cost)| {
        serde_json::json!({"name":name,"evaluations":{"artificial_analysis_intelligence_index":index},
            "artificial_analysis_intelligence_index_cost":{"cost_per_task":{"total_cost":cost}}})
    });
    std::fs::write(&cache, serde_json::json!({"fetchedAt":0,"data":rows}).to_string()).unwrap();
    let mut config = format!(
        "artificial-analysis: {{cache-file: '{}'}}\napi-keys:\n  openai-compatibility:\n    - name: answer\n      base-url: {}/v1\n      models: [{{name: up-cheap, alias: cheap}}, {{name: up-mid, alias: mid}}, {{name: up-top, alias: top}}]\n      keys: [{{api-key: synthetic-answer}}]\n",
        cache.display(),
        answer.url(),
    );
    use std::fmt::Write;
    for (name, url) in judges {
        writeln!(
            config,
            "    - name: {name}\n      base-url: {url}/v1/\n      {entry}\n      keys: [{{api-key: synthetic-{name}}}]"
        )
        .unwrap();
    }
    writeln!(config, "routing:\n  providers: {{{scope}}}\nmodel-routers:\n  - {{name: smart, judge: '{judge}', models: [cheap, mid, top], providers: {{exclude: [first, second]}}}}").unwrap();
    let service = serving(&config).await;
    model_router::settings(service.0.control.view().config());
    std::fs::remove_file(cache).unwrap();
    service
}

async fn received(upstream: &StreamUpstream, index: usize) {
    tokio::time::timeout(Duration::from_secs(3), upstream.received(index))
        .await
        .unwrap();
}

async fn target(client: &mut tokio::net::TcpStream, answer: &StreamUpstream, model: &str) {
    assert_target(&response_text(client).await, answer, model);
}

fn assert_target(response: &str, answer: &StreamUpstream, model: &str) {
    assert!(response.starts_with("HTTP/1.1 200 "), "answer did not serve");
    assert!(
        response.contains(&format!("x-ck-routed-model: {model}")),
        "answer picked a different target"
    );
    assert_eq!(answer.requests(), 1);
    let captured = answer.captured();
    assert_eq!(captured[0].path, "/v1/chat/completions");
    assert_eq!(wire_model(&captured[0]), format!("up-{model}"));
    assert!(captured[0].header("authorization") == Some("Bearer synthetic-answer"));
}

fn system_one(request: &stream_upstream::Captured, name: &str) {
    assert_eq!((&*request.method, &*request.path), ("POST", "/v1/systemone"));
    assert!(
        request
            .header("authorization")
            .is_some_and(|key| key == format!("Bearer synthetic-{name}"))
    );
    assert!(request.header("user-agent") == Some("cooker"));
    let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
    let difficulty = &body["questions"]["difficulty"];
    assert_eq!(body.as_object().unwrap().len(), 3);
    assert_eq!(body["model"], "jev-wire");
    assert_eq!(body["state"], serde_json::json!({"task":"hi"}));
    assert_eq!(body["questions"].as_object().unwrap().len(), 1);
    assert_eq!(difficulty.as_object().unwrap().len(), 3);
    assert_eq!(difficulty["type"], "score");
    assert!(
        difficulty["instructions"]
            .as_str()
            .unwrap()
            .contains("depth of reasoning")
    );
    assert_eq!(difficulty["criteria"].as_array().unwrap().len(), 5);
}

#[tokio::test]
async fn system_one_uses_global_order_and_fractional_grade_without_judge_state() {
    let answer = StreamUpstream::start([Reply::json(REPLY)]).await;
    let judge = StreamUpstream::start([
        Reply::status(429, "application/json", r#"{"answers":{"difficulty":{"score":4}}}"#),
        Reply::json(SCORE),
    ])
    .await;
    let url = judge.url();
    let (rt, addr, server) = jev_service(&answer, &[("second", &url), ("first", &url)], "first, second").await;
    let mut client = send_chat(addr, CHAT, "").await;
    // 0.4 requires index 33: rounding to 0 or taking the heuristic would pick cheap (30).
    target(&mut client, &answer, "mid").await;
    let captured = judge.captured();
    assert_eq!(captured.len(), 2);
    system_one(&captured[0], "first");
    system_one(&captured[1], "second");
    for credential in rt.store.snapshot() {
        if credential.attributes["compat_name"] != "answer" {
            assert_eq!(rt.store.activity(&credential.id), Default::default());
        }
    }
    finish(rt, server).await;
}

#[tokio::test]
async fn system_one_rejects_oversized_completed_looking_score() {
    let answer = StreamUpstream::start([Reply::json(REPLY)]).await;
    let mut oversized = SCORE.as_bytes().to_vec();
    oversized.resize(REPLY_LIMIT + 1, b' ');
    let judge = StreamUpstream::start([Reply::json(oversized)]).await;
    let (rt, addr, server) = jev_service(&answer, &[("first", &judge.url())], "first").await;
    let mut client = send_chat(addr, CHAT, "").await;
    target(&mut client, &answer, "cheap").await;
    assert_eq!(judge.requests(), 1);
    system_one(&judge.captured()[0], "first");
    finish(rt, server).await;
}

#[tokio::test]
async fn system_one_does_not_follow_cross_origin_redirect() {
    let answer = StreamUpstream::start([Reply::json(REPLY)]).await;
    let redirect = StreamUpstream::start([]).await;
    let judge =
        StreamUpstream::start([Reply::status(307, "text/plain", "moved").header("location", &redirect.url())]).await;
    let (rt, addr, server) = jev_service(&answer, &[("first", &judge.url())], "first").await;
    let mut client = send_chat(addr, CHAT, "").await;
    target(&mut client, &answer, "cheap").await;
    assert_eq!(judge.requests(), 1);
    assert_eq!(redirect.requests(), 0);
    finish(rt, server).await;
}

#[tokio::test]
async fn system_one_skips_a_credential_retired_while_waiting() {
    let answer = StreamUpstream::start([Reply::json(REPLY)]).await;
    let release = Arc::new(tokio::sync::Notify::new());
    let first = StreamUpstream::start([Reply::status(503, "text/plain", "down").pause_reply(release.clone())]).await;
    let second = StreamUpstream::start([]).await;
    let replacement = StreamUpstream::start([]).await;
    let third = StreamUpstream::start([Reply::json(SCORE)]).await;
    let (rt, addr, server) = jev_service(
        &answer,
        &[
            ("first", &first.url()),
            ("second", &second.url()),
            ("third", &third.url()),
        ],
        "first, second, third",
    )
    .await;
    let mut client = send_chat(addr, CHAT, "").await;
    received(&first, 0).await;
    let mut credentials: Vec<_> = rt.store.snapshot().iter().map(|c| (**c).clone()).collect();
    let retired = credentials
        .iter_mut()
        .find(|c| c.attributes["compat_name"] == "second")
        .unwrap();
    retired.revision = 0;
    retired
        .attributes
        .insert("base_url".into(), format!("{}/v1", replacement.url()));
    retired
        .attributes
        .insert("api_key".into(), "synthetic-replacement".into());
    rt.store.reconcile(credentials);
    release.notify_one();
    target(&mut client, &answer, "mid").await;
    assert_eq!(first.requests(), 1);
    assert_eq!(second.requests(), 0);
    assert_eq!(replacement.requests(), 0);
    assert_eq!(third.requests(), 1);
    system_one(&third.captured()[0], "third");
    finish(rt, server).await;
}

#[tokio::test]
async fn system_one_shares_one_deadline_across_credentials() {
    let answer = StreamUpstream::start([Reply::json(REPLY)]).await;
    let judge = StreamUpstream::start([
        Reply::json(SCORE).first_byte_after(Duration::from_secs(60)),
        Reply::json(SCORE).first_byte_after(Duration::from_secs(60)),
        Reply::json(SCORE),
    ])
    .await;
    let url = judge.url();
    let (rt, addr, server) = jev_service(
        &answer,
        &[("first", &url), ("second", &url), ("third", &url)],
        "first, second, third",
    )
    .await;
    let mut client = send_chat(addr, CHAT, "").await;
    tokio::time::timeout(Duration::from_secs(8), target(&mut client, &answer, "mid"))
        .await
        .unwrap();
    assert_eq!(judge.requests(), 3);
    finish(rt, server).await;
}

#[tokio::test]
async fn system_one_shutdown_ends_pending_transport_without_more_sends() {
    let (_trace, warnings) = capture_jev_warnings();
    let answer = StreamUpstream::start([]).await;
    let release = Arc::new(tokio::sync::Notify::new());
    let chunk = " ".repeat(256 * 1024);
    let judge = StreamUpstream::start([
        Reply::json(chunk)
            .throttle(8192, Duration::from_millis(10))
            .pause_reply(release.clone()),
        Reply::json(SCORE),
    ])
    .await;
    let url = judge.url();
    let (rt, addr, server) = jev_service(&answer, &[("first", &url), ("second", &url)], "first, second").await;
    let mut client = send_chat(addr, CHAT, "").await;
    received(&judge, 0).await;
    rt.response_shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), response_text(&mut client))
        .await
        .unwrap();
    release.notify_one();
    let delivery = tokio::time::timeout(Duration::from_secs(2), judge.delivered(0))
        .await
        .unwrap();
    assert!(!delivery.complete, "cancelled judge transport still consumed its reply");
    assert_eq!(judge.requests(), 1);
    assert_eq!(answer.requests(), 0);
    finish(rt, server).await;
    assert!(warnings.lock().unwrap().is_empty());
}

#[tokio::test]
async fn system_one_clamps_grade_before_the_client_effort_shift() {
    let answer = StreamUpstream::start([Reply::json(REPLY)]).await;
    let judge = StreamUpstream::start([Reply::json(r#"{"answers":{"difficulty":{"score":-5}}}"#)]).await;
    let (rt, addr, server) = jev_service(&answer, &[("first", &judge.url())], "first").await;
    let body = r#"{"model":"smart","messages":[{"role":"user","content":"hi"}],"reasoning_effort":"high"}"#;
    let mut client = send_chat(addr, body, "").await;
    target(&mut client, &answer, "mid").await;
    assert_eq!(judge.requests(), 1);
    finish(rt, server).await;
}

async fn post_to(addr: std::net::SocketAddr, path: &str, body: &str) -> serde_json::Value {
    let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
    let headers = head(body).replacen("/v1/chat/completions", path, 1);
    client.write_all(format!("{headers}{body}").as_bytes()).await.unwrap();
    let response = response_text(&mut client).await;
    assert!(
        response.starts_with("HTTP/1.1 200 "),
        "Responses action did not succeed"
    );
    serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap()
}

#[tokio::test]
async fn system_one_responses_cancel_closes_mid_reply_before_any_more_sends() {
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};
    let (_trace, warnings) = capture_jev_warnings();
    let answer = StreamUpstream::start([]).await;
    let second = StreamUpstream::start([]).await;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let first = format!("http://{}", listener.local_addr().unwrap());
    let (rt, addr, server) = jev_service(
        &answer,
        &[("first", &first), ("second", &second.url())],
        "first, second",
    )
    .await;
    let queued = post_to(
        addr,
        "/v1/responses",
        r#"{"model":"smart","input":"hi","background":true}"#,
    )
    .await;
    assert_eq!(queued["status"], "queued");
    let (socket, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut peer = BufReader::new(socket);
    let mut wire = String::new();
    loop {
        assert_ne!(peer.read_line(&mut wire).await.unwrap(), 0);
        if wire.ends_with("\r\n\r\n") {
            break;
        }
    }
    assert!(wire.starts_with("POST /v1/systemone HTTP/1.1\r\n"));
    let length = wire
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .unwrap();
    let mut request = vec![0; length];
    peer.read_exact(&mut request).await.unwrap();
    // Deliver a plausible grade in a chunk without completing the response document.
    peer.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{SCORE}\r\n",
            SCORE.len()
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let cancel_path = format!("/v1/responses/{}/cancel", queued["id"].as_str().unwrap());
    assert_eq!(post_to(addr, &cancel_path, "").await["status"], "cancelled");
    let closed = tokio::time::timeout(Duration::from_secs(2), peer.read_u8())
        .await
        .unwrap();
    assert!(matches!(
        closed.unwrap_err().kind(),
        std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
    ));
    assert_eq!(answer.requests(), 0);
    assert_eq!(second.requests(), 0);
    finish(rt, server).await;
    assert!(warnings.lock().unwrap().is_empty());
}

#[tokio::test]
async fn system_one_respects_live_cooldown_without_probing_chat() {
    initial_cooldown("zen/grade").await;
}

#[tokio::test]
async fn system_one_respects_the_selection_model_cooldown() {
    initial_cooldown("grade").await;
}

async fn initial_cooldown(model: &str) {
    let answer = StreamUpstream::start([Reply::json(REPLY)]).await;
    let judge = StreamUpstream::start([Reply::json(SCORE)]).await;
    let (rt, addr, server) = jev_service(&answer, &[("first", &judge.url())], "first").await;
    let id = cool(&rt, "first", model);
    let mut client = send_chat(addr, CHAT, "").await;
    let response = response_text(&mut client).await;
    let trace = posts(&judge);
    assert!(trace.is_empty(), "cooled judge received {trace:?}");
    assert_target(&response, &answer, "cheap");
    assert_eq!(rt.store.activity(&id), Default::default());
    finish(rt, server).await;
}

fn cool(rt: &Runtime, provider: &str, model: &str) -> String {
    use ck_quota::upstream::{Action, CoolingRules, Failed, Observed};
    let credential = rt
        .store
        .snapshot()
        .into_iter()
        .find(|c| c.attributes["compat_name"] == provider)
        .unwrap();
    let cooldowns = rt.control.selector().upstream();
    cooldowns.apply(
        &credential.id,
        model,
        &Observed::Failure(Failed {
            status: 429,
            go_status: 429,
            retry_after: Some(Duration::from_secs(60)),
            action: Action {
                cooldown: true,
                ..Action::default()
            },
            ..Failed::default()
        }),
        &CoolingRules::default(),
        cooldowns.outside_selection_generation(),
        cooldowns.dispatch(),
        Instant::now(),
    );
    assert!(cooldowns.cooling(&credential.id, model, Instant::now()));
    credential.id.clone()
}

fn posts(upstream: &StreamUpstream) -> Vec<(String, String, String)> {
    upstream
        .captured()
        .iter()
        .map(|request| (request.method.clone(), request.path.clone(), wire_model(request)))
        .collect()
}

#[tokio::test]
async fn system_one_rejects_an_unmapped_case_folded_prefix() {
    let answer = StreamUpstream::start([Reply::json(REPLY)]).await;
    let judge = StreamUpstream::start([Reply::json(SCORE)]).await;
    let (rt, addr, server) = configured_jev_service(
        &answer,
        &[("first", &judge.url())],
        "JEV/grade",
        "prefix: jev\n      models: [{name: ordinary-wire, alias: grade}]",
        "order: [first]",
    )
    .await;
    let mut client = send_chat(addr, CHAT, "").await;
    let response = response_text(&mut client).await;
    let trace = posts(&judge);
    assert!(trace.is_empty(), "unmapped judge sent {trace:?}");
    assert_target(&response, &answer, "cheap");
    finish(rt, server).await;
}

#[tokio::test]
async fn system_one_keeps_explicit_prefix_exception_and_registered_wire_spelling() {
    let answer = StreamUpstream::start([Reply::json(REPLY)]).await;
    let judge = StreamUpstream::start([Reply::json(SCORE)]).await;
    let (rt, addr, server) = configured_jev_service(
        &answer,
        &[("first", &judge.url())],
        "jev/GrAdE(high)",
        "prefix: jev\n      models: [{name: JeV-Wire, alias: grade}]",
        "order: [first], exclude: [first]",
    )
    .await;
    let mut client = send_chat(addr, CHAT, "").await;
    target(&mut client, &answer, "mid").await;
    assert_eq!(
        posts(&judge),
        [("POST".into(), "/v1/systemone".into(), "JeV-Wire(high)".into())]
    );
    finish(rt, server).await;
}

#[tokio::test]
async fn system_one_rechecks_selection_cooldown_before_send() {
    cooldown_between_attempts("grade", CooldownTiming::DuringJudge).await;
}

#[tokio::test]
async fn system_one_rechecks_execution_cooldown_before_send() {
    cooldown_between_attempts("zen/grade", CooldownTiming::DuringJudge).await;
}

#[tokio::test]
async fn system_one_filters_initial_selection_cooldown_before_any_send() {
    cooldown_between_attempts("grade", CooldownTiming::BeforeJudge).await;
}

#[tokio::test]
async fn system_one_filters_initial_execution_cooldown_before_any_send() {
    cooldown_between_attempts("zen/grade", CooldownTiming::BeforeJudge).await;
}

enum CooldownTiming {
    BeforeJudge,
    DuringJudge,
}

async fn cooldown_between_attempts(model: &str, timing: CooldownTiming) {
    let answer = StreamUpstream::start([Reply::json(REPLY)]).await;
    let release = Arc::new(tokio::sync::Notify::new());
    let first = StreamUpstream::start([Reply::status(503, "text/plain", "down").pause_reply(release.clone())]).await;
    let second = StreamUpstream::start([Reply::json(SCORE)]).await;
    let (rt, addr, server) = jev_service(
        &answer,
        &[("first", &first.url()), ("second", &second.url())],
        "first, second",
    )
    .await;
    let cooldowns = rt.control.selector().upstream();
    let initial = match timing {
        CooldownTiming::BeforeJudge => Some(cool(&rt, "second", model)),
        CooldownTiming::DuringJudge => None,
    };
    let mut client = send_chat(addr, CHAT, "").await;
    received(&first, 0).await;
    assert!(cooldowns.rotations_is_empty());
    let id = match initial {
        Some(id) => {
            // Lift the cooldown while the first send is gated. The initial filter must
            // already have removed the second credential; the pre-send guard cannot.
            assert_eq!(cooldowns.reset_cooldowns(&id), [model]);
            id
        }
        None => cool(&rt, "second", model),
    };
    assert_eq!(rt.store.activity(&id), Default::default());
    release.notify_one();
    let response = response_text(&mut client).await;
    assert_eq!(first.requests(), 1);
    system_one(&first.captured()[0], "first");
    let trace = posts(&second);
    assert!(trace.is_empty(), "cooled judge ({model}) received {trace:?}");
    assert_target(&response, &answer, "cheap");
    assert_eq!(rt.store.activity(&id), Default::default());
    assert_eq!(
        cooldowns.cooling(&id, model, Instant::now()),
        matches!(timing, CooldownTiming::DuringJudge)
    );
    finish(rt, server).await;
}

#[tokio::test]
async fn system_one_warns_once_when_exhausted_with_a_live_owner() {
    let (_trace, warnings) = capture_jev_warnings();
    let answer = StreamUpstream::start([Reply::json(REPLY)]).await;
    let judge = StreamUpstream::start([
        Reply::status(503, "text/plain", "untrusted upstream detail"),
        Reply::json(r#"{"answers":{"difficulty":{"score":"untrusted score"}}}"#),
    ])
    .await;
    let url = judge.url();
    let (rt, addr, server) = jev_service(&answer, &[("first", &url), ("second", &url)], "first, second").await;
    let mut client = send_chat(addr, CHAT, "").await;
    target(&mut client, &answer, "cheap").await;
    assert_eq!(judge.requests(), 2);
    system_one(&judge.captured()[0], "first");
    system_one(&judge.captured()[1], "second");
    finish(rt, server).await;
    assert_eq!(
        *warnings.lock().unwrap(),
        [true],
        "expected one warning with only the fixed message"
    );
}

// These mounted tests use a current-thread runtime, so the subscriber sees its spawned tasks.
fn capture_jev_warnings() -> (tracing::dispatcher::DefaultGuard, Arc<std::sync::Mutex<Vec<bool>>>) {
    use tracing::field::{Field, Visit};
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

    #[derive(Clone, Default)]
    struct Warnings(Arc<std::sync::Mutex<Vec<bool>>>);

    struct Message(bool);
    impl Visit for Message {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.record_str(field, &format!("{value:?}"));
        }
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0 = field.name() == "message"
                && value == "model router: System One judge gave no grade; using request signals";
        }
    }

    impl<S: tracing::Subscriber> Layer<S> for Warnings {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            let metadata = event.metadata();
            if metadata.target() == "ck_server::flow::router::system_one" && metadata.level() == &tracing::Level::WARN {
                let mut message = Message(false);
                event.record(&mut message);
                self.0.lock().unwrap().push(metadata.fields().len() == 1 && message.0);
            }
        }
    }

    let warnings = Warnings::default();
    let subscriber = tracing_subscriber::registry().with(warnings.clone());
    let guard = tracing::subscriber::set_default(subscriber);
    (guard, warnings.0)
}
