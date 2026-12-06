//! One contract-path attempt, from client ingress through Devin to client egress.

use ck_provider::codec::event::Direction;
use ck_provider::codec::{BodyMode, Operation, ResponseEgress};
use ck_provider::devin::DevinExecutor;
use ck_provider::exec::ExecError;
use ck_provider::executors::{DeviceExecutors, Executors};
use ck_provider::types::{Client, Execute, Request};
use ck_stream::{Read, Reader, ScratchLease, Terminal, Writer};

use super::support::{self, Exchange, Streams, fence, identity};

const LIMIT: u64 = 1 << 20;

fn devin_executors() -> Executors {
    Executors {
        claude: ck_provider::claude::ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
        codex: Default::default(),
        devices: DeviceExecutors {
            devin: DevinExecutor::with_client(wreq::Client::new()),
            ..Default::default()
        },
        openai: Default::default(),
        google: Default::default(),
    }
}

/// What a contract-arm attempt produced: the client output, and the failure that ended the
/// attempt before (`start`) or after (`producer`) it answered.
#[derive(Debug, Default)]
pub(super) struct Outcome {
    pub output: String,
    pub error: Option<ExecError>,
    pub usage: Option<ck_provider::usage_snapshot::CanonicalUsage>,
}

impl Outcome {
    fn failed(error: ExecError) -> Self {
        Self {
            error: Some(error),
            ..Self::default()
        }
    }
}

fn lease_bytes(lease: &ScratchLease) -> Vec<u8> {
    let mut out = Vec::with_capacity(lease.len());
    while out.len() < lease.len() {
        out.extend_from_slice(lease.chunk(out.len()).unwrap());
    }
    out
}

async fn deliver<E: ResponseEgress>(mut egress: E, stream: &mut Writer, mut reader: Reader) -> String {
    let mut out = Vec::new();
    while let Some(read) = reader.next().await {
        match read {
            Read::Record(lease) => {
                if let Err(error) = egress.advance(stream, lease, |bytes| {
                    out.extend_from_slice(&lease_bytes(&bytes));
                    Ok(())
                }) {
                    panic!("client egress: {error}");
                }
            }
            Read::Terminal(Terminal::Done) => {
                egress.finish().unwrap();
            }
            Read::Terminal(_) => break,
        }
    }
    String::from_utf8(out).unwrap()
}

/// One attempt of a `protocol` client's `body` on `exchange` through the selector.
pub(super) async fn exchange_run(
    exchange: &Exchange,
    protocol: &str,
    operation: Operation,
    stream: bool,
    body: &[u8],
) -> Outcome {
    let executors = devin_executors();
    let executor = &executors.devices.devin;
    let streams = Streams::new();
    let mut request = streams.request();
    let response = streams.response(&request);
    let id = response.id();
    let reader = streams.reader(id);
    let usage_reader = streams.reader(id);
    let (store, ident) = (&streams.store, identity(Direction::Request));
    let attempt = exchange.attempt();
    let model = exchange.model.as_str();
    macro_rules! start_with_ingress {
        ($protocol:ident $(, $model:expr)?) => {{
            let mut ingress = ck_translate::$protocol::request::Ingress::new(
                &mut request, store, ident, operation, $($model,)? LIMIT,
            ).unwrap();
            let validated = match fence(
                &mut ingress,
                &mut request,
                body,
                body.len(),
                &executor.capability(&attempt),
            ) {
                Ok(validated) => validated,
                Err(e) => {
                    return Outcome::failed(ExecError::local(
                        400,
                        ck_provider::exec::FailureScope::Request,
                        format!("fence: {e}"),
                    ));
                }
            };
            assert_eq!(executors.destination(&attempt), Some("interactions"));
            let view = validated.view();
            let validated = executors.refence(&attempt, view).expect("the selector re-fences it");
            let mut handle = Request::new(
                validated,
                Client {
                    original: body,
                    ..exchange.request_client()
                },
            );
            executors
                .start(&attempt, &mut handle, &mut request, response, streams.readers(id))
                .await
        }};
    }
    let started = match protocol {
        "chat" => start_with_ingress!(chat),
        "anthropic" => start_with_ingress!(anthropic),
        "responses" => start_with_ingress!(responses),
        _ => start_with_ingress!(gemini, model),
    };
    let started = match started {
        Ok(started) => started,
        Err(error) => return Outcome::failed(error),
    };
    let mut out_stream = started.stream;
    let usage = tokio::spawn(ck_provider::usage_snapshot::read(out_stream.allocator(), usage_reader));
    let output = render_client_response(&mut out_stream, reader, protocol, operation, stream).await;
    let error = match started.producer.await {
        Ok(Err(error)) => Some(error),
        _ => None,
    };
    Outcome {
        output,
        error,
        usage: usage.await.unwrap().0.attempt().cloned(),
    }
}

async fn render_client_response(
    out_stream: &mut Writer,
    reader: Reader,
    protocol: &str,
    operation: Operation,
    stream: bool,
) -> String {
    let mode = if stream {
        BodyMode::Streaming
    } else {
        BodyMode::Buffered
    };
    let rid = identity(Direction::Response);
    match protocol {
        "chat" => {
            let egress =
                ck_translate::chat::egress::Egress::new(out_stream, rid, operation, mode, true, |_| {}).unwrap();
            deliver(egress, out_stream, reader).await
        }
        "anthropic" => {
            let egress =
                ck_translate::anthropic::egress::Egress::new(out_stream, rid, operation, mode, |_| {}).unwrap();
            deliver(egress, out_stream, reader).await
        }
        "responses" => {
            let _ = rid;
            let egress = support::responses_egress(out_stream, operation, mode).unwrap();
            deliver(egress, out_stream, reader).await
        }
        _ => {
            let egress = ck_translate::gemini::egress::Egress::new(out_stream, rid, operation, mode, |_| {}).unwrap();
            deliver(egress, out_stream, reader).await
        }
    }
}
