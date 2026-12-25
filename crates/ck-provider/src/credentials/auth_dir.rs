//! Scanning the credential directory.

use super::*;

/// Every auth-dir JSON file (case-insensitive extension, top level only) that is or
/// links to a regular file, sorted by ID.
/// Like Go's `FileSynthesizer`, an unreadable or missing directory is an empty set:
/// it must never block publishing the rest of a valid config.
pub fn from_auth_dir(cfg: &Config) -> Vec<Credential> {
    scan_auth_dir(cfg).credentials
}

/// What one read of credential documents found.
#[derive(Default)]
pub struct AuthScan {
    pub credentials: Vec<Credential>,
    /// The files this read found empty or not valid JSON (Go v8.0.35
    /// `SynthesisContext.IncompleteFiles`); a caller keeps their last good credentials.
    pub incomplete: HashSet<PathBuf>,
    /// The SHA-256 of every file read, so the watcher records what it applied rather than
    /// what it observed before a later write.
    pub read: BTreeMap<PathBuf, [u8; 32]>,
}

/// [`from_auth_dir`], with the files it found incomplete and the hashes of what it read.
/// A file that cannot be read is skipped, as in Go's full scan.
pub fn scan_auth_dir(cfg: &Config) -> AuthScan {
    let entries = match std::fs::read_dir(&cfg.auth_dir) {
        Ok(entries) => entries,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(dir = %cfg.auth_dir.display(), error = %e, "cannot read auth dir");
            }
            return AuthScan::default();
        }
    };
    let documents = entries.flatten().filter_map(|entry| {
        if !entry.file_name().to_string_lossy().go_lower().ends_with(".json") {
            return None;
        }
        let path = entry.path();
        read_regular(&path).map(|data| (path, data))
    });
    scan_in_order(cfg, documents)
}

/// Scans exactly these credential documents, including nested and external paths.
/// Paths determine provenance; no working files are read.
pub fn scan_documents(cfg: &Config, documents: impl IntoIterator<Item = (PathBuf, Vec<u8>)>) -> AuthScan {
    let mut documents: Vec<_> = documents.into_iter().collect();
    documents.sort_by(|(a, _), (b, _)| a.cmp(b));
    scan_in_order(cfg, documents)
}

fn scan_in_order(cfg: &Config, documents: impl IntoIterator<Item = (PathBuf, Vec<u8>)>) -> AuthScan {
    let mut scan = AuthScan::default();
    for (path, data) in documents {
        scan.read.insert(path.clone(), Sha256::digest(&data).into());
        if serde_json::from_slice::<serde::de::IgnoredAny>(&data).is_err() {
            scan.incomplete.insert(path);
            continue;
        }
        match file_credential(&cfg.auth_dir, &path, &data) {
            Ok(Some(c)) => scan.credentials.push(c),
            Ok(None) => {}
            Err(e) => tracing::warn!(path = %path.display(), error = %e, "skipping auth file"),
        }
    }
    scan.credentials.sort_by(|a, b| a.id.cmp(&b.id));
    scan
}

/// The bytes of `path` when it is, or links to, a regular file: the rule the auth-folder
/// watcher observes by, so a credential is never kept for an entry the watcher cannot
/// see go away (a link to `/dev/null`, a FIFO, a folder). The type is checked before
/// opening (a FIFO would block) and again on the opened file, which is the one read.
pub fn read_regular(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut file = std::fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut data = Vec::new();
    file.read_to_end(&mut data).ok()?;
    Some(data)
}

/// All runtime credentials for a config: auth files, then config API keys.
pub fn load(cfg: &Config) -> Vec<Credential> {
    let mut all = from_auth_dir(cfg);
    all.extend(from_config(cfg));
    all
}

/// Go `AccessTokenSHA256`: hex SHA-256 of the metadata access token (`access_token`
/// or `accessToken`, top level or under `token`/`Token`), empty without one.
pub fn access_token_sha256(c: &Credential) -> String {
    use sha2::{Digest, Sha256};
    let pick = |m: &serde_json::Map<String, Json>| {
        ["access_token", "accessToken"].iter().find_map(|k| {
            m.get(*k)
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        })
    };
    let token = pick(&c.metadata).or_else(|| {
        ["token", "Token"]
            .iter()
            .find_map(|k| c.metadata.get(*k).and_then(Json::as_object).and_then(pick))
    });
    token.map_or_else(String::new, |t| {
        Sha256::digest(t.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    })
}

/// Go `Auth.EnsureIndex`: 16 hex chars of sha256 over a stable identity seed.
pub fn auth_index(c: &Credential) -> String {
    let attr = |k: &str| c.attributes.get(k).map(|s| s.trim()).unwrap_or_default();
    let seed = if !attr("auth_index_seed").is_empty() {
        format!("auth_index_seed:{}", attr("auth_index_seed"))
    } else {
        let provider = c.provider.trim().go_lower();
        let mut file = match &c.source {
            Source::File(p) => p.display().to_string(),
            Source::Config { .. } | Source::Runtime => String::new(),
        };
        for k in ["path", "source"] {
            if file.is_empty() {
                file = attr(k).to_owned();
            }
        }
        if file.is_empty() {
            file = c.id.trim().to_owned();
        }
        if file.go_lower().ends_with(".json") {
            let abs = std::path::absolute(&file).unwrap_or_else(|_| PathBuf::from(&file));
            let kind = c
                .str("type")
                .map(|t| t.trim().go_lower())
                .filter(|t| !t.is_empty())
                .unwrap_or(provider);
            format!("{kind}:{}", clean(&abs).display())
        } else {
            let (key, base) = (attr("api_key"), attr("base_url"));
            let prefix = if key.is_empty() {
                ""
            } else if !attr("compat_name").is_empty() || provider == "openai-compatibility" {
                "openai-compatibility"
            } else {
                match provider.as_str() {
                    "gemini" => "gemini-api-key",
                    "gemini-interactions" => "interactions-api-key",
                    "codex" => "codex-api-key",
                    "xai" => "xai-api-key",
                    "claude" => "claude-api-key",
                    "meta" => "meta-api-key",
                    _ => "",
                }
            };
            if !prefix.is_empty() {
                format!("{prefix}:{base}+{key}")
            } else if !c.id.trim().is_empty() {
                format!("id:{}", c.id.trim())
            } else {
                return String::new();
            }
        }
    };
    hex(&Sha256::digest(seed.as_bytes())[..8])
}

/// Go `filepath.Clean` for absolute Unix paths.
pub(super) fn clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::Normal(p) => out.push(p),
            _ => {}
        }
    }
    out
}
