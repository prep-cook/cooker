//! How a refresh result meets an edit made while it ran.

use chrono::TimeDelta;
use ck_provider::credential::MetadataPatch;
use serde_json::{Value, json};

use super::*;
use crate::runtime::par_refresh_harness::{Disk, claude_file};

type Case = (
    &'static str,
    &'static str,
    Value,
    Value,
    Value,
    &'static [&'static str],
    Value,
    &'static [&'static str],
);

fn with(base: &Value, key: &str, value: Value) -> Value {
    let mut out = base.clone();
    out[key] = value;
    out
}

fn kimi_cases() -> Vec<Case> {
    let kimi = json!({"type": "kimi", "note": "a", "expired": "t0", "gone": "a"});
    vec![
        (
            "an unchanged value keeps the edit, a changed token is applied",
            "kimi",
            kimi.clone(),
            with(&kimi, "note", json!("b")),
            json!({"type": "kimi", "note": "a", "access_token": "new"}),
            &[],
            json!({"access_token": "new"}),
            &[],
        ),
        (
            "both changed a normal field: the edit wins",
            "kimi",
            kimi.clone(),
            with(&kimi, "note", json!("b")),
            json!({"note": "x"}),
            &[],
            json!({}),
            &[],
        ),
        (
            "both changed a token payload: the refresh wins",
            "kimi",
            kimi.clone(),
            with(&kimi, "expired", json!("t2")),
            json!({"expired": "t1"}),
            &[],
            json!({"expired": "t1"}),
            &[],
        ),
        (
            "a removal of an edited key is dropped, of an untouched key kept",
            "kimi",
            kimi.clone(),
            with(&kimi, "expired", json!("t2")),
            json!({}),
            &["expired", "gone"],
            json!({}),
            &["gone"],
        ),
        (
            "JSON null is an edit of a missing key",
            "kimi",
            kimi.clone(),
            with(&kimi, "fresh", Value::Null),
            json!({"fresh": "x"}),
            &[],
            json!({}),
            &[],
        ),
    ]
}

fn codex_cases() -> Vec<Case> {
    let codex = json!({"type": "codex", "access_token": "a", "refresh_token": "r", "account_id": "acct", "email": "e@x", "plan_type": "plus"});
    let refresh = |plan: &str, email: &str| json!({"type": "codex", "access_token": "a2", "refresh_token": "r2", "account_id": "acct", "email": email, "plan_type": plan});
    let siwc = json!({"type": "codex", "access_token": "a", "refresh_token": "r", "account_id": "acct",
        "siwc": {"access_token": "s", "refresh_token": "sr", "client_id": "c", "expired": "t0", "note": "n"}});
    let refreshed =
        json!({"siwc": {"access_token": "s2", "refresh_token": "sr2", "client_id": "c", "expired": "t1", "note": "n"}});
    let inside = |key: &str, value: Value| {
        let mut out = siwc.clone();
        out["siwc"][key] = value;
        out
    };
    let team = with(&codex, "plan_type", json!("team"));
    vec![
        (
            "Codex: an unchanged plan and email keep the edit",
            "codex",
            codex.clone(),
            team.clone(),
            refresh("plus", "e@x"),
            &[],
            json!({"access_token": "a2", "refresh_token": "r2"}),
            &[],
        ),
        (
            "Codex: a changed plan and email are applied over the edit",
            "codex",
            codex.clone(),
            with(&team, "email", json!("u@x")),
            refresh("pro", "n@x"),
            &[],
            json!({"access_token": "a2", "refresh_token": "r2", "plan_type": "pro", "email": "n@x"}),
            &[],
        ),
        (
            "Codex SIWC: the refreshed fields land over an edit inside the partition",
            "codex",
            siwc.clone(),
            inside("note", json!("edited")),
            refreshed.clone(),
            &[],
            json!({"siwc": {"access_token": "s2", "refresh_token": "sr2", "client_id": "c", "expired": "t1", "note": "edited"}}),
            &[],
        ),
        (
            "Codex SIWC: another client drops the partition",
            "codex",
            siwc.clone(),
            inside("client_id", json!("other")),
            refreshed,
            &[],
            json!({}),
            &[],
        ),
        (
            "Codex SIWC: an edit already holding the result keeps it",
            "codex",
            siwc.clone(),
            inside("access_token", json!("s2")),
            json!({"siwc": {"access_token": "s2", "refresh_token": "sr", "client_id": "c", "expired": "t0", "note": "n"}}),
            &[],
            json!({}),
            &[],
        ),
        (
            "Codex: another account drops the whole partition",
            "codex",
            codex.clone(),
            with(&codex, "account_id", json!("other")),
            refresh("pro", "n@x"),
            &[],
            json!({}),
            &[],
        ),
    ]
}

#[test]
fn a_stale_refresh_merges_like_go() {
    let map = |v: Value| v.as_object().unwrap().clone();
    for (name, provider, base, user, set, remove, want_set, want_remove) in
        kimi_cases().into_iter().chain(codex_cases())
    {
        let patch = MetadataPatch {
            set: map(set),
            remove: remove.iter().map(|k| (*k).to_owned()).collect(),
        };
        let (out, _) = rebase_patch(provider, &map(base), &map(user), &patch);
        assert_eq!(Value::Object(out.set), want_set, "{name}");
        assert_eq!(out.remove, want_remove, "{name}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refresh_under_an_old_registration_is_refused_by_the_first_write() {
    let file = claude_file("sk-ant-oat-old-fake", "claude-ref-A", TimeDelta::hours(1));
    let f = Disk::new(&[("claude.json", &file)]).await;
    let (current, registered) = f.rt.store.get_registered("claude.json").unwrap();
    let mut note = MetadataPatch::default();
    note.set.insert("note".into(), "edited".into());
    f.rt.store.apply_patch("claude.json", current.revision, &note).unwrap();
    f.rt.store.reconcile(vec![]);
    f.save(
        "claude.json",
        &claude_file("sk-ant-oat-b-fake", "claude-ref-B", TimeDelta::hours(1)),
    );
    f.reload();
    let mut patch = MetadataPatch::default();
    patch.set.insert("access_token".into(), "p2".into());
    let fence = RefreshFence { registered };
    let committed = commit_refresh(&f.rt.store, "claude.json", &current, fence, &patch, true);
    assert!(matches!(committed, Err(PatchError::NotFound)));
    assert_eq!(f.current("claude.json").str("access_token"), Some("sk-ant-oat-b-fake"));
}
