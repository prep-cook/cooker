use super::*;

#[tokio::test]
async fn credential_upload_does_not_quote_part_headers() {
    let served = seeded(KEY);
    let token = "fake-credential-token";
    let document = format!(r#"{{"padding":"{}","access_token":"{token}"}}"#, "x".repeat(80));
    let file = "Content-Disposition: form-data; name=file; filename=x.json";
    let headers = [
        ("if-none-match", "*"),
        ("content-type", "multipart/form-data; boundary=b"),
    ];
    for line in [
        document,
        format!(r#"{{"access_token":"{token}"}}"#),
        format!("{} {token}", "x".repeat(80)),
    ] {
        let body = format!("--b\r\n{file}\r\n{line}\r\n--b--\r\n");
        let (status, _, answer) = send(&served, ("POST", "/admin/v0/credentials"), &headers, &body).await;
        assert_eq!(status, 400);
        assert!(!answer.to_string().contains(token));
        let error = &answer["errors"][0];
        assert_eq!(error["code"], "invalid_body");
        let detail = error["detail"].as_str().unwrap();
        let reason = detail.strip_prefix("invalid multipart form: malformed MIME header");
        assert!(reason.is_some_and(|rest| !rest.contains('"')), "{detail}");
    }
    assert_eq!(stored(&served), [Some(A.into()), Some(B.into())]);
}
