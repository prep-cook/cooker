//! What a period and a changed limit do to a count.

use super::super::*;

/// Ten tokens used of ten on `first`; then the count after the calendar turned to `then`.
async fn count_on(reset: Reset, first: &str, then: &str) -> u64 {
    let calendar = Calendar::at(first);
    let (quota, _writer) = started_with(&Arc::default(), 1, calendar.clone()).await;
    quota.configure([("demo".to_owned(), limit(10, reset))]);
    settle(&quota, total(10));
    calendar.turn(then);
    let admitted = quota.admit("demo").is_ok();
    let used = used(&quota);
    assert_eq!(admitted, used < 10, "{reset:?} {first} {then}");
    used
}

#[tokio::test]
async fn a_count_starts_anew_with_its_period_and_never_when_the_clock_goes_back() {
    for (reset, first, then, count) in [
        (Reset::Never, "2026-12-26", "2036-12-26", 10),
        (Reset::Day, "2026-12-26", "2026-12-26", 10),
        (Reset::Day, "2026-12-26", "2026-12-27", 0),
        (Reset::Day, "2026-12-26", "2026-12-25", 10),
        (Reset::Week, "2026-12-21", "2026-12-27", 10),
        (Reset::Week, "2026-12-27", "2026-12-28", 0),
        (Reset::Week, "2026-12-28", "2026-12-27", 10),
        (Reset::Month, "2026-12-01", "2026-12-31", 10),
        (Reset::Month, "2026-12-31", "2027-01-01", 0),
        (Reset::Month, "2027-01-01", "2026-12-31", 10),
    ] {
        assert_eq!(count_on(reset, first, then).await, count, "{reset:?} {first} {then}");
    }
}

/// Back and forth over the border gives no tokens: the later period keeps its count.
#[tokio::test]
async fn a_request_charges_the_period_in_which_it_settles() {
    let calendar = Calendar::at("2026-12-26");
    let (quota, _writer) = started_with(&Arc::default(), 1, calendar.clone()).await;
    quota.configure([("demo".to_owned(), limit(10, Reset::Day))]);
    settle(&quota, total(4));
    let mut over_midnight = admit(&quota).scope();
    over_midnight.observe(total(3));
    calendar.turn("2026-12-27");
    assert_eq!(quota.settle(over_midnight).used, 3);
    calendar.turn("2026-12-26");
    assert_eq!(settle(&quota, total(1)), 4);
    calendar.turn("2026-12-27");
    assert_eq!(used(&quota), 4);
}

#[tokio::test]
async fn a_standing_names_the_instant_the_count_starts_anew() {
    let (quota, _writer) = started_with(&Arc::default(), 1, Calendar::at("2026-12-26")).await;
    assert_eq!(quota.standing("demo").unwrap().resets_at, None);
    for (reset, day) in [
        (Reset::Day, "2026-12-27"),
        (Reset::Week, "2026-12-28"),
        (Reset::Month, "2027-01-01"),
    ] {
        quota.configure([("demo".to_owned(), limit(1, reset))]);
        let at = quota.standing("demo").unwrap().resets_at.unwrap();
        let local = at.with_timezone(&chrono::Local);
        assert_eq!(local.date_naive(), day.parse().unwrap(), "{reset:?}");
    }
}

#[tokio::test]
async fn a_changed_amount_keeps_the_count_and_a_changed_period_starts_it_anew() {
    let store = MemoryStore::with(&[]);
    let (quota, _writer) = started(&store, 10).await;
    let set = |tokens, reset| quota.configure([("demo".to_owned(), limit(tokens, reset))]);
    settle(&quota, total(10));
    set(11, Reset::Never);
    assert_eq!(used(&quota), 10);
    admit(&quota);
    set(5, Reset::Never);
    assert_eq!(
        quota.admit("demo").unwrap_err(),
        Refusal::Exhausted(ck_quota::Unit::Tokens)
    );
    eventually("the count saved", || store.saved_use("demo") == Some(10)).await;
    set(5, Reset::Month);
    assert_eq!(used(&quota), 0);
    eventually("the old count gone", || store.saved_use("demo").is_none()).await;
    settle(&quota, total(2));
    eventually("the new count saved", || store.saved_use("demo") == Some(2)).await;
    // Off and on again, or gone and back: the count starts at zero.
    let mut running = admit(&quota).scope();
    running.observe(total(3));
    quota.configure([]);
    assert!(quota.admit("demo").unwrap().is_none());
    quota.settle(running);
    set(5, Reset::Month);
    assert_eq!(used(&quota), 0);
    eventually("the removed count gone", || {
        quota.revisions().saved == quota.revisions().live
    })
    .await;
    assert_eq!(store.saved_use("demo"), None);
}

#[tokio::test]
async fn a_request_admitted_before_its_key_was_removed_charges_no_later_count() {
    let (quota, _writer) = started(&Arc::default(), 10).await;
    let set = |tokens| quota.configure([("demo".to_owned(), limit(tokens, Reset::Never))]);
    let admission = admit(&quota);
    let mut running = admission.scope();
    running.observe(total(7));
    quota.configure([]);
    set(10);
    let settled = quota.settle(running);
    assert_eq!((settled.charge, settled.used), (Charge::Reported(0), 0));
    // A fallback attempt of that request still belongs to the removed key.
    let mut fallback = admission.scope();
    fallback.observe(total(3));
    quota.settle(fallback);
    assert_eq!((used(&quota), quota.revisions().live), (0, 0));
    // A key that stays keeps its count's identity through another amount.
    let mut kept = admit(&quota).scope();
    kept.observe(total(2));
    set(20);
    assert_eq!(quota.settle(kept).used, 2);
    // Removed and not limited again.
    let mut unlimited = admit(&quota).scope();
    unlimited.observe(total(7));
    quota.configure([]);
    assert_eq!(quota.settle(unlimited).charge, Charge::Reported(0));
}

#[tokio::test]
async fn usd_limits_keep_nanos_across_restart_and_drop_them_on_a_switch() {
    use ck_quota::Unit;
    let store = MemoryStore::with(&[]);
    let calendar = Calendar::at("2026-12-26");
    let usd = |amount| {
        [(
            "demo".into(),
            Limit {
                unit: Unit::NanoUsd,
                amount,
                reset: Reset::Day,
            },
        )]
    };
    let (quota, writer) = started_with(&store, 100, calendar.clone()).await;
    let mut old = admit(&quota).scope();
    old.observe(total(7));
    old.cost_nano_usd = 777;
    quota.configure(usd(1000));
    quota.settle(old);
    assert_eq!(used(&quota), 0);
    let mut scope = admit(&quota).scope();
    scope.observe(total(7));
    scope.cost_nano_usd = 1001;
    assert_eq!(quota.settle(scope).used, 1001);
    writer.shutdown().await.unwrap();
    let (quota, writer) = ck_quota::start(store.clone(), calendar.clone()).await.unwrap();
    quota.configure(usd(1000));
    assert_eq!(quota.admit("demo").unwrap_err(), Refusal::Exhausted(Unit::NanoUsd));
    quota.configure(usd(2000));
    admit(&quota);
    assert_eq!(used(&quota), 1001);
    calendar.turn("2026-12-27");
    assert_eq!(used(&quota), 0);
    let mut scope = admit(&quota).scope();
    scope.observe(total(9));
    scope.cost_nano_usd = 100;
    quota.settle(scope);
    quota.configure([("demo".into(), limit(10, Reset::Day))]);
    assert_eq!(used(&quota), 0);
    writer.shutdown().await.unwrap();
}

#[tokio::test]
async fn changing_the_period_keeps_in_flight_charges() {
    let (quota, _writer) = started(&Arc::default(), 10).await;
    settle(&quota, total(2));
    let mut running = admit(&quota).scope();
    quota.configure([("demo".into(), limit(10, Reset::Month))]);
    running.observe(total(3));
    quota.settle(running);
    assert_eq!(used(&quota), 3);
}
