//! ID token and access token claims.

use super::*;

/// The JWT claims Go reads from a Codex ID token (`codex.JWTClaims`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Claims {
    pub email: String,
    pub account_id: String,
    /// Raw `chatgpt_plan_type`; see [`Claims::plan_type`].
    pub plan: String,
}

impl Claims {
    /// `GetPlanType`: trimmed plan or `free`.
    pub fn plan_type(&self) -> String {
        match self.plan.trim() {
            "" => DEFAULT_PLAN.into(),
            plan => plan.into(),
        }
    }
}

/// `codex.ParseJWTToken`: payload only, no signature check. Go unmarshals into a typed
/// struct, so a claim with the wrong JSON type rejects the whole token.
// ponytail: Go's case-insensitive key matching is not reproduced; real tokens use exact keys.
pub fn parse_jwt(token: &str) -> Option<Claims> {
    #[derive(Deserialize, Default)]
    #[serde(default)]
    #[allow(dead_code)]
    struct Org {
        id: Option<String>,
        is_default: Option<bool>,
        role: Option<String>,
        title: Option<String>,
    }
    #[derive(Deserialize, Default)]
    #[serde(default)]
    #[allow(dead_code)]
    struct AuthInfo {
        chatgpt_account_id: Option<String>,
        chatgpt_plan_type: Option<String>,
        chatgpt_subscription_last_checked: Option<String>,
        chatgpt_user_id: Option<String>,
        groups: Option<Vec<Value>>,
        organizations: Option<Vec<Org>>,
        user_id: Option<String>,
    }
    #[derive(Deserialize, Default)]
    #[serde(default)]
    #[allow(dead_code)]
    struct Raw {
        at_hash: Option<String>,
        aud: Option<Vec<String>>,
        auth_provider: Option<String>,
        auth_time: Option<i64>,
        email: Option<String>,
        email_verified: Option<bool>,
        exp: Option<i64>,
        #[serde(rename = "https://api.openai.com/auth")]
        auth: Option<AuthInfo>,
        iat: Option<i64>,
        iss: Option<String>,
        jti: Option<String>,
        rat: Option<i64>,
        sid: Option<String>,
        sub: Option<String>,
    }
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let payload = jwt_engine().decode(parts[1]).ok()?;
    let raw: Raw = serde_json::from_slice(&payload).ok()?;
    if let Some(checked) = raw
        .auth
        .as_ref()
        .and_then(|a| a.chatgpt_subscription_last_checked.as_deref())
        && DateTime::parse_from_rfc3339(checked).is_err()
    {
        return None;
    }
    let auth = raw.auth.unwrap_or_default();
    Some(Claims {
        email: raw.email.unwrap_or_default(),
        account_id: auth.chatgpt_account_id.unwrap_or_default(),
        plan: auth.chatgpt_plan_type.unwrap_or_default(),
    })
}

fn jwt_engine() -> GeneralPurpose {
    GeneralPurpose::new(
        &base64::alphabet::URL_SAFE,
        GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
    )
}

/// The `exp` claim of a JWT access token (`parseJWTExp`).
pub(crate) fn jwt_exp(token: &str) -> Option<DateTime<Utc>> {
    let parts: Vec<&str> = token.trim().split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let payload = jwt_engine().decode(parts[1]).ok()?;
    let claims: Value = serde_json::from_slice(&payload).ok()?;
    let exp = match &claims["exp"] {
        Value::Number(n) => n.as_f64().map(|f| f as i64)?,
        Value::String(s) => s.trim().parse().ok()?,
        _ => return None,
    };
    if exp <= 0 {
        return None;
    }
    // normaliseUnix: millisecond timestamps are scaled down.
    let secs = if exp > 1_000_000_000_000 { exp / 1000 } else { exp };
    DateTime::from_timestamp(secs, 0)
}

/// Go `time.Now().Format(time.RFC3339)`: local offset, `Z` for UTC.
pub(super) fn rfc3339(time: DateTime<Local>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Secs, true)
}
