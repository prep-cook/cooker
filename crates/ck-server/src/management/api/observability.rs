//! `GET /admin/v0/server/latest-version`.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::extract::State;
use axum::response::Json;
use ck_provider::proxy::Proxy;
use serde::{Deserialize, Serialize};

use super::Management;
use super::admin::AdminError;
use super::v0::Errors;

/// The public release list includes published pre-releases.
pub const LATEST_RELEASE_URL: &str = "https://api.github.com/repos/prep-cook/cooker/releases";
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
    let refuse = |status, code, detail: &str| AdminError::new(&state, status, code, detail);
    if state.update_check_disabled {
        let detail = "Update checks are disabled by CK_NO_UPDATE_CHECK=1.";
        return Err(refuse(503, "update_check_disabled", detail));
    }
    // Concurrent checks share the cached result instead of each fetching releases.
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
    let proxy = Proxy::parse(state.rt.config().proxy_url());
    let client = match proxy
        .apply(wreq::Client::builder().redirect(wreq::redirect::Policy::none()), true)
        .and_then(wreq::ClientBuilder::build)
    {
        Ok(client) => client,
        Err(_) => return Err(refuse(502, "request_failed", "Could not create the release client.")),
    };
    let version = tokio::time::timeout(Duration::from_secs(10), published_release(&state, &client))
        .await
        .map_err(|_| refuse(502, "request_failed", "Could not check the latest release."))??;
    *cache = Some((SystemTime::now(), version.clone()));
    Ok(Json(LatestVersion {
        latest_version: version,
    }))
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    published_at: Option<String>,
}

async fn published_release(state: &Management, client: &wreq::Client) -> Result<String, AdminError> {
    let invalid = || AdminError::new(state, 502, "invalid_response", "missing release version");
    let failed = || AdminError::new(state, 502, "request_failed", "Could not check the latest release.");
    let base = url::Url::parse(&state.latest_release_url).map_err(|_| failed())?;
    let mut latest = None;
    for page in 1.. {
        let mut url = base.clone();
        url.query_pairs_mut()
            .append_pair("per_page", "100")
            .append_pair("page", &page.to_string());
        let upstream = client
            .get(url.as_str())
            .header("User-Agent", LATEST_RELEASE_USER_AGENT)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .map_err(|_| failed())?;
        if !upstream.status().is_success() {
            let detail = format!("status {}", upstream.status().as_u16());
            return Err(AdminError::new(state, 502, "unexpected_status", &detail));
        }
        // Use the link only to detect another page, not to choose a destination.
        let more = upstream.headers().get_all("link").iter().any(|link| {
            link.to_str()
                .is_ok_and(|links| links.split(',').any(|link| link.trim_end().ends_with("; rel=\"next\"")))
        });
        let releases: Vec<Release> = upstream.json().await.map_err(|_| invalid())?;
        for release in releases.into_iter().filter(|release| !release.draft) {
            let Some(at) = release
                .published_at
                .as_deref()
                .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            else {
                continue;
            };
            if latest.as_ref().is_none_or(|(best, _)| at > *best) {
                latest = Some((at, release.tag_name));
            }
        }
        if !more {
            break;
        }
    }
    latest
        .map(|(_, tag)| tag)
        .filter(|tag| {
            !tag.is_empty() && tag.len() <= 128 && tag.bytes().all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
        })
        .ok_or_else(invalid)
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
    async fn first_run_picks_the_newest_published_release() {
        use axum::http::Uri;

        let answer = |uri: Uri| async move {
            match uri.query() {
                Some("per_page=100&page=1") => (
                    [("link", r#"<https://example.invalid/ignored>; rel="next""#)],
                    r#"[
                        {"tag_name":"v2.0.0-draft","draft":true,"published_at":"2026-05-03T00:00:00Z"},
                        {"tag_name":"v2.0.0-alpha.1","draft":false,"prerelease":true,"published_at":"2026-05-01T00:00:00Z"}
                    ]"#,
                ),
                Some("per_page=100&page=2") => (
                    [("link", r#"<https://example.invalid/ignored>; rel="prev""#)],
                    r#"[
                        {"tag_name":"v2.0.0-alpha.2","draft":false,"prerelease":true,"published_at":"2026-05-02T00:00:00Z"},
                        {"tag_name":"v1.0.0","draft":false,"prerelease":false,"published_at":"2026-04-01T00:00:00Z"}
                    ]"#,
                ),
                _ => panic!("unexpected release query: {uri}"),
            }
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/releases", listener.local_addr().unwrap());
        let app = axum::Router::new().route("/releases", axum::routing::get(answer));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config = "config-version: 8\n";
        let rt = crate::testing::runtime(config).await;
        let state = Management::with_options(
            rt,
            Arc::new(crate::store::config_store::ConfigStore::memory_with(config)),
            super::super::Options {
                latest_release_url: Some(url),
                update_check_disabled: Some(false),
                ..Default::default()
            },
        );
        let response = latest_version(State(state)).await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 1024).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"latest_version": "v2.0.0-alpha.2"})
        );
    }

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
                &serde_yaml_ng::to_string(&rt.config().document).unwrap(),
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
