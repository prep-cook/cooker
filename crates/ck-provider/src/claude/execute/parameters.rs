use super::*;
use crate::codec::{RequestFence, RequestView};

impl ClaudeExecutor {
    // The catalog has no compaction flag. Only releases before 4.6 need a summary instead.
    pub(crate) fn supports_compaction(model: &str) -> bool {
        version(crate::thinking::split_suffix(model).0.trim()).is_none_or(|v| v >= (4, 6))
    }

    pub(crate) fn refence<'a>(
        &self,
        attempt: &Attempt<'_>,
        view: RequestView<'a>,
        original: &[u8],
    ) -> codec::Result<ValidatedRequest<'a>> {
        let ctx = Ctx::new(
            self,
            attempt.credential,
            (attempt.model, attempt.resolved_model, None),
            attempt.cfg,
            Delegation::default(),
        );
        let mut policy = endpoint_capability(attempt, &ctx.base_url, &ctx.settings);
        let format = crate::exec::source(view.document)?;
        // Leave the sign-in, cloak and native-body paths to their existing policies.
        if !ctx.may_cloak() && !native_body(attempt, view, original, format, &ctx)? {
            apply(&mut policy, ctx.base_model.trim(), attempt.resolved_model);
        }
        RequestFence::default().end(view, &policy)
    }
}

fn native_body(
    attempt: &Attempt<'_>,
    view: RequestView<'_>,
    original: &[u8],
    format: Format,
    ctx: &Ctx<'_>,
) -> codec::Result<bool> {
    if format != Format::Claude {
        return Ok(false);
    }
    let count = view.operation == Operation::CountTokens;
    Ok(confirmed_client(attempt.headers, original, count, ctx)
        || (replay::eligible(&gate(ctx)) && !codec::anthropic::compaction::requested(view)?))
}

fn apply(policy: &mut AnthropicCapability, model: &str, resolved: Option<&crate::exec::ResolvedModel>) {
    let catalog = crate::registry::pinned();
    let known = catalog.lookup(model).filter(|info| info.kind == "claude").or_else(|| {
        // A family name can also name a dated release without its date suffix.
        catalog.channel("claude").iter().find(|info| {
            info.id
                .strip_prefix(model)
                .and_then(|suffix| suffix.strip_prefix('-'))
                .is_some_and(|date| date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()))
        })
    });
    let Some(known) = known else {
        policy.sampling = Some(Sampling::Unchanged);
        return;
    };
    policy.sampling = Some(match version(&known.id) {
        Some(v) if v >= (4, 7) => Sampling::Unsupported,
        Some(_) => Sampling::Exclusive,
        None => Sampling::Unchanged,
    });
    if matches!(policy.budget, Budget::Unknown | Budget::Unsupported)
        && !resolved
            .is_some_and(|r| r.info.raw.get("explicit_thinking").and_then(serde_json::Value::as_bool) == Some(true))
        && let Some(support) = &known.thinking
    {
        policy.budget = Budget::Supported {
            support: Arc::new(support.clone()),
            convert_native_effort: false,
        };
    }
    if let Budget::Supported {
        convert_native_effort, ..
    } = &mut policy.budget
    {
        *convert_native_effort = known
            .raw
            .get("native_capabilities")
            .and_then(|caps| caps.get("output_effort"))
            .and_then(serde_json::Value::as_bool)
            == Some(false);
    }
}

fn version(model: &str) -> Option<(u16, u16)> {
    // A name can end in a variant, as in `claude-sonnet-4-6[1m]`.
    let mut parts = model.split('[').next()?.strip_prefix("claude-")?.split('-');
    let first = parts.next()?;
    if let Ok(major) = first.parse() {
        return Some((major, parts.next().and_then(|n| n.parse().ok()).unwrap_or(0)));
    }
    let major = parts.next()?.parse().ok()?;
    let minor = parts
        .next()
        .filter(|n| n.len() < 8)
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);
    Some((major, minor))
}

#[test]
fn native_compaction_starts_at_4_6() {
    for model in [
        "claude-3-7-sonnet-20250219",
        "claude-opus-4-20250514",
        "claude-opus-4-5-20251101",
        "claude-haiku-4-5",
    ] {
        assert!(!ClaudeExecutor::supports_compaction(model), "{model}");
    }
    for model in [
        "claude-sonnet-4-6(high)",
        "claude-sonnet-4-6[1m]",
        "claude-opus-5",
        "claude-haiku-5-5",
        "claude-opus-6",
    ] {
        assert!(ClaudeExecutor::supports_compaction(model), "{model}");
    }
}
