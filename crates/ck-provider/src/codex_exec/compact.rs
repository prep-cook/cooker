//! API keys try `/responses/compact` first. Sign-ins and the API-key fallback send a
//! `compaction_trigger` to `/responses`. Both paths return a buffered answer.

use super::*;
use crate::codex_json::set_bool_if_different;
use crate::json as gj;

impl CodexExecutor {
    pub(super) async fn compact_request(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Upstream<CodexIngress>, ExecError> {
        let (view, settings) = response_view(attempt, request)?;
        let upload = Upload::park(encode(&request.validated(), streams.request, false, attempt.model)?);
        let shaped = Shape::new(attempt, request, &upload)?;
        let response = streams.response;
        let identity = attempt.identity;
        let limit = SCANNER_MAX_LINE as u64;
        let (call, ingress) = if view.api_key {
            (
                Call::Compact,
                Ingress::new(response, identity, Operation::Compact, BodyMode::Buffered, limit),
            )
        } else {
            (Call::NonStream, Ingress::compact_stream(response, identity, limit))
        };
        let mut ingress = ingress.map_err(encoding)?;
        let mut body = shaped.compact(upload, &view, &settings)?;
        let mut triggered = !view.api_key;
        if triggered {
            body.text = trigger_compaction(body.text);
        }
        // Sending takes the text; the second way needs it as the payload rules left it.
        let text = view.api_key.then(|| body.text.clone());
        let mut answer = self.post_shaped(&view, &settings, &mut body, call, request).await;
        // Relays have no such endpoint, and OpenAI's own fails for some models.
        if let Err(error) = &answer
            && error.upstream
            && matches!(error.status, 404 | 405 | 500 | 501)
            && let Some(text) = text
        {
            ingress = Ingress::compact_stream(response, identity, limit).map_err(encoding)?;
            triggered = true;
            body.text = trigger_compaction(text);
            answer = self
                .post_shaped(&view, &settings, &mut body, Call::NonStream, request)
                .await;
        }
        let upstream = answer.map_err(crate::codex::compact_error)?;
        let restored = if triggered {
            let backend = Backend::Codex {
                model_level_cooling: settings.model_level_cooling,
            };
            let mut rules = Events::new(response.allocator(), body.optimized, backend, None);
            // The ingress takes the item from its own event.
            rules.assemble_output = false;
            events::body(upstream.body, rules)
        } else {
            events::compaction(upstream.body, body.optimized)
        };
        Ok(Upstream {
            status: upstream.status,
            headers: upstream.headers,
            body: Box::pin(futures_util::TryStreamExt::map_err(
                restored,
                crate::codex::compact_error,
            )),
            ingress: CodexIngress::Responses(Box::new(ingress)),
        })
    }
}

impl<'r> Shape<'r> {
    /// The compact body rules apply regardless of the upstream path.
    pub(super) fn compact(
        &self,
        mut upload: Upload,
        view: &View<'_>,
        settings: &Settings,
    ) -> Result<Shaped<'r>, ExecError> {
        let baseline = baseline(&mut upload, settings);
        self.think(&mut upload, Format::OpenAIResponse)?;
        let inbound = self.inbound();
        let shaped = codex_shape::shape_body(&inbound, view, settings, Call::Compact, upload, baseline);
        self.finish(
            view,
            &inbound,
            settings,
            &shaped.finalize,
            shaped.body,
            (shaped.optimized, Scope::default()),
        )
    }
}

/// The generation endpoint needs one trigger after the conversation.
fn trigger_compaction(body: String) -> String {
    const TRIGGER: &[u8] = br#"{"type":"compaction_trigger"}"#;
    let mut body = set_bool_if_different(set_bool_if_different(body, "stream", true), "store", false).into_bytes();
    let input = gj::get(&body, "input").array();
    let mut trigger = TRIGGER;
    let mut items = Vec::new();
    for item in &input {
        if *item.get("type").bytes() == *b"compaction_trigger" {
            trigger = item.raw();
        } else {
            items.push(item.raw());
        }
    }
    items.push(trigger);
    let input = gj::join(&items);
    gj::set_raw(&mut body, "input", input);
    utf8(body)
}
