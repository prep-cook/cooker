//! Settlement reads the projected metadata stream and the buffered drain's unpublished usage, if any.
use super::{Facts, sessions};
use crate::Runtime;
use crate::observability::usage_record::{self, AttemptReport};
use ck_data_control::{DataKind, DataRef, Purpose};
use ck_provider::codec::document::{Document, Value};
use ck_provider::codec::event::Kind;
use ck_provider::codec::internal;
use ck_provider::credential::Credential;
use ck_provider::usage_snapshot::{self, ResponseFacts, Usage};
use ck_stream::Read;
use std::sync::Arc;
use std::time::Instant;

/// Messages, wire bytes and decoded media bytes per sender, from the final counters.
#[derive(Default)]
pub(super) struct Counts {
    pub(super) client: [u64; 3],
    pub(super) upstream: [u64; 3],
}

/// Reads the ended session's stream once: every usage snapshot by scope, recorded as the
/// session's usage records when `record` names whom to record them for, and the final
/// counters for the end log. Drops `held` after.
pub(super) async fn settle(
    rt: &Arc<Runtime>,
    record: Option<(&Facts, &Credential, &str, Instant)>,
    held: sessions::Held,
    buffered_usage: Option<sessions::BufferedUsage>,
) -> Counts {
    let mut stream = held.stream();
    let mut usage = Usage::default();
    let mut counts = Counts::default();
    match rt.streams().reader(stream.id(), 0) {
        Ok(mut reader) => {
            while let Some(Read::Record(lease)) = reader.next().await {
                let read = internal::decode(&mut stream, lease).and_then(|(kind, doc)| match kind {
                    Kind::Usage => usage_snapshot::observe(&doc, &mut usage),
                    Kind::Operation => read_counters(&doc, &mut counts),
                    _ => Ok(()),
                });
                if let Err(error) = read {
                    tracing::warn!(%error, "live session usage reader stopped before the stream's terminal");
                    break;
                }
            }
        }
        Err(error) => tracing::warn!(%error, "live session stream unreadable for usage"),
    }
    if let Some(record) = record {
        if let Some((scope, snapshot)) = buffered_usage {
            usage.replace(scope, snapshot);
        }
        publish(rt, record, held, usage);
    }
    counts
}

fn publish(
    rt: &Runtime,
    (facts, credential, upstream_model, began): (&Facts, &Credential, &str, Instant),
    held: sessions::Held,
    usage: Usage,
) {
    let mut response = ResponseFacts::default();
    let stream_id = held.stream().id();
    if !upstream_model.is_empty() {
        response.model = Some(upstream_model.to_owned());
    }
    // The metadata reader keeps the last report per scope. Charge their total once;
    // the call's sideband is a duplicate view of its media channel and never bills.
    let total = usage
        .attempt()
        .into_iter()
        .chain(usage.scoped().map(|(_, report)| report))
        .map(|report| {
            ck_quota::Charge::of(Some(ck_quota::Usage {
                total: report.total_tokens,
                input: report.input_tokens,
                output: report.output_tokens,
            }))
        })
        .filter_map(|charge| match charge {
            ck_quota::Charge::Reported(tokens) => Some(tokens),
            ck_quota::Charge::Unreported => None,
        })
        .reduce(u64::saturating_add);
    let output = DataRef {
        kind: DataKind::LiveSessionMetadata,
        purpose: Purpose::AttemptOutput,
        source: stream_id,
        after: 0,
        generation: stream_id,
    };
    let attempt = rt.control.attempt(&facts.request, 1, (), output);
    drop(held);
    let outcome = rt.control.complete(
        attempt.completion,
        total.map(|total| ck_quota::Usage {
            total: Some(total),
            ..Default::default()
        }),
    );
    let line = session_line(facts, began);
    usage_record::publish(
        rt.usage_queue(),
        AttemptReport {
            line: &line,
            caller: &facts.caller,
            credential,
            upstream_model,
            endpoint: &facts.endpoint,
            method: &facts.method,
            operation: None,
            stream: true,
            session: usage_record::SessionFacts::default(),
            headers: &facts.headers,
            latency: began.elapsed(),
            response_headers: None,
            error: None,
            clock: &facts.clock,
            // A socket has no request body.
            request_body: b"{}",
            format: ck_provider::format::Format::OpenAI,
            observed: None,
        },
        &usage,
        &response,
        &outcome,
        None,
    );
}

/// The log line that names this session's record.
fn session_line(facts: &Facts, began: Instant) -> crate::log::Line {
    crate::log::Line {
        request: facts.clock.request_id().to_owned(),
        reference: facts.request.record().map(str::to_owned),
        route: facts.model.clone(),
        attempt: 1,
        selection: facts.selection.0,
        target: facts.selection.1.clone(),
        began,
    }
}

/// The `realtime.counters` operation's per-sender counts; other operations are skipped.
fn read_counters(doc: &Document, counts: &mut Counts) -> ck_provider::codec::Result<()> {
    let root = doc.root();
    let Some(kind) = doc.member(root, "kind")? else {
        return Ok(());
    };
    if !matches!(doc.node(kind)?.value, Value::String(_) | Value::Text(_))
        || !doc.string_is(kind, "realtime.counters")?
    {
        return Ok(());
    }
    let value = doc.required(root, "value")?;
    for (name, slot) in [("client", &mut counts.client), ("upstream", &mut counts.upstream)] {
        let sender = doc.required(value, name)?;
        for (index, field) in ["messages", "bytes", "decoded_bytes"].into_iter().enumerate() {
            slot[index] = doc.unsigned(doc.required(sender, field)?)?;
        }
    }
    Ok(())
}
