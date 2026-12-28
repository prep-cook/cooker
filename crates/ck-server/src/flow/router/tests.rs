use std::time::Duration;

use tokio::io::AsyncWriteExt;

use super::*;

#[path = "tests/benchmarks.rs"]
mod benchmarks;

#[path = "tests/dispatch.rs"]
mod dispatch;

#[path = "tests/effort.rs"]
mod effort;

#[path = "tests/non_compat.rs"]
mod non_compat;

#[path = "tests/system_one.rs"]
mod system_one;

#[tokio::test]
async fn model_router_rebinds_revision_and_destination_before_sending() {
    let old = stream_upstream::StreamUpstream::start([]).await;
    let replacement = stream_upstream::StreamUpstream::start([stream_upstream::Reply::json(REPLY)]).await;
    let text = format!(
        "api-keys:\n  openai-compatibility:\n    - {{name: probe, base-url: '{}/v1', keys: [{{api-key: synthetic-old}}], models: [{{name: up-model, alias: top}}]}}\nmodel-routers:\n  - {{name: smart, judge: judge, models: [top]}}\nrouting:\n  retry: {{max-retry-credentials: 1}}\n",
        old.url()
    );
    let (rt, addr, server) = serving(&text).await;
    let (ready, selected) = oneshot::channel();
    let (resume, release) = oneshot::channel();
    *rt.before_dispatch.lock().unwrap() = Some(crate::testing::DispatchGate { ready, release });
    let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
    let body = r#"{"model":"smart","messages":[{"role":"user","content":"hi"}]}"#;
    client
        .write_all(format!("{}{body}", head(body)).as_bytes())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), selected)
        .await
        .unwrap()
        .unwrap();
    let mut next = (*rt.store.snapshot().pop().unwrap()).clone();
    next.revision = 0;
    next.attributes.insert("api_key".into(), "synthetic-new".into());
    next.attributes
        .insert("base_url".into(), format!("{}/v1", replacement.url()));
    next.metadata
        .insert("models".into(), serde_json::json!([{"name":"up-model","alias":"TOP"}]));
    rt.store.reconcile(vec![next]);
    resume.send(()).unwrap();
    let answer = response_text(&mut client).await;
    assert!(answer.starts_with("HTTP/1.1 200 "));
    assert!(answer.contains("x-ck-routed-model: top"));
    assert!(old.captured().is_empty());
    let captured = replacement.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(wire_model(&captured[0]), "up-model");
    assert!(captured[0].header("authorization") == Some("Bearer synthetic-new"));
    server.abort();
    let _ = server.await;
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn model_router_rejects_a_remapped_wire_model_outside_the_pinned_registry() {
    routed_remap(false, "new-wire").await;
}

#[tokio::test]
async fn model_router_rejects_a_remapped_private_wire_model() {
    routed_remap(true, "new-wire").await;
}

#[tokio::test]
async fn model_router_rejects_outer_wire_spelling_change() {
    routed_remap(false, "OLD-WIRE").await;
}

#[tokio::test]
async fn model_router_rejects_private_wire_spelling_change() {
    routed_remap(true, "OLD-WIRE").await;
}

async fn routed_remap(private: bool, new_wire: &str) {
    let remapped = stream_upstream::StreamUpstream::start([stream_upstream::Reply::json(REPLY)]).await;
    let fallback = stream_upstream::StreamUpstream::start([
        stream_upstream::Reply::json(REPLY),
        stream_upstream::Reply::json(REPLY),
    ])
    .await;
    let cache = std::env::temp_dir().join(format!("ck-router-{}.json", uuid::Uuid::new_v4().simple()));
    let (alias, benchmarks, outer) = if private {
        std::fs::write(&cache, r#"{"fetchedAt":0,"data":[{"name":"top","evaluations":{"artificial_analysis_intelligence_index":70},"artificial_analysis_intelligence_index_cost":{"cost_per_task":{"total_cost":1}}}]}"#).unwrap();
        (
            "judge",
            format!("artificial-analysis: {{cache-file: '{}'}}\n", cache.display()),
            ", {name: answer-wire, alias: top}",
        )
    } else {
        ("top", String::new(), "")
    };
    let text = format!(
        "{benchmarks}api-keys:\n  openai-compatibility:\n    - {{name: first, base-url: '{}/v1', keys: [{{api-key: synthetic-first}}], models: [{{name: old-wire, alias: {alias}}}]}}\n    - {{name: second, base-url: '{}/v1', keys: [{{api-key: synthetic-second}}], models: [{{name: pinned-wire, alias: {alias}}}{outer}]}}\nmodel-routers:\n  - {{name: smart, judge: judge, models: [top]}}\nrouting:\n  providers: {{order: [first, second]}}\n  retry: {{max-retry-credentials: 1}}\n",
        remapped.url(),
        fallback.url()
    );
    let (rt, addr, server) = serving(&text).await;
    let (ready, selected) = oneshot::channel();
    let (resume, release) = oneshot::channel();
    *rt.before_dispatch.lock().unwrap() = Some(crate::testing::DispatchGate { ready, release });
    let mut client = send_chat(addr, CHAT, "").await;
    tokio::time::timeout(Duration::from_secs(10), selected)
        .await
        .unwrap()
        .unwrap();
    let mut next: Vec<_> = rt.store.snapshot().iter().map(|c| (**c).clone()).collect();
    let changed = next
        .iter_mut()
        .find(|c| c.attributes.get("compat_name").is_some_and(|name| name == "first"))
        .unwrap();
    let (id, old_revision) = (changed.id.clone(), changed.revision);
    changed.revision = 0;
    changed
        .metadata
        .insert("models".into(), serde_json::json!([{"name":new_wire,"alias":alias}]));
    rt.store.reconcile(next);
    let live = rt.store.snapshot().into_iter().find(|c| c.id == id).unwrap();
    assert_ne!(live.revision, old_revision);
    resume.send(()).unwrap();
    let answer = response_text(&mut client).await;
    if private {
        std::fs::remove_file(cache).unwrap();
    }
    assert!(answer.starts_with("HTTP/1.1 200 "), "remap did not serve");
    let unexpected: Vec<_> = remapped.captured().iter().map(wire_model).collect();
    assert!(unexpected.is_empty(), "old request sent to {unexpected:?}");
    assert!(answer.contains("x-ck-routed-provider: second"));
    let expected = if private {
        &["pinned-wire", "answer-wire"][..]
    } else {
        &["pinned-wire"][..]
    };
    assert_eq!(fallback.captured().iter().map(wire_model).collect::<Vec<_>>(), expected);
    finish(rt, server).await;
}

const CHAT: &str = r#"{"model":"smart","messages":[{"role":"user","content":"hi"}]}"#;
const STRICT_CHAT: &str = r#"{"model":"smart","messages":[{"role":"user","content":"hi"}],"response_format":{"type":"json_schema","json_schema":{"name":"test","strict":true,"schema":{"type":"object","properties":{},"additionalProperties":false}}}}"#;

#[tokio::test]
async fn model_router_does_not_bind_an_all_local_schema_refusal() {
    routed_schema_refusal("glm-5.3-flash", false).await;
}

#[tokio::test]
async fn model_router_does_not_spend_the_only_send_on_a_schema_refusal() {
    routed_schema_refusal("admissible-wire", true).await;
}

/// The names are outside ASCII, as a configuration may have them; the headers carry them.
async fn routed_schema_refusal(second_model: &str, serves: bool) {
    let first = stream_upstream::StreamUpstream::start([]).await;
    let second = stream_upstream::StreamUpstream::start([
        stream_upstream::Reply::json(REPLY),
        stream_upstream::Reply::json(REPLY),
    ])
    .await;
    let text = format!(
        "api-keys:\n  openai-compatibility:\n    - {{name: first, base-url: '{}/v1', keys: [{{api-key: synthetic-first}}], models: [{{name: glm-5.3, alias: 顶层}}]}}\n    - {{name: 第二, base-url: '{}/v1', keys: [{{api-key: synthetic-second}}], models: [{{name: {second_model}, alias: 顶层}}]}}\nmodel-routers:\n  - {{name: smart, judge: judge, models: [顶层], fallback-models: 1}}\nrouting:\n  session-affinity: true\n  providers: {{order: [first, 第二]}}\n  retry: {{max-retry-credentials: 1}}\n",
        first.url(),
        second.url()
    );
    let (rt, addr, server) = serving(&text).await;
    let mut client = send_chat(addr, STRICT_CHAT, "x-session-id: schema-session\r\n").await;
    let answer = response_text(&mut client).await;
    assert!(first.captured().is_empty());
    let credential_activity = |provider: &str| {
        let id = rt
            .store
            .snapshot()
            .iter()
            .find(|c| c.attributes["compat_name"] == provider)
            .unwrap()
            .id
            .clone();
        rt.store.activity(&id)
    };
    assert_eq!(
        credential_activity("first"),
        Default::default(),
        "local refusal changed credential activity"
    );
    assert_eq!(rt.store.stats().failure, 0);
    if serves {
        assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
        assert!(answer.contains("x-ck-routed-model: 顶层"), "{answer}");
        assert!(answer.contains("x-ck-routed-provider: 第二"), "{answer}");
        assert_eq!(
            second.captured().iter().map(wire_model).collect::<Vec<_>>(),
            [second_model]
        );
        let mut next = send_chat(addr, CHAT, "x-session-id: schema-session\r\n").await;
        let next = response_text(&mut next).await;
        assert!(next.contains("x-ck-routed-provider: 第二"), "{next}");
        assert!(first.captured().is_empty());
        assert_eq!(second.captured().len(), 2);
    } else {
        assert!(answer.starts_with("HTTP/1.1 400 "), "{answer}");
        assert!(answer.contains("destination"), "{answer}");
        assert!(second.captured().is_empty());
        assert_eq!(credential_activity("第二"), Default::default());
        assert!(
            rt.control.selector().affinity_is_empty(),
            "a refused target acquired affinity"
        );
    }
    finish(rt, server).await;
}

async fn send_chat(addr: std::net::SocketAddr, body: &str, headers: &str) -> tokio::net::TcpStream {
    let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = head(body).replacen("connection: close", &format!("{headers}connection: close"), 1);
    client.write_all(format!("{head}{body}").as_bytes()).await.unwrap();
    client
}

fn wire_model(request: &stream_upstream::Captured) -> String {
    serde_json::from_slice::<serde_json::Value>(&request.body).unwrap()["model"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn finish(rt: Arc<Runtime>, server: tokio::task::JoinHandle<std::io::Result<()>>) {
    server.abort();
    let _ = server.await;
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn preview_skips_zero_weight() {
    let upstream = stream_upstream::StreamUpstream::start([stream_upstream::Reply::json(REPLY)]).await;
    let text = format!(
        "routing: {{strategy: weighted-round-robin}}
api-keys:
  openai-compatibility:
    - {{name: first, base-url: '{0}/v1', keys: [{{api-key: fake-a, weight: 0}}], models: [{{name: a}}]}}
    - {{name: second, base-url: '{0}/v1', keys: [{{api-key: fake-b, weight: 1}}], models: [{{name: b}}]}}
model-routers: [{{name: smart, judge: nobody, models: [a, b]}}]",
        upstream.url()
    );
    let (rt, addr, server) = serving(&text).await;
    let answer = response_text(&mut send_chat(addr, CHAT, "").await).await;
    assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
    assert_eq!(wire_model(&upstream.captured()[0]), "b");
    finish(rt, server).await;
}

#[tokio::test]
async fn unrated_fallback_sticks() {
    use stream_upstream::{Reply, StreamUpstream};
    let upstream = StreamUpstream::start([
        Reply::status(503, "application/json", BOOM),
        Reply::json(REPLY),
        Reply::json(REPLY),
    ])
    .await;
    let text = format!(
        "routing: {{cooldown: {{transient-error-cooldown-seconds: -1}}}}
api-keys:
  openai-compatibility:
    - name: mock
      base-url: '{}/v1'
      keys: [{{api-key: fake-key}}]
      models: [{{name: a}}, {{name: b}}]
model-routers: [{{name: smart, judge: nobody, models: [a, b], fallback-models: 1}}]",
        upstream.url()
    );
    let (rt, addr, server) = serving(&text).await;
    for _ in 0..2 {
        let mut client = send_chat(addr, CHAT, "x-session-id: fallback\r\n").await;
        let answer = response_text(&mut client).await;
        assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
    }
    assert_eq!(
        upstream.captured().iter().map(wire_model).collect::<Vec<_>>(),
        ["a", "b", "b"]
    );
    finish(rt, server).await;
}
