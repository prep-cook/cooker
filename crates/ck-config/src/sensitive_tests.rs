use base64::Engine as _;

use super::*;

/// Made-up values, assembled so that no source file holds one.
fn planted() -> Vec<String> {
    let base64 = |text: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text);
    let jwt = format!("{}.{}", base64(r#"{"alg":"HS256"}"#), base64(r#"{"sub":"made-up"}"#));
    let hex = "0a1b2c3d".repeat(4);
    vec![
        format!("sk-{hex}"),
        format!("sk-proj-Ab_{hex}-Zz"),
        format!("ghp_{}", "A1b2C3d4E".repeat(4)),
        format!("Bearer {hex}"),
        format!("bearer  {}", "0a1b-2c3d.".repeat(2)),
        format!("{jwt}.{}", "c2ln".repeat(4)),
        jwt,
        ["4111", "1111", "1111", "1111"].concat(),
        ["4111", "1111", "1111", "1111"].join(" "),
        ["5555", "5555", "5555", "4444"].join("-"),
        ["3782", "822463", "10005"].join(" "),
        ["2223", "0031", "2200", "3222"].concat(),
    ]
}

#[test]
fn each_format_is_found_alone_and_inside_other_text() {
    for secret in planted() {
        for text in [
            secret.clone(),
            format!("old: {secret}, replaced"),
            format!("key={secret}\nnext line"),
            format!("金鑰{secret}已更換"),
        ] {
            assert!(found(&text), "{text}");
            let shown = masked(text.clone());
            assert!(shown.contains("***") && !shown.contains(&secret), "{text} -> {shown}");
            assert_eq!(shown.replacen("***", &secret, 1), text);
        }
        assert_eq!(masked(format!("{secret} {secret}")), "*** ***", "{secret}");
    }
}

#[test]
fn honest_text_is_not_found() {
    let digest = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
    for text in [
        "",
        "sk-",
        "ghp_",
        "Bearer",
        "sk-learn notes",
        "sk-internationalization",
        "sk-learn-2025-12-24-migration-notes",
        "ghp_ prefix",
        // One character under the shortest key.
        "sk-a1b2c3d4e5f6a7b",
        "risk-0a1b2c3d0a1b2c3d0a1b2c3d",
        "Bearer token rotated on 2026-12-24",
        "bearer authentication-required",
        "Bearer a1b2c3d4e5f6a7b",
        "forbearer 0a1b2c3d0a1b2c3d",
        "eyJhbGciOi",
        "eyJhbGciOiJIUzI1NiJ9.example.com",
        "order 4111111111111112",
        "4111 1111 1111 1112",
        // 12 and 20 digits that pass the check.
        "411111111117",
        "41111111111111111115",
        "x4111111111111111",
        "4111111111111111a",
        // Digits that pass the check and start as no card does.
        "1766534400002",
        "20261224103006",
        "2026-12-24",
        "2026 1224 2027 0116",
        "2026-12-24 2027-01-16",
        "2026-12-24T10:30:00.123456789Z",
        "claude-sonnet-4-5-20250929",
        "gpt-5.1-codex-max",
        "550e8400-e29b-41d4-a716-446655440000",
        "team-a/us-east-1",
        "$secret",
        digest,
    ] {
        assert!(!found(text), "{text}");
        assert_eq!(masked(text.to_owned()), text);
    }
    assert!(
        luhn(&[1, 7, 6, 6, 5, 3, 4, 4, 0, 0, 0, 0, 2]),
        "the time row passes the check"
    );
}

/// The dashboard names client keys by a random UUID.
#[test]
fn a_uuid_is_never_found() {
    for _ in 0..20_000 {
        let id = uuid::Uuid::new_v4().to_string();
        assert!(!found(&id), "{id}");
    }
    // Digits only, with a card's number of digits in some of its groups.
    assert!(!found("41111111-1111-4111-8111-111111111111"));
    assert!(!found("00000000-4111-1111-1111-111111111111"));
}

/// Paths anybody may send, which the access log masks: each byte is read a few times at
/// most, however many words could start a match.
#[test]
fn the_work_is_linear_in_the_length() {
    for unit in [
        "a-",
        "eyJ-",
        "eyJ_",
        "sk-",
        "ghp_",
        "bearer ",
        "bearer-",
        "bearer bearer-",
        "eyJaaaaaaa.eyJ-",
        "4111-",
        "sk-a-4111-1111-1111-1111-",
    ] {
        let text = format!("/{}", unit.repeat(8192 / unit.len()));
        SCANNED.set(0);
        masked(text.clone());
        let scanned = SCANNED.get();
        assert!(
            scanned <= 4 * text.len(),
            "{unit}: {scanned} bytes read of {}",
            text.len()
        );
    }
}
