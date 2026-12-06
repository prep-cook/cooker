//! The selected Count error, not the last executor result, owns the observation.
use super::*;

const ERROR: &str = r#"{"error":{"message":"count fixture endpoint unavailable"}}"#;
const BODY: &str = r#"{"model":"kimi-k2.8","messages":[{"role":"user","content":"hi"}]}"#;

enum Later {
    GeminiUnavailable,
    Kimi(&'static str),
}

fn service(first: &Mock, second: &Mock, later: &Later) -> Service {
    let google = match later {
        Later::GeminiUnavailable => format!(
            "api-keys:\n  gemini:\n    - name: mock-google\n      base-url: {}\n      keys: [{{api-key: AIza-private-count-fixture}}]\n      models: [{{name: gemini-2.5-flash, alias: kimi-k2.8, force-mapping: true}}]\n",
            second.base_url().trim_end_matches("/v1")
        ),
        Later::Kimi(_) => String::new(),
    };
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port, data| {
        format!(
            "server:\n  host: 127.0.0.1\n  port: {port}\nmanagement: {{secret-key: dummy-management-fixture}}\nobservability: {{logs: {{request-log: true}}}}\naccess:\n  control-keys:\n    - ref: demo\n      key: {CLIENT_KEY}\nquota:\n  directory: {}\n{google}",
            data.display()
        )
    });
    service.quota_init(100);
    let (store, _) = cooker::load_config(
        &service.root.join("cooker.db"),
        &service.config,
        cooker::FirstImport::Required,
    )
    .unwrap();
    let db = ck_server::store::credential_store::CredentialDb::initialize(store).unwrap();
    let save = |file: &str, mock: &Mock, priority: u8, action: &str| {
        let credential = json!({
            "type":"kimi", "access_token": format!("count-fixture-{file}"), "refresh_token": "count-fixture-refresh", "device_id":file,
            "base_url": format!("{}/coding",mock.base_url().trim_end_matches("/v1")), "priority":priority,
            "request_scoped_errors":[{"status":404,"match":["endpoint unavailable"],"action":action}]
        });
        db.save(&db.auth_dir().join(file), &serde_json::to_vec(&credential).unwrap())
            .unwrap();
    };
    // File order and selection priority intentionally differ. The second Kimi send is target slot one.
    save("b-first.json", first, 10, "continue");
    if let Later::Kimi(action) = later {
        save("a-second.json", second, 0, action);
    }
    drop(db);
    service.start();
    service
}

fn selected(later: Later, expected: Option<(u64, u64)>) {
    let first = Mock::start(vec![Reply::Json(404, ERROR.into())]);
    let status = match later {
        Later::GeminiUnavailable => 503,
        Later::Kimi(_) => 404,
    };
    let second = Mock::start(vec![Reply::Json(status, ERROR.into())]);
    let service = service(&first, &second, &later);
    let quota = || std::fs::read(service.data.join("quota.json")).unwrap();
    let before = quota();
    let response = http::post_to(
        service.port,
        "/v1/messages/count_tokens",
        None,
        &[("x-api-key", CLIENT_KEY)],
        BODY,
    );
    assert_eq!(response.status, 404);
    let id = http::header(&response.head, "request-id").expect("generated correlation");
    let body: serde_json::Value = serde_json::from_str(&response.body).unwrap();
    assert!(body["request_id"] == id && body["error"]["type"] == "not_found_error");
    let (a, b) = (first.seen(), second.seen());
    assert_eq!((a.len(), b.len()), (1, 1));
    assert!(a[0].path.contains("/count_tokens"));
    assert!(if status == 503 {
        b[0].path.contains(":countTokens")
    } else {
        a[0].path == b[0].path && a[0].body == b[0].body
    });
    assert_eq!(service.remaining(), 100);
    assert!(before == quota());
    // Stopping revokes the observation epoch, including in-flight publications. Read while it is live.
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let read = loop {
        let read = management_http::request(
            service.port,
            "GET",
            &format!("/v0/management/request-log-by-id/{id}"),
            &format!("127.0.0.1:{}", service.port),
            &[("Authorization", "Bearer dummy-management-fixture")],
        );
        if read.status != 404 || std::time::Instant::now() >= deadline {
            break read;
        }
        std::thread::sleep(Duration::from_millis(15));
    };
    eprintln!(
        "count selection: sends=1+1 statuses=404/{status} client=404 authorized_read={}",
        read.status
    );
    let Some((attempt, target)) = expected else {
        assert_eq!(read.status, 404);
        return;
    };
    assert_eq!(read.status, 200);
    let rows: Vec<serde_json::Value> = read.body.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(rows.len(), 4);
    assert!(rows[0]["schema"] == "obs1.v2" && rows[1]["kind"] == "gateway_attempt");
    assert_eq!(rows[1]["attempt"], attempt);
    assert_eq!(rows[1]["selected_target"], target);
    assert!(
        rows[2]["attempt"] == attempt && rows[2]["kind"] == "count_neutral" && rows[2]["rejection"]["status"] == 404
    );
    assert!(rows[3]["kind"] == "delivery" && rows[3]["terminal"] == "eof");
    eprintln!("paired attempt={attempt} target={target} provider_status=404 neutral EOF");
}

#[test]
fn retained_count_rejection_precedes_later_gemini_unavailability() {
    selected(Later::GeminiUnavailable, Some((1, 1)));
}

#[test]
fn identical_count_rejections_record_only_the_second_selected_target() {
    selected(Later::Kimi("stop"), Some((2, 1)));
}

#[test]
fn identical_non_neutral_replacement_does_not_inherit_count_proof() {
    selected(Later::Kimi("stop-and-cooldown"), None);
}
