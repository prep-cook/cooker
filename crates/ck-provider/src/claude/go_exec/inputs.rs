//! A recorded call's inputs: the upstream's replies, the credential and the request.

use super::super::{Ctx, Delegation, tests};
use super::*;

/// Anthropic's hosts, and every other HTTPS host Go's test intercepted.
pub(super) fn intercepted_hosts(exchanges: &[Value]) -> Vec<String> {
    let mut hosts: Vec<String> = [
        "api.anthropic.com",
        "platform.claude.com",
        "console.anthropic.com",
        "claude.ai",
    ]
    .map(str::to_owned)
    .to_vec();
    for exchange in exchanges {
        if let Ok(url) = url::Url::parse(exchange["url"].as_str().unwrap_or_default())
            && url.scheme() == "https"
            && let Some(host) = url.host_str()
            && !hosts.iter().any(|h| h == host)
        {
            hosts.push(host.to_owned());
        }
    }
    hosts
}

/// Go's recorded responses, in order; `None` where Go's exchange failed.
pub(super) fn replies(exchanges: &[Value]) -> VecDeque<Reply> {
    exchanges
        .iter()
        .map(|e| {
            (e["error"].as_str().is_none()).then(|| {
                let headers = header_pairs(&e["response_headers"]);
                let body = bytes(&e["response_body"]);
                let declared = headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.parse::<usize>().ok());
                let end = match declared {
                    Some(declared) if declared > body.len() => End::Short(declared),
                    _ if e["read_error"].as_str().is_some() => End::Abort,
                    _ => End::Complete,
                };
                Answer {
                    status: e["status"].as_u64().unwrap_or(200) as u16,
                    headers,
                    body,
                    end,
                }
            })
        })
        .collect()
}

pub(super) fn recorded_credential(auth: &Value) -> Credential {
    Credential {
        id: auth["id"].as_str().unwrap_or_default().to_owned(),
        provider: auth["provider"].as_str().unwrap_or_default().to_owned(),
        source: Source::Config {
            section: "go-test".into(),
            index: 0,
        },
        disabled: auth["disabled"].as_bool().unwrap_or(false),
        label: auth["label"].as_str().unwrap_or_default().to_owned(),
        attributes: auth["attributes"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_owned()))
            .collect(),
        metadata: auth["metadata"].as_object().cloned().unwrap_or_default(),
        revision: 0,
    }
}

pub(super) fn recorded_request(record: &Value) -> ExecRequest {
    let request = &record["request"];
    let options = &record["options"];
    let metadata = &options["metadata"];
    let payload = Bytes::from(bytes(&request["payload"]));
    let original = bytes(&options["original_request"]);
    let headers: http::HeaderMap = header_pairs(&record["headers"])
        .into_iter()
        .filter_map(|(k, v)| {
            Some((
                http::HeaderName::try_from(k).ok()?,
                http::HeaderValue::try_from(v).ok()?,
            ))
        })
        .collect();
    let kind = record["kind"].as_str().unwrap();
    let source = format(options["source_format"].as_str().unwrap_or_default());
    let execution = metadata["execution_session_id"].as_str().map(str::to_owned);
    let session = Some(crate::session::extract_session_id(
        &headers,
        &payload,
        &crate::session::Meta {
            execution_session: execution.as_deref(),
            derived: None,
        },
    ))
    .filter(|s| !s.is_empty())
    .map(|s| crate::session::bound_session_identity(&s));
    let model = request["model"].as_str().unwrap_or_default().to_owned();
    ExecRequest {
        operation: if kind.starts_with("count_tokens") {
            Operation::CountTokens
        } else {
            Operation::Generate
        },
        source_format: source,
        response_format: options["response_format"]
            .as_str()
            .and_then(Format::parse)
            .unwrap_or(source),
        requested_model: metadata["requested_model"].as_str().unwrap_or(&model).to_owned(),
        model,
        original_body: if original.is_empty() {
            payload.clone()
        } else {
            Bytes::from(original)
        },
        body: payload,
        stream: kind == "execute_stream",
        alt: options["alt"].as_str().filter(|a| !a.is_empty()).map(str::to_owned),
        session,
        execution_session: execution,
        derived_session: None,
        request_path: metadata["request_path"].as_str().unwrap_or_default().to_owned(),
        resolved_model: resolved(&request["metadata"]),
        usage: Default::default(),
        headers,
        caller: Caller {
            principal: record["caller"].as_str().unwrap_or_default().to_owned(),
            source: "authorization",
            provider: String::new(),
        },
    }
}

/// Whether Rust sends this API-key request as `cooker`.
pub(super) fn sends_as_cooker(
    executor: &ClaudeExecutor,
    credential: &Credential,
    cfg: &Config,
    req: &ExecRequest,
    delegation: Delegation,
    kind: &str,
) -> bool {
    let scoped = cfg.for_api_key();
    let config = if crate::registry::dynamic::auth_kind(credential) == Some("apikey") {
        &scoped
    } else {
        cfg
    };
    let ctx = Ctx::new(
        executor,
        credential,
        (
            &req.model,
            req.resolved_model.as_ref(),
            req.execution_session.as_deref(),
        ),
        config,
        delegation,
    );
    tests::api_key_identity(&ctx, req, kind.starts_with("count_tokens"))
}
