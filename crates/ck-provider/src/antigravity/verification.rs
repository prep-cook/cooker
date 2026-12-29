//! A verification link belongs only in the operator's view of the account.

use super::ExecError;
use serde_json::Value;

/// Remove the link before the error reaches usage records, cooldowns or client protocols.
pub fn take_verification(error: &mut ExecError) -> Option<String> {
    if !error.upstream || error.status != 403 {
        return None;
    }
    let mut body: Value = serde_json::from_slice(&error.body).ok()?;
    let details = body.get_mut("error")?.get_mut("details")?.as_array_mut()?;
    let mut links = Vec::new();
    let mut accepted = None;
    for detail in details {
        let required = detail["reason"] == "VALIDATION_REQUIRED";
        let Some(metadata) = detail.get_mut("metadata").and_then(Value::as_object_mut) else {
            continue;
        };
        for field in ["validation_url", "validationUrl"] {
            if let Some(Value::String(link)) = metadata.remove(field) {
                // Check the original authority: URL parsing normalizes away an explicit :443.
                if required
                    && accepted.is_none()
                    && link.starts_with("https://accounts.google.com/")
                    && !link.contains(char::is_whitespace)
                    && !link.contains(char::is_control)
                    && url::Url::parse(&link).is_ok()
                {
                    accepted = Some(link.clone());
                }
                links.push(link);
            }
        }
    }
    if !links.is_empty() {
        // The provider may repeat the same URL in its explanation.
        if let Some(message) = body["error"]["message"].as_str() {
            let mut text = message.to_owned();
            for link in links.iter().filter(|link| !link.is_empty()) {
                text = text.replace(link, "[redacted]");
            }
            body["error"]["message"] = text.into();
        }
        error.body = body.to_string().into();
    }
    accepted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::FailureScope;

    #[test]
    fn verification_only_accepts_the_exact_authority_and_removes_echoes() {
        for (url, allowed) in [
            ("https://accounts.google.com/check", true),
            ("https://accounts.google.com.evil.invalid/check", false),
            ("https://accounts.google.com:443/check", false),
            ("https://user@accounts.google.com/check", false),
            ("https://accounts.google.com@evil.invalid/check", false),
            ("http://accounts.google.com/check", false),
        ] {
            let body = serde_json::json!({"error":{"message":format!("visit {url}"),"details":[{},
                {"reason":"VALIDATION_REQUIRED","metadata":{"validationUrl":url}}]}});
            let mut error = ExecError::local(403, FailureScope::Model, body.to_string()).from_upstream();
            assert_eq!(take_verification(&mut error).as_deref(), allowed.then_some(url));
            assert!(!error.to_string().contains(url));
        }
    }
}
