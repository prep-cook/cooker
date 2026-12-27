//! Replays tests/fixtures/codex_client_go.json, written by Go's own functions at 6fecc6e
//! (tests/reference/codex_client/README.md).

use super::*;
use serde_json::Value;

fn vectors() -> Vec<Value> {
    serde_json::from_str(include_str!("../tests/fixtures/codex_client_go.json")).unwrap()
}

fn headers(v: &Value) -> HeaderMap {
    let mut out = HeaderMap::new();
    if let Some(map) = v["headers"].as_object() {
        for (k, val) in map {
            out.insert(
                http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                val.as_str().unwrap().parse().unwrap(),
            );
        }
    }
    out
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}

fn flag(v: &Value, key: &str) -> bool {
    v[key].as_bool().unwrap_or(false)
}

#[test]
fn replays_every_go_vector() {
    let vectors = vectors();
    let mut counts: HashMap<String, usize> = HashMap::new();
    for v in &vectors {
        let f = s(v, "fn");
        *counts.entry(f.to_owned()).or_default() += 1;
        let input = s(v, "in").as_bytes();
        let want = s(v, "out");
        let ctx = format!("{f}: {v}");
        let changed = |got: Option<Vec<u8>>| got.unwrap_or_else(|| input.to_vec());
        match f {
            "orphan" => {
                let got = rewrite_orphan_delegation_input(&headers(v), input, flag(v, "flag"));
                assert_eq!(String::from_utf8(changed(got)).unwrap(), want, "{ctx}");
            }
            "agent_input" => {
                let settings = Settings {
                    optimize_multi_agent_v2: flag(v, "flag"),
                    orphan_delegation: false,
                };
                let got = rewrite_multi_agent_v2_input(&headers(v), input, &settings, flag(v, "compat"));
                assert_eq!(String::from_utf8(changed(got)).unwrap(), want, "{ctx}");
            }
            "spawn_models" => {
                let available: Vec<AvailableModel> = v["models"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|m| AvailableModel {
                        id: s(m, "id").to_owned(),
                        display_name: s(m, "display_name").to_owned(),
                        description: s(m, "description").to_owned(),
                    })
                    .collect();
                assert_eq!(spawn_agent_models(&available, &registry_facts), want, "{ctx}");
            }
            "replace_models" => {
                assert_eq!(replace_spawn_agent_models(s(v, "in"), s(v, "markdown")), want, "{ctx}");
            }
            "prepare_tools" => {
                let (got, eligible) =
                    prepare_tools(&headers(v), input, flag(v, "flag"), || s(v, "markdown").to_owned());
                assert_eq!(String::from_utf8(changed(got)).unwrap(), want, "{ctx}");
                assert_eq!(eligible, flag(v, "bool"), "{ctx}");
            }
            "optimize" => {
                let settings = Settings {
                    optimize_multi_agent_v2: flag(v, "flag"),
                    orphan_delegation: false,
                };
                let (got, renamed) =
                    optimize_request(&headers(v), input, &settings, false, || s(v, "markdown").to_owned());
                assert_eq!(String::from_utf8(changed(got)).unwrap(), want, "{ctx}");
                assert_eq!(renamed, flag(v, "bool"), "{ctx}");
            }
            "conflict" => assert_eq!(has_namespace_conflict(input), flag(v, "bool"), "{ctx}"),
            "restore" => {
                let got = restore_response(input, flag(v, "flag"));
                assert_eq!(String::from_utf8(got).unwrap(), want, "{ctx}");
            }
            "client_ua" => assert_eq!(is_codex_client_user_agent(s(v, "in")), flag(v, "bool"), "{ctx}"),
            other => panic!("unknown vector fn {other}"),
        }
    }
    let expected = [
        ("client_ua", 9),
        ("replace_models", 8),
        ("restore", 7),
        ("orphan", 6),
        ("agent_input", 6),
        ("prepare_tools", 5),
        ("optimize", 5),
        ("conflict", 5),
        ("spawn_models", 1),
    ];
    for (f, n) in expected {
        assert_eq!(counts.get(f).copied().unwrap_or(0), n, "vector count for {f}");
    }
}

/// Go `strings.EqualFold`: the long s folds to `s`, so a Unicode-folded header still
/// marks a collab_spawn subagent.
#[test]
fn subagent_header_folds_like_go() {
    let mut h = HeaderMap::new();
    // As hyper delivers it: `http` refuses non-ASCII text in its string conversions.
    let folded = http::HeaderValue::from_bytes("collab_\u{17f}pawn".as_bytes()).unwrap();
    h.insert("x-openai-subagent", folded);
    let input = br#"{"input":[{"type":"function_call_output","call_id":"x","name":"create_thread","namespace":"codex_app","output":"o"}]}"#;
    let got = rewrite_orphan_delegation_input(&h, input, true).expect("the folded header marks a subagent");
    assert_ne!(got, input.to_vec());
    assert_eq!(
        String::from_utf8(got).unwrap(),
        r#"{"input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"Tool output from codex_app__create_thread:\no"}]}]}"#
    );
    h.insert("x-openai-subagent", "collab_spawnx".parse().unwrap());
    assert_eq!(rewrite_orphan_delegation_input(&h, input, true), None);
}

/// Tools already prepared at the Responses boundary only lose `message.encrypted`; the
/// description keeps whatever the boundary wrote and the model list is not rebuilt.
#[test]
fn prepared_tools_skip_the_model_list() {
    let mut h = HeaderMap::new();
    h.insert("user-agent", "codex_cli_rs/0.150.0".parse().unwrap());
    let input = br#"{"tools":[{"type":"namespace","name":"collaboration","tools":[{"type":"function","name":"spawn_agent","description":"Spawns an agent.","parameters":{"properties":{"message":{"encrypted":true}}}}]}]}"#;
    let settings = Settings {
        optimize_multi_agent_v2: true,
        orphan_delegation: false,
    };
    let (got, renamed) = optimize_request(&h, input, &settings, true, || panic!("model list rebuilt"));
    assert!(renamed);
    assert_eq!(
        String::from_utf8(got.unwrap()).unwrap(),
        r#"{"tools":[{"type":"namespace","name":"collaboration-optimize","tools":[{"type":"function","name":"spawn_agent","description":"Spawns an agent.","parameters":{"properties":{"message":{}}}}]}]}"#
    );
}

#[test]
fn settings_read_config_paths() {
    let cfg = Config::parse(
        "client:\n  codex:\n    optimize-multi-agent-v2: true\nupstream:\n  codex:\n    orphan-delegation-compatibility: true\n",
    )
    .unwrap();
    assert_eq!(
        Settings::from_config(&cfg),
        Settings {
            optimize_multi_agent_v2: true,
            orphan_delegation: true
        }
    );
    assert_eq!(Settings::from_config(&Config::default()), Settings::default());
}

#[test]
fn normalizes_missing_or_null_instructions() {
    for (input, want) in [
        (r#"{"model":"m"}"#, r#"{"model":"m","instructions":""}"#),
        (r#"{"instructions":null}"#, r#"{"instructions":""}"#),
        (r#"{"instructions":"keep"}"#, r#"{"instructions":"keep"}"#),
    ] {
        let mut body = input.as_bytes().to_vec();
        normalize_codex_instructions(&mut body);
        assert_eq!(String::from_utf8(body).unwrap(), want);
    }
}

fn collab_headers() -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert("user-agent", "codex_cli_rs/0.150.0".parse().unwrap());
    h.insert("x-openai-subagent", "collab_spawn".parse().unwrap());
    h
}

const BOTH: Settings = Settings {
    optimize_multi_agent_v2: true,
    orphan_delegation: true,
};

/// Every item is rewritten where it stands, in one pass: one edit of the whole body per item
/// would copy hundreds of gigabytes here.
#[test]
fn many_items_are_rewritten_in_one_pass() {
    const N: usize = 50_000;
    let body = |item: &str| {
        let items = [item, ", "].concat().repeat(N - 1) + item;
        format!(r#"{{ "input": [{items}] , "z":1}}"#)
    };
    let h = collab_headers();

    let output =
        r#"{"type":"function_call_output","call_id":"x","name":"create_thread","namespace":"codex_app","output":"o"}"#;
    let message = r#"{"type":"message","role":"user","content":[{"type":"input_text","text":"Tool output from codex_app__create_thread:\no"}]}"#;
    let got = rewrite_orphan_delegation_input(&h, body(output).as_bytes(), true).unwrap();
    assert!(got == body(message).as_bytes());

    let agent = r#"{"type":"agent_message","author":"a","content":[{"type":"encrypted_content","encrypted_content":"e"},{"type":"encrypted_content","encrypted_content":"f"}],"recipient":"r"}"#;
    let plain = r#"{"type":"message","content":[{"type":"input_text","text":"e"},{"type":"input_text","text":"f"}],"role":"user"}"#;
    let got = rewrite_multi_agent_v2_input(&h, body(agent).as_bytes(), &BOTH, true).unwrap();
    assert!(got == body(plain).as_bytes());

    let tool = r#"{"type":"additional_tools","tools":[{"type":"function","name":"send_message","parameters":{"properties":{"message":{"type":"string","encrypted":true}}}}]}"#;
    let stripped = tool.replace(r#","encrypted":true"#, "");
    let (got, eligible) = prepare_tools(&h, body(tool).as_bytes(), true, String::new);
    assert!(eligible && got.unwrap() == body(&stripped).as_bytes());
}

/// Tools are found in `tools` first; the edits still land by position, and a namespace with
/// two `spawn_agent` tools is renamed once.
#[test]
fn edits_follow_the_document_order() {
    let body = |namespace: &str, encrypted: &str, description: &str| {
        let tool = format!(
            r#"{{"type":"function","name":"spawn_agent","parameters":{{"properties":{{"message":{{"type":"string"{encrypted}}}}}}},"description":"{description}"}}"#
        );
        let namespace = format!(r#"{{"type":"namespace","tools":[{tool},{tool}],"name":"{namespace}"}}"#);
        format!(
            r#"{{"input":[{{"type":"additional_tools","tools":[{namespace}]}},{{"role":"user"}}],"tools":[{namespace}]}}"#
        )
    };
    let input = body("collaboration", r#","encrypted":true"#, "Spawns an agent.");
    let listed = replace_spawn_agent_models("Spawns an agent.", "- m");
    assert_ne!(listed, "Spawns an agent.");
    let quoted = String::from_utf8(gj::stringify(listed.as_bytes())).unwrap();
    let (got, renamed) = optimize_request(&collab_headers(), input.as_bytes(), &BOTH, false, || "- m".into());
    assert!(renamed);
    assert_eq!(
        String::from_utf8(got.unwrap()).unwrap(),
        body("collaboration-optimize", "", quoted.trim_matches('"'))
    );
}

/// Only the first `spawn_agent` descriptions get the model list. Their namespace's name is read
/// once, however many tools it holds: reading its padding once per tool would take minutes.
#[test]
fn many_spawn_tools_get_a_few_lists_and_one_rename() {
    const N: usize = 20_000;
    let tool = |description: &str| format!(r#"{{"type":"function","name":"spawn_agent","description":{description}}}"#);
    let body = |namespace: &str, tools: &[String]| {
        let tools = tools.join(",");
        format!(r#"{{"tools":[{{"type":"namespace","name":"{namespace}","tools":[{tools}]}}]}}"#)
    };
    let plain = tool(r#""Spawns an agent.""#);
    let listed = replace_spawn_agent_models("Spawns an agent.", "- m");
    let listed = tool(&String::from_utf8(gj::stringify(listed.as_bytes())).unwrap());
    let mut tools = vec![plain.clone(); N];
    let padded = format!("{}collaboration", " ".repeat(4 << 20));
    let input = body(&padded, &tools);
    tools[..MAX_LISTED_SPAWN_TOOLS].fill(listed);
    assert_ne!(tools[0], plain);
    let (got, renamed) = optimize_request(&collab_headers(), input.as_bytes(), &BOTH, false, || "- m".into());
    assert!(renamed);
    assert!(got.unwrap() == body("collaboration-optimize", &tools).as_bytes());
}

/// An upstream body nested past the limit is passed on as it came.
#[test]
fn a_deep_response_is_not_restored() {
    let deep = |n: usize| {
        let (open, close) = ("[".repeat(n), "]".repeat(n));
        format!(r#"{{"name":"collaboration-optimize","type":"namespace","x":{open}{close}}}"#)
    };
    let shallow = deep(2);
    assert_ne!(restore_response(shallow.as_bytes(), true), shallow.as_bytes());
    let deep = deep(9_000);
    assert!(restore_response(deep.as_bytes(), true) == deep.as_bytes());
}
