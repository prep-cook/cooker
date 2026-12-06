// Source: prep-cook/cooker 546ca49d crates/ck-server/src/http/mod.rs; `percent_decode` from
// crates/ck-server/src/management/api.rs (body unchanged), moved here because the access log,
// request logging, safe mode and management all decode the path the same way (parent ruling
// 2026-11-20, migration-map lane L3). The egress module follows with its protocol callers.
//! HTTP body limits, JSON decoding and response helpers.

pub mod body_limit;
pub(crate) mod errors;
pub(crate) mod gojson;
pub(crate) mod respond;

/// Decodes a request path for logs and route checks:
/// every `%XX` becomes its byte, anything else stays; invalid UTF-8 is replaced.
pub(crate) fn percent_decode(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(b)) => {
                out.push(b);
                i += 3;
            }
            (b, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    /// Go's access log and route checks see `URL.Path`: each valid `%XX` decoded, a bad or
    /// cut escape kept as written, invalid UTF-8 replaced.
    #[test]
    fn percent_decode_matches_the_decoded_url_path() {
        assert_eq!(super::percent_decode("/v1/a%20b%2Fc"), "/v1/a b/c");
        assert_eq!(super::percent_decode("/x%zz%4"), "/x%zz%4");
        assert_eq!(super::percent_decode("/%E2%82%AC%ff"), "/€\u{fffd}");
    }
}
