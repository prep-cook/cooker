//! Go's custom checks in `ParseConfigBytes` beyond YAML shape: the Codex Live media
//! relay (internal/config/codex_live.go) and the model catalog sources Go checks while
//! decoding (internal/registry/catalog_config.go). Messages are Go's. [`allowed_hosts`] and
//! [`passkey_origin`] are cooker's own.

use std::time::Duration;

use anyhow::Result;
use serde_yaml_ng::Value;
use url::{Host, Url};

use super::go_url;
use super::schema::ValidationPath;

const RELAY_POINTER: &str = "/oauth/providers/codex/live-media-relay";

/// Runs the media relay check on the canonical v8 document.
pub(super) fn go_custom(doc: &Value) -> Result<()> {
    let section = RELAY_POINTER[1..].split('/').try_fold(doc, |node, key| node.get(key));
    live_media_relay(section)
}

/// `management.allowed-hosts`: each entry is a host name or address with an optional port, as a
/// browser writes it in `Host` and `Origin`. Anything else would never match.
pub(super) fn allowed_hosts(management: Option<&Value>) -> Result<()> {
    let entries = management
        .and_then(|m| m.get("allowed-hosts"))
        .and_then(Value::as_sequence);
    for (i, entry) in entries.into_iter().flatten().enumerate() {
        if !entry.as_str().is_some_and(host_and_port) {
            let error = anyhow::anyhow!(
                "management.allowed-hosts[{i}] must be a host name or address with an optional port, such as \
                 router.example or router.example:8443, without a scheme, path or wildcard"
            );
            return Err(ValidationPath::at(error, format!("/management/allowed-hosts/{i}")));
        }
    }
    Ok(())
}

/// `requests.proxy-url`: a value the proxy client cannot open would only fail each request.
pub(super) fn requests_proxy(requests: Option<&Value>) -> Result<()> {
    if usable_proxy(&text(requests, "proxy-url", "")) {
        return Ok(());
    }
    Err(ValidationPath::message(
        "/requests/proxy-url",
        "requests.proxy-url must be empty, direct, none, or an http, https, socks5 or socks5h URL with a host",
    ))
}

/// `management.passkey-origin`: empty, or an origin on which browsers offer passkeys, written as
/// they write it in `Origin`. They accept no IP address, and plain HTTP on `localhost` only.
pub(super) fn passkey_origin(management: Option<&Value>) -> Result<()> {
    let origin = text(management, "passkey-origin", "");
    if origin.is_empty() {
        return Ok(());
    }
    let problem = match Url::parse(&origin) {
        Ok(url) if matches!(url.host(), Some(Host::Ipv4(_) | Host::Ipv6(_))) => {
            "cannot be an IP address, because browsers bind a passkey to a host name: give the dashboard a name \
             with HTTPS, or keep signing in with the management key"
        }
        Ok(url) if url.scheme() != "https" && (url.scheme() != "http" || url.host_str() != Some("localhost")) => {
            "must start with https://; only http://localhost may do without"
        }
        Ok(url) if url.origin().ascii_serialization() == origin => return Ok(()),
        _ => {
            "must be the address of the dashboard as a browser sends it in Origin, such as https://router.example or \
             http://localhost:8317: in lower case, without a path, a slash at the end or the scheme's default port"
        }
    };
    Err(ValidationPath::message(
        "/management/passkey-origin",
        format!("management.passkey-origin {problem}"),
    ))
}

fn host_and_port(text: &str) -> bool {
    let (host, port) = match text.rsplit_once(':') {
        Some((host, port)) if !port.ends_with(']') => (host, Some(port)),
        _ => (text, None),
    };
    let label = |label: &str| {
        !label.is_empty()
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    };
    let known = match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        Some(address) => address.parse::<std::net::Ipv6Addr>().is_ok(),
        None => host.split('.').all(label),
    };
    known && port.is_none_or(|p| p.starts_with(|c: char| matches!(c, '1'..='9')) && p.parse::<u16>().is_ok())
}

/// v8.0.35 `CatalogSources.Validate` (internal/registry/catalog_config.go): each model
/// catalog source is empty, an absolute local path (`filepath.IsAbs`) or an http(s) URL
/// with a host. Go walks a map, so with several invalid sources it names any one of
/// them; this names the first in field order.
pub fn catalog_sources(section: Option<&Value>) -> Result<()> {
    for name in ["catalog", "codex-catalog", "devin-catalog", "prices"] {
        let source = text(section, name, "");
        if source.is_empty() || (name == "prices" && source == "off") || go_is_abs(&source, cfg!(windows)) {
            continue;
        }
        let url = go_url::parse(&source);
        if !url.is_some_and(|u| matches!(u.scheme.as_str(), "http" | "https") && !u.hostname().is_empty()) {
            let off = if name == "prices" { "off, " } else { "" };
            return Err(ValidationPath::message(
                format!("/models/{name}"),
                format!("models.{name} must be {off}an http(s) URL or an absolute local path"),
            ));
        }
    }
    Ok(())
}

/// Go `filepath.IsAbs` (internal/filepathlite): a leading `/` on Unix; on Windows a
/// drive letter or `\\` volume (UNC, `\\.\`, `\\?\`, `\??\`) followed by a separator.
pub fn go_is_abs(path: &str, windows: bool) -> bool {
    if !windows {
        return path.starts_with('/');
    }
    let p = path.as_bytes();
    let sep = |b: u8| b == b'\\' || b == b'/';
    let l = windows_volume_len(p);
    if l == 0 {
        return false;
    }
    if sep(p[0]) && sep(p[1]) {
        return true;
    }
    p.get(l).is_some_and(|&b| sep(b))
}

/// Go `volumeNameLen` for Windows.
fn windows_volume_len(p: &[u8]) -> usize {
    let sep = |b: u8| b == b'\\' || b == b'/';
    // `pathHasPrefixFold`: separators match either separator, then a separator or the end.
    let prefix = |prefix: &[u8]| {
        p.len() >= prefix.len()
            && prefix.iter().zip(p).all(|(&want, &got)| {
                if sep(want) {
                    sep(got)
                } else {
                    want.eq_ignore_ascii_case(&got)
                }
            })
            && p.get(prefix.len()).is_none_or(|&b| sep(b))
    };
    // `uncLen`: up to the second separator after the prefix.
    let unc = |from: usize| {
        p.iter()
            .enumerate()
            .skip(from)
            .filter(|(_, b)| sep(**b))
            .nth(1)
            .map_or(p.len(), |(i, _)| i)
    };
    if p.len() >= 2 && p[1] == b':' {
        2
    } else if p.is_empty() || !sep(p[0]) {
        0
    } else if prefix(br"\\.\UNC") {
        unc(br"\\.\UNC\".len())
    } else if prefix(br"\\.") || prefix(br"\\?") || prefix(br"\??") {
        if p.len() == 3 {
            return 3;
        }
        match p[4..].iter().position(|&b| sep(b)) {
            Some(i) => 4 + i,
            None => p.len(),
        }
    } else if p.len() >= 2 && sep(p[1]) {
        unc(2)
    } else {
        0
    }
}

/// Present non-null value, else Go's pre-decode default.
fn int(section: Option<&Value>, key: &str, default: i64) -> i64 {
    section
        .and_then(|s| s.get(key))
        .filter(|v| !v.is_null())
        .and_then(Value::as_i64)
        .unwrap_or(default)
}

fn text(section: Option<&Value>, key: &str, default: &str) -> String {
    match section.and_then(|s| s.get(key)).filter(|v| !v.is_null()) {
        Some(v) => super::go_string(v),
        None => default.to_owned(),
    }
}

/// The relay's UDP ports must fit in `u16` even when the relay is disabled.
/// Other relay settings only matter when the relay is enabled.
pub(super) fn decoded(doc: &Value) -> Result<()> {
    catalog_sources(doc.get("models"))?;
    super::model_catalog::check(doc)?;
    super::metadata::check(doc)?;
    let section = RELAY_POINTER[1..].split('/').try_fold(doc, |node, key| node.get(key));
    for key in ["udp-port-min", "udp-port-max"] {
        if !(0..=65_535).contains(&int(section, key, 0)) {
            return Err(ValidationPath::message(
                format!("{RELAY_POINTER}/{key}"),
                format!("codex.live-media-relay.{key} must be between 0 and 65535"),
            ));
        }
    }
    Ok(())
}

/// `CodexLiveMediaRelayConfig.Validate`; only an enabled relay is checked.
fn live_media_relay(section: Option<&Value>) -> Result<()> {
    if section.and_then(|s| s.get("enabled")).and_then(Value::as_bool) != Some(true) {
        return Ok(());
    }
    let max_sessions = int(section, "max-sessions", 0);
    if max_sessions < 0 {
        return Err(ValidationPath::message(
            format!("{RELAY_POINTER}/max-sessions"),
            "codex.live-media-relay.max-sessions must not be negative",
        ));
    }
    let public_ip = text(section, "public-ip", "");
    let public_ip = public_ip.trim();
    if !public_ip.is_empty() && public_ip.parse::<std::net::IpAddr>().is_err() {
        return Err(ValidationPath::message(
            format!("{RELAY_POINTER}/public-ip"),
            "codex.live-media-relay.public-ip is invalid",
        ));
    }
    let (min, max) = (int(section, "udp-port-min", 0), int(section, "udp-port-max", 0));
    let port_error = if (min == 0) != (max == 0) {
        Some("codex.live-media-relay UDP port minimum and maximum must both be set")
    } else if min > max {
        Some("codex.live-media-relay.udp-port-min must not exceed udp-port-max")
    } else {
        None
    };
    if let Some(message) = port_error {
        return Err(ValidationPath::message(
            format!("{RELAY_POINTER}/udp-port-min"),
            message,
        ));
    }
    if min != 0 {
        let sessions = if max_sessions > 0 { max_sessions } else { 32 };
        // Go int arithmetic wraps.
        let required = sessions.wrapping_mul(2);
        if max - min + 1 < required {
            return Err(ValidationPath::message(
                format!("{RELAY_POINTER}/udp-port-min"),
                format!("codex.live-media-relay UDP range requires at least {required} ports for {sessions} sessions"),
            ));
        }
    }
    let servers = section.and_then(|s| s.get("ice-servers")).and_then(Value::as_sequence);
    for (i, server) in servers.into_iter().flatten().enumerate() {
        let urls = server
            .get("urls")
            .and_then(Value::as_sequence)
            .map_or(&[][..], Vec::as_slice);
        if urls.is_empty() {
            return Err(ValidationPath::message(
                format!("{RELAY_POINTER}/ice-servers/{i}/urls"),
                format!("codex.live-media-relay.ice-servers[{i}].urls is required"),
            ));
        }
        for (j, raw) in urls.iter().enumerate() {
            let parsed = go_url::parse(super::go_string(raw).trim()).filter(|u| !u.scheme.is_empty());
            let problem = match parsed {
                None => "contains an invalid URL",
                Some(url) if matches!(url.scheme.as_str(), "stun" | "stuns" | "turn" | "turns") => continue,
                Some(_) => "uses an unsupported scheme",
            };
            return Err(ValidationPath::message(
                format!("{RELAY_POINTER}/ice-servers/{i}/urls/{j}"),
                format!("codex.live-media-relay.ice-servers[{i}] {problem}"),
            ));
        }
    }
    Ok(())
}

/// Whether the code that opens a proxy takes `raw`: nothing, `direct`, `none`, or an http,
/// https, socks5 or socks5h URL with a host and no path beyond `/`.
pub fn usable_proxy(raw: &str) -> bool {
    parse_proxy_url(raw).is_ok()
}

/// Parse the configured proxy, distinguishing direct connections from invalid settings.
pub fn parse_proxy_url(raw: &str) -> Result<Option<Url>, String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.eq_ignore_ascii_case("direct") || raw.eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    // The HTTP client needs a written authority and port digits after a colon,
    // even where the URL parser would repair the input.
    let (_, rest) = raw.split_once("://").ok_or("proxy URL missing scheme/host")?;
    // A path can be part of an unescaped password. Check before URL normalization.
    let address = rest.split(['?', '#']).next().unwrap_or_default();
    let authority = address.strip_suffix('/').unwrap_or(address);
    if authority.is_empty() || authority.ends_with(':') || authority.contains(['/', '\\']) {
        return Err("parse proxy URL failed".into());
    }
    let url = Url::parse(raw).map_err(|_| "parse proxy URL failed")?;
    if url.host_str().is_none_or(str::is_empty) {
        return Err("proxy URL missing scheme/host".into());
    }
    match url.scheme() {
        "http" | "https" | "socks5" | "socks5h" => Ok(Some(url)),
        other => Err(format!("unsupported proxy scheme: {other}")),
    }
}

/// `upstream.codex.stream-bootstrap-timeout`: a value that cannot be read would leave the
/// timeout off without saying so.
pub(super) fn codex_bootstrap_timeout(upstream: Option<&Value>) -> Result<()> {
    let codex = upstream.and_then(|u| u.get("codex"));
    if stream_bootstrap_timeout(&text(codex, "stream-bootstrap-timeout", "")).is_some() {
        return Ok(());
    }
    Err(ValidationPath::message(
        "/upstream/codex/stream-bootstrap-timeout",
        "upstream.codex.stream-bootstrap-timeout must be a duration such as 10s, a number of seconds or off",
    ))
}

/// A Go duration, bare seconds or `off`. `Some(None)` is off, as is unset; `None` is
/// unreadable.
pub fn stream_bootstrap_timeout(raw: &str) -> Option<Option<Duration>> {
    let raw = raw.trim();
    if raw.is_empty() || raw == "0" || raw.eq_ignore_ascii_case("off") {
        return Some(None);
    }
    if let Some(nanos) = parse_duration(raw).filter(|n| *n >= 0) {
        return Some(Some(Duration::from_nanos(nanos as u64)));
    }
    // strconv.Atoi, capped where seconds still fit a time.Duration.
    raw.parse::<i64>()
        .ok()
        .filter(|secs| (0..=i64::MAX / 1_000_000_000).contains(secs))
        .map(|secs| Some(Duration::from_secs(secs as u64)))
}

/// Go `time.ParseDuration` in nanoseconds; `None` where Go returns an error.
pub fn parse_duration(s: &str) -> Option<i64> {
    const LIMIT: u64 = 1 << 63;
    let (neg, mut rest) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    if rest == "0" {
        return Some(0);
    }
    if rest.is_empty() {
        return None;
    }
    let mut total: u64 = 0;
    while !rest.is_empty() {
        if !rest.starts_with(|c: char| c == '.' || c.is_ascii_digit()) {
            return None;
        }
        // Go `leadingInt`: overflow past 1<<63 is an error.
        let int_len = rest.bytes().take_while(u8::is_ascii_digit).count();
        let mut whole: u64 = 0;
        for d in rest[..int_len].bytes() {
            if whole > LIMIT / 10 {
                return None;
            }
            whole = whole * 10 + u64::from(d - b'0');
            if whole > LIMIT {
                return None;
            }
        }
        rest = &rest[int_len..];
        // Go `leadingFraction`: digits past the overflow point are consumed, ignored.
        let (mut frac, mut scale, mut has_frac) = (0u64, 1f64, false);
        if let Some(after) = rest.strip_prefix('.') {
            let n = after.bytes().take_while(u8::is_ascii_digit).count();
            has_frac = n > 0;
            let mut overflow = false;
            for d in after[..n].bytes() {
                if overflow || frac > (LIMIT - 1) / 10 {
                    overflow = true;
                    continue;
                }
                let next = frac * 10 + u64::from(d - b'0');
                if next > LIMIT {
                    overflow = true;
                    continue;
                }
                frac = next;
                scale *= 10.0;
            }
            rest = &after[n..];
        }
        if int_len == 0 && !has_frac {
            return None;
        }
        let unit_len = rest.bytes().take_while(|b| *b != b'.' && !b.is_ascii_digit()).count();
        let (unit, after) = rest.split_at(unit_len);
        let unit: u64 = match unit {
            "ns" => 1,
            "us" | "\u{b5}s" | "\u{3bc}s" => 1_000,
            "ms" => 1_000_000,
            "s" => 1_000_000_000,
            "m" => 60_000_000_000,
            "h" => 3_600_000_000_000,
            _ => return None,
        };
        if whole > LIMIT / unit {
            return None;
        }
        let mut value = whole * unit;
        if frac > 0 {
            value += (frac as f64 * (unit as f64 / scale)) as u64;
            if value > LIMIT {
                return None;
            }
        }
        total = total.checked_add(value).filter(|t| *t <= LIMIT)?;
        rest = after;
    }
    if neg {
        return Some((total as i64).wrapping_neg());
    }
    i64::try_from(total).ok()
}

#[cfg(test)]
mod tests {
    use super::{go_is_abs, parse_duration};

    /// Go 1.26.4 `TestIsAbs` (path/filepath/path_test.go): `isabstests` on Unix; on
    /// Windows `winisabstests`, every Unix case false, and every Unix case behind `c:`.
    #[test]
    fn absolute_paths_follow_go_filepath_is_abs() {
        let unix = [
            ("", false),
            ("/", true),
            ("/usr/bin/gcc", true),
            ("..", false),
            ("/a/../bb", true),
            (".", false),
            ("./", false),
            ("lala", false),
        ];
        let windows = [
            (r"C:\", true),
            (r"c\", false),
            (r"c::", false),
            (r"c:", false),
            (r"/", false),
            (r"\", false),
            (r"\Windows", false),
            (r"c:a\b", false),
            (r"c:\a\b", true),
            (r"c:/a/b", true),
            (r"\\host\share", true),
            (r"\\host\share\", true),
            (r"\\host\share\foo", true),
            (r"//host/share/foo/bar", true),
            (r"\\?\a\b\c", true),
            (r"\??\a\b\c", true),
        ];
        for (path, want) in unix {
            assert_eq!(go_is_abs(path, false), want, "{path:?}");
            assert!(!go_is_abs(path, true), "windows {path:?}");
            assert_eq!(go_is_abs(&format!("c:{path}"), true), want, "windows c:{path:?}");
        }
        for (path, want) in windows {
            assert_eq!(go_is_abs(path, true), want, "windows {path:?}");
        }
    }

    /// Values that overflowed before: Go rejects out-of-range uint16 ports at decode
    /// and wraps `max-sessions * 2` (here to i64::MIN, so the range check passes).
    #[test]
    fn relay_arithmetic_never_overflows() {
        use crate::Config;
        let relay = |body: &str| {
            Config::parse(&format!(
                "oauth: {{providers: {{codex: {{live-media-relay: {body}}}}}}}\n"
            ))
        };
        assert!(relay("{enabled: true, udp-port-min: -1, udp-port-max: 9223372036854775807}").is_err());
        assert!(relay("{enabled: false, udp-port-min: -64, udp-port-max: -1}").is_err());
        assert!(relay("{enabled: true, udp-port-min: 1, udp-port-max: 64, max-sessions: 4611686018427387904}").is_ok());
        assert!(relay("{enabled: true, udp-port-min: 1, udp-port-max: 64, max-sessions: 33}").is_err());
    }

    #[test]
    fn allowed_hosts_are_names_or_addresses_with_an_optional_port() {
        let parse =
            |entry: &str| crate::Config::parse(&format!("management: {{allowed-hosts: [ok.example, {entry}]}}\n"));
        for good in [
            "router.example",
            "Router.Example:8443",
            "box",
            "my_host-1.lan",
            "localhost:3000",
            "192.168.1.5:8317",
            "'[::1]'",
            "'[fd00::1]:8317'",
        ] {
            let config = parse(good).unwrap();
            assert_eq!(config.management.allowed_hosts, ["ok.example", good.trim_matches('\'')]);
        }
        for bad in [
            "''",
            "null",
            "'*'",
            "'*.example.com'",
            "https://router.example",
            "router.example/path",
            "router.example.",
            "'router.example:'",
            "'router.example:0'",
            "'router.example:+80'",
            "'router.example:65536'",
            "'::1'",
            "'[::1'",
            "'[router.example]'",
            "' router.example'",
            "bücher.example",
        ] {
            let error = parse(bad).expect_err(bad).to_string();
            assert!(
                error.starts_with("management.allowed-hosts[1] must be"),
                "{bad}: {error}"
            );
        }
        assert!(crate::Config::parse("management: {allowed-hosts: router.example}\n").is_err());
    }

    #[test]
    fn a_passkey_origin_is_one_that_browsers_accept_for_passkeys() {
        let parse = |origin: &str| crate::Config::parse(&format!("management: {{passkey-origin: {origin}}}\n"));
        assert_eq!(crate::Config::parse("{}").unwrap().management.passkey_origin, "");
        for good in [
            "''",
            "'https://router.example'",
            "'https://router.example:8443'",
            "'https://xn--bcher-kva.example'",
            "'http://localhost'",
            "'http://localhost:8317'",
        ] {
            let config = parse(good).unwrap();
            assert_eq!(config.management.passkey_origin, good.trim_matches('\''));
        }
        for (bad, reason) in [
            ("'https://192.168.1.5:8317'", "cannot be an IP address"),
            ("'http://127.0.0.1:8317'", "cannot be an IP address"),
            ("'https://[::1]'", "cannot be an IP address"),
            ("'http://router.example'", "must start with https://"),
            ("'http://sub.localhost:8317'", "must start with https://"),
            ("'ftp://localhost'", "must start with https://"),
            ("router.example", "must be the address"),
            ("'https://router.example/'", "must be the address"),
            ("'https://router.example/router'", "must be the address"),
            ("'https://router.example:443'", "must be the address"),
            ("'https://Router.example'", "must be the address"),
            ("'https://user@router.example'", "must be the address"),
            ("'https://bücher.example'", "must be the address"),
        ] {
            let error = parse(bad).expect_err(bad).to_string();
            let want = format!("management.passkey-origin {reason}");
            assert!(error.starts_with(&want), "{bad}: {error}");
        }
    }

    #[test]
    fn durations_parse_like_go() {
        assert_eq!(parse_duration("1h1m0.5s"), Some(3_660_500_000_000));
        assert_eq!(parse_duration(".5us"), Some(500));
        assert_eq!(parse_duration("-1.5h"), Some(-5_400_000_000_000));
        assert_eq!(parse_duration("0"), Some(0));
        assert_eq!(parse_duration("-2562047h47m16.854775808s"), Some(i64::MIN));
        assert_eq!(parse_duration("9223372036.854775807s"), Some(i64::MAX));
        for bad in [
            "",
            "2",
            "1d",
            ".s",
            "1h-1m",
            "9999999999h",
            "9223372036.854775808s",
            "340282366920938463463374607431768211455.999999999999999999ns1s",
            "18446744073709551615ns",
        ] {
            assert_eq!(parse_duration(bad), None, "{bad}");
        }
    }
}
