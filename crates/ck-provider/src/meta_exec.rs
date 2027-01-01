//! The Meta Muse executor over the internal stream: generation
//! and compaction summaries go to `{base}/responses` through the Responses request egress.
//!
//! Request controls follow Meta policy, not Codex defaults. Upstream events pass through
//! the Codex event layer with Meta's failure and completion rules. Credential enrichment,
//! inline mint and headers are in `meta`.
//!
//! Codex's freeform `apply_patch` tool goes upstream as the JSON function Meta takes, and the
//! apply_patch bridge in the event layer turns the calls back into the custom tool. A Chat
//! client's ordinary `apply_patch` function wins over a custom tool of that name.

use crate::codec::document::Document;
use crate::codec::images::response::sent_tool;
use crate::codec::responses::request::Egress;
use crate::codec::responses::response::Ingress;
use crate::codec::{self, BodyMode, Capability, Operation, RequestEgress, RequestView};
use crate::exec::{ExecError, FailureScope, UsageSink, copy, encoding, source, streaming};
use crate::format::Format;
use crate::json as gj;
use crate::thinking::{ModelCaps, RequestThinking, apply_request_thinking, parse_suffix};
use crate::xlate::apply_patch_responses as apply_patch;
use bytes::Bytes;

use crate::codex_events::{self as events, Backend, Events};
use crate::kimi_http::{capture_chunk, capture_error, capture_metadata, capture_request, read_all_strict};
use crate::meta::{self, LINE_LIMIT, MetaExecutor, PROVIDER};
use crate::proxy::{MAX_ERROR_BODY, Proxy, send};
use crate::responses_compaction::request as compaction;
use crate::types::{Attempt, Body, Counted, Execute, Request, Streams, Upstream};

/// The capability key of Meta credentials.
pub const DESTINATION: &str = "meta";

/// Responses generation and its token count.
pub struct MetaCapability;

impl Capability for MetaCapability {
    fn destination(&self) -> &'static str {
        DESTINATION
    }

    fn validate(&self, view: RequestView<'_>) -> codec::Result<()> {
        let generate = match view.operation {
            Operation::Generate => view,
            // A count is valid exactly when the generation it projects is.
            Operation::CountTokens => RequestView {
                operation: Operation::Generate,
                ..view
            },
            Operation::Compact => return Err(codec::Error::Unsupported),
            Operation::Media(_) | Operation::AlphaSearch => return Err(codec::Error::Unsupported),
        };
        crate::codec::responses::request::validate_meta(generate)
    }
}

impl Execute for MetaExecutor {
    type Capability = MetaCapability;
    type Ingress = Ingress;

    fn capability(&self, _attempt: &Attempt<'_>) -> MetaCapability {
        MetaCapability
    }

    async fn execute(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Upstream<Ingress>, ExecError> {
        let enriched = self.ensure_auth(attempt.credential, attempt.cfg).await?;
        let doc = request.validated().view().document;
        // Go tracks only the round trip of a streaming client's response.
        let packet_only = streaming(doc).map_err(encoding)?;
        let upload = encode(&request.validated(), streams.request, true)?;
        let (body, bridge) = shape(attempt, request, upload)?;
        let usage = request.client.usage;
        usage.request(Format::Codex, &body);
        let (base, token) = meta::creds(&enriched);
        if base.trim().is_empty() {
            return Err(ExecError::local(
                401,
                FailureScope::Credential,
                "meta executor: missing provider baseURL",
            ));
        }
        let scratch = streams.response.allocator();
        let ingress = response_ingress(streams.response, attempt.identity, doc, &body, packet_only)?;
        let url = format!("{}/responses", base.strip_suffix('/').unwrap_or(&base));
        let client = self.clients.get(&Proxy::effective(&enriched, attempt.cfg));
        let headers = meta::headers(
            attempt.credential,
            request.client.headers,
            request.client.session,
            &token,
        );
        let capture = usage.capture();
        let (auth_type, auth_value) = crate::registry::dynamic::account_info(&enriched);
        capture_request(
            capture,
            &enriched,
            &url,
            &headers,
            &body,
            PROVIDER,
            (auth_type, &auth_value),
        );
        usage.round_trip_started();
        let mut upstream = send(&client, &url, headers, Bytes::from(body), None)
            .await
            .inspect_err(|e| capture_error(capture, e))?;
        capture_metadata(capture, upstream.status, &upstream.headers);
        upstream.body = crate::kimi_http::track_first_byte(upstream.body, usage, packet_only);
        if !(200..300).contains(&upstream.status) {
            // Go returns a failed error-body read as is, never classified by status.
            let error_body = read_all_strict(upstream.body, MAX_ERROR_BODY)
                .await
                .inspect_err(|e| capture_error(capture, e))?;
            capture_chunk(capture, &error_body);
            let mut error = meta::upstream_error(upstream.status, &error_body);
            crate::upstream::attach_headers(&mut error, upstream.headers);
            return Err(error);
        }
        let rules = Events::new(scratch, false, Backend::Meta, None).bridged(bridge);
        Ok(Upstream {
            status: upstream.status,
            headers: upstream.headers,
            body: observed(upstream.body, usage, rules),
            ingress,
        })
    }

    async fn count_tokens(
        &self,
        _attempt: &Attempt<'_>,
        _request: &mut Request<'_>,
        _streams: Streams<'_>,
    ) -> Result<Counted<Ingress>, ExecError> {
        // This endpoint overcounts by 154 tokens compared with generation usage.
        Err(crate::pipeline::local_count_refused())
    }

    async fn compact(
        &self,
        _attempt: &Attempt<'_>,
        _request: &mut Request<'_>,
        _streams: Streams<'_>,
    ) -> Result<Upstream<Ingress>, ExecError> {
        // Meta has no native compact; [`MetaCapability`] refuses it at the fence.
        Err(encoding(codec::Error::Unsupported))
    }
}

fn response_ingress(
    owner: &mut ck_stream::Writer,
    identity: codec::event::Identity,
    doc: &Document,
    body: &[u8],
    client_stream: bool,
) -> Result<Ingress, ExecError> {
    let summary = compaction::summary_operation(doc).map_err(encoding)?;
    if summary.is_some() {
        compaction::check_summary_upload(body, BodyMode::Streaming)?;
    }
    let mut ingress = Ingress::generation(owner, identity, BodyMode::Streaming, LINE_LIMIT as u64, sent_tool(body))
        .map_err(encoding)?;
    ingress.classified_failures();
    if let Some(operation) = summary {
        ingress.with_summary(codec::summary::Summary::new(
            &gj::get(body, "model").str(),
            client_stream,
            operation,
        ));
    } else {
        ingress.done_sentinel();
    }
    Ok(ingress)
}

/// The upload request egress encodes for Meta, as one body.
fn encode(
    request: &codec::ValidatedRequest<'_>,
    stream: &mut ck_stream::Writer,
    upstream_stream: bool,
) -> Result<Vec<u8>, ExecError> {
    let egress = Egress {
        destination: DESTINATION,
        upstream_stream,
    };
    copy(&egress.encode(request, stream).map_err(encoding)?)
}

/// `prepareResponsesRequest` on the encoded upload, whose `stream` the egress already wrote:
/// true for generation, false for the body a count measures. The upload is the one body, edited
/// in place. The apply_patch bridge for the response comes with it.
fn shape(
    attempt: &Attempt<'_>,
    request: &Request<'_>,
    upload: Vec<u8>,
) -> Result<(Vec<u8>, apply_patch::State), ExecError> {
    let document = request.validated().view().document;
    let source = source(document).map_err(encoding)?;
    let mut body = crate::codex_upload::normalize(upload);
    gj::set_bool(&mut body, "store", false);
    if source != Format::OpenAIResponse || string_input(document).map_err(encoding)? {
        text_parts(&mut body);
    }
    if source == Format::OpenAI {
        opt_out_of_strict_schemas(&mut body);
    }
    let requested = gj::get(&body, "model").str().trim().to_owned();
    let rules = crate::payload::Rules::of(attempt.cfg);
    let base_model = parse_suffix(attempt.model).model_name;
    let caps = attempt.resolved_model.map(|r| ModelCaps::from(&r.info));
    let original = rules.baseline("", &body);
    let mut body = think(attempt.model, caps.as_ref(), body)?;
    meta::set_string_if_different(&mut body, "model", &base_model);
    for key in ["generate", "stream_options", "client_metadata"] {
        gj::delete(&mut body, key);
    }
    // The same declaration wins on both sides of the bridge. For Chat, consult the
    // native declarations so an ordinary function still beats a same-named custom tool.
    let client = &request.client;
    let bridge = apply_patch::State::new(source, client.original, &body);
    let mut body =
        apply_patch::normalize_executor_request(&body, (source == Format::OpenAI).then_some(client.original))
            .map_err(|e| ExecError::local(500, FailureScope::Request, e))?;
    crate::wire_codex_client::normalize_codex_instructions(&mut body);
    body = crate::openai_compat_payload::sanitize_reasoning_encrypted_content(body, false);
    omit_empty_reasoning(&mut body);
    meta::sanitize_web_search_tools(&mut body);
    // The payload rules are the last change to the body (868e137); for a Codex client they also
    // set its known tools' integer parameter types.
    let requested = match requested.as_str() {
        "" => attempt.model.trim(),
        requested => requested,
    };
    let body = crate::payload::apply(
        &rules,
        &crate::payload::Request {
            target_executor: "",
            model: &base_model,
            requested_model: requested,
            protocol: PROVIDER,
            from_protocol: source.as_str(),
            root: "",
            original: original.as_deref().unwrap_or_default(),
            request_path: client.route,
            headers: Some(client.headers),
        },
        body,
    )?;
    let body =
        crate::thinking::normalize_after_payload_rules(&rules, body, &base_model, "codex", PROVIDER, || caps.as_ref());
    Ok((body, bridge))
}

/// A stateless turn cannot use a reasoning item with no remaining reference or content.
fn omit_empty_reasoning(body: &mut Vec<u8>) {
    let mut input = gj::get(body, "input").array();
    let count = input.len();
    input.retain(|item| {
        item.get("type").str() != "reasoning"
            || item.get("id").exists()
            || item.get("encrypted_content").exists()
            || !item.get("summary").array().is_empty()
            || !item.get("content").array().is_empty()
    });
    if input.len() != count {
        let raw: Vec<_> = input.iter().map(|item| item.raw()).collect();
        gj::set_raw(body, "input", gj::join(&raw));
    }
}

/// A Chat tool without `strict` is not strict; a Responses tool without it is.
fn opt_out_of_strict_schemas(body: &mut Vec<u8>) {
    let updated = crate::payload::rewrite_elements(&gj::get(body, "tools"), |tool| {
        if tool.get("type").str() != "function" || tool.get("strict").exists() {
            return None;
        }
        let mut tool = tool.raw().to_vec();
        gj::set_bool(&mut tool, "strict", false);
        Some(tool)
    });
    if let Some(tools) = updated {
        gj::set_raw(body, "tools", tools);
    }
}

/// The model suffix's thinking on the upload, which is also the request it reads: the upload
/// comes back edited, or as it was in the same allocation.
fn think(model: &str, caps: Option<&ModelCaps>, upload: Vec<u8>) -> Result<Vec<u8>, ExecError> {
    let request = RequestThinking {
        payload: None,
        original: None,
        model,
        from: Format::Codex.as_str(),
        to: Format::Codex.as_str(),
        provider: PROVIDER,
        resolved: caps.map(Some),
        has_request_transformer: false,
        updates_changed: false,
    };
    apply_request_thinking(&request, upload).map_err(|e| ExecError::local(e.status(), FailureScope::Request, e.message))
}

/// Every message item's string content becomes one text part, `output_text` for the assistant and `input_text` otherwise. The body
/// grows once and its bytes move back to front; only the contents' offsets are collected.
fn text_parts(body: &mut Vec<u8>) {
    const CLOSE: &[u8] = b"}]";
    let open = |assistant: bool| -> &'static [u8] {
        if assistant {
            br#"[{"type":"output_text","text":"#
        } else {
            br#"[{"type":"input_text","text":"#
        }
    };
    let base = body.as_ptr().addr();
    let mut contents = Vec::new();
    gj::get(body, "input").each(|_, item| {
        if let Some((content, assistant)) = string_content(item.raw()) {
            let start = content.as_ptr().addr() - base;
            contents.push((start, start + content.len(), assistant));
        }
        true
    });
    let mut read = body.len();
    let grown: usize = contents.iter().map(|&(.., a)| open(a).len() + CLOSE.len()).sum();
    body.resize(read + grown, 0);
    let mut write = body.len();
    for &(start, end, assistant) in contents.iter().rev() {
        write -= read - end;
        body.copy_within(end..read, write);
        for piece in [Err(CLOSE), Ok(start..end), Err(open(assistant))] {
            match piece {
                Ok(text) => {
                    write -= text.len();
                    body.copy_within(text, write);
                }
                Err(literal) => {
                    write -= literal.len();
                    body[write..write + literal.len()].copy_from_slice(literal);
                }
            }
        }
        read = start;
    }
    debug_assert_eq!(read, write);
}

/// The string content of message item `item`, untyped or of type `message`, and whether the
/// assistant sent it; read in place.
fn string_content(item: &[u8]) -> Option<(&[u8], bool)> {
    let (mut kind, mut role, mut content) = (None, None, None);
    gj::object_members(item, |key, escaped, value| {
        let key: std::borrow::Cow<'_, [u8]> = if escaped { gj::unescape(key).into() } else { key.into() };
        // The first of duplicate members wins, as `gj::get` reads them.
        let slot = match &*key {
            b"type" => &mut kind,
            b"role" => &mut role,
            b"content" => &mut content,
            _ => return true,
        };
        slot.get_or_insert(value);
        true
    });
    let message = kind.is_none_or(|k| k == b"null" || text_is_raw(k, b"message") || text_is_raw(k, b""));
    let content = content.filter(|c| c.first() == Some(&b'"'))?;
    message.then(|| (content, role.is_some_and(|r| text_is_raw(r, b"assistant"))))
}

/// Whether the raw JSON value `raw` is the string `want`.
fn text_is_raw(raw: &[u8], want: &[u8]) -> bool {
    let Some(inner) = raw.strip_prefix(b"\"").and_then(|r| r.strip_suffix(b"\"")) else {
        return false;
    };
    if inner.contains(&b'\\') {
        gj::unescape(inner) == want
    } else {
        inner == want
    }
}

/// Whether a Responses client sent `input` as a string: Responses ingress marks the content
/// that string became with an `/input` original bound to it.
fn string_input(doc: &Document) -> codec::Result<bool> {
    let Some(x) = doc.member(doc.root(), "x_ck")? else {
        return Ok(false);
    };
    let Some(original) = doc.member(x, "original")? else {
        return Ok(false);
    };
    for entry in doc.children(original)? {
        if let Some((target, _)) = doc.origin(entry)?
            && let (Some(protocol), Some(pointer)) = (doc.member(entry, "protocol")?, doc.member(entry, "pointer")?)
            && doc.string_is(protocol, "responses")?
            && doc.string_is(pointer, "/input")?
            && let Some(name) = doc.node(target)?.name
            && doc.name_is(name, "content")?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `body` captured as it arrives, through Meta's event rules, with the failure that ends it
/// captured too.
fn observed(body: Body, usage: &UsageSink, rules: Events) -> Body {
    let capture = usage.capture().clone();
    let logs = capture.logs_responses();
    let raw = Box::pin(futures_util::StreamExt::inspect(body, {
        let capture = capture.clone();
        move |chunk| {
            if let Ok(chunk) = chunk
                && logs
                && !chunk.is_empty()
            {
                capture_chunk(&capture, chunk);
            }
        }
    }));
    Box::pin(futures_util::StreamExt::inspect(
        events::body(raw, rules),
        move |item| {
            if let Err(error) = item {
                capture_error(&capture, error);
            }
        },
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_function_tool_of_a_long_list_opts_out_of_strict_schemas() {
        let body = |tool: &str| {
            let kept = r#"{"type":"function","strict":true}, {"type":"web_search"}"#;
            format!(r#"{{"tools":[{}, {kept}]}}"#, vec![tool; 100_000].join(", "))
        };
        let mut out = body(r#"{"type":"function","name":"f"}"#).into_bytes();
        super::opt_out_of_strict_schemas(&mut out);
        assert!(out == body(r#"{"type":"function","name":"f","strict":false}"#).into_bytes());
    }
}
