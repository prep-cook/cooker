//! Token counting.

use super::*;

impl ClaudeExecutor {
    /// Counts at the same endpoint that serves Messages.
    pub(crate) async fn count(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
        delegation: Delegation,
    ) -> Result<Counted<ClaudeIngress>, ExecError> {
        let mut ctx = context(self, attempt, request, delegation);
        let facts = Facts::of(request.validated().view().document).map_err(encoding)?;
        if !delegation.count_upstream && ctx.api_key.trim().is_empty() {
            return Err(crate::pipeline::local_count_refused());
        }
        let compaction = crate::codec::anthropic::compaction::requested(request.validated().view()).unwrap_or(false);
        let replaying = replaying(&ctx, facts.client_format, compaction);
        let (encoded, translated);
        let (original, body): (&[u8], &[u8]) = match shaped(
            &mut ctx,
            request,
            facts.client_format,
            true,
            replaying || delegation.count_upstream,
        ) {
            Some(original) => {
                translated = codex_tools(original, request.client.headers);
                (original, &translated)
            }
            None => {
                encoded = encode(&request.validated(), streams.request, false, None)?;
                (&encoded, &encoded)
            }
        };
        // As for a generation: the count reads only the encoded or client body from here on.
        request.validated.release();
        let input = facts.client_input(&request.client, attempt, original, false, compaction);
        let prepared = ctx.prepare_count(&input, body, body).await?;
        self.count_upstream(&ctx, attempt, request, streams, prepared)
            .await
            .map_err(|error| {
                if !ctx.first_party
                    && !delegation.count_upstream
                    && error.upstream
                    && matches!(error.status, 404 | 405 | 501)
                {
                    crate::pipeline::local_count_refused()
                } else {
                    error
                }
            })
    }

    async fn count_upstream(
        &self,
        ctx: &Ctx<'_>,
        attempt: &Attempt<'_>,
        request: &Request<'_>,
        streams: Streams<'_>,
        mut prepared: Prepared,
    ) -> Result<Counted<ClaudeIngress>, ExecError> {
        let limit = stream::MAX_LINE as u64;
        let ingress = Ingress::new(
            streams.response,
            attempt.identity,
            Operation::CountTokens,
            BodyMode::Buffered,
            limit,
        )
        .map_err(encoding)?;
        let capture = request.client.usage.capture();
        let raw = self
            .send(ctx, &mut prepared, "/v1/messages/count_tokens", None, capture, None)
            .await?;
        Ok(Counted::Upstream(Upstream {
            status: raw.status,
            headers: raw.headers,
            body: recorded(body_of(raw.body), capture.clone()),
            ingress: ClaudeIngress {
                inner: ingress,
                pending: None,
                replay: None,
            },
        }))
    }
}
