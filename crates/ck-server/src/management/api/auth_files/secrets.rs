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
    added(state, file, data, "note", note_holds_secret)
}

pub(super) const UNUSABLE_PROXY: &str = "proxy_url is not a usable proxy address";

/// Whether `value` of a document's proxy field names no proxy the server can use: null is
/// unset, and anything but text is refused.
pub(super) fn unusable_proxy(value: &Value) -> bool {
    !value.is_null() && !value.as_str().is_some_and(ck_config::usable_proxy)
}

/// [`sensitive_note`] for a proxy address the server cannot use.
pub(in crate::management::api) fn added_unusable_proxy(state: &Management, file: &str, data: &[u8]) -> bool {
    added(state, file, data, "proxy_url", unusable_proxy)
}

/// Whether `data` has a `bad` value in `field` that the document stored as `file` does not.
fn added(state: &Management, file: &str, data: &[u8], field: &str, bad: impl Fn(&Value) -> bool) -> bool {
    let value = |bytes: &[u8]| {
        let mut meta = serde_json::from_slice::<Map<String, Value>>(bytes).ok()?;
        ck_provider::credentials::normalize_metadata(&mut meta);
        meta.remove(field)
    };
    let Some(new) = value(data).filter(|new| bad(new)) else {
        return false;
    };
    let db = state.rt.store().credential_backend();
    let stored = db.read(&db.auth_dir().join(file)).ok().flatten();
    stored.and_then(|bytes| value(&bytes)) != Some(new)
}
