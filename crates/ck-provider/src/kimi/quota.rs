use super::{Answer, Bucket, Failure, Group, Reading, Request, text, window};
use serde_json::Value;

const COM: &str = "https://api.kimi.com/coding/v1/usages";
const AI: &str = "https://api.kimi.ai/coding/v1/usages";

pub(super) async fn read<F: Future<Output = Answer>>(ai: bool, ask: impl Fn(Request) -> F) -> Result<Reading, Failure> {
    let answer = ask(Request {
        url: if ai { AI } else { COM },
        headers: vec![("content-type", "application/json".into())],
        body: None,
    })
    .await?;
    let buckets: Vec<_> = answer["usages"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| {
            let limit = number(&value["limit"]).filter(|n| *n > 0.)?;
            Some(Bucket {
                id: key.clone(),
                name: Some(key.replace('_', " ")),
                window: Some(window(key).to_owned()),
                remaining_fraction: number(&value["used"]).map(|used| 1. - (used / limit).clamp(0., 1.)),
                reset_time: text(&value["reset_time"]).map(str::to_owned),
                ..Default::default()
            })
        })
        .collect();
    let groups = if buckets.is_empty() {
        Vec::new()
    } else {
        vec![Group { name: None, buckets }]
    };
    Ok(Reading { plan: None, groups })
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|n| n.is_finite())
}
