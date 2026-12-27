//! Replays the recorded Codex request optimization calls.

use super::*;
use serde_json::Value;

fn headers(v: &Value) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (k, val) in v["headers"].as_object().into_iter().flatten() {
        out.insert(
            http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            val.as_str().unwrap().parse().unwrap(),
        );
    }
    out
}

fn flag(v: &Value, key: &str) -> bool {
    v[key].as_bool().unwrap_or(false)
}

fn settings(v: &Value) -> Settings {
    Settings {
        optimize_multi_agent_v2: flag(v, "optimize"),
        orphan_delegation: flag(v, "orphan"),
    }
}

#[test]
fn replays_go_optimization() {
    let vectors: Vec<Value> =
        serde_json::from_str(include_str!("../tests/fixtures/codex_client_translate_go.json")).unwrap();
    assert_eq!(vectors.len(), 8);
    for v in vectors {
        assert_eq!(v["fn"], "optimize_auth");
        let input = v["in"].as_str().unwrap().as_bytes();
        let (got, renamed) = optimize_for_auth(&headers(&v), input.to_vec(), &settings(&v), flag(&v, "compat"), false);
        assert_eq!(String::from_utf8(got).unwrap(), v["out"].as_str().unwrap(), "{v}");
        assert_eq!(renamed, flag(&v, "bool"), "{v}");
    }
}

/// Orphan delegation is a shared `upstream.codex` setting (Go 52d5507d): API keys read it.
#[test]
fn orphan_delegation_is_shared_with_api_keys() {
    let cfg = Config::parse(
        "client:\n  codex:\n    optimize-multi-agent-v2: true\nupstream:\n  codex:\n    orphan-delegation-compatibility: true\n",
    )
    .unwrap();
    assert!(Settings::from_config(&cfg).orphan_delegation);
    let api_key = Settings::from_config(cfg.for_api_key());
    assert!(api_key.orphan_delegation && api_key.optimize_multi_agent_v2);
}

/// Antigravity gets a Codex client's agent message as a user turn, and only a Codex client's.
#[test]
fn an_agent_message_reaches_antigravity_as_a_user_turn() {
    let cfg = Config::parse("client:\n  codex:\n    optimize-multi-agent-v2: true\n").unwrap();
    let ctx = RequestCtx { model: "gemini-3-pro" };
    let body = br#"{"input":[{"type":"agent_message","content":[{"type":"input_text","text":"from an agent"}]},{"role":"user","content":"hi"}]}"#;
    for (user_agent, kept) in [("codex_cli_rs/1.0", true), ("curl/8", false)] {
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", user_agent.parse().unwrap());
        let client = Client::new(&headers, &cfg);
        let out =
            translate_request_envelope(Format::OpenAIResponse, Format::Antigravity, &ctx, body, &client, None).unwrap();
        let out: Value = serde_json::from_slice(&out).unwrap();
        let text = out["request"]["contents"].to_string();
        assert!(text.contains(r#""text":"hi""#), "{user_agent}: {text}");
        assert_eq!(text.contains(r#""text":"from an agent""#), kept, "{user_agent}: {text}");
    }
}
