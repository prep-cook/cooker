// Source: prep-cook/cooker 546ca49d crates/ck-exec/src/tokens.rs
//! Whether a Claude base URL is Anthropic's own origin, which alone serves `count_tokens`
//! (the local O200kBase estimate for other origins is not migrated: no local tokenizer).

pub(crate) fn first_party(base: &str) -> bool {
    let authority = base
        .trim()
        .split_once("://")
        .map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or_default());
    if authority.is_none_or(|s| s.contains('@')) {
        return false;
    }
    url::Url::parse(base.trim()).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str() == Some("api.anthropic.com")
            && url.port().is_none_or(|port| port == 443)
            && url.username().is_empty()
            && url.password().is_none()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_first_party_origin_counts_upstream() {
        for url in [
            "https://api.anthropic.com",
            "HTTPS://API.ANTHROPIC.COM:443/",
            "https://api.anthropic.com/v1",
        ] {
            assert!(first_party(url), "{url}");
        }
        for url in [
            "http://api.anthropic.com",
            "https://api.anthropic.com:444",
            "https://@api.anthropic.com",
            "https://fake@api.anthropic.com",
            "https://api.anthropic.com.example",
            "http://127.0.0.1:9",
            "bad URL",
        ] {
            assert!(!first_party(url), "{url}");
        }
    }
}
