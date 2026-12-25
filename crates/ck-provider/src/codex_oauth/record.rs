//! The credential file written after a login.

use super::*;

/// `CredentialFileName(email, plan, hash, true)`.
pub fn credential_file_name(email: &str, plan: &str, account_hash: &str) -> String {
    let email = email.trim();
    let plan: Vec<String> = plan
        .trim()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(GoStr::go_lower)
        .collect();
    let plan = plan.join("-");
    let hash = account_hash.trim();
    match (hash.is_empty(), plan.is_empty()) {
        (false, true) => format!("codex-{hash}-{email}.json"),
        (false, false) => format!("codex-{hash}-{email}-{plan}.json"),
        (true, true) => format!("codex-{email}.json"),
        (true, false) => format!("codex-{email}-{plan}.json"),
    }
}

/// `buildAuthRecord` + `CodexTokenStorage` + `MergeMetadata`: the file name and the JSON
/// object Go saves after a login.
pub fn login_record(tokens: &Tokens, last_refresh: &str) -> Result<(String, Map<String, Value>), ExecError> {
    if tokens.email.is_empty() {
        return Err(oauth_error(502, "codex token storage missing account information"));
    }
    let mut plan = match tokens.plan_type.trim() {
        "" => DEFAULT_PLAN.to_owned(),
        plan => plan.to_owned(),
    };
    let mut hash = String::new();
    if let Some(claims) = (!tokens.id_token.is_empty())
        .then(|| parse_jwt(&tokens.id_token))
        .flatten()
    {
        if !claims.plan.trim().is_empty() {
            plan = claims.plan.trim().to_owned();
        }
        let account = claims.account_id.trim();
        if !account.is_empty() {
            hash = Sha256::digest(account.as_bytes())[..4]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
        }
    }
    let name = credential_file_name(&tokens.email, &plan, &hash);
    let mut record = Map::new();
    for (k, v) in [
        ("id_token", &tokens.id_token),
        ("access_token", &tokens.access_token),
        ("refresh_token", &tokens.refresh_token),
        ("account_id", &tokens.account_id),
        ("last_refresh", &last_refresh.to_owned()),
        ("email", &tokens.email),
        ("type", &"codex".to_owned()),
        ("expired", &tokens.expired),
        ("plan_type", &plan),
    ] {
        record.insert(k.into(), Value::String(v.clone()));
    }
    record.insert("disabled".into(), Value::Bool(false));
    Ok((name, record))
}

/// `MergeExistingAuthMetadata`: keep non-token fields the user set on an older file.
fn merge_existing(record: &mut Map<String, Value>, existing: Map<String, Value>) {
    const TOKEN_KEYS: &[&str] = &[
        "access_token",
        "refresh_token",
        "id_token",
        "session_id",
        "expired",
        "last_refresh",
        "expires_in",
        "timestamp",
        "token_type",
        "user_code",
        "verification_uri",
        "verification_uri_complete",
    ];
    // Go's fresh login metadata has no `disabled`, so MergeExistingAuthMetadata keeps an
    // existing boolean and FileStore.Save writes it; anything else becomes false.
    let disabled = existing.get("disabled").and_then(Value::as_bool).unwrap_or(false);
    for (k, v) in existing {
        if TOKEN_KEYS.contains(&k.trim().to_ascii_lowercase().as_str()) {
            continue;
        }
        record.entry(k).or_insert(v);
    }
    record.insert("disabled".into(), Value::Bool(disabled));
}

/// Go `json.NewEncoder(f).Encode(map)`: sorted keys, HTML-escaped strings, final newline.
pub fn encode_go_json(value: &Value) -> String {
    fn write(out: &mut String, value: &Value) {
        match value {
            Value::Object(map) => {
                let sorted: BTreeMap<&String, &Value> = map.iter().collect();
                out.push('{');
                for (i, (k, v)) in sorted.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&crate::codex_json::go_quote(k, true));
                    out.push(':');
                    write(out, v);
                }
                out.push('}');
            }
            Value::Array(items) => {
                out.push('[');
                for (i, v) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write(out, v);
                }
                out.push(']');
            }
            Value::String(s) => out.push_str(&crate::codex_json::go_quote(s, true)),
            other => out.push_str(&other.to_string()),
        }
    }
    let mut out = String::new();
    write(&mut out, value);
    out.push('\n');
    out
}

/// Writes a login record into `auth_dir` (atomic, 0600), merging an existing file the way
/// Go's login manager does. Blocking.
pub fn write_login(
    auth_dir: &Path,
    tokens: &Tokens,
    save: Option<&crate::login_store::LoginSave>,
) -> Result<PathBuf, ExecError> {
    let (name, mut record) = login_record(tokens, &rfc3339(Local::now()))?;
    if name.contains(['/', '\\']) {
        return Err(oauth_error(400, "invalid credential email filename"));
    }
    let path = auth_dir.join(&name);
    crate::login_store::save_login(save, std::slice::from_ref(&path), || {
        if let Ok(raw) = std::fs::read(&path)
            && let Ok(existing) = serde_json::from_slice::<Map<String, Value>>(&raw)
        {
            merge_existing(&mut record, existing);
        }
        let text = encode_go_json(&Value::Object(record));
        // Keep the private atomic writer; the durable owner holds the stable lock.
        publish(auth_dir, &path, text.as_bytes()).map_err(|_| "cannot publish codex credential".to_owned())
    })
    .map_err(|error| oauth_error(500, &error))?;
    Ok(path)
}

pub(crate) fn publish(dir: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)?;
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).map_err(std::io::Error::other)?;
    let temp = dir.join(format!(
        ".codex-{}.tmp",
        nonce.iter().map(|b| format!("{b:02x}")).collect::<String>()
    ));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&temp, path)?;
        // Go never syncs the folder, and Windows cannot open one as a file.
        #[cfg(unix)]
        std::fs::File::open(dir)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}
