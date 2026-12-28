//! Usage snapshots of an image response: the model's own, and the image tool's apart from it.
//! The payload is `{usage: UsageSnapshot}`; the provider's own fields, such as xAI's
//! `cost_in_usd_ticks`, stay in `native`.

use ck_stream::Writer;

use super::State;
use crate::{
    boundary,
    codec::{
        Error, Result,
        document::{Document, Value},
        encode::Encoder,
        event::{Emitter, Kind, Scope},
        images::request::present,
    },
};

/// Canonical counts: `(snapshot member, path in the native usage)`.
const COUNTS: &[(&str, &[&str])] = &[
    ("input_tokens", &["input_tokens"]),
    ("output_tokens", &["output_tokens"]),
    ("total_tokens", &["total_tokens"]),
    ("cache_read_tokens", &["input_tokens_details", "cached_tokens"]),
    ("reasoning_tokens", &["output_tokens_details", "reasoning_tokens"]),
];
/// Modality breakdowns, written under `details`.
const DETAILS: &[(&str, &[&str])] = &[
    ("input_text_tokens", &["input_tokens_details", "text_tokens"]),
    ("input_image_tokens", &["input_tokens_details", "image_tokens"]),
    ("output_text_tokens", &["output_tokens_details", "text_tokens"]),
    ("output_image_tokens", &["output_tokens_details", "image_tokens"]),
];

impl State {
    /// The response's own usage. The reports of one response are never added: each streamed
    /// completion may carry the same total, so only a report larger than those before it is
    /// published, and that snapshot replaces the earlier one.
    pub(super) fn usage(&mut self, owner: &mut Writer, doc: &Document, node: usize) -> Result<()> {
        if matches!(doc.node(node)?.value, Value::Null) {
            return Ok(());
        }
        let tokens = tokens(doc, node)?;
        if self.usage.is_some_and(|largest| tokens <= largest) {
            return Ok(());
        }
        self.usage = Some(tokens);
        let protocol = self.wire.protocol();
        let Some(job) = self.job.as_mut() else {
            return snapshot(&mut self.emitter, protocol, owner, doc, node, Charge::Model);
        };
        // A deferred job's usage is the job's: a poll's report is published only when it
        // reports a count and the job table charges the job with it; any other publishes nothing.
        let id = job.id.clone().ok_or(Error::Schema)?;
        if !reports(doc, node)? {
            return Ok(());
        }
        let emitter = &mut self.emitter;
        job.ledger.charge(&id, &mut || {
            snapshot(emitter, protocol, owner, doc, node, Charge::Job(&id))
        })?;
        Ok(())
    }
}

/// The image model named by the upload after the executor applied the payload rules.
pub(crate) fn sent_tool(request: &[u8]) -> Option<String> {
    let mut model = None;
    crate::json::get(request, "tools").each(|_, tool| {
        if tool.get("type").str() == "image_generation" {
            let name = tool.get("model");
            if name.kind == crate::json::Kind::String && !name.str().is_empty() {
                model = Some(name.str().into_owned());
                return false;
            }
        }
        true
    });
    model
}

/// The image tool's report in `response`, which stands beside the model's `usage`. A member of
/// another shape is no report.
pub(in crate::codec) fn tool_report(doc: &Document, response: usize) -> Result<Option<usize>> {
    let object = |node: &usize| matches!(doc.node(*node).map(|node| node.value), Ok(Value::Object));
    match present(doc, response, "tool_usage")?.filter(object) {
        Some(tools) => Ok(present(doc, tools, "image_gen")?.filter(object)),
        None => Ok(None),
    }
}

/// Publishes the image tool's `report` of `response`, apart from the model's, under the
/// `tool:<model>` scope.
pub(in crate::codec) fn publish_tool(
    emitter: &mut Emitter,
    protocol: &'static str,
    owner: &mut Writer,
    doc: &Document,
    response: usize,
    report: usize,
    sent: Option<&str>,
) -> Result<()> {
    let tool = Charge::Tool(tool_model(doc, response)?, sent.unwrap_or("image_generation"));
    snapshot(emitter, protocol, owner, doc, report, tool)
}

enum Charge<'a> {
    Model,
    Tool(Option<usize>, &'a str),
    Job(&'a str),
}

fn snapshot(
    emitter: &mut Emitter,
    protocol: &'static str,
    owner: &mut Writer,
    doc: &Document,
    node: usize,
    charge: Charge<'_>,
) -> Result<()> {
    if !matches!(doc.node(node)?.value, Value::Object) {
        return Err(Error::Schema);
    }
    emitter.emit(
        owner,
        Kind::Usage,
        Scope::default(),
        |e| {
            if let Charge::Tool(model, fallback) = charge {
                e.bytes(b",\"scope\":\"tool:")?;
                match model {
                    Some(model) => doc.write_contents(model, e)?,
                    None => e.escaped(fallback)?,
                }
                e.bytes(b"\"")?;
            }
            if let Charge::Job(job) = charge {
                e.bytes(b",\"scope\":\"job:")?;
                e.escaped(job)?;
                e.bytes(b"\"")?;
            }
            e.bytes(b",\"usage\":{\"native\":{\"protocol\":")?;
            e.string(protocol)?;
            e.bytes(b",\"value\":")?;
            doc.write(node, e)?;
            e.bytes(b"},\"final\":true")?;
            for (name, path) in COUNTS {
                if let Some(count) = count(doc, node, path)? {
                    e.bytes(b",")?;
                    e.string(name)?;
                    e.bytes(b":")?;
                    doc.write(count, e)?;
                }
            }
            details(doc, node, e)?;
            e.bytes(b"}")
        },
        |_| Ok(()),
    )?;
    Ok(())
}

fn details(doc: &Document, node: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    let mut first = true;
    for (name, path) in DETAILS {
        if let Some(count) = count(doc, node, path)? {
            e.bytes(if first { b",\"details\":{" } else { b"," })?;
            first = false;
            e.string(name)?;
            e.bytes(b":")?;
            doc.write(count, e)?;
        }
    }
    if !first {
        e.bytes(b"}")?;
    }
    Ok(())
}

/// Whether a usage object reports a billed value: xAI's `cost_in_usd_ticks` or a canonical count.
/// An empty usage reports nothing, so it does not spend a job's charge.
fn reports(doc: &Document, node: usize) -> Result<bool> {
    if !matches!(doc.node(node)?.value, Value::Object) {
        return Err(Error::Schema);
    }
    for (_, path) in COUNTS {
        if count(doc, node, path)?.is_some() {
            return Ok(true);
        }
    }
    Ok(count(doc, node, &["cost_in_usd_ticks"])?.is_some())
}

/// The tokens a report is charged as.
fn tokens(doc: &Document, report: usize) -> Result<u64> {
    let read =
        |name: &str| -> Result<Option<u64>> { count(doc, report, &[name])?.map(|node| doc.unsigned(node)).transpose() };
    let usage = ck_quota::Usage {
        total: read("total_tokens")?,
        input: read("input_tokens")?,
        output: read("output_tokens")?,
    };
    Ok(ck_quota::Charge::of(Some(usage)).tokens())
}

/// Whether a report counts any token. One of another shape counts none.
pub(in crate::codec) fn counts_tokens(doc: &Document, report: usize) -> Result<bool> {
    for (_, path) in COUNTS {
        if let Some(count) = count(doc, report, path)?
            && doc.unsigned(count)? > 0
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The unsigned count at `path`, when the native usage reports one: null and absent counts stay
/// out of the snapshot, and the native value keeps them.
fn count(doc: &Document, mut node: usize, path: &[&str]) -> Result<Option<usize>> {
    for name in path {
        if !matches!(doc.node(node)?.value, Value::Object) {
            return Ok(None);
        }
        match doc.member(node, name)? {
            Some(child) => node = child,
            None => return Ok(None),
        }
    }
    Ok(match doc.node(node)?.value {
        Value::Unsigned(_) | Value::Number(_) if doc.unsigned(node).is_ok() => Some(node),
        _ => None,
    })
}

/// The image tool's model: the `model` of the response's `image_generation` tool, when it names one.
fn tool_model(doc: &Document, response: usize) -> Result<Option<usize>> {
    let Some(tools) = doc.member(response, "tools")? else {
        return Ok(None);
    };
    if !matches!(doc.node(tools)?.value, Value::Array) {
        return Ok(None);
    }
    for tool in doc.children(tools)? {
        if matches!(doc.node(tool)?.value, Value::Object)
            && boundary::is(doc, tool, "type", "image_generation")?
            && let Some(model) = super::filled(doc, tool, "model")?
            && matches!(doc.node(model)?.value, Value::String(_))
        {
            return Ok(Some(model));
        }
    }
    Ok(None)
}
