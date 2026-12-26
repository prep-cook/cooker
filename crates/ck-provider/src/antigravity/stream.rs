//! Streaming generation and its grounding addresses.

use super::*;
use crate::exec::UsageSink;
use crate::usage_snapshot::CanonicalUsage;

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
            let error = upstream_error(status, &headers, data);
            self.observe_rejection(credential, cfg, model, &error);
            replay::clear_on_invalid_signature(&prepared.replay, status, &error.body);
            return Err(error);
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
        let lines = gemini::antigravity_payloads(lines).inspect(note_counts(req.usage.clone(), req.response_format));
        let lines = if ag::resolves_grounding_urls(req.source_format, &req.body, &prepared.translated) {
            let resolver = Grounding {
                client: self.plain.get(&Proxy::effective(credential, cfg)),
            };
            lines
                .then(move |item| {
                    let resolver = resolver.clone();
                    async move { Ok(Bytes::from(resolver.line(item?).await)) }
                })
                .boxed()
        } else {
            lines.boxed()
        };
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

/// The counts an answer's events reported last, read for accounting: what is no whole number
/// from 0 up is a count not sent, which the translators read as a number, as Go does.
#[derive(Default)]
struct Counts {
    prompt: Option<u64>,
    cached: Option<u64>,
    candidates: Option<u64>,
    thoughts: Option<u64>,
    tool_use: Option<u64>,
    total: Option<u64>,
}

impl Counts {
    /// Takes each count `usage` sends; one it does not send keeps its last value.
    fn merge(&mut self, usage: &gj::Res<'_>) {
        for (field, key) in [
            (&mut self.prompt, "promptTokenCount"),
            (&mut self.cached, "cachedContentTokenCount"),
            (&mut self.candidates, "candidatesTokenCount"),
            (&mut self.thoughts, "thoughtsTokenCount"),
            (&mut self.tool_use, "toolUsePromptTokenCount"),
            (&mut self.total, "totalTokenCount"),
        ] {
            let value = usage.get(key);
            let digits = match value.kind {
                gj::Kind::Number => &value.raw,
                gj::Kind::String => &value.s,
                _ => continue,
            };
            if let Some(count) = std::str::from_utf8(digits).ok().and_then(|d| d.parse().ok()) {
                *field = Some(count);
            }
        }
    }

    /// Input includes the cache and what tools put in. A total the upstream did not send is the sum of its counts.
    fn canonical(&self) -> CanonicalUsage {
        let sum = |counts: &[Option<u64>]| counts.iter().copied().flatten().reduce(u64::saturating_add);
        CanonicalUsage {
            input_tokens: sum(&[self.prompt, self.tool_use]),
            output_tokens: sum(&[self.candidates, self.thoughts]),
            total_tokens: self
                .total
                .or_else(|| sum(&[self.prompt, self.candidates, self.thoughts, self.tool_use])),
            cache_read_tokens: self.cached,
            reasoning_tokens: self.thoughts,
            ..CanonicalUsage::default()
        }
    }
}

/// Notes on `usage` the counts of each payload line, merged with those of the lines before.
/// `client` names the translator that reads the lines after.
pub(super) fn note_counts(usage: UsageSink, client: Format) -> impl FnMut(&Result<Bytes, ExecError>) + Send + 'static {
    // The translators of the other clients pass over an event that has no `response`.
    let bare = matches!(client, Format::OpenAIResponse | Format::Gemini | Format::Interactions);
    let mut counts = Counts::default();
    move |item: &Result<Bytes, ExecError>| {
        if let Ok(line) = item
            && let Some(payload) = sse::json_payload(line)
            && let Some(reported) = reported_usage(payload, bare)
        {
            counts.merge(&reported);
            usage.note_reported(counts.canonical());
        }
    }
}

/// The usage object of an event's `response`, or of the event itself if it has none and `bare`
/// events count. The payload filter renames `usageMetadata` before the answer's end; the pattern
/// finds both names.
fn reported_usage(payload: &[u8], bare: bool) -> Option<gj::Res<'_>> {
    let has = |path: &str| gj::get(payload, path).exists();
    let paths = if has("response.*sageMetadata") {
        ["response.usageMetadata", "response.cpaUsageMetadata"]
    } else if bare && has("*sageMetadata") && !has("response") {
        ["usageMetadata", "cpaUsageMetadata"]
    } else {
        return None;
    };
    paths
        .into_iter()
        .map(|path| gj::get(payload, path))
        .find(gj::Res::exists)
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
