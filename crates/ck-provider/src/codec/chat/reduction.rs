use super::{aggregate, response::mapped_document};
use crate::codec::{
    Error, Result,
    document::{Document, Value},
    encode::{self, Encoder},
    event::{Kind, LocalId},
    identity::{answer_id, source_call},
    pieces::Pieces,
    table::Table,
};
use ck_stream::Writer;

#[path = "citations.rs"]
mod citations;
#[path = "egress_media.rs"]
mod media_events;

struct Tool {
    choice: u64,
    index: u64,
    wire_index: u64,
    custom: bool,
    legacy: bool,
    server: bool,
    /// The projected call id when it is a local id, and whether it is the canonical one.
    id: Option<LocalId>,
    canonical: bool,
}

/// Native topology shared by delivery and reconciliation; payloads remain leased.
pub struct Reduction {
    pub document: Option<Document>,
    /// The strings of the folded `document` that are still arriving.
    pieces: Pieces,
    tools: Table<Tool>,
    dense_tool_indexes: bool,
    answer: Option<LocalId>,
    media: Table<media_events::Projection>,
    parts: citations::TextParts,
}

impl Reduction {
    pub fn new(owner: &mut Writer) -> Result<Self> {
        Ok(Self {
            document: None,
            pieces: Pieces::new(owner)?,
            tools: Table::new(owner)?,
            dense_tool_indexes: false,
            answer: None,
            media: Table::new(owner)?,
            parts: citations::TextParts::new(owner)?,
        })
    }

    /// Delivery names missing call ids for the client; reconciliation stays canonical.
    pub fn for_client(mut self, answer: LocalId, streaming: bool) -> Self {
        self.answer = Some(answer);
        self.dense_tool_indexes = streaming;
        self
    }

    pub fn has_open_media(&self) -> bool {
        self.media.iter().any(|entry| entry.is_open())
    }

    /// Refresh the metadata-only streaming state without retaining delta payloads.
    pub fn refresh_metadata(&mut self, owner: &mut Writer, incoming: &Document) -> Result<()> {
        let current = self.document.as_ref().ok_or(Error::Schema)?;
        const FIELDS: [&str; 5] = ["id", "model", "created", "system_fingerprint", "service_tier"];
        let mut changed = false;
        for key in FIELDS {
            if let Some(value) = incoming.member(incoming.root(), key)? {
                changed |= match current.member(current.root(), key)? {
                    None => true,
                    Some(old) => match (current.node(old)?.value, incoming.node(value)?.value) {
                        (Value::Null, Value::Null) => false,
                        (Value::Null, _) | (_, Value::Null) => true,
                        _ if key == "created" => current.unsigned(old)? != incoming.unsigned(value)?,
                        _ => !super::response::equal(current, old, incoming, value)?,
                    },
                };
            }
        }
        if !changed {
            return Ok(());
        }
        self.document = Some(mapped_document(owner, |e| {
            e.bytes(b"{\"object\":\"chat.completion\",\"choices\":[]")?;
            for key in FIELDS {
                let supplied = incoming.member(incoming.root(), key)?.map(|value| (incoming, value));
                let retained = current.member(current.root(), key)?.map(|value| (current, value));
                if let Some((doc, value)) = supplied.or(retained) {
                    e.bytes(b",")?;
                    e.string(key)?;
                    e.bytes(b":")?;
                    doc.write(value, e)?;
                }
            }
            e.bytes(b"}")
        })?);
        Ok(())
    }

    /// Returns a native delta and whether provenance had no surviving parent.
    pub fn project(&mut self, owner: &mut Writer, kind: Kind, mut doc: Document) -> Result<(Option<Document>, bool)> {
        let root = doc.root();
        let x = doc.required(root, "x_ck")?;
        let mut lost = false;
        let projection = match kind {
            Kind::ResponseStart => {
                if self.document.is_some() {
                    return Err(Error::Schema);
                }
                self.parts.begin(&doc, x)?;
                doc.remove(root, "x_ck")?;
                // Canonical `status` restores a Responses answer; Chat Completions has no such member.
                doc.remove(root, "status")?;
                doc.set(root, "object", Value::Text("chat.completion"))?;
                doc.set(root, "choices", Value::Array)?;
                self.document = Some(doc);
                None
            }
            Kind::Chunk => {
                if let (Some(choice), Some(index)) = (doc.member(x, "choice_index")?, doc.member(x, "tool_index")?) {
                    let (choice, index) = (doc.unsigned(choice)?, doc.unsigned(index)?);
                    if self
                        .tools
                        .iter()
                        .any(|t| t.choice == choice && t.index == index && t.server)
                    {
                        return Ok((None, false));
                    }
                }
                if doc.member(x, "media_id")?.is_some() {
                    let id = crate::codec::media::media_id(&doc, x)?;
                    if self.media.iter().any(|media| media.id == id && !media.reachable()) {
                        return Ok((None, false));
                    }
                }
                doc.remove(root, "x_ck")?;
                lost = !super::provenance::restore(&mut doc, x)?;
                self.project_tools(&mut doc, x)?;
                self.parts.count(owner, &doc, x)?;
                Some(doc)
            }
            Kind::ToolStart => self.project_tool_start(owner, &doc, x)?,
            Kind::Usage => Some(self.project_usage(owner, &mut doc, x)?),
            Kind::Opaque | Kind::MediaStart | Kind::Data | Kind::MediaTranscript | Kind::MediaEnd => {
                self.project_media(owner, kind, doc, x)?
            }
            Kind::Grounding => self.project_grounding(owner, &doc, x)?,
            Kind::Annotation => self.project_annotation(owner, doc, x)?,
            Kind::BlockEnd => self.finish_citations(owner, &doc, x)?,
            _ => None,
        };
        Ok((projection, lost))
    }

    /// Publishes a tool call's name and identity as a native tool_calls or function_call delta.
    fn project_tool_start(&mut self, owner: &mut Writer, doc: &Document, x: usize) -> Result<Option<Document>> {
        let root = doc.root();
        let choice = doc.unsigned(doc.required(x, "choice_index")?)?;
        let index = doc.unsigned(doc.required(x, "tool_index")?)?;
        if self
            .tools
            .iter()
            .any(|tool| tool.choice == choice && tool.index == index)
        {
            return Err(Error::Schema);
        }
        let custom = doc.string_is(doc.required(root, "arguments_format")?, "text")?;
        let server = doc.string_is(doc.required(root, "kind")?, "server")?;
        let legacy = doc.member(x, "chat_legacy")?.is_some();
        let source = doc.required(x, "source")?;
        let provider = source_call(doc, x)?;
        let canonical = provider.is_none();
        let id = provider.map_or_else(|| doc.required(x, "tool_call_id"), Ok)?;
        let issued = match self.answer {
            Some(answer) if canonical => Some(answer_id("call_", answer, local_id(doc, id)?.ok_or(Error::Schema)?)?),
            _ => None,
        };
        let local = match issued {
            Some(id) => Some(id),
            None => local_id(doc, id)?,
        };
        if local.is_some()
            && self
                .tools
                .iter()
                .any(|tool| tool.choice == choice && tool.id == local && (canonical || tool.canonical))
        {
            return Err(Error::Unsupported);
        }
        let wire_index = self.wire_tool_index(doc, source, choice, index, server)?;
        self.tools.push(Tool {
            choice,
            index,
            wire_index,
            custom,
            legacy,
            server,
            id: local,
            canonical,
        })?;
        if server {
            return Ok(None);
        }
        let name = doc.required(root, "name")?;
        mapped_document(owner, |e| {
            e.bytes(b"{")?;
            chunk_base(self.document.as_ref().ok_or(Error::Schema)?, e)?;
            e.bytes(b",\"choices\":[{\"index\":")?;
            e.unsigned(choice)?;
            if legacy {
                e.bytes(b",\"delta\":{\"function_call\":{\"name\":")?;
                doc.write(name, e)?;
                e.bytes(b"}},\"finish_reason\":null}]")?;
            } else {
                e.bytes(b",\"delta\":{\"tool_calls\":[{\"index\":")?;
                e.unsigned(wire_index)?;
                e.bytes(b",\"id\":")?;
                match issued {
                    Some(id) => e.string(id.as_str())?,
                    None => doc.write(id, e)?,
                }
                e.bytes(b",\"type\":")?;
                e.string(if custom { "custom" } else { "function" })?;
                e.bytes(b",")?;
                e.string(if custom { "custom" } else { "function" })?;
                e.bytes(b":{\"name\":")?;
                doc.write(name, e)?;
                e.bytes(b"}}]},\"finish_reason\":null}]")?;
            }
            e.bytes(b"}")
        })
        .map(Some)
    }

    fn wire_tool_index(&self, doc: &Document, source: usize, choice: u64, index: u64, server: bool) -> Result<u64> {
        if !self.dense_tool_indexes || server || doc.string_is(doc.required(source, "protocol")?, "chat")? {
            return Ok(index);
        }
        Ok(self
            .tools
            .iter()
            .filter(|tool| tool.choice == choice && !tool.server && !tool.legacy)
            .count() as u64)
    }

    /// Publishes usage as a chunk: a Chat source's native value, filled from canonical counts it
    /// lacks, or for any other source the Chat projection of the canonical counts.
    fn project_usage(&self, owner: &mut Writer, doc: &mut Document, x: usize) -> Result<Document> {
        let root = doc.root();
        let usage = doc.required(root, "usage")?;
        let native = doc.required(usage, "native")?;
        let chat = doc.string_is(doc.required(native, "protocol")?, "chat")?;
        // A foreign native value names its counts differently, so it never stands in for Chat usage.
        let value = if chat {
            doc.required(native, "value")?
        } else {
            doc.set(native, "chat", Value::Object)?
        };
        for (canonical, wire) in [
            ("input_tokens", "prompt_tokens"),
            ("output_tokens", "completion_tokens"),
            ("total_tokens", "total_tokens"),
        ] {
            if !matches!(doc.node(value)?.value, Value::Null)
                && doc.member(value, wire)?.is_none()
                && let Some(n) = doc.member(usage, canonical)?
            {
                doc.set(value, wire, Value::Unsigned(doc.unsigned(n)?))?;
            }
        }
        for (canonical, detail, wire) in [
            ("cache_read_tokens", "prompt_tokens_details", "cached_tokens"),
            ("cache_write_tokens", "prompt_tokens_details", "cache_write_tokens"),
            ("reasoning_tokens", "completion_tokens_details", "reasoning_tokens"),
        ] {
            if !chat && let Some(n) = doc.member(usage, canonical)? {
                let details = match doc.member(value, detail)? {
                    Some(details) => details,
                    None => doc.set(value, detail, Value::Object)?,
                };
                doc.set(details, wire, Value::Unsigned(doc.unsigned(n)?))?;
            }
        }
        if !chat
            && doc.string_is(doc.required(native, "protocol")?, "responses")?
            && let source = doc.required(native, "value")?
            && matches!(doc.node(source)?.value, Value::Object)
        {
            for name in [
                "cost_in_usd_ticks",
                "cost_in_nano_usd",
                "num_sources_used",
                "num_server_side_tools_used",
                "server_side_tool_usage_details",
            ] {
                if let Some(field) = doc.member(source, name)? {
                    doc.detach(source, field)?;
                    doc.append(value, field)?;
                }
            }
        }
        mapped_document(owner, |e| {
            e.bytes(b"{")?;
            chunk_base(self.document.as_ref().ok_or(Error::Schema)?, e)?;
            e.bytes(b",\"choices\":[")?;
            if let Some(choice) = doc.member(x, "choice_index")? {
                e.bytes(b"{\"index\":")?;
                doc.write(choice, e)?;
                e.bytes(b",\"delta\":{},\"finish_reason\":null,\"usage\":")?;
                doc.write(value, e)?;
                e.bytes(b"}]")?;
            } else {
                e.bytes(b"],\"usage\":")?;
                doc.write(value, e)?;
            }
            e.bytes(b"}")
        })
    }

    /// Projects a media event onto the native field its attributes name.
    fn project_media(&mut self, owner: &mut Writer, kind: Kind, doc: Document, x: usize) -> Result<Option<Document>> {
        Ok(match kind {
            Kind::Opaque => {
                let id = crate::codec::media::media_id(&doc, x)?;
                let native = self
                    .media
                    .iter_mut()
                    .find(|entry| entry.id == id)
                    .ok_or(Error::Schema)?
                    .attributes(doc)?;
                native
                    .map(|(doc, value, field, choice)| self.native_field(owner, doc, value, field, choice))
                    .transpose()?
            }
            Kind::MediaStart => {
                let mut projection = media_events::Projection::start(owner, doc, x, &self.media)?;
                if self.media.iter().any(|entry| entry.id == projection.id) {
                    return Err(Error::Schema);
                }
                let native = projection.initial()?;
                self.media.push(projection)?;
                native
                    .map(|(doc, value, field, choice)| self.native_field(owner, doc, value, field, choice))
                    .transpose()?
            }
            _ => {
                let id = crate::codec::media::media_id(&doc, x)?;
                let position = self
                    .media
                    .iter()
                    .position(|entry| entry.id == id)
                    .ok_or(Error::Schema)?;
                let native = if kind == Kind::Data {
                    self.media[position].data(doc)?
                } else if kind == Kind::MediaTranscript {
                    self.media[position].transcript(doc)?
                } else {
                    self.media[position].end(&doc)?
                };
                native
                    .map(|(doc, value, field, choice)| self.native_field(owner, doc, value, field, choice))
                    .transpose()?
            }
        })
    }

    /// Merges a projected chunk into `document`, whose strings are whole after [`Self::complete`].
    pub fn fold(&mut self, owner: &mut Writer, projection: Document) -> Result<()> {
        let answer = self.document.as_mut().ok_or(Error::Schema)?;
        aggregate::fold(owner, answer, &mut self.pieces, projection)
    }

    /// Gives `document` the strings folded so far. Call it before reading them.
    pub fn complete(&mut self, owner: &mut Writer) -> Result<()> {
        match &mut self.document {
            Some(answer) => self.pieces.complete(owner, answer),
            None => Ok(()),
        }
    }

    fn project_tools(&self, doc: &mut Document, x: usize) -> Result<()> {
        let Some(choice_node) = doc.member(x, "choice_index")? else {
            return Ok(());
        };
        let Some(tool_node) = doc.member(x, "tool_index")? else {
            return Ok(());
        };
        let choice_index = doc.unsigned(choice_node)?;
        let tool_index = doc.unsigned(tool_node)?;
        let tool = self
            .tools
            .iter()
            .find(|t| t.choice == choice_index && t.index == tool_index)
            .ok_or(Error::Schema)?;
        let choices = doc.required(doc.root(), "choices")?;
        let choice = doc.node(choices)?.first.ok_or(Error::Schema)?;
        let delta = doc.required(choice, "delta")?;
        let Some(calls) = doc.member(delta, "tool_calls")? else {
            return Ok(());
        };
        let call = doc.node(calls)?.first.ok_or(Error::Schema)?;
        if tool.wire_index != tool.index {
            doc.set(call, "index", Value::Unsigned(tool.wire_index))?;
        }
        let Some(function) = doc.member(call, "function")? else {
            return Ok(());
        };
        if tool.legacy {
            doc.remove(delta, "tool_calls")?;
            doc.detach(call, function)?;
            doc.rename(function, "function_call")?;
            doc.append(delta, function)?;
        } else if tool.custom {
            doc.rename(function, "custom")?;
            if let Some(arguments) = doc.member(function, "arguments")? {
                doc.rename(arguments, "input")?;
            }
        }
        Ok(())
    }
}

fn chunk_base(doc: &Document, e: &mut Encoder<'_, '_>) -> Result<()> {
    let mut first = true;
    for key in ["id", "model", "created", "system_fingerprint", "service_tier"] {
        if let Some(value) = doc.member(doc.root(), key)? {
            if !first {
                e.bytes(b",")?;
            }
            first = false;
            e.string(key)?;
            e.bytes(b":")?;
            doc.write(value, e)?;
        }
    }
    e.bytes(b",\"object\":\"chat.completion.chunk\"")
}
/// String `node` as a local id, or `None` when it cannot be one (it then equals no canonical id).
fn local_id(doc: &Document, node: usize) -> Result<Option<LocalId>> {
    let mut bytes = [0u8; 64];
    let mut len = 0;
    let mut chars = doc.chars(node)?;
    while let Some(c) = chars.next_scalar()? {
        match bytes.get_mut(len) {
            Some(slot) if c.is_ascii() => *slot = c as u8,
            _ => return Ok(None),
        }
        len += 1;
    }
    Ok(std::str::from_utf8(&bytes[..len])
        .ok()
        .and_then(|s| LocalId::new(s).ok()))
}
