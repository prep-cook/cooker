//! What a stand-in provider asks of a token request before it grants anything.

use std::collections::HashMap;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest as _, Sha256};

/// What the request trades for tokens.
#[derive(Clone, Copy)]
pub enum Proof<'a> {
    /// The device code the stand-in issued.
    DeviceCode(&'a str),
    /// The code the sign-in page sent back, and the `code_challenge` the page was opened with.
    Code(&'a str, Option<&'a str>),
}

/// The `code_challenge` of `verifier`.
pub fn challenge_of(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Whether `body`, a form or a JSON object, is the request that `provider`'s sign-in makes
/// for its tokens.
pub fn is_token_request(provider: &str, proof: Proof<'_>, body: &[u8]) -> bool {
    let sent: HashMap<String, String> =
        serde_json::from_slice(body).unwrap_or_else(|_| url::form_urlencoded::parse(body).into_owned().collect());
    let is = |name: &str, value: &str| sent.get(name).is_some_and(|sent| sent == value);
    let client = match provider {
        "antigravity" => Some(ck_provider::antigravity_auth::CLIENT_ID),
        "claude" => Some(ck_provider::oauth::CLIENT_ID),
        "codex" => Some(ck_provider::codex_oauth::CLIENT_ID),
        "copilot" => Some("Iv1.b507a08c87ecfe98"),
        "devin" => None,
        "kimi" | "kimi-ai" => Some(ck_provider::kimi_auth::CLIENT_ID),
        "meta" => Some(ck_provider::meta_auth::CLIENT_ID),
        "xai" => Some(ck_provider::xai_auth::CLIENT_ID),
        other => panic!("no token request is known for {other}"),
    };
    let granted = match proof {
        Proof::DeviceCode(code) => {
            is("grant_type", "urn:ietf:params:oauth:grant-type:device_code") && is("device_code", code)
        }
        // Devin's exchange names no grant, and Antigravity's page carries no challenge.
        Proof::Code(code, challenge) => {
            let grant = provider == "devin" || is("grant_type", "authorization_code");
            let verified = provider == "antigravity"
                || sent
                    .get("code_verifier")
                    .is_some_and(|verifier| challenge == Some(challenge_of(verifier).as_str()));
            grant && is("code", code) && verified
        }
    };
    granted && client.is_none_or(|id| is("client_id", id))
}
