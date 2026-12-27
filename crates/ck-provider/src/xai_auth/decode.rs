//! OAuth response fields used by discovery, device authorization and token exchange.

use serde::{Deserialize, de::DeserializeOwned};

use super::{ExecError, auth_error};

pub(super) fn decode<T: DeserializeOwned + Default>(body: &[u8], error: &str) -> Result<T, ExecError> {
    // Accept an object or null, not the positional arrays a struct can also decode from.
    if matches!(
        body.iter().copied().find(|b| !b.is_ascii_whitespace()),
        Some(b'{' | b'n')
    ) && let Ok(value) = serde_json::from_slice::<Option<T>>(body)
    {
        return Ok(value.unwrap_or_default());
    }
    Err(auth_error(502, error))
}

#[derive(Default, Deserialize)]
pub(super) struct DiscoveryReply {
    pub device_authorization_endpoint: Option<String>,
    pub token_endpoint: Option<String>,
}

#[derive(Default, Deserialize)]
pub(super) struct DeviceReply {
    pub device_code: Option<String>,
    pub user_code: Option<String>,
    pub verification_uri: Option<String>,
    pub verification_uri_complete: Option<String>,
    pub expires_in: Option<i64>,
    pub interval: Option<i64>,
}

#[derive(Default, Deserialize)]
pub(super) struct Tokens {
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    pub id_token: Option<String>,
    pub token_type: Option<String>,
    pub expires_in: Option<i64>,
}

#[derive(Default, Deserialize)]
pub(super) struct TokenReply {
    pub error: Option<String>,
    pub error_description: Option<String>,
    #[serde(flatten)]
    pub tokens: Tokens,
}
