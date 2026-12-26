use super::*;

#[test]
fn model_router_excluded_system_one_does_not_mask_metered_chat() {
    let jev = Mock::start(vec![Reply::Json(
        200,
        json!({"answers":{"difficulty":{"score":4}}}).to_string(),
    )]);
    let judge = Mock::start(vec![completion("grade", "4", 3, 1)]);
    let answer = Mock::start(vec![completion("serving", "ok", 7, 3)]);
    let judges = format!(
        "    - name: native\n      base-url: {}\n      models: [{{name: jev-wire, alias: grade}}]\n      keys: [{{api-key: {UPSTREAM_KEY}}}]\n    - name: chat\n      base-url: {}\n      models: [{{name: chat-wire, alias: grade}}]\n      keys: [{{api-key: {UPSTREAM_KEY}}}]\n",
        jev.base_url(),
        judge.base_url()
    );
    let mut service = setup_with_judge(
        &answer,
        "routing: {providers: {order: [native, chat], exclude: [native]}}\n",
        "grade",
        &judges,
    );
    service.limit(CLIENT_KEY, 100);
    import_and_restart(&mut service);
    let start = service.revision();
    let reply = chat(&service, CLIENT_KEY, "smart");

    assert_eq!(reply.status, 200);
    assert_eq!(
        (jev.seen().len(), sent(&judge), sent(&answer)),
        (0, vec!["chat-wire".into()], vec!["up-top".into()]),
    );
    assert_eq!(header(&reply.head, "x-ck-routed-model").as_deref(), Some("top"));
    let body = json_body(&reply);
    assert_eq!(body["choices"][0]["message"]["content"], "ok");
    assert_eq!(
        body["usage"],
        json!({"prompt_tokens":7,"completion_tokens":3,"total_tokens":10})
    );
    service.wait_remaining(86);
    let logs = service.wait_lines("demo", 2);
    assert_eq!(logs.len(), 2);
    assert_eq!(charge(&logs[0]), ("chat/chat-wire".into(), 4, start + 1));
    assert_eq!(charge(&logs[1]), ("probe-upstream/up-top".into(), 10, start + 2));
    assert_eq!(service.revision(), start + 2);
}

// A non-compat Claude API-key judge whose requested registration `grade` resolves exactly
// to the native `jev-wire`, colliding with the unrelated public alias `jev-wire` (itself
// mapped to `ordinary-wire`). The judge must use one unmetered System One exchange: exactly
// one native POST, no metered Chat judge POST, and the only debit is the answer's 10.
#[test]
fn model_router_non_compat_collision_uses_unmetered_system_one() {
    let jev = Mock::start(vec![Reply::Json(
        200,
        json!({"answers":{"difficulty":{"score":4}}}).to_string(),
    )]);
    let answer = Mock::start(vec![completion("serving", "ok", 7, 3)]);
    let judges = format!(
        "  claude:\n    - base-url: http://127.0.0.1:{}\n      models: [{{name: jev-wire, alias: grade}}, {{name: ordinary-wire, alias: jev-wire}}]\n      keys: [{{api-key: {UPSTREAM_KEY}}}]\n",
        jev.port
    );
    // `default-max-tokens` is what a real operator needs for any custom Claude wire name:
    // without it the executor refuses every max_tokens-less body locally, judge or not.
    let catalog = "model-catalog:\n  - {match: '**', overrides: {default-max-tokens: 1024}}\n";
    let mut service = setup_with_judge(&answer, catalog, "grade", &judges);
    service.limit(CLIENT_KEY, 100);
    import_and_restart(&mut service);
    let start = service.revision();
    let reply = chat(&service, CLIENT_KEY, "smart");

    assert_eq!(reply.status, 200, "{}", reply.body);
    let seen = jev.seen();
    assert_eq!(
        seen.len(),
        1,
        "native judge traffic: {:?}",
        seen.iter().map(|s| s.path.as_str()).collect::<Vec<_>>()
    );
    assert_eq!(seen[0].path, "/systemone");
    let wire: serde_json::Value = serde_json::from_str(&seen[0].body).unwrap();
    assert_eq!(wire["model"], "jev-wire");
    assert_eq!(sent(&answer), vec!["up-top".to_owned()]);
    assert_eq!(header(&reply.head, "x-ck-routed-model").as_deref(), Some("top"));
    let body = json_body(&reply);
    assert_eq!(
        body["usage"],
        json!({"prompt_tokens":7,"completion_tokens":3,"total_tokens":10})
    );
    service.wait_remaining(90);
    let logs = service.wait_lines("demo", 1);
    assert_eq!(logs.len(), 1, "an unmetered native judge left a debit: {logs:?}");
    assert_eq!(charge(&logs[0]), ("probe-upstream/up-top".into(), 10, start + 1));
    assert_eq!(service.revision(), start + 1);
}

// The exact credential prefix is `jev`; the requested `JEV/grade` does not strip it, stays
// unmatched and resolves to no registered wire. Neither judge protocol may send the
// invented name: zero judge POSTs, no judge charge, and the unrated answer still serves.
#[test]
fn model_router_non_compat_mixed_case_prefix_has_no_judge_send_or_charge() {
    let jev = Mock::start(vec![]);
    let answer = Mock::start(vec![completion("serving", "ok", 7, 3)]);
    let judges = format!(
        "  claude:\n    - base-url: http://127.0.0.1:{}\n      prefix: jev\n      models: [{{name: ordinary-wire, alias: grade}}]\n      keys: [{{api-key: {UPSTREAM_KEY}}}]\n",
        jev.port
    );
    let catalog = "model-catalog:\n  - {match: '**', overrides: {default-max-tokens: 1024}}\n";
    let mut service = setup_with_judge(&answer, catalog, "JEV/grade", &judges);
    service.limit(CLIENT_KEY, 100);
    import_and_restart(&mut service);
    let start = service.revision();
    let reply = chat(&service, CLIENT_KEY, "smart");

    assert_eq!(reply.status, 200, "{}", reply.body);
    assert!(
        jev.seen().is_empty(),
        "unmatched judge sent {:?}",
        jev.seen().iter().map(|s| s.path.as_str()).collect::<Vec<_>>()
    );
    assert_eq!(sent(&answer), vec!["up-cheap".to_owned()]);
    service.wait_remaining(90);
    let logs = service.wait_lines("demo", 1);
    assert_eq!(logs.len(), 1, "an unsent judge left a debit: {logs:?}");
    assert_eq!(charge(&logs[0]), ("probe-upstream/up-cheap".into(), 10, start + 1));
    assert_eq!(service.revision(), start + 1);
}
