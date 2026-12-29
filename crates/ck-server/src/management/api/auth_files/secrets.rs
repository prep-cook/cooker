//! Refusal of secrets and card numbers in file names and notes.
use crate::management::api::Management;
use serde_json::{Map, Value};
use std::path::Path;

/// Answers a whole form before any part is stored: the partial-success reply would repeat
/// the name.
pub(super) const SENSITIVE_NAME: &str = "the file name holds a secret or a card number; rename the file";

/// Whether `name` would put a secret or a card number into the name of a new credential
/// document, `file` in the credential directory. A document already stored under that name
/// can still be replaced.
pub(in crate::management::api) fn sensitive_name(state: &Management, name: &str, file: impl AsRef<Path>) -> bool {
    let stored = || {
        let db = state.rt.store().credential_backend();
        db.read(&db.auth_dir().join(file)).is_ok_and(|bytes| bytes.is_some())
    };
    ck_config::sensitive::found(name) && !stored()
}

pub(super) const SENSITIVE_NOTE: &str = "note holds a secret or a card number; remove it";

/// Whether a text, a number or a key anywhere in `note` holds a secret or a card number.
pub(super) fn note_holds_secret(note: &Value) -> bool {
    match note {
        Value::String(text) => ck_config::sensitive::found(text),
        Value::Number(number) => ck_config::sensitive::found(&number.to_string()),
        Value::Array(items) => items.iter().any(note_holds_secret),
        Value::Object(map) => map
            .iter()
            .any(|(key, item)| ck_config::sensitive::found(key) || note_holds_secret(item)),
        Value::Null | Value::Bool(_) => false,
    }
}

/// Whether the document `data`, to be stored as `file` in the credential directory, has a
/// `note` with a secret or a card number that the stored document does not have.
pub(in crate::management::api) fn sensitive_note(state: &Management, file: &str, data: &[u8]) -> bool {
    field(data, "note").is_some_and(|note| note_holds_secret(&note) && changed(state, file, "note", note))
}

pub(super) const UNUSABLE_PROXY: &str = "proxy_url is not a usable proxy address";

/// Whether `value` of a document's proxy field names no proxy the server can use: null is
/// unset, and anything but text is refused.
pub(super) fn unusable_proxy(value: &Value) -> bool {
    !value.is_null() && !value.as_str().is_some_and(ck_config::usable_proxy)
}

/// Uploads replace the document. Only a field edit can keep a masked password.
pub(in crate::management::api) fn upload_proxy_error(
    state: &Management,
    file: &str,
    data: &[u8],
    invalid: &'static str,
) -> Option<&'static str> {
    let proxy = field(data, "proxy_url")?;
    if let Some(text) = proxy.as_str()
        && (text == ck_config::resources::SECRET || ck_config::resources::resolve_proxy_password(text, None).is_err())
    {
        return Some("proxy_url is masked; enter the proxy password before uploading");
    }
    (unusable_proxy(&proxy) && changed(state, file, "proxy_url", proxy)).then_some(invalid)
}

fn field(data: &[u8], key: &str) -> Option<Value> {
    let mut meta = serde_json::from_slice::<Map<String, Value>>(data).ok()?;
    ck_provider::credentials::normalize_metadata(&mut meta);
    meta.remove(key)
}

fn changed(state: &Management, file: &str, key: &str, new: Value) -> bool {
    let db = state.rt.store().credential_backend();
    let stored = db.read(&db.auth_dir().join(file)).ok().flatten();
    stored.and_then(|bytes| field(&bytes, key)) != Some(new)
}
