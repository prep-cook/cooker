//! A recorded call's inputs: the upstream's replies, the credential and the request.

use super::super::tests;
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
        group_prices: None,
        revision: 0,
    }
}

/// Whether another protocol's client sent the request or reads the answer. The executor gets
/// such a request as an encoded Messages body, which Go's recording does not hold.
pub(in crate::claude) fn foreign(record: &Value) -> bool {
    let other = |name: &str| {
        let format = record["options"][name].as_str().and_then(Format::parse);
        format.is_some_and(|format| format != Format::Claude)
    };
    other("source_format") || other("response_format")
}

pub(super) fn recorded_request(record: &Value) -> ClientRequest {
    let request = &record["request"];
    let metadata = &record["options"]["metadata"];
    let payload = Bytes::from(bytes(&request["payload"]));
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
    ClientRequest {
        count: kind.starts_with("count_tokens"),
        requested_model: metadata["requested_model"].as_str().unwrap_or(&model).to_owned(),
        model,
        body: payload,
        stream: kind == "execute_stream",
        session,
        execution_session: execution,
        derived_session: None,
        request_path: metadata["request_path"].as_str().unwrap_or_default().to_owned(),
        resolved_model: resolved(&request["metadata"]),
        usage: Default::default(),
        headers,
        principal: record["caller"].as_str().unwrap_or_default().to_owned(),
    }
}

/// Whether Rust sends this API-key request as `cooker`.
pub(super) fn sends_as_cooker(
    executor: &ClaudeExecutor,
    credential: &Credential,
    cfg: &Config,
    req: &ClientRequest,
) -> bool {
    let config = if crate::registry::dynamic::auth_kind(credential) == Some("apikey") {
        cfg.for_api_key()
    } else {
        cfg
    };
    tests::api_key_identity(&req.ctx(executor, credential, config), req)
}
