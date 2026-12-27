use std::collections::BTreeMap;

use ck_config::gostr::GoStr;
use serde_json::Value;

use super::{Client, CredentialSource, CredentialSources, Response};

impl Client {
    /// Original provider-rendered bytes, committed together by the running owner.
    pub async fn save_credentials(
        &self,
        documents: &[(String, Vec<u8>)],
        sources: &BTreeMap<String, CredentialSource>,
    ) -> Result<(), String> {
        self.apply_credential_changes(documents, &[], sources).await
    }

    pub async fn apply_credential_changes(
        &self,
        documents: &[(String, Vec<u8>)],
        deletions: &[String],
        sources: &BTreeMap<String, CredentialSource>,
    ) -> Result<(), String> {
        use base64::Engine as _;
        let deleted: Vec<_> = deletions
            .iter()
            .map(|name| {
                let source = sources.get(name).ok_or("credential deletion has no captured source")?;
                Ok(serde_json::json!({"name": name,"if_match":source.sha256}))
            })
            .collect::<Result<_, String>>()?;
        let mut body = serde_json::json!({"documents": documents.iter().map(|(name, bytes)| {
            let mut document = serde_json::json!({"name": name, "data": base64::engine::general_purpose::STANDARD.encode(bytes)});
            if let Some(source) = sources.get(name) {
                document["if_match"] = source.sha256.clone().into();
            } else {
                document["if_none_match"] = true.into();
            }
            document
        }).collect::<Vec<_>>()});
        if !deletions.is_empty() {
            body["deletions"] = deleted.into();
        }
        // A command's errors may reach a process log. Never copy an owner error body there.
        let refused = |status: u16, _: &[u8]| format!("HTTP {status}");
        self.commit_credential_batch(body, documents.len(), deletions.len(), refused)
            .await
    }

    async fn commit_credential_batch(
        &self,
        body: Value,
        saved: usize,
        deleted: usize,
        refused: impl FnOnce(u16, &[u8]) -> String,
    ) -> Result<(), String> {
        let (status, bytes) = self
            .request(
                wreq::Method::POST,
                "/admin/v0/credential-sources/batch",
                Some(body.to_string()),
            )
            .await?;
        if status != 200 {
            return Err(refused(status, &bytes));
        }
        let response: Value =
            serde_json::from_slice(&bytes).map_err(|_| "invalid credential batch response".to_owned())?;
        if response.get("status").and_then(Value::as_str) != Some("ok")
            || response.get("saved").and_then(Value::as_u64) != Some(saved as u64)
            || (deleted > 0 && response.get("deleted").and_then(Value::as_u64) != Some(deleted as u64))
        {
            return Err("credential batch was not acknowledged".into());
        }
        Ok(())
    }

    /// A normal dry-run command checks admission before any provider grant work.
    pub async fn credential_admission(&self) -> Result<(), String> {
        let body = serde_json::json!({"ops": []}).to_string();
        let revision = self.revision().await?;
        let Response {
            status, body: bytes, ..
        } = self
            .exchange(
                wreq::Method::POST,
                "/admin/v0/config/apply?dry_run=true",
                Some(body),
                Some(&revision.to_string()),
            )
            .await?;
        if status != 200 {
            return Err(format!("HTTP {status}"));
        }
        let response: Value =
            serde_json::from_slice(&bytes).map_err(|_| "invalid owner admission response".to_owned())?;
        if response["dry_run"] != true || response["written"] != false {
            return Err("owner admission was not acknowledged".into());
        }
        Ok(())
    }

    pub async fn credential_sources(&self) -> Result<CredentialSources, String> {
        use base64::Engine as _;
        let path = "/admin/v0/credential-sources?include_secrets=true";
        let (status, data) = self.request(wreq::Method::GET, path, None).await?;
        // A login failure may reach a process log. Never copy an owner error body there.
        if status != 200 {
            return Err(format!("HTTP {status}"));
        }
        let invalid = || "invalid credential source response".to_owned();
        let response: Value = serde_json::from_slice(&data).map_err(|_| invalid())?;
        let documents = response
            .get("credential_sources")
            .and_then(Value::as_array)
            .ok_or_else(invalid)?;
        let mut sources = BTreeMap::new();
        for document in documents {
            let name = document.get("name").and_then(Value::as_str).ok_or_else(invalid)?;
            let hash = document.get("sha256").and_then(Value::as_str).ok_or_else(invalid)?;
            if name.is_empty()
                || name.contains(['/', '\\', ':'])
                || name.chars().any(char::is_control)
                || !name.go_lower().ends_with(".json")
                || hash.len() != 64
                || !hash.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(invalid());
            }
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(document.get("data").and_then(Value::as_str).ok_or_else(invalid)?)
                .map_err(|_| invalid())?;
            if sources
                .insert(
                    name.to_owned(),
                    CredentialSource {
                        bytes,
                        sha256: hash.into(),
                    },
                )
                .is_some()
            {
                return Err(invalid());
            }
        }
        let auth_dir = response
            .get("auth_dir")
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty())
            .ok_or_else(invalid)?;
        Ok(CredentialSources {
            auth_dir: auth_dir.into(),
            documents: sources,
        })
    }

    /// Read the outbound proxy and, for binding, the SIWC client identifier, not the full export.
    pub async fn login_config(&self, read_identifier: bool) -> Result<ck_config::Config, String> {
        let mut document = ck_server::store::config_store::resources::export_json(0, &[], false);
        let resources = document["resources"].as_array_mut().expect("export envelope");
        if let Some(spec) = self
            .setting("/admin/v0/config/resources/setting/requests?include_secrets=true")
            .await?
        {
            resources.push(serde_json::json!({"kind": "setting", "id": "requests", "spec": spec}));
        }
        if read_identifier
            && let Some(oauth) = self.setting("/admin/v0/config/resources/setting/oauth").await?
            && let Some(identifier) = oauth.pointer("/providers/codex/signin-with-chatgpt-identifier")
        {
            let spec = serde_json::json!({"providers": {"codex": {"signin-with-chatgpt-identifier": identifier}}});
            resources.push(serde_json::json!({"kind": "setting", "id": "oauth", "spec": spec}));
        }
        Self::compile(document)
    }

    fn compile(document: Value) -> Result<ck_config::Config, String> {
        let resources = ck_server::store::config_store::resources::import_json(&document.to_string())
            .map_err(|_| "invalid owner configuration export".to_owned())?;
        ck_server::store::config_store::resources::config(&resources)
            .map(|(config, _)| config)
            .map_err(|_| "invalid owner configuration".to_owned())
    }

    /// One setting's spec; `None` only for the owner's structured `not_found`.
    async fn setting(&self, path: &str) -> Result<Option<Value>, String> {
        let (code, data) = self.request(wreq::Method::GET, path, None).await?;
        let body: Option<Value> = serde_json::from_slice(&data).ok();
        if code == 404 && body.as_ref().and_then(|b| b.pointer("/errors/0/code")) == Some(&Value::from("not_found")) {
            return Ok(None);
        }
        if code != 200 {
            return Err(format!("HTTP {code}"));
        }
        body.and_then(|mut b| b.get_mut("spec").map(Value::take))
            .ok_or_else(|| "invalid owner setting response".to_owned())
            .map(Some)
    }

    pub async fn delete_auth_file(&self, name: &str, version: &str) -> Result<(), String> {
        let body = serde_json::json!({"deletions": [{"name": name, "if_match": version}]});
        let refused = |status, data: &[u8]| self.http_error(status, data);
        self.commit_credential_batch(body, 0, 1, refused).await
    }

    pub async fn put_field(&self, path: &str, value: Value, revision: u64) -> Result<(), String> {
        let body = serde_json::json!({"ops": [{"op": "set", "path": path, "value": value}]}).to_string();
        let response = self
            .exchange(
                wreq::Method::POST,
                "/admin/v0/config/apply",
                Some(body),
                Some(&revision.to_string()),
            )
            .await?;
        if response.status == 412 {
            return Err("HTTP 412: configuration changed; review the refreshed value before retrying".into());
        }
        self.check_owner_commit(response.status, &response.body)
    }

    pub(super) fn check_owner_commit(&self, code: u16, body: &[u8]) -> Result<(), String> {
        if code != 200 {
            return Err(self.http_error(code, body));
        }
        let receipt: Value =
            serde_json::from_slice(body).map_err(|_| "invalid configuration commit response".to_owned())?;
        if receipt.get("revision").and_then(Value::as_u64).is_none() {
            return Err("configuration commit response has no revision".into());
        }
        Ok(())
    }
}
