//! Model directories on the API origins that issue the keys.

use std::collections::HashSet;

use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use url::Url;

use super::discovery::get;
use super::{Credential, ProbeError, ProbedModels, is_api_key};
use crate::meta_auth::DEFAULT_API_BASE_URL;
use crate::proxy::GoHeaders;
use crate::registry::{ThinkingSupport, dynamic::Spec};

const OPENAI_ORIGIN: &str = "https://api.openai.com";

#[derive(Clone, Copy)]
pub(crate) enum Directory {
    Claude,
    OpenAi { responses: bool },
    Gemini,
    Meta,
}

impl Directory {
    pub(crate) fn for_key(c: &Credential) -> Option<Self> {
        if c.metadata.contains_key("models") {
            return None;
        }
        if c.provider == crate::meta::PROVIDER {
            let (base, key) = crate::meta::credential_parts(c);
            return (!key.is_empty() && base.strip_suffix('/').unwrap_or(base) == DEFAULT_API_BASE_URL)
                .then_some(Self::Meta);
        }
        if !is_api_key(c) || !c.attributes.contains_key("api_key") {
            return None;
        }
        let directory = match c.provider.as_str() {
            "claude" => Self::Claude,
            "gemini" => Self::Gemini,
            "codex" => Self::OpenAi { responses: true },
            _ if matches!(&c.source, crate::credential::Source::Config { section, .. } if section == "openai-compatibility") => {
                Self::OpenAi { responses: false }
            }
            _ => return None,
        };
        directory
            .matches_base(c.attributes.get("base_url").map_or("", String::as_str))
            .then_some(directory)
    }

    pub(crate) fn matches_base(self, base: &str) -> bool {
        let base = base.trim().trim_end_matches('/');
        let path = if matches!(self, Self::OpenAi { .. }) { "/v1" } else { "" };
        (base.is_empty() && path.is_empty())
            || base.strip_suffix(path).is_some_and(|base| {
                base.strip_suffix(":443")
                    .unwrap_or(base)
                    .eq_ignore_ascii_case(self.base_url())
            })
    }

    pub(crate) fn provider(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::OpenAi { .. } => "openai",
            Self::Gemini => "gemini",
            Self::Meta => crate::meta::PROVIDER,
        }
    }

    pub(super) fn base_url(self) -> &'static str {
        match self {
            Self::Claude => crate::claude::DEFAULT_BASE_URL,
            Self::OpenAi { .. } => OPENAI_ORIGIN,
            Self::Gemini => crate::gemini::DEFAULT_BASE_URL,
            Self::Meta => DEFAULT_API_BASE_URL,
        }
    }

    pub(super) fn key(self, c: &Credential) -> Option<&str> {
        match self {
            Self::Meta => Some(crate::meta::credential_parts(c).1),
            _ => c.attributes.get("api_key").map(String::as_str),
        }
    }

    pub(super) async fn probe(self, client: &wreq::Client, base: &str, key: &str) -> Result<ProbedModels, ProbeError> {
        let mut headers = GoHeaders::new();
        let mut answer = ProbedModels {
            provider: self.provider(),
            ..Default::default()
        };
        let readable = match self {
            Self::Claude => {
                headers.set("x-api-key", key);
                headers.set("anthropic-version", "2023-06-01");
                claude(client, base, headers, &mut answer).await?
            }
            Self::OpenAi { responses } => {
                headers.set("authorization", format!("Bearer {key}"));
                openai(client, base, headers, &mut answer, responses).await?
            }
            Self::Gemini => {
                headers.set("x-goog-api-key", key);
                gemini(client, base, headers, &mut answer).await?
            }
            Self::Meta => {
                headers.set("authorization", format!("Bearer {key}"));
                meta(client, base, headers, &mut answer).await?
            }
        };
        readable.then_some(answer).ok_or(ProbeError::NoReadableEntries)
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
}

fn public_name(id: &str) -> bool {
    !id.split(['-', '_', '.'])
        .any(|part| matches!(part, "test" | "testing" | "internal"))
        && !id.split_once("-preview-").is_some_and(|(_, date)| {
            date.bytes().any(|b| b.is_ascii_digit()) && date.bytes().all(|b| b.is_ascii_digit() || b == b'-')
        })
}

fn page_url(origin: &str, path: &str, cursor: Option<(&str, &str)>) -> Result<Url, ProbeError> {
    let mut url = Url::parse(&format!("{origin}{path}")).map_err(|_| ProbeError::Pagination)?;
    if let Some((name, value)) = cursor {
        url.query_pairs_mut().append_pair(name, value);
    }
    Ok(url)
}

fn advance(seen: &mut HashSet<String>, cursor: &str) -> Result<(), ProbeError> {
    if cursor.is_empty() || !seen.insert(cursor.into()) {
        return Err(ProbeError::Pagination);
    }
    Ok(())
}

#[derive(Deserialize)]
struct ClaudeList {
    data: Vec<Box<RawValue>>,
    has_more: bool,
    last_id: Option<String>,
}

#[derive(Deserialize)]
struct ClaudeModel {
    id: String,
    display_name: Option<String>,
    max_input_tokens: Option<i64>,
    max_tokens: Option<i64>,
    capabilities: Option<ClaudeCapabilities>,
}

#[derive(Deserialize)]
struct ClaudeCapabilities {
    effort: Option<Value>,
    thinking: Option<Value>,
}

fn supported(value: &Value) -> Option<bool> {
    value.as_bool().or_else(|| value.get("supported")?.as_bool())
}

fn supports(value: &Value, key: &str) -> bool {
    value.get(key).and_then(supported) == Some(true)
}

fn claude_thinking(c: ClaudeCapabilities) -> Option<ThinkingSupport> {
    let mut support = ThinkingSupport::default();
    if let Some(effort) = c.effort.filter(|v| supported(v) != Some(false)) {
        support.levels = ["low", "medium", "high", "xhigh", "max"]
            .into_iter()
            .filter(|level| supports(&effort, level))
            .map(str::to_owned)
            .collect();
    }
    if let Some(thinking) = c.thinking.filter(|v| supported(v) != Some(false))
        && let Some(types) = thinking.get("types")
    {
        if supports(types, "enabled") {
            // The protocol requires at least 1024 tokens for a manual budget.
            support.min = 1024;
        }
        support.dynamic_allowed = supports(types, "adaptive");
        support.zero_allowed = supports(types, "disabled");
    }
    (support != ThinkingSupport::default()).then_some(support)
}

fn rows<T: serde::de::DeserializeOwned>(raw: Vec<Box<RawValue>>) -> impl Iterator<Item = T> {
    raw.into_iter().filter_map(|row| serde_json::from_str(row.get()).ok())
}

async fn claude(
    client: &wreq::Client,
    origin: &str,
    headers: GoHeaders,
    answer: &mut ProbedModels,
) -> Result<bool, ProbeError> {
    let mut readable = false;
    let mut cursor = None;
    let mut seen = HashSet::new();
    loop {
        let url = page_url(
            origin,
            "/v1/models?limit=1000",
            cursor.as_deref().map(|id| ("after_id", id)),
        )?;
        let page: ClaudeList = get(client, url.as_str(), headers.clone()).await?;
        for row in rows::<ClaudeModel>(page.data).filter(|row| valid_id(&row.id)) {
            readable = true;
            if !row.id.starts_with("claude-") || !public_name(&row.id) {
                continue;
            }
            let thinking = row.capabilities.and_then(claude_thinking);
            answer.listed.push(Spec {
                display_name: row.display_name.unwrap_or_else(|| row.id.clone()),
                id: row.id,
                object: "model".into(),
                owned_by: "anthropic".into(),
                kind: "claude".into(),
                context_length: row.max_input_tokens.unwrap_or_default(),
                max_completion_tokens: row.max_tokens.unwrap_or_default(),
                explicit_thinking: thinking.is_some(),
                thinking,
                ..Default::default()
            });
        }
        if !page.has_more {
            return Ok(readable);
        }
        let last = page.last_id.ok_or(ProbeError::Pagination)?;
        advance(&mut seen, &last)?;
        cursor = Some(last);
    }
}

#[derive(Deserialize)]
struct ModelList {
    data: Vec<Box<RawValue>>,
}

#[derive(Deserialize)]
struct ModelRow {
    id: String,
    created: Option<i64>,
    owned_by: Option<String>,
}

impl ModelRow {
    fn into_spec(self, provider: &str) -> Spec {
        Spec {
            display_name: self.id.clone(),
            id: self.id,
            object: "model".into(),
            owned_by: self.owned_by.unwrap_or_else(|| provider.into()),
            kind: provider.into(),
            created: self.created.unwrap_or_default(),
            ..Default::default()
        }
    }
}

fn openai_chat(id: &str) -> bool {
    (id.starts_with("gpt-")
        || id.starts_with("chatgpt-")
        || id
            .strip_prefix('o')
            .is_some_and(|s| s.starts_with(|c: char| c.is_ascii_digit())))
        && !id.split('-').any(|part| {
            matches!(
                part,
                "audio"
                    | "realtime"
                    | "transcribe"
                    | "tts"
                    | "embedding"
                    | "moderation"
                    | "search"
                    | "instruct"
                    | "image"
            )
        })
}

fn openai_snapshot(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() > 11
        && bytes[bytes.len() - 11..].iter().enumerate().all(|(i, c)| {
            if matches!(i, 0 | 5 | 8) {
                *c == b'-'
            } else {
                c.is_ascii_digit()
            }
        })
}

async fn openai(
    client: &wreq::Client,
    origin: &str,
    headers: GoHeaders,
    answer: &mut ProbedModels,
    responses: bool,
) -> Result<bool, ProbeError> {
    let mut readable = false;
    let page: ModelList = get(client, &format!("{origin}/v1/models"), headers).await?;
    for row in rows::<ModelRow>(page.data).filter(|row| valid_id(&row.id)) {
        readable = true;
        if responses && crate::codex_images::MODELS.iter().any(|(id, _)| *id == row.id) {
            answer.available.insert(row.id);
        } else if public_name(&row.id)
            && openai_chat(&row.id)
            && !openai_snapshot(&row.id)
            && (responses || !row.id.split('-').any(|part| matches!(part, "codex" | "pro")))
        {
            answer.listed.push(row.into_spec("openai"));
        }
    }
    Ok(readable)
}

fn meta_chat(id: &str) -> bool {
    id.strip_prefix("muse-").is_some_and(|name| {
        !name.is_empty()
            && !name
                .split(['-', '_', '.'])
                .any(|part| matches!(part, "image" | "video" | "voice" | "realtime" | "transcribe"))
    })
}

async fn meta(
    client: &wreq::Client,
    base: &str,
    headers: GoHeaders,
    answer: &mut ProbedModels,
) -> Result<bool, ProbeError> {
    let page: ModelList = get(client, &format!("{base}/models"), headers).await?;
    for row in rows::<ModelRow>(page.data).filter(|row| valid_id(&row.id)) {
        if meta_chat(&row.id) {
            answer.listed.push(row.into_spec(crate::meta::PROVIDER));
        } else {
            answer.available.insert(row.id);
        }
    }
    Ok(!answer.listed.is_empty() || !answer.available.is_empty())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiList {
    models: Vec<Box<RawValue>>,
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiModel {
    name: String,
    version: Option<String>,
    display_name: Option<String>,
    description: Option<String>,
    input_token_limit: Option<i64>,
    output_token_limit: Option<i64>,
    supported_generation_methods: Vec<String>,
}

pub(crate) fn gemini_chat(id: &str) -> bool {
    (id.starts_with("gemini-") || id.starts_with("gemma-"))
        && public_name(id)
        && !id.split(['-', '_', '.']).any(|part| {
            matches!(
                part,
                "tts"
                    | "transcribe"
                    | "live"
                    | "audio"
                    | "embedding"
                    | "robotics"
                    | "computer"
                    | "customtools"
                    | "latest"
            )
        })
}

async fn gemini(
    client: &wreq::Client,
    origin: &str,
    headers: GoHeaders,
    answer: &mut ProbedModels,
) -> Result<bool, ProbeError> {
    let mut readable = false;
    let mut cursor = None;
    let mut seen = HashSet::new();
    loop {
        let url = page_url(
            origin,
            "/v1beta/models?pageSize=1000",
            cursor.as_deref().map(|t| ("pageToken", t)),
        )?;
        let page: GeminiList = get(client, url.as_str(), headers.clone()).await?;
        for row in rows::<GeminiModel>(page.models) {
            let Some(id) = row.name.strip_prefix("models/").filter(|id| valid_id(id)) else {
                continue;
            };
            readable = true;
            if !row
                .supported_generation_methods
                .iter()
                .any(|m| matches!(m.as_str(), "generateContent" | "streamGenerateContent"))
            {
                continue;
            }
            answer.listed.push(Spec {
                id: id.into(),
                display_name: row.display_name.unwrap_or_else(|| id.into()),
                name: row.name,
                version: row.version.unwrap_or_default(),
                description: row.description.unwrap_or_default(),
                object: "model".into(),
                owned_by: "google".into(),
                kind: "gemini".into(),
                input_token_limit: row.input_token_limit.unwrap_or_default(),
                output_token_limit: row.output_token_limit.unwrap_or_default(),
                supported_generation_methods: row.supported_generation_methods,
                ..Default::default()
            });
        }
        let Some(next) = page.next_page_token.filter(|t| !t.is_empty()) else {
            return Ok(readable);
        };
        advance(&mut seen, &next)?;
        cursor = Some(next);
    }
}
