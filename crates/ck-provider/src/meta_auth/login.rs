//! Device login and saving its outcome.

use super::*;

/// The login record sdk/auth/meta.go builds before the token store merges and saves it.
pub(crate) fn login_metadata(storage: &TokenStorage, bundle: &Bundle) -> GoMap {
    let s = |v: &str| GoValue::String(v.to_owned());
    let n = |v: i64| GoValue::Number(v.to_string());
    let mut m = GoMap::new();
    m.insert("type".into(), s("meta"));
    m.insert("access_token".into(), s(&storage.access_token));
    m.insert("token_type".into(), s(&storage.token_type));
    m.insert("expires_in".into(), n(storage.expires_in));
    m.insert("expired".into(), s(&storage.expired));
    m.insert("last_refresh".into(), s(&storage.last_refresh));
    m.insert("base_url".into(), s(&storage.base_url));
    m.insert("auth_kind".into(), s("oauth"));
    if !storage.dca_expired.is_empty() {
        m.insert("dca_expired".into(), s(&storage.dca_expired));
    }
    if storage.dca_expires_at > 0 {
        m.insert("dca_expires_at".into(), n(storage.dca_expires_at));
    }
    for (key, value) in [
        ("api_key", &storage.api_key),
        ("dca_token", &storage.dca_token),
        ("email", &storage.email),
        ("name", &storage.name),
    ] {
        if !value.is_empty() {
            m.insert(key.into(), s(value));
        }
    }
    if let Some(minted) = &bundle.minted {
        m.insert("subs_tier_name".into(), s(&minted.subs_tier_name));
        m.insert("subs_tier_id".into(), s(&minted.subs_tier_id));
        m.insert("is_subs_active".into(), GoValue::Bool(minted.is_subs_active));
        m.insert("has_payment_method".into(), GoValue::Bool(minted.has_payment_method));
    }
    m
}

/// A saved login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginOutcome {
    pub path: PathBuf,
    pub label: String,
}

/// Builds and writes the credential for `bundle` the way Manager.Login and the file
/// token store do: merge an existing file's settings, normalize keys, validate the weight,
/// stamp `disabled`, then the custom writer.
pub fn save_login(
    auth_dir: &Path,
    bundle: &Bundle,
    now: DateTime<Utc>,
    save: Option<&crate::login_store::LoginSave>,
) -> Result<LoginOutcome, String> {
    let storage = create_token_storage(bundle, now);
    if storage.access_token.trim().is_empty() {
        return Err("meta token storage missing access token".into());
    }
    let file_name = credential_file_name(&storage.email, &storage.dca_token);
    let label = match storage.email.trim() {
        "" => "Meta".to_owned(),
        email => email.to_owned(),
    };
    let path = auth_dir.join(&file_name);
    crate::login_store::save_login(save, std::slice::from_ref(&path), || {
        let mut metadata = login_metadata(&storage, bundle);
        let mut disabled = false;
        // Manager.Login merges only a cleanly decoded, non-empty existing file.
        if let Ok(raw) = std::fs::read(&path)
            && let Some((existing, true)) = go_map_from_json(&raw)
            && !existing.is_empty()
            && let Some(flag) = merge_existing(&mut metadata, &existing, "meta")
        {
            disabled = flag;
        }
        crate::credentials::normalize_document(&mut metadata);
        if let Some(weight) = metadata.get("weight") {
            let json: Value = serde_json::from_slice(&weight.marshal()).unwrap_or(Value::Null);
            crate::credentials::parse_weight(&json)
                .map_err(|e| format!("auth filestore: invalid metadata weight: {e}"))?;
        }
        metadata.insert("disabled".into(), GoValue::Bool(disabled));
        save_token_file(&path, &storage, &metadata).map_err(|e| format!("meta token storage: {e}"))
    })?;
    Ok(LoginOutcome { path, label })
}

/// `--meta-login`: device flow through `requests.proxy-url`, then the credential file in
/// `auth-dir`.
pub async fn login(
    cfg: &ck_config::Config,
    no_browser: bool,
    save: Option<crate::login_store::LoginSave>,
) -> Result<PathBuf, ExecError> {
    let proxy = crate::proxy::Proxy::parse(cfg.proxy_url());
    let client = crate::proxy::GoClients::new(crate::proxy::Hooks::default()).get(&proxy);
    let mut auth = MetaAuth::new(client);
    if let Some(base) = crate::sign_in::test_provider() {
        auth = auth
            .with_auth_host(&base)
            .with_mint_url(&format!("{base}/muse-code/key"))
            .with_poll_unit(crate::sign_in::TEST_POLL);
    }
    let outcome = login_with(auth, &cfg.auth_dir, no_browser, save).await.map_err(|e| {
        ExecError::local(
            500,
            FailureScope::Credential,
            format!("Meta authentication failed: {e}"),
        )
    })?;
    Ok(outcome.path)
}

pub(crate) async fn login_with(
    auth: MetaAuth,
    auth_dir: &Path,
    no_browser: bool,
    save: Option<crate::login_store::LoginSave>,
) -> Result<LoginOutcome, String> {
    println!("Starting Meta (Muse) authentication...");
    let code = auth
        .start_device_flow()
        .await
        .map_err(|e| format!("meta: failed to start device flow: {e}"))?;
    let url = match code.verification_uri_complete.trim() {
        "" => code.verification_uri.trim(),
        complete => complete,
    };
    print!("\nTo authenticate, please visit:\n{url}\n\n");
    if !code.user_code.is_empty() {
        print!("Then enter this code: {}\n\n", code.user_code);
    }
    if !no_browser {
        if open_browser(url) {
            println!("Browser opened automatically.");
        } else {
            tracing::warn!("No browser available; please open the URL manually");
        }
    }
    println!("Waiting for authorization...");
    if code.expires_in > 0 {
        println!("(This will timeout in {} seconds if not authorized)", code.expires_in);
    }
    let bundle = auth
        .wait_for_authorization(&code)
        .await
        .map_err(|e| format!("meta: {e}"))?;
    let auth_dir = auth_dir.to_owned();
    let now = auth.now();
    tokio::task::spawn_blocking(move || save_login(&auth_dir, &bundle, now, save.as_ref()))
        .await
        .map_err(|_| "meta: credential publication failed".to_owned())?
}
