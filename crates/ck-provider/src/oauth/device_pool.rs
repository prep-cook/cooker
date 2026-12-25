//! The credential's pool of device identifiers.

use super::*;

/// Go `NormalizeDeviceIDPool` for the one-device pool: the first valid ID, trimmed
/// and lower-cased.
fn normalize_pool<'a>(values: impl IntoIterator<Item = &'a str>) -> Option<String> {
    values
        .into_iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .find(|s| valid_device(s))
}

/// Go `EnsureClaudeCredentialDevicePoolRequired` for a credential without a canonical
/// pool: its own valid device or a new one.
pub(super) fn ensure_device_pool(credential: &Credential) -> Result<String, ExecError> {
    normalize_pool(
        credential
            .metadata
            .get("claude_device_ids")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str),
    )
    .map_or_else(|| random_hex(32), Ok)
}

fn valid_device(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

pub(super) fn canonical_pool(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_array)
        .is_some_and(|a| a.len() == 1 && a[0].as_str().is_some_and(valid_device))
}
