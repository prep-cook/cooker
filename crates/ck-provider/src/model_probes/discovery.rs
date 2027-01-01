//! A provider list qualifies built-ins by ID. Only public main IDs can add models.

use super::{Credential, ProbeError, ProbedModels};
use crate::codex_request;
use crate::gostr::GoStr;
use crate::proxy::{self, GoHeaders};
use crate::registry::{ThinkingSupport, dynamic::Spec};
use crate::xai_auth::{CLI_CHAT_PROXY_BASE_URL, DEFAULT_API_BASE_URL};
use ck_config::Config;
use serde::Deserialize;

async fn get<T: serde::de::DeserializeOwned>(
    client: &wreq::Client,
    url: &str,
    headers: GoHeaders,
) -> Result<T, ProbeError> {
    const MAX_BYTES: usize = 8 << 20;
    let response = proxy::request_once(client, wreq::Method::GET, url, headers, None, None)
        .await
        .map_err(|_| ProbeError::Transient)?;
    match response.status {
        401 | 403 => return Err(ProbeError::AuthError),
        200..=299 => (),
        _ => return Err(ProbeError::Transient),
    }
    let bytes = proxy::read_all(response.body, MAX_BYTES + 1, false)
        .await
        .map_err(|_| ProbeError::Transient)?;
    if bytes.len() > MAX_BYTES {
        return Err(ProbeError::Transient);
    }
    serde_json::from_slice(&bytes).map_err(|_| ProbeError::Transient)
}

#[derive(Deserialize)]
struct CodexList {
    models: Vec<CodexModel>,
}

#[derive(Deserialize)]
struct CodexModel {
    slug: String,
    visibility: String,
    display_name: Option<String>,
    description: Option<String>,
    context_window: Option<i64>,
    max_context_window: Option<i64>,
    supported_reasoning_levels: Option<Vec<Level>>,
}

#[derive(Deserialize)]
struct Level {
    #[serde(alias = "value")]
    effort: String,
}

fn thinking(levels: Vec<Level>) -> ThinkingSupport {
    ThinkingSupport {
        levels: levels.into_iter().map(|level| level.effort).collect(),
        ..Default::default()
    }
}

pub(super) async fn codex(
    client: &wreq::Client,
    base: &str,
    credential: &Credential,
    cfg: &Config,
) -> Result<ProbedModels, ProbeError> {
    // The user agent's version would hide models with a higher minimum client version.
    const CLIENT_VERSION: &str = "99.99.99";
    let headers = codex_request::model_headers(credential, cfg);
    let url = format!("{base}/models?client_version={CLIENT_VERSION}");
    let rows: CodexList = get(client, &url, crate::codex::go_headers(&headers)).await?;
    let mut answer = ProbedModels {
        provider: "codex",
        ..Default::default()
    };
    for row in rows.models {
        let id = row.slug.trim();
        if id.is_empty() {
            return Err(ProbeError::Transient);
        }
        answer.available.insert(id.to_owned());
        if row.visibility != "list" {
            continue;
        }
        let thinking = row.supported_reasoning_levels.map(thinking);
        answer.listed.push(Spec {
            id: id.into(),
            object: "model".into(),
            owned_by: "openai".into(),
            kind: "openai".into(),
            display_name: row.display_name.unwrap_or_else(|| id.into()),
            description: row.description.unwrap_or_default(),
            context_length: row.context_window.or(row.max_context_window).unwrap_or_default(),
            explicit_thinking: thinking.is_some(),
            thinking,
            ..Default::default()
        });
    }
    if answer.available.is_empty() {
        return Err(ProbeError::Transient);
    }
    Ok(answer)
}

#[derive(Deserialize)]
struct XaiList {
    data: Vec<XaiModel>,
}

#[derive(Deserialize)]
struct XaiModel {
    id: Option<String>,
    model: Option<String>,
    aliases: Option<Vec<String>>,
    created: Option<i64>,
    owned_by: Option<String>,
    display_name: Option<String>,
    name: Option<String>,
    description: Option<String>,
    #[serde(alias = "context_window")]
    context_length: Option<i64>,
    reasoning_efforts: Option<Vec<Level>>,
    max_completion_tokens: Option<i64>,
    input_modalities: Option<Vec<String>>,
    output_modalities: Option<Vec<String>>,
}

pub(super) async fn xai(
    client: &wreq::Client,
    base: &str,
    credential: &Credential,
    token: &str,
) -> Result<ProbedModels, ProbeError> {
    let chat = matches!(base, DEFAULT_API_BASE_URL | CLI_CHAT_PROXY_BASE_URL).then_some(CLI_CHAT_PROXY_BASE_URL);
    let api = if chat.is_some() { DEFAULT_API_BASE_URL } else { base };
    xai_lists(client, credential, token, api, chat).await
}

// The API and chat directories form one answer. A partial refresh would drop working models.
pub(super) async fn xai_lists(
    client: &wreq::Client,
    credential: &Credential,
    token: &str,
    api: &str,
    chat: Option<&str>,
) -> Result<ProbedModels, ProbeError> {
    let mut answer = ProbedModels {
        provider: "xai",
        ..Default::default()
    };
    let mut positions = std::collections::HashMap::new();
    for (base, cli) in [(api, false)].into_iter().chain(chat.map(|url| (url, true))) {
        let headers = crate::xai::headers_for(credential, (token, false, ""), (&http::HeaderMap::new(), None), cli);
        let rows: XaiList = get(client, &format!("{base}/models"), headers).await?;
        if rows.data.is_empty() {
            return Err(ProbeError::Transient);
        }
        for row in rows.data {
            let id = row.model.or(row.id).ok_or(ProbeError::Transient)?;
            let id = id.trim();
            if id.is_empty() {
                return Err(ProbeError::Transient);
            }
            answer.available.insert(id.into());
            for alias in row.aliases.into_iter().flatten() {
                let alias = alias.trim();
                if !alias.is_empty() && !alias.go_eq_fold(id) {
                    answer.aliases.entry(alias.go_lower()).or_insert_with(|| id.to_owned());
                }
            }
            // A chat row can supply a name and limits for an ID already seen at the API.
            let index = *positions.entry(id.to_owned()).or_insert_with(|| {
                answer.listed.push(Spec {
                    id: id.into(),
                    object: "model".into(),
                    kind: "xai".into(),
                    owned_by: "xai".into(),
                    name: id.into(),
                    display_name: id.into(),
                    ..Default::default()
                });
                answer.listed.len() - 1
            });
            let model = &mut answer.listed[index];
            model.created = row.created.unwrap_or(model.created);
            model.context_length = row.context_length.unwrap_or(model.context_length);
            model.max_completion_tokens = row.max_completion_tokens.unwrap_or(model.max_completion_tokens);
            if let Some(owner) = row.owned_by {
                model.owned_by = owner;
            }
            if let Some(name) = row.display_name.or(row.name) {
                model.display_name = name;
            }
            if let Some(description) = row.description {
                model.description = description;
            }
            if let Some(levels) = row.reasoning_efforts {
                model.thinking = Some(thinking(levels));
            }
            if let Some(inputs) = row.input_modalities {
                model.supported_input_modalities = inputs;
            }
            if let Some(outputs) = row.output_modalities {
                model.supported_output_modalities = outputs;
            }
        }
    }
    Ok(answer)
}
