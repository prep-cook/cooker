//! The declarative quota probe (plugin_quota.go `executeQuotaProbe`): a credential's
//! `quota_probe` metadata names an HTTP request whose JSON answer is read as a
//! normalized quota, directly or through a gjson path mapping. `quota/fetch` (v0/quota.rs) runs it.

use ck_config::gostr::GoStr;
use std::collections::BTreeMap;
use std::time::SystemTime;

use axum::body::Bytes;
use ck_provider::credential::Credential;
use ck_provider::json::{self as gjson, Kind, Res};
use ck_provider::proxy::{self, GoHeaders, Route};
use futures_util::StreamExt;
use serde_json::{Map, Value};

use crate::Runtime;
use types::{QuotaBucket, QuotaGroup, QuotaMetric, QuotaSubscription};

pub(crate) use types::CredentialQuota;

mod http;
mod json;
mod types;

/// ponytail: Go reads the probe answer without a bound; the API-call limit applies.
const MAX_BODY: usize = 64 << 20;

/// The HTTP request a probe names, ready to send.
struct ProbeRequest {
    display_url: String,
    wire_method: axum::http::Method,
    url: String,
    headers: GoHeaders,
    data: String,
}

pub(crate) fn supports(auth: &Credential) -> bool {
    auth.metadata
        .get("quota_probe")
        .and_then(Value::as_object)
        .is_some_and(|probe| probe_request(auth, probe).is_some())
}

/// Go `executeQuotaProbe`: `None` when the probe is not usable (no URL, or a request Go
/// cannot build), else the quota or the error to report.
pub(crate) async fn execute(
    rt: &Runtime,
    auth: &Credential,
    probe: &Map<String, Value>,
    automatic: bool,
) -> Option<Result<CredentialQuota, String>> {
    let request = match probe_request(auth, probe)? {
        Ok(request) => request,
        Err(e) => return Some(Err(e)),
    };
    let mapping = probe.get("mapping").and_then(Value::as_object);
    Some(match send_probe(rt, auth, request, automatic).await {
        Ok((date, status, raw)) => read_answer(date, status, &raw, mapping),
        Err(e) => Err(e),
    })
}

/// The probe's request with the credential's token in place of `$TOKEN$`.
fn probe_request(auth: &Credential, probe: &Map<String, Value>) -> Option<Result<ProbeRequest, String>> {
    let text = |key: &str| probe.get(key).and_then(Value::as_str).unwrap_or_default();
    let mut url = text("url").trim().to_owned();
    if url.is_empty() {
        return None;
    }
    // Report the configured URL, not the one carrying the substituted token.
    let display_url = ck_provider::redact::url(&url);
    let method = match text("method").trim().go_upper() {
        m if m.is_empty() => "GET".to_owned(),
        m => m,
    };
    let mut data = text("data").to_owned();
    let headers = probe.get("header").and_then(Value::as_object);
    let needs_token = url.contains("$TOKEN$")
        || data.contains("$TOKEN$")
        || headers
            .into_iter()
            .flatten()
            .any(|(_, v)| v.as_str().is_some_and(|v| v.contains("$TOKEN$")));
    // A declared request uses the stored token, independent of its destination.
    let token = super::api_call::token_for(auth);
    if needs_token {
        if token.is_empty() {
            return Some(Err("probe authentication token not found for credential".into()));
        }
        url = url.replace("$TOKEN$", &token);
        data = data.replace("$TOKEN$", &token);
    }
    // http.NewRequestWithContext: a bad method or URL is not a handled probe.
    let valid_method = !method.is_empty()
        && method
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
    let parsed = ck_provider::endpoint_url::parse(&url).ok().filter(|_| valid_method)?;
    let Ok(wire_method) = axum::http::Method::from_bytes(method.as_bytes()) else {
        return None;
    };
    // req.Header.Set for each string value: canonical names, the last value wins.
    let mut header = BTreeMap::new();
    for (key, value) in headers.into_iter().flatten() {
        if let Some(value) = value.as_str() {
            let value = if needs_token {
                value.replace("$TOKEN$", &token)
            } else {
                value.to_owned()
            };
            header.insert(proxy::canonical_header(key), vec![value]);
        }
    }
    // client.Do refuses what Go's transport would not send, before dialing.
    if let Err(cause) = http::preflight(&url, &parsed, &header) {
        return Some(Err(format!("probe request to {display_url} failed: {cause}")));
    }
    Some(Ok(ProbeRequest {
        headers: wire_headers(header),
        display_url,
        wire_method,
        url,
        data,
    }))
}

/// Go's request writer takes Host from the URL and frames the body itself.
fn wire_headers(header: BTreeMap<String, Vec<String>>) -> GoHeaders {
    let mut go_headers = GoHeaders::new();
    for (name, values) in header {
        if !matches!(
            name.as_str(),
            "Host" | "Content-Length" | "Transfer-Encoding" | "Trailer"
        ) {
            for value in values {
                go_headers.add_raw(&name, value);
            }
        }
    }
    go_headers
}

/// Sends the request over the credential's transport: the answer's `Date`, status
/// and whole body.
async fn send_probe(
    rt: &Runtime,
    auth: &Credential,
    request: ProbeRequest,
    automatic: bool,
) -> Result<(Option<String>, u16, Vec<u8>), String> {
    let Some(client) = super::api_call::client_for(rt, Some(auth), "") else {
        return Err("probe request failed: no transport".into());
    };
    let body = (!request.data.is_empty()).then(|| Bytes::from(request.data));
    let timeout = automatic.then_some(std::time::Duration::from_secs(15));
    let sent = proxy::send_request_raw(
        &|_| {
            Ok(Route {
                client: client.clone(),
                order: None,
            })
        },
        request.wire_method,
        &request.url,
        request.headers,
        body,
        timeout,
    )
    .await;
    let upstream = match sent {
        Ok(u) => u,
        Err(e) => {
            return Err(format!(
                "probe request to {} failed: {}",
                request.display_url,
                http::send_cause(&e)
            ));
        }
    };
    let date = upstream
        .headers
        .get(axum::http::header::DATE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let status = upstream.status;
    let mut body = upstream.body;
    let mut raw = Vec::new();
    let max_body = if automatic { 1 << 20 } else { MAX_BODY };
    while let Some(chunk) = body.next().await {
        match chunk {
            Ok(chunk) if raw.len() + chunk.len() <= max_body => raw.extend_from_slice(&chunk),
            Ok(_) => return Err("read probe response: response too large".into()),
            Err(e) => {
                return Err(format!(
                    "could not read probe response from {}: {}",
                    request.display_url,
                    http::body_cause(&e)
                ));
            }
        }
    }
    Ok((date, status, raw))
}

/// The quota in the probe's answer: through `mapping` when the probe declares one, else
/// read as the normalized shape.
fn read_answer(
    date: Option<String>,
    status: u16,
    raw: &[u8],
    mapping: Option<&Map<String, Value>>,
) -> Result<CredentialQuota, String> {
    if !(200..300).contains(&status) {
        return Err(format!("probe returned HTTP {status}"));
    }
    let answer = json::from_slice(raw).map_err(|_| "upstream probe response is not valid JSON")?;
    let summary = usable_summary(&answer);
    let offset = date.and_then(|d| server_offset_ms(&d)).unwrap_or(0);
    if let Some(mapping) = mapping {
        return match map_response(raw, mapping, summary) {
            Ok(mut out) => {
                if out.server_time_offset_ms == 0 {
                    out.server_time_offset_ms = offset;
                }
                Ok(out)
            }
            Err(e) => Err(format!("probe response mapping failed: {e}")),
        };
    }
    if let Some(mut out) = types::normalized(&answer)
        && (out.subscription.as_ref().is_some_and(|s| !s.plan.trim().is_empty())
            || !out.groups.is_empty()
            || !summary.is_empty())
    {
        out.summary = summary;
        if out.server_time_offset_ms == 0 {
            out.server_time_offset_ms = offset;
        }
        return Ok(out);
    }
    Err("upstream probe response does not match normalized quota shape or declared mapping".into())
}

/// `http.ParseTime(date).Sub(time.Now()).Milliseconds()`.
fn server_offset_ms(date: &str) -> Option<i64> {
    let parsed = [
        "%a, %d %b %Y %H:%M:%S GMT",
        "%A, %d-%b-%y %H:%M:%S GMT",
        "%a %b %e %H:%M:%S %Y",
    ]
    .iter()
    .find_map(|layout| chrono::NaiveDateTime::parse_from_str(date, layout).ok())?
    .and_utc();
    let now = chrono::DateTime::<chrono::Utc>::from(SystemTime::now());
    Some((parsed - now).num_milliseconds())
}

/// A JSON number or numeric string that is finite (Go `parseNumericFraction`).
fn numeric_fraction(res: &Res<'_>) -> Option<f64> {
    if !res.exists() {
        return None;
    }
    let value = match res.kind {
        Kind::Number => res.float(),
        Kind::String => {
            let s = res.str();
            let s = s.trim();
            if s.is_empty() {
                return None;
            }
            s.parse().ok()?
        }
        _ => return None,
    };
    value.is_finite().then_some(value)
}

/// Keep only metrics with a name, a label and a finite numeric value.
fn usable_summary(answer: &Value) -> Vec<QuotaMetric> {
    let summary = answer.get("summary").or_else(|| {
        answer
            .as_object()?
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("summary"))
            .map(|(_, v)| v)
    });
    let mut out = Vec::new();
    for metric in summary.and_then(Value::as_array).into_iter().flatten() {
        let text = |key| metric.get(key).and_then(Value::as_str).unwrap_or_default().trim();
        let (key, label) = (text("key"), text("label"));
        let Some(value) = metric.get("value").and_then(Value::as_f64) else {
            continue;
        };
        if key.is_empty() || label.is_empty() || !value.is_finite() {
            continue;
        }
        let mut m = QuotaMetric {
            key: key.to_owned(),
            label: label.to_owned(),
            value,
            unit: text("unit").to_owned(),
            ..Default::default()
        };
        match text("format") {
            "number" => m.format = "number".into(),
            "currency" => {
                let code = text("currency").go_upper();
                if super::iso_currency::CODES.binary_search(&code.as_str()).is_ok() {
                    m.format = "currency".into();
                    m.currency = code;
                }
            }
            _ => {}
        }
        out.push(m);
    }
    out
}

fn ratio(remaining: &Res<'_>, limit: &Res<'_>) -> Option<f64> {
    let limit = numeric_fraction(limit).filter(|limit| *limit > 0.)?;
    let fraction = numeric_fraction(remaining)? / limit;
    // Declared probes write an overflowing ratio as zero.
    Some(if fraction.is_finite() { fraction } else { 0. })
}

/// Go `mapProbeResponse`.
fn map_response(
    raw: &[u8],
    mapping: &Map<String, Value>,
    summary: Vec<QuotaMetric>,
) -> Result<CredentialQuota, String> {
    let mut out = CredentialQuota::default();
    let text = |m: &Map<String, Value>, key: &str| m.get(key).and_then(Value::as_str).map(str::to_owned);
    let found = |path: &str| {
        let res = gjson::get(raw, path);
        (res.exists() && !res.str().trim().is_empty()).then(|| res.str().into_owned())
    };
    let mapped = |key| found(&text(mapping, key).filter(|p| !p.is_empty())?);
    let (plan, tier_name, tier_id) = (mapped("plan"), mapped("tier_name"), mapped("tier_id"));
    if plan.is_some() || tier_name.is_some() || tier_id.is_some() {
        out.subscription = Some(QuotaSubscription {
            plan: plan.unwrap_or_default(),
            tier_name: tier_name.unwrap_or_default(),
            tier_id: tier_id.unwrap_or_default(),
        });
    }
    if let Some(Value::Array(groups)) = mapping.get("groups") {
        for g in groups {
            let Some(gm) = g.as_object() else { continue };
            let mut group = QuotaGroup::default();
            if let Some(name) = text(gm, "display_name") {
                group.display_name = found(&name).unwrap_or(name);
            }
            if let Some(path) = text(gm, "buckets_path").filter(|p| !p.is_empty()) {
                let items = gjson::get(raw, &path);
                if items.is_array() && !items.array().is_empty() {
                    let key = |k: &str, default: &str| match text(gm, k) {
                        Some(v) if !v.is_empty() => v,
                        _ => default.to_owned(),
                    };
                    let window = key("window_key", "window");
                    let fraction_key = key("remaining_fraction_key", "remaining_fraction");
                    let remaining_key = text(gm, "remaining_amount_key").unwrap_or_default();
                    let total_key = text(gm, "total_amount_key").unwrap_or_default();
                    let reset = key("reset_time_key", "reset_time");
                    let description = key("description_key", "description");
                    for item in items.array() {
                        let fraction = numeric_fraction(&item.get(&fraction_key)).or_else(|| {
                            if remaining_key.is_empty() || total_key.is_empty() {
                                return None;
                            }
                            ratio(&item.get(&remaining_key), &item.get(&total_key))
                        });
                        let Some(fraction) = fraction else { continue };
                        group.buckets.push(QuotaBucket {
                            window: item.get(&window).str().into_owned(),
                            remaining_fraction: Some(fraction),
                            reset_time: item.get(&reset).str().into_owned(),
                            description: item.get(&description).str().into_owned(),
                            ..Default::default()
                        });
                    }
                }
            }
            if let Some(Value::Array(buckets)) = gm.get("buckets") {
                for b in buckets {
                    let Some(bm) = b.as_object() else { continue };
                    let path_value = |k: &str| text(bm, k).filter(|p| !p.is_empty());
                    let fraction = path_value("remaining_fraction")
                        .and_then(|p| numeric_fraction(&gjson::get(raw, &p)))
                        .or_else(|| {
                            ratio(
                                &gjson::get(raw, &path_value("remaining_amount")?),
                                &gjson::get(raw, &path_value("total_amount")?),
                            )
                        });
                    let Some(fraction) = fraction else { continue };
                    // A path that resolves gives its value; otherwise the text itself.
                    let literal = |k: &str| {
                        text(bm, k).map(|v| {
                            let res = gjson::get(raw, &v);
                            if res.exists() { res.str().into_owned() } else { v }
                        })
                    };
                    group.buckets.push(QuotaBucket {
                        remaining_fraction: Some(fraction),
                        window: literal("window").unwrap_or_default(),
                        description: literal("description").unwrap_or_default(),
                        reset_time: literal("reset_time").unwrap_or_default(),
                        ..Default::default()
                    });
                }
            }
            if !group.buckets.is_empty() {
                out.groups.push(group);
            }
        }
    }
    let has_plan = out.subscription.as_ref().is_some_and(|s| !s.plan.trim().is_empty());
    out.summary = summary;
    if out.groups.iter().all(|g| g.buckets.is_empty()) && !has_plan && out.summary.is_empty() {
        return Err("response mapping did not match any valid quota fields in upstream response".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_offset_reads_go_http_time_formats() {
        let now = chrono::Utc::now();
        let later = now + chrono::Duration::seconds(90);
        for date in [
            later.format("%a, %d %b %Y %H:%M:%S GMT").to_string(),
            later.format("%A, %d-%b-%y %H:%M:%S GMT").to_string(),
            later.format("%a %b %e %H:%M:%S %Y").to_string(),
        ] {
            let offset = server_offset_ms(&date).unwrap_or_else(|| panic!("{date}"));
            // Second precision: between 89 and 90 seconds ahead.
            assert!((88_000..=90_000).contains(&offset), "{date}: {offset}");
        }
        assert_eq!(server_offset_ms("yesterday"), None);
    }

    #[test]
    fn normalized_quota_keeps_usable_metrics_and_explicit_zero() {
        let raw = br#"{
            "subscription":{"tier_name":"Pro","tierId":"t1","plan":null},
            "server_time_offset_ms":5,
            "summary":[{"key":"invalid"},{"key":"spend","label":"Spend","value":2,"format":"currency","currency":" usd "}],
            "groups":[{"display_name":"G","buckets":[
                {"remainingFraction":0.8,"remainingFraction":0,"remaining_fraction":0.5},
                {"remaining_fraction":" 0.25 ","reset_time":"soon"},
                {"remainingFraction":null},{"remainingFraction":"1e400"}
            ]}]
        }"#;
        let r = read_answer(None, 200, raw, None).unwrap();
        let sub = r.subscription.unwrap();
        assert_eq!(
            (sub.tier_name.as_str(), sub.tier_id.as_str(), sub.plan.as_str()),
            ("Pro", "t1", "")
        );
        assert_eq!(r.server_time_offset_ms, 5);
        assert_eq!(r.summary.len(), 1);
        assert_eq!(r.summary[0].currency, "USD");
        assert_eq!(r.groups[0].display_name, "G");
        let buckets = &r.groups[0].buckets;
        assert_eq!(buckets.len(), 2);
        assert_eq!(buckets[0].remaining_fraction, Some(0.0));
        assert_eq!(buckets[1].remaining_fraction, Some(0.25));
        assert_eq!(buckets[1].reset_time, "soon");
    }

    #[test]
    fn numeric_fraction_follows_parse_float() {
        let doc = br#"{"a":0.5,"b":" 0.25 ","c":"x","d":null,"e":"","f":"1e400","g":true}"#;
        let f = |k: &str| numeric_fraction(&gjson::get(doc, k));
        assert_eq!(f("a"), Some(0.5));
        assert_eq!(f("b"), Some(0.25));
        for k in ["c", "d", "e", "f", "g", "missing"] {
            assert_eq!(f(k), None, "{k}");
        }
    }

    #[test]
    fn the_number_of_values_is_limited() {
        let mapping = Map::from_iter([("plan".into(), "subscription.plan".into())]);
        for mapping in [None, Some(&mapping)] {
            for (zeros, accepted) in [(99_996, true), (99_997, false)] {
                let raw = format!(
                    r#"{{"subscription":{{"plan":"pro"}},"padding":[{}0]}}"#,
                    "0,".repeat(zeros - 1)
                );
                let answer = read_answer(None, 200, raw.as_bytes(), mapping);
                if accepted {
                    assert_eq!(answer.unwrap().subscription.unwrap().plan, "pro");
                } else {
                    assert_eq!(
                        answer.err().as_deref(),
                        Some("upstream probe response is not valid JSON")
                    );
                }
            }
        }
    }
}
