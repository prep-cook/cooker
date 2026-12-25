//! The provider's address that a sign-in answers.

use super::*;

/// The addresses of the Go recording, with each parameter but the random ones.
#[tokio::test]
async fn a_sign_in_opens_the_recorded_address() {
    let recorded: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/manage_go.json"
    )))
    .unwrap();
    let scenarios = recorded["credentials"].as_array().unwrap();
    let scenario = scenarios.iter().find(|one| one["name"] == "oauth_sessions").unwrap();
    // Random values are compared by their length.
    let known = |address: &url::Url| -> (String, Vec<(String, String)>) {
        let query = address.query_pairs().into_owned().map(|(name, value)| {
            let random = matches!(name.as_str(), "state" | "code_challenge");
            let value = if random { value.len().to_string() } else { value };
            (name, value)
        });
        (address[..url::Position::AfterPath].to_owned(), query.collect())
    };
    let server = offline();
    let mut compared = 0;
    for step in scenario["steps"].as_array().unwrap() {
        let Some(address) = step["response"]["url"].as_str() else {
            continue;
        };
        let (_, provider) = step["path"].as_str().unwrap().split_once("provider=").unwrap();
        let started = server.start(provider).await;
        assert_eq!(
            known(&started.address),
            known(&url::Url::parse(address).unwrap()),
            "{provider}"
        );
        compared += 1;
    }
    assert_eq!(compared, 2);
}
