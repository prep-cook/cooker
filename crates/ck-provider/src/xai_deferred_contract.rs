use super::jobs::Slot;
use super::*;
use crate::codec::chat::deferred::{Ingress, Phase};
use crate::codec::document::{Document, Value};
use futures_util::StreamExt;

pub(super) fn check(view: RequestView<'_>, media: Media) -> codec::Result<()> {
    let doc = view.document;
    match media {
        Media::ChatDeferredCreate => {
            if !matches!(
                doc.node(doc.required(doc.root(), "deferred")?)?.value,
                Value::Bool(true)
            ) {
                return Err(codec::Error::Schema);
            }
        }
        Media::ChatDeferredRetrieve => crate::boundary::string(doc, doc.required(doc.root(), "request_id")?)?,
        _ => return Err(codec::Error::Unsupported),
    }
    Ok(())
}

/// A refusal of this request alone.
fn refusal(status: u16, message: &str) -> ExecError {
    ExecError::local(status, FailureScope::Request, message)
}

impl XaiExecutor {
    pub(super) async fn serve_deferred_chat(
        &self,
        call: &MediaCall<'_>,
        streams: Streams<'_>,
        media: Media,
    ) -> Result<Upstream<XaiIngress>, ExecError> {
        let credential = call.attempt.credential;
        if !crate::xai::using_api(credential) {
            return Err(refusal(400, "Deferred Chat requires a native xAI API credential."));
        }
        let doc = call
            .request
            .validated()
            .for_destination(xai_exec::DESTINATION)
            .map_err(crate::exec::encoding)?
            .document;
        let client = &call.request.client;
        let (method, path, body, slot, poll) = if media == Media::ChatDeferredRetrieve {
            let (path, poll) = self.deferred_poll(call, doc)?;
            (wreq::Method::GET, path, None, None, Some(poll))
        } else {
            let (body, slot) = self.deferred_create(call, doc)?;
            (
                wreq::Method::POST,
                "/chat/completions".into(),
                Some(body),
                Some(slot),
                None,
            )
        };
        client.usage.usage_required();
        let upstream = self
            .media_send(call, method, &path, body, false)
            .await
            .map_err(|mut error| {
                // A sent create can have created a job even if it failed; no alternate target.
                error.scope = FailureScope::Request;
                error.headers = Box::default();
                error
            })?;
        deferred_answer(call.attempt, streams.response, upstream, slot, poll)
    }

    /// The request id a poll names, admitted only for the job this caller created with this
    /// credential and model; answers the poll's path.
    fn deferred_poll(&self, call: &MediaCall<'_>, doc: &Document) -> Result<(String, (String, Admission)), ExecError> {
        let credential = call.attempt.credential;
        let client = &call.request.client;
        let model = call.attempt.model;
        let id = doc
            .required(doc.root(), "request_id")
            .and_then(|node| media_exec::text(doc, node))
            .map_err(crate::exec::encoding)?;
        let id = id.trim().to_owned();
        let admission = self
            .jobs
            .admit_matching(client.caller, JobKind::Chat, &id, |binding| {
                binding.credential == credential.id && binding.model == model.trim()
            })
            .ok_or_else(|| unknown_job(JobKind::Chat, &id))?;
        let path = format!("/{}/{}", crate::DEFERRED_CHAT_POLL, path_escape(&id));
        Ok((path, (id, admission)))
    }

    /// The create's body with the payload rules, and its place in the job table.
    fn deferred_create(&self, call: &MediaCall<'_>, doc: &Document) -> Result<(Vec<u8>, Slot), ExecError> {
        let credential = call.attempt.credential;
        let client = &call.request.client;
        let model = call.attempt.model;
        let upstream_model = parse_suffix(model).model_name;
        let requested = media_exec::requested_model(doc).map_err(crate::exec::encoding)?;
        let mut body = client.original.to_vec();
        gj::set_str(&mut body, "model", &upstream_model);
        let body = crate::payload::apply(
            &crate::payload::Rules::of(call.cfg),
            &crate::payload::Request {
                target_executor: PROVIDER,
                model: &upstream_model,
                requested_model: if requested.is_empty() { model.trim() } else { &requested },
                protocol: "openai",
                from_protocol: "openai",
                root: "",
                original: client.original,
                request_path: client.route,
                headers: Some(client.headers),
            },
            body,
        )?;
        if gj::get(&body, "deferred").kind != gj::Kind::True || gj::get(&body, "stream").bool() {
            return Err(refusal(
                400,
                "Deferred Chat cannot be streamed and must keep deferred:true; poll the returned request_id.",
            ));
        }
        let binding = JobBinding {
            credential: credential.id.clone(),
            model: model.trim().to_owned(),
            openai: false,
        };
        let slot = self
            .jobs
            .reserve(client.caller, JobKind::Chat, binding)
            .ok_or_else(|| jobs_full(JobKind::Chat))?;
        client.usage.request_for(PROVIDER, &body);
        Ok((body, slot))
    }
}

/// The deferred Chat ingress over xAI's answer: created, still pending or completed.
fn deferred_answer(
    attempt: &Attempt<'_>,
    response: &mut ck_stream::Writer,
    upstream: wire::Upstream,
    slot: Option<Slot>,
    poll: Option<(String, Admission)>,
) -> Result<Upstream<XaiIngress>, ExecError> {
    let (phase, admission) = match poll {
        None => (Phase::Created, None),
        Some((id, admission)) if upstream.status == 202 => (Phase::Pending(id), Some(admission)),
        Some((id, admission)) => (Phase::Completed(id), Some(admission)),
    };
    let status = if matches!(phase, Phase::Pending(_)) { 202 } else { 200 };
    let ingress = Ingress::new(
        response,
        attempt.identity,
        phase,
        Box::new(JobLedger { slot, admission }),
        crate::xai::MAX_LINE as u64,
    )
    .map_err(crate::exec::encoding)?;
    let body = upstream
        .body
        .map(|chunk| {
            chunk.map_err(|mut error| {
                error.scope = FailureScope::Request;
                error
            })
        })
        .boxed();
    Ok(Upstream {
        status,
        headers: upstream.headers,
        body,
        ingress: XaiIngress::DeferredChat(Box::new(ingress)),
    })
}
