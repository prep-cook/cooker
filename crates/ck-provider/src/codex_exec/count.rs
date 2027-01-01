//! The OpenAI API counts a projection of the generation request.

use std::borrow::Cow;

use super::*;
use crate::credential::Source;
use crate::model_probes::key_lists::Directory;

impl CodexExecutor {
    pub(super) async fn count_request(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Counted<CodexIngress>, ExecError> {
        let credential = attempt.credential;
        if !matches!(&credential.source, Source::Config { section, .. } if section == "codex-api-key")
            || !crate::registry::dynamic::is_api_key(credential)
        {
            return Err(crate::pipeline::local_count_refused());
        }
        let (mut view, settings) = response_view(attempt, request)?;
        if !(Directory::OpenAi { responses: true }).matches_base(view.base_url) {
            return Err(crate::pipeline::local_count_refused());
        }
        view.base_url = view.base_url.trim().trim_end_matches('/');
        let upload = Upload::park(encode(&request.validated(), streams.request, true, attempt.model)?);
        let call = Call::NonStream;
        let mut body = Shape::new(attempt, request, &upload)?.generate(upload, &view, &settings, call, &self.replay)?;
        body.text = project(&body.text);
        let ingress = Ingress::new(
            streams.response,
            attempt.identity,
            Operation::CountTokens,
            BodyMode::Buffered,
            SCANNER_MAX_LINE as u64,
        )
        .map_err(encoding)?;
        let upstream = self.post_shaped(&view, &settings, &mut body, call, request).await?;
        Ok(Counted::Upstream(Upstream {
            status: upstream.status,
            headers: upstream.headers,
            body: upstream.body,
            ingress: CodexIngress::Responses(Box::new(ingress)),
        }))
    }
}

fn project(body: &str) -> String {
    let mut projected = Vec::with_capacity(body.len());
    projected.push(b'{');
    crate::json::object_members(body.as_bytes(), |key, escaped, value| {
        let key: Cow<'_, [u8]> = if escaped {
            crate::json::unescape(key).into()
        } else {
            key.into()
        };
        if matches!(
            &*key,
            b"model"
                | b"input"
                | b"instructions"
                | b"tools"
                | b"tool_choice"
                | b"parallel_tool_calls"
                | b"reasoning"
                | b"text"
                | b"truncation"
        ) {
            if projected.len() > 1 {
                projected.push(b',');
            }
            projected.push(b'"');
            projected.extend_from_slice(&key);
            projected.extend_from_slice(b"\":");
            projected.extend_from_slice(value);
        }
        true
    });
    projected.push(b'}');
    utf8(projected)
}
