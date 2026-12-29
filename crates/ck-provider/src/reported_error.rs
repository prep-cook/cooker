//! An upstream-reported failure's client detail and log identifiers, separate from routing.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::codec::{self, document::Document, encode::Encoder};

/// The character limit for upstream error text sent to the client.
pub const TEXT_LIMIT: usize = 2048;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ReportedError {
    pub log_code: String,
    pub log_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client: Option<ClientError>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct ClientError {
    /// Status for protocol projection, not for retries or HTTP commitment.
    pub status: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<Value>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub param: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rpc_status: Option<String>,
}

impl ReportedError {
    fn new(mut fields: ClientError, explicit: Option<u16>, inferred: Option<u16>) -> Self {
        let (log_code, log_type) = log_fields(
            fields.code.as_ref(),
            fields.kind.as_deref().or(fields.rpc_status.as_deref()),
        );
        let body = json!({"error": &fields}).to_string();
        let named = crate::codex_response::terminal_status(&body);
        let status = explicit
            .or_else(|| fields.code.as_ref().and_then(Value::as_u64).and_then(http_error_status))
            .or(inferred)
            .unwrap_or_else(|| {
                if named == 502 && crate::classify::is_request_fault(named, &body) {
                    400
                } else {
                    named
                }
            });
        // A classified account or service error stays private even if its details disagree.
        fields.status = status;
        let client = (request_fault_status(status)
            && inferred.is_none_or(|n| n == 502 || request_fault_status(n))
            && !matches!(named, 401 | 403 | 429)
            && !crate::codex_response::is_limit(&body)
            && !crate::codex_response::is_capacity(&body)
            && !crate::classify::is_credit_balance_empty(status, &body)
            && !crate::classify::is_model_support(status, &body))
        .then(|| {
            let scrub = |text: String| redact(&text).chars().take(TEXT_LIMIT).collect();
            fields.message = fields.message.map(scrub);
            fields.param = fields.param.map(scrub);
            fields.kind = fields.kind.map(scrub);
            if let Some(Value::String(code)) = fields.code {
                fields.code = Some(Value::String(scrub(code)));
            }
            fields.rpc_status = fields
                .rpc_status
                .filter(|name| crate::codec::gemini::response::rpc_status(name));
            fields
        });
        Self {
            log_code,
            log_type,
            client,
        }
    }

    pub(crate) fn from_document(doc: &Document, node: usize, status: Option<u16>, gemini: bool) -> codec::Result<Self> {
        let field = |name| doc.member(node, name);
        let text = |name| -> codec::Result<Option<String>> {
            let Some(node) = field(name)? else { return Ok(None) };
            let Ok(mut chars) = doc.chars(node) else {
                return Ok(None);
            };
            let mut text = String::new();
            for _ in 0..TEXT_LIMIT {
                let Some(c) = chars.next_scalar()? else { break };
                text.push(c);
            }
            Ok(Some(text))
        };
        let code = text("code")?.map(Value::String).or_else(|| {
            field("code")
                .ok()
                .flatten()
                .and_then(|n| doc.unsigned(n).ok())
                .map(Value::from)
        });
        let kind_field = if node == doc.root() && text("type")?.as_deref() == Some("error") {
            "error_type"
        } else {
            "type"
        };
        let explicit = explicit_status(|root, name| {
            let parent = if root { doc.root() } else { node };
            doc.unsigned(doc.member(parent, name).ok()??).ok()
        });
        Ok(Self::new(
            ClientError {
                code,
                kind: text(kind_field)?,
                param: text("param")?,
                message: text("message")?,
                rpc_status: if gemini { text("status")? } else { None },
                status: 0,
            },
            explicit,
            status,
        ))
    }

    pub(crate) fn openai(event: &str, status: u16) -> Option<Box<Self>> {
        let root: Value = serde_json::from_str(event).ok()?;
        let error = root
            .pointer("/response/error")
            .filter(|v| v.is_object())
            .or_else(|| root.pointer("/body/error").filter(|v| v.is_object()))
            .or_else(|| root.get("error").filter(|v| v.is_object()));
        Some(Box::new(Self::from_value(
            &root,
            error,
            (status != 502).then_some(status),
            false,
        )))
    }

    pub(crate) fn gemini(payload: &[u8], status: u16) -> Option<Box<Self>> {
        let root: Value = serde_json::from_slice(payload).ok()?;
        let error = root.get("error").filter(|v| v.is_object())?;
        Some(Box::new(Self::from_value(&root, Some(error), Some(status), true)))
    }

    fn from_value(root: &Value, error: Option<&Value>, status: Option<u16>, gemini: bool) -> Self {
        let obj = error.unwrap_or(root);
        let explicit = explicit_status(|outer, name| if outer { root } else { obj }.get(name)?.as_u64());
        let text = |name| obj.get(name)?.as_str().map(|s| s.chars().take(TEXT_LIMIT).collect());
        let code = text("code")
            .map(Value::String)
            .or_else(|| obj.get("code").filter(|v| v.is_number()).cloned());
        Self::new(
            ClientError {
                code,
                kind: text(if error.is_some() { "type" } else { "error_type" }),
                param: text("param"),
                message: text("message"),
                rpc_status: if gemini { text("status") } else { None },
                status: 0,
            },
            explicit,
            status,
        )
    }

    pub(crate) fn write(&self, e: &mut Encoder<'_, '_>) -> codec::Result<()> {
        if self.client.is_none() && self.log_code == "-" && self.log_type == "-" {
            return Ok(());
        }
        let json = serde_json::to_vec(self).map_err(|_| codec::Error::Schema)?;
        e.bytes(b",\"reported_error\":")?;
        e.bytes(&json)
    }
}

fn explicit_status(number: impl Fn(bool, &str) -> Option<u64>) -> Option<u16> {
    [false, true]
        .into_iter()
        .flat_map(|outer| ["status_code", "status"].map(|name| number(outer, name)))
        .flatten()
        .filter_map(http_error_status)
        // Contradictory statuses must not expose account or service detail.
        .min_by_key(|&status| request_fault_status(status))
}

fn http_error_status(code: u64) -> Option<u16> {
    (400..600).contains(&code).then_some(code as u16)
}

fn request_fault_status(status: u16) -> bool {
    (400..500).contains(&status) && !matches!(status, 401 | 402 | 403 | 407 | 408 | 429)
}

/// Removes credential patterns from upstream text before it reaches a client.
pub fn redact(text: &str) -> String {
    static VALUE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"(?i)((?:"?(?:api[_-]?key|access[_-]?token|token|authorization|secret)"?)\s*[=:]\s*"?)([^\s"&,;}]+)"#,
        )
        .unwrap()
    });
    static BEARER: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]+").unwrap());
    let text = BEARER.replace_all(text, "Bearer [REDACTED]");
    VALUE.replace_all(&text, "${1}[REDACTED]").into_owned()
}

/// Bounded identifiers from a non-stream refusal, without using the message as a fallback.
pub fn body_log_fields(body: &[u8]) -> (String, String) {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return ("-".into(), "-".into());
    };
    let error = value.get("error").and_then(Value::as_object);
    let member = |name| error.and_then(|e| e.get(name)).or_else(|| value.get(name));
    let code = member("code").or_else(|| value.pointer("/error/details/error_code"));
    let kind = member("type")
        .and_then(Value::as_str)
        .filter(|&s| s != "error")
        .or_else(|| member("status").and_then(Value::as_str));
    log_fields(code, kind)
}

fn log_fields(code: Option<&Value>, kind: Option<&str>) -> (String, String) {
    let number = code.and_then(Value::as_number).map(ToString::to_string);
    let code = code.map(|v| v.as_str().or(number.as_deref()).unwrap_or("other"));
    (log_token(code), log_token(kind))
}

fn log_token(value: Option<&str>) -> String {
    let Some(value) = value else { return "-".into() };
    if !value.is_empty() && value.len() <= 64 && value.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    {
        return value.into();
    }
    "other".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::codec::chat::request::scale_tests::with_document;

    #[test]
    fn numeric_code_supplies_status_only_without_an_explicit_status() {
        let rows = [
            (json!({"error":{"code":400,"message":"Invalid input"}}), 502, Some(400)),
            (
                json!({"error":{"code":402,"type":"invalid_request_error","message":"Account has no credit"}}),
                400,
                None,
            ),
            (
                json!({"status":422,"error":{"code":400,"message":"Invalid input"}}),
                400,
                Some(422),
            ),
            (
                json!({"error":{"status_code":503,"code":400,"message":"Unavailable"}}),
                400,
                None,
            ),
            (
                json!({"status":503,"error":{"status_code":400,"code":400,"message":"Unavailable"}}),
                400,
                None,
            ),
        ];
        for (event, inferred, expected) in rows {
            let parsed = ReportedError::openai(&event.to_string(), inferred).unwrap();
            assert_eq!(parsed.client.map(|detail| detail.status), expected, "{event}");
            with_document(&event, |doc, _| {
                let node = doc.required(doc.root(), "error")?;
                let parsed = ReportedError::from_document(&doc, node, None, false)?;
                assert_eq!(parsed.client.map(|detail| detail.status), expected, "{event}");
                Ok(())
            })
            .unwrap();
        }
    }

    #[test]
    fn parsers_keep_account_and_service_failures_generic() {
        let statuses = [400, 401, 402, 403, 407, 408, 429].into_iter().chain(500..600);
        let errors: Vec<_> = statuses
            .map(|code| json!({"code":code,"type":"invalid_request_error","message":"private detail"}))
            .collect();
        with_document(&json!({"errors": errors}), |doc, _| {
            let array = doc.required(doc.root(), "errors")?;
            for (node, error) in doc.children(array)?.zip(&errors) {
                let status = error["code"].as_u64().unwrap();
                let event = json!({"error": error}).to_string();
                let openai = ReportedError::openai(&event, 400).unwrap();
                let gemini = ReportedError::gemini(event.as_bytes(), 400).unwrap();
                let document = ReportedError::from_document(&doc, node, None, false)?;
                let gemini_document = ReportedError::from_document(&doc, node, None, true)?;
                for report in [&*openai, &*gemini, &document, &gemini_document] {
                    assert_eq!(report.client.is_some(), status == 400, "status {status}");
                }
                let event = json!({"status":status,"error":{
                    "code":"invalid_prompt","type":"invalid_request_error","message":"private detail"
                }})
                .to_string();
                let explicit = ReportedError::openai(&event, 400).unwrap();
                assert_eq!(explicit.client.is_some(), status == 400, "status {status}");
            }
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn error_text_is_bounded_and_account_detail_stays_private() {
        let text = "🐈".repeat(TEXT_LIMIT + 1);
        let body = json!({"type":"error", "error": {"message": text, "type":"invalid_request_error", "code":"invalid_prompt"}});
        let body = body.to_string();
        let detail = ReportedError::openai(&body, 400).unwrap().client.unwrap();
        assert_eq!(detail.message.unwrap(), "🐈".repeat(TEXT_LIMIT));
        let quota =
            r#"{"error":{"message":"private account", "type":"invalid_request_error", "code":"insufficient_quota"}}"#;
        assert!(ReportedError::openai(quota, 400).unwrap().client.is_none());
        let explicit = r#"{"status":500,"error":{"message":"private service", "type":"invalid_request_error", "code":"invalid_prompt"}}"#;
        assert!(ReportedError::openai(explicit, 400).unwrap().client.is_none());
        let credentials = r#"{"error":{"message":"Authorization: bearer sk-fixture", "type":"invalid_request_error"}}"#;
        let detail = ReportedError::openai(credentials, 400).unwrap().client.unwrap();
        assert!(!detail.message.unwrap().contains("sk-fixture"));
        let credit = r#"{"error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API."}}"#;
        assert!(ReportedError::openai(credit, 400).unwrap().client.is_none());
    }
}
