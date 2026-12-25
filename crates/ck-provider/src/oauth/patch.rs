//! Copying token and profile fields into a metadata patch.

use super::*;

pub(super) fn copy_nonempty(patch: &mut MetadataPatch, value: &Value, fields: &[(&str, &str)]) {
    for (pointer, key) in fields {
        if let Some(s) = value
            .pointer(pointer)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            patch.set.insert((*key).into(), s.into());
        }
    }
}

pub(super) fn copy_profile(patch: &mut MetadataPatch, profile: &Value) {
    copy_nonempty(
        patch,
        profile,
        &[
            ("/account/uuid", "account_uuid"),
            ("/account/email", "email"),
            ("/organization/uuid", "organization_uuid"),
            ("/organization/name", "organization_name"),
        ],
    );
}
