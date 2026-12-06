//! Source: crates/ck-exec/src/xai_deferred.rs@546ca49d, `XaiExecutor::deferred_chat`.
use super::*;
use crate::codec::chat::deferred::{Ingress, Phase};
use crate::codec::document::Value;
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

impl XaiExecutor {
    pub(super) async fn serve_deferred_chat(
        &self,
        call: &MediaCall<'_>,
        streams: Streams<'_>,
        media: Media,
    ) -> Result<Upstream<XaiIngress>, ExecError> {
        fn refusal(status: u16, message: &str) -> ExecError {
            ExecError::local(status, FailureScope::Request, message)
        }
        let credential = call.attempt.credential;
        if !crate::xai::using_api(credential) {
            return Err(refusal(400, "Deferred Chat requires a native xAI API credential."));
        }
        let doc = call
            .request
            .validated()
            .for_destination(xai_exec::DESTINATION)
            .map_err(xai_exec::encoding)?
            .document;
        let client = &call.request.client;
        let model = call.attempt.model;
        let (method, path, body, slot, poll) = if media == Media::ChatDeferredRetrieve {
            let id = doc
                .required(doc.root(), "request_id")
                .and_then(|node| media_exec::text(doc, node))
                .map_err(xai_exec::encoding)?;
            let id = id.trim().to_owned();
            let admission = self
                .jobs
                .admit_matching(client.caller, JobKind::Chat, &id, |binding| {
                    binding.credential == credential.id && binding.model == model.trim()
                })
                .ok_or_else(|| unknown_job(JobKind::Chat, &id))?;
            let path = format!("/{}/{}", crate::DEFERRED_CHAT_POLL, path_escape(&id));
            (wreq::Method::GET, path, None, None, Some((id, admission)))
        } else {
            let upstream_model = parse_suffix(model).model_name;
            let requested = media_exec::requested_model(doc).map_err(xai_exec::encoding)?;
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
            );
            if gj::get(&body, "deferred").kind != gj::Kind::True || gj::get(&body, "stream").bool() {
                return Err(refusal(
                    400,
                    "Deferred Chat cannot be streamed and must keep deferred:true; poll the returned request_id.",
                ));
            }
            let binding = JobBinding {
                credential: credential.id.clone(),
                model: model.trim().to_owned(),
            };
            let slot = self
                .jobs
                .reserve(client.caller, JobKind::Chat, binding)
                .ok_or_else(|| jobs_full(JobKind::Chat))?;
            client.usage.request_for(PROVIDER, &body);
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
        let (phase, admission) = match poll {
            None => (Phase::Created, None),
            Some((id, admission)) if upstream.status == 202 => (Phase::Pending(id), Some(admission)),
            Some((id, admission)) => (Phase::Completed(id), Some(admission)),
        };
        let status = if matches!(phase, Phase::Pending(_)) { 202 } else { 200 };
        let ingress = Ingress::new(
            streams.response,
            call.attempt.identity,
            phase,
            Box::new(JobLedger { slot, admission }),
            crate::xai::MAX_LINE as u64,
        )
        .map_err(xai_exec::encoding)?;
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
}
