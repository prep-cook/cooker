use super::super::detail::Unreported;
use super::*;

/// Every field, each optional one present: the queued bytes, order included.
#[test]
fn a_full_record_queues_these_bytes() {
    let cache = ck_provider::exec::ClaudeCacheTelemetry::default();
    let record = record(cache.clone());
    let want = [
        r#"{"timestamp":"T","latency_ms":1,"ttft_ms":2,"source":"src","auth_index":"3","access_token_sha256":"sha","#,
        r#""client_ip":"ip","resolved_client_ip":"rip","x_forwarded_for":"xff","user_agent":"ua","#,
        r#""tokens":{"input_tokens":10,"output_tokens":11,"reasoning_tokens":12,"#,
        r#""cache_read_tokens":14,"cache_read_tokens_present":true,"cache_creation_tokens":15,"#,
        r#""cache_creation_5m_tokens":16,"cache_creation_1h_tokens":17,"cache_creation_30m_tokens":18,"#,
        r#""cache_creation_12h_tokens":19,"total_tokens":20},"dimensions":{"n":4,"d":1.50,"t":"x"},"#,
        r#""failed":true,"usage_observed":false,"generate":true,"stream":true,"#,
        r#""fail":{"status_code":500,"body":"boom"},"response_headers":{"A":["1","2"],"B":["3"]},"#,
        r#""accounting_version":2,"token_breakdown":{"schema_version":2,"quality":"inconsistent","total_tokens":21,"#,
        r#""input":{"total_tokens":22,"uncached_tokens":23,"cache_read_tokens":24,"cache_write_tokens":25},"#,
        r#""output":{"total_tokens":26,"non_reasoning_tokens":27,"reasoning_tokens":28},"unclassified_tokens":29},"#,
        r#""provider":"p","executor_type":"e","model":"m","endpoint":"POST /v1","auth_type":"oauth","#,
        r#""api_key":"key","is_native_key":true,"access_provider":"config-inline","request_id":"rq","#,
        r#""execution_id":"ex","session_id":"11111111-1111-1111-1111-111111111111","#,
        r#""parent_session_id":"22222222-2222-2222-2222-222222222222","node_kind":"fork","is_fork":true,"#,
        r#""is_compaction":true,"reasoning_effort":"high","service_tier":"flex","response_service_tier":"prio","#,
        r#""response_model":"rm","session_source":"lcp","prompt_prefix_hash":"ph","usage_scope":"job:1","#,
        r#""attempt":2,"public_route":" al ","target":"tg","selection":"sel","claude_cache":"#,
        &serde_json::to_string(&cache).unwrap(),
        r#","timings":{"upstream_started_ms":30,"upstream_connection_reused":true},"client_request_bytes":31}"#,
    ]
    .concat();
    assert_eq!(String::from_utf8(queued(&record, &client())).unwrap(), want);
}

fn client() -> Client {
    Client {
        client_ip: "ip".into(),
        resolved_client_ip: "rip".into(),
        x_forwarded_for: "xff".into(),
        user_agent: "ua".into(),
        session_id: "11111111-1111-1111-1111-111111111111".into(),
        parent_session_id: "22222222-2222-2222-2222-222222222222".into(),
        is_fork: true,
        node_kind: " fork ".into(),
        is_compaction: true,
        session_source: "lcp",
        request_id: " rq ".into(),
        endpoint: " POST /v1 ".into(),
        api_key: " key ".into(),
        access_provider: " config-inline ".into(),
    }
}

fn record(cache: ck_provider::exec::ClaudeCacheTelemetry) -> Record {
    Record {
        timestamp: "T".into(),
        latency_ms: 1,
        ttft_ms: 2,
        execution_id: " ex ".into(),
        provider: " p ".into(),
        executor_type: " e ".into(),
        model: " m ".into(),
        public_route: " al ".into(),
        source: "src".into(),
        auth_index: "3".into(),
        access_token_sha256: "sha".into(),
        auth_type: " oauth ".into(),
        reasoning_effort: " high ".into(),
        service_tier: " flex ".into(),
        generate: true,
        stream: true,
        failed: true,
        fail_status: 0,
        fail_body: " boom ".into(),
        detail: detail(),
        response_model: " rm ".into(),
        response_headers: vec![
            ("B".into(), vec!["3".into()]),
            ("A".into(), vec!["1".into(), "2".into()]),
        ],
        prompt_prefix_hash: "ph".into(),
        claude_cache: Some(cache),
        usage_scope: "job:1".into(),
        usage_observed: Some(false),
        timings: Timings {
            upstream_started_ms: Some(30),
            upstream_connection_reused: Some(true),
            client_request_bytes: Some(31),
            ..Timings::default()
        },
        attempt: 2,
        target: "tg".into(),
        selection: "sel",
    }
}

fn detail() -> Detail {
    Detail {
        input: 10,
        output: 11,
        reasoning: 12,
        cache_read: 14,
        cache_creation: 15,
        cache_creation_5m: Some(16),
        cache_creation_1h: Some(17),
        cache_creation_30m: Some(18),
        cache_creation_12h: Some(19),
        total: 20,
        breakdown: Breakdown {
            quality: Quality::Inconsistent,
            total: 21,
            input: [22, 23, 24, 25],
            output: [26, 27, 28],
            unclassified: 29,
        },
        response_service_tier: " prio ".into(),
        unreported: Unreported::default(),
        dimensions: vec![
            ("n", Dimension::Count(4)),
            ("d", Dimension::Decimal("1.50".into())),
            ("t", Dimension::Text("x".into())),
        ],
    }
}

/// An empty record: the fallbacks, and every optional member left out.
#[test]
fn an_empty_record_queues_the_fallbacks() {
    let record = Record {
        execution_id: "ex".into(),
        ..Record::default()
    };
    let got = String::from_utf8(queued(&record, &Client::default())).unwrap();
    let head = concat!(
        r#"{"timestamp":"","latency_ms":0,"ttft_ms":0,"source":"","auth_index":"","client_ip":"","#,
        r#""resolved_client_ip":"","x_forwarded_for":"","user_agent":"","tokens":{"#,
    );
    assert!(got.starts_with(head), "{got}");
    let tail = concat!(
        r#""provider":"unknown","executor_type":"unknown","model":"unknown","endpoint":"","#,
        r#""auth_type":"unknown","api_key":"","is_native_key":false,"request_id":"","execution_id":"ex","#,
        r#""reasoning_effort":"","service_tier":"default","attempt":0,"public_route":"unknown","target":"","selection":""}"#,
    );
    assert!(got.ends_with(tail), "{got}");
    assert!(got.contains(r#""failed":false,"generate":false,"stream":false,"fail":{"status_code":200,"body":""},"accounting_version":2,"#), "{got}");
}

#[test]
fn a_record_without_a_public_route_uses_its_model() {
    let record = Record {
        model: " own-model ".into(),
        ..Record::default()
    };
    let got: serde_json::Value = serde_json::from_slice(&queued(&record, &Client::default())).unwrap();
    assert_eq!(got["model"], "own-model");
    assert_eq!(got["public_route"], got["model"]);
}
