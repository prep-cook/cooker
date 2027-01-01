//! Editing a credential.
use super::codex_lock::{CodexLock, with_codex_lock};
use super::document::{Committed, memory_hash};
use super::reply::Refusal;
use super::save::{committed, note_disabled, patch_error, save_file_backed};
use super::secrets::{SENSITIVE_NOTE, UNUSABLE_PROXY, note_holds_secret, unusable_proxy};
use super::values::{go_bool, int_value};
use crate::management::api::Management;
use crate::runtime::credential_store::PatchError;
use axum::http::{HeaderName, HeaderValue};
use ck_config::resources::{SECRET, resolve_proxy_password};
use ck_provider::credential::{Credential, Source, canonical_metadata_key};
use ck_provider::credentials;
use ck_provider::gostr::GoStr;
use ck_provider::json::GoValue;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

/// Go `syncAuthFileMetadataFields`: attributes that mirror the patched metadata roots.
/// Used for runtime-only credentials, which are not re-synthesized after a patch.
fn sync_patched_attributes(c: &mut Credential, roots: &[String]) {
    let touched = |r: &str| roots.iter().any(|x| x == r);
    let text = |c: &Credential, key: &str| c.metadata.get(key).and_then(Value::as_str).map(|s| s.trim().to_owned());
    for key in ["prefix", "proxy_url"] {
        if touched(key) {
            match text(c, key) {
                Some(v) => {
                    c.attributes.insert(key.into(), v);
                }
                None => {
                    c.attributes.remove(key);
                }
            }
        }
    }
    if touched("excluded_models") {
        // Go `ApplyAuthExcludedModelsMeta`: only the credential's own rules.
        let (rules, _) = credentials::excluded_models_from_metadata(&c.metadata);
        let mut rules: Vec<String> = rules.iter().map(|r| r.go_lower()).collect();
        rules.sort();
        rules.dedup();
        if rules.is_empty() {
            c.attributes.remove("excluded_models");
        } else {
            c.attributes.insert("excluded_models".into(), rules.join(","));
        }
    }
    if touched("headers") {
        sync_headers(c);
    }
    if touched("priority") {
        match c.metadata.get("priority").and_then(int_value) {
            Some(0) => {
                c.attributes.remove("priority");
            }
            Some(p) => {
                c.attributes.insert("priority".into(), p.to_string());
            }
            None => {
                c.attributes.remove("priority");
                c.attributes.remove("file_priority");
            }
        }
    }
    if touched("weight") {
        match c.metadata.get("weight").map(credentials::parse_weight) {
            Some(Ok(w)) => {
                c.attributes.insert("weight".into(), w.to_string());
            }
            _ => {
                c.attributes.remove("weight");
            }
        }
    }
    if touched("note") {
        match text(c, "note").filter(|n| !n.is_empty()) {
            Some(note) => {
                c.attributes.insert("note".into(), note);
            }
            None => {
                c.attributes.remove("note");
            }
        }
    }
    if touched("websockets") {
        match go_bool(c.metadata.get("websockets")) {
            Some(w) => {
                c.attributes.insert("websockets".into(), w.to_string());
            }
            None => {
                c.attributes.remove("websockets");
            }
        }
    }
    if touched("disabled")
        && let Some(d) = go_bool(c.metadata.get("disabled"))
    {
        c.disabled = d;
    }
}

fn sync_headers(c: &mut Credential) {
    c.attributes.retain(|k, _| !k.starts_with("header:"));
    if let Some(Value::Object(headers)) = c.metadata.get("headers") {
        c.attributes.extend(headers.iter().filter_map(|(k, v)| {
            let (k, v) = (k.trim(), v.as_str()?.trim());
            (!k.is_empty() && !v.is_empty()).then(|| (format!("header:{k}"), v.to_owned()))
        }));
    }
}

/// One `fields` member: its canonical path, the value the handlers check and the
/// value as Go decoded it.
struct Field {
    path: String,
    value: Value,
    raw: GoValue,
}

/// `raw` as serde holds it, refused when a number is past f64 or the file would nest
/// past serde's 128 levels: `depth` is the objects its path puts around it, the file's
/// root included, so a scalar alone can reach the limit.
fn serde_value(raw: &GoValue, depth: usize) -> Option<Value> {
    let mut deepest = depth;
    let mut stack = vec![(raw, depth)];
    while let Some((v, d)) = stack.pop() {
        match v {
            GoValue::Array(items) => stack.extend(items.iter().map(|i| (i, d + 1))),
            GoValue::Object(map) => stack.extend(map.values().map(|i| (i, d + 1))),
            _ => continue,
        }
        deepest = deepest.max(d + 1);
    }
    if deepest >= 128 {
        return None;
    }
    serde_json::from_slice(&raw.marshal()).ok()
}

/// The first segment of a dotted path.
fn root(path: &str) -> &str {
    path.split('.').next().unwrap_or_default().trim()
}

/// The members of the request under their canonical paths. The canonical spelling wins over
/// a config-style alias.
fn named(req: &BTreeMap<String, GoValue>) -> Result<Vec<Field>, Refusal> {
    let mut fields: Vec<Field> = Vec::new();
    let mut canonical_flag: Vec<bool> = Vec::new();
    for (key, raw) in req {
        let mut parts: Vec<String> = key.trim().split('.').map(|p| p.trim().to_owned()).collect();
        let original_root = parts[0].clone();
        parts[0] = canonical_metadata_key(&original_root).to_owned();
        let path = parts.join(".");
        let is_canonical = original_root == parts[0];
        // ponytail: serde holds the value the handlers check, so a number past f64
        // (`1e400`) or nesting past serde's 128 levels, which no load reads, is refused.
        let Some(value) = serde_value(raw, parts.len()) else {
            return Err(Refusal::invalid(format!("invalid field {path}")));
        };
        let field = Field {
            path,
            value,
            raw: raw.clone(),
        };
        if let Some(i) = fields.iter().position(|f| f.path == field.path) {
            if canonical_flag[i] != is_canonical {
                if is_canonical {
                    fields[i] = field;
                    canonical_flag[i] = true;
                }
                continue;
            }
            let first = &fields[i].path;
            return Err(Refusal::invalid(format!(
                "fields {first:?} and {key:?} refer to the same field"
            )));
        }
        fields.push(field);
        canonical_flag.push(is_canonical);
    }
    Ok(fields)
}

/// Takes `request_retry` out of `fields`: `Some(None)` removes it.
fn take_retry(fields: &mut Vec<Field>) -> Result<Option<Option<i64>>, Refusal> {
    let mut retry: Option<Option<i64>> = None;
    for Field { path, raw, .. } in &*fields {
        if root(path) == "request_retry" && path != "request_retry" {
            return Err(Refusal::invalid("request_retry does not support nested fields"));
        }
        if path == "request_retry" {
            // `json.Number.Int64`: the literal as a base-10 integer.
            let literal = match raw {
                GoValue::Null => Some(None),
                GoValue::Number(n) => n.parse::<i64>().ok().map(|v| Some(v).filter(|v| *v >= 0)),
                _ => None,
            };
            retry = Some(literal.ok_or_else(|| Refusal::invalid("request_retry must be an integer or null"))?);
        }
    }
    fields.retain(|f| f.path != "request_retry");
    Ok(retry)
}

/// Go `PatchAuthFileFields`: dotted metadata paths, `weight`, `request_retry` and a merging
/// `headers` field, on the credential `id` while its document hash is `expected`. A body of
/// `disabled` alone switches the credential, which an API key of the configuration also
/// takes ([`super::status`]).
pub(in crate::management::api) async fn patch(
    state: &Arc<Management>,
    id: String,
    expected: String,
    body: &[u8],
) -> Result<Committed, Refusal> {
    // A later duplicate key replaces an earlier one; numbers are kept as written.
    let req = GoValue::parse(body)
        .and_then(|doc| doc.into_object().ok())
        .ok_or_else(|| Refusal::new(400, "invalid_body", "the body must be a JSON object"))?;
    if req.contains_key("name") {
        return Err(Refusal::invalid("name is not a field; the path names the credential"));
    }
    if let (1, Some(GoValue::Bool(disabled))) = (req.len(), req.get("disabled")) {
        return super::status::toggle(state, id, expected, *disabled).await;
    }
    let mut fields = named(&req)?;
    let retry = take_retry(&mut fields)?;
    let saved = with_codex_lock(state, move |state, lock| {
        let _guard = state.disk.lock().unwrap_or_else(PoisonError::into_inner);
        // ponytail: a credential removed and re-added under the same ID takes the edit when
        // its document is the same. Bounded so a busy record cannot spin.
        for _ in 0..16 {
            match apply_fields(state, &id, &expected, &fields, retry, lock) {
                Ok(done) => return Ok(done),
                Err(PatchError::LockBusy(path)) => return Err(path),
                Err(PatchError::Stale { .. }) => {}
                Err(e) => return Ok(Err(patch_error(e))),
            }
        }
        Ok(Err(Refusal::busy("the credential kept changing; retry")))
    })
    .await;
    saved.unwrap_or_else(|e| Err(patch_error(PatchError::Io(e))))
}

/// The metadata of a credential after an edit.
struct Edit {
    meta: Map<String, Value>,
    /// Values as the request wrote them, written over the converted metadata when the file
    /// is saved.
    literals: Vec<(Vec<String>, GoValue)>,
}

impl Edit {
    /// `metadata` with `fields` and `retry` applied.
    fn of(metadata: &Map<String, Value>, fields: &[Field], retry: Option<Option<i64>>) -> Result<Self, Refusal> {
        let meta = metadata.clone();
        let literals = Vec::new();
        let mut edit = Edit { meta, literals };
        for field in fields {
            edit.apply(field)?;
        }
        match retry {
            None => {}
            Some(None) => {
                edit.meta.remove("request_retry");
            }
            Some(Some(v)) => {
                // Go stores the decoded int, exactly.
                let literal = GoValue::Number(v.to_string());
                edit.literals.push((vec!["request_retry".to_owned()], literal));
                edit.meta.insert("request_retry".into(), v.into());
            }
        }
        let changed = !fields.is_empty() || retry.is_some();
        unsaveable(changed, &edit.meta, metadata).map_or(Ok(edit), Err)
    }

    fn apply(&mut self, Field { path, value, raw }: &Field) -> Result<(), Refusal> {
        let refuse = |detail: &str| Err(Refusal::invalid(detail));
        if path.is_empty() {
            return refuse("field name is required");
        }
        match root(path) {
            "excluded_models" => validate_rules(path, value)?,
            "prefix" => {
                let valid = value
                    .as_str()
                    .is_some_and(|s| !s.chars().any(char::is_control) && !s.trim().trim_matches('/').contains('/'));
                if path != "prefix" || !(value.is_null() || valid) {
                    return Err(Refusal::invalid("prefix must be a single model prefix or null").at("/prefix"));
                }
            }
            "proxy_url" if path != "proxy_url" => {
                return Err(Refusal::new(400, "invalid_value", UNUSABLE_PROXY).at("/proxy_url"));
            }
            "proxy_url" if value == SECRET => {
                let stored = self.meta.get(path).and_then(Value::as_str);
                if stored.is_none_or(|url| url.trim().is_empty() || url == SECRET) {
                    return Err(Refusal::invalid("no stored proxy to keep").at("/proxy_url"));
                }
                return Ok(());
            }
            "proxy_url" => {
                let stored = self.meta.get(path).and_then(Value::as_str);
                if let Some(text) = value.as_str()
                    && let Some(proxy) = resolve_proxy_password(text, stored)
                        .map_err(|detail| Refusal::invalid(detail).at("/proxy_url"))?
                {
                    self.meta.insert(path.clone(), proxy.into());
                    return Ok(());
                }
            }
            "headers" => return merge_headers(&mut self.meta, path, value),
            _ => {}
        }
        let flag = value.is_null() || value.is_boolean();
        if root(path) == "use_siwc" && !(path == "use_siwc" && flag) {
            return refuse("use_siwc must be a boolean or null");
        }
        if path == "weight" {
            if value.is_null() {
                self.meta.remove("weight");
            } else if !value.is_number() {
                return refuse("weight must be an integer");
            } else {
                let weight = credentials::parse_weight(value).map_err(Refusal::invalid)?;
                self.meta.insert("weight".into(), weight.into());
            }
        } else if root(path) == "weight" {
            return refuse("weight does not support nested fields");
        } else {
            let parts: Vec<&str> = path.split('.').map(str::trim).collect();
            if parts.iter().any(|p| p.is_empty()) {
                return Err(Refusal::invalid(format!("invalid field path: {path}")));
            }
            set_path(&mut self.meta, &parts, value.clone());
            let parts = parts.iter().map(|p| (*p).to_owned()).collect();
            self.literals.push((parts, raw.clone()));
        }
        Ok(())
    }
}

/// One attempt of [`patch`] on the credential as it is now. `Stale` when a concurrent
/// update (a token refresh, say) changed it first, so the caller re-reads and retries.
/// Go v8.0.35 `Manager.Modify` (`d69962e4`) applies the edit to the current record
/// for the same reason instead of failing. `LockBusy` names a Codex file whose lock another
/// holder has ([`with_codex_lock`]).
fn apply_fields(
    state: &Management,
    id: &str,
    expected: &str,
    fields: &[Field],
    retry: Option<Option<i64>>,
    lock: &mut CodexLock,
) -> Result<Result<Committed, Refusal>, PatchError> {
    let target = state.rt.store().get(id).ok_or(PatchError::NotFound)?;
    // Go d69962e4 and 3e309fb4: config credentials are edited through the config
    // endpoints, not as auth files.
    if matches!(target.source, Source::Config { .. }) {
        return Err(PatchError::NotFound);
    }
    let Edit { mut meta, literals } = match Edit::of(&target.metadata, fields, retry) {
        Ok(edit) => edit,
        Err(refused) => return Ok(Err(refused)),
    };
    let mut roots: Vec<String> = fields.iter().map(|f| root(&f.path).to_owned()).collect();
    if retry.is_some() {
        roots.push("request_retry".into());
    }
    let toggled = roots.iter().any(|r| r == "disabled");
    let disabled_note = toggled.then(|| go_bool(meta.get("disabled"))).flatten();
    if matches!(target.source, Source::Runtime) {
        // Go updates runtime-only auths in memory only (no file, no config write).
        if memory_hash(&target) != expected {
            return Err(PatchError::Changed);
        }
        let mut next = Credential::clone(&target);
        next.metadata = meta;
        sync_patched_attributes(&mut next, &roots);
        let credential = state.rt.store().replace_config_backed(next, target.revision)?;
        note_disabled(state, id, disabled_note);
        let hash = memory_hash(&credential);
        return Ok(Ok(Committed { credential, hash }));
    }
    // Go's file store writes the auth's disabled flag on every save; a patched
    // `disabled` field updates that flag when it parses as a bool.
    let disabled = go_bool(meta.get("disabled")).unwrap_or(target.disabled);
    meta.insert("disabled".into(), disabled.into());
    let saved = save_file_backed(state, &target, &meta, &literals, Some(expected), lock)?;
    note_disabled(state, id, disabled_note);
    Ok(committed(saved))
}

/// Why the edited `meta` of a credential whose metadata is `stored` is not saved.
fn unsaveable(changed: bool, meta: &Map<String, Value>, stored: &Map<String, Value>) -> Option<Refusal> {
    if !changed {
        return Some(Refusal::invalid("no fields to update"));
    }
    let added = |field: &str, bad: fn(&Value) -> bool| {
        let value = meta.get(field);
        value != stored.get(field) && value.is_some_and(bad)
    };
    let note = added("note", note_holds_secret).then(|| Refusal::new(400, "sensitive_value", SENSITIVE_NOTE));
    note.or_else(|| {
        added("proxy_url", unusable_proxy).then(|| Refusal::new(400, "invalid_value", UNUSABLE_PROXY).at("/proxy_url"))
    })
}

fn set_path(meta: &mut Map<String, Value>, parts: &[&str], value: Value) {
    let (last, parents) = parts.split_last().expect("non-empty path");
    let mut current = meta;
    for part in parents {
        let slot = current.entry(*part).or_insert_with(|| Value::Object(Map::new()));
        if !slot.is_object() {
            *slot = Value::Object(Map::new());
        }
        current = slot.as_object_mut().expect("object");
    }
    current.insert((*last).to_owned(), value);
}

fn validate_rules(path: &str, value: &Value) -> Result<(), Refusal> {
    if path != "excluded_models" {
        return Err(Refusal::invalid("excluded_models does not support nested fields").at("/excluded_models"));
    }
    if value.is_null() {
        return Ok(());
    }
    let invalid = || Refusal::invalid("excluded_models must be a string array or null");
    let items = value.as_array().ok_or_else(|| invalid().at("/excluded_models"))?;
    if let Some(index) = items.iter().position(|item| !item.is_string()) {
        return Err(invalid().at(format!("/excluded_models/{index}")));
    }
    Ok(())
}

/// A mask can keep only a header of the same name. Never store it as a new value.
fn set_header(next: &mut Map<String, Value>, name: &str, value: &Value) -> Result<(), Refusal> {
    let invalid = || {
        let escaped = name.replace('~', "~0").replace('/', "~1");
        Refusal::invalid("invalid request header name or value").at(format!("/headers/{escaped}"))
    };
    let text = value.as_str().ok_or_else(invalid)?;
    if HeaderName::from_bytes(name.as_bytes()).is_err() || HeaderValue::from_bytes(text.as_bytes()).is_err() {
        return Err(invalid());
    }
    match text.trim() {
        SECRET if next.get(name).is_none_or(|v| v == SECRET) => return Err(invalid()),
        SECRET => (),
        "" => {
            next.remove(name);
        }
        v => {
            next.insert(name.into(), v.into());
        }
    }
    Ok(())
}

fn merge_headers(meta: &mut Map<String, Value>, path: &str, value: &Value) -> Result<(), Refusal> {
    if path == "headers" && value.is_null() {
        meta.insert("headers".into(), Value::Null);
        return Ok(());
    }
    let mut next = Map::new();
    if let Some(Value::Object(existing)) = meta.get("headers") {
        for (k, v) in existing {
            if let (k, Some(v)) = (k.trim(), v.as_str().map(str::trim))
                && !k.is_empty()
                && !v.is_empty()
            {
                next.insert(k.to_owned(), v.into());
            }
        }
    }
    if let Some(name) = path.strip_prefix("headers.") {
        set_header(&mut next, name, value)?;
    } else {
        let patch = value
            .as_object()
            .ok_or_else(|| Refusal::invalid("headers must be an object or null").at("/headers"))?;
        for (name, value) in patch {
            set_header(&mut next, name, value)?;
        }
    }
    if next.is_empty() {
        meta.remove("headers");
    } else {
        meta.insert("headers".into(), Value::Object(next));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::{edit, management, on_disk};
    use crate::runtime::credential_store::{RefreshAdmission, RefreshFence, refresh::commit_refresh};
    use ck_provider::credential::MetadataPatch;
    use serde_json::Value;

    #[tokio::test]
    async fn use_siwc_takes_only_a_flag_or_null() {
        let body = r#"{"type":"claude","access_token":"q"}"#;
        let (state, dir) = management("use-siwc-flag", &[("a.json", body)]);
        let store = state.rt.store();
        let (current, registered) = store.get_registered("a.json").unwrap();
        let fence = RefreshFence { registered };
        for fields in [
            r#"{"use_siwc":1}"#,
            r#"{"use_siwc":1.5}"#,
            r#"{"use_siwc":"yes"}"#,
            r#"{"use_siwc":"true"}"#,
            r#"{"use_siwc":{}}"#,
            r#"{"use_siwc.on":true}"#,
        ] {
            let refused = edit(&state, "a.json", fields).await.unwrap_err();
            assert_eq!((refused.status, refused.code), (400, "invalid_credential"), "{fields}");
        }
        assert_eq!(std::fs::read_to_string(dir.join("a.json")).unwrap(), body);
        edit(&state, "a.json", r#"{"use_siwc":null}"#).await.unwrap();
        let mut patch = MetadataPatch::default();
        patch.set.insert("access_token".into(), "renewed".into());
        let result = commit_refresh(store, "a.json", &current, fence, &patch, true).unwrap();
        assert!(matches!(result, RefreshAdmission::Committed(..)));
        let saved = on_disk(&dir, "a.json");
        assert_eq!(saved["access_token"], "renewed");
        assert_eq!(saved.get("use_siwc"), Some(&Value::Null));
        for value in ["true", "false", "null"] {
            edit(&state, "a.json", &format!(r#"{{"use_siwc":{value}}}"#))
                .await
                .unwrap();
        }
        assert_eq!(on_disk(&dir, "a.json").get("use_siwc"), Some(&Value::Null));
        let _ = std::fs::remove_dir_all(dir);
    }
}
