use super::*;

/// Encrypted reasoning without a summary has nothing a Gemini client can show. The answer holds
/// only its text, and the client can send it back in the next request.
#[tokio::test]
async fn a_gemini_client_can_send_an_answer_with_encrypted_reasoning_back() {
    let answer = include_str!("recorded.sse").replace(
        r#""status":"completed","summary":[]"#,
        r#""encrypted_content":"seal","status":"completed","summary":[]"#,
    );
    assert_eq!(answer.matches("seal").count(), 2);
    for mode in [BodyMode::Streaming, BodyMode::Buffered] {
        let upstream = StreamUpstream::start([Reply::sse(answer.clone()), Reply::sse(sse())]).await;
        let (streams, exchange) = (Streams::new(), exchange(&upstream));
        let (started, id, _request) = run(&streams, &exchange, "gemini", Operation::Generate, GEMINI, 7).await;
        let (outcome, _, mut stream) = finish(&streams, started.unwrap(), id).await;
        outcome.unwrap();
        let out = egress(&streams, "gemini", &mut stream, id, mode).await;
        let docs: Vec<Value> = match mode {
            BodyMode::Buffered => vec![serde_json::from_str(&out).unwrap()],
            _ => out
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .map(|line| serde_json::from_str(line).unwrap())
                .collect(),
        };
        let parts: Vec<&Value> = docs
            .iter()
            .filter_map(|doc| doc.pointer("/candidates/0/content/parts")?.as_array())
            .flatten()
            .collect();
        assert!(parts.iter().all(|part| part["text"].is_string()), "{out}");
        let text: String = parts.iter().filter_map(|part| part["text"].as_str()).collect();
        assert_eq!(text, "pong 42", "{out}");
        let body = json!({"contents":[
            {"role":"user","parts":[{"text":"hi"}]},
            {"role":"model","parts":parts},
            {"role":"user","parts":[{"text":"Again?"}]},
        ]});
        let body = serde_json::to_vec(&body).unwrap();
        let (started, id, _request) = run(&streams, &exchange, "gemini", Operation::Generate, &body, 7).await;
        finish(&streams, started.unwrap(), id).await.0.unwrap();
        assert!(json_body(&upstream.captured()[1]).to_string().contains("pong"));
    }
}
