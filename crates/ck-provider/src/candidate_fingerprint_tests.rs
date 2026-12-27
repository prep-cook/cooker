use super::*;

fn base_credential() -> Credential {
    let mut c = cred(
        "tok",
        serde_json::json!({
            "access_token": "at-SECRET1", "refresh_token": "rt-SECRET2", "id_token": "it-SECRET3",
            "api_key": "ak-SECRET4",
            "siwc": {"access_token": "sa-SECRET5", "refresh_token": "sr-SECRET6", "id_token": "si-SECRET7", "client_id": "sc-SECRET8"}
        }),
    );
    c.attributes.insert("api_key".into(), "attr-SECRET9".into());
    c
}

type Edit = fn(&mut Credential);

fn rename_siwc_access(c: &mut Credential, token: &str) {
    let siwc = c.metadata["siwc"].as_object_mut().unwrap();
    siwc.remove("access_token");
    siwc.insert("access".into(), token.into());
}

/// Edits of a credential, each named, with a word for the tokens it leaves: two edits
/// leave the same tokens exactly when these words are equal.
fn edits() -> Vec<(&'static str, &'static str, Edit)> {
    vec![
        ("nothing", "base", |_| {}),
        ("access token", "access", |c| {
            c.metadata.insert("access_token".into(), "other".into());
        }),
        ("access token whitespace", "base", |c| {
            c.metadata.insert("access_token".into(), " at-SECRET1 ".into());
        }),
        ("access token alias only", "base", |c| {
            c.metadata.remove("access_token");
            c.metadata.insert("accessToken".into(), "at-SECRET1".into());
        }),
        ("blank access token falls to alias", "base", |c| {
            c.metadata.insert("access_token".into(), "  ".into());
            c.metadata.insert("accessToken".into(), "at-SECRET1".into());
        }),
        ("refresh token", "refresh", |c| {
            c.metadata.insert("refresh_token".into(), "x".into());
        }),
        ("refresh alias", "base", |c| {
            c.metadata.remove("refresh_token");
            c.metadata.insert("refreshToken".into(), "rt-SECRET2".into());
        }),
        ("id token", "id", |c| {
            c.metadata.insert("id_token".into(), "x".into());
        }),
        ("id alias", "base", |c| {
            c.metadata.remove("id_token");
            c.metadata.insert("idToken".into(), "it-SECRET3".into());
        }),
        ("api key attribute", "api key", |c| {
            c.attributes.insert("api_key".into(), "x".into());
        }),
        ("api key metadata behind attribute", "base", |c| {
            c.metadata.insert("api_key".into(), "x".into());
        }),
        ("empty api key attribute falls to metadata", "metadata api key", |c| {
            c.attributes.insert("api_key".into(), String::new());
        }),
    ]
}

/// [`edits`] of the Sign in with ChatGPT partition and its switch, and one of no token.
fn siwc_edits() -> Vec<(&'static str, &'static str, Edit)> {
    vec![
        ("siwc access", "siwc access", |c| {
            c.metadata["siwc"]["access_token"] = "x".into();
        }),
        ("siwc access alias only", "base", |c| {
            rename_siwc_access(c, "sa-SECRET5");
        }),
        ("another siwc access alias", "siwc access alias", |c| {
            rename_siwc_access(c, "y");
        }),
        ("siwc access alias behind the token", "base", |c| {
            c.metadata["siwc"]["access"] = "y".into();
        }),
        ("siwc refresh", "siwc refresh", |c| {
            c.metadata["siwc"]["refresh_token"] = "x".into();
        }),
        ("siwc id", "siwc id", |c| {
            c.metadata["siwc"]["id_token"] = "x".into();
        }),
        ("siwc client", "siwc client", |c| {
            c.metadata["siwc"]["client_id"] = "x".into();
        }),
        ("siwc whitespace", "base", |c| {
            c.metadata["siwc"]["client_id"] = " sc-SECRET8 ".into();
        }),
        ("use_siwc false", "siwc off", |c| {
            c.metadata.insert("use_siwc".into(), false.into());
        }),
        ("use_siwc true", "siwc on", |c| {
            c.metadata.insert("use_siwc".into(), true.into());
        }),
        ("use_siwc \"T\"", "siwc on", |c| {
            c.metadata.insert("use_siwc".into(), "T".into());
        }),
        ("use_siwc 0", "siwc off", |c| {
            c.metadata.insert("use_siwc".into(), 0.into());
        }),
        ("use_siwc junk", "base", |c| {
            c.metadata.insert("use_siwc".into(), "maybe".into());
        }),
        ("use_siwc attribute", "siwc attribute", |c| {
            c.attributes.insert("use_siwc".into(), "true".into());
        }),
        ("unrelated metadata", "base", |c| {
            c.metadata.insert("label".into(), "x".into());
        }),
    ]
}

#[test]
fn a_changed_token_changes_the_comparison_and_the_fingerprint() {
    let edits = [edits(), siwc_edits()].concat();
    for (i, (left, left_tokens, ea)) in edits.iter().enumerate() {
        for (right, right_tokens, eb) in &edits[i..] {
            let (mut a, mut b) = (base_credential(), base_credential());
            ea(&mut a);
            eb(&mut b);
            let changed = left_tokens != right_tokens;
            assert_eq!(credentials_changed(&a, &b), changed, "{left} vs {right}");
            assert_eq!(
                token_fingerprint(&a) != token_fingerprint(&b),
                changed,
                "{left} vs {right}"
            );
        }
    }
}

#[test]
fn token_fingerprint_hides_secrets() {
    let c = base_credential();
    let fp = token_fingerprint(&c);
    let shown = format!("{:?}", candidate(c));
    for n in 1..=9 {
        let secret = format!("SECRET{n}");
        assert!(!fp.contains(&secret) && !shown.contains(&secret), "{secret}: {shown}");
    }
    assert_eq!(fp.len(), 64);
}
