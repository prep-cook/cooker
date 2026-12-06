use super::*;

pub(super) fn identity(direction: Direction) -> Identity {
    Identity {
        request_id: LocalId::new("request").unwrap(),
        stream_id: LocalId::new("stream").unwrap(),
        attempt: 1,
        direction,
    }
}
pub(super) fn bytes(lease: &ck_stream::ScratchLease) -> Vec<u8> {
    let mut out = Vec::new();
    while out.len() < lease.len() {
        out.extend_from_slice(lease.chunk(out.len()).unwrap());
    }
    out
}
pub(super) fn events(raw: &[u8]) -> Vec<Value> {
    std::str::from_utf8(raw)
        .unwrap()
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}
/// Asserts that the last event is the boundary error the Chat codec also emits.
pub(super) fn assert_invalid_input(raw: &[u8], scope: &str) {
    let error = events(raw).pop().unwrap();
    assert_eq!(error["code"], "stream.invalid_input");
    assert_eq!(error["status"], if scope == "client" { 400 } else { 502 });
    assert_eq!(error["message"], "Invalid boundary input");
    assert_eq!(error["scope"], scope);
}
pub(super) fn request(input: &[u8], operation: Operation) -> (Value, Vec<Value>) {
    let whole = request_fragmented(input, operation, input.len());
    let fragmented = request_fragmented(input, operation, 7);
    assert_eq!(whole.0, fragmented.0);
    fragmented
}
pub(super) fn request_fragmented(input: &[u8], operation: Operation, fragment: usize) -> (Value, Vec<Value>) {
    let mut mapped = Mapped::new();
    let mut ingress = anthropic::request::Ingress::new(
        &mut mapped.writer,
        &mapped.store,
        identity(Direction::Request),
        operation,
        1024 * 1024,
    )
    .unwrap();
    for chunk in input.chunks(fragment) {
        ingress.advance(&mut mapped.writer, chunk).unwrap();
    }
    let ready = ingress
        .finish(
            &mut mapped.writer,
            &ck_provider::codec::anthropic::request::AnthropicCapability::default(),
        )
        .unwrap();
    let output = ck_provider::codec::anthropic::request::Egress {
        destination: "anthropic",
        upstream_stream: operation == Operation::Generate,
        default_max_tokens: None,
    }
    .encode(&ready, &mut mapped.writer)
    .unwrap();
    (
        serde_json::from_slice(&bytes(&output)).unwrap(),
        events(&mapped.output(&mapped.writer)),
    )
}
pub(super) fn response(
    input: &[u8],
    upstream: BodyMode,
    downstream: BodyMode,
    operation: Operation,
    fragment: usize,
) -> (Vec<u8>, Vec<Value>) {
    response_with_diagnostic(input, upstream, downstream, operation, fragment, |_| {})
}
pub(super) fn response_with_diagnostic(
    input: &[u8],
    upstream: BodyMode,
    downstream: BodyMode,
    operation: Operation,
    fragment: usize,
    diagnostic: fn(anthropic::egress::Diagnostic),
) -> (Vec<u8>, Vec<Value>) {
    let mut mapped = Mapped::new();
    let mut reader = mapped.store.reader(mapped.writer.id(), 0).unwrap();
    let mut ingress = ck_provider::codec::anthropic::response::Ingress::new(
        &mut mapped.writer,
        identity(Direction::Response),
        operation,
        upstream,
        1024 * 1024,
    )
    .unwrap();
    let mut egress = anthropic::egress::Egress::new(
        &mut mapped.writer,
        identity(Direction::Response),
        operation,
        downstream,
        diagnostic,
    )
    .unwrap();
    let mut output = Vec::new();
    for chunk in input.chunks(fragment) {
        ingress.advance(&mut mapped.writer, chunk).unwrap();
        while let Poll::Ready(Some(ck_stream::Read::Record(lease))) = reader.try_next() {
            egress
                .advance(&mut mapped.writer, lease, |part| {
                    output.extend_from_slice(&bytes(&part));
                    Ok(())
                })
                .unwrap();
        }
    }
    ingress.finish(&mut mapped.writer).unwrap();
    while let Poll::Ready(Some(ck_stream::Read::Record(lease))) = reader.try_next() {
        egress
            .advance(&mut mapped.writer, lease, |part| {
                output.extend_from_slice(&bytes(&part));
                Ok(())
            })
            .unwrap();
    }
    egress.finish().unwrap();
    (output, events(&mapped.output(&mapped.writer)))
}
pub(super) fn sse(rows: &[Value]) -> Vec<u8> {
    let mut out = String::new();
    for row in rows {
        out.push_str(&format!("event: {}\ndata: {}\n\n", row["type"].as_str().unwrap(), row));
    }
    out.into_bytes()
}
pub(super) fn stream() -> Vec<Value> {
    vec![
        json!({"type":"message_start","message":{"id":"msg_a","model":"claude","role":"assistant","content":[],"usage":{"input_tokens":2,"cache_read_input_tokens":3,"cache_creation_input_tokens":7,"output_tokens":0,"cache_creation":{"ephemeral_5m_input_tokens":4,"ephemeral_1h_input_tokens":3}}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"consider"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"signed/"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"\nopaque=="}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"redacted=="}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"call-A","name":"lookup","input":{}}}),
        json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"q\":"}}),
        json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"值\"}"}}),
        json!({"type":"content_block_stop","index":2}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":9}}),
        json!({"type":"message_stop"}),
    ]
}
