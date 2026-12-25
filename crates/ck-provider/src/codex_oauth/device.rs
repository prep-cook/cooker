//! Device code request and polling.

use super::*;

impl CodexOAuth {
    /// Requests a device code (`requestCodexDeviceUserCode`).
    pub async fn device_code(&self) -> Result<DeviceCode, ExecError> {
        let body = serde_json::to_vec(&json!({ "client_id": CLIENT_ID })).expect("static JSON");
        let (status, body) = self.post(&self.device_usercode_url, "application/json", body).await?;
        if !(200..300).contains(&status) {
            if status == 404 {
                return Err(oauth_error(
                    502,
                    &format!("codex device endpoint is unavailable (status {status})"),
                ));
            }
            return Err(oauth_error(
                502,
                &format!("codex device code request failed with status {status}"),
            ));
        }
        #[derive(Deserialize)]
        struct Raw {
            #[serde(default)]
            device_auth_id: Option<String>,
            #[serde(default)]
            user_code: Option<String>,
            #[serde(default)]
            usercode: Option<String>,
            #[serde(default)]
            interval: Option<Value>,
        }
        let raw: Raw = serde_json::from_slice(&body)
            .map_err(|_| oauth_error(502, "failed to decode codex device code response"))?;
        let user_code = raw
            .user_code
            .filter(|s| !s.trim().is_empty())
            .or(raw.usercode)
            .unwrap_or_default()
            .trim()
            .to_owned();
        let device_auth_id = raw.device_auth_id.unwrap_or_default().trim().to_owned();
        if user_code.is_empty() || device_auth_id.is_empty() {
            return Err(oauth_error(502, "codex device flow did not return required fields"));
        }
        let seconds = match raw.interval {
            Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
            Some(Value::Number(n)) => n.as_u64(),
            _ => None,
        }
        .filter(|s| *s > 0)
        .unwrap_or(5);
        Ok(DeviceCode {
            device_auth_id,
            user_code,
            interval: Duration::from_secs(seconds),
        })
    }

    /// Polls until the user approves (`pollCodexDeviceToken`), then exchanges the code.
    pub async fn device_poll(&self, code: &DeviceCode, deadline: Duration) -> Result<Tokens, ExecError> {
        let started = Instant::now();
        let body = serde_json::to_vec(&json!({
            "device_auth_id": code.device_auth_id,
            "user_code": code.user_code,
        }))
        .expect("strings serialize");
        loop {
            if started.elapsed() > deadline {
                return Err(oauth_error(
                    408,
                    "codex device authentication timed out after 15 minutes",
                ));
            }
            let (status, response) = self
                .post(&self.device_token_url, "application/json", body.clone())
                .await?;
            match status {
                200..=299 => {
                    let value: Value = serde_json::from_slice(&response)
                        .map_err(|_| oauth_error(502, "failed to decode codex device token response"))?;
                    let field = |k: &str| value[k].as_str().unwrap_or_default().trim().to_owned();
                    let (auth_code, verifier) = (field("authorization_code"), field("code_verifier"));
                    if auth_code.is_empty() || verifier.is_empty() || field("code_challenge").is_empty() {
                        return Err(oauth_error(
                            502,
                            "codex device flow token response missing required fields",
                        ));
                    }
                    return self.exchange(&auth_code, DEVICE_REDIRECT_URI, &verifier).await;
                }
                403 | 404 => tokio::time::sleep(code.interval).await,
                _ => {
                    return Err(oauth_error(
                        502,
                        &format!("codex device token polling failed with status {status}"),
                    ));
                }
            }
        }
    }
}

pub struct DeviceCode {
    pub device_auth_id: String,
    pub user_code: String,
    pub interval: Duration,
}
