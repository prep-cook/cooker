//! Device login.

use super::*;

/// `--xai-login`: device flow through `requests.proxy-url`, then the credential file.
pub async fn login(
    cfg: &Config,
    no_browser: bool,
    save: Option<crate::login_store::LoginSave>,
) -> Result<PathBuf, ExecError> {
    let client = GoClients::new(Default::default()).get(&Proxy::parse(cfg.proxy_url()));
    let mut auth = XaiAuth::new(client);
    if let Some(base) = crate::sign_in::test_provider() {
        auth = auth
            .with_issuer_origin(&base)
            .with_min_poll_interval(crate::sign_in::TEST_POLL);
    }
    login_with(auth, &cfg.auth_dir, no_browser, save).await
}

pub async fn login_with(
    auth: XaiAuth,
    auth_dir: &Path,
    no_browser: bool,
    save: Option<crate::login_store::LoginSave>,
) -> Result<PathBuf, ExecError> {
    println!("Starting xAI authentication...");
    let code = auth.start_device_flow().await.map_err(|e| {
        auth_error(
            e.status,
            format!("xai: failed to start device flow: {}", String::from_utf8_lossy(&e.body)),
        )
    })?;
    let url = if code.verification_uri_complete.trim().is_empty() {
        code.verification_uri.trim()
    } else {
        code.verification_uri_complete.trim()
    };
    print!("\nTo authenticate, please visit:\n{url}\n\n");
    if !code.user_code.is_empty() {
        print!("Then enter this code: {}\n\n", code.user_code);
    }
    if !no_browser && crate::sign_in::open_browser(url) {
        println!("Browser opened automatically.");
    }
    println!("Waiting for authorization...");
    if code.expires_in > 0 {
        println!("(This will timeout in {} seconds if not authorized)", code.expires_in);
    }
    let tokens = auth
        .poll(&code)
        .await
        .map_err(|e| auth_error(e.status, format!("xai: {}", String::from_utf8_lossy(&e.body))))?;
    if tokens.access_token.trim().is_empty() {
        return Err(auth_error(502, "xai token storage missing access token"));
    }
    let record = login_record(
        &tokens,
        &rfc3339_utc(Utc::now()),
        &code.token_endpoint,
        Utc::now().timestamp_millis(),
    );
    let path = auth_dir.join(&record.file_name);
    let target = path.clone();
    let metadata = record.metadata;
    tokio::task::spawn_blocking(move || {
        crate::login_store::save_login(save.as_ref(), std::slice::from_ref(&target), || {
            let existing = std::fs::read(&target).ok().filter(|raw| !raw.is_empty());
            let document = GoValue::Object(saved_document(metadata, existing.as_deref())?);
            crate::login_store::write_private(&target, &document.encode_indented())
                .map_err(|_| "xai: cannot write credential file".to_owned())
        })
    })
    .await
    .map_err(|_| auth_error(500, "xai: credential publication failed"))?
    .map_err(|error| auth_error(500, error))?;
    Ok(path)
}
