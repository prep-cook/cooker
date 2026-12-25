//! Editing a credential.
use super::codex_lock::{CodexLock, with_codex_lock};
use super::document::{Committed, memory_hash};
use super::go_doc::{ALIASES, canonical};
use super::reply::Refusal;
use super::save::{committed, note_disabled, patch_error, save_file_backed};
use super::secrets::{SENSITIVE_NOTE, UNUSABLE_PROXY, note_holds_secret, unusable_proxy};
use super::values::{go_bool, int_value};
use crate::management::api::Management;
use crate::runtime::credential_store::PatchError;
use ck_provider::credential::{Credential, MetadataPatch, Source};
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
    let flag = go_bool;
    for key in ["prefix", "proxy_url"] {
        if touched(key)
            && let Some(v) = text(c, key)
        {
            c.attributes.insert(key.into(), v);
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
        c.attributes.retain(|k, _| !k.starts_with("header:"));
        if let Some(Value::Object(headers)) = c.metadata.get("headers") {
            let pairs: Vec<(String, String)> = headers
                .iter()
                .filter_map(|(k, v)| {
                    let (k, v) = (k.trim(), v.as_str()?.trim());
                    (!k.is_empty() && !v.is_empty()).then(|| (format!("header:{k}"), v.to_owned()))
                })
                .collect();
            c.attributes.extend(pairs);
        }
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
        match flag(c.metadata.get("websockets")) {
            Some(w) => {
                c.attributes.insert("websockets".into(), w.to_string());
            }
            None => {
                c.attributes.remove("websockets");
            }
        }
    }
    if touched("disabled")
        && let Some(d) = flag(c.metadata.get("disabled"))
    {
        c.disabled = d;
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
        parts[0] = canonical(&original_root).to_owned();
        let path = parts.join(".");
        let is_canonical = original_root == parts[0];
        // ponytail: serde holds the value the handlers check, so a number past f64
        // (`1e400`) or nesting past serde's 128 levels is refused; Go writes both.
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
        // Go keeps a `use_siwc` number as its `json.Number`, which `parseBoolAny` reads
        // only through `Int64`: a fraction, an exponent or a value past i64 counts as no
        // flag until the file is loaded again (a float, true when non-zero). Credentials
        // here keep no number literal, so such a write would move the credential version
        // where Go's does not, and the reverse.
        if path == "use_siwc" && matches!(raw, GoValue::Number(n) if n.parse::<i64>().is_err()) {
            return Err(Refusal::invalid("use_siwc must be an integer when it is a number"));
        }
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
    // `json.Decoder.Decode` with `UseNumber` into `map[string]json.RawMessage`: the
    // first JSON value, a later duplicate key replacing an earlier one. Each value is then
    // decoded into `any`, numbers kept as written.
    let req = crate::http::body_limit::whole_first_value(body)
        .and_then(GoValue::parse)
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
    /// Values Go keeps as decoded (`json.Number` literals), written over the converted
    /// metadata when the file is saved.
    literals: Vec<(Vec<String>, GoValue)>,
}

impl Edit {
    /// `metadata` with `fields` and `retry` applied.
    fn of(metadata: &Map<String, Value>, fields: &[Field], retry: Option<Option<i64>>) -> Result<Self, Refusal> {
        // Start from Go's normalized metadata so aliases persist under canonical names.
        let mut meta = metadata.clone();
        for (alias, canon) in ALIASES {
            if let Some(v) = meta.remove(*alias) {
                meta.entry(*canon).or_insert(v);
            }
        }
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
        if root(path) == "excluded_models" {
            if path != "excluded_models" {
                return refuse("excluded_models does not support nested fields");
            }
            let strings = value.as_array().is_some_and(|l| l.iter().all(Value::is_string));
            if !value.is_null() && !strings {
                return refuse("excluded_models must be a string array or null");
            }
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
        } else if path == "headers" {
            if merge_headers(&mut self.meta, value) {
                // Go stores anything but a string map as decoded.
                self.literals.push((vec!["headers".to_owned()], raw.clone()));
            }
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
    let mut patch = MetadataPatch::default();
    for key in target.metadata.keys() {
        if !meta.contains_key(key) {
            patch.remove.push(key.clone());
        }
    }
    for (key, value) in meta {
        if target.metadata.get(&key) != Some(&value) {
            patch.set.insert(key, value);
        }
    }
    let mut next = target.metadata.clone();
    patch.apply(&mut next);
    let saved = save_file_backed(state, &target, &next, &literals, Some(expected), lock)?;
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
    note.or_else(|| added("proxy_url", unusable_proxy).then(|| Refusal::new(400, "invalid_value", UNUSABLE_PROXY)))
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

/// Go `applyAuthFileHeadersPatch`: string maps merge (empty values delete); anything
/// else replaces `headers` verbatim, and the result is `true`.
fn merge_headers(meta: &mut Map<String, Value>, value: &Value) -> bool {
    let Some(patch) = value.as_object().filter(|m| m.values().all(Value::is_string)) else {
        meta.insert("headers".into(), value.clone());
        return true;
    };
    let mut next: BTreeMap<String, String> = BTreeMap::new();
    if let Some(Value::Object(existing)) = meta.get("headers") {
        for (k, v) in existing {
            if let (k, Some(v)) = (k.trim(), v.as_str().map(str::trim))
                && !k.is_empty()
                && !v.is_empty()
            {
                next.insert(k.to_owned(), v.to_owned());
            }
        }
    }
    for (k, v) in patch {
        let (k, v) = (k.trim(), v.as_str().unwrap_or_default().trim());
        if k.is_empty() {
            continue;
        }
        if v.is_empty() {
            next.remove(k);
        } else {
            next.insert(k.to_owned(), v.to_owned());
        }
    }
    if next.is_empty() {
        meta.remove("headers");
    } else {
        meta.insert(
            "headers".into(),
            Value::Object(next.into_iter().map(|(k, v)| (k, v.into())).collect()),
        );
    }
    false
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::{edit, management};
    use ck_provider::credential::MetadataPatch;
    use serde_json::Value;

    /// A refresh that started before management edits only the credential's `use_siwc`
    /// commits, as in Go, whose credential version stays put: a number Go would hold
    /// unparsed (`json.Number` past `Int64`) is refused before anything is written, and
    /// clearing an absent flag changes nothing Go compares.
    #[tokio::test]
    async fn a_use_siwc_edit_go_cannot_parse_leaves_a_refresh_in_flight_alone() {
        use crate::runtime::credential_store::{RefreshFence, refresh::commit_refresh};
        let body = r#"{"type":"pp","access_token":"q","refresh_token":"r"}"#;
        let (state, dir) = management("use-siwc-number", &[("a.json", body)]);
        let store = state.rt.store();
        let (current, registered) = store.get_registered("a.json").unwrap();
        let mut codes = Vec::new();
        for value in ["1.5", "1e0", "10000000000000000000", "null"] {
            let r = edit(&state, "a.json", &format!(r#"{{"use_siwc":{value}}}"#)).await;
            codes.push((value, r.map_err(|e| e.status)));
        }
        let mut patch = MetadataPatch::default();
        patch.set.insert("access_token".into(), "p2".into());
        patch.set.insert("refresh_token".into(), "r2".into());
        let fence = RefreshFence { registered };
        let committed = commit_refresh(store, "a.json", &current, fence, &patch).unwrap();
        assert!(committed.credential().metadata["refresh_token"] == "r2");
        let on_disk: Value = serde_json::from_slice(&std::fs::read(dir.join("a.json")).unwrap()).unwrap();
        assert_eq!(on_disk["refresh_token"], "r2");
        assert_eq!(
            codes,
            [
                ("1.5", Err(400)),
                ("1e0", Err(400)),
                ("10000000000000000000", Err(400)),
                ("null", Ok(())),
            ]
        );
        // An integer parses in Go as in the file it is loaded from.
        edit(&state, "a.json", r#"{"use_siwc":-0}"#).await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }
}
