use super::*;

#[test]
fn private_key_normalization_accepts_pem_variants() {
    let cases = fixture()["normalize"].as_array().unwrap();
    assert!(cases.len() >= 10);
    for case in cases {
        let name = case["key"].as_str().unwrap();
        let mut sa = serde_json::Map::new();
        sa.insert("private_key".into(), fixture()["keys"][name].clone());
        let got = vertex_auth::normalize_service_account(&sa).map(|m| m["private_key"].as_str().unwrap().to_owned());
        match case["error"].as_str() {
            Some(_) if name.starts_with("b64_") => assert_eq!(
                got.unwrap_err(),
                "private_key is not valid pem: private_key base64 decode failed",
                "{name}"
            ),
            Some(error) => assert_eq!(got, Err(error.to_owned()), "{name}"),
            None => assert_eq!(got.as_deref(), Ok(case["out"].as_str().unwrap()), "{name}"),
        }
    }
}

#[test]
fn vertex_import_checks_the_name_and_writes_private_credentials() {
    let cases = fixture()["import"].as_array().unwrap();
    assert!(cases.len() >= 16);
    for (i, case) in cases.iter().enumerate() {
        let name = case["name"].as_str().unwrap();
        let dir = std::env::temp_dir().join(format!("cooker-vertex-import-{}-{i}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = dir.join("key.json");
        if case["no_key_file"].as_bool() != Some(true) {
            std::fs::write(&key, case["input"].as_str().unwrap()).unwrap();
        }
        std::fs::write(dir.join("blocked"), b"").unwrap();
        let auth_dir = format!("{}/{}", dir.display(), case["auth_dir"].as_str().unwrap());
        let result = vertex_auth::import(
            std::path::Path::new(&auth_dir),
            key.to_str().unwrap(),
            case["prefix"].as_str().unwrap_or_default(),
            None,
        );
        if case["errors"].is_array() {
            let error = result.unwrap_err();
            let kind = match name {
                "null_root" => "invalid service account json",
                _ => case["errors"][0].as_str().unwrap().split(": ").nth(1).unwrap(),
            };
            assert!(error.starts_with(&format!("vertex-import: {kind}")), "{name}: {error}");
            assert!(!std::path::Path::new(&auth_dir).is_dir(), "{name}");
        } else {
            let path = result.unwrap();
            let expected = case["imported"]
                .as_str()
                .unwrap()
                .replace("DIR", &dir.to_string_lossy());
            assert_eq!(path.canonicalize().unwrap(), std::path::Path::new(&expected), "{name}");
            let file = path.file_name().unwrap().to_str().unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), case["files"][file], "{name}");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                    0o600,
                    "{name}"
                );
                assert_eq!(
                    std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777,
                    0o700,
                    "{name}"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Go's `pem.Decode` edge cases: junk around the block, a repeated BEGIN before the END
/// that matches, and END trailers that do not match.
#[test]
fn pem_decode_follows_go_rules() {
    let body = base64::engine::general_purpose::STANDARD.encode(b"hello");
    let block = format!("-----BEGIN X-----\n{body}\n-----END X-----\n");
    let decoded = vertex_auth::pem_decode(format!("junk\n{block}tail").as_bytes()).unwrap();
    assert_eq!((decoded.kind.as_str(), decoded.bytes.as_slice()), ("X", &b"hello"[..]));
    let repeated = format!("-----BEGIN Y-----\n{block}");
    assert_eq!(vertex_auth::pem_decode(repeated.as_bytes()).unwrap().kind, "X");
    assert!(vertex_auth::pem_decode(format!("-----BEGIN X-----\n{body}\n-----END Y-----\n").as_bytes()).is_none());
    assert!(
        vertex_auth::pem_decode(format!("-----BEGIN X-----\n{body}\n-----END X----- trailing\n").as_bytes()).is_none()
    );
    // BEGIN must start a line.
    assert!(vertex_auth::pem_decode(format!("x-----BEGIN X-----\n{body}\n-----END X-----\n").as_bytes()).is_none());
    let empty = vertex_auth::pem_decode(b"-----BEGIN E-----\n-----END E-----\n").unwrap();
    assert!(empty.bytes.is_empty());
}

#[test]
fn key_file_checks_used_fields_only_and_requires_a_string_project() {
    let mut sa: Value = serde_json::from_str(fixture()["import"][0]["input"].as_str().unwrap()).unwrap();
    sa["delegates"] = false.into();
    sa["auth_uri"] = 23.into();
    assert!(vertex_auth::token_request(sa.as_object().unwrap(), 1_700_000_000).is_ok());
    sa["project_id"] = 1000000.into();
    assert!(matches!(
        vertex_auth::import_upload(std::path::Path::new("."), sa.to_string().as_bytes(), ""),
        Err(vertex_auth::UploadError::ProjectMissing)
    ));
    sa["token_uri"] = 123.into();
    assert!(vertex_auth::token_request(sa.as_object().unwrap(), 1_700_000_000).is_err());
}

/// Two accounts of one project keep their own documents, and importing one of them again,
/// by either path, replaces its own.
#[test]
fn accounts_of_one_project_keep_their_own_documents() {
    let dir = std::env::temp_dir().join(format!("cooker-vertex-accounts-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut account: Value = serde_json::from_str(fixture()["import"][0]["input"].as_str().unwrap()).unwrap();
    account["opaque"] = u64::MAX.into();
    let mut key_of = |email: &str, id: &str| {
        account["client_email"] = email.into();
        account["private_key_id"] = id.into();
        account.to_string()
    };
    let import = |key: String| {
        let mut upload = vertex_auth::import_upload(&dir, key.as_bytes(), "").unwrap();
        upload.write().unwrap();
        upload.path
    };
    let stored = |path: &std::path::Path| {
        let document: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(document["service_account"]["opaque"], u64::MAX);
        document["service_account"]["private_key_id"].clone()
    };
    let first = import(key_of("one@proj-1.example", "one-old"));
    let second = import(key_of("two@proj-1.example", "two"));
    assert_ne!(first, second);
    assert_eq!(stored(&first), "one-old");
    assert_eq!(stored(&second), "two");
    assert_eq!(import(key_of("one@proj-1.example", "one-new")), first);
    assert_eq!(stored(&first), "one-new");

    let mut previous: Value = serde_json::from_slice(&std::fs::read(&second).unwrap()).unwrap();
    let settings = serde_json::json!({"disabled":true,"priority":7,"prefix":"saved","label":"custom","location":"us-east5","proxy_url":"direct"});
    previous
        .as_object_mut()
        .unwrap()
        .extend(settings.as_object().unwrap().clone());
    std::fs::write(&second, previous.to_string()).unwrap();
    let key = dir.join("key.json");
    std::fs::write(&key, key_of("two@proj-1.example", "two-new")).unwrap();
    let imported = vertex_auth::import(&dir, key.to_str().unwrap(), "", None).unwrap();
    assert_eq!(imported, second);
    assert_eq!(stored(&second), "two-new");
    let rotated: Value = serde_json::from_slice(&std::fs::read(&second).unwrap()).unwrap();
    for (key, value) in settings.as_object().unwrap() {
        assert_eq!(&rotated[key], value, "{key}");
    }
    let mut upload = vertex_auth::import_upload(&dir, &std::fs::read(&key).unwrap(), "").unwrap();
    upload.write().unwrap();
    assert_eq!(upload.location, "us-central1");
    let managed: Value = serde_json::from_slice(&std::fs::read(&second).unwrap()).unwrap();
    assert_eq!(managed["location"], "us-central1");
    assert_eq!(managed["disabled"], true);
    assert_eq!(stored(&first), "one-new");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The project and the address name the document, so the command line refuses a secret in
/// either before it prints or writes anything.
#[test]
fn an_import_that_would_print_a_secret_is_refused() {
    let dir = std::env::temp_dir().join(format!("cooker-vertex-secret-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let secret = format!("sk-{}", "0a1b2c3d".repeat(4));
    let (key, auth_dir) = (dir.join("key.json"), dir.join("auth"));
    for field in ["project_id", "client_email"] {
        let mut account: Value = serde_json::from_str(fixture()["import"][0]["input"].as_str().unwrap()).unwrap();
        account[field] = secret.as_str().into();
        std::fs::write(&key, account.to_string()).unwrap();
        let refused = vertex_auth::import(&auth_dir, key.to_str().unwrap(), "", None);
        let error = format!("vertex-import: {field} holds a secret or a card number");
        assert_eq!(refused, Err(error));
        // The directory is made just before the path is printed.
        assert!(!auth_dir.exists(), "{field}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn vertex_keys_do_not_synthesize_an_interactions_attribute() {
    let cfg = ck_config::Config::parse(
        "api-keys:\n  vertex:\n    - base-url: https://vertex.example.test\n      keys:\n        - api-key: fixture\n          interactions: true\n",
    ).unwrap();
    let credentials = crate::credentials::from_config(&cfg);
    let [vertex] = credentials.as_slice() else {
        panic!("expected one Vertex key");
    };
    assert_eq!(vertex.provider, "vertex");
    assert!(!vertex.attributes.contains_key("interactions"));
}
