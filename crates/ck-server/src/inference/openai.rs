// The Chat Completions handler is in `crate::flow`.
//! OpenAI routes: Chat Completions, legacy Completions (refused), Responses, compact and
//! input_tokens (sdk/api/handlers/openai/openai_handlers.go, openai_responses_handlers.go).

use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::response::Response;
use ck_provider::MAX_CONTENT_CODINGS;

use crate::inference::errors;

/// There is no legacy Completions codec, so the route refuses every request visibly.
pub async fn completions() -> Response {
    errors::not_implemented("The legacy Completions API is not supported. Use /v1/chat/completions.")
}

/// `read_body`'s decoding, failing with the status and Go's error text, for handlers
/// that render the failure in their own shape.
pub(crate) fn decode_body(headers: &HeaderMap, raw: Bytes, limit: Option<u64>) -> Result<Bytes, (u16, String)> {
    let encoding = headers
        .get(axum::http::header::CONTENT_ENCODING)
        .map(|v| String::from_utf8_lossy(v.as_bytes()).trim().to_owned())
        .unwrap_or_default();
    if encoding.is_empty() || encoding.eq_ignore_ascii_case("identity") {
        return Ok(raw);
    }
    let codings = encoding
        .split(',')
        .map(str::trim)
        .filter(|c| !c.is_empty() && !c.eq_ignore_ascii_case("identity"))
        .count();
    if codings > MAX_CONTENT_CODINGS {
        let error = format!("unsupported request content encoding: more than {MAX_CONTENT_CODINGS} codings");
        return Err((400, error));
    }
    let decode = || -> Result<Bytes, Option<String>> {
        let mut body = raw.clone();
        for part in encoding.split(',').rev() {
            match part.trim().to_ascii_lowercase().as_str() {
                "" | "identity" => {}
                "zstd" => body = decode_zstd(&body, limit)?,
                other => return Err(Some(format!("unsupported request content encoding: {other}"))),
            }
        }
        Ok(body)
    };
    match decode() {
        Ok(body) => Ok(body),
        // Go returns the limit error before its valid-JSON fallback.
        Err(None) => Err((413, crate::http::body_limit::MESSAGE.to_owned())),
        Err(_) if serde_json::from_slice::<serde::de::IgnoredAny>(&raw).is_ok() => Ok(raw),
        Err(Some(e)) => Err((400, e)),
    }
}

/// `Err(None)` when the decoded body passes `limit`.
fn decode_zstd(raw: &[u8], limit: Option<u64>) -> Result<Bytes, Option<String>> {
    use std::io::Read;
    let fail = |e: std::io::Error| Some(format!("failed to decode zstd request body: {e}"));
    let decoder = zstd::stream::read::Decoder::new(raw)
        .map_err(|e| Some(format!("failed to create zstd request decoder: {e}")))?;
    let cap = limit.unwrap_or(u64::MAX).min(crate::MAX_REQUEST_BYTES as u64);
    let mut out = Vec::new();
    decoder.take(cap + 1).read_to_end(&mut out).map_err(fail)?;
    if limit.is_some_and(|limit| out.len() as u64 > limit) {
        return Err(None);
    }
    if out.len() > crate::MAX_REQUEST_BYTES {
        return Err(fail(std::io::Error::other("decoded body too large")));
    }
    Ok(Bytes::from(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `POST /v1/completions` behind the client key is the visible 501
    /// `unsupported_endpoint`, without reading the body.
    #[tokio::test]
    async fn legacy_completions_are_refused_behind_the_client_key() {
        use tower::ServiceExt as _;
        let rt = crate::testing::runtime("access: {api-keys: [good]}\n").await;
        let call = |key: &'static str| {
            let app = crate::routes::router(rt.clone());
            async move {
                let request = axum::http::Request::post("/v1/completions")
                    .header("authorization", format!("Bearer {key}"))
                    .body(axum::body::Body::from("not json"))
                    .unwrap();
                let response = app.oneshot(request).await.unwrap();
                let status = response.status().as_u16();
                let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
                (status, String::from_utf8_lossy(&body).into_owned())
            }
        };
        let (status, body) = call("bad").await;
        assert_eq!(status, 401, "{body}");
        assert_eq!(
            call("good").await,
            (
                501,
                r#"{"error":{"message":"The legacy Completions API is not supported. Use /v1/chat/completions.","type":"invalid_request_error","param":null,"code":"unsupported_endpoint"}}"#.to_owned()
            )
        );
    }

    fn zstd_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("content-encoding", "zstd".parse().unwrap());
        headers
    }

    #[test]
    fn identity_passes_and_zstd_decodes() {
        let body = Bytes::from_static(br#"{"model":"fast"}"#);
        assert_eq!(decode_body(&HeaderMap::new(), body.clone(), None).unwrap(), body);
        let packed = zstd::encode_all(&body[..], 0).unwrap();
        assert_eq!(decode_body(&zstd_headers(), packed.into(), None).unwrap(), body);
    }

    #[test]
    fn the_limit_applies_to_the_decoded_body() {
        let packed = zstd::encode_all(&[b' '; 100][..], 0).unwrap();
        assert_eq!(
            decode_body(&zstd_headers(), packed.into(), Some(10)),
            Err((413, crate::http::body_limit::MESSAGE.to_owned()))
        );
    }

    #[test]
    fn at_most_two_codings_are_undone() {
        let coded = |layers: usize| {
            let mut body = b"{}".to_vec();
            for _ in 0..layers {
                body = zstd::encode_all(&body[..], 0).unwrap();
            }
            let mut headers = HeaderMap::new();
            let value = format!("identity,{}", vec!["zstd"; layers].join(","));
            headers.insert("content-encoding", value.parse().unwrap());
            decode_body(&headers, body.into(), None)
        };
        assert_eq!(coded(2).unwrap(), Bytes::from_static(b"{}"));
        let refused = "unsupported request content encoding: more than 2 codings".to_owned();
        assert_eq!(coded(3), Err((400, refused)));
    }

    #[test]
    fn undecodable_json_is_used_as_sent_and_anything_else_is_400() {
        let json = Bytes::from_static(b"{}");
        assert_eq!(decode_body(&zstd_headers(), json.clone(), None).unwrap(), json);
        let (status, _) = decode_body(&zstd_headers(), Bytes::from_static(b"nope"), None).unwrap_err();
        assert_eq!(status, 400);
    }
}
