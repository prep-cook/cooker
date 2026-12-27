//! What is read from, and encoded from, the request document.

use super::*;
use crate::exec::{copy, source};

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
        Ok(Self {
            requested_model,
            client_format: source(doc)?,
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
