//! Streaming generation and its grounding addresses.

use super::*;

impl AntigravityExecutor {
    /// `ExecuteStream`: the stream endpoint's lines through the translator.
    pub(super) async fn stream(
        &self,
        credential: &Credential,
        mut req: ExecRequest,
        cfg: &Config,
        model: &str,
        reported_usage: bool,
    ) -> Result<ExecResponse, ExecError> {
        let prepared = self.prepare_request(credential, &mut req, cfg, model, true)?;
        let accumulator = replay::Accumulator::new(&prepared.replay, &prepared.body);
        let upstream = self
            .send(
                credential,
                &req,
                cfg,
                model,
                prepared.body,
                &prepared.rule_original,
                true,
            )
            .await?;
        let (status, headers) = (upstream.status, upstream.headers.clone());
        if !(200..300).contains(&status) {
            let data = gemini::read_captured(req.capture(), upstream, proxy::MAX_ERROR_BODY).await?;
            self.observe_rejection(credential, cfg, model, status, &data);
            replay::clear_on_invalid_signature(&prepared.replay, status, &data);
            return Err(upstream_error(status, data));
        }
        let mut lines = gemini::captured_lines(proxy::lines(upstream.body, gemini::MAX_LINE), req.capture().clone());
        let mut commit = None;
        if let Some(accumulator) = accumulator {
            let (observed, on_end) = replay::observe_stream(lines, accumulator);
            lines = observed;
            commit = Some(on_end);
        }
        // Usage filtering and split-payload joining come before grounding resolution, as
        // in Go, which resolves each joined payload.
        lines = gemini::antigravity_payloads(lines);
        if ag::resolves_grounding_urls(req.source_format, &req.body, &prepared.translated) {
            let resolver = Grounding {
                client: self.plain.get(&Proxy::effective(credential, cfg)),
            };
            lines = lines
                .then(move |item| {
                    let resolver = resolver.clone();
                    async move { Ok(Bytes::from(resolver.line(item?).await)) }
                })
                .boxed();
        }
        // The Claude input-token estimate reads the cleaned original request. Each
        // payload is one translator call, newlines included: Go v8.0.27 joins a payload
        // split over lines before translating it.
        let options = crate::xlate::stream::StreamOptions {
            whole_events: true,
            reported_usage,
            ..Default::default()
        };
        let mut output = Output::with_options(&req, Format::Antigravity, &prepared.translated, options)
            .with_claude_original(req.body.clone())
            .fail_on_client_drop(gemini::DropRule::Antigravity { delivered: false });
        if let Some(commit) = commit {
            output = output.with_replay(commit);
        }
        let body = gemini::gemini_lines(lines, output, Format::Antigravity);
        Ok(ExecResponse {
            status: 200,
            headers,
            body: ResponseBody::Stream(body),
        })
    }

    /// `resolveWebSearchGroundingURLs` on a whole answer.
    pub(super) async fn resolve_grounding(
        &self,
        credential: &Credential,
        cfg: &Config,
        from: Format,
        req: &ExecRequest,
        translated: &[u8],
        body: Vec<u8>,
    ) -> Vec<u8> {
        if !ag::resolves_grounding_urls(from, &req.body, translated) {
            return body;
        }
        let resolver = Grounding {
            client: self.plain.get(&Proxy::effective(credential, cfg)),
        };
        resolver.payload(body).await
    }
}

/// `helps.ResolveAntigravityGroundingURLs`: Vertex Search redirect URIs in grounding
/// chunks replaced by their targets, one HEAD request per distinct URI of a payload.
#[derive(Clone)]
struct Grounding {
    pub(super) client: wreq::Client,
}

impl Grounding {
    /// `resolveAntigravityGroundingURL`: the `Location` of a 3xx answer when it is an
    /// absolute `https` URL; the URI itself otherwise.
    async fn target(&self, raw: &str) -> String {
        if !ag::is_search_redirect(raw) {
            return raw.to_owned();
        }
        let Ok(answer) = proxy::request_once(&self.client, wreq::Method::HEAD, raw, GoHeaders::new(), None, None).await
        else {
            return raw.to_owned();
        };
        if !(300..400).contains(&answer.status) {
            return raw.to_owned();
        }
        let location = answer
            .headers
            .get(http::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .unwrap_or_default();
        match url::Url::parse(location) {
            Ok(parsed) if parsed.scheme() == "https" && parsed.host_str().is_some_and(|h| !h.is_empty()) => {
                location.to_owned()
            }
            _ => raw.to_owned(),
        }
    }

    pub(super) async fn payload(&self, body: Vec<u8>) -> Vec<u8> {
        if body.is_empty() {
            return body;
        }
        let Some((base, uris)) = ag::grounding_uris(&body) else {
            return body;
        };
        let mut out = body;
        let mut resolved: HashMap<String, String> = HashMap::new();
        for (i, uri) in uris.iter().enumerate() {
            if uri.is_empty() {
                continue;
            }
            let target = match resolved.get(uri) {
                Some(target) => target.clone(),
                None => {
                    let target = self.target(uri).await;
                    resolved.insert(uri.clone(), target.clone());
                    target
                }
            };
            if target != *uri {
                gj::set_str(&mut out, &format!("{base}.{i}.web.uri"), target);
            }
        }
        out
    }

    /// A stream line with its JSON payload resolved in place. Only `web.uri` values
    /// change, so filtering usage before or after resolution gives the same payload.
    pub(super) async fn line(&self, line: Bytes) -> Vec<u8> {
        let Some(payload) = sse::json_payload(&line) else {
            return line.to_vec();
        };
        let start = payload.as_ptr() as usize - line.as_ptr() as usize;
        let end = start + payload.len();
        let resolved = self.payload(payload.to_vec()).await;
        [&line[..start], &resolved, &line[end..]].concat()
    }
}
