//! Usage the browser relayed reaches the attempt's settlement however the relay cut the
//! answer, and a cut answer stays a failure.

use super::relay_parity::{assert_charged_once, documents, meaning};
use super::*;

const HE: &str = r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"he"}]},"index":0}],"usageMetadata":{"promptTokenCount":3,"totalTokenCount":3},"modelVersion":"gemini-2.5-flash-002","responseId":"r1"}"#;
const LLO: &str = r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"llo"}]},"finishReason":"STOP","index":0}],"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":2,"totalTokenCount":5},"modelVersion":"gemini-2.5-flash-002","responseId":"r1"}"#;

/// How the relayed answer ends.
#[derive(Clone, Copy)]
enum End {
    Stream,
    Error,
    /// The browser disconnects.
    Close,
    /// An `http_response` of status 502 with this body.
    Status(&'static str),
}

const RELAY_ERROR: &str = "browser gone (status=0)";

/// Runs the recorded request `name` against a browser that answers with `chunks` and `end`.
async fn relayed(name: &str, chunks: &[&str], end: End) -> Outcome {
    let scenario = scenarios().into_iter().find(|s| s["name"] == name).unwrap();
    paced(scenario, chunks, end, Duration::ZERO).await
}

/// Runs `scenario`, the browser waiting `gap` before each chunk after the first.
async fn paced(scenario: Value, chunks: &[&str], end: End, gap: Duration) -> Outcome {
    let relay = Arc::new(Relay::default());
    let (session, mut frames) = relay.connect_as(CHANNEL.into());
    let executors = executors(&relay);
    let (streams, exchange) = (Streams::new(), exchange(&scenario));
    let browser = async {
        let frame: Value = serde_json::from_str(&frames.recv().await.unwrap()).unwrap();
        let send = async |kind: &str, payload: Value| {
            let message = json!({"id": frame["id"], "type": kind, "payload": payload});
            session.receive(message.to_string().as_bytes()).await.unwrap();
        };
        for (n, chunk) in chunks.iter().enumerate() {
            if n > 0 && !gap.is_zero() {
                tokio::time::sleep(gap).await;
            }
            send("stream_chunk", json!({"data": chunk})).await;
        }
        match end {
            End::Stream => send("stream_end", json!({})).await,
            End::Error => send("error", json!({"error": "browser gone"})).await,
            End::Close => session.close("browser gone"),
            End::Status(body) => send("http_response", json!({"status": 502, "body": body})).await,
        }
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(browser, attempt(&executors, &streams, &scenario, &exchange)).1
    })
    .await
    .expect("the attempt ends")
}

#[tokio::test]
async fn an_event_split_over_relay_chunks_is_one_event() {
    let (he, llo) = (format!("data: {HE}\n\n"), format!("data: {LLO}\n\n"));
    let crlf = format!("data: {LLO}\r\n\r\n");
    let (bare_end, line_end) = (format!("data: {LLO}"), format!("data: {LLO}\n"));
    let both = format!("{he}{}", &llo[..90]);
    let (he_bare, he_line) = (format!("data: {HE}"), format!("data: {HE}\n"));
    let (llo_1, llo_2) = LLO.split_once("\"usageMetadata\"").unwrap();
    let (data_1, data_2) = (format!("data: {llo_1}\n"), format!("data: \"usageMetadata\"{llo_2}\n"));
    let cases: [(&str, Vec<&str>); 13] = [
        ("inside the data", vec![&he, &llo[..90], &llo[90..180], &llo[180..]]),
        ("inside the field name", vec![&he, &llo[..2], &llo[2..]]),
        ("after a whole event", vec![&both, &llo[90..]]),
        (
            "inside CRLF",
            vec![
                &he,
                &crlf[..crlf.len() - 3],
                &crlf[crlf.len() - 3..crlf.len() - 1],
                "\n",
            ],
        ),
        ("no blank line at the end", vec![&he, &bare_end[..90], &bare_end[90..]]),
        ("one line end at the end", vec![&he, &line_end[..90], &line_end[90..]]),
        ("a bare terminator", vec![&he, &bare_end, "[DONE]"]),
        ("one line in each message", vec![&he_line, &line_end]),
        ("no line end in any message", vec![&he_bare, &bare_end]),
        ("line ends after their event", vec![&he_bare, "\n\n", &bare_end, "\r\n"]),
        ("between two data lines", vec![&he, &data_1, &data_2]),
        ("whole events", vec![&he, &llo, "[DONE]"]),
        ("bare JSON", vec![HE, LLO, "[DONE]"]),
    ];
    for (name, chunks) in cases {
        let outcome = relayed("stream_openai_bare", &chunks, End::Stream).await;
        assert_eq!(outcome.error, None, "{name}");
        let answer = meaning("openai", &documents(&outcome.client));
        assert_eq!(answer.text, "hello", "{name}");
        assert_eq!(answer.stop.as_deref(), Some("stop"), "{name}");
        assert_eq!(outcome.total_tokens, Some(5), "{name}");
        assert_charged_once(outcome.total_tokens).await;
    }
}

#[tokio::test]
async fn a_terminator_inside_an_event_is_its_text() {
    let (he, llo) = (format!("data: {HE}\n\n"), format!("data: {LLO}\n\n"));
    let (head, tail) = llo.split_at(llo.find("lo\"").unwrap());
    let outcome = relayed("stream_openai_bare", &[&he, head, "[DONE]", tail], End::Stream).await;
    assert_eq!(outcome.error, None);
    assert_eq!(meaning("openai", &documents(&outcome.client)).text, "hel[DONE]lo");
    assert_eq!(outcome.total_tokens, Some(5));
}

#[tokio::test]
async fn fragments_of_one_event_keep_the_stream_active() {
    let llo = format!("data: {LLO}\n\n");
    let mut scenario = scenarios()
        .into_iter()
        .find(|s| s["name"] == "stream_openai_bare")
        .unwrap();
    scenario["config"] = json!("requests: {upstream-timeouts: {idle-seconds: 1}}");
    let chunks = [&llo[..60], &llo[60..120], &llo[120..]];
    let outcome = paced(scenario, &chunks, End::Stream, Duration::from_millis(600)).await;
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.total_tokens, Some(5));
}

#[tokio::test]
async fn a_comment_is_not_usage() {
    let he = format!("data: {HE}\n\n");
    let comment = ": {\"usageMetadata\":{\"totalTokenCount\":99}}\n";
    let after_usage = LLO.find(",\"modelVersion\"").unwrap();
    let with_data = format!("{comment}data: {}", &LLO[..after_usage]);
    for (chunk, total) in [(comment, 3), (&with_data, 5)] {
        let outcome = relayed("stream_openai_bare", &[&he, chunk], End::Error).await;
        assert_eq!(outcome.error, Some((500, format!("wsrelay: {RELAY_ERROR}"))));
        assert_eq!(outcome.total_tokens, Some(total));
    }
    let outcome = relayed("execute_openai", &[comment], End::Error).await;
    assert_eq!(outcome.total_tokens, None);
}

#[tokio::test]
async fn a_failing_status_keeps_the_usage_reported_before_it() {
    let failed = End::Status("upstream failed");
    let error = Some((502, "upstream failed".to_owned()));
    let he = format!("data: {HE}\n\n");
    let after_usage = LLO.find(",\"modelVersion\"").unwrap();
    let cut = format!("data: {}", &LLO[..after_usage]);
    let cases: [(&str, &[&str], Option<u64>); 6] = [
        ("execute_openai", &[LLO], Some(5)),
        ("execute_openai", &[&LLO[..after_usage]], Some(5)),
        ("execute_openai", &[], None),
        ("stream_openai_bare", &[&he], Some(3)),
        ("stream_openai_bare", &[&he, &cut], Some(5)),
        // Nothing of the answer is out.
        ("stream_openai_bare", &[&cut], None),
    ];
    for (name, chunks, total) in cases {
        let outcome = relayed(name, chunks, failed).await;
        assert_eq!(outcome.error, error, "{name} {}", chunks.len());
        assert_eq!(outcome.total_tokens, total, "{name} {}", chunks.len());
        if total == Some(5) {
            assert_charged_once(total).await;
        }
    }
    // The failing response reports the usage itself.
    let outcome = relayed("execute_openai", &[], End::Status(HE)).await;
    assert_eq!(outcome.error, Some((502, HE.to_owned())));
    assert_eq!(outcome.total_tokens, Some(3));
}

#[tokio::test]
async fn a_stream_cut_inside_an_event_keeps_its_reported_usage() {
    let he = format!("data: {HE}\n\n");
    let llo = format!("data: {LLO}");
    let after_usage = llo.find(",\"modelVersion\"").unwrap();
    let inside_usage = llo.find(",\"totalTokenCount\"").unwrap();
    for end in [End::Error, End::Close] {
        for (cut, total) in [(llo.len(), 5), (after_usage, 5), (inside_usage, 3)] {
            let outcome = relayed("stream_openai_bare", &[&he, &llo[..90], &llo[90..cut]], end).await;
            assert_eq!(outcome.error, Some((500, format!("wsrelay: {RELAY_ERROR}"))), "{cut}");
            assert_eq!(outcome.total_tokens, Some(total), "{cut}");
            assert!(!outcome.client.ends_with(b"data: [DONE]\n\n"), "{cut}");
            if total == 5 {
                assert_charged_once(outcome.total_tokens).await;
            }
        }
    }
}

/// Nothing of the answer is out, so the request can still move to another credential.
#[tokio::test]
async fn a_stream_cut_inside_its_first_event_sends_nothing() {
    let after_usage = LLO.find(",\"modelVersion\"").unwrap();
    let llo = format!("data: {}", &LLO[..after_usage]);
    for end in [End::Error, End::Close] {
        let outcome = relayed("stream_openai_bare", &[&llo], end).await;
        assert_eq!(outcome.error, Some((500, format!("wsrelay: {RELAY_ERROR}"))));
        assert_eq!(outcome.total_tokens, None);
        // Only the error, nothing of an answer.
        assert!(outcome.client.starts_with(b"data: {\"error\":"));
        // This client format would write the usage as an event of its own.
        let outcome = relayed("stream_gemini_sse", &[&llo], end).await;
        let client = String::from_utf8(outcome.client).unwrap();
        assert!(!client.contains("usageMetadata"), "{client}");
    }
}

#[tokio::test]
async fn a_cut_buffered_answer_keeps_its_reported_usage() {
    let after_usage = LLO.find(",\"modelVersion\"").unwrap();
    let inside_usage = LLO.find(",\"totalTokenCount\"").unwrap();
    let array = format!("[{HE},{}", &LLO[..after_usage]);
    let cases: [(&str, &str, Option<u64>); 5] = [
        ("whole", LLO, Some(5)),
        ("after the usage", &LLO[..after_usage], Some(5)),
        ("inside the usage", &LLO[..inside_usage], None),
        ("array", &array, Some(5)),
        ("nothing", "", None),
    ];
    for end in [End::Error, End::Close] {
        for (name, body, total) in cases {
            let (head, tail) = body.split_at(body.len() / 2);
            let outcome = relayed("execute_openai", &[head, tail], end).await;
            assert_eq!(outcome.error, Some((500, RELAY_ERROR.to_owned())), "{name}");
            assert_eq!(outcome.total_tokens, total, "{name}");
            assert!(outcome.client.is_empty(), "{name}");
            if total.is_some() {
                assert_charged_once(total).await;
            }
        }
    }
}

/// The relay holds 64 unread messages for a request.
#[tokio::test]
async fn a_disconnect_with_a_full_queue_keeps_the_oldest_message() {
    let mut chunks = vec![LLO];
    chunks.resize(64, " ");
    let outcome = relayed("execute_openai", &chunks, End::Close).await;
    assert_eq!(outcome.error, Some((500, RELAY_ERROR.to_owned())));
    assert_eq!(outcome.total_tokens, Some(5));
}

/// A private exchange's reply limit holds before the relay's whole answer is collected.
#[tokio::test]
async fn a_private_reply_past_its_limit_is_refused() {
    let mut scenario = scenarios().into_iter().find(|s| s["name"] == "execute_gemini").unwrap();
    scenario["reply_limit"] = json!(LLO.len());
    let outcome = paced(scenario.clone(), &[LLO], End::Stream, Duration::ZERO).await;
    assert_eq!(outcome.error, None);
    scenario["reply_limit"] = json!(LLO.len() - 1);
    let outcome = paced(scenario, &[LLO], End::Stream, Duration::ZERO).await;
    let refused = (502, "private upstream reply exceeds its byte limit".to_owned());
    assert_eq!(outcome.error, Some(refused));
}
