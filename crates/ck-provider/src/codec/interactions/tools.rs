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
use std::convert::Infallible;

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

pub(super) fn write(
    descriptors: &[tools::Descriptor<'_>],
    antigravity: bool,
    search: bool,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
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
    finish(first, search, e)
}

pub(super) fn finish(first: bool, search: bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    if search {
        e.bytes(if first { b",\"tools\":[" } else { b"," })?;
        e.bytes(br#"{"type":"google_search"}"#)?;
    }
    if !first || search {
        e.bytes(b"]")?;
    }
    Ok(())
}

/// Antigravity has sandbox tools of its own. A client tool whose name, less every leading
/// `external_`, is one of theirs gets one more on the way up and loses it on the way down.
pub(super) const EXTERNAL_PREFIX: &str = "external_";

/// Whether the name `next` reads is such a name. Only as much as the longest of the sandbox
/// names is held, however long the name is.
pub(super) fn sandbox_name<E>(
    mut next: impl FnMut() -> std::result::Result<Option<char>, E>,
) -> std::result::Result<bool, E> {
    const TOOLS: [&str; 3] = ["read_file", "write_file", "execute_code"];
    let mut base = String::new();
    let mut prefixes = true;
    while let Some(c) = next()? {
        base.push(c);
        if prefixes && base == EXTERNAL_PREFIX {
            base.clear();
            continue;
        }
        prefixes = prefixes && EXTERNAL_PREFIX.starts_with(&base);
        if !prefixes && base.len() > "execute_code".len() {
            return Ok(false);
        }
    }
    Ok(TOOLS.contains(&base.as_str()))
}

pub(super) fn wire_name(name: &str, antigravity: bool) -> String {
    let mut chars = name.chars();
    if antigravity && sandbox_name(|| Ok::<_, Infallible>(chars.next())) == Ok(true) {
        format!("{EXTERNAL_PREFIX}{name}")
    } else {
        name.to_owned()
    }
}

pub(super) fn utf8(bytes: &[u8]) -> Result<&str> {
    std::str::from_utf8(bytes).map_err(|_| Error::Schema)
}
