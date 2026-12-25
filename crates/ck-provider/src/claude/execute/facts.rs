//! What is read from, and encoded from, the request document.

use super::*;

/// What the pipeline reads from the fenced document besides the encoded body.
pub(super) struct Facts {
    requested_model: String,
    pub(super) client_format: Format,
}

impl Facts {
    pub(super) fn of(doc: &Document) -> codec::Result<Self> {
        let root = doc.root();
        let mut requested_model = String::new();
        let mut chars = doc.chars(doc.required(root, "model")?)?;
        while let Some(c) = chars.next_scalar()? {
            requested_model.push(c);
        }
        let protocol = doc.required(doc.required(root, "x_ck")?, "original_protocol")?;
        let mut client_format = None;
        for (name, format) in [
            ("chat", Format::OpenAI),
            ("responses", Format::OpenAIResponse),
            ("anthropic", Format::Claude),
            ("gemini", Format::Gemini),
        ] {
            if doc.string_is(protocol, name)? {
                client_format = Some(format);
            }
        }
        Ok(Self {
            requested_model,
            client_format: client_format.ok_or(codec::Error::Schema)?,
        })
    }

    /// The request input the preparation reads: `body` stands for both the client body and the
    /// translated one. It holds only client facts, so the caller may release the document first.
    pub(super) fn client_input<'a>(
        &'a self,
        client: &'a Client<'_>,
        attempt: &'a Attempt<'_>,
        body: &'a [u8],
        stream: bool,
        compaction: bool,
    ) -> Input<'a> {
        Input {
            headers: client.headers,
            original_body: body,
            body,
            source_format: Format::Claude,
            client_format: self.client_format,
            transformed: false,
            model: attempt.model,
            requested_model: &self.requested_model,
            request_path: client.route,
            principal: &client.caller.principal,
            session: client.session,
            derived_session: client.derived_session,
            execution_session: client.execution_session,
            stream,
            compaction,
        }
    }
}

/// Whether the upstream streams: as the client's `stream` member says. A Gemini client
/// states it only in its route, which the request handle does not carry, so it streams.
pub(super) fn streaming(doc: &Document, client: Format) -> codec::Result<bool> {
    match doc.member(doc.root(), "stream")? {
        Some(node) => Ok(matches!(doc.node(node)?.value, Value::Bool(true))),
        None => Ok(client == Format::Gemini),
    }
}

/// Encodes `request` into the request stream's scratch and copies it out as the upload with
/// its effort snapped; the pipeline edits the Messages body as text.
pub(super) fn encode(
    request: &ValidatedRequest<'_>,
    owner: &mut Writer,
    upstream_stream: bool,
    default_max_tokens: Option<u64>,
) -> Result<Vec<u8>, ExecError> {
    let egress = Egress {
        destination: request.destination(),
        upstream_stream,
        default_max_tokens,
    };
    Ok(snap_effort(
        &request.anthropic_budget,
        copy(&egress.encode(request, owner).map_err(encoding)?)?,
    ))
}

fn copy(lease: &ScratchLease) -> Result<Vec<u8>, ExecError> {
    let mut body = Vec::with_capacity(lease.len());
    while body.len() < lease.len() {
        let chunk = lease
            .chunk(body.len())
            .map_err(|e| encoding(codec::Error::Storage(e)))?;
        body.extend_from_slice(chunk);
    }
    Ok(body)
}

/// A codec failure after the fence: a storage failure by its kind, anything else a gateway defect.
pub(super) fn encoding(error: codec::Error) -> ExecError {
    match error {
        codec::Error::Storage(ck_stream::Error::StorageExhausted | ck_stream::Error::Io(_)) => {
            ExecError::local(503, FailureScope::Request, "stream.storage_exhausted")
        }
        codec::Error::Storage(ck_stream::Error::Gone) => ExecError::local(410, FailureScope::Request, "stream.gone"),
        error => ExecError::local(500, FailureScope::Request, format!("request encoding failed: {error}")),
    }
}
