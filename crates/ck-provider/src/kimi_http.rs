//! Helpers shared by the Kimi, Meta and Devin executors: Go runtime facts, per-credential
//! custom headers and Go's credential expiry rules. Clients and Go net/http wire
//! behaviour live in crate::proxy.
//!
//! ponytail: provider-neutral (custom headers, refresh timing); hoist
//! when the shared executor helpers land. TLS is wreq's default profile, not Go
//! crypto/tls; these upstreams are not known to fingerprint ClientHello.

use crate::credential::Credential;
use crate::exec::{ExecError, FailureScope};
use chrono::{DateTime, SecondsFormat, TimeZone, Utc};
use serde_json::Value;

/// Go `runtime.GOOS`.
pub(crate) fn go_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    }
}

/// Go `runtime.GOARCH`.
pub(crate) fn go_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        "powerpc64" => "ppc64",
        other => other,
    }
}

/// Go `os.Hostname()`, or `None` when it fails.
pub(crate) fn hostname() -> Option<String> {
    #[cfg(target_os = "linux")]
    if let Ok(name) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
        let name = name.trim_end_matches('\n');
        if !name.is_empty() {
            return Some(name.to_owned());
        }
    }
    platform_hostname()
}

#[cfg(unix)]
fn platform_hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most buf.len() bytes into the provided buffer.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    Some(String::from_utf8_lossy(&buf[..end]).into_owned())
}

/// Go's Windows `os.Hostname`: `GetComputerNameExW(ComputerNamePhysicalDnsHostname)`,
/// growing the buffer while the call answers `ERROR_MORE_DATA` with a larger size.
#[cfg(windows)]
fn platform_hostname() -> Option<String> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetComputerNameExW(name_type: i32, buffer: *mut u16, size: *mut u32) -> i32;
        fn GetLastError() -> u32;
    }
    const COMPUTER_NAME_PHYSICAL_DNS_HOSTNAME: i32 = 5;
    const ERROR_MORE_DATA: u32 = 234;
    let mut n: u32 = 64;
    loop {
        let mut buf = vec![0u16; n as usize];
        // SAFETY: `buf` holds `n` UTF-16 units; the call writes at most that many and
        // stores the written (or required) length in `n`.
        let ok = unsafe { GetComputerNameExW(COMPUTER_NAME_PHYSICAL_DNS_HOSTNAME, buf.as_mut_ptr(), &mut n) };
        if ok != 0 {
            buf.truncate(n as usize);
            // syscall.UTF16ToString: up to the first NUL, invalid surrogates as U+FFFD.
            let end = buf.iter().position(|&u| u == 0).unwrap_or(buf.len());
            return Some(String::from_utf16_lossy(&buf[..end]));
        }
        // SAFETY: no preconditions.
        if unsafe { GetLastError() } != ERROR_MORE_DATA || n as usize <= buf.len() {
            return None;
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn platform_hostname() -> Option<String> {
    None
}

/// `util.ApplyCustomHeadersFromAttrs` through crate::headers, with Go's
/// `$CPA-SESSION-ID`: the canonical session bound to the request (`req.session`).
pub(crate) fn credential_headers(
    credential: &Credential,
    req: &crate::exec::ExecRequest,
    _original: &[u8],
) -> Vec<(String, String)> {
    client_headers(credential, &req.headers, req.session.as_deref())
}

/// [`credential_headers`] from the client's request headers and canonical session.
pub(crate) fn client_headers(
    credential: &Credential,
    client: &http::HeaderMap,
    session: Option<&str>,
) -> Vec<(String, String)> {
    let session = crate::session::cpa_session_id(session);
    crate::headers::custom_headers(&credential.attributes, client, session.as_deref())
}

/// Version reported where Go sends `buildinfo.Version`.
pub(crate) const BUILD_VERSION: &str = env!("CARGO_PKG_VERSION");

pub(crate) async fn status_error(upstream: crate::proxy::Upstream) -> ExecError {
    let body = crate::proxy::read_all(upstream.body, crate::proxy::MAX_ERROR_BODY, true)
        .await
        .unwrap_or_default();
    let retry_after = crate::upstream::rate_limit_delay(upstream.status, &upstream.headers);
    ExecError {
        status: upstream.status,
        scope: crate::upstream::scope_for(upstream.status),
        body,
        headers: Box::new(upstream.headers),
        retry_after,
        direct: false,
        addon: None,
        upstream: true,
        stream_failure: None,
        reported_error: None,
    }
}

/// Go `io.ReadAll` for a body whose read failure must surface: the first `keep` bytes are
/// kept and the rest is drained, so a read error anywhere in the body is returned.
// ponytail: Go keeps the whole body; bytes past `keep` are discarded to bound memory.
// Provider-neutral; hoist into crate::proxy if others need it.
pub(crate) async fn read_all_strict(
    mut body: futures_util::stream::BoxStream<'static, Result<bytes::Bytes, ExecError>>,
    keep: usize,
) -> Result<bytes::Bytes, ExecError> {
    use futures_util::StreamExt;
    let mut out = bytes::BytesMut::new();
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        let room = keep.saturating_sub(out.len());
        out.extend_from_slice(&chunk[..chunk.len().min(room)]);
    }
    Ok(out.freeze())
}

/// Go `time.Time.Format(time.RFC3339)` in UTC.
pub(crate) fn rfc3339_utc(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Go `time.Now().Format(time.RFC3339)`: local zone, `Z` only at UTC.
pub(crate) fn rfc3339_local_now() -> String {
    chrono::Local::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn normalise_unix(raw: i64) -> Option<DateTime<Utc>> {
    if raw <= 0 {
        return None;
    }
    if raw > 1_000_000_000_000 {
        Utc.timestamp_millis_opt(raw).single()
    } else {
        Utc.timestamp_opt(raw, 0).single()
    }
}

/// Go `parseTimeValue`.
pub(crate) fn parse_time(value: &Value) -> Option<DateTime<Utc>> {
    match value {
        Value::String(s) => {
            let s = s.trim();
            if s.is_empty() {
                return None;
            }
            if let Ok(t) = DateTime::parse_from_rfc3339(s) {
                return Some(t.with_timezone(&Utc));
            }
            for layout in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M"] {
                if let Ok(t) = chrono::NaiveDateTime::parse_from_str(s, layout) {
                    return Some(t.and_utc());
                }
            }
            s.parse::<i64>().ok().and_then(normalise_unix)
        }
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .and_then(normalise_unix),
        _ => None,
    }
}

fn jwt_exp(token: &str) -> Option<DateTime<Utc>> {
    use base64::Engine;
    let parts: Vec<&str> = token.trim().split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(parts[1].trim_end_matches('='))
        .ok()?;
    let claims: Value = serde_json::from_slice(&payload).ok()?;
    match claims.get("exp")? {
        Value::Number(n) => n.as_f64().filter(|v| *v > 0.0).and_then(|v| normalise_unix(v as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok().filter(|v| *v > 0).and_then(normalise_unix),
        _ => None,
    }
}

fn expiration_from_map(meta: &serde_json::Map<String, Value>) -> Option<DateTime<Utc>> {
    for key in ["expired", "expire", "expires_at", "expiresAt", "expiry", "expires"] {
        if let Some(t) = meta.get(key).and_then(parse_time) {
            return Some(t);
        }
    }
    let seconds = ["expires_in", "expiresIn"].iter().find_map(|k| {
        let v = meta.get(*k)?;
        let n = v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))?;
        (n > 0).then_some(n)
    });
    if let Some(seconds) = seconds
        && let Some(issued) = ["timestamp", "issued_at", "issuedAt"]
            .iter()
            .find_map(|k| meta.get(*k).and_then(parse_time))
    {
        return Some(issued + chrono::Duration::seconds(seconds));
    }
    for nested in ["token", "Token"] {
        if let Some(Value::Object(inner)) = meta.get(nested)
            && let Some(t) = expiration_from_map(inner)
        {
            return Some(t);
        }
    }
    None
}

/// Go `Auth.ExpirationTime`: access-token JWT `exp`, then metadata expiry fields.
pub fn expiration(credential: &Credential) -> Option<DateTime<Utc>> {
    let token = credential
        .str("access_token")
        .filter(|s| !s.is_empty())
        .or_else(|| credential.str("accessToken"))
        .unwrap_or_default();
    jwt_exp(token).or_else(|| expiration_from_map(&credential.metadata))
}

pub fn last_refresh(credential: &Credential) -> Option<DateTime<Utc>> {
    ["last_refresh", "lastRefresh", "last_refreshed_at", "lastRefreshedAt"]
        .iter()
        .find_map(|k| credential.metadata.get(*k).and_then(parse_time))
        .or_else(|| {
            ["last_refresh", "lastRefresh", "last_refreshed_at", "lastRefreshedAt"]
                .iter()
                .find_map(|k| {
                    credential
                        .attributes
                        .get(*k)
                        .and_then(|v| parse_time(&Value::String(v.clone())))
                })
        })
}

pub fn preferred_interval(credential: &Credential) -> Option<chrono::Duration> {
    const KEYS: [&str; 4] = [
        "refresh_interval_seconds",
        "refreshIntervalSeconds",
        "refresh_interval",
        "refreshInterval",
    ];
    let from_metadata = KEYS.iter().find_map(|k| match credential.metadata.get(*k)? {
        Value::Number(n) => n.as_f64().and_then(seconds),
        Value::String(s) => parse_duration_string(s),
        _ => None,
    });
    from_metadata.or_else(|| {
        KEYS.iter()
            .find_map(|k| parse_duration_string(credential.attributes.get(*k)?))
    })
}

/// Go `time.ParseDuration`, kept to the nanosecond; non-positive is absent.
fn go_duration(s: &str) -> Option<chrono::Duration> {
    ck_config::parse_duration(s)
        .filter(|nanos| *nanos > 0)
        .map(chrono::Duration::nanoseconds)
}

/// Plain seconds as Go converts them, `time.Duration(secs * float64(time.Second))`;
/// non-positive is absent.
fn seconds(value: f64) -> Option<chrono::Duration> {
    (value > 0.0).then(|| chrono::Duration::nanoseconds((value * 1e9) as i64))
}

/// `parseDurationString`: a Go duration, else plain seconds; non-positive is absent.
fn parse_duration_string(s: &str) -> Option<chrono::Duration> {
    let s = s.trim();
    go_duration(s).or_else(|| s.parse::<f64>().ok().and_then(seconds))
}

pub(crate) const NANOS: i128 = 1_000_000_000;

/// Unix nanoseconds keep the full range of partition timestamps.
pub(crate) fn unix_nanos(time: DateTime<Utc>) -> i128 {
    i128::from(time.timestamp()) * NANOS + i128::from(time.timestamp_subsec_nanos())
}

/// A grant inside the lead can leave the expiry unchanged. Anchor the next
/// attempt to that grant, not the scan time, so a restart keeps the deadline.
pub(crate) fn refresh_at(expiry: i128, last: Option<i128>, lead: i128) -> i128 {
    let due = expiry - lead;
    let Some(last) = last.filter(|&at| due <= at && at < expiry) else {
        return due;
    };
    let step = ((expiry - last) / 2).max(30 * NANOS);
    (last + step).min(expiry)
}

pub(crate) fn due_with_lead(
    now: DateTime<Utc>,
    expiry: Option<DateTime<Utc>>,
    last: Option<DateTime<Utc>>,
    lead: chrono::Duration,
) -> bool {
    let Some(expiry) = expiry else {
        return last.is_none_or(|last| now - last >= lead);
    };
    let lead = i128::from(lead.num_nanoseconds().expect("refresh lead fits nanoseconds"));
    unix_nanos(now) >= refresh_at(unix_nanos(expiry), last.map(unix_nanos), lead)
}

/// An explicit interval replaces the provider lead and also limits the time between grants.
pub(crate) fn refresh_due(credential: &Credential, lead: Option<chrono::Duration>, now: DateTime<Utc>) -> bool {
    let interval = preferred_interval(credential);
    let Some(window) = interval.or(lead) else {
        return false;
    };
    if lead.is_some() && credential.str("access_token").is_none_or(str::is_empty) {
        return true;
    }
    // This provider records the grant time in milliseconds alongside expires_in.
    let last = if credential.provider == crate::antigravity::PROVIDER {
        credential
            .metadata
            .get("timestamp")
            .and_then(parse_time)
            .or_else(|| last_refresh(credential))
    } else {
        last_refresh(credential)
    };
    (interval.is_some() && last.is_none_or(|last| now - last >= window))
        || due_with_lead(now, expiration(credential), last, window)
}

mod capture;
pub(crate) use capture::*;
