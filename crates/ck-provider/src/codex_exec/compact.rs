//! The native compact of a Codex source. An API key compacts at `/responses/compact`. ChatGPT
//! no longer serves that path to a sign-in, so there it is a `/responses` turn that ends with a
//! `compaction_trigger`; the client gets the same buffered answer.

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
        let ingress = ingress.map_err(encoding)?;
        let mut body = shaped.compact(upload, &view, &settings)?;
        if !view.api_key {
            body.text = trigger_compaction(body.text);
        }
        let usage = request.client.usage;
        let upstream = self
            .post_shaped(&view, &settings, &mut body, call, Operation::Compact, usage)
            .await
            .map_err(crate::codex::compact_error)?;
        let restored = if !view.api_key {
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

/// The compact upload goes through the generation endpoint on a sign-in, with one trigger last.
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
