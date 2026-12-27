use serde_json::{Value, json};

use super::super::turns::KEPT;
use super::*;
use crate::registry::ThinkingSupport;

fn repaired(messages: Value, chat_client: bool) -> Value {
    let mut body = serde_json::to_vec(&json!({"model": "m", "messages": messages})).unwrap();
    repair(&mut body, chat_client);
    serde_json::from_slice::<Value>(&body).unwrap()["messages"].take()
}

fn turn_of(turns: &Turns, messages: Value, caller: &str, session: &str) -> Turn {
    let body = serde_json::to_vec(&json!({"messages": messages})).unwrap();
    turn(turns, &body, ["copilot-7.json", caller, session])
}

fn call(id: &str) -> Value {
    json!({"id": id, "type": "function", "function": {"name": "f", "arguments": "{}"}})
}

fn result(id: &str, content: Value) -> Value {
    json!({"role": "tool", "tool_call_id": id, "content": content})
}

fn text(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

#[test]
fn developer_becomes_system_and_plain_text_blocks_become_strings() {
    let history = json!([
        {"role": "developer", "content": [text("rules")]},
        {"role": "user", "content": [text("hi")]},
        {"role": "assistant", "content": [text("a"), text("b")]},
        {"role": "user", "content": [text("one"), text("two")]},
        {"role": "user", "content": [{"type": "text", "text": "marked", "cache_control": {}}]},
    ]);
    let other = repaired(history.clone(), false);
    assert_eq!(other[0], json!({"role": "system", "content": "rules"}));
    assert_eq!(other[1]["content"], "hi");
    assert_eq!(other[2]["content"], "ab");
    assert_eq!(other[3], history[3]);
    assert_eq!(other[4], history[4]);
    // A Chat client's own messages keep their shape, but for the assistant's history.
    let chat = repaired(history.clone(), true);
    assert_eq!(chat[0], json!({"role": "system", "content": [text("rules")]}));
    assert_eq!(chat[1], history[1]);
    assert_eq!(chat[2]["content"], "ab");
}

#[test]
fn a_repeated_tool_call_id_is_renamed_with_its_result() {
    let round = |id: &str| json!({"role": "assistant", "tool_calls": [call(id)]});
    let history = json!([
        round("call_1"),
        result("call_1", json!("first")),
        round("call_1_2"),
        result("call_1_2", json!("own")),
        round("call_1"),
        result("call_1", json!("second")),
    ]);
    let sent = repaired(history, true);
    let calls: Vec<_> = [0, 2, 4].map(|i| sent[i]["tool_calls"][0]["id"].clone()).into();
    let results: Vec<_> = [1, 3, 5].map(|i| sent[i]["tool_call_id"].clone()).into();
    assert_eq!(calls, ["call_1", "call_1_2", "call_1_3"]);
    assert_eq!(results, calls);

    // Calls of one message with the same id are answered in order.
    let twins = json!([
        {"role": "assistant", "tool_calls": [call("c"), call("c"), call("c")]},
        result("c", json!("a")),
        result("c", json!("b")),
        result("c", json!("d")),
    ]);
    let sent = repaired(twins, true);
    let calls: Vec<_> = [0, 1, 2].map(|i| sent[0]["tool_calls"][i]["id"].clone()).into();
    let results: Vec<_> = [1, 2, 3].map(|i| sent[i]["tool_call_id"].clone()).into();
    assert_eq!(calls, ["c", "c_2", "c_3"]);
    assert_eq!(results, calls);
}

#[test]
fn images_of_tool_results_follow_the_batch_in_a_user_message() {
    let image = |url: &str| json!({"type": "image_url", "image_url": {"url": url}});
    let history = json!([
        {"role": "assistant", "tool_calls": [call("a"), call("b")]},
        result("a", json!([text("shot"), image("data:image/png;base64,AA==")])),
        result("b", json!([image("data:image/png;base64,BB==")])),
        {"role": "assistant", "content": "done"},
    ]);
    let sent = repaired(history, true);
    assert_eq!(sent[1]["content"], "shot");
    assert_eq!(sent[2]["content"], "");
    let caption = text("Here is an image:");
    assert_eq!(
        sent[3],
        json!({"role": "user", "content": [
            caption, image("data:image/png;base64,AA=="),
            caption, image("data:image/png;base64,BB=="),
        ]})
    );
    assert_eq!(sent[4]["content"], "done");
}

#[test]
fn a_turn_keeps_its_ids_through_its_tool_calls() {
    let turns = Turns::default();
    let of = |messages: Value| turn_of(&turns, messages, "caller", "derived");
    let system = json!({"role": "system", "content": "s"});
    let asked = json!({"role": "user", "content": "look"});
    let called = json!({"role": "assistant", "tool_calls": [call("a")]});
    let answered = result("a", json!("seen"));

    let first = of(json!([system, asked]));
    let loop_ = of(json!([system, asked, called, answered, system]));
    assert_eq!((first.initiator, loop_.initiator), ("user", "agent"));
    assert_eq!(first.ids.interaction, loop_.ids.interaction);
    assert_eq!(first.ids.task, loop_.ids.task);
    assert_eq!(first.ids.session, loop_.ids.session);
    // The same words sent as blocks are the same words.
    let blocks = json!({"role": "user", "content": [text("look")]});
    let marked = of(json!([system, blocks, called, answered]));
    assert_eq!(marked.ids.interaction, first.ids.interaction);

    let next = json!({"role": "user", "content": "and now"});
    let second = of(json!([system, asked, called, answered, next]));
    assert_eq!(second.initiator, "user");
    assert_ne!(second.ids.interaction, first.ids.interaction);
    assert_ne!(second.ids.task, first.ids.task);
    assert_eq!(second.ids.session, first.ids.session);
    let second_loop = of(json!([system, asked, called, answered, next, called, answered]));
    assert_eq!(second_loop.ids.interaction, second.ids.interaction);
    assert_eq!(second_loop.ids.task, second.ids.task);
    // A person's message opens a turn even when the same words were sent before.
    let again = of(json!([system, asked]));
    assert_ne!(again.ids.interaction, first.ids.interaction);
    assert_ne!(again.ids.task, first.ids.task);

    // Another client key or another session shares nothing.
    for (caller, session) in [("other", "derived"), ("caller", "other")] {
        let other = turn_of(&turns, json!([system, asked, called, answered]), caller, session);
        assert_ne!(other.ids.interaction, again.ids.interaction, "{caller} {session}");
        assert_ne!(other.ids.task, again.ids.task, "{caller} {session}");
        assert_ne!(other.ids.session, again.ids.session, "{caller} {session}");
    }
}

#[test]
fn without_a_session_each_turn_has_its_own() {
    let turns = Turns::default();
    let asked = json!({"role": "user", "content": "look"});
    let called = json!({"role": "assistant", "tool_calls": [call("a")]});
    let first = turn_of(&turns, json!([asked]), "", "");
    let loop_ = turn_of(&turns, json!([asked, called, result("a", json!("seen"))]), "", "");
    assert_eq!(first.ids.session, loop_.ids.session);
    let again = turn_of(&turns, json!([asked]), "", "");
    assert_ne!(again.ids.session, first.ids.session);
}

#[test]
fn the_oldest_turn_is_forgotten_first() {
    let turns = Turns::default();
    let ids = |n: usize, opens: bool| turns.ids(Uuid::from_u128(n as u128), opens, None).interaction;
    let (first, second) = (ids(0, true), ids(1, true));
    for n in 2..=KEPT {
        ids(n, true);
    }
    assert_eq!(ids(1, false), second);
    assert_ne!(ids(0, false), first);
}

#[test]
fn an_effort_on_no_scale_is_left_to_the_model() {
    let caps = ModelCaps {
        id: "m".into(),
        thinking: Some(ThinkingSupport {
            levels: ["low", "medium", "high"].map(String::from).into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let effort = |level: &str| {
        let body = json!({"model": "m", "reasoning_effort": level}).to_string();
        let sent = reasoning("m", Some(&caps), body.into(), Format::OpenAI.as_str()).unwrap();
        serde_json::from_slice::<Value>(&sent).unwrap()["reasoning_effort"].take()
    };
    assert_eq!(effort("medium"), "medium");
    assert_eq!(effort("xhigh"), "high");
    assert_eq!(effort("a lot"), Value::Null);
}

#[test]
fn an_image_anywhere_is_a_vision_request() {
    let has = |content: Value| {
        let body = json!({"messages": [{"role": "tool", "content": content}]});
        has_image(&serde_json::to_vec(&body).unwrap())
    };
    assert!(has(json!([{"type": "image_url", "image_url": {"url": "u"}}])));
    assert!(!has(json!([text("image_url")])));
    assert!(!has(json!("image_url")));
}

#[test]
fn headers_say_who_asked_and_what_is_attached() {
    let turn = turn_of(&Turns::default(), json!([{"role": "user", "content": "hi"}]), "", "");
    let plain = headers("fake-token", &turn, false, false, Endpoint::Chat);
    for (name, value) in [
        ("Content-Type", "application/json"),
        ("Accept", "application/json"),
        ("Authorization", "Bearer fake-token"),
        (
            "User-Agent",
            "copilot/1.0.117 (linux v24.22.3) term/unknown client/github/cli",
        ),
        ("Editor-Version", "copilot-cli/1.0.117"),
        ("Copilot-Integration-Id", "copilot-developer-cli"),
        ("Copilot-Harness-Id", "copilot-sdk"),
        ("X-GitHub-Api-Version", "2026-08-01"),
        ("Openai-Intent", "conversation-agent"),
        ("X-Initiator", "user"),
        ("X-Interaction-Type", "conversation-user"),
    ] {
        assert_eq!(plain.get(name), Some(value), "{name}");
    }
    for name in ["X-Interaction-Id", "X-Agent-Task-Id", "X-Client-Session-Id"] {
        assert!(Uuid::parse_str(plain.get(name).unwrap()).is_ok(), "{name}");
    }
    assert_eq!(plain.get("Copilot-Vision-Request"), None);
    assert_eq!(plain.get("X-Stainless-Helper-Method"), None);
    let attached = headers("fake-token", &turn, true, true, Endpoint::Chat);
    assert_eq!(attached.get("Copilot-Vision-Request"), Some("true"));
    assert_eq!(attached.get("X-Stainless-Helper-Method"), Some("stream"));
}
