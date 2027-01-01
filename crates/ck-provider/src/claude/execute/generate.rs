//! The steps of one generation: the body to upload, the replay restored into it, the send
//! and the response ingress.

use super::*;

/// The body the pipeline reads, and the one to send when that differs.
type Upload<'r> = (Cow<'r, [u8]>, Option<Cow<'r, [u8]>>);

/// The client's Messages body (`shape`, from [`shaped`]) or the encoded one, and the body to
/// send when that differs from it ([`codex_tools`]).
pub(super) fn upload<'r>(
    shape: Option<&'r [u8]>,
    attempt: &Attempt<'_>,
    request: &Request<'r>,
    owner: &mut Writer,
    stream: bool,
) -> Result<Upload<'r>, ExecError> {
    if let Some(original) = shape {
        let translated = codex_tools(original, request.client.headers);
        return Ok((Cow::Borrowed(original), Some(translated)));
    }
    // A limit only a payload default rule sets is left to the rules, which see this body.
    let default_max_tokens = known_max_tokens(attempt.cfg, attempt.model);
    let encoded = encode(&request.validated(), owner, stream, default_max_tokens)?;
    Ok((Cow::Owned(encoded), None))
}

/// The client body with cached turns restored, when there are any, and the scope that
/// records this turn's.
type Restored = (
    Option<bytes::Bytes>,
    Option<replay::Scope>,
    Option<crate::kimi_replay::Scope>,
);

/// The response ingress; a delegated Kimi response names the attempt's model.
pub(super) fn response_ingress(
    attempt: &Attempt<'_>,
    owner: &mut Writer,
    operation: Operation,
    prepared: &Prepared,
    kimi: bool,
    summary: Option<codec::summary::Summary>,
) -> Result<Ingress, ExecError> {
    let mode = if prepared.stream {
        BodyMode::Streaming
    } else {
        BodyMode::Buffered
    };
    let limit = stream::MAX_LINE as u64;
    let mut ingress = Ingress::new(owner, attempt.identity, operation, mode, limit).map_err(encoding)?;
    if kimi && !attempt.model.trim().is_empty() {
        ingress.set_model(attempt.model.to_owned());
    }
    if let Some(summary) = summary {
        summary_request::check_summary_upload(prepared.body.as_bytes(), BodyMode::Buffered)?;
        ingress = ingress.with_summary(summary);
    }
    Ok(ingress)
}

/// What records the response for the replay that served the request.
pub(super) fn replaying_of(
    scope: Option<replay::Scope>,
    kimi_scope: Option<crate::kimi_replay::Scope>,
    streamed: bool,
) -> Option<Replaying> {
    match (scope, kimi_scope) {
        (Some(scope), _) => Some(ReplayScope::Claude(scope)),
        (None, Some(scope)) => Some(ReplayScope::Kimi(scope)),
        (None, None) => None,
    }
    .map(|scope| Replaying::new(scope, streamed, stream::MAX_LINE))
}

impl ClaudeExecutor {
    /// Restores cached turns into the client's body, which is then translated; the payload
    /// rules' baseline stays the unrestored translation. `kimi` serves a
    /// delegated Kimi request, else Claude's replay does when `replaying`.
    pub(super) fn restore(
        &self,
        ctx: &Ctx<'_>,
        attempt: &Attempt<'_>,
        client: &Client<'_>,
        input: &Input<'_>,
        kimi: Option<&Arc<crate::kimi_replay::ReplayCache>>,
        replaying: bool,
    ) -> Restored {
        if let Some(cache) = kimi {
            let (scope, rebuilt) = crate::kimi_replay::prepare_contract(
                cache,
                attempt.credential,
                attempt.model,
                client,
                input.original_body,
            );
            return (rebuilt, None, Some(scope));
        }
        if replaying && let Some((scope, rebuilt)) = replay::prepare(&self.replay, &gate(ctx), input) {
            return (rebuilt, Some(scope), None);
        }
        (None, None, None)
    }

    /// Sends the prepared request, reports the attempt that reached the wire and clears the
    /// replay a rejection invalidates.
    pub(super) async fn send_prepared(
        &self,
        ctx: &Ctx<'_>,
        prepared: &mut Prepared,
        input: &Input<'_>,
        usage: &UsageSink,
        scope: Option<&replay::Scope>,
        kimi_scope: Option<&crate::kimi_replay::Scope>,
    ) -> Result<RawResponse, ExecError> {
        report(usage, ctx, input, prepared);
        let capture = usage.capture();
        let sent = self
            .send(ctx, prepared, "/v1/messages", Some(usage), capture, scope)
            .await;
        if prepared.recovered {
            // The final attempt, not the rejected first body, owns final-wire usage.
            report(usage, ctx, input, prepared);
        }
        if prepared.recovered
            && let Some(scope) = kimi_scope.filter(|scope| scope.applied)
        {
            scope.clear();
        }
        sent.inspect_err(|error| {
            // shouldClearKimiThinkingReplayAfterError: an upstream rejection of applied replay.
            if let Some(scope) = scope.filter(|scope| scope.applied)
                && replay::upstream_rejects(error)
            {
                scope.clear();
            }
            if let Some(scope) = kimi_scope.filter(|scope| scope.applied)
                && crate::kimi_replay::clears_after(error)
            {
                scope.clear();
            }
        })
    }
}
