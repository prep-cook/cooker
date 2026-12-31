use super::*;

async fn prepare(body: &str, count: bool, shaped: bool, cfg: &str) -> Result<Prepared, ExecError> {
    let mut credential = harness_credential();
    if !shaped {
        credential.attributes.insert("api_key".into(), "local".into());
    }
    prepare_with(body, count, &credential, !shaped, cfg).await
}

async fn prepare_with(
    body: &str,
    count: bool,
    credential: &Credential,
    contract: bool,
    cfg: &str,
) -> Result<Prepared, ExecError> {
    let executor = ClaudeExecutor::with_client(wreq::Client::new(), DEFAULT_BASE_URL);
    let req = client_request(body.into());
    let cfg = Config::parse(cfg).unwrap();
    let mut ctx = req.ctx(&executor, credential, &cfg);
    ctx.contract = contract;
    if count {
        ctx.prepare_count(&req.input(), &req.body, &req.body).await
    } else {
        ctx.prepare_messages(&req.input(), &req.body, &req.body, false).await
    }
}

#[tokio::test]
async fn five_minutes_survives_replacement_and_eviction() {
    for n in [0, 4] {
        let mut turns = vec![
            r#"{"role":"user","content":[{"type":"text","text":"x","cache_control":{"type":"ephemeral","ttl":"5m"}}]}"#,
        ];
        turns.extend(std::iter::repeat_n(
            r#"{"role":"assistant","content":[{"type":"text","text":"y","cache_control":{"type":"ephemeral"}}]}"#,
            n,
        ));
        let body = format!(r#"{{"model":"m","max_tokens":64,"messages":[{}]}}"#, turns.join(","));
        let sent = prepare(&body, false, true, "").await.unwrap();
        assert_eq!(cloak::count_cache_controls(&sent.body), if n == 0 { 2 } else { 4 });
        assert!(!signals::has_1h_ttl(&sent.body));
        assert_eq!(
            rawjson::get(&sent.body, "messages.0.content.1.cache_control.ttl").str() == "5m",
            n == 0
        );
    }
}

#[tokio::test]
async fn relocated_system_keeps_five_minutes() {
    for model in ["m", "claude-sonnet-4-6"] {
        let body = format!(
            r#"{{"model":"{model}","system":[{{"type":"text","text":"s","cache_control":{{"type":"ephemeral", "ttl":"5m"}}}}],"messages":[{{"role":"user","content":"x"}}]}}"#
        );
        for count in [false, true] {
            let sent = prepare(&body, count, true, "").await.unwrap();
            assert!(!signals::has_1h_ttl(&sent.body));
            assert_eq!(sent.body.matches(r#""ttl":"5m""#).count(), 1);
        }
    }
}

#[tokio::test]
async fn root_moves_once_to_last_eligible_block() {
    let body = r#"{"model":"m","max_tokens":64,"cache_control":{"type":"ephemeral", "ttl":"5m"},"messages":[{"role":"user","content":"x"},{"role":"assistant","content":[{"type":"text","text":"y"},{"type":"text","text":" "}]}]}"#;
    let sent = prepare(body, false, true, "").await.unwrap();
    assert!(!rawjson::get(&sent.body, "cache_control").exists());
    assert!(
        rawjson::get(&sent.body, "messages.1.content.0.cache_control").json() == r#"{"type":"ephemeral", "ttl":"5m"}"#
    );
    assert!(!rawjson::get(&sent.body, "messages.1.content.1.cache_control").exists());
    assert!(!signals::has_1h_ttl(&sent.body));
}

#[tokio::test]
async fn caller_root_uses_a_slot() {
    let part = r#"{"type":"text","text":"x","cache_control":{"type":"ephemeral"}}"#;
    for count in [false, true] {
        for (thread, dropped) in [("", 1), (r#""thread":"t","#, 2)] {
            let body = format!(
                r#"{{"model":"m",{thread}"cache_control":{{"type":"ephemeral"}},"messages":[{{"role":"user","content":[{}]}}]}}"#,
                [part; 4].join(",")
            );
            let sent = prepare(&body, count, false, "").await.unwrap();
            assert!(rawjson::get(&sent.body, "cache_control").exists());
            for i in 0..4 {
                assert_eq!(
                    rawjson::get(&sent.body, &format!("messages.0.content.{i}.cache_control")).exists(),
                    i >= dropped
                );
            }
        }
    }
}

#[tokio::test]
async fn scope_only_narrows_in_evaluation_order() {
    let body = r#"{"model":"m","prompt_cache_options":{"mode":"explicit"},"cache_control":{"type":"ephemeral","scope":"global"},"messages":[{"role":"user","content":[{"type":"text","text":"x","cache_control":{"type":"ephemeral","scope":"global","ttl":"1h"}}]}],"system":[{"type":"text","text":"s","cache_control":{"type":"ephemeral","ttl":"1h"}}],"tools":[{"name":"t","cache_control":{"type":"ephemeral","scope":"global","ttl":"1h"}}]}"#;
    for count in [false, true] {
        let sent = prepare(body, count, false, "").await.unwrap();
        assert!(rawjson::get(&sent.body, "tools.0.cache_control.scope").str() == "global");
        assert!(!rawjson::get(&sent.body, "messages.0.content.0.cache_control.scope").exists());
        assert!(rawjson::get(&sent.body, "messages.0.content.0.cache_control.ttl").str() == "1h");
        assert!(!rawjson::get(&sent.body, "cache_control.scope").exists());
    }
}

#[tokio::test]
async fn markers_skip_blank_text() {
    let body = r#"{"model":"m","system":[{"type":"text","text":"s"},{"type":"text","text":" "}],"messages":[{"role":"user","content":[{"type":"text","text":"x"},{"type":"text","text":"\n"}]},{"role":"assistant","content":" "}]}"#;
    let sent = prepare(body, false, false, "").await.unwrap();
    for section in ["system", "messages.0.content"] {
        assert!(rawjson::get(&sent.body, &format!("{section}.0.cache_control")).exists());
        assert!(!rawjson::get(&sent.body, &format!("{section}.1.cache_control")).exists());
    }
    assert!(rawjson::get(&sent.body, "messages.1.content").str() == " ");
    let body = r#"{"model":"m","messages":[{"role":"user","content":[{"type":"text","text":" "},{"type":"text","text":"x"}]}]}"#;
    let sent = prepare(body, false, true, "").await.unwrap();
    assert!(!rawjson::get(&sent.body, "messages.0.content.1.cache_control").exists());
    assert!(rawjson::get(&sent.body, "messages.0.content.2.cache_control").exists());
}

#[tokio::test]
async fn blank_marker_cannot_narrow_later_scope() {
    let body = r#"{"model":"m","system":[{"type":"text","text":" ","cache_control":{"type":"ephemeral"}}],"messages":[{"role":"user","content":[{"type":"text","text":"x","cache_control":{"type":"ephemeral","scope":"global"}}]}]}"#;
    for count in [false, true] {
        let sent = prepare(body, count, false, "").await.unwrap();
        assert!(!rawjson::get(&sent.body, "system.0.cache_control").exists());
        assert!(rawjson::get(&sent.body, "messages.0.content.0.cache_control.scope").str() == "global");
    }
}

#[tokio::test]
async fn empty_text_preserves_whitespace_and_user_turns() {
    let body = r#"{"model":"m","prompt_cache_options":{"mode":"explicit"},"messages":[{"role":"user","content":[{"type":"text","text":""}]},{"role":"assistant","content":[{"type":"text","text":""}]},{"role":"user","content":[{"type":"text","text":""},{"text" : "\u0020", "type":"text"},{"type":"text","text":""}]}]}"#;
    for count in [false, true] {
        let sent = prepare(body, count, false, "").await.unwrap();
        assert_eq!(rawjson::get(&sent.body, "messages").items().len(), 2);
        assert!(rawjson::get(&sent.body, "messages.0.content").json() == "[]");
        assert!(rawjson::get(&sent.body, "messages.1.content").json() == r#"[{"text" : "\u0020", "type":"text"}]"#);
    }
}

#[tokio::test]
async fn count_extracts_final_betas() {
    let body = r#"{"model":"m","betas":["old-feature"],"messages":[{"role":"user","content":"x"}]}"#;
    let cfg =
        "requests:\n  payload:\n    override:\n      - models: [{name: m}]\n        params: {betas: [new-feature]}\n";
    for count in [false, true] {
        let sent = prepare(body, count, false, cfg).await.unwrap();
        assert!(!rawjson::get(&sent.body, "betas").exists());
        assert!(
            sent.headers
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("anthropic-beta") && v.contains("new-feature"))
        );
        assert!(!sent.headers.iter().any(|(_, v)| v.contains("old-feature")));
    }
}

#[tokio::test]
async fn count_validates_final_system_position() {
    let body = r#"{"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"x"},{"role":"assistant","content":"s"}]}"#;
    let cfg = "requests:\n  payload:\n    override:\n      - models: [{name: '*'}]\n        params: {messages.1.role: system}\n";
    for count in [false, true] {
        assert!(matches!(prepare(body, count, false, cfg).await, Err(e) if e.status == 400));
        let repaired = body.replace("assistant", "system");
        let cfg = cfg.replace("messages.1.role: system", "model: m");
        assert!(prepare(&repaired, count, false, &cfg).await.is_ok());
    }
}

#[tokio::test]
async fn count_binds_preserved_thinking_like_generation() {
    let body = r#"{"model":"claude-opus-5-5","max_tokens":64,"thinking":{"type":"adaptive"},"messages":[{"role":"user","content":"x"},{"role":"assistant","content":[{"type":"redacted_thinking","data":"old"},{"type":"text","text":"y"}]},{"role":"user","content":"z"}]}"#;
    for count in [false, true] {
        let sent = prepare(body, count, true, "").await.unwrap();
        assert!(rawjson::get(&sent.body, "thinking.block_binding.prefix_mismatch_behavior").str() == "drop_block");
    }
}

fn ordered_durations(body: &str) -> Vec<String> {
    let mut durations = Vec::new();
    for (_, block) in signals::blocks(body) {
        let cc = rawjson::get(&block, "cache_control");
        if cloak::valid_cache_control(&cc) {
            let ttl = cc.get("ttl");
            durations.push(if ttl.exists() {
                ttl.str().to_owned()
            } else {
                "5m".into()
            });
        }
    }
    assert!(durations.windows(2).all(|pair| pair != ["5m", "1h"]), "{durations:?}");
    durations
}

#[tokio::test]
async fn mixed_durations_survive_system_relocation() {
    let body = r#"{"model":"claude-sonnet-4-6","max_tokens":64,"system":[{"type":"text","text":"s","cache_control":{"type":"ephemeral","ttl":"1h"}}],"messages":[{"role":"user","content":"x"},{"role":"assistant","content":[{"type":"text","text":"answer","cache_control":{"type":"ephemeral","ttl":"5m"}}]}]}"#;
    for count in [false, true] {
        let sent = prepare(body, count, true, "").await.unwrap();
        ordered_durations(&sent.body);
        let reminder = if count { 0 } else { 1 };
        let path = format!("messages.0.content.{reminder}.cache_control.ttl");
        assert_eq!(rawjson::get(&sent.body, &path).str(), "1h");
        assert_eq!(
            rawjson::get(&sent.body, "messages.1.content.0.cache_control.ttl").str(),
            "5m"
        );
    }
}

#[tokio::test]
async fn moved_system_hour_behind_five_minute_user() {
    let body = r#"{"model":"claude-opus-5-5","max_tokens":64,"system":[{"type":"text","text":"s","cache_control":{"type":"ephemeral","ttl":"1h"}}],"messages":[{"role":"user","content":[{"type":"text","text":"x","cache_control":{"type":"ephemeral","ttl":"5m"}}]},{"role":"assistant","content":"answer"},{"role":"user","content":"question"}]}"#;
    let mut credential = harness_credential();
    credential.attributes.insert("api_key".into(), "local".into());
    credential.attributes.insert("cloak_mode".into(), "always".into());
    for count in [false, true] {
        let sent = prepare_with(body, count, &credential, true, "").await.unwrap();
        assert_eq!(rawjson::get(&sent.body, "messages.1.role").str(), "system");
        assert_eq!(ordered_durations(&sent.body), vec!["5m"; if count { 2 } else { 4 }]);
    }
}

#[tokio::test]
async fn one_to_three_relocated_hours_never_raise_caller_five_minutes() {
    use serde_json::json;
    let hour = json!({"type":"text", "text":"s", "cache_control":{"type":"ephemeral", "ttl":"1h"}});
    let short = json!({"type":"text", "text":"probe", "cache_control":{"type":"ephemeral", "ttl":"5m"}});
    for hours in 1..=3 {
        for (count, limit) in [(false, 64), (true, 64), (false, 1)] {
            let body = json!({
                "model":"claude-opus-5-5", "max_tokens":limit, "prompt_cache_options":{"mode":"explicit"},
                "system":vec![&hour; hours], "messages":[{"role":"user", "content":[short]}]
            })
            .to_string();
            assert_eq!(signals::probe_or_helper(&body), limit == 1);
            let sent = prepare(&body, count, true, "").await.unwrap();
            let user = if count { 0 } else { 1 };
            let path = format!("messages.0.content.{user}.cache_control.ttl");
            assert_eq!(rawjson::get(&sent.body, &path).str(), "5m", "{hours}, {count}, {limit}");
            assert_eq!(ordered_durations(&sent.body), vec!["5m"; hours + 1]);
            for i in 1..=hours {
                let path = format!("messages.{i}.content.0.cache_control");
                let cc = rawjson::get(&sent.body, &path);
                assert!(cloak::valid_cache_control(&cc) && !cc.get("ttl").exists(), "{path}");
            }
        }
    }
}

#[tokio::test]
async fn three_breakpoints_keep_only_leading_hours_after_relocation() {
    use serde_json::json;
    let marked = |ttl: &&str| json!({"type":"text", "text":"x", "cache_control":{"type":"ephemeral", "ttl":ttl}});
    for bits in 0..8 {
        let input = [4, 2, 1].map(|bit| if bits & bit == 0 { "5m" } else { "1h" });
        for systems in [1, 2] {
            let body = json!({
                "model":"claude-opus-5-5", "max_tokens":64, "prompt_cache_options":{"mode":"explicit"},
                "system":input[..systems].iter().map(marked).collect::<Vec<_>>(),
                "messages":[
                    {"role":"user","content":input[systems..].iter().map(marked).collect::<Vec<_>>()},
                    {"role":"assistant","content":"answer"}, {"role":"user","content":"question"}
                ]
            })
            .to_string();
            let mut expected = input;
            expected.rotate_left(systems);
            if let Some(short) = expected.iter().position(|ttl| *ttl == "5m") {
                expected[short..].fill("5m");
            }
            for count in [false, true] {
                let sent = prepare(&body, count, true, "").await.unwrap();
                assert_eq!(ordered_durations(&sent.body), expected, "{input:?}, {systems}, {count}");
            }
        }
    }
}

#[tokio::test]
async fn invalid_input_never_extends_a_short_write() {
    use serde_json::json;
    for (input, expected) in [
        (["1h", "5m", "1h"], ["1h", "5m", "5m"]),
        (["5m", "1h", "1h"], ["5m"; 3]),
        (["", "1h", "1h"], ["5m"; 3]),
    ] {
        let blocks = input.map(|ttl| {
            let mut cc = json!({"type":"ephemeral"});
            if !ttl.is_empty() {
                cc["ttl"] = json!(ttl);
            }
            json!({"type":"text", "text":"x", "cache_control":cc})
        });
        let body = json!({"model":"m", "max_tokens":64, "messages":[{"role":"user","content":blocks}]});
        for count in [false, true] {
            let sent = prepare(&body.to_string(), count, true, "").await.unwrap();
            // Generation also has a proxy identity marker before the three caller markers.
            assert_eq!(ordered_durations(&sent.body)[usize::from(!count)..], expected);
        }
    }
}

#[tokio::test]
async fn payload_breakpoints_follow_final_order() {
    let hour = r#"{"model":"m","max_tokens":64,"messages":[{"role":"user","content":[{"type":"text","text":"x"},{"type":"text","text":"y","cache_control":{"type":"ephemeral","ttl":"1h"}}]}]}"#;
    let short = r#"{"model":"m","max_tokens":64,"messages":[{"role":"user","content":[{"type":"text","text":"x","cache_control":{"type":"ephemeral","ttl":"5m"}},{"type":"text","text":"y"},{"type":"text","text":"z"}]}]}"#;
    for count in [false, true] {
        for (ttl, expected) in [("", "1h"), (", ttl: 5m", "5m")] {
            let cfg = format!(
                "requests:\n  payload:\n    override:\n      - models: [{{name: '*'}}]\n        params: {{messages.0.content.0.cache_control: {{type: ephemeral{ttl}}}}}\n"
            );
            let sent = prepare(hour, count, false, &cfg).await.unwrap();
            assert_eq!(ordered_durations(&sent.body), [expected; 2]);
            assert_eq!(
                rawjson::get(&sent.body, "messages.0.content.0.cache_control.ttl").str(),
                expected
            );
        }
        let cfg = "requests:\n  payload:\n    override:\n      - models: [{name: '*'}]\n        params:\n          messages.0.content.1.cache_control: {type: ephemeral, ttl: 1h}\n          messages.0.content.2.cache_control: {type: ephemeral, ttl: 1h}\n";
        let sent = prepare(short, count, false, cfg).await.unwrap();
        assert_eq!(ordered_durations(&sent.body), ["5m"; 3]);
        // A rule-supplied hour extends an unspecified prefix, not an explicit five minutes.
        let implicit = rawjson::delete(short, "messages.0.content.0.cache_control.ttl");
        let sent = prepare(&implicit, count, false, cfg).await.unwrap();
        assert_eq!(ordered_durations(&sent.body), ["1h"; 3]);
        // An operator can explicitly replace the first duration, even on invalid input.
        let inverted = rawjson::set_raw(
            short,
            "messages.0.content.1.cache_control",
            r#"{"type":"ephemeral","ttl":"1h"}"#,
        );
        let cfg = "requests:\n  payload:\n    override:\n      - models: [{name: '*'}]\n        params: {messages.0.content.0.cache_control.ttl: 1h}\n";
        let sent = prepare(&inverted, count, false, cfg).await.unwrap();
        assert_eq!(ordered_durations(&sent.body), ["1h", "1h"]);
    }
}

#[tokio::test]
async fn caller_duration_survives_probe_and_default_placement() {
    for limit in [1, 64] {
        let body = format!(
            r#"{{"model":"m","max_tokens":{limit},"messages":[{{"role":"user","content":[{{"type":"text","text":"probe","cache_control":{{"type":"ephemeral","ttl":"1h"}}}}]}}]}}"#
        );
        let sent = prepare(&body, false, true, "").await.unwrap();
        assert_eq!(ordered_durations(&sent.body), ["1h", "1h"]);
        assert!(rawjson::get(&sent.body, "messages.0.content.1.cache_control.ttl").str() == "1h");
    }
}

#[tokio::test]
async fn cli_default_hour_stops_at_explicit_five_minutes() {
    let body = r#"{"model":"m","max_tokens":64,"messages":[{"role":"user","content":"x"},{"role":"assistant","content":[{"type":"text","text":"answer","cache_control":{"type":"ephemeral"}}]}]}"#;
    let sent = prepare(body, false, true, "").await.unwrap();
    assert_eq!(ordered_durations(&sent.body), ["1h", "1h", "1h"]);
    let mixed = body.replace(r#""content":"x""#, r#""content":[{"type":"text","text":"x","cache_control":{"type":"ephemeral","ttl":"1h"}},{"type":"text","text":"y","cache_control":{"type":"ephemeral","ttl":"5m"}}]"#);
    let sent = prepare(&mixed, false, true, "").await.unwrap();
    assert_eq!(ordered_durations(&sent.body), ["1h", "1h", "5m", "5m"]);
}

#[tokio::test]
async fn fallback_billing_matches_before_cleanup() {
    let executor = ClaudeExecutor::with_client(wreq::Client::new(), DEFAULT_BASE_URL);
    let credential = uncloaked_cli_key();
    let body = r#"{"model":"claude-sonnet-4-6","max_tokens":64,"messages":[{"role":"user","content":[{"type":"text","text":""},{"type":"text","text":"aaaaaaaaaaaaaaaaaaaaa"}]}]}"#;
    let req = client_request(body.into());
    let cfg = Config::parse("").unwrap();
    let ctx = req.ctx(&executor, &credential, &cfg);
    // The old order read the first text before cleanup. Only cch depends on the final bytes.
    let old = ctx.fallback_billing(
        &req.headers,
        body,
        &detect::Detection::default(),
        &session::Continuity::default(),
        None,
    );
    let sent = ctx
        .prepare_messages(&req.input(), &req.body, &req.body, false)
        .await
        .unwrap();
    assert_eq!(rawjson::get(&sent.body, "messages.0.content").items().len(), 1);
    let expected = signing::sign(rawjson::set_str(&sent.body, "system.0.text", &old)).unwrap();
    assert!(sent.body == expected);
}

#[tokio::test]
async fn blank_marker_does_not_block_rolling_answer() {
    let body = r#"{"model":"m","max_tokens":64,"messages":[{"role":"user","content":"x"},{"role":"assistant","content":[{"type":"text","text":"answer"},{"type":"text","text":" ","cache_control":{"type":"ephemeral"}}]}]}"#;
    for shaped in [true, false] {
        let sent = prepare(body, false, shaped, "").await.unwrap();
        assert!(rawjson::get(&sent.body, "messages.1.content.0.cache_control").exists());
        assert!(!rawjson::get(&sent.body, "messages.1.content.1.cache_control").exists());
    }
}

#[tokio::test]
async fn payload_cannot_reintroduce_empty_text() {
    let body = r#"{"model":"m","max_tokens":64,"messages":[{"role":"user","content":"before"}]}"#;
    let cfg = r#"requests:
  payload:
    override:
      - models: [{name: '*'}]
        params:
          messages.0.content: [{type: text, text: 'x'}, {type: text, text: ''}]
"#;
    for count in [false, true] {
        let sent = prepare(body, count, false, cfg).await.unwrap();
        assert!(rawjson::get(&sent.body, "messages.0.content.0.text").str() == "x");
        assert_eq!(rawjson::get(&sent.body, "messages.0.content").items().len(), 1);
    }
}

#[tokio::test]
async fn filtering_before_five_minutes_shortens_relocated_hour() {
    for (count, limit) in [(false, 64), (true, 64), (false, 1)] {
        let body = serde_json::json!({
            "model":"claude-opus-5-5", "max_tokens":limit, "prompt_cache_options":{"mode":"explicit"},
            "system":[{"type":"text", "text":"s", "cache_control":{"type":"ephemeral", "ttl":"1h"}}],
            "messages":[{"role":"user", "content":[
                {"type":"text", "text":"<system-reminder>remove</system-reminder>"},
                {"type":"text", "text":"probe", "cache_control":{"type":"ephemeral", "ttl":"5m"}}
            ]}]
        })
        .to_string();
        assert_eq!(signals::probe_or_helper(&body), limit == 1);
        let index = usize::from(!count);
        let cfg = format!(
            "requests:\n  payload:\n    filter:\n      - models: [{{name: '*'}}]\n        params: [messages.0.content.{index}]\n"
        );
        let sent = prepare(&body, count, true, &cfg).await.unwrap();
        let user = rawjson::get(&sent.body, &format!("messages.0.content.{index}"));
        assert!(user.get("text").str() == "probe");
        assert_eq!(user.get("cache_control.ttl").str(), "5m");
        assert_eq!(ordered_durations(&sent.body), ["5m", "5m"]);
        assert!(!rawjson::get(&sent.body, "messages.1.content.0.cache_control.ttl").exists());
    }
}

fn uncloaked_cli_key() -> Credential {
    let mut credential = harness_credential();
    for (name, value) in [
        ("api_key", "local"),
        ("fingerprint_profile", "claude-code-cli"),
        ("cloak_mode", "never"),
    ] {
        credential.attributes.insert(name.into(), value.into());
    }
    credential
}

#[tokio::test]
async fn fallback_billing_preserves_ordered_system_durations() {
    let body = r#"{"model":"claude-sonnet-4-6","max_tokens":64,"system":[{"type":"text","text":"first","cache_control":{"type":"ephemeral","ttl":"1h"}},{"type":"text","text":"second","cache_control":{"type":"ephemeral","ttl":"5m"}}],"messages":[{"role":"user","content":"x"}]}"#;
    let sent = prepare_with(body, false, &uncloaked_cli_key(), false, "")
        .await
        .unwrap();
    assert!(
        rawjson::get(&sent.body, "system.0.text")
            .str()
            .starts_with(cloak::BILLING_PREFIX)
    );
    assert_eq!(rawjson::get(&sent.body, "system.1.cache_control.ttl").str(), "1h");
    assert_eq!(rawjson::get(&sent.body, "system.2.cache_control.ttl").str(), "5m");
}

#[tokio::test]
async fn blank_skipping_preserves_master_billing_fingerprint() {
    // Master wrapped a lone reminder, but with another string it wrapped that string instead.
    for (tail, suffix) in [(r#",{"role":"user","content":" "}"#, "031"), ("", "d7b")] {
        let body = format!(
            r#"{{"model":"claude-sonnet-4-6","max_tokens":64,"messages":[{{"role":"user","content":"<system-reminder>abc</system-reminder>"}}{tail}]}}"#
        );
        let sent = prepare_with(&body, false, &uncloaked_cli_key(), false, "")
            .await
            .unwrap();
        assert!(rawjson::get(&sent.body, "messages.0.content.0.cache_control").exists());
        let billing = rawjson::get(&sent.body, "system.0.text");
        assert!(billing.str().contains(&format!("cc_version=2.1.280.{suffix};")));
    }
}

const DATE: &str = "<system-reminder>\nAs you answer the user's questions, you can use the following context:\n# currentDate\nToday's date is 2026-04-01.\n";

async fn date_request(content: Value, system: &str, limit: u32, credential: &Credential) -> (Value, String) {
    let body = serde_json::json!({
        "model":"claude-sonnet-4-6", "max_tokens":limit, "system":system,
        "messages":[{"role":"user", "content":content}]
    });
    let sent = prepare_with(&body.to_string(), false, credential, false, "")
        .await
        .unwrap();
    (serde_json::from_str(&sent.body).unwrap(), sent.body)
}

fn assert_fingerprint(sent: &Value, suffix: &str) {
    let billing = sent["system"][0]["text"].as_str().unwrap();
    assert!(billing.contains(&format!("cc_version=2.1.280.{suffix};")));
}

#[tokio::test]
async fn current_date_ignores_relocated_system() {
    let system = DATE.trim_start_matches("<system-reminder>\n").replace("04-01", "03-31");
    let content = serde_json::json!([{"type":"text", "text":format!("{DATE}</system-reminder>Explain X")}]);
    let (sent, _) = date_request(content, &system, 64, &harness_credential()).await;
    let blocks = &sent["messages"][0]["content"];
    let relocated = format!("<system-reminder>\n{system}</system-reminder>");
    assert_eq!(blocks[1]["text"], relocated);
    assert_eq!(blocks[2]["text"], "Explain X");
    assert_fingerprint(&sent, "910");
}

#[tokio::test]
async fn current_date_keeps_unclosed_or_malformed_reminders() {
    for text in [
        DATE.to_owned(),
        format!("{DATE}Explain why `</system-reminder>` appears in the log."),
        format!("{DATE}Explain X\n</system-reminder>"),
        format!("{DATE}</system-reminder>Explain X").replace("04-01", "04-31"),
    ] {
        let (sent, _) = date_request(text.clone().into(), "", 64, &harness_credential()).await;
        assert_eq!(sent["messages"][0]["content"][1]["text"], text);
        assert_fingerprint(&sent, "e89");
    }
}

#[tokio::test]
async fn current_date_keeps_reminder_after_image() {
    let text = format!("{DATE}</system-reminder>Explain this image");
    let content = serde_json::json!([
        {"type":"image","source":{"type":"url","url":"https://example.invalid/image.png"}},
        {"type":"text","text":text}
    ]);
    let (sent, _) = date_request(content, "", 64, &harness_credential()).await;
    assert_eq!(sent["messages"][0]["content"][1]["type"], "image");
    assert_eq!(sent["messages"][0]["content"][2]["text"], text);
    assert_fingerprint(&sent, "d7b");
}

#[tokio::test]
async fn current_date_replaces_only_first_reminder_block() {
    let _pins = pin_today(Some("2026-04-03"));
    let april_1 = format!(
        "{DATE}\n      IMPORTANT: this context may or may not be relevant to your tasks. You should not respond to this context unless it is highly relevant to your task.\n</system-reminder>\n\n"
    );
    let april_2 = format!("{}Explain X", april_1.replace("04-01", "04-02"));
    let content = serde_json::json!([{"type":"text", "text":april_1}, {"type":"text", "text":april_2}]);
    let (sent, _) = date_request(content, "", 64, &harness_credential()).await;
    let blocks = sent["messages"][0]["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["text"], april_1.replace("04-01", "04-03"));
    assert_eq!(blocks[1]["text"], april_2);
    assert_eq!(
        blocks[1]["cache_control"],
        serde_json::json!({"type":"ephemeral","ttl":"1h"})
    );
    assert_fingerprint(&sent, "d7b");
}

#[tokio::test]
async fn current_date_without_cloaking_skips_unclosed_block_for_billing() {
    let content = serde_json::json!([{"type":"text","text":DATE}, {"type":"text","text":"Explain X"}]);
    let (sent, _) = date_request(content, "", 64, &uncloaked_cli_key()).await;
    assert_eq!(sent["messages"][0]["content"][0]["text"], DATE);
    assert_fingerprint(&sent, "910");
}

#[tokio::test]
async fn current_date_preserves_prompt_ids() {
    let shared = format!("{DATE}</system-reminder>Explain X");
    let block = serde_json::json!([{"type":"text", "text":shared}]);
    for (content, seed) in [(Value::from(shared.as_str()), shared.as_str()), (block, "")] {
        let (sent, _) = date_request(content, "", 64, &harness_credential()).await;
        assert_eq!(sent["messages"][0]["content"][1]["text"], "Explain X");
        assert_fingerprint(&sent, "910");
        let id = session::deterministic_prompt_id(&format!("cpa:prompt:{seed}"));
        assert_eq!(signals::billing_tags(&sent.to_string()).1, id);
    }
}

#[tokio::test]
async fn current_date_keeps_question_next_to_probe() {
    let content = serde_json::json!([
        {"type":"text", "text":format!("{DATE}</system-reminder>Explain X"), "cache_control":null},
        {"type":"text", "text":"probe"}
    ]);
    let (sent, _) = date_request(content, "", 1, &harness_credential()).await;
    let blocks = &sent["messages"][0]["content"];
    assert_eq!(blocks[1]["text"], "Explain X");
    assert_eq!(blocks[1]["cache_control"]["type"], "ephemeral");
    assert_eq!(blocks[2]["text"], "probe");
    assert_fingerprint(&sent, "910");
}
