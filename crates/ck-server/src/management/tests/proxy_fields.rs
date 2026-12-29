//! An upload and a fields edit refuse a proxy address the server cannot use.

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use wreq::Method;

use super::admin_contract::Fixture;

#[tokio::test]
async fn a_credential_upload_and_fields_edit_refuse_an_unusable_proxy() {
    let f = Fixture::new("unusable-proxy", false).await;
    let db = f.rt.store().credential_backend();
    let path = db.auth_dir().join("a.json");
    let document = |proxy: &str| json!({"type": "claude", "access_token": "fixture", "proxy_url": proxy}).to_string();
    let new = |query: &str| {
        let path = format!("/admin/v0/credentials{query}");
        f.request(Method::POST, &path).header("if-none-match", "*")
    };
    let upload = |proxy: &str| new("?name=a.json").body(document(proxy));
    let form = new("")
        .header("content-type", "multipart/form-data; boundary=gate")
        .body(format!(
            "--gate\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.json\"\r\n\r\n{}\r\n--gate--\r\n",
            document("not a url")
        ));
    let hash = || format!("\"{:x}\"", Sha256::digest(db.read(&path).unwrap().unwrap()));
    let patch = |proxy: Value| {
        f.request(Method::PATCH, "/admin/v0/credentials/a.json")
            .header("if-match", hash())
            .json(&json!({"proxy_url": proxy}))
    };
    let refused = |response: wreq::Response| async move {
        assert_eq!(response.status(), 400);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["errors"][0]["code"], "invalid_value", "{body}");
        let detail = &body["errors"][0]["detail"];
        assert_eq!(detail, "proxy_url is not a usable proxy address", "{body}");
    };
    refused(upload("not a url").send().await.unwrap()).await;
    refused(form.send().await.unwrap()).await;
    for proxy in [
        "$secret",
        "http://user:$secret@localhost",
        "http://user:%24secret@localhost",
    ] {
        let response = upload(proxy).send().await.unwrap();
        assert_eq!(response.status(), 400);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["errors"][0]["pointer"], "/proxy_url");
        assert!(body["errors"][0]["detail"].as_str().unwrap().contains("password"));
    }
    assert!(db.documents().unwrap().is_empty());
    assert_eq!(upload("direct").send().await.unwrap().status(), 200);
    refused(patch(json!("not a url")).send().await.unwrap()).await;
    let numbered = r#"{"type":"claude","access_token":"fixture","proxy_url":123}"#;
    let numbered = f
        .request(Method::POST, "/admin/v0/credentials?name=a.json")
        .header("if-match", hash())
        .body(numbered);
    refused(numbered.send().await.unwrap()).await;
    refused(patch(json!(123)).send().await.unwrap()).await;
    let stored: Value = serde_json::from_slice(&db.read(&path).unwrap().unwrap()).unwrap();
    assert_eq!(stored["proxy_url"], "direct");
    assert_eq!(patch(json!("http://127.0.0.1:1")).send().await.unwrap().status(), 200);
}
