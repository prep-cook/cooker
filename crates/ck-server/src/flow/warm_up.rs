//! The local answer to a warm-up (`generate: false`) that no upstream socket takes.
//!
//! Over HTTP an upstream has nothing to prepare and would write and bill an answer. So nothing is
//! sent: the client gets an empty completed response, and its next turn continues the request by
//! that response's ID.

use ck_provider::codec::responses::request::native;
use ck_provider::codec::responses::response::Ingress;
use ck_provider::codec::{BodyMode, ResponseIngress as _};

use super::*;

/// Whether the client asks for a warm-up. Ingress keeps `generate`, which has no canonical form,
/// among the request's original members.
pub(crate) fn asked(request: &OwnedRequest) -> codec::Result<bool> {
    let doc = &request.document;
    let Some(generate) = native(doc, doc.root(), "generate")? else {
        return Ok(false);
    };
    Ok(request.operation == Operation::Generate && matches!(doc.node(generate)?.value, Node::Bool(false)))
}

impl Run<'_> {
    pub(super) fn warms_up(&self) -> bool {
        self.turn.is_some_and(|turn| turn.warm_up)
    }

    /// Answers the warm-up and publishes it as the turn's history.
    pub(super) fn warm_up(&mut self) -> Response {
        self.warm_up_answer().unwrap_or_else(|error| {
            let failure = Failure::Exec(codec_stop(error));
            self.call.protocol.admission_failure(&failure)
        })
    }

    fn warm_up_answer(&mut self) -> codec::Result<Response> {
        let turn = self.turn.ok_or(codec::Error::Schema)?;
        let store = &*self.rt.streams;
        let owned = match self.owned.take() {
            Some(owned) => owned,
            None => rebuild(store, self.upload, Operation::Generate)?,
        };
        let mut response = store.create_dependent(&self.upload.0)?;
        // Discards the response stream if a step below fails.
        let streams = Arc::new(Streams {
            response: response.allocator(),
            upload: self.upload.clone(),
        });
        let identity = Identity {
            request_id: self.request_id,
            stream_id: local_id(),
            attempt: 0,
            direction: Direction::Response,
        };
        let events = answer(&self.call.model);
        let mut ingress = Ingress::new(
            &mut response,
            identity,
            Operation::Generate,
            BodyMode::Streaming,
            events.len() as u64,
        )?;
        ingress.advance(&mut response, &events)?;
        ingress.finish(&mut response)?;
        response.finish(Terminal::Done);
        let mut handle = streams.response.allocator();
        let view = owned.view();
        let egress = response_egress(&mut handle, turn, Operation::Generate, view, self.call.stream, None)?;
        let reader = store.egress_reader(handle.id(), 0)?;
        // An empty response has nothing that belongs to an account.
        let producer = provenance::Producer {
            provider: "",
            credential: "",
        };
        if let Some(publication) = self.publication(&streams, producer, None) {
            publication.reserve();
            publication.ended(true, None);
        }
        let delivery = Delivery {
            observation: None,
            uncommitted: None,
            handle,
            egress,
            reader,
            ended: None,
            native: None,
            gate: None,
            publication: None,
            router_precommit: false,
            units: None,
            streams,
        };
        Ok(delivery.respond(Vec::new(), resume::Framing::Sse))
    }
}

/// The upstream events of an empty response of `model` that used nothing.
fn answer(model: &str) -> Vec<u8> {
    let created_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let event = |kind: &str, status: &str, usage: serde_json::Value| {
        let response = serde_json::json!({
            "id": "resp_warm_up", "object": "response", "created_at": created_at, "model": model,
            "status": status, "output": [], "usage": usage,
        });
        let event = serde_json::json!({"type": kind, "response": response});
        format!("event: {kind}\ndata: {event}\n\n")
    };
    let usage = serde_json::json!({
        "input_tokens": 0, "input_tokens_details": {"cached_tokens": 0},
        "output_tokens": 0, "output_tokens_details": {"reasoning_tokens": 0},
        "total_tokens": 0,
    });
    let mut events = event("response.created", "in_progress", serde_json::Value::Null);
    events += &event("response.completed", "completed", usage);
    events.into_bytes()
}
