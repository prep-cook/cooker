//! The quota document and its normalized provider format.

use serde::Serialize;
use serde_json::{Map, Value};
use utoipa::ToSchema;

/// The quota that a credential's provider reported.
#[derive(Default, Serialize, ToSchema)]
pub(crate) struct CredentialQuota {
    /// The plan, where the provider names one.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) subscription: Option<QuotaSubscription>,
    /// Single values, such as an amount spent.
    pub(crate) summary: Vec<QuotaMetric>,
    /// The quota's buckets, grouped.
    pub(crate) groups: Vec<QuotaGroup>,
    /// The provider's clock minus this server's, in milliseconds; 0 when unknown.
    pub(crate) server_time_offset_ms: i64,
}

/// The plan behind a quota.
#[derive(Default, Serialize, ToSchema)]
pub(crate) struct QuotaSubscription {
    /// Name of the plan; empty when unknown.
    pub(crate) plan: String,
    /// Name of the plan's tier; empty when unknown.
    pub(crate) tier_name: String,
    /// Id of the plan's tier; empty when unknown.
    pub(crate) tier_id: String,
}

/// One value of a quota.
#[derive(Default, Serialize, ToSchema)]
pub(crate) struct QuotaMetric {
    /// Name of the value for a program.
    pub(crate) key: String,
    /// Name of the value for a person.
    pub(crate) label: String,
    /// The value.
    #[serde(serialize_with = "finite")]
    pub(crate) value: f64,
    /// Unit of the value; empty when the provider names none.
    pub(crate) unit: String,
    /// `number` or `currency`; empty when the provider names neither.
    pub(crate) format: String,
    /// ISO 4217 code when `format` is `currency`, else empty.
    pub(crate) currency: String,
}

/// Buckets that belong together.
#[derive(Default, Serialize, ToSchema)]
pub(crate) struct QuotaGroup {
    /// Name of the group; empty when the provider names none.
    pub(crate) display_name: String,
    /// The buckets.
    pub(crate) buckets: Vec<QuotaBucket>,
}

/// What is left of one limit.
#[derive(Default, Serialize, ToSchema)]
pub(crate) struct QuotaBucket {
    /// The window the limit counts over, in the provider's words; empty when unnamed.
    pub(crate) window: String,
    /// The part that is left: 1 is all of it.
    #[serde(serialize_with = "finite")]
    pub(crate) remaining_fraction: f64,
    /// When the limit starts again, in the provider's words; empty when unknown.
    pub(crate) reset_time: String,
    /// The provider's text about the limit; empty when it has none.
    pub(crate) description: String,
}

// A mapped ratio may overflow even when both operands are finite.
fn finite<S: serde::Serializer>(n: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_f64(if n.is_finite() { *n } else { 0.0 })
}

pub(super) fn normalized(raw: &serde_json::Value) -> Option<CredentialQuota> {
    let fields = raw.as_object()?;
    let subscription = match fields.get("subscription") {
        None | Some(Value::Null) => None,
        Some(sub) => {
            let sub = sub.as_object()?;
            Some(QuotaSubscription {
                plan: text(sub, "plan")?,
                tier_name: text_alias(sub, "tierName", "tier_name")?,
                tier_id: text_alias(sub, "tierId", "tier_id")?,
            })
        }
    };
    let mut groups = Vec::new();
    for group in array(fields, "groups")? {
        let Some(group) = group.as_object() else { continue };
        let mut buckets = Vec::new();
        for bucket in array(group, "buckets")? {
            let Some(bucket) = bucket.as_object() else { continue };
            let fraction = bucket
                .get("remainingFraction")
                .or_else(|| bucket.get("remaining_fraction"));
            let Some(remaining_fraction) = fraction.and_then(|n| {
                let n = n.as_f64().or_else(|| n.as_str()?.trim().parse::<f64>().ok())?;
                n.is_finite().then_some(n)
            }) else {
                continue;
            };
            buckets.push(QuotaBucket {
                remaining_fraction,
                window: text(bucket, "window")?,
                reset_time: text_alias(bucket, "resetTime", "reset_time")?,
                description: text(bucket, "description")?,
            });
        }
        if !buckets.is_empty() {
            groups.push(QuotaGroup {
                display_name: text_alias(group, "displayName", "display_name")?,
                buckets,
            });
        }
    }
    let offset = |key| match fields.get(key) {
        None | Some(Value::Null) => Some(0),
        Some(value) => value.as_i64(),
    };
    let server_time_offset_ms = match offset("serverTimeOffsetMs")? {
        0 => offset("server_time_offset_ms")?,
        n => n,
    };
    Some(CredentialQuota {
        subscription,
        groups,
        server_time_offset_ms,
        ..Default::default()
    })
}

fn text(fields: &Map<String, Value>, key: &str) -> Option<String> {
    match fields.get(key) {
        None | Some(Value::Null) => Some(String::new()),
        Some(value) => value.as_str().map(str::to_owned),
    }
}

fn text_alias(fields: &Map<String, Value>, camel: &str, snake: &str) -> Option<String> {
    let camel = text(fields, camel)?;
    if camel.is_empty() {
        text(fields, snake)
    } else {
        Some(camel)
    }
}

fn array<'a>(fields: &'a Map<String, Value>, key: &str) -> Option<&'a [Value]> {
    match fields.get(key) {
        None | Some(Value::Null) => Some(&[]),
        Some(value) => value.as_array().map(Vec::as_slice),
    }
}
