use super::*;

// The oracle the fingerprint must agree with.
/// Go `CredentialsChanged`: the tokens or API key differ.
fn credentials_changed(a: &Credential, b: &Credential) -> bool {
    let text = |c: &Credential, keys: &[&str]| {
        keys.iter()
            .find_map(|k| {
                c.metadata
                    .get(*k)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
            })
            .unwrap_or_default()
            .to_owned()
    };
    let siwc = |c: &Credential, key: &str| {
        c.metadata
            .get("siwc")
            .and_then(|s| s.get(key))
            .and_then(Value::as_str)
            .map_or("", str::trim)
            .to_owned()
    };
    let api_key = |c: &Credential| {
        c.attributes
            .get("api_key")
            .filter(|k| !k.is_empty())
            .cloned()
            .unwrap_or_else(|| text(c, &["api_key"]))
    };
    // Go `parseBoolAny`.
    let parse_bool = |s: &str| match s.trim() {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    };
    let use_siwc = |c: &Credential| {
        let value = c.metadata.get("use_siwc")?;
        value
            .as_bool()
            .or_else(|| parse_bool(value.as_str()?))
            .or_else(|| value.as_f64().map(|n| n != 0.0))
    };
    // Go `authAccessToken`: the token requests use, which follows `IsCodexUseSIWC` (a
    // true attribute, else the file's flag).
    let effective_access_token = |c: &Credential| {
        let attribute = c.attributes.get("use_siwc").and_then(|v| parse_bool(v)) == Some(true);
        if attribute || use_siwc(c) == Some(true) {
            siwc(c, "access_token")
        } else {
            text(c, &["access_token", "accessToken"])
        }
    };
    effective_access_token(a) != effective_access_token(b)
        || [
            &["access_token", "accessToken"][..],
            &["refresh_token", "refreshToken"],
            &["id_token", "idToken"],
        ]
        .iter()
        .any(|keys| text(a, keys) != text(b, keys))
        || api_key(a) != api_key(b)
        || ["access_token", "refresh_token", "id_token", "client_id"]
            .iter()
            .any(|k| siwc(a, k) != siwc(b, k))
        || use_siwc(a) != use_siwc(b)
}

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

/// Changes to a credential, each compared with every other.
fn edits() -> Vec<(&'static str, Edit)> {
    vec![
        ("nothing", |_| {}),
        ("access token", |c| {
            c.metadata.insert("access_token".into(), "other".into());
        }),
        ("access token whitespace", |c| {
            c.metadata.insert("access_token".into(), " at-SECRET1 ".into());
        }),
        ("access token alias only", |c| {
            c.metadata.remove("access_token");
            c.metadata.insert("accessToken".into(), "at-SECRET1".into());
        }),
        ("blank access token falls to alias", |c| {
            c.metadata.insert("access_token".into(), "  ".into());
            c.metadata.insert("accessToken".into(), "at-SECRET1".into());
        }),
        ("refresh token", |c| {
            c.metadata.insert("refresh_token".into(), "x".into());
        }),
        ("refresh alias", |c| {
            c.metadata.remove("refresh_token");
            c.metadata.insert("refreshToken".into(), "rt-SECRET2".into());
        }),
        ("id token", |c| {
            c.metadata.insert("id_token".into(), "x".into());
        }),
        ("id alias", |c| {
            c.metadata.remove("id_token");
            c.metadata.insert("idToken".into(), "it-SECRET3".into());
        }),
        ("api key attribute", |c| {
            c.attributes.insert("api_key".into(), "x".into());
        }),
        ("api key metadata behind attribute", |c| {
            c.metadata.insert("api_key".into(), "x".into());
        }),
        ("empty api key attribute falls to metadata", |c| {
            c.attributes.insert("api_key".into(), String::new());
        }),
        ("siwc access", |c| {
            c.metadata["siwc"]["access_token"] = "x".into();
        }),
        ("siwc refresh", |c| {
            c.metadata["siwc"]["refresh_token"] = "x".into();
        }),
        ("siwc id", |c| {
            c.metadata["siwc"]["id_token"] = "x".into();
        }),
        ("siwc client", |c| {
            c.metadata["siwc"]["client_id"] = "x".into();
        }),
        ("siwc whitespace", |c| {
            c.metadata["siwc"]["client_id"] = " sc-SECRET8 ".into();
        }),
        ("use_siwc false", |c| {
            c.metadata.insert("use_siwc".into(), false.into());
        }),
        ("use_siwc true", |c| {
            c.metadata.insert("use_siwc".into(), true.into());
        }),
        ("use_siwc \"T\"", |c| {
            c.metadata.insert("use_siwc".into(), "T".into());
        }),
        ("use_siwc 0", |c| {
            c.metadata.insert("use_siwc".into(), 0.into());
        }),
        ("use_siwc junk", |c| {
            c.metadata.insert("use_siwc".into(), "maybe".into());
        }),
        ("use_siwc attribute", |c| {
            c.attributes.insert("use_siwc".into(), "true".into());
        }),
        ("unrelated metadata", |c| {
            c.metadata.insert("label".into(), "x".into());
        }),
    ]
}

// Every normalization old `credentials_changed` applies.
#[test]
fn token_fingerprint_matches_credentials_changed() {
    let edits = edits();
    for (i, (left, ea)) in edits.iter().enumerate() {
        for (right, eb) in &edits[i..] {
            let (mut a, mut b) = (base_credential(), base_credential());
            ea(&mut a);
            eb(&mut b);
            assert_eq!(
                token_fingerprint(&a) != token_fingerprint(&b),
                credentials_changed(&a, &b),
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
