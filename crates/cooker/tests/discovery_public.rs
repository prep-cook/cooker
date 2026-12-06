//! Downstream-caller proof for the discovery split: both helpers stay importable at
//! their original public paths, `cooker::discovery::parse_txt_list` and
//! `cooker::discovery::sanitize_endpoint_path`. A library consumer cannot name the
//! private `resolved` module, so this test compiles only while the re-export exists.
use cooker::discovery::{parse_txt_list, sanitize_endpoint_path};

#[test]
fn discovery_helpers_keep_their_public_paths() {
    assert_eq!(
        parse_txt_list("chat-completions, responses"),
        vec!["chat-completions", "responses"]
    );
    assert_eq!(sanitize_endpoint_path("/v1"), "/v1");
    assert!(sanitize_endpoint_path("../escape").is_empty());
}
