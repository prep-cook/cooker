//! Models served on the OpenAPI and Interactions routes.

use super::*;

impl VertexExecutor {
    /// Go d9451cb6 `executeOpenAPI` / `executeOpenAPIStream`: the OpenAI-compatible
    /// executor's chat request at the credential's endpoints/openapi base.
    pub(super) async fn openapi(
        &self,
        credential: &Credential,
        req: ExecRequest,
        cfg: &Config,
    ) -> Result<ExecResponse, ExecError> {
        let client = self.client(credential, cfg);
        let credentials = self.openapi_credentials(&client, credential).await;
        // Go reports a credential failure as the Vertex executor and everything after
        // it through `OpenAICompatExecutor`'s reporter; both name the normalized model.
        let executor = if credentials.is_ok() {
            "OpenAICompatExecutor"
        } else {
            "GeminiVertexExecutor"
        };
        req.usage
            .delegated_executor(executor, &parse_suffix(&req.model).model_name);
        let (base_url, token, api_auth) = credentials?;
        crate::openai_compat::chat_with(&client, credential, req, cfg, (&base_url, &token, api_auth), None).await
    }

    /// `resolveOpenAPICredentials`: the route's base URL, then the bearer credential.
    async fn openapi_credentials(
        &self,
        client: &wreq::Client,
        credential: &Credential,
    ) -> Result<(String, String, bool), ExecError> {
        let (base, key) = openapi_route(credential)?;
        let api_auth = matches!(key, OpenApiKey::Key(_));
        Ok((base, self.openapi_key(client, key).await?, api_auth))
    }

    /// The bearer credential of the `endpoints/openapi` route: the API key, or a fresh access
    /// token, which must not be empty.
    pub(crate) async fn openapi_key(&self, client: &wreq::Client, key: OpenApiKey) -> Result<String, ExecError> {
        match key {
            OpenApiKey::Key(key) => Ok(key),
            OpenApiKey::Account(account) => {
                let token = self.mint(client, &account).await?;
                if token.trim().is_empty() {
                    return Err(g::status_err(401, "missing access token"));
                }
                Ok(token)
            }
        }
    }

    /// Go 2d5351b3 `executeInteractions` / `executeInteractionsStream`: the Interactions
    /// request as the Gemini executor builds it, at `<base>/v1beta1/interactions`
    /// (under `projects/<project>/locations/global` when a project is known).
    pub(super) async fn interactions(
        &self,
        credential: &Credential,
        req: &ExecRequest,
        cfg: &Config,
    ) -> Result<ExecResponse, ExecError> {
        let body = g::interactions_body(req, cfg)?;
        let (key, mut base) = api_creds(credential);
        let (project, account) = if key.is_empty() {
            let Auth::ServiceAccount { project, account, .. } = service_account(credential)? else {
                unreachable!("service_account answers a service account")
            };
            if let Some(attr) = credential.attributes.get("base_url").filter(|b| !b.is_empty()) {
                base = attr.trim().to_owned();
            }
            (project, Some(account))
        } else {
            (credential.str("project_id").unwrap_or_default().to_owned(), None)
        };
        // Go builds the request before the token exchange: a URL it rejects fails
        // without a token request.
        let url = interactions_url(&base, &project, req.stream);
        check_url(&url)?;
        let client = self.client(credential, cfg);
        let mut headers = GoHeaders::new();
        headers.set("Content-Type", "application/json");
        match account {
            Some(account) => {
                let token = vertex_auth::access_token(&client, &account, (self.now)())
                    .await
                    .map_err(|error| {
                        tracing::error!(%error, "vertex executor: interactions access token error");
                        g::status_err(500, "internal server error")
                    })?;
                if token.trim().is_empty() {
                    return Err(g::status_err(401, "missing access token"));
                }
                headers.set("Authorization", format!("Bearer {token}"));
            }
            None => headers.set("x-goog-api-key", &key),
        }
        g::set_custom_headers(&mut headers, credential, req);
        if !key.is_empty() {
            headers.set("User-Agent", "cooker");
        }
        g::interactions_revision(&mut headers, req);
        g::interactions_exchange(req, credential, PROVIDER, &client, &url, headers, body).await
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
        return Err(g::status_err(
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
