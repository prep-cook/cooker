//! `GET /admin/v0/server/latest-version` (Go config_basic.go).

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::extract::State;
use axum::response::Json;
use ck_provider::proxy::Proxy;
use serde::Serialize;

use super::Management;
use super::admin::AdminError;
use super::v0::Errors;

/// Public redirect endpoint, not the authenticated GitHub API.
pub const LATEST_RELEASE_URL: &str = "https://github.com/prep-cook/cooker/releases/latest";
const LATEST_RELEASE_USER_AGENT: &str = "cooker";
const RELEASE_CACHE_TTL: Duration = Duration::from_secs(12 * 60 * 60);

/// The newest released version.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct LatestVersion {
    /// Tag of the newest release, such as `v1.2.3`.
    latest_version: String,
}

/// Newest released version
///
/// Reads the newest release tag from the project's release page. A tag that was found is
/// answered again for 12 hours without another request.
#[utoipa::path(
    get,
    path = "/admin/v0/server/latest-version",
    operation_id = "getLatestVersion",
    tag = "server",
    responses(
        (status = 200, description = "The newest release.", body = LatestVersion,
            headers(("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 502, response = Errors),
    ),
)]
pub(crate) async fn latest_version(State(state): State<Arc<Management>>) -> Result<Json<LatestVersion>, AdminError> {
    // Explicit checks only. One HEAD, no redirects, cookies or GitHub/store tokens.
    // Cost: one lock per check; a timestamp and tag only after success. No idle work.
    let refuse = |status, code, detail: &str| AdminError::new(&state, status, code, detail);
    if state.update_check_disabled {
        let detail = "Update checks are disabled by CK_NO_UPDATE_CHECK=1.";
        return Err(refuse(503, "update_check_disabled", detail));
    }
    // The lock is held across the HEAD on purpose: concurrent clicks share one
    // request and its cached result instead of each reaching GitHub.
    let mut cache = state.latest_release.lock().await;
    if let Some((at, version)) = cache.as_ref()
        && release_cache_fresh(*at, SystemTime::now())
    {
        return Ok(Json(LatestVersion {
            latest_version: version.clone(),
        }));
    }
    // Fresh headers and no cookie jar: only proxy authentication belongs to the
    // transport. Never copy incoming headers or read token environment variables.
    let cfg = state.rt.config();
    let proxy = Proxy::parse(
        cfg.document
            .get("requests")
            .and_then(|r| r.get("proxy-url"))
            .and_then(serde_yaml_ng::Value::as_str)
            .unwrap_or_default(),
    );
    let client = match proxy
        .apply(wreq::Client::builder().redirect(wreq::redirect::Policy::none()), true)
        .and_then(wreq::ClientBuilder::build)
    {
        Ok(client) => client,
        Err(_) => return Err(refuse(502, "request_failed", "Could not create the release client.")),
    };
    let upstream = match client
        .head(state.latest_release_url.as_ref())
        .header("User-Agent", LATEST_RELEASE_USER_AGENT)
        .timeout(Duration::from_secs(10))
        .send()
        .await
    {
        Ok(u) => u,
        Err(_) => return Err(refuse(502, "request_failed", "Could not check the latest release.")),
    };
    if !upstream.status().is_redirection() {
        let detail = format!("status {}", upstream.status().as_u16());
        return Err(refuse(502, "unexpected_status", &detail));
    }
    let version = upstream
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("https://github.com/prep-cook/cooker/releases/tag/"))
        .filter(|v| {
            !v.is_empty() && v.len() <= 128 && v.bytes().all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
        });
    let Some(version) = version else {
        return Err(refuse(502, "invalid_response", "missing release version"));
    };
    *cache = Some((SystemTime::now(), version.to_owned()));
    Ok(Json(LatestVersion {
        latest_version: version.into(),
    }))
}

/// Fresh for under 12 hours of wall-clock time. A timestamp in the future (the clock
/// went backwards) counts as expired.
fn release_cache_fresh(at: SystemTime, now: SystemTime) -> bool {
    now.duration_since(at).is_ok_and(|age| age < RELEASE_CACHE_TTL)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use axum::response::IntoResponse as _;
    use serde_json::{Value, json};

    #[tokio::test]
    async fn release_cache_expires_after_twelve_hours() {
        let dir = std::env::temp_dir().join(format!("release-cache-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("auth")).unwrap();
        let config = ck_config::Config::parse("config-version: 8\n").unwrap();
        let rt = crate::testing::management_runtime(
            config,
            vec![],
            ck_provider::executors::Executors {
                claude: ck_provider::claude::ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
                codex: Default::default(),
                devices: Default::default(),
                openai: Default::default(),
                google: Default::default(),
            },
        );
        let state = Management::with_options(
            rt.clone(),
            Arc::new(crate::store::config_store::ConfigStore::memory_with(
                &ck_config::yaml_string(&rt.config().document).unwrap(),
            )),
            super::super::Options {
                latest_release_url: Some("http://127.0.0.1:0/latest".into()),
                update_check_disabled: Some(false),
                ..Default::default()
            },
        );
        let hours = |h: u64| Duration::from_secs(h * 60 * 60);
        let now = SystemTime::now();
        for (at, expected) in [
            (now - (hours(12) - Duration::from_secs(5)), StatusCode::OK),
            (now - hours(12), StatusCode::BAD_GATEWAY),
            (now - hours(13), StatusCode::BAD_GATEWAY),
            // A clock that went backwards: the cached time is in the future.
            (now + hours(1), StatusCode::BAD_GATEWAY),
        ] {
            *state.latest_release.lock().await = Some((at, "v1.2.3".into()));
            let response = latest_version(State(state.clone())).await.into_response();
            assert_eq!(response.status(), expected);
            if expected == StatusCode::OK {
                let body = axum::body::to_bytes(response.into_body(), 1024).await.unwrap();
                assert_eq!(
                    serde_json::from_slice::<Value>(&body).unwrap(),
                    json!({"latest_version":"v1.2.3"})
                );
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn release_cache_freshness_uses_wall_clock() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let ttl = RELEASE_CACHE_TTL;
        assert!(release_cache_fresh(at, at));
        assert!(release_cache_fresh(at, at + ttl - Duration::from_nanos(1)));
        assert!(!release_cache_fresh(at, at + ttl));
        assert!(!release_cache_fresh(at, at + ttl * 3));
        assert!(!release_cache_fresh(at, at - Duration::from_secs(1)));
    }
}
