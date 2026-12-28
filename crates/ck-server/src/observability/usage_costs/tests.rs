use std::path::Path;

use serde_json::json;

use super::*;
use crate::testing::{config_store, existing_config_store};

/// One request.
fn counts(input: u64, cost_nano_usd: u64, unpriced_tokens: u64) -> Counts {
    Counts {
        requests: 1,
        input_tokens: input,
        cached_input_tokens: 2,
        cache_write_tokens: 1,
        output_tokens: 5,
        cost_nano_usd,
        unpriced_tokens,
    }
}

/// The day `days` before today, as only the last ninety are kept.
fn ago(days: u64) -> NaiveDate {
    chrono::Local::now().date_naive() - Days::new(days)
}

fn all() -> RangeInclusive<NaiveDate> {
    NaiveDate::MIN..=NaiveDate::MAX
}

fn costs(path: &Path) -> Arc<Costs> {
    Costs::load(Arc::new(config_store(path).unwrap())).unwrap()
}

fn sum(rows: &BTreeMap<String, Counts>) -> Counts {
    let mut sum = Counts::default();
    rows.values().for_each(|row| sum.add(row));
    sum
}

/// An account of a provider that serves the models of several makers.
fn account() -> Credential {
    let metadata = json!({"type": "devin"}).as_object().unwrap().clone();
    let dir = Path::new("/auths");
    ck_provider::credentials::from_document(dir, &dir.join("a.json"), metadata)
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn every_grouping_adds_up_to_the_same_total() {
    let dir = tempfile::tempdir().unwrap();
    let costs = costs(&dir.path().join("cooker.db"));
    let (first, second) = (ago(2), ago(1));
    let dates = [first, second].map(|day| day.to_string());
    for (day, model, key, provider, counts) in [
        (first, "m-1", "key-1", "codex", counts(10, 100, 0)),
        (first, "m-1", "key-2", "claude", counts(20, 200, 0)),
        (second, "m-2", "", "claude", counts(30, 0, 35)),
        (second, "m-1", "key-1", "codex", counts(40, 400, 0)),
        (second, "m-1", "key-1", "codex", counts(50, 500, 0)),
    ] {
        costs.count(day, model, key, provider, &counts);
    }
    let total = Counts {
        requests: 5,
        input_tokens: 150,
        cached_input_tokens: 10,
        cache_write_tokens: 5,
        output_tokens: 25,
        cost_nano_usd: 1_200,
        unpriced_tokens: 35,
    };
    for (group, inputs) in [
        (Group::Day, vec![(dates[0].as_str(), 30), (dates[1].as_str(), 120)]),
        (Group::ClientKey, vec![("", 30), ("key-1", 100), ("key-2", 20)]),
        (Group::Provider, vec![("claude", 50), ("codex", 100)]),
        (Group::Model, vec![("m-1", 120), ("m-2", 30)]),
    ] {
        let rows = costs.report(all(), group);
        let got: Vec<_> = rows
            .iter()
            .map(|(value, row)| (value.as_str(), row.input_tokens))
            .collect();
        assert_eq!(got, inputs, "{group:?}");
        assert_eq!(sum(&rows), total, "{group:?}");
    }
    let one = costs.report(first..=first, Group::Model);
    assert_eq!(one.len(), 1);
    assert_eq!(one["m-1"].input_tokens, 30);
}

#[tokio::test]
async fn a_restart_keeps_the_days_and_goes_on_counting() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cooker.db");
    let before = costs(&path);
    let (first, second) = (ago(2), ago(1));
    before.count(first, "m", "key-1", "codex", &counts(10, 100, 0));
    before.count(second, "m", "key-1", "codex", &counts(20, 200, 0));
    before.finish().await.unwrap();
    let saved = before.report(all(), Group::Day);
    drop(before);

    let store = Arc::new(existing_config_store(&path).unwrap());
    let after = Costs::load(store).unwrap();
    assert_eq!(after.report(all(), Group::Day), saved);
    after.count(second, "m", "key-1", "codex", &counts(5, 50, 0));
    let rows = after.report(all(), Group::Day);
    let (first, second) = (rows[&first.to_string()], rows[&second.to_string()]);
    assert_eq!(first.input_tokens, 10);
    assert_eq!((second.requests, second.input_tokens), (2, 25));
}

#[tokio::test(start_paused = true)]
async fn a_save_follows_the_counts_of_a_minute() {
    let dir = tempfile::tempdir().unwrap();
    let costs = costs(&dir.path().join("cooker.db"));
    let today = ago(0);
    let saved = || -> Option<Day> {
        let days = costs.store.usage_days();
        days.get(&today.to_string())
            .map(|record| serde_json::from_str(record).unwrap())
    };
    for minute in 1..=2 {
        for _ in 0..3 {
            costs.count(today, "m", "key-1", "codex", &counts(1, 0, 0));
        }
        let shown = costs.report(all(), Group::Model)["m"].requests;
        assert_eq!(
            shown,
            minute * 3,
            "a report does not wait for the save, nor take it away"
        );
        let before = saved().map_or(0, |day| day["m"]["key-1"]["codex"].requests);
        assert_eq!(before, (minute - 1) * 3, "nothing is saved while requests are counted");
        // The paused clock stands still while the save runs on its thread.
        tokio::time::sleep(SAVE_AFTER + Duration::from_secs(1)).await;
        assert_eq!(saved().unwrap()["m"]["key-1"]["codex"].requests, minute * 3);
        assert!(!lock(&costs.counted).saving, "no task waits while nothing is counted");
    }
}

#[tokio::test]
async fn days_older_than_ninety_are_neither_kept_nor_shown() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(config_store(&dir.path().join("cooker.db")).unwrap());
    let (old, kept, today) = (ago(91), ago(89), ago(0));
    let record = |day: NaiveDate| (day.to_string(), Arc::<str>::from(r#"{"m":{"":{}}}"#));
    let saved = [record(old), record(kept)].into();
    store.save_usage_days(saved, &old.to_string()).unwrap();

    let costs = Costs::load(store).unwrap();
    let loaded: Vec<_> = lock(&costs.kept).days.keys().copied().collect();
    assert_eq!(loaded, [kept]);
    for day in [old, kept, today] {
        costs.count(day, "m", "", "codex", &counts(1, 0, 0));
    }
    let shown: Vec<_> = costs.report(all(), Group::Day).into_keys().collect();
    assert_eq!(shown, [kept.to_string(), today.to_string()]);
    costs.finish().await.unwrap();
    let saved: Vec<_> = costs.store.usage_days().into_keys().collect();
    assert_eq!(saved, shown);
}

/// A save and a report hold the lock of the kept days while they add up and copy.
#[tokio::test]
async fn a_request_is_counted_while_the_days_are_read() {
    let dir = tempfile::tempdir().unwrap();
    let costs = costs(&dir.path().join("cooker.db"));
    let reading = costs.kept();
    // Waits forever if it takes that lock.
    costs.count(ago(0), "m", "", "codex", &counts(1, 0, 0));
    assert!(reading.days.is_empty());
    drop(reading);
    assert_eq!(costs.report(all(), Group::Model)["m"].requests, 1);
}

#[tokio::test]
async fn models_past_five_hundred_in_a_day_are_counted_together() {
    let dir = tempfile::tempdir().unwrap();
    let costs = costs(&dir.path().join("cooker.db"));
    let today = ago(1);
    for n in 0..MAX_MODELS + 2 {
        costs.count(today, &format!("m-{n}"), "", "codex", &counts(1, 0, 0));
    }
    // A model that has its own entry keeps it.
    costs.count(today, "m-0", "", "codex", &counts(1, 0, 0));
    let rows = costs.report(all(), Group::Model);
    assert_eq!(rows.len(), MAX_MODELS + 1);
    assert_eq!((rows["m-0"].requests, rows[OTHER].requests), (2, 2));
    // The bound holds for what is counted after the report, too.
    for model in ["m-0", "m-501"] {
        costs.count(today, model, "", "codex", &counts(1, 0, 0));
    }
    let rows = costs.report(all(), Group::Model);
    assert_eq!(rows.len(), MAX_MODELS + 1);
    assert_eq!((rows["m-0"].requests, rows[OTHER].requests), (3, 3));
    costs.count(ago(0), "m-501", "", "codex", &counts(1, 0, 0));
    assert_eq!(
        costs.report(all(), Group::Model)["m-501"].requests,
        1,
        "each day has its own bound"
    );
}

#[tokio::test]
async fn an_attempt_counts_once_with_the_tokens_of_its_tools() {
    let dir = tempfile::tempdir().unwrap();
    let costs = costs(&dir.path().join("cooker.db"));
    let own = CanonicalUsage {
        input_tokens: Some(10),
        cache_read_tokens: Some(4),
        cache_write_tokens: Some(3),
        output_tokens: Some(5),
        reasoning_tokens: Some(2),
        ..CanonicalUsage::default()
    };
    let tool = CanonicalUsage {
        input_tokens: Some(100),
        output_tokens: Some(200),
        ..CanonicalUsage::default()
    };
    let total = CanonicalUsage {
        total_tokens: Some(7),
        ..CanonicalUsage::default()
    };
    let more_in_total = CanonicalUsage {
        input_tokens: Some(5),
        ..total.clone()
    };
    let nothing = CanonicalUsage {
        final_snapshot: true,
        ..Default::default()
    };
    let (account, scope) = (account(), Some("tool:no-such-image-model"));
    let model = "no-such-model";
    let reports = [(None, &own), (scope, &tool)];
    costs.attempt(
        &Config::default(),
        &account,
        model,
        Some("key-1"),
        "asked(high)",
        &reports,
    );
    for report in [&total, &more_in_total, &nothing] {
        costs.attempt(&Config::default(), &account, model, None, "asked", &[(None, report)]);
    }
    costs.attempt(&Config::default(), &account, model, None, "asked", &[]);
    let keys = costs.report(all(), Group::ClientKey);
    let expected = Counts {
        requests: 1,
        input_tokens: 110,
        cached_input_tokens: 4,
        cache_write_tokens: 3,
        output_tokens: 205,
        cost_nano_usd: 0,
        unpriced_tokens: 315,
    };
    assert_eq!(keys["key-1"], expected, "reasoning is part of the output");
    let expected = Counts {
        requests: 2,
        input_tokens: 5,
        output_tokens: 7 + 2,
        unpriced_tokens: 7 + 7,
        ..Counts::default()
    };
    assert_eq!(
        keys[""], expected,
        "what only the total counts is output; no report is no request"
    );
    let models: Vec<_> = costs.report(all(), Group::Model).into_keys().collect();
    assert_eq!(models, ["asked"], "the thinking suffix is no model");
}

#[tokio::test]
async fn a_zero_count_is_a_report() {
    let dir = tempfile::tempdir().unwrap();
    let costs = costs(&dir.path().join("cooker.db"));
    let zero = CanonicalUsage {
        total_tokens: Some(0),
        ..Default::default()
    };
    costs.attempt(&Config::default(), &account(), "m", None, "m", &[(None, &zero)]);
    assert_eq!(costs.report(all(), Group::Model)["m"].requests, 1);
}

#[tokio::test]
async fn a_tool_and_the_main_model_each_have_their_own_price() {
    let dir = tempfile::tempdir().unwrap();
    let mut costs = costs(&dir.path().join("cooker.db"));
    Arc::get_mut(&mut costs).unwrap().price = Some(|_, model, tokens| match model {
        "main" => Some(tokens.input + 10 * tokens.output),
        "painter" => Some(100 * tokens.input + 1_000 * tokens.output),
        _ => None,
    });
    let report = |input, output| CanonicalUsage {
        input_tokens: Some(input),
        output_tokens: Some(output),
        ..CanonicalUsage::default()
    };
    let (own, tool, unknown) = (report(1, 2), report(3, 4), report(5, 6));
    let reports = [
        (None, &own),
        (Some("tool:painter"), &tool),
        (Some("tool:unknown"), &unknown),
    ];
    costs.attempt(&Config::default(), &account(), "main(high)", None, "asked", &reports);
    let expected = Counts {
        requests: 1,
        input_tokens: 9,
        output_tokens: 12,
        cost_nano_usd: (1 + 20) + (300 + 4_000),
        unpriced_tokens: 11,
        ..Counts::default()
    };
    assert_eq!(costs.report(all(), Group::Model)["asked"], expected);
}

#[test]
fn a_tool_is_priced_as_its_own_model() {
    assert_eq!(priced_model(Some("tool:image-model"), "main"), "image-model");
    assert_eq!(priced_model(None, "main(high)"), "main");
    assert_eq!(priced_model(Some("job:1"), "video-model"), "video-model");
}
