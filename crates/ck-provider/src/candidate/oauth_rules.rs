//! Decode request-scoped error rules without dropping valid siblings.

use std::borrow::Borrow;
use std::collections::HashMap;

use serde::Deserialize;
use serde_json::Value;

use super::ErrorRule;
use crate::gostr::GoStr;

/// The configured OAuth rules by lowercased provider.
pub(super) fn oauth_error_rules(cfg: &ck_config::Config) -> HashMap<String, Vec<ErrorRule>> {
    use serde_yaml_ng::Value as Yaml;
    let channels = cfg
        .document
        .get("oauth")
        .and_then(|o| o.get("request-scoped-errors"))
        .and_then(Yaml::as_mapping);
    let mut out = HashMap::new();
    for (channel, list) in channels.into_iter().flatten() {
        let channel = channel.as_str().unwrap_or_default().trim().go_lower();
        let raw = list
            .as_sequence()
            .into_iter()
            .flatten()
            .map(|rule| serde_json::to_value(rule).unwrap_or(Value::Null));
        let rules: Vec<_> = decode_rules(raw, true, |index, reason| {
            tracing::warn!(%channel, index, reason, "ignoring invalid request-scoped error rule");
        })
        .collect();
        if !channel.is_empty() && !rules.is_empty() {
            out.insert(channel, rules);
        }
    }
    out
}

pub(crate) fn warn_on_invalid_rules(credential: &crate::credential::Credential) {
    if let Some(raw) = super::metadata(credential, "request_scoped_errors").and_then(Value::as_array) {
        decode_rules(raw, false, |index, reason| {
            tracing::warn!(credential = %credential.id, index, reason, "ignoring invalid request-scoped error rule");
        })
        .for_each(drop);
    }
}

pub(super) fn decode_rules<T: Borrow<Value>>(
    raw: impl IntoIterator<Item = T>,
    trim_matchers: bool,
    reject: impl Fn(usize, &'static str),
) -> impl Iterator<Item = ErrorRule> {
    raw.into_iter()
        .enumerate()
        .filter_map(move |(index, entry)| match error_rule(entry.borrow(), trim_matchers) {
            Ok(rule) => Some(rule),
            Err(reason) => {
                reject(index, reason);
                None
            }
        })
}

fn error_rule(raw: &Value, trim_matchers: bool) -> Result<ErrorRule, &'static str> {
    let mut rule = ErrorRule::deserialize(raw).map_err(|_| "invalid field type")?;
    if rule.status <= 0 {
        return Err("missing or invalid status");
    }
    let nonempty = |words: &mut Vec<String>| {
        if trim_matchers {
            for word in &mut *words {
                *word = word.trim().to_owned();
            }
        }
        words.retain(|word| !word.is_empty());
    };
    nonempty(&mut rule.r#match);
    nonempty(&mut rule.match_regex);
    if rule.r#match.is_empty() && rule.match_regex.is_empty() {
        return Err("missing matcher");
    }
    let action = rule.action.trim();
    rule.action = if trim_matchers {
        action.go_lower()
    } else {
        action.to_ascii_lowercase()
    };
    match rule.action.as_str() {
        "stop" | "stop-and-cooldown" | "continue" | "continue-and-cooldown" => Ok(rule),
        _ => Err("missing or invalid action"),
    }
}

#[cfg(test)]
mod tests {
    use crate::candidate::Rules;
    use crate::exec::{ExecError, FailureScope};

    #[test]
    fn a_credential_load_warns_once_per_rejected_rule_without_its_contents() {
        let capture = crate::kimi_fixture::LogCapture::default();
        let _capture = capture.install();
        let body = br#"{"type":"claude","request_scoped_errors":[
            {"status":429,"match":["quota"],"action":"stop"},
            {"status":429,"match":"private matcher","action":"stop"},
            {"status":429,"match":["private matcher"],"action":"private action"}
        ]}"#;
        let mut credential =
            crate::credentials::from_file(std::path::Path::new("/a"), std::path::Path::new("/a/c.json"), body)
                .unwrap()
                .unwrap();
        for _ in 0..2 {
            credential.refresh_derived();
            let error = ExecError::local(429, FailureScope::Model, "quota");
            assert!(Rules::default().error_action(&credential, &error).matched);
        }
        let logs = capture.0.lock().unwrap();
        assert_eq!(logs.len(), 2, "{logs:?}");
        assert!(logs[0].contains("index=1") && logs[0].contains("invalid field type"));
        assert!(logs[1].contains("index=2") && logs[1].contains("missing or invalid action"));
        assert!(
            logs.iter()
                .all(|log| log.contains("credential=c.json") && !log.contains("private"))
        );
    }

    #[test]
    fn an_api_key_load_warns_once_per_rejected_rule_and_keeps_valid_rules() {
        let cfg = ck_config::Config {
            document: serde_yaml_ng::from_str(
                "api-keys:\n  claude:\n  - keys: [{api-key: fake-key}]\n    request-scoped-errors:\n    - {status: 429, match: private, action: stop}\n    - {status: 429, match: [private], action: stpo}\n    - {status: 429, match: [quota], action: stop}\n",
            )
            .unwrap(),
            ..Default::default()
        };
        let capture = crate::kimi_fixture::LogCapture::default();
        let _capture = capture.install();
        let mut credentials = crate::credentials::from_config(&cfg);
        let credential = credentials.pop().unwrap();
        let rules = Rules::new(&cfg.routing, &cfg);
        for _ in 0..2 {
            let action = rules.error_action(&credential, &ExecError::local(429, FailureScope::Model, "quota"));
            assert!(action.matched && action.stop);
        }
        let logs = capture.0.lock().unwrap();
        assert_eq!(logs.len(), 2, "{logs:?}");
        assert!(logs[0].contains("index=0") && logs[0].contains("invalid field type"));
        assert!(logs[1].contains("index=1") && logs[1].contains("missing or invalid action"));
        for log in logs.iter() {
            assert!(log.contains(&format!("credential={}", credential.id)), "{log}");
            assert!(!log.contains("private") && !log.contains("fake-key") && !log.contains("stpo"));
        }
    }

    #[test]
    fn malformed_rules_do_not_drop_valid_siblings_in_file_or_oauth_config() {
        let cfg = ck_config::Config {
            document: serde_yaml_ng::from_str("oauth:\n  request-scoped-errors:\n    codex:\n    - {status: 429, match: quota, action: continue}\n    - {status: 429, match: [' quota '], action: ' STOP '}\n").unwrap(),
            ..Default::default()
        };
        let load = |body: &str| {
            crate::credentials::from_file(
                std::path::Path::new("/auth"),
                std::path::Path::new("/auth/a.json"),
                body.as_bytes(),
            )
            .unwrap()
            .unwrap()
        };
        let codex = load(r#"{"type":"codex"}"#);
        let file = load(
            r#"{"type":"claude","request-scoped-errors":[
            {"status":"429","match":["quota"],"action":"continue"},
            {"status":429,"match":[" quota "],"action":"stop-and-cooldown"},
            {"status":429,"match":"quota","action":"continue"}
        ]}"#,
        );
        let capture = crate::kimi_fixture::LogCapture::default();
        let _capture = capture.install();
        let rules = Rules::new(&cfg.routing, &cfg);
        let error = |text: &str| ExecError::local(429, FailureScope::Request, text.to_owned());
        let action = rules.error_action(&file, &error("hit quota now"));
        assert!(action.matched && action.stop && action.force_cooldown);
        assert!(!rules.error_action(&file, &error("quota")).matched);
        let action = rules.error_action(&codex, &error("quota"));
        assert!(action.matched && action.stop && !action.cooldown);
        let logs = capture.0.lock().unwrap();
        assert_eq!(logs.len(), 1, "{logs:?}");
        assert!(logs[0].contains("channel=codex") && logs[0].contains("index=0"));
    }
}
