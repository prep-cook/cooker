//! Which proxy a request goes through.

use super::*;

/// Test-only routing: extra trust roots replace the default store, and resolve
/// overrides pin logical hosts to local addresses while URL, Host and SNI stay
/// unchanged. Production uses [`Hooks::default`].
#[derive(Clone, Default)]
pub struct Hooks {
    pub trust: Option<CertStore>,
    pub resolve: Vec<(String, SocketAddr)>,
}

impl Hooks {
    pub(crate) fn apply(&self, mut builder: wreq::ClientBuilder) -> wreq::ClientBuilder {
        if let Some(trust) = &self.trust {
            builder = builder.tls_cert_store(trust.clone());
        }
        for (host, addr) in &self.resolve {
            builder = builder.resolve(host.clone(), *addr);
        }
        builder
    }
}

/// Where the client of an unusable proxy connects: port 0, where nothing can listen, so the
/// request fails instead of leaving by another way.
const REFUSING_PROXY: &str = "http://0.0.0.0:0";

/// Effective proxy for one request (`effectiveProxyURL` + `proxyutil.Parse`).
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum Proxy {
    /// Nothing configured.
    Inherit,
    /// `direct` / `none`: bypass every proxy, including environment ones.
    Direct,
    /// http, https, socks5 or socks5h URL, as configured.
    Url(String),
    /// Unparseable or unsupported: no request is sent.
    Invalid,
}

impl std::fmt::Debug for Proxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Inherit => f.write_str("Inherit"),
            Self::Direct => f.write_str("Direct"),
            Self::Url(url) => f.debug_tuple("Url").field(&crate::redact::url(url)).finish(),
            Self::Invalid => f.write_str("Invalid"),
        }
    }
}

impl Proxy {
    pub fn parse(raw: &str) -> Self {
        let raw = raw.trim();
        if raw.is_empty() {
            return Self::Inherit;
        }
        if raw.eq_ignore_ascii_case("direct") || raw.eq_ignore_ascii_case("none") {
            return Self::Direct;
        }
        if ck_config::usable_proxy(raw) {
            Self::Url(raw.into())
        } else {
            Self::Invalid
        }
    }

    /// Credential `proxy_url` (attribute, then file metadata), then `requests.proxy-url`.
    pub fn effective(credential: &Credential, cfg: &Config) -> Self {
        Self::parse(&Self::effective_url(credential, cfg))
    }

    /// The setting `effective` parses, trimmed (Go `proxyURLForAuth`).
    pub fn effective_url(credential: &Credential, cfg: &Config) -> String {
        Self::own_url(credential).map_or_else(|| Self::global_url(cfg), str::to_owned)
    }

    /// The credential's own proxy setting, trimmed, when it has one.
    pub(crate) fn own_url(credential: &Credential) -> Option<&str> {
        credential
            .attributes
            .get("proxy_url")
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty())
            .or_else(|| credential.str("proxy_url"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// `requests.proxy-url`, trimmed.
    pub(crate) fn global_url(cfg: &Config) -> String {
        cfg.document
            .get("requests")
            .and_then(|r| r.get("proxy-url"))
            .and_then(serde_yaml_ng::Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned()
    }

    /// Applies this proxy to a client. `inherit_env` mirrors Go's standard transport,
    /// which honours environment proxies when nothing is configured; the Claude uTLS
    /// transports dial directly instead.
    pub fn apply(&self, builder: wreq::ClientBuilder, inherit_env: bool) -> wreq::Result<wreq::ClientBuilder> {
        match self {
            Proxy::Url(url) => Ok(builder.proxy(wreq::Proxy::all(wreq_proxy_url(url).as_str())?)),
            Proxy::Inherit if inherit_env => EnvProxy::current().apply(builder),
            Proxy::Invalid => Ok(builder.no_proxy().proxy(wreq::Proxy::all(REFUSING_PROXY)?)),
            Proxy::Inherit | Proxy::Direct => Ok(builder.no_proxy()),
        }
    }
}

/// Go's `http.ProxyFromEnvironment` (golang.org/x/net/http/httpproxy), read once like
/// Go's `envProxyFunc`: `HTTP_PROXY` for http and `HTTPS_PROXY` for https targets (upper
/// case first), never `ALL_PROXY`; `localhost` and loopback addresses always bypass;
/// `NO_PROXY` adds exclusions, and `*` disables both proxies.
///
/// ponytail: wreq's exclusion matcher stands in for Go's. Port-specific `NO_PROXY`
/// entries are dropped (Go bypasses only that port), a leading-dot entry also matches
/// the bare domain, and the CGI rule ignores `HTTP_PROXY` instead of failing requests.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct EnvProxy {
    pub(crate) http: Option<String>,
    pub(crate) https: Option<String>,
    /// wreq `NoProxy` list including Go's implicit loopback bypass; `None` for `*`.
    pub(crate) no_proxy: Option<String>,
}

impl std::fmt::Debug for EnvProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let url = |v: &Option<String>| v.as_deref().map(crate::redact::url);
        f.debug_struct("EnvProxy")
            .field("http", &url(&self.http))
            .field("https", &url(&self.https))
            .field("no_proxy", &self.no_proxy)
            .finish()
    }
}

impl EnvProxy {
    pub(super) fn current() -> &'static Self {
        static ENV: std::sync::OnceLock<EnvProxy> = std::sync::OnceLock::new();
        ENV.get_or_init(|| Self::from_lookup(|name| std::env::var(name).ok()))
    }

    /// `FromEnvironment` + `config.init` over a variable lookup.
    pub(crate) fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let any = |names: [&str; 2]| names.iter().find_map(|n| get(n).filter(|v| !v.is_empty()));
        let cgi = get("REQUEST_METHOD").is_some_and(|v| !v.is_empty());
        let http = any(["HTTP_PROXY", "http_proxy"])
            .filter(|_| !cgi)
            .and_then(|v| env_proxy_url(&v));
        let https = any(["HTTPS_PROXY", "https_proxy"]).and_then(|v| env_proxy_url(&v));
        let mut entries: Vec<String> = ["localhost", "127.0.0.0/8", "::1", "::ffff:127.0.0.0/104"]
            .map(String::from)
            .into();
        let mut all = false;
        for entry in any(["NO_PROXY", "no_proxy"]).unwrap_or_default().split(',') {
            let entry = entry.trim().go_lower();
            if entry.is_empty() {
                continue;
            }
            if entry == "*" {
                all = true;
                break;
            }
            let bare_ip = entry.parse::<std::net::IpAddr>().is_ok() || entry.contains('/');
            let has_port = !bare_ip
                && entry
                    .rsplit_once(':')
                    .is_some_and(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()));
            if has_port {
                continue;
            }
            entries.push(
                entry
                    .strip_prefix('*')
                    .filter(|e| e.starts_with('.'))
                    .unwrap_or(&entry)
                    .to_owned(),
            );
        }
        Self {
            http,
            https,
            no_proxy: (!all).then(|| entries.join(",")),
        }
    }

    /// The hosts of the proxies.
    pub(super) fn hosts(&self) -> Vec<String> {
        [&self.http, &self.https]
            .into_iter()
            .flatten()
            .filter_map(|proxy| url::Url::parse(proxy).ok()?.host_str().map(str::to_owned))
            .collect()
    }

    pub(super) fn apply(&self, builder: wreq::ClientBuilder) -> wreq::Result<wreq::ClientBuilder> {
        let mut builder = builder.no_proxy();
        let Some(no_proxy) = &self.no_proxy else {
            return Ok(builder);
        };
        let exclusions = || wreq::NoProxy::from_string(no_proxy);
        if let Some(url) = &self.http {
            builder = builder.proxy(wreq::Proxy::http(url.as_str())?.no_proxy(exclusions()));
        }
        if let Some(url) = &self.https {
            builder = builder.proxy(wreq::Proxy::https(url.as_str())?.no_proxy(exclusions()));
        }
        Ok(builder)
    }
}

/// httpproxy `parseProxy`: a value without scheme or host is retried as `http://`.
fn env_proxy_url(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw)
        .ok()
        .filter(|u| u.host_str().is_some_and(|h| !h.is_empty()))
        .or_else(|| url::Url::parse(&format!("http://{raw}")).ok())?;
    Some(wreq_proxy_url(parsed.as_str().trim_end_matches('/')))
}

/// Go's SOCKS5 dialer always sends the hostname to the proxy, so `socks5` resolves
/// remotely there; wreq does that only for `socks5h`. wreq knows the SOCKS schemes in
/// lowercase only and dials directly past any other spelling.
pub(super) fn wreq_proxy_url(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("socks5") => format!("socks5h://{rest}"),
        Some((scheme, rest)) => format!("{}://{rest}", scheme.to_ascii_lowercase()),
        None => url.to_owned(),
    }
}

/// A proxy as a log names it: the URL redacted ([`crate::redact::url`]), since it can
/// carry a password, a query key or a fragment.
pub(super) fn logged(proxy: &Proxy) -> String {
    match proxy {
        Proxy::Url(u) => crate::redact::url(u.trim()),
        _ => String::new(),
    }
}
