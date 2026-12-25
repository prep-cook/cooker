//! Grounding tools and their redirect addresses.

use super::*;

// ---------------------------------------------------------------------------------------
// Web search

fn has_tool_of_type(body: &[u8], path: &str, kinds: &[&[u8]]) -> bool {
    let tools = gj::get(body, path);
    tools.is_array() && tools.array().iter().any(|t| kinds.contains(&&*t.get("type").bytes()))
}

/// `shouldResolveAntigravityWebSearchGroundingURLs`: a Google Search request made for
/// a Claude typed web-search tool or a Responses web-search tool.
pub(crate) fn resolves_grounding_urls(from: Format, original: &[u8], translated: &[u8]) -> bool {
    let tools = gj::get(translated, "request.tools");
    let google_search = tools.is_array() && tools.array().iter().any(|t| t.get("googleSearch").exists());
    if !google_search {
        return false;
    }
    match from {
        Format::Claude => has_tool_of_type(original, "tools", &[b"web_search_20250305", b"web_search_20260209"]),
        Format::OpenAIResponse => has_tool_of_type(
            original,
            "tools",
            &[
                b"web_search",
                b"web_search_2025_08_26",
                b"web_search_preview",
                b"web_search_preview_2025_03_11",
            ],
        ),
        _ => false,
    }
}

/// `isAntigravityVertexSearchRedirect` with Go's `url.Parse`: an `https` URL whose host
/// is exactly `vertexaisearch.cloud.google.com` (case and any port count) and whose
/// unescaped path starts with `/grounding-api-redirect/`. URLs Go rejects (control
/// characters, bad escapes) are not redirects.
pub(crate) fn is_search_redirect(raw: &str) -> bool {
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return false;
    }
    let Some((scheme, rest)) = raw.split_once(':') else {
        return false;
    };
    let Some(rest) = rest.strip_prefix("//").filter(|_| scheme.eq_ignore_ascii_case("https")) else {
        return false;
    };
    let (rest, fragment) = rest.split_once('#').unwrap_or((rest, ""));
    let rest = rest.split_once('?').map_or(rest, |(before, _)| before);
    let end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    host == "vertexaisearch.cloud.google.com"
        && unescape(fragment).is_some()
        && unescape(path).is_some_and(|p| p.starts_with(b"/grounding-api-redirect/"))
}

/// Go `url.unescape`: `None` for a malformed `%` escape.
fn unescape(s: &str) -> Option<Vec<u8>> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3)?;
            let value = u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?;
            out.push(value);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Some(out)
}

/// The grounding chunks of a response: their array path and each chunk's trimmed URI.
pub(crate) fn grounding_uris(body: &[u8]) -> Option<(&'static str, Vec<String>)> {
    let mut base = "response.candidates.0.groundingMetadata.groundingChunks";
    let mut chunks = gj::get(body, base);
    if !chunks.is_array() {
        base = "candidates.0.groundingMetadata.groundingChunks";
        chunks = gj::get(body, base);
    }
    if !chunks.is_array() {
        return None;
    }
    let uris = chunks
        .array()
        .iter()
        .map(|c| String::from_utf8_lossy(trim_space(&c.get("web.uri").bytes())).into_owned())
        .collect();
    Some((base, uris))
}
