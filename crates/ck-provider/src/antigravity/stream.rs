//! Streaming generation and its grounding addresses.

use super::*;
use crate::exec::UsageSink;
use crate::usage_snapshot::CanonicalUsage;
use futures_util::stream;
use std::collections::HashSet;

const GROUNDING_BUDGET: Duration = Duration::from_secs(1);
const GROUNDING_CONCURRENCY: usize = 4;

impl AntigravityExecutor {
    /// `ExecuteStream`: the stream endpoint's lines through the translator.
    pub(super) async fn stream(
        &self,
        credential: &Credential,
        mut req: ExecRequest,
        cfg: &Config,
        model: &str,
    ) -> Result<ExecResponse, ExecError> {
        let prepared = self.prepare_request(credential, &mut req, cfg, model)?;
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
        let lines = gemini::antigravity_payloads(lines)
            .inspect(note_counts(req.usage.clone(), req.response_format))
            .boxed();
        let lines = if ag::resolves_grounding_urls(req.source_format, &req.body, &prepared.translated) {
            let resolver = Grounding::new(self.plain.get(&Proxy::effective(credential, cfg)));
            stream::unfold((lines, resolver), |(mut lines, mut resolver)| async move {
                let item = match lines.next().await? {
                    Ok(line) => Ok(resolver.line(line).await),
                    Err(error) => Err(error),
                };
                Some((item, (lines, resolver)))
            })
            .boxed()
        } else {
            lines
        };
        let mut output = Output::new(&req, &prepared.translated);
        if let Some(commit) = commit {
            output = output.with_replay(commit);
        }
        let body = gemini::gemini_lines(lines, output);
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
        Grounding::new(self.plain.get(&Proxy::effective(credential, cfg)))
            .payload(body)
            .await
    }
}

/// The counts an answer's events reported last, read for accounting: what is no whole number
/// from 0 up is a count not sent, which the translators read as a number, as Go does.
#[derive(Default)]
pub(super) struct Counts {
    prompt: Option<u64>,
    cached: Option<u64>,
    candidates: Option<u64>,
    thoughts: Option<u64>,
    tool_use: Option<u64>,
    total: Option<u64>,
}

impl Counts {
    /// Component counts carry over, but a total only holds until a count changes. The
    /// cached count is part of the prompt's and leaves the total.
    pub(super) fn merge(&mut self, usage: &gj::Res<'_>) {
        let mut total = None;
        let mut recounted = false;
        for (field, key) in [
            (&mut self.prompt, "promptTokenCount"),
            (&mut self.cached, "cachedContentTokenCount"),
            (&mut self.candidates, "candidatesTokenCount"),
            (&mut self.thoughts, "thoughtsTokenCount"),
            (&mut self.tool_use, "toolUsePromptTokenCount"),
            (&mut total, "totalTokenCount"),
        ] {
            let value = usage.get(key);
            let digits = match value.kind {
                gj::Kind::Number => &value.raw,
                gj::Kind::String => &value.s,
                _ => continue,
            };
            if let Some(count) = std::str::from_utf8(digits).ok().and_then(|d| d.parse().ok()) {
                recounted |= key != "cachedContentTokenCount" && *field != Some(count);
                *field = Some(count);
            }
        }
        if recounted {
            self.total = total;
        }
    }

    /// Input includes the cache and what tools put in. A total the upstream did not send is the sum of its counts.
    pub(super) fn canonical(&self) -> CanonicalUsage {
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
    let bare = matches!(client, Format::OpenAIResponse | Format::Gemini);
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
pub(super) fn reported_usage(payload: &[u8], bare: bool) -> Option<gj::Res<'_>> {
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

/// Resolve Vertex Search redirects without carrying their targets across answers.
struct Grounding {
    client: wreq::Client,
    resolved: HashMap<String, String>,
    remaining: Duration,
}

impl Grounding {
    fn new(client: wreq::Client) -> Self {
        Self {
            client,
            resolved: HashMap::new(),
            remaining: GROUNDING_BUDGET,
        }
    }

    /// Use only an absolute HTTPS Location, without following the redirect.
    async fn target(client: &wreq::Client, raw: &str) -> Option<String> {
        let answer = proxy::request_once(client, wreq::Method::HEAD, raw, GoHeaders::new(), None, None)
            .await
            .ok()?;
        if !(300..400).contains(&answer.status) {
            return None;
        }
        let location = answer.headers.get(http::header::LOCATION)?.to_str().ok()?.trim();
        let parsed = url::Url::parse(location).ok()?;
        (parsed.scheme() == "https" && parsed.host_str().is_some_and(|h| !h.is_empty())).then(|| location.to_owned())
    }

    async fn payload(&mut self, mut body: Vec<u8>) -> Vec<u8> {
        let Some((base, uris)) = ag::grounding_uris(&body) else {
            return body;
        };
        if !self.remaining.is_zero() {
            let mut seen = HashSet::new();
            let unresolved: Vec<_> = uris
                .iter()
                .filter(|uri| !self.resolved.contains_key(*uri) && ag::is_search_redirect(uri) && seen.insert(*uri))
                .cloned()
                .collect();
            if !unresolved.is_empty() {
                self.resolve(unresolved).await;
            }
        }
        for (i, uri) in uris.iter().enumerate() {
            if let Some(target) = self.resolved.get(uri)
                && target != uri
            {
                gj::set_str(&mut body, &format!("{base}.{i}.web.uri"), target);
            }
        }
        body
    }

    async fn resolve(&mut self, uris: Vec<String>) {
        let client = &self.client;
        let mut targets = stream::iter(uris)
            .map(|uri| async move {
                let target = Self::target(client, &uri).await;
                (uri, target)
            })
            .buffer_unordered(GROUNDING_CONCURRENCY);
        // Charge only resolution time, not time spent waiting for upstream answer lines.
        let start = tokio::time::Instant::now();
        let _ = tokio::time::timeout_at(start + self.remaining, async {
            while let Some((uri, target)) = targets.next().await {
                if let Some(target) = target {
                    self.resolved.insert(uri, target);
                }
            }
        })
        .await;
        self.remaining = self.remaining.saturating_sub(start.elapsed());
    }

    /// Replace only the JSON payload so the caller's SSE framing stays intact.
    async fn line(&mut self, line: Bytes) -> Bytes {
        let Some(payload) = sse::json_payload(&line) else {
            return line;
        };
        let start = payload.as_ptr() as usize - line.as_ptr() as usize;
        let end = start + payload.len();
        let resolved = self.payload(payload.to_vec()).await;
        Bytes::from([&line[..start], &resolved, &line[end..]].concat())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn grounding_keeps_fast_targets_when_slow_lookups_exhaust_the_answer_budget() {
        let path = "/grounding-api-redirect/";
        let host = "vertexaisearch.cloud.google.com";
        let target = "https://example.com/result";
        let (ca, addr, seen) = crate::antigravity::tests::redirect_host(HashMap::from([(
            format!("{path}fast"),
            (302, target.to_owned()),
        )]))
        .await;
        let clients = GoClients::new(Hooks {
            trust: Some(wreq::tls::trust::CertStore::from_pem_certs([ca.as_slice()]).unwrap()),
            resolve: vec![(host.to_owned(), addr)],
        });
        let mut resolver = Grounding::new(clients.get(&Proxy::Direct));
        let uri = |id: &str| format!("https://{host}{path}{id}");
        let payload = |uris: &[String]| {
            let chunks: Vec<_> = uris.iter().map(|uri| json!({"web": {"uri": uri}})).collect();
            json!({"response": {"candidates": [{"groundingMetadata": {"groundingChunks": chunks}}]}})
        };
        let line = |uris: &[String]| Bytes::from(format!("data: {}\r\n\r\n", payload(uris)));

        let mut expected = ["1", "fast", "2", "3", "4", "5", "fast"].map(uri);
        let input = line(&expected);
        expected[1] = target.to_owned();
        expected[6] = target.to_owned();
        let resolved = tokio::time::timeout(GROUNDING_BUDGET * 3, resolver.line(input))
            .await
            .expect("redirect lookups did not stop at the budget");
        assert_eq!(resolved, line(&expected));
        assert!(resolver.remaining.is_zero());
        assert_eq!(
            resolver.line(line(&[uri("fast"), uri("6")])).await,
            line(&[target.to_owned(), uri("6")])
        );

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 5);
        let seen: HashSet<_> = seen
            .iter()
            .map(|head| head.split_ascii_whitespace().nth(1).unwrap())
            .collect();
        let expected = ["1", "fast", "2", "3", "4"].map(|id| format!("{path}{id}"));
        assert_eq!(seen, expected.iter().map(String::as_str).collect());
    }
}
