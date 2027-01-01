use super::{Answer, Bucket, Failure, Group, Reading, Request, list, text, window};
use serde_json::{Value, json};

const LOAD: &str = "https://cloudcode-pa.googleapis.com/v1internal:loadCodeAssist";
const DAILY: &str = "https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary";
const MAIN: &str = "https://cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary";

pub(super) async fn read<F: Future<Output = Answer>>(ask: impl Fn(Request) -> F) -> Result<Reading, Failure> {
    let post = |url, body| {
        ask(Request {
            url,
            headers: vec![
                ("accept", "*/*".into()),
                ("content-type", "application/json".into()),
                ("user-agent", crate::antigravity_version::user_agent()),
            ],
            body: Some(body),
        })
    };
    let account = post(LOAD, json!({"metadata":{"ideType":"ANTIGRAVITY"}})).await?;
    let project = field(&account, "cloudaicompanionProject", "cloudaicompanion_project");
    let mut groups = Vec::new();
    if let Some(project) = text(project).or_else(|| text(&project["id"])) {
        let body = json!({"project": project});
        groups = match post(DAILY, body.clone()).await {
            Ok(answer) => buckets(&answer),
            Err(e @ Failure::VerificationRequired(_)) => return Err(e),
            Err(_) => Vec::new(),
        };
        if !groups
            .iter()
            .flat_map(|g| &g.buckets)
            .any(|b| b.id.starts_with("gemini-"))
        {
            match post(MAIN, body).await {
                Ok(answer) => merge(&mut groups, buckets(&answer)),
                Err(e) if groups.is_empty() || matches!(e, Failure::VerificationRequired(_)) => return Err(e),
                Err(_) => {}
            }
        }
    }
    let paid = field(&account, "paidTier", "paid_tier");
    let tier = if text(&paid["id"]).is_some() {
        paid
    } else {
        field(&account, "currentTier", "current_tier")
    };
    let plan = text(&tier["name"]).or_else(|| text(&tier["id"])).map(str::to_owned);
    Ok(Reading { groups, plan })
}

fn field<'a>(value: &'a Value, camel: &str, snake: &str) -> &'a Value {
    if value[camel].is_null() {
        &value[snake]
    } else {
        &value[camel]
    }
}

fn buckets(answer: &Value) -> Vec<Group> {
    list(&answer["groups"])
        .iter()
        .filter_map(|group| {
            let name = text(field(group, "displayName", "display_name")).map(str::to_owned);
            let buckets: Vec<_> = list(&group["buckets"])
                .iter()
                .filter_map(|value| {
                    let id = text(field(value, "bucketId", "bucket_id"))?.to_owned();
                    Some(Bucket {
                        id,
                        name: text(field(value, "displayName", "display_name")).map(str::to_owned),
                        window: text(&value["window"]).map(|word| window(word).to_owned()),
                        remaining_fraction: field(value, "remainingFraction", "remaining_fraction")
                            .as_f64()
                            .map(|n| n.clamp(0., 1.)),
                        reset_time: text(field(value, "resetTime", "reset_time")).map(str::to_owned),
                        ..Default::default()
                    })
                })
                .collect();
            (!buckets.is_empty()).then_some(Group { name, buckets })
        })
        .collect()
}

fn merge(daily: &mut Vec<Group>, main: Vec<Group>) {
    for mut group in main {
        if let Some(found) = daily.iter_mut().find(|g| g.name == group.name) {
            group.buckets.retain(|b| !found.buckets.iter().any(|d| d.id == b.id));
            found.buckets.extend(group.buckets);
        } else {
            daily.push(group);
        }
    }
}

pub(super) fn verification(body: &[u8]) -> Option<Option<String>> {
    let answer: Value = serde_json::from_slice(body).ok()?;
    let mut required = false;
    for detail in list(&answer["error"]["details"]) {
        required |= detail["reason"] == "VALIDATION_REQUIRED";
        let metadata = &detail["metadata"];
        if let Some(link) = text(&metadata["validation_url"]).or_else(|| text(&metadata["validationUrl"])) {
            required = true;
            if link.starts_with("https://accounts.google.com/")
                && !link.contains(char::is_whitespace)
                && !link.contains(char::is_control)
                && url::Url::parse(link).is_ok()
            {
                return Some(Some(link.to_owned()));
            }
        }
    }
    required.then_some(None)
}
