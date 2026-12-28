use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;

use tokio::sync::Notify;
use tokio::time::timeout;

use super::*;

const DEADLINE: Duration = Duration::from_secs(10);

struct CacheDir(PathBuf);

impl CacheDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("model-router-aa-{}", uuid::Uuid::new_v4().simple()));
        std::fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
}

impl Drop for CacheDir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn models(cheap: u32, mid: u32, top: u32) -> serde_json::Value {
    serde_json::json!([
        row("Cheap One", cheap, 1),
        row("Mid One", mid, 2),
        row("Top One", top, 3)
    ])
}

fn row(name: &str, index: u32, cost: u32) -> serde_json::Value {
    serde_json::json!({
        "name": name,
        "evaluations": {"artificial_analysis_intelligence_index": index},
        "artificial_analysis_intelligence_index_cost": {"cost_per_task": {"total_cost": cost}}
    })
}

fn config(
    answer: &stream_upstream::StreamUpstream,
    aa: &stream_upstream::StreamUpstream,
    cache: &CacheDir,
    key: &str,
) -> String {
    format!(
        "artificial-analysis: {{url: '{}/aa', api-key: '{key}', cache-file: '{}'}}
api-keys:
  openai-compatibility:
    - name: answer
      base-url: '{}/v1'
      keys: [{{api-key: synthetic-answer}}]
      models:
        - {{name: up-cheap, alias: cheap, display-name: Cheap One}}
        - {{name: up-mid, alias: mid, display-name: Mid One}}
        - {{name: up-top, alias: top, display-name: Top One}}
        - {{name: up-judge, alias: judge}}
model-routers:
  - {{name: smart, judge: judge, models: [cheap, mid, top], fallback-models: 1}}
routing:
  retry: {{max-retry-credentials: 1}}
",
        aa.url(),
        cache.0.join("benchmarks.json").display(),
        answer.url(),
    )
}

#[tokio::test]
async fn model_router_aa_keeps_the_ranking_pinned_across_refresh_and_fallback() {
    let aa_release = Arc::new(Notify::new());
    let grade_release = Arc::new(Notify::new());
    let aa = stream_upstream::StreamUpstream::start([stream_upstream::Reply::json(
        serde_json::json!({"data": models(70, 50, 30)}).to_string(),
    )
    .pause_reply(aa_release.clone())])
    .await;
    let grade = REPLY.replace("\"content\":\"hi\"", "\"content\":\"4\"");
    let answer = stream_upstream::StreamUpstream::start([
        stream_upstream::Reply::json(grade.clone()).pause_reply(grade_release.clone()),
        stream_upstream::Reply::status(500, "application/json", BOOM),
        stream_upstream::Reply::json(REPLY),
        stream_upstream::Reply::json(grade),
        stream_upstream::Reply::json(REPLY),
    ])
    .await;
    let cache = CacheDir::new();
    let cache_file = cache.0.join("benchmarks.json");
    std::fs::write(
        &cache_file,
        serde_json::json!({"fetchedAt": 0, "data": models(30, 50, 70)}).to_string(),
    )
    .unwrap();
    let key = uuid::Uuid::new_v4().simple().to_string();
    let (rt, addr, server) = serving(&config(&answer, &aa, &cache, &key)).await;
    let mut plans = rt.aa_benchmarks.planned();
    rt.start_aa_benchmarks();
    timeout(DEADLINE, aa.received(0)).await.unwrap();
    assert!(aa.captured()[0].header("x-api-key") == Some(key.as_str()));
    plans.borrow_and_update();
    let mut earlier = send_chat(addr, CHAT, "x-session-id: before-refresh\r\n").await;
    timeout(DEADLINE, answer.received(0)).await.unwrap();
    aa_release.notify_one();
    timeout(DEADLINE, plans.changed()).await.unwrap().unwrap();
    assert_eq!(
        rt.aa_benchmarks.snapshot().unwrap().variants("Cheap One")[0].index,
        70.0
    );
    grade_release.notify_one();
    let earlier = response_text(&mut earlier).await;
    assert!(earlier.starts_with("HTTP/1.1 200 "));
    assert!(earlier.contains("x-ck-routed-model: mid"));
    let mut later = send_chat(addr, CHAT, "x-session-id: after-refresh\r\n").await;
    let later = response_text(&mut later).await;
    assert!(later.starts_with("HTTP/1.1 200 "));
    assert!(later.contains("x-ck-routed-model: cheap"));
    assert_eq!(
        answer.captured().iter().map(wire_model).collect::<Vec<_>>(),
        ["up-judge", "up-top", "up-mid", "up-judge", "up-cheap"]
    );
    assert_eq!(aa.requests(), 1);
    finish(rt, server).await;
}

/// Two turns of one session, graded 4 then 0, over `listed`; the models sent to, judge included.
async fn two_turns(listed: &str, second: Vec<stream_upstream::Reply>) -> Vec<String> {
    let grade = |level: &str| {
        stream_upstream::Reply::json(REPLY.replace("\"content\":\"hi\"", &format!("\"content\":\"{level}\"")))
    };
    let aa = stream_upstream::StreamUpstream::start([]).await;
    let mut replies = vec![grade("4"), stream_upstream::Reply::json(REPLY), grade("0")];
    replies.extend(second);
    let answer = stream_upstream::StreamUpstream::start(replies).await;
    let cache = CacheDir::new();
    std::fs::write(
        cache.0.join("benchmarks.json"),
        serde_json::json!({"fetchedAt": 0, "data": models(30, 50, 70)}).to_string(),
    )
    .unwrap();
    let config = config(&answer, &aa, &cache, "").replace("[cheap, mid, top]", listed);
    let (rt, addr, server) = serving(&config).await;
    for _ in 0..2 {
        let mut client = send_chat(addr, CHAT, "x-session-id: one\r\n").await;
        let response = response_text(&mut client).await;
        assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
    }
    let sent = answer.captured().iter().map(wire_model).collect();
    finish(rt, server).await;
    sent
}

#[tokio::test]
async fn a_kept_model_that_fails_falls_back_within_the_new_turns_requirement() {
    let second = vec![
        stream_upstream::Reply::status(500, "application/json", BOOM),
        stream_upstream::Reply::json(REPLY),
    ];
    assert_eq!(
        two_turns("[cheap, mid, top]", second).await,
        ["up-judge", "up-top", "up-judge", "up-top", "up-cheap"]
    );
}

#[tokio::test]
async fn a_pinned_level_with_spaces_keeps_its_session() {
    let second = vec![stream_upstream::Reply::json(REPLY)];
    assert_eq!(
        two_turns("[cheap, 'top( high )']", second).await,
        ["up-judge", "up-top", "up-judge", "up-top"]
    );
}

#[tokio::test]
async fn model_router_aa_cold_cache_without_a_key_uses_first_model_without_judging_or_fetching() {
    let aa = stream_upstream::StreamUpstream::start([]).await;
    let answer = stream_upstream::StreamUpstream::start([stream_upstream::Reply::json(REPLY)]).await;
    let cache = CacheDir::new();
    let (rt, addr, server) = serving(&config(&answer, &aa, &cache, "")).await;
    let mut plans = rt.aa_benchmarks.planned();
    rt.start_aa_benchmarks();
    timeout(DEADLINE, plans.changed()).await.unwrap().unwrap();
    assert!(plans.borrow().is_none());
    let mut client = send_chat(addr, CHAT, "").await;
    let response = response_text(&mut client).await;
    assert!(response.starts_with("HTTP/1.1 200 "));
    assert!(response.contains("x-ck-routed-model: cheap"));
    assert_eq!(
        answer.captured().iter().map(wire_model).collect::<Vec<_>>(),
        ["up-cheap"]
    );
    finish(rt, server).await;
    assert_eq!(aa.requests(), 0);
    assert_eq!(cache.0.read_dir().unwrap().count(), 0);
}

#[tokio::test]
async fn unrated_binding_keeps_rated_fallback() {
    use stream_upstream::{Reply, StreamUpstream};
    let cache = CacheDir::new();
    let file = cache.0.join("benchmarks.json");
    let data = serde_json::json!({"fetchedAt":0,"data":[row("Top One", 70, 1)]});
    std::fs::write(&file, data.to_string()).unwrap();
    let busy = Reply::status(503, "application/json", BOOM);
    let upstream = StreamUpstream::start([busy.clone(), Reply::json(REPLY), busy, Reply::json(REPLY)]).await;
    let text = format!(
        "artificial-analysis: {{cache-file: '{}'}}
routing: {{cooldown: {{transient-error-cooldown-seconds: -1}}}}
api-keys:
  openai-compatibility:
    - name: mock
      base-url: '{}/v1'
      keys: [{{api-key: fake-key}}]
      models: [{{name: a}}, {{name: b}}, {{name: top, display-name: Top One}}]
model-routers: [{{name: smart, judge: nobody, models: [a, b, top], fallback-models: 1}}]",
        file.display(),
        upstream.url()
    );
    let (rt, addr, server) = serving(&text).await;
    let continuation = CHAT.replace("user", "assistant");
    for body in [CHAT, &continuation] {
        let mut client = send_chat(addr, body, "x-session-id: fallback\r\n").await;
        let answer = response_text(&mut client).await;
        assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
    }
    assert_eq!(
        upstream.captured().iter().map(wire_model).collect::<Vec<_>>(),
        ["top", "a", "a", "top"]
    );
    finish(rt, server).await;
}
