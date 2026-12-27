use super::*;

#[test]
fn private_key_normalization_matches_go() {
    let cases = fixture()["normalize"].as_array().unwrap();
    assert!(cases.len() >= 10);
    for case in cases {
        let name = case["key"].as_str().unwrap();
        let mut sa = serde_json::Map::new();
        sa.insert("private_key".into(), fixture()["keys"][name].clone());
        let got = vertex_auth::normalize_service_account(&sa).map(|m| m["private_key"].as_str().unwrap().to_owned());
        match case["error"].as_str() {
            Some(error) => assert_eq!(got, Err(error.to_owned()), "{name}"),
            None => assert_eq!(got.as_deref(), Ok(case["out"].as_str().unwrap()), "{name}"),
        }
    }
}

/// `-vertex-import` writes Go's file, name and content, prints Go's (cleaned) path, and
/// fails with Go's logged error.
#[test]
fn vertex_import_matches_go() {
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
        // Joined by hand, as Go's generator does: the import itself must clean it.
        let auth_dir = format!("{}/{}", dir.display(), case["auth_dir"].as_str().unwrap());
        let result = vertex_auth::import(
            std::path::Path::new(&auth_dir),
            key.to_str().unwrap(),
            case["prefix"].as_str().unwrap_or_default(),
            None,
        );
        // Files are listed where the import wrote (Go lists the cleaned auth dir).
        let written = result
            .as_ref()
            .ok()
            .and_then(|path| path.parent())
            .map_or_else(|| std::path::PathBuf::from(&auth_dir), std::path::Path::to_path_buf);
        let normalized = |text: &str| text.replace(&dir.display().to_string(), "DIR");
        let want = match case["errors"].as_array() {
            Some(errors) => {
                assert_eq!(errors.len(), 1, "{name}");
                Err(errors[0].as_str().unwrap().to_owned())
            }
            None => Ok(case["imported"].as_str().unwrap().to_owned()),
        };
        #[cfg(unix)]
        if let Ok(path) = &result {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600,
                "{name}"
            );
        }
        let got = result
            .map(|path| normalized(&path.display().to_string()))
            .map_err(|e| normalized(&e));
        assert_eq!(got, want, "{name}");
        let mut files = serde_json::Map::new();
        for entry in std::fs::read_dir(&written).into_iter().flatten().flatten() {
            let content = std::fs::read_to_string(entry.path()).unwrap();
            files.insert(entry.file_name().to_string_lossy().into_owned(), Value::String(content));
        }
        assert_eq!(Value::Object(files), case["files"], "{name}");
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

/// Go marshals the service account with sorted keys before decoding it, so of keys that
/// fold to the same field the last in sorted order wins, whatever the file order.
#[test]
fn key_file_folded_duplicates_follow_sorted_order() {
    let pem = fixture()["keys"]["pkcs1"].as_str().unwrap();
    let account = |entries: &[(&str, &str)]| {
        let mut sa = serde_json::Map::new();
        for (k, v) in entries {
            sa.insert((*k).into(), Value::String((*v).into()));
        }
        sa.insert("private_key".into(), Value::String(pem.into()));
        sa
    };
    // File order puts the bogus value last; sorted, "typE" < "type".
    let sa = account(&[("type", "service_account"), ("typE", "bogus")]);
    let token = vertex_auth::token_request(&sa, 1_700_000_000);
    assert!(token.is_ok(), "{token:?}");
    let sa = account(&[("typE", "service_account"), ("type", "bogus")]);
    let token = vertex_auth::token_request(&sa, 1_700_000_000);
    assert_eq!(token.err().as_deref(), Some(r#"unknown credential type: "bogus""#));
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

    let key = dir.join("key.json");
    std::fs::write(&key, key_of("two@proj-1.example", "two-new")).unwrap();
    let imported = vertex_auth::import(&dir, key.to_str().unwrap(), "", None).unwrap();
    assert_eq!(imported, second);
    assert_eq!(stored(&second), "two-new");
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
