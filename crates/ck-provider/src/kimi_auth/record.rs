//! The credential file and its refresh patch.

use super::*;

pub(super) fn tokens(wire: TokenWire) -> Option<Tokens> {
    let access = wire.access_token.unwrap_or_default();
    if access.is_empty() {
        return None;
    }
    let expires_in = wire.expires_in.unwrap_or(0.0);
    Some(Tokens {
        access_token: access,
        refresh_token: wire.refresh_token.unwrap_or_default(),
        token_type: wire.token_type.unwrap_or_default(),
        expires_at: if expires_in > 0.0 {
            Utc::now().timestamp() + expires_in as i64
        } else {
            0
        },
        scope: wire.scope.unwrap_or_default(),
    })
}

fn expiry_string(expires_at: i64) -> Option<String> {
    (expires_at > 0)
        .then(|| Utc.timestamp_opt(expires_at, 0).single().map(rfc3339_utc))
        .flatten()
}

/// Metadata patch for a successful refresh (KimiExecutor.Refresh). `base_url` is the
/// effective base the executor resolved for this credential.
pub fn refresh_patch(credential: &Credential, tokens: &Tokens, base_url: &str, now_local: String) -> MetadataPatch {
    let domain = resolve_domain(credential);
    let mut patch = MetadataPatch::default();
    patch
        .set
        .insert("access_token".into(), tokens.access_token.clone().into());
    if !tokens.refresh_token.is_empty() {
        patch
            .set
            .insert("refresh_token".into(), tokens.refresh_token.clone().into());
    }
    if let Some(expired) = expiry_string(tokens.expires_at) {
        patch.set.insert("expired".into(), expired.into());
    }
    if credential.str("type").is_none_or(str::is_empty) {
        let kind = if is_ai_domain(domain) { "kimi-ai" } else { "kimi" };
        patch.set.insert("type".into(), kind.into());
    }
    if !credential.metadata.contains_key("domain") {
        patch.set.insert("domain".into(), domain.into());
    }
    if !credential.metadata.contains_key("base_url") {
        patch.set.insert("base_url".into(), base_url.into());
    }
    patch.set.insert("last_refresh".into(), now_local.into());
    patch
}

/// A finished login: the credential file name and its JSON object.
#[derive(Clone)]
pub struct LoginRecord {
    pub file_name: String,
    pub metadata: Map<String, Value>,
    pub label: String,
}

/// Builds the saved credential exactly as Go's token storage plus flattened metadata,
/// including FileStore's `disabled: false`.
pub fn login_record(provider: &str, tokens: &Tokens, device_id: &str, now_ms: i64) -> LoginRecord {
    let ai = provider != "kimi";
    let (domain, prefix, display) = if ai {
        (DOMAIN_AI, "kimi-ai", "Kimi.ai")
    } else {
        (DOMAIN_COM, "kimi", "Kimi")
    };
    let base_url = api_base(domain);
    let mut metadata = Map::new();
    // Typed fields first (KimiTokenStorage tags), then metadata overrides them.
    metadata.insert("access_token".into(), tokens.access_token.clone().into());
    metadata.insert("refresh_token".into(), tokens.refresh_token.clone().into());
    metadata.insert("token_type".into(), tokens.token_type.clone().into());
    if !tokens.scope.is_empty() {
        metadata.insert("scope".into(), tokens.scope.clone().into());
    }
    let device_id = device_id.trim();
    if !device_id.is_empty() {
        metadata.insert("device_id".into(), device_id.into());
    }
    if let Some(expired) = expiry_string(tokens.expires_at) {
        metadata.insert("expired".into(), expired.clone().into());
    }
    metadata.insert("type".into(), provider.into());
    metadata.insert("domain".into(), domain.into());
    metadata.insert("base_url".into(), base_url.into());
    for (k, v) in [
        ("type", json!(provider)),
        ("access_token", json!(tokens.access_token)),
        ("refresh_token", json!(tokens.refresh_token)),
        ("token_type", json!(tokens.token_type)),
        ("scope", json!(tokens.scope)),
        ("timestamp", json!(now_ms)),
        ("domain", json!(domain)),
        ("base_url", json!(base_url)),
        ("disabled", json!(false)),
    ] {
        metadata.insert(k.into(), v);
    }
    LoginRecord {
        file_name: format!("{prefix}-{now_ms}.json"),
        metadata,
        label: format!("{display} User"),
    }
}

/// Go `json.Encoder` output of a credential map: sorted keys, two-space indent, newline.
pub(crate) fn encode_credential(metadata: &Map<String, Value>) -> String {
    String::from_utf8_lossy(&GoValue::from_json(&Value::Object(metadata.clone())).encode_indented()).into_owned()
}

/// Writes a credential file atomically with mode 0600 in a 0700 directory.
///
/// Go uses `os.Create` (0666 before umask) and an in-place write; on Unix a private temp
/// file and rename is the deliberate, safer choice here (contracts review). Windows has
/// no mode bits, so it gets Go's behaviour: create the directory, then create or
/// truncate the file in place.
#[cfg(not(unix))]
pub(crate) fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(path.parent().unwrap_or_else(|| Path::new(".")))?;
    std::fs::write(path, contents)
}

/// Writes a credential file atomically with mode 0600 in a 0700 directory.
///
/// Go uses `os.Create` (0666 before umask) and an in-place write; a private temp file and
/// rename is the deliberate, safer choice here (contracts review).
#[cfg(unix)]
pub(crate) fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(directory)?;
    let mut suffix = [0u8; 8];
    getrandom::fill(&mut suffix).map_err(std::io::Error::other)?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("credential");
    let temporary = directory.join(format!(
        ".{name}.{}.tmp",
        suffix.iter().map(|b| format!("{b:02x}")).collect::<String>()
    ));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(contents)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)?;
        std::fs::File::open(directory)?.sync_all()
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// Writes a finished login into `auth_dir` under its Go file name (management
/// `kimi-auth-url`); returns the path.
pub fn write_login(auth_dir: &Path, record: &LoginRecord) -> Result<PathBuf, ExecError> {
    let path = auth_dir.join(&record.file_name);
    write_private(&path, encode_credential(&record.metadata).as_bytes())
        .map_err(|_| auth_error(500, "kimi: cannot write credential file"))?;
    Ok(path)
}
