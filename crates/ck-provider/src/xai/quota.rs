use super::{Answer, Bucket, Failure, Group, Reading, Request, text};
use crate::xai::CLIENT_VERSION;
use serde_json::Value;

const CREDITS: &str = "https://cli-chat-proxy.grok.com/v1/billing?format=credits";
const BILLING: &str = "https://cli-chat-proxy.grok.com/v1/billing";
const SETTINGS: &str = "https://cli-chat-proxy.grok.com/v1/settings";
const USER: &str = "https://cli-chat-proxy.grok.com/v1/user?include=subscription";

pub(super) async fn read<F: Future<Output = Answer>>(ask: impl Fn(Request) -> F) -> Result<Reading, Failure> {
    let get = |url| {
        ask(Request {
            url,
            headers: vec![
                ("accept", "application/json".into()),
                ("x-xai-token-auth", "xai-grok-cli".into()),
                ("x-grok-client-version", CLIENT_VERSION.into()),
                ("user-agent", format!("xai-grok-workspace/{CLIENT_VERSION}")),
            ],
            body: None,
        })
    };
    let credits = get(CREDITS).await;
    if matches!(credits, Err(Failure::ProbeFailed)) {
        return Err(Failure::ProbeFailed);
    }
    let billing = get(BILLING).await;
    if matches!(billing, Err(Failure::ProbeFailed)) {
        return Err(Failure::ProbeFailed);
    }
    let buckets = match (&credits, &billing) {
        (Err(e), Err(_)) => return Err(e.clone()),
        _ => windows(credits.ok().as_ref(), billing.ok().as_ref()),
    };
    let plan = match get(SETTINGS).await {
        Err(Failure::ProbeFailed) => None,
        settings => match settings.ok().and_then(|v| plan_of(&v["subscription_tier_display"])) {
            Some(plan) => Some(plan),
            None => get(USER).await.ok().and_then(|v| plan_of(&v["subscriptionTier"])),
        },
    };
    let groups = if buckets.is_empty() {
        Vec::new()
    } else {
        vec![Group { name: None, buckets }]
    };
    Ok(Reading { plan, groups })
}

fn windows(credits: Option<&Value>, billing: Option<&Value>) -> Vec<Bucket> {
    let credits = credits.and_then(credits_window);
    let spend = billing.and_then(spend_window);
    match (credits, spend) {
        (Some(credits), Some(spend)) if credits.window == spend.window => {
            vec![if spend.spent.is_some() { spend } else { credits }]
        }
        (credits, spend) => credits.into_iter().chain(spend).collect(),
    }
}

fn credits_window(answer: &Value) -> Option<Bucket> {
    let config = &answer["config"];
    let period = &config["currentPeriod"];
    let used = config["creditUsagePercent"].as_f64();
    if !period.is_object() && used.is_none() {
        return None;
    }
    let monthly = text(&period["type"]).is_some_and(|t| t.to_ascii_uppercase().contains("MONTHLY"));
    Some(Bucket {
        id: "credits".into(),
        window: Some(if monthly { "monthly" } else { "weekly" }.into()),
        remaining_fraction: used.map(|u| 1. - (u / 100.).clamp(0., 1.)),
        reset_time: text(&period["end"]).map(str::to_owned),
        ..Default::default()
    })
}

fn spend_window(answer: &Value) -> Option<Bucket> {
    let config = &answer["config"];
    let cents = |key: &str| config[key]["val"].as_f64().or_else(|| config[key].as_f64());
    let limit = cents("monthlyLimit").filter(|n| *n > 0.)?;
    let spent = cents("used");
    Some(Bucket {
        id: "spend".into(),
        window: Some("monthly".into()),
        remaining_fraction: spent.map(|s| 1. - (s / limit).clamp(0., 1.)),
        reset_time: text(&config["billingPeriodEnd"]).map(str::to_owned),
        spent: spent.map(|c| c / 100.),
        limit: Some(limit / 100.),
        currency: Some("USD"),
        ..Default::default()
    })
}

fn plan_of(value: &Value) -> Option<String> {
    let name = text(value)?;
    let suffix = name.get(10..).filter(|s| s.starts_with(|c: char| !c.is_whitespace()));
    Some(
        if name.get(..10).is_some_and(|p| p.eq_ignore_ascii_case("SuperGrok ")) {
            suffix.unwrap_or(name).to_owned()
        } else {
            name.to_owned()
        },
    )
}

pub(super) fn token_refusal(body: &[u8]) -> bool {
    let body = String::from_utf8_lossy(body).to_ascii_lowercase();
    body.contains("bad-credentials") || body.contains("access token could not be validated")
}
