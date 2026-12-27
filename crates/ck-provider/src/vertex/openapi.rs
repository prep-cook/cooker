//! The OpenAPI route of partner and open models.

use super::*;

impl VertexExecutor {
    /// The bearer credential of the `endpoints/openapi` route: the API key, or a fresh access
    /// token, which must not be empty.
    pub(crate) async fn openapi_key(&self, client: &wreq::Client, key: OpenApiKey) -> Result<String, ExecError> {
        match key {
            OpenApiKey::Key(key) => Ok(key),
            OpenApiKey::Account(account) => {
                let token = self.mint(client, &account).await?;
                if token.trim().is_empty() {
                    return Err(status_err(401, "missing access token"));
                }
                Ok(token)
            }
        }
    }
}

/// What the `endpoints/openapi` route authenticates with.
pub(crate) enum OpenApiKey {
    /// A service account, whose token is minted per request.
    Account(Map<String, Value>),
    Key(String),
}

/// The `endpoints/openapi` base URL and its credential, without contacting anyone: a service
/// account (also when the file carries an access token beside it) goes to its project's route;
/// an API key only to a third-party relay, since Google's hosts need OAuth.
pub(crate) fn openapi_route(credential: &Credential) -> Result<(String, OpenApiKey), ExecError> {
    let (key, base) = api_creds(credential);
    let has_account = matches!(credential.metadata.get("service_account"), Some(Value::Object(a)) if !a.is_empty());
    if key.is_empty() || has_account {
        let Auth::ServiceAccount {
            project,
            location,
            account,
        } = service_account(credential)?
        else {
            unreachable!("service_account answers a service account")
        };
        let location = vertex_openapi::location(credential, &location);
        let base = vertex_openapi::auth_base_url(credential);
        return Ok((
            vertex_openapi::service_account_base_url(&base, API_VERSION, &project, &location),
            OpenApiKey::Account(account),
        ));
    }
    if vertex_openapi::is_google_host(&base) {
        return Err(status_err(
            400,
            "vertex endpoints/openapi on aiplatform.googleapis.com requires service account credentials",
        ));
    }
    let location = vertex_openapi::location(credential, "");
    let project = vertex_openapi::auth_project_id(credential);
    Ok((
        vertex_openapi::api_key_base_url(&base, API_VERSION, &project, &location),
        OpenApiKey::Key(key),
    ))
}
