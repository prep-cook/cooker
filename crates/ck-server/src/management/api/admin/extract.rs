//! What the `/admin` operations read from a request: the preconditions, the path, the
//! query and a bounded body. Each is read only after management authentication.

use std::sync::Arc;

use axum::body::{Bytes, HttpBody as _};
use axum::extract::{FromRequest, FromRequestParts, Path, Query, Request};
use axum::http::{HeaderMap, header, request::Parts};
use futures_util::StreamExt as _;
use serde::de::DeserializeOwned;

use super::{AdminError, Management, error_at};
use crate::store::config_store::{Kind, Precondition};

/// A whole-store import may be larger than an individual resource (limited by SQL).
const BODY_LIMIT: usize = 16 * 1024 * 1024;

/// Accept canonical revision tags or a lone `*`; weak tags never strongly match.
/// Multiple field lines have the same meaning as a comma-separated list.
fn if_match(headers: &HeaderMap) -> Result<Option<Precondition>, ()> {
    if !headers.contains_key(header::IF_MATCH) {
        return Ok(None);
    }
    let mut revisions = Vec::new();
    let mut wildcard = false;
    let mut tags = 0;
    for field in headers.get_all(header::IF_MATCH) {
        for token in field.to_str().map_err(drop)?.split(',') {
            let token = token.trim_matches([' ', '\t']);
            if token == "*" {
                if wildcard || tags != 0 {
                    return Err(());
                }
                wildcard = true;
                continue;
            }
            if wildcard {
                return Err(());
            }
            tags += 1;
            let weak = token.starts_with("W/");
            let token = token.strip_prefix("W/").unwrap_or(token);
            let digits = token.strip_prefix('"').and_then(|v| v.strip_suffix('"')).ok_or(())?;
            if digits.is_empty()
                || !digits.bytes().all(|c| c.is_ascii_digit())
                || (digits.len() > 1 && digits.starts_with('0'))
            {
                return Err(());
            }
            let revision = digits.parse::<u64>().map_err(drop)?;
            if !weak {
                revisions.push(revision);
            }
        }
    }
    if wildcard {
        Ok(Some(Precondition::Exists))
    } else if revisions.len() == 1 {
        Ok(Some(Precondition::Revision(revisions[0])))
    } else if tags == 0 {
        Err(())
    } else {
        Ok(Some(Precondition::AnyRevision(revisions)))
    }
}

/// The condition a write names. A write without one is refused with 428: `If-Match` has
/// to name revisions, `*` is not enough. With `ALLOW_ABSENT` the write may name instead,
/// as `If-None-Match: *`, that what it creates does not exist yet.
pub(crate) struct Conditions<const ALLOW_ABSENT: bool> {
    pub(crate) condition: Option<Precondition>,
    pub(crate) if_absent: bool,
}

impl<const ALLOW_ABSENT: bool> FromRequestParts<Arc<Management>> for Conditions<ALLOW_ABSENT> {
    type Rejection = AdminError;

    async fn from_request_parts(parts: &mut Parts, state: &Arc<Management>) -> Result<Self, AdminError> {
        let headers = &parts.headers;
        let condition = if_match(headers).map_err(|()| {
            AdminError::new(
                state,
                400,
                "invalid_if_match",
                "If-Match must be a strong quoted revision, a list of them, or *",
            )
        })?;
        let if_absent = headers.contains_key(header::IF_NONE_MATCH);
        if if_absent {
            let mut fields = headers.get_all(header::IF_NONE_MATCH).iter();
            if !ALLOW_ABSENT
                || headers.contains_key(header::IF_MATCH)
                || fields.next().and_then(|v| v.to_str().ok()).map(str::trim) != Some("*")
                || fields.next().is_some()
            {
                return Err(AdminError::new(
                    state,
                    400,
                    "invalid_if_none_match",
                    "only a PUT without If-Match accepts If-None-Match: *",
                ));
            }
        }
        if !if_absent && matches!(condition.as_ref(), None | Some(Precondition::Exists)) {
            return Err(AdminError::new(
                state,
                428,
                "precondition_required",
                "If-Match with the current revision ETag of what the request changes is required",
            ));
        }
        Ok(Self { condition, if_absent })
    }
}

pub(crate) async fn path<T: DeserializeOwned + Send>(
    parts: &mut Parts,
    state: &Arc<Management>,
) -> Result<T, AdminError> {
    Path::<T>::from_request_parts(parts, state)
        .await
        .map(|Path(value)| value)
        .map_err(|_| AdminError::new(state, 400, "invalid_path", "invalid resource or revision path"))
}

fn kind_of(state: &Management, name: &str) -> Result<Kind, AdminError> {
    Kind::parse(name).ok_or_else(|| AdminError::new(state, 404, "unknown_kind", "unknown resource kind"))
}

pub(crate) struct KindPath(pub(crate) Kind);

impl FromRequestParts<Arc<Management>> for KindPath {
    type Rejection = AdminError;

    async fn from_request_parts(parts: &mut Parts, state: &Arc<Management>) -> Result<Self, AdminError> {
        let name: String = path(parts, state).await?;
        Ok(Self(kind_of(state, &name)?))
    }
}

pub(crate) struct ResourcePath(pub(crate) Kind, pub(crate) String);

impl FromRequestParts<Arc<Management>> for ResourcePath {
    type Rejection = AdminError;

    async fn from_request_parts(parts: &mut Parts, state: &Arc<Management>) -> Result<Self, AdminError> {
        let (name, id): (String, String) = path(parts, state).await?;
        Ok(Self(kind_of(state, &name)?, id))
    }
}

pub(crate) struct RevisionPath(pub(crate) u64);

impl FromRequestParts<Arc<Management>> for RevisionPath {
    type Rejection = AdminError;

    async fn from_request_parts(parts: &mut Parts, state: &Arc<Management>) -> Result<Self, AdminError> {
        Ok(Self(path(parts, state).await?))
    }
}

pub(crate) struct AdminQuery<T>(pub(crate) T);

impl<T: DeserializeOwned + Send> FromRequestParts<Arc<Management>> for AdminQuery<T> {
    type Rejection = AdminError;

    async fn from_request_parts(parts: &mut Parts, state: &Arc<Management>) -> Result<Self, AdminError> {
        Query::<T>::from_request_parts(parts, state)
            .await
            .map(|Query(value)| Self(value))
            .map_err(|_| AdminError::new(state, 400, "invalid_query", "invalid query parameters"))
    }
}

/// Validate import media before reading its body, after query and conditions.
pub(crate) struct ImportType(pub(crate) bool);

impl FromRequestParts<Arc<Management>> for ImportType {
    type Rejection = AdminError;

    async fn from_request_parts(parts: &mut Parts, state: &Arc<Management>) -> Result<Self, AdminError> {
        let media_type = parts
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .unwrap_or("")
            .trim();
        let json = media_type.eq_ignore_ascii_case("application/json");
        if !json
            && ![
                "application/yaml",
                "application/x-yaml",
                "text/yaml",
                "text/x-yaml",
                "text/plain",
            ]
            .iter()
            .any(|allowed| media_type.eq_ignore_ascii_case(allowed))
        {
            return Err(AdminError::new(
                state,
                415,
                "unsupported_media_type",
                "use application/json for an export or application/yaml for a config",
            ));
        }
        Ok(Self(json))
    }
}

/// A body of at most `LIMIT` bytes.
pub(crate) struct LimitedBody<const LIMIT: usize = BODY_LIMIT>(pub(crate) Bytes);

impl<const LIMIT: usize> FromRequest<Arc<Management>> for LimitedBody<LIMIT> {
    type Rejection = AdminError;

    async fn from_request(request: Request, state: &Arc<Management>) -> Result<Self, AdminError> {
        let too_large = || {
            let detail = format!("request body exceeds the limit of {} KiB", LIMIT / 1024);
            AdminError::new(state, 413, "body_too_large", &detail)
        };
        if request.body().size_hint().lower() > LIMIT as u64 {
            return Err(too_large());
        }
        let mut stream = request.into_body().into_data_stream();
        let mut bytes = bytes::BytesMut::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| {
                if crate::http::body_limit::is_too_large(&e) {
                    AdminError::new(state, 413, "body_too_large", "request body exceeds the limit")
                } else {
                    AdminError::new(state, 400, "invalid_body", "could not read request body")
                }
            })?;
            if chunk.len() > LIMIT - bytes.len() {
                return Err(too_large());
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(Self(bytes.freeze()))
    }
}

impl<const LIMIT: usize> LimitedBody<LIMIT> {
    pub(crate) fn json<T: DeserializeOwned>(
        &self,
        state: &Management,
        resource: Option<&str>,
    ) -> Result<T, AdminError> {
        serde_json::from_slice(&self.0).map_err(|_| {
            AdminError(Box::new(error_at(
                state,
                400,
                "invalid_body",
                "invalid JSON request body",
                resource,
                None,
                &[],
            )))
        })
    }
}
