//! The error catalog of `/admin`: every code it answers with, the statuses it
//! comes with and what it means. A new code is one line here and its name in
//! `tests/admin_error_codes.txt`; published names never change. Clients classify by
//! code, not by message.

pub(crate) const CODES: &[(&str, &[u16], &str)] = &[
    (
        "api.version_mismatch",
        &[406],
        "the request names another version of the API",
    ),
    ("body_too_large", &[413], "the request body is over the limit"),
    (
        "credential_busy",
        &[409],
        "another writer holds the credential; send the request again",
    ),
    (
        "credential_recovery_required",
        &[503],
        "the credential store has to recover first",
    ),
    (
        "credential_unavailable",
        &[409],
        "the credential is disabled or needs a new sign-in",
    ),
    ("duplicate_key", &[409], "another client key entry holds the same value"),
    ("forbidden", &[403], "management access is refused"),
    ("invalid_body", &[400], "the request body cannot be read or parsed"),
    (
        "invalid_callback",
        &[400],
        "a sign-in's callback is malformed or does not fit it",
    ),
    ("invalid_config", &[422], "the resulting configuration is not valid"),
    ("invalid_credential", &[400], "a credential document is not valid"),
    ("invalid_credential_batch", &[400], "the credential batch is malformed"),
    (
        "invalid_credential_target",
        &[400],
        "a credential belongs under another file name",
    ),
    (
        "invalid_export",
        &[422],
        "the export format or version is not supported",
    ),
    ("invalid_if_match", &[400], "the If-Match header is malformed"),
    ("invalid_if_none_match", &[400], "If-None-Match is not accepted here"),
    ("invalid_move", &[400], "a move names both before and after"),
    (
        "invalid_path",
        &[400],
        "a resource, revision or configuration path is malformed",
    ),
    ("invalid_query", &[400], "the query parameters are not valid"),
    ("invalid_response", &[502], "the remote server's answer is not usable"),
    ("invalid_value", &[400], "a field holds a value the server cannot use"),
    (
        "key_changed",
        &[409],
        "the management key was replaced during the sign-in",
    ),
    ("log_failed", &[500], "the logs cannot be read or changed"),
    ("logging_disabled", &[400], "logging to file is turned off"),
    ("not_found", &[404], "the resource or revision does not exist"),
    ("not_renewable", &[409], "the credential cannot be renewed"),
    (
        "passkey_exists",
        &[409],
        "the passkey is already enrolled for this host name",
    ),
    ("passkey_limit", &[409], "no more passkeys can be enrolled"),
    ("passkey_refused", &[401], "the passkey or the attempt was not accepted"),
    ("passkeys_disabled", &[404], "passkeys are not set up on this server"),
    (
        "precondition_failed",
        &[412],
        "the stored state is not the one the request names",
    ),
    (
        "precondition_required",
        &[428],
        "a write does not name what it replaces",
    ),
    ("probe.no_token", &[400], "there is no token to send for the probe"),
    ("provider_not_found", &[404], "no sign-in exists for the provider"),
    ("quota.no_provider", &[501], "nothing can tell this credential's quota"),
    ("quota.probe_failed", &[502], "the quota probe failed"),
    ("quota.provider_status", &[502], "the provider did not return quota"),
    (
        "quota.token_refused",
        &[502],
        "the provider refused the credential's token",
    ),
    (
        "quota.verification_required",
        &[502],
        "the provider requires account verification",
    ),
    ("rate_limited", &[429], "too many requests from this address"),
    ("records_not_kept", &[404], "this server keeps no request records"),
    ("refresh_failed", &[502], "the tokens could not be renewed"),
    ("request_failed", &[502], "the request to a remote server failed"),
    (
        "secret_destination_changed",
        &[422],
        "secrets must be resent for a new destination",
    ),
    (
        "sensitive_value",
        &[400],
        "a plain text field holds a secret or a card number",
    ),
    ("shutting_down", &[503], "the configuration service is shutting down"),
    ("sign_in_failed", &[500], "the sign-in could not start"),
    (
        "sign_in_not_pending",
        &[409],
        "the sign-in has ended or has its callback already",
    ),
    (
        "sign_in_pending",
        &[409],
        "the credential already has a pending sign-in",
    ),
    (
        "store_failed",
        &[500, 503],
        "the config store could not complete the request",
    ),
    ("unauthorized", &[401], "the management key is missing or wrong"),
    (
        "unexpected_status",
        &[502],
        "a remote server answered with an unexpected status",
    ),
    ("unknown_channel", &[400], "no such model channel"),
    ("unknown_kind", &[404, 422], "no such resource kind"),
    ("unknown_route", &[404], "no route answers this path and method"),
    ("unordered_kind", &[400], "the resource kind has no order"),
    (
        "unsupported_media_type",
        &[415],
        "the import content type is not supported",
    ),
    (
        "update_check_disabled",
        &[503],
        "update checks are turned off on this server",
    ),
];

/// The meaning of `code`, which an answer gives as its `title`; `None` when `code` is
/// not registered for `status`.
pub(crate) fn meaning(status: u16, code: &str) -> Option<&'static str> {
    CODES
        .iter()
        .find(|(name, statuses, _)| *name == code && statuses.contains(&status))
        .map(|&(_, _, meaning)| meaning)
}

#[cfg(test)]
mod tests {
    use super::{CODES, meaning};

    /// Every file that names a code the admin API answers with.
    const SOURCES: &[&str] = &[
        include_str!("../admin.rs"),
        include_str!("extract.rs"),
        include_str!("../v0/config.rs"),
        include_str!("../v0/config_documents.rs"),
        include_str!("../v0/config_resources.rs"),
        include_str!("../v0/config_revisions.rs"),
        include_str!("../v0/credential_imports.rs"),
        include_str!("../v0/credential_sources.rs"),
        include_str!("../v0/sign_in_callback.rs"),
        include_str!("../v0/sign_ins.rs"),
        include_str!("../oauth.rs"),
        include_str!("../oauth/start.rs"),
        include_str!("../siwc.rs"),
        include_str!("../access.rs"),
        include_str!("../observability.rs"),
        include_str!("../v0.rs"),
        include_str!("../v0/session.rs"),
        include_str!("../v0/passkeys.rs"),
        include_str!("../v0/passkeys/sign_in.rs"),
        include_str!("../logs/shared.rs"),
        include_str!("../v0/quota.rs"),
        include_str!("../v0/quota_probes.rs"),
        include_str!("../auth_files/fields.rs"),
        include_str!("../auth_files/reply.rs"),
        include_str!("../auth_files/upload.rs"),
        include_str!("../v0/credentials.rs"),
        include_str!("../v0/credentials/conditions.rs"),
        include_str!("../v0/credentials/paging.rs"),
        include_str!("../v0/credentials/test.rs"),
        include_str!("../../../store/config_store.rs"),
        include_str!("../../../store/config_store/commit.rs"),
        include_str!("../../../store/config_store/passkeys.rs"),
        include_str!("../../../../../ck-config/src/resources.rs"),
        include_str!("../../../../../ck-config/src/resources/io.rs"),
        include_str!("../../../../../ck-config/src/resources/secrets.rs"),
    ];
    const PUBLISHED: &str = include_str!("../../tests/admin_error_codes.txt");

    /// The codes `source` writes as literals, with the status where it stands beside one.
    fn literals(source: &str) -> Vec<(Option<u16>, &str)> {
        let mut found = Vec::new();
        for (at, _) in source.match_indices('"') {
            let rest = &source[at + 1..];
            let end = rest.find(|c: char| c != '_' && !c.is_ascii_lowercase() && !c.is_ascii_digit());
            let Some(end) = end.filter(|&end| end > 0 && rest[end..].starts_with('"')) else {
                continue;
            };
            let before = source[..at].trim_end();
            let status = before.strip_suffix(',').and_then(|head| {
                let digits = head.len().checked_sub(3)?;
                head.get(digits..)?.parse::<u16>().ok()
            });
            let named = ["code:", "code.unwrap_or(", "code = Some("]
                .iter()
                .any(|prefix| before.ends_with(prefix));
            if status.is_some() || named {
                found.push((status, &rest[..end]));
            }
        }
        found
    }

    #[test]
    fn every_code_in_the_sources_is_registered() {
        for (status, code) in SOURCES.iter().flat_map(|source| literals(source)) {
            let known = match status {
                Some(status) => meaning(status, code).is_some(),
                None => CODES.iter().any(|(name, ..)| *name == code),
            };
            assert!(
                known,
                "unregistered error code {code} (status {status:?}): add it to CODES"
            );
        }
    }

    #[test]
    fn every_registered_code_is_still_answered() {
        for (code, ..) in CODES {
            let literal = format!("\"{code}\"");
            assert!(
                SOURCES.iter().any(|source| source.contains(&literal)),
                "no source answers {code}: a published code is not removed or renamed"
            );
        }
    }

    #[test]
    fn registered_names_are_the_published_ones() {
        let registered: Vec<&str> = CODES.iter().map(|(code, ..)| *code).collect();
        let published: Vec<&str> = PUBLISHED.lines().collect();
        assert_eq!(
            registered, published,
            "published codes keep their names; a new one is added to both lists, in order"
        );
    }
}
