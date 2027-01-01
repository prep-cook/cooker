//! Quota reports read from the providers that do not attach limits to inference responses.

use std::time::Duration;

use futures_util::StreamExt;
use serde_json::Value;

#[path = "antigravity/quota.rs"]
mod antigravity;
#[path = "kimi/quota.rs"]
mod kimi;
#[path = "xai/quota.rs"]
mod xai;

const MAX_BODY: usize = 1 << 20;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reader {
    Antigravity,
    Xai,
    Kimi,
    KimiAi,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    TokenRefused,
    VerificationRequired(Option<String>),
    ProviderStatus(u16),
    ProbeFailed,
    RequestFailed,
}

#[derive(Default)]
pub struct Reading {
    pub plan: Option<String>,
    pub groups: Vec<Group>,
}

#[derive(Default)]
pub struct Group {
    pub name: Option<String>,
    pub buckets: Vec<Bucket>,
}

#[derive(Default)]
pub struct Bucket {
    pub id: String,
    pub name: Option<String>,
    pub window: Option<String>,
    pub remaining_fraction: Option<f64>,
    pub reset_time: Option<String>,
    pub spent: Option<f64>,
    pub limit: Option<f64>,
    pub currency: Option<&'static str>,
}

impl Reader {
    pub fn for_credential(credential: &crate::credential::Credential) -> Option<Self> {
        let reader = match credential.provider.as_str() {
            "antigravity" => Self::Antigravity,
            "xai" => Self::Xai,
            "kimi" => Self::Kimi,
            "kimi-ai" => Self::KimiAi,
            _ => return None,
        };
        (crate::registry::dynamic::auth_kind(credential) == Some("oauth")).then_some(reader)
    }

    pub async fn read(self, client: &wreq::Client, token: &str) -> Result<Reading, Failure> {
        let ask = |request| self.ask(client, token, request);
        match self {
            Self::Antigravity => antigravity::read(ask).await,
            Self::Xai => xai::read(ask).await,
            Self::Kimi | Self::KimiAi => kimi::read(self == Self::KimiAi, ask).await,
        }
    }

    async fn ask(self, client: &wreq::Client, token: &str, request: Request) -> Answer {
        let method = if request.body.is_some() {
            http::Method::POST
        } else {
            http::Method::GET
        };
        // A redirect must not send a token to a host outside the reader's fixed URLs.
        let mut outgoing = client
            .request(method, request.url)
            .redirect(wreq::redirect::Policy::none())
            .bearer_auth(token);
        for (name, value) in request.headers {
            outgoing = outgoing.header(name, value);
        }
        if let Some(body) = request.body {
            outgoing = outgoing.body(body.to_string());
        }
        tokio::time::timeout(REQUEST_TIMEOUT, async {
            let answer = outgoing.send().await.map_err(|_| Failure::RequestFailed)?;
            let status = answer.status().as_u16();
            let body = bounded(answer.bytes_stream()).await;
            if !(200..300).contains(&status) {
                let mut failure = self.refusal(status, body.as_deref().unwrap_or_default());
                if let Failure::VerificationRequired(link) = &mut failure {
                    // A verification URL may carry a challenge, but not the access token or an email address.
                    *link = link.take().filter(|url| {
                        !url.contains(token)
                            && !url.contains('@')
                            && !url.contains("%40")
                            && !ck_config::sensitive::found(url)
                    });
                }
                return Err(failure);
            }
            let value: Value = serde_json::from_slice(&body?).map_err(|_| Failure::ProbeFailed)?;
            value.is_object().then_some(value).ok_or(Failure::ProbeFailed)
        })
        .await
        .unwrap_or(Err(Failure::RequestFailed))
    }

    fn refusal(self, status: u16, body: &[u8]) -> Failure {
        if status == 403
            && self == Self::Antigravity
            && let Some(link) = antigravity::verification(body)
        {
            return Failure::VerificationRequired(link);
        }
        if status == 401 || (status == 403 && (self != Self::Xai || xai::token_refusal(body))) {
            Failure::TokenRefused
        } else {
            Failure::ProviderStatus(status)
        }
    }
}

async fn bounded<E>(chunks: impl futures_util::Stream<Item = Result<bytes::Bytes, E>>) -> Result<Vec<u8>, Failure> {
    let mut chunks = std::pin::pin!(chunks);
    let mut body = Vec::new();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|_| Failure::RequestFailed)?;
        if chunk.len() > MAX_BODY - body.len() {
            return Err(Failure::ProbeFailed);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

struct Request {
    url: &'static str,
    headers: Vec<(&'static str, String)>,
    body: Option<Value>,
}

type Answer = Result<Value, Failure>;

fn text(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|text| !text.is_empty())
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn window(word: &str) -> &str {
    match word {
        "5h" => "five_hour",
        "7d" | "seven_day" => "weekly",
        _ => word,
    }
}

#[cfg(test)]
mod tests;
