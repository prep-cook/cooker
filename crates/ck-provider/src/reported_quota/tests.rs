use std::cell::RefCell;
use std::collections::VecDeque;

use serde_json::json;

use super::*;

fn replies<const N: usize>(steps: [(&str, Answer); N]) -> impl Fn(Request) -> std::future::Ready<Answer> {
    let steps = RefCell::new(VecDeque::from(steps));
    move |request: Request| {
        let (path, answer) = steps.borrow_mut().pop_front().expect("unexpected request");
        assert!(request.url.ends_with(path), "{} does not end with {path}", request.url);
        std::future::ready(answer)
    }
}

#[tokio::test]
async fn antigravity_uses_the_recorded_daily_gemini_bucket() {
    let fixture: Value = serde_json::from_str(include_str!("../../tests/fixtures/antigravity_quota.json")).unwrap();
    let reading = antigravity::read(|req: Request| {
        assert!(
            req.headers
                .contains(&("user-agent", crate::antigravity_version::user_agent()))
        );
        std::future::ready(if req.url.ends_with(":loadCodeAssist") {
            assert_eq!(req.body, Some(json!({"metadata":{"ideType":"ANTIGRAVITY"}})));
            let mut load = fixture["load"].clone();
            load["cloudaicompanionProject"] = json!("example");
            Ok(load)
        } else {
            assert!(req.url.starts_with("https://daily-cloudcode-pa.googleapis.com/"));
            assert_eq!(req.body, Some(json!({"project":"example"})));
            Ok(fixture["daily"].clone())
        })
    })
    .await
    .unwrap();
    assert_eq!(reading.plan.as_deref(), Some("g1-plus-tier"));
    assert_eq!(reading.groups[0].name.as_deref(), Some("Gemini Models"));
    let bucket = &reading.groups[0].buckets[0];
    assert_eq!(bucket.id, "gemini-weekly");
    assert_eq!(bucket.name.as_deref(), Some("Weekly Limit Remaining"));
    assert_eq!(bucket.window.as_deref(), Some("weekly"));
    assert_eq!(bucket.remaining_fraction, Some(0.9738624));
    assert_eq!(bucket.reset_time.as_deref(), Some("2027-01-06T09:10:24Z"));
}

#[tokio::test]
async fn antigravity_merges_missing_groups_and_keeps_daily_on_main_refusal() {
    let daily = json!({"groups":[{"display_name":"Claude and GPT models","buckets":[{"bucket_id":"claude-5h","window":"5h"}]}]});
    let main = json!({"groups":[
        {"displayName":"Claude and GPT models","buckets":[{"bucketId":"claude-5h","remainingFraction":0.9}]},
        {"displayName":"Gemini Models","buckets":[{"bucketId":"gemini-weekly","window":"7d","remainingFraction":0},{"bucketId":"claude-5h"}]}
    ]});
    for (daily, main, groups) in [
        (Ok(daily.clone()), Ok(main.clone()), 2),
        (Ok(daily), Err(Failure::ProviderStatus(500)), 1),
        (Err(Failure::ProviderStatus(503)), Ok(main), 2),
    ] {
        let daily_won = daily.is_ok();
        let read = antigravity::read(replies([
            (
                ":loadCodeAssist",
                Ok(json!({"cloudaicompanion_project":{"id":"example"},"current_tier":{"name":"Free"}})),
            ),
            (
                "daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary",
                daily,
            ),
            (
                "//cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary",
                main,
            ),
        ]))
        .await
        .unwrap();
        assert_eq!(read.groups.len(), groups);
        if groups == 2 {
            assert_eq!(read.groups[1].name.as_deref(), Some("Gemini Models"));
            assert_eq!(read.groups[1].buckets.len(), 2);
        }
        assert_eq!(read.plan.as_deref(), Some("Free"));
        let bucket = &read.groups[0].buckets[0];
        assert_eq!(bucket.remaining_fraction, (!daily_won).then_some(0.9));
        if daily_won {
            assert_eq!(bucket.window.as_deref(), Some("five_hour"));
        }
    }
}

#[tokio::test]
async fn antigravity_verification_ends_fallback_and_only_links_to_google() {
    let reader = Reader::Antigravity;
    for (link, safe) in [
        ("https://accounts.google.com/verify", true),
        ("https://accounts.google.com.invalid/verify", false),
        ("https://example.invalid/verify", false),
    ] {
        let body = json!({"error":{"details":[{"reason":"VALIDATION_REQUIRED","metadata":{"validationUrl":link}}]}});
        let want = Failure::VerificationRequired(safe.then(|| link.to_owned()));
        let error = antigravity::read(replies([
            (":loadCodeAssist", Ok(json!({"cloudaicompanionProject":"example"}))),
            (
                ":retrieveUserQuotaSummary",
                Err(reader.refusal(403, body.to_string().as_bytes())),
            ),
        ]))
        .await
        .err()
        .unwrap();
        assert_eq!(error, want);
    }
    assert_eq!(reader.refusal(403, b"refused"), Failure::TokenRefused);
}

#[tokio::test]
async fn xai_reads_recorded_credits_without_a_spend_limit() {
    let fixture: Value = serde_json::from_str(include_str!("../../tests/fixtures/xai_quota.json")).unwrap();
    let reading = xai::read(replies([
        ("/v1/billing?format=credits", Ok(fixture["credits"].clone())),
        ("/v1/billing", Ok(fixture["billing"].clone())),
        ("/v1/settings", Ok(fixture["settings"].clone())),
    ]))
    .await
    .unwrap();
    assert_eq!(reading.plan.as_deref(), Some("SuperGrok"));
    let buckets = &reading.groups[0].buckets;
    assert_eq!(buckets.len(), 1);
    assert_eq!(buckets[0].remaining_fraction, Some(0.97));
    assert_eq!(buckets[0].window.as_deref(), Some("weekly"));
    assert_eq!(buckets[0].reset_time.as_deref(), Some("2027-01-08T08:03:27.855+00:00"));
}

#[tokio::test]
async fn xai_falls_back_to_billing_and_user_and_keeps_the_first_refusal() {
    let reader = Reader::Xai;
    let no_bill = reader.refusal(403, b"billing is not allowed");
    assert_eq!(no_bill, Failure::ProviderStatus(403));
    let bad_token = reader.refusal(403, b"BAD-CREDENTIALS");
    assert_eq!(bad_token, Failure::TokenRefused);
    assert_eq!(reader.refusal(403, b"Access Token Could Not Be Validated"), bad_token);
    let reading = xai::read(replies([
        ("format=credits", Err(no_bill.clone())),
        (
            "/billing",
            Ok(json!({"config":{"monthlyLimit":{"val":550},"used":220,"billingPeriodEnd":"soon"}})),
        ),
        ("/settings", Err(no_bill.clone())),
        (
            "include=subscription",
            Ok(json!({"subscriptionTier":"SuperGrok Heavy"})),
        ),
    ]))
    .await
    .unwrap();
    assert_eq!(reading.plan.as_deref(), Some("Heavy"));
    let bucket = &reading.groups[0].buckets[0];
    assert_eq!(
        (bucket.spent, bucket.limit, bucket.currency),
        (Some(2.2), Some(5.5), Some("USD"))
    );
    assert_eq!(bucket.remaining_fraction, Some(0.6));
    assert_eq!(bucket.reset_time.as_deref(), Some("soon"));
    let result = xai::read(replies([
        ("format=credits", Err(bad_token.clone())),
        ("/billing", Err(no_bill)),
    ]))
    .await;
    assert_eq!(result.err(), Some(bad_token));
}

#[tokio::test]
async fn xai_deduplicates_monthly_windows_and_keeps_limits_without_a_plan() {
    for (spent, wanted) in [(Value::Null, "credits"), (json!({"val":0}), "spend")] {
        let read = xai::read(replies([
            (
                "format=credits",
                Ok(json!({"config":{"currentPeriod":{"type":"MONTHLY"}}})),
            ),
            ("/billing", Ok(json!({"config":{"monthlyLimit":300,"used":spent}}))),
            ("/settings", Ok(json!({}))),
            ("include=subscription", Err(Failure::ProviderStatus(500))),
        ]))
        .await
        .unwrap();
        assert!(read.plan.is_none());
        let buckets = &read.groups[0].buckets;
        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0].id, wanted);
        assert_eq!(buckets[0].remaining_fraction, (wanted == "spend").then_some(1.));
    }
}

#[tokio::test]
async fn kimi_reads_both_fixed_hosts_and_distinguishes_absent_and_zero() {
    for (ai, host, reader) in [(false, "com", Reader::Kimi), (true, "ai", Reader::KimiAi)] {
        let reading = kimi::read(ai, |req: Request| {
            assert_eq!(req.url, format!("https://api.kimi.{host}/coding/v1/usages"));
            assert_eq!(req.headers, [("content-type", "application/json".to_owned())]);
            assert!(req.body.is_none());
            std::future::ready(Ok(json!({"usages":{
                "five_hour":{"limit":"100","used":"100","reset_time":"soon"},
                "weekly":{"limit":50}, "unlimited":{"limit":0,"used":0}
            }})))
        })
        .await
        .unwrap();
        let buckets = &reading.groups[0].buckets;
        assert_eq!(buckets.len(), 2);
        assert_eq!(buckets[0].name.as_deref(), Some("five hour"));
        assert_eq!(buckets[0].window.as_deref(), Some("five_hour"));
        assert_eq!(buckets[0].remaining_fraction, Some(0.));
        assert_eq!(buckets[1].remaining_fraction, None);
        assert_eq!(reader.refusal(401, b"refused"), Failure::TokenRefused);
        assert_eq!(reader.refusal(429, b"refused"), Failure::ProviderStatus(429));
    }
}

#[tokio::test]
async fn quota_body_bound_rejects_the_first_excess_byte() {
    let result = |extra| {
        bounded(futures_util::stream::iter([
            Ok::<_, ()>(bytes::Bytes::from(vec![0; MAX_BODY])),
            Ok(bytes::Bytes::from(vec![0; extra])),
        ]))
    };
    assert_eq!(result(0).await.unwrap().len(), MAX_BODY);
    assert_eq!(result(1).await, Err(Failure::ProbeFailed));
}

#[tokio::test]
async fn quota_transport_refuses_redirects_and_redacts_verification_echoes() {
    use axum::http::StatusCode;
    use axum::routing::get;

    let router = axum::Router::new()
        .route(
            "/redirect",
            get(|| async { (StatusCode::TEMPORARY_REDIRECT, [("location", "/elsewhere")], "") }),
        )
        .route(
            "/verify/{link}",
            get(
                |axum::extract::Path(link): axum::extract::Path<String>, headers: http::HeaderMap| async move {
                    assert_eq!(headers["authorization"], "Bearer quota-test-token");
                    (
                        StatusCode::FORBIDDEN,
                        axum::Json(json!({"error":{"details":[{"metadata":{
                            "validation_url":format!("https://accounts.google.com/verify?challenge={link}")
                        }}]}})),
                    )
                },
            ),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let client = wreq::Client::builder().no_proxy().build().unwrap();
    for (path, expected) in [
        ("redirect", Failure::ProviderStatus(307)),
        (
            "verify/allowed",
            Failure::VerificationRequired(Some("https://accounts.google.com/verify?challenge=allowed".into())),
        ),
        ("verify/quota-test-token", Failure::VerificationRequired(None)),
        ("verify/person%40example.invalid", Failure::VerificationRequired(None)),
    ] {
        let req = Request {
            url: format!("{base}/{path}").leak(),
            headers: Vec::new(),
            body: None,
        };
        assert_eq!(
            Reader::Antigravity.ask(&client, "quota-test-token", req).await,
            Err(expected)
        );
    }
    server.abort();
}
