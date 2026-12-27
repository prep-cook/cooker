//! One media request: job binding, rules and headers.

use super::*;

/// The base URL of a media request: the chat base URL, or for speech the compact one
/// (`xaiSpeechRequestURL`), so an OAuth credential on the CLI chat proxy sends speech to the
/// official API.
pub(crate) fn media_base_url(credential: &crate::credential::Credential, speech: bool) -> String {
    if speech {
        compact_base_url(credential)
    } else {
        chat_base_url(credential)
    }
}

/// One media attempt's facts the upload rules and headers read.
pub(super) struct MediaCall<'r> {
    pub(super) attempt: &'r Attempt<'r>,
    pub(super) request: &'r Request<'r>,
    /// The attempt's config, as Go binds it for the credential (`cfg.ForAPIKey()`).
    pub(super) cfg: &'r Config,
}

impl MediaCall<'_> {
    /// Where a job this create makes is polled: the attempt's credential, and the model the
    /// client named, else the routed one.
    pub(super) fn binding(&self) -> JobBinding {
        JobBinding {
            credential: self.attempt.credential.id.clone(),
            model: media_exec::requested_model(self.request.validated().view().document)
                .ok()
                .filter(|model| !model.is_empty())
                .unwrap_or_else(|| self.attempt.model.trim().to_owned()),
            openai: false,
        }
    }

    pub(super) fn admit_job(&self, jobs: &VideoJobs, kind: JobKind, job: &str) -> Result<Admission, ExecError> {
        jobs.admit_matching(self.request.client.caller, kind, job, |binding| {
            binding.credential == self.attempt.credential.id && binding.model == self.attempt.model
        })
        .ok_or_else(|| unknown_job(kind, job))
    }

    /// An image or video upload naming the upstream model the route resolved, whether or not the
    /// client named one. Speech has no model member on xAI's wire.
    pub(super) fn with_model(&self, mut upload: Vec<u8>) -> Vec<u8> {
        let model = parse_suffix(self.attempt.model).model_name;
        if !model.trim().is_empty() {
            crate::openai_compat_payload::set_str_if_different(&mut upload, "model", upstream_model(model.trim()));
        }
        upload
    }

    /// The configured payload rules, the last change to the body (Go's media finalizer: protocol
    /// `openai`, the encoded upload as the baseline).
    pub(super) fn rules(&self, from: &str, upload: Vec<u8>) -> Result<Vec<u8>, ExecError> {
        let model = parse_suffix(self.attempt.model).model_name;
        let original = upload.clone();
        let requested = media_exec::requested_model(self.request.validated().view().document).unwrap_or_default();
        let requested = if requested.is_empty() {
            model.as_str()
        } else {
            requested.as_str()
        };
        crate::payload::apply(
            &crate::payload::Rules::of(self.cfg),
            &crate::payload::Request {
                target_executor: PROVIDER,
                model: &model,
                requested_model: requested,
                protocol: "openai",
                from_protocol: from,
                root: "",
                original: &original,
                request_path: self.request.client.route,
                headers: Some(self.request.client.headers),
            },
            upload,
        )
    }

    /// `applyXAIHeaders`; speech asks for any type, since TTS answers with raw audio. xAI documents
    /// no idempotency key for video creates (https://docs.x.ai/openapi.json: no header
    /// parameters), so none is sent: a replayed create must not hand back a job a previous
    /// process charged.
    pub(super) fn headers(&self, speech: bool) -> GoHeaders {
        let (token, _) = creds(self.attempt.credential);
        let client = &self.request.client;
        let mut headers = request_headers(
            self.attempt.credential,
            (&token, false, ""),
            (client.headers, client.session),
            false,
        );
        if speech {
            headers.set("Accept", "*/*");
        }
        headers
    }
}

/// The model xAI is sent for a routed one: the 1.5 preview alias selects credentials under its
/// own name, but xAI receives `grok-imagine-video-1.5` (Go `canonicalXAIVideosModel`).
fn upstream_model(model: &str) -> &str {
    if model.go_eq_fold("grok-imagine-video-1.5-preview") {
        "grok-imagine-video-1.5"
    } else {
        model
    }
}
