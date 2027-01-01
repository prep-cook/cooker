//! The attempt of a departed client is cut after thirty seconds if its upstream does not end the
//! answer: what the upstream had reported by then is charged, whatever the client's protocol.

use std::collections::HashSet;

use futures_util::SinkExt as _;
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

use super::*;

/// When upstream first reports usage.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Reports {
    BeforeTheClientLeaves,
    After,
}

async fn never_ends(kind: Kind, client: Client, reports: Reports) {
    let label = format!("{kind:?}, {client:?} client, never ends, usage {reports:?}");
    let trace = uuid::Uuid::new_v4().to_string();
    let mut parts = kind.answer(&trace)[..3].to_vec();
    let running = kind.running(&trace);
    let reported = if running.is_some() { RUNNING } else { 0 };
    let (sent, seen) = match reports {
        Reports::BeforeTheClientLeaves if running.is_some() => (parts.len() + 1, " and"),
        _ => (parts.len(), "hi"),
    };
    parts.extend(running);
    // A Gemini client may get an event only once the next one arrived.
    let seen = (!matches!(client, Client::Gemini)).then_some(seen);
    let mut departed = depart(kind, client, METERED, &parts[..sent], seen, &label).await;
    departed.upstream.release(&parts[sent..]).await;
    cut(departed, &label, reported).await;
}

/// The attempt is cut at the limit, and `charged` tokens are recorded and debited.
async fn cut(departed: Departed, label: &str, charged: u64) {
    let open = departed.ended(label, charged, charged).await;
    assert!((29 * SECOND..31 * SECOND).contains(&open), "{label}: {open:?}");
}

/// An Antigravity event with `text` and `usage`, `finished` or not.
fn event(trace: &str, text: &str, finished: bool, usage: Value) -> Part {
    let mut body = gemini(Some(text), finished, None);
    body["usageMetadata"] = usage;
    Part::Data(Kind::Antigravity.event(&body, trace))
}

#[tokio::test]
async fn an_interactions_answer_that_never_ends_is_cut() {
    never_ends(Kind::Interactions, Client::Chat, Reports::BeforeTheClientLeaves).await;
}

#[tokio::test]
async fn an_ai_studio_answer_that_never_ends_is_cut_and_its_usage_charged() {
    for reports in [Reports::BeforeTheClientLeaves, Reports::After] {
        never_ends(Kind::AiStudio, Client::Chat, reports).await;
    }
}

#[tokio::test]
async fn an_antigravity_answer_that_never_ends_is_cut_and_its_usage_charged() {
    for client in CLIENTS {
        never_ends(Kind::Antigravity, client, Reports::BeforeTheClientLeaves).await;
    }
}

#[tokio::test]
async fn antigravity_usage_first_reported_after_the_client_left_is_charged() {
    for client in CLIENTS {
        never_ends(Kind::Antigravity, client, Reports::After).await;
    }
}

#[tokio::test]
async fn antigravity_usage_reported_before_any_content_is_charged() {
    for client in CLIENTS {
        let label = format!("{client:?} client, usage before content");
        let body = gemini(Some(""), false, Some(1));
        let event = Kind::Antigravity.event(&body, &uuid::Uuid::new_v4().to_string());
        let parts = [Part::Head, Part::Data(event)];
        let departed = depart(Kind::Antigravity, client, METERED, &parts, None, &label).await;
        cut(departed, &label, RUNNING).await;
    }
}

/// The prompt count in one event and the output count in the next.
#[tokio::test]
async fn antigravity_counts_from_two_events_are_charged() {
    for client in CLIENTS {
        let label = format!("{client:?} client, counts in two events");
        let trace = uuid::Uuid::new_v4().to_string();
        let parts = [
            Part::Head,
            event(&trace, "hi", false, json!({"promptTokenCount": 3})),
            event(&trace, " and", false, json!({"candidatesTokenCount": 1})),
        ];
        let departed = depart(Kind::Antigravity, client, METERED, &parts, None, &label).await;
        cut(departed, &label, RUNNING).await;
    }
}

/// The Responses translator also reads an event that is not wrapped in `response`.
#[tokio::test]
async fn antigravity_usage_in_an_event_without_a_response_is_charged() {
    let label = "bare usage";
    let trace = uuid::Uuid::new_v4().to_string();
    let bare = json!({"usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 1}});
    let parts = [
        Part::Head,
        Part::Data(Kind::Antigravity.event(&gemini(Some("hi"), false, None), &trace)),
        Part::Data(format!("data: {bare}\n\n")),
    ];
    let departed = depart(Kind::Antigravity, Client::Responses, METERED, &parts, None, label).await;
    cut(departed, label, RUNNING).await;
}

/// The upstream's counts take the place of the published ones alone: the service tier a Gemini
/// client's stream published stays in the record.
#[tokio::test]
async fn the_service_tier_of_a_cut_antigravity_answer_is_recorded() {
    let label = "service tier";
    let trace = uuid::Uuid::new_v4().to_string();
    let usage = json!({"promptTokenCount": 3, "candidatesTokenCount": 1, "serviceTier": "flex"});
    let parts = [
        Part::Head,
        event(&trace, "hi", false, usage),
        Part::Data(Kind::Antigravity.event(&gemini(Some(" and"), false, None), &trace)),
    ];
    let mut departed = depart(Kind::Antigravity, Client::Gemini, METERED, &parts, None, label).await;
    departed.settled(label).await;
    let record = one_record(&departed.gateway);
    assert_eq!(record["response_service_tier"], "flex", "{record}");
    assert_eq!(record["tokens"]["total_tokens"], RUNNING, "{record}");
    departed.debited(label, RUNNING).await;
}

/// The one usage record the gateway wrote.
fn one_record(gateway: &Gateway) -> Value {
    let records = gateway.rt.usage_queue().pop_oldest(10);
    assert_eq!(records.len(), 1);
    serde_json::from_slice(&records[0]).unwrap()
}

#[tokio::test]
async fn a_drained_answer_charges_split_reports() {
    for (first, last, charged) in [
        (
            json!({"promptTokenCount": 3}),
            json!({"candidatesTokenCount": 1}),
            RUNNING,
        ),
        (
            json!({"promptTokenCount": 3, "totalTokenCount": 3}),
            json!({"promptTokenCount": 3, "candidatesTokenCount": 1000}),
            1003,
        ),
        (
            json!({"promptTokenCount": 3, "totalTokenCount": 7}),
            json!({"serviceTier": "flex"}),
            7,
        ),
    ] {
        let label = &format!("ends within the limit: {first}, {last}");
        let trace = uuid::Uuid::new_v4().to_string();
        let parts = [
            Part::Head,
            event(&trace, "hi", false, first),
            event(&trace, " there", true, last),
        ];
        let mut departed = depart(Kind::Antigravity, Client::Chat, METERED, &parts[..2], Some("hi"), label).await;
        departed.upstream.release(&parts[2..]).await;
        departed.upstream.end().await;
        let open = departed.ended(label, charged, charged).await;
        assert!(open < SECOND, "{label}: {open:?}");
    }
}

#[tokio::test]
async fn shutdown_charges_unpublished_usage() {
    let label = "shutdown";
    let trace = uuid::Uuid::new_v4().to_string();
    let mut parts = Kind::Antigravity.answer(&trace)[..3].to_vec();
    parts.extend(Kind::Antigravity.running(&trace));
    let departed = depart(Kind::Antigravity, Client::Chat, METERED, &parts, Some(" and"), label).await;
    tokio::time::sleep(5 * SECOND).await;
    departed.gateway.rt.response_cut.cancel();
    let open = departed.ended(label, RUNNING, RUNNING).await;
    assert!((5 * SECOND..6 * SECOND).contains(&open), "{label}: {open:?}");
}

/// The lookup of a grounding address holds the event back from the translator. The upstream is
/// the login's proxy as well, and leaves the lookup's connection unanswered.
#[tokio::test]
async fn usage_behind_a_grounding_lookup_that_hangs_is_charged() {
    let label = "grounding lookup";
    let kind = Kind::Antigravity;
    let (gateway, mut upstream) = start_with(kind, true).await;
    // Only a model known to search the web gets the search tool, whose answers are looked up.
    crate::install_registry(&gateway.rt);
    let login = gateway.rt.store().snapshot()[0].clone();
    let models = HashSet::from([kind.model().to_owned()]);
    ck_provider::registry::dynamic::set_probed_models(
        &login.id,
        Some((
            ck_provider::credential::AccountId::of(&login),
            std::sync::Arc::new(ck_provider::registry::dynamic::ProbedModels {
                available: models.clone(),
                web_search: models,
                provider: "antigravity",
                ..Default::default()
            }),
        )),
    );
    let (path, mut body) = Client::Claude.request(kind.model());
    body["tools"] = json!([{"type": "web_search_20250305", "name": "web_search"}]);
    let client = gateway.send(METERED, &path, &body).await;
    upstream.asked(label).await;
    let mut grounded = gemini(Some("hi"), false, Some(1));
    grounded["candidates"][0]["groundingMetadata"] = json!({"groundingChunks": [
        {"web": {"uri": "https://vertexaisearch.cloud.google.com/grounding-api-redirect/A", "title": "t"}}]});
    let event = kind.event(&grounded, &uuid::Uuid::new_v4().to_string());
    upstream.release(&[Part::Head, Part::Data(event)]).await;
    upstream.asked("the grounding lookup").await;
    let departed = leave(gateway, upstream, client, true).await;
    cut(departed, label, RUNNING).await;
}

/// What a connected Chat client reads of a whole answer, with or without usage before its end.
async fn answered(early: Option<u64>) -> String {
    let (gateway, mut upstream) = start(Kind::Antigravity).await;
    let (path, mut body) = Client::Chat.request(Kind::Antigravity.model());
    body["stream_options"] = json!({"include_usage": true});
    let request = wreq::Client::new()
        .post(format!("http://{}{path}", gateway.addr))
        .header("authorization", format!("Bearer {METERED}"))
        .header("content-type", "application/json")
        .body(body.to_string());
    let reply = tokio::spawn(async move { request.send().await.unwrap().text().await.unwrap() });
    upstream.asked("connected").await;
    let trace = uuid::Uuid::new_v4().to_string();
    let event = |body: Value| Part::Data(Kind::Antigravity.event(&body, &trace));
    let parts = [
        Part::Head,
        event(gemini(Some("hi"), false, early)),
        event(gemini(Some(" there"), true, Some(4))),
    ];
    upstream.release(&parts).await;
    upstream.end().await;
    let text = tokio::time::timeout(WAIT, reply).await.unwrap().unwrap();
    gateway.server.abort();
    gateway.writer.shutdown().await.unwrap();
    text
}

#[tokio::test]
async fn usage_before_the_end_changes_nothing_a_connected_chat_client_reads() {
    let text = answered(Some(1)).await;
    assert!(text.contains(" there") && text.contains("data: [DONE]\n"), "{text}");
    assert_eq!(comparable(&text), comparable(&answered(None).await));
}

/// The lines of a Chat stream with its ID and time blanked, which differ between any two answers.
fn comparable(text: &str) -> Vec<String> {
    let line = |line: &str| {
        let data = line.strip_prefix("data: ");
        match data.and_then(|data| serde_json::from_str::<Value>(data).ok()) {
            Some(mut chunk) => {
                for name in ["id", "created"] {
                    if let Some(value) = chunk.get_mut(name) {
                        *value = Value::Null;
                    }
                }
                format!("data: {chunk}")
            }
            None => line.to_owned(),
        }
    };
    text.split('\n').map(line).collect()
}

/// The status the gateway answers `request` with, sent with the metered key.
async fn status(request: wreq::RequestBuilder) -> u16 {
    let request = request.header("authorization", format!("Bearer {METERED}"));
    let reply = tokio::time::timeout(WAIT, request.send()).await;
    reply.expect("an answer").unwrap().status().as_u16()
}

/// A stored turn of a socket, cut at the limit: it is charged, its lease goes without an outcome,
/// and its response can be neither retrieved, deleted nor continued.
#[tokio::test]
async fn a_cut_antigravity_turn_of_a_departed_socket_is_charged_and_not_kept() {
    let label = "socket turn";
    let (gateway, mut upstream) = start(Kind::Antigravity).await;
    let mut request = format!("ws://{}/v1/responses", gateway.addr)
        .into_client_request()
        .unwrap();
    let key = format!("Bearer {METERED}").parse().unwrap();
    request.headers_mut().insert("authorization", key);
    let stream = TcpStream::connect(gateway.addr).await.unwrap();
    let (mut client, _) = tokio_tungstenite::client_async(request, stream).await.unwrap();
    let model = Kind::Antigravity.model();
    let create = json!({"type": "response.create", "model": model, "input": "hello", "store": true});
    client
        .send(tungstenite::Message::text(create.to_string()))
        .await
        .unwrap();
    upstream.asked(label).await;
    let trace = uuid::Uuid::new_v4().to_string();
    let mut parts = Kind::Antigravity.answer(&trace)[..2].to_vec();
    parts.extend([
        event(&trace, "hi", false, json!({"promptTokenCount": 3})),
        event(&trace, " and", false, json!({"candidatesTokenCount": 1})),
    ]);
    upstream.release(&parts).await;
    let mut id = None;
    loop {
        let message = client.next().await.unwrap().unwrap();
        let read: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
        id = id.or_else(|| read["response"]["id"].as_str().map(str::to_owned));
        if read["type"] == "response.output_text.delta" {
            break;
        }
    }
    let id = id.expect("the response's id");

    let mut departed = leave(gateway, upstream, client, true).await;
    let open = departed.settled(label).await;
    assert!((29 * SECOND..31 * SECOND).contains(&open), "{label}: {open:?}");
    assert_eq!(outcomes(), [Selected::Cancelled]);

    let gateway = &departed.gateway;
    let (http, url) = (wreq::Client::new(), format!("http://{}/v1/responses", gateway.addr));
    assert_eq!(status(http.get(format!("{url}/{id}"))).await, 404);
    // A kept turn whose answer never ended is not retrieved either, but it can be deleted.
    assert_eq!(status(http.delete(format!("{url}/{id}"))).await, 404);
    let next = json!({"model": model, "input": "again", "previous_response_id": id}).to_string();
    let next = http.post(url).header("content-type", "application/json").body(next);
    assert!(status(next).await >= 400);
    // The continuation was refused before any attempt, which would have left a record too.
    let record = one_record(gateway);
    let tokens = ["input_tokens", "output_tokens", "total_tokens"].map(|name| record["tokens"][name].as_u64());
    assert_eq!(tokens, [Some(3), Some(1), Some(RUNNING)], "{record}");
    departed.debited(label, RUNNING).await;
}

/// The API cancels a streamed background turn at once: it is charged what the upstream had reported,
/// which the Responses translator holds back.
#[tokio::test]
async fn a_cancelled_antigravity_background_turn_is_charged_its_usage_so_far() {
    let label = "background turn";
    let (gateway, mut upstream) = start(Kind::Antigravity).await;
    let (path, mut body) = Client::Responses.request(Kind::Antigravity.model());
    body["background"] = true.into();
    let url = format!("http://{}{path}", gateway.addr);
    let request = wreq::Client::new()
        .post(&url)
        .header("authorization", format!("Bearer {METERED}"))
        .header("content-type", "application/json")
        .body(body.to_string());
    let reply = tokio::spawn(async move { request.send().await.unwrap() });
    upstream.asked(label).await;
    let trace = uuid::Uuid::new_v4().to_string();
    let mut parts = Kind::Antigravity.answer(&trace)[..3].to_vec();
    parts.extend(Kind::Antigravity.running(&trace));
    upstream.release(&parts).await;
    let reply = tokio::time::timeout(WAIT, reply).await.unwrap().unwrap();
    let mut events = reply.bytes_stream();
    let mut text = String::new();
    while !text.contains("\" and\"") {
        let read = tokio::time::timeout(WAIT, events.next()).await;
        text += &String::from_utf8_lossy(&read.unwrap().unwrap().unwrap());
    }
    let created: Value = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str(data).unwrap())
        .find(|event: &Value| event["type"] == "response.created")
        .unwrap();
    let id = created["response"]["id"].as_str().unwrap();
    let cancel = wreq::Client::new().post(format!("{url}/{id}/cancel"));
    assert_eq!(status(cancel).await, 200);
    // The client's leaving would not end the attempt.
    let departed = leave(gateway, upstream, events, true).await;
    let open = departed.ended(label, RUNNING, RUNNING).await;
    assert!(open < SECOND, "{label}: {open:?}");
}
