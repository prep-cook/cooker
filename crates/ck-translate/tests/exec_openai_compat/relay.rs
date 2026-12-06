use super::*;

pub(super) fn chunk(delta: &str, finish: &str) -> String {
    format!(
        "data: {{\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"up-model\",\"choices\":[{{\"index\":0,\"delta\":{delta},\"finish_reason\":{finish}}}]}}\n\n"
    )
}

/// A complete relay stream: "hel", "lo", a stop and usage, then `[DONE]`.
pub(super) fn sse() -> String {
    [
        chunk(r#"{"role":"assistant","content":"hel"}"#, "null"),
        chunk(r#"{"content":"lo"}"#, "null"),
        chunk("{}", r#""stop""#),
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"up-model\",\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n".to_owned(),
        "data: [DONE]\n\n".to_owned(),
    ]
    .concat()
}

pub(super) fn executor() -> OpenAICompatExecutor {
    OpenAICompatExecutor::with_client(wreq::Client::new())
}

pub(super) fn exchange(upstream: &StreamUpstream) -> Exchange {
    let base = format!("{}/v1", upstream.url());
    Exchange::new(
        credential("openai-compatibility", &base, "sk-up"),
        "up-model",
        "/v1/chat/completions",
    )
}

/// One attempt: the client request fenced `step` bytes at a time, then the pipeline.
pub(super) async fn attempt<I: RequestIngress>(
    streams: &Streams,
    exchange: &Exchange,
    ingress: &mut I,
    request: &mut Writer,
    body: &[u8],
    step: usize,
) -> (Result<Started, ExecError>, u64) {
    let response = streams.response(request);
    let id = response.id();
    let executor = executor();
    let attempt = exchange.attempt();
    let validated = fence(ingress, request, body, step, &executor.capability(&attempt)).expect("the relay accepts it");
    let mut handle = exchange.request(validated);
    (
        pipeline::start(&executor, &attempt, &mut handle, request, response, streams.readers(id)).await,
        id,
    )
}

/// Runs `body` from a `protocol` client. Returns the outcome, the response stream id and the
/// request stream, which must outlive the response.
pub(super) async fn run(
    streams: &Streams,
    exchange: &Exchange,
    protocol: &str,
    operation: Operation,
    body: &[u8],
    step: usize,
) -> (Result<Started, ExecError>, u64, Writer) {
    let mut request = streams.request();
    let (store, id) = (&streams.store, identity(Direction::Request));
    let outcome = match protocol {
        "chat" => {
            let mut ingress = chat::request::Ingress::new(&mut request, store, id, operation, LIMIT).unwrap();
            attempt(streams, exchange, &mut ingress, &mut request, body, step).await
        }
        "responses" => {
            let mut ingress = responses::request::Ingress::new(&mut request, store, id, operation, LIMIT).unwrap();
            attempt(streams, exchange, &mut ingress, &mut request, body, step).await
        }
        "anthropic" => {
            let mut ingress = anthropic::request::Ingress::new(&mut request, store, id, operation, LIMIT).unwrap();
            attempt(streams, exchange, &mut ingress, &mut request, body, step).await
        }
        "gemini" => {
            let mut ingress =
                gemini::request::Ingress::new(&mut request, store, id, operation, "client-model", LIMIT).unwrap();
            attempt(streams, exchange, &mut ingress, &mut request, body, step).await
        }
        other => panic!("no client protocol {other}"),
    };
    (outcome.0, outcome.1, request)
}

/// The producer's outcome and everything the response stream holds.
pub(super) async fn finish(streams: &Streams, started: Started, id: u64) -> (Result<(), ExecError>, Published, Writer) {
    let outcome = started.producer.await.expect("the producer does not panic");
    (outcome, streams.read_to_end(id).await, started.stream)
}

pub(super) fn records(published: &Published) -> Vec<String> {
    published
        .records
        .iter()
        .map(|r| String::from_utf8(r.clone()).unwrap())
        .collect()
}

fn lease_bytes(lease: &ScratchLease) -> Vec<u8> {
    let mut out = Vec::with_capacity(lease.len());
    while out.len() < lease.len() {
        out.extend_from_slice(lease.chunk(out.len()).unwrap());
    }
    out
}

/// What a client egress writes for the whole response stream.
pub(super) async fn deliver<E: ResponseEgress>(mut egress: E, stream: &mut Writer, mut reader: Reader) -> String {
    let mut out = Vec::new();
    while let Some(read) = reader.next().await {
        match read {
            Read::Record(lease) => egress
                .advance(stream, lease, |bytes| {
                    out.extend_from_slice(&lease_bytes(&bytes));
                    Ok(())
                })
                .expect("the egress accepts every canonical record"),
            Read::Terminal(terminal) => {
                assert_eq!(terminal, Terminal::Done);
                egress.finish().unwrap();
            }
        }
    }
    String::from_utf8(out).unwrap()
}

/// The client protocol's egress over stream `id`.
pub(super) async fn egress(streams: &Streams, protocol: &str, stream: &mut Writer, id: u64, mode: BodyMode) -> String {
    let (reader, op, ident) = (streams.reader(id), Operation::Generate, identity(Direction::Response));
    match protocol {
        "chat" => {
            deliver(
                chat::egress::Egress::new(stream, ident, op, mode, true, |_| {}).unwrap(),
                stream,
                reader,
            )
            .await
        }
        "responses" => {
            deliver(
                crate::support::responses_egress(stream, op, mode).unwrap(),
                stream,
                reader,
            )
            .await
        }
        "anthropic" => {
            deliver(
                anthropic::egress::Egress::new(stream, ident, op, mode, |_| {}).unwrap(),
                stream,
                reader,
            )
            .await
        }
        "gemini" => {
            deliver(
                gemini::egress::Egress::new(stream, ident, op, mode, |_| {}).unwrap(),
                stream,
                reader,
            )
            .await
        }
        other => panic!("no client protocol {other}"),
    }
}

pub(super) fn json_body(captured: &Captured) -> Value {
    serde_json::from_slice(&captured.body).unwrap()
}
