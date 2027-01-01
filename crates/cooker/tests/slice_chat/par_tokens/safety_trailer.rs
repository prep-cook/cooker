//! Metadata-only events must not change the answer or the attempt's outcome.

use super::*;

const TOTAL: u64 = 110;
const FINISH_MESSAGE: &str = "Reached the stop sequence.";
const FLASH: &str = "gemini-3.8-flash-tiered";
const MERGED_MODEL: &str = "gemini-3.1-flash-image";
const GEMINI: &str = "gemini";

fn fixture() -> [Value; 3] {
    include_str!("../../fixtures/antigravity/safety-trailer.sse")
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str(data).unwrap())
        .collect::<Vec<_>>()
        .try_into()
        .unwrap()
}

fn post(service: &Service, family: &str, protocol: &str, model: &str, stream: bool) -> http::Response {
    let name = if family == "antigravity" { model } else { "pub" };
    let (path, body) = if protocol == GEMINI {
        let action = if stream {
            "streamGenerateContent?alt=sse"
        } else {
            "generateContent"
        };
        (
            format!("/v1beta/models/{name}:{action}"),
            json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}]}),
        )
    } else {
        (protocol.to_owned(), request(protocol, name, stream))
    };
    http::post_to(service.port, &path, Some(CLIENT_KEY), &[], &body.to_string())
}

fn stable(mut value: Value) -> Value {
    if let Some(object) = value.get_mut("response").and_then(Value::as_object_mut) {
        object.remove("created_at");
        object.remove("id");
    }
    if let Some(object) = value.as_object_mut() {
        object.remove("created");
        if object.remove("created_at").is_some() {
            object.remove("id");
        }
    }
    value
}

fn frames(body: &str, stream: bool) -> Vec<Value> {
    if !stream {
        return vec![stable(serde_json::from_str(body).unwrap())];
    }
    body.lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            line.strip_prefix("data: ")
                .and_then(|data| serde_json::from_str(data).ok())
                .map_or_else(|| json!(line), stable)
        })
        .collect()
}

type Case = (&'static str, &'static str, bool);

/// The answers of the provider to one case: without the trailer, with it last, with it first too.
fn answers(family: &str, (protocol, _, stream): Case) -> [Reply; 3] {
    let [mut text, mut finish, trailer] = fixture();
    if family != "antigravity" {
        text = text["response"].take();
        finish = finish["response"].take();
    } else if protocol == GEMINI && !stream {
        // A late empty envelope must not replace the template from the last real event.
        finish["response"]["candidates"][0]["finishMessage"] = json!(FINISH_MESSAGE);
    }
    [
        sse(&[text.clone(), finish.clone()]),
        sse(&[text.clone(), finish.clone(), trailer.clone()]),
        sse(&[trailer.clone(), text, trailer, finish]),
    ]
}

/// One server answers all cases of a family, in their order.
fn check_answers(family: &str, cases: &[Case]) {
    let mock = Mock::start(cases.iter().flat_map(|&case| answers(family, case)).collect());
    let service = start(family, FLASH, &mock);
    let failures: Vec<_> = cases
        .iter()
        .filter_map(|&case| {
            let error = check_answer(&service, family, case).err()?;
            Some(format!("{family} {} stream={}: {error}", case.0, case.2))
        })
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    let seen = mock.seen();
    assert_eq!(seen.len(), 3 * cases.len());
    assert!(
        seen.iter()
            .all(|request| request.path.contains(":streamGenerateContent")),
        "{seen:?}"
    );
    service.wait_remaining(BALANCE - seen.len() as u64 * TOTAL);
    service.wait_lines("demo", seen.len());
    assert_eq!(service.revision(), seen.len() as u64);
}

fn check_answer(service: &Service, family: &str, (protocol, model, stream): Case) -> Result<(), String> {
    let replies = [(); 3].map(|()| post(service, family, protocol, model, stream));
    let [clean, late, early] = &replies;
    if let Some(reply) = replies.iter().find(|reply| reply.status != 200) {
        return Err(format!("HTTP {}: {}", reply.status, reply.body));
    }
    let expected = frames(&clean.body, stream);
    for (position, reply) in [("late", late), ("early", early)] {
        if frames(&reply.body, stream) != expected {
            return Err(format!(
                "{position} trailer changed the answer:\n{}\nwithout trailer:\n{}",
                reply.body, clean.body
            ));
        }
    }
    check_end(protocol, stream, &expected);
    assert!(clean.body.contains("\"43\""), "{}", clean.body);
    Ok(())
}

fn check_end(protocol: &str, stream: bool, frames: &[Value]) {
    let last = frames.last().unwrap();
    match (protocol, stream) {
        (CHAT, true) => {
            let usage = &frames[frames.len() - 2];
            let finish = &frames[frames.len() - 3]["choices"][0];
            assert_eq!(*last, "data: [DONE]");
            assert_eq!(usage["model"], FLASH);
            assert_eq!(usage["usage"]["total_tokens"], TOTAL);
            assert_eq!(frames.iter().filter(|frame| frame["usage"].is_object()).count(), 1);
            assert_eq!(finish["finish_reason"], "stop");
        }
        (CHAT, false) => assert_eq!(last["choices"][0]["finish_reason"], "stop"),
        (MESSAGES, true) => assert_eq!(last["type"], "message_stop"),
        (MESSAGES, false) => assert_eq!(last["stop_reason"], "end_turn"),
        (RESPONSES, true) => assert_eq!(last["type"], "response.completed"),
        (RESPONSES, false) => assert_eq!(last["status"], "completed"),
        (GEMINI, _) => {
            let candidate = &last["candidates"][0];
            assert_eq!(candidate["finishReason"], "STOP");
            if !stream {
                assert_eq!(candidate["finishMessage"], FINISH_MESSAGE);
            }
        }
        _ => unreachable!(),
    }
}

#[test]
fn antigravity_safety_trailer_preserves_the_answer() {
    let cases = [CHAT, MESSAGES, RESPONSES, GEMINI].map(|p| [(p, FLASH, true), (p, MERGED_MODEL, false)]);
    check_answers("antigravity", cases.as_flattened());
}

#[test]
fn native_gemini_safety_trailer_preserves_the_answer() {
    for family in ["gemini", "vertex"] {
        check_answers(family, &[(GEMINI, FLASH, true)]);
    }
}

#[test]
fn antigravity_safety_trailer_only_is_empty() {
    let [_, _, trailer] = fixture();
    for (protocol, model, stream) in [
        (CHAT, FLASH, true),
        (MESSAGES, FLASH, true),
        (RESPONSES, FLASH, true),
        (GEMINI, FLASH, true),
        (CHAT, MERGED_MODEL, false),
    ] {
        let mock = Mock::start(vec![sse(std::slice::from_ref(&trailer))]);
        let service = start("antigravity", model, &mock);
        let reply = post(&service, "antigravity", protocol, model, stream);
        assert_eq!(reply.status, 502, "{protocol} stream={stream}: {}", reply.body);
        assert_eq!(service.remaining(), BALANCE);
    }
}
