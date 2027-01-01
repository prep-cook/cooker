use super::*;

pub(super) const FIXTURE: &str = include_str!("../fixtures/xai_multi_search.sse");
pub(super) const REQUEST: &str =
    r#"{"model":"grok-4.7","input":"Search two official sites","tools":[{"type":"web_search"}]}"#;

fn data_lines(body: &str) -> impl Iterator<Item = &str> {
    body.lines().filter_map(|line| line.strip_prefix("data: "))
}

fn events(body: &str) -> impl Iterator<Item = Value> + '_ {
    data_lines(body)
        .filter(|data| *data != "[DONE]")
        .map(|data| serde_json::from_str(data).expect("valid SSE data"))
}

fn client_records(body: &str, mode: BodyMode) -> Vec<Value> {
    match mode {
        BodyMode::Buffered => vec![serde_json::from_str(body).expect("valid client JSON")],
        BodyMode::Streaming => events(body).collect(),
    }
}

fn completed(events: &[Value]) -> &Value {
    &events
        .iter()
        .find(|e| e["type"] == "response.completed")
        .expect("the stream completes")["response"]
}

async fn replay(body: &str, mode: BodyMode) -> (Streams, Result<(), ExecError>, Published, Writer) {
    let streams = Streams::new();
    let upstream = StreamUpstream::start([Reply::sse(body.to_owned())]).await;
    let exchange = Exchange::new(
        credential(&format!("{}/v1", upstream.url())),
        "grok-4.7",
        "/v1/responses",
    );
    let exchange = Exchange {
        streaming: Some(mode == BodyMode::Streaming),
        ..exchange
    };
    let run = run_on(
        &streams,
        &executors(),
        &exchange,
        Client::Responses,
        Operation::Generate,
        (REQUEST, 31, Sessions::default()),
    )
    .await;
    let (result, published, owner) = produce(&streams, run.started.unwrap()).await;
    (streams, result, published, owner)
}

pub(super) fn assert_responses(streams: &Streams, owner: &mut Writer, body: &str, mode: BodyMode) {
    let events: Vec<_> = events(body).collect();
    let expected = completed(&events);
    let searches: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "response.output_item.done" && e["item"]["type"] == "web_search_call")
        .map(|e| &e["item"])
        .collect();
    let mut egress = support::responses_egress(owner, Operation::Generate, mode).unwrap();
    let out = client_records(&deliver(streams, owner, &mut egress), mode);
    let response = if mode == BodyMode::Streaming {
        let (text, citations): (String, Vec<_>) = (
            out.iter()
                .filter(|e| e["type"] == "response.output_text.delta")
                .map(|e| e["delta"].as_str().unwrap())
                .collect(),
            out.iter()
                .filter(|e| e["type"] == "response.output_text.annotation.added")
                .map(|e| &e["annotation"])
                .collect(),
        );
        let message = expected["output"].as_array().unwrap().last().unwrap();
        assert!(text == message["content"][0]["text"], "Responses streamed text");
        assert!(
            citations == entries(&message["content"][0]["annotations"]).collect::<Vec<_>>(),
            "Responses streamed citations"
        );
        let finished_searches: Vec<_> = out
            .iter()
            .filter(|e| e["type"] == "response.output_item.done" && e["item"]["type"] == "web_search_call")
            .map(|e| &e["item"])
            .collect();
        assert!(finished_searches == searches, "Responses streamed search items");
        completed(&out)
    } else {
        &out[0]
    };
    assert_eq!(response["status"], "completed");
    let output = response["output"].as_array().unwrap();
    assert!(
        output.last() == expected["output"].as_array().unwrap().last(),
        "Responses completed message"
    );
    assert!(
        output
            .iter()
            .filter(|item| item["type"] == "web_search_call")
            .eq(searches),
        "Responses completed search items"
    );
    let mut usage = expected["usage"].clone();
    usage["input_tokens_details"]["cache_write_tokens"] = json!(0);
    assert!(response["usage"] == usage, "Responses usage");
}

fn entries(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn assert_chat(out: &[Value], mode: BodyMode, expected: &Value, usage: &Value) {
    let key = if mode == BodyMode::Streaming {
        "delta"
    } else {
        "message"
    };
    let choices = || out.iter().flat_map(|e| entries(&e["choices"]));
    let text: String = choices().filter_map(|c| c[key]["content"].as_str()).collect();
    assert!(text == expected["text"], "Chat text");
    let annotations = choices().flat_map(|c| entries(&c[key]["annotations"]));
    let citations = entries(&expected["annotations"]);
    assert!(
        annotations
            .map(|a| &a["url_citation"]["url"])
            .eq(citations.map(|a| &a["url"])),
        "Chat citations"
    );
    assert!(choices().any(|c| c["finish_reason"] == "stop"), "Chat completion");
    assert!(
        out.iter().any(|e| e["usage"]["total_tokens"] == usage["total_tokens"]),
        "Chat usage"
    );
}

fn assert_anthropic(out: &[Value], mode: BodyMode, expected: &Value, usage: &Value) {
    let (text, citations): (String, Vec<_>) = if mode == BodyMode::Streaming {
        assert!(out.iter().any(|e| e["type"] == "message_stop"), "Messages completion");
        (
            out.iter()
                .filter(|e| e["delta"]["type"] == "text_delta")
                .map(|e| e["delta"]["text"].as_str().unwrap())
                .collect(),
            out.iter()
                .filter(|e| e["delta"]["type"] == "citations_delta")
                .map(|e| &e["delta"]["citation"])
                .collect(),
        )
    } else {
        assert_eq!(out[0]["stop_reason"], "end_turn");
        let parts = || entries(&out[0]["content"]).filter(|p| p["type"] == "text");
        (
            parts().map(|p| p["text"].as_str().unwrap()).collect(),
            parts().flat_map(|p| entries(&p["citations"])).collect(),
        )
    };
    assert!(text == expected["text"], "Messages text");
    assert_eq!(
        json!(citations),
        json!([
            {"type":"web_search_result_location","url":"https://a.test","title":"First","cited_text":"First result.","encrypted_index":""},
            {"type":"web_search_result_location","url":"https://b.test","title":"Second","cited_text":"Second result.","encrypted_index":""}
        ]),
        "Messages citations"
    );
    assert!(
        out.iter()
            .any(|e| e["usage"]["output_tokens"] == usage["output_tokens"]),
        "Messages usage"
    );
}

fn assert_gemini(out: &[Value], expected: &Value, usage: &Value) {
    let candidates = || out.iter().flat_map(|e| entries(&e["candidates"]));
    let text: String = candidates()
        .flat_map(|c| entries(&c["content"]["parts"]))
        .filter(|p| p["thought"] != true)
        .filter_map(|p| p["text"].as_str())
        .collect();
    assert!(text == expected["text"], "Gemini text");
    let citations = candidates().flat_map(|c| entries(&c["citationMetadata"]["citationSources"]));
    assert!(
        citations
            .map(|c| &c["uri"])
            .eq(entries(&expected["annotations"]).map(|a| &a["url"])),
        "Gemini citations"
    );
    assert!(candidates().any(|c| c["finishReason"] == "STOP"), "Gemini completion");
    assert!(
        out.iter()
            .any(|e| e["usageMetadata"]["totalTokenCount"] == usage["total_tokens"]),
        "Gemini usage"
    );
}

async fn assert_all_clients(body: &str) {
    let records: Vec<_> = events(body).collect();
    let terminal = completed(&records);
    let expected = &terminal["output"].as_array().unwrap().last().unwrap()["content"][0];
    let usage = &terminal["usage"];
    let id = identity(Direction::Response);
    let op = Operation::Generate;
    for mode in [BodyMode::Streaming, BodyMode::Buffered] {
        let (streams, result, published, mut owner) = replay(body, mode).await;
        assert!(result.is_ok(), "producer status {:?}", result.err().map(|e| e.status));
        assert_eq!(published.terminal, Some(Terminal::Done));
        assert_responses(&streams, &mut owner, body, mode);
        let mut out = ck_translate::chat::egress::Egress::new(&mut owner, id, op, mode, true, |_| {}).unwrap();
        assert_chat(
            &client_records(&deliver(&streams, &mut owner, &mut out), mode),
            mode,
            expected,
            usage,
        );
        let mut out = anthropic::egress::Egress::new(&mut owner, id, op, mode, |_| {}).unwrap();
        assert_anthropic(
            &client_records(&deliver(&streams, &mut owner, &mut out), mode),
            mode,
            expected,
            usage,
        );
        let mut out = gemini::egress::Egress::new(&mut owner, id, op, mode, |_| {}).unwrap();
        assert_gemini(
            &client_records(&deliver(&streams, &mut owner, &mut out), mode),
            expected,
            usage,
        );
    }
}

#[tokio::test]
async fn grok_multi_search_reaches_each_client() {
    assert_all_clients(FIXTURE).await;
}

#[tokio::test]
async fn grok_multi_search_still_refuses_cut_and_damaged_events() {
    let (prefix, terminal) = FIXTURE.rsplit_once("event: response.completed\n").unwrap();
    let malformed = FIXTURE.replacen(r#""query":"first""#, r#""query":"#, 1);
    let changed = prefix.to_owned()
        + "event: response.completed\n"
        + &terminal.replacen("\"query\":\"first\"", "\"query\":\"different\"", 1);
    for (body, status) in [(prefix, 408), (&malformed, 502), (&changed, 502)] {
        let (_, result, published, _) = replay(body, BodyMode::Buffered).await;
        assert_eq!(result.expect_err("the response must fail").status, status);
        assert_eq!(published.terminal, Some(Terminal::UpstreamError));
        assert_eq!(errors(&published).len(), 1);
    }
}
