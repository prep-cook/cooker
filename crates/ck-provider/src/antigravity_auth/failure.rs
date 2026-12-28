use super::*;
use crate::proxy::{RawUpstream, Route, SendError};

/// A failed auth step and any status received from the provider.
#[derive(Debug, Clone, PartialEq)]
pub struct AuthError {
    pub status: Option<u16>,
    pub message: String,
    pub retry_after: Option<Duration>,
    failure: Failure,
    pub(super) retry_project: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum Failure {
    Invalid,
    Transport,
    Timeout,
}

impl AuthError {
    pub(super) fn plain(message: impl Into<String>) -> Self {
        Self {
            status: None,
            message: message.into(),
            retry_after: None,
            failure: Failure::Invalid,
            retry_project: false,
        }
    }

    pub(super) fn http(status: u16, message: impl Into<String>) -> Self {
        Self {
            status: Some(status),
            ..Self::plain(message)
        }
    }

    pub(super) fn timeout(message: &str) -> Self {
        Self {
            failure: Failure::Timeout,
            ..Self::plain(message)
        }
    }

    pub fn is_transport(&self) -> bool {
        self.failure == Failure::Transport
    }

    pub fn is_timeout(&self) -> bool {
        self.failure == Failure::Timeout
    }

    pub(super) fn wrap(self, prefix: &str) -> Self {
        Self {
            message: format!("{prefix}: {}", self.message),
            ..self
        }
    }
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl OAuth {
    pub(super) async fn request_auth(
        &self,
        step: &str,
        url: &str,
        headers: GoHeaders,
        body: Option<Vec<u8>>,
        timeout: Option<Duration>,
    ) -> Result<RawUpstream, AuthError> {
        let method = if body.is_some() {
            wreq::Method::POST
        } else {
            wreq::Method::GET
        };
        let route = |_: &url::Url| {
            Ok(Route {
                client: self.client.clone(),
                order: None,
            })
        };
        proxy::send_request_raw(&route, method, url, headers, body.map(Bytes::from), timeout)
            .await
            .map_err(|error| {
                let (failure, status) = match &error {
                    SendError::Timeout { .. } => (Failure::Timeout, None),
                    SendError::Transport { error, .. } if error.is_timeout() => (Failure::Timeout, None),
                    SendError::Transport { .. } => (Failure::Transport, None),
                    SendError::Local {
                        error, redirect_status, ..
                    } => {
                        let failure = if redirect_status.is_none() && error.scope == FailureScope::Transport {
                            Failure::Transport
                        } else {
                            Failure::Invalid
                        };
                        (failure, *redirect_status)
                    }
                };
                let safe = proxy::sanitize(error);
                AuthError {
                    status,
                    failure,
                    retry_project: safe.scope == FailureScope::Transport,
                    ..AuthError::plain(format!("{step}: {}", String::from_utf8_lossy(&safe.body)))
                }
            })
    }
}

pub(super) async fn read_auth(step: &str, upstream: RawUpstream, limit: usize) -> Result<Bytes, AuthError> {
    let status = upstream.status;
    proxy::read_all(upstream.body, limit, false).await.map_err(|error| {
        if !(200..300).contains(&status) {
            return AuthError {
                retry_project: true,
                ..AuthError::http(status, prepare::status_message(step, status, b""))
            };
        }
        let transport = error.get_ref().and_then(|cause| cause.downcast_ref::<wreq::Error>());
        let failure = if error.kind() == std::io::ErrorKind::TimedOut || transport.is_some_and(wreq::Error::is_timeout)
        {
            Failure::Timeout
        } else if transport.is_some() {
            Failure::Transport
        } else {
            Failure::Invalid
        };
        AuthError {
            failure,
            retry_project: true,
            ..AuthError::plain(format!("{step}: upstream request failed"))
        }
    })
}
