// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/responses_interactions.rs (append_tools, tool_identity_map)
//! The declaration selected for each wire name also identifies a returned Interactions call.

use crate::boundary::is;
use crate::codec::document::Document;
use crate::codec::encode::{self, Encoder};
use crate::codec::responses::request::write::fields::write_tools;
use crate::codec::{Error, Result};
use crate::json as gj;
use crate::xlate::{apply_patch, responses_tools as tools};
use ck_stream::Writer;
use std::collections::HashMap;

pub(super) fn from_responses(doc: &Document) -> Result<bool> {
    match doc.member(doc.root(), "x_ck")? {
        Some(x) => is(doc, x, "original_protocol", "responses"),
        None => Ok(false),
    }
}

/// Reconstruct just the declaration sources (not the entire request) for the shared
/// baseline Responses declaration grammar, including its order and collision rules.
pub(super) fn declarations(doc: &Document, owner: &mut Writer) -> Result<Vec<u8>> {
    let lease = encode::scratch(owner, |e| {
        let root = doc.root();
        e.bytes(b"{")?;
        if let Some(tools) = doc.member(root, "tools")? {
            e.bytes(b"\"tools\":")?;
            write_tools(doc, tools, e)?;
            e.bytes(b",")?;
        }
        e.bytes(b"\"input\":[")?;
        let mut first = true;
        for message in doc.children(doc.required(root, "messages")?)? {
            let Some(content) = doc.member(message, "content")? else {
                continue;
            };
            if !matches!(doc.node(content)?.value, crate::codec::document::Value::Array) {
                continue;
            }
            for part in doc.children(content)? {
                if is(doc, part, "type", "opaque")?
                    && is(doc, part, "protocol", "responses")?
                    && let Some(value) = doc.member(part, "value")?
                    && is(doc, value, "type", "additional_tools")?
                {
                    e.bytes(if first { b"" } else { b"," })?;
                    first = false;
                    doc.write(value, e)?;
                }
            }
        }
        e.bytes(b"]}")
    })?;
    let mut out = Vec::with_capacity(lease.len());
    while out.len() < lease.len() {
        out.extend_from_slice(lease.chunk(out.len())?);
    }
    Ok(out)
}

pub(crate) type Identities = HashMap<Vec<u8>, tools::Identity>;

pub(super) fn winners(raw: &[u8]) -> Vec<tools::Descriptor<'_>> {
    let mut descriptors = tools::descriptors(&gj::parse(raw));
    let winners = tools::winners(&descriptors);
    descriptors.retain(|d| winners.get(&d.name) == Some(&d.order));
    descriptors
}

pub(super) fn identities(descriptors: &[tools::Descriptor<'_>], antigravity: bool) -> Result<Identities> {
    descriptors
        .iter()
        .map(|d| {
            let wire = wire_name(utf8(&d.name)?, antigravity);
            Ok((
                wire.into_bytes(),
                tools::Identity {
                    name: d.local_name.clone(),
                    namespace: d.namespace.clone(),
                    custom: d.custom,
                    apply_patch: apply_patch::is_custom_tool(&d.tool),
                    tool_search: false,
                },
            ))
        })
        .collect()
}

pub(super) fn write(descriptors: &[tools::Descriptor<'_>], antigravity: bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    let mut first = true;
    for d in descriptors {
        let wire = wire_name(utf8(&d.name)?, antigravity);
        let patch = apply_patch::is_custom_tool(&d.tool);
        e.bytes(if first { b",\"tools\":[" } else { b"," })?;
        first = false;
        e.bytes(b"{\"type\":\"function\",\"name\":")?;
        e.string(&wire)?;
        let description = if patch {
            apply_patch::description(&d.tool)
        } else {
            tools::tool_description(&d.tool)
        };
        if !description.is_empty() {
            e.bytes(b",\"description\":")?;
            e.string(utf8(&description)?)?;
        }
        let parameters = if patch {
            Some(apply_patch::PARAMETERS.as_bytes())
        } else if d.custom {
            Some(br#"{"type":"object","properties":{"input":{"type":"string"}},"required":["input"]}"#.as_slice())
        } else {
            None
        };
        if let Some(parameters) = parameters {
            e.bytes(b",\"parameters\":")?;
            e.bytes(parameters)?;
        } else if let Some(parameters) = tools::tool_parameters(&d.tool) {
            e.bytes(b",\"parameters\":")?;
            e.bytes(&parameters.raw)?;
        }
        e.bytes(b"}")?;
    }
    if !first {
        e.bytes(b"]")?;
    }
    Ok(())
}

pub(super) fn wire_name(name: &str, antigravity: bool) -> String {
    if antigravity
        && matches!(
            name.trim_start_matches("external_"),
            "read_file" | "write_file" | "execute_code"
        )
    {
        format!("external_{name}")
    } else {
        name.to_owned()
    }
}

pub(super) fn utf8(bytes: &[u8]) -> Result<&str> {
    std::str::from_utf8(bytes).map_err(|_| Error::Schema)
}
