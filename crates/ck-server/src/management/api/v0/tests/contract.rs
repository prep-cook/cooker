//! Every operation of `api/openapi.json`, called through the served router, with each answer
//! held to the document: the status is listed, the body fits the schema, the headers are
//! there. utoipa 6 cannot mark a response header as required, so every header listed for
//! a status is required. The operations come from the document, so one without a case
//! fails, as does a listed status that no case produces and [`EXEMPT`] does not name.
//! `api/examples.json` holds one answer of each operation and status.

use std::collections::BTreeMap;

use axum::http::HeaderMap;
use futures_util::FutureExt as _;
use futures_util::future::BoxFuture;

use super::*;

mod config;
mod credentials;
mod logs_usage;
mod passkeys;
mod quota;
mod session;
mod sign_ins;

/// One request and the status it has to answer.
struct Case {
    operation: &'static str,
    status: u16,
    /// The path of the document with its parameters filled in, and any query.
    path: &'static str,
    /// JSON, or empty.
    body: &'static str,
    setup: fn() -> BoxFuture<'static, Served>,
}

/// The cases of each area. Every operation that has a case here also gets, with the request
/// of its first one, the 503 of shutdown, the guard's 401 and 403 unless it needs no key
/// (the case's own answer in place of a 401 that the document does not list), and the body
/// limit's 413 and the 406 of another version where the document lists them.
const AREAS: &[&[Case]] = &[
    SERVER,
    session::DASHBOARD_SESSION,
    passkeys::PASSKEYS,
    logs_usage::LOGS_USAGE,
    quota::CASES,
    config::CONFIG,
    credentials::CREDENTIALS,
    sign_ins::SIGN_INS,
];

const SERVER: &[Case] = &[
    Case {
        operation: "getLatestVersion",
        status: 200,
        path: VERSION,
        body: "",
        setup: || {
            release(
                StatusCode::OK,
                r#"[{"tag_name":"v9.8.7","draft":false,"published_at":"2026-05-01T00:00:00Z"}]"#,
            )
        },
    },
    Case {
        operation: "getLatestVersion",
        status: 502,
        path: VERSION,
        body: "",
        setup: || release(StatusCode::NOT_FOUND, ""),
    },
    Case {
        operation: "getApiVersion",
        status: 200,
        path: "/admin",
        body: "",
        setup: || release(StatusCode::OK, ""),
    },
    Case {
        operation: "getApiVersion",
        status: 404,
        path: "/admin",
        body: "",
        setup: || async { unset() }.boxed(),
    },
];

/// Listed statuses that no test can produce: operation, status, reason.
const EXEMPT: &[&[Exemption]] = &[CONFIG_EXEMPT, credentials::EXEMPT, sign_ins::EXEMPT];

const CONFIG_EXEMPT: &[Exemption] = &[
    ("listConfigResources", 500, MEMORY),
    ("getConfigResource", 500, MEMORY),
    ("getEffectiveConfig", 500, MEMORY),
    ("exportConfig", 500, MEMORY),
    ("listConfigRevisions", 500, MEMORY),
    ("getConfigRevision", 500, MEMORY),
    ("listCredentialSources", 500, MEMORY),
];

const MEMORY: &str = "reads the accepted state in memory, which no fault of the store reaches";

type Exemption = (&'static str, u16, &'static str);

/// A server whose release page answers `status` with `location`.
fn release(status: StatusCode, body: &'static str) -> BoxFuture<'static, Served> {
    async move { served(KEY, &release_page(status, body).await, false) }.boxed()
}

/// A server without a management key.
fn unset() -> Served {
    served("", "http://127.0.0.1:1/latest", true)
}

#[derive(Clone)]
struct Answer {
    operation: &'static str,
    expected: u16,
    status: u16,
    headers: HeaderMap,
    body: String,
}

/// A committed file of `api/`.
fn api_file(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../api").join(name)
}

fn committed() -> Value {
    serde_json::from_str(&std::fs::read_to_string(api_file("openapi.json")).unwrap()).unwrap()
}

/// An operation of the document: its path, its method and its description.
type Listed<'a> = (&'a str, &'a str, &'a Value);

/// The operations of `document` by id.
fn listed(document: &Value) -> BTreeMap<&str, Listed<'_>> {
    let paths = document["paths"].as_object().into_iter().flatten();
    paths
        .flat_map(|(path, item)| item.as_object().into_iter().flatten().map(move |it| (path, it)))
        .filter_map(|(path, (method, it))| Some((it["operationId"].as_str()?, (path.as_str(), method.as_str(), it))))
        .collect()
}

/// The operation `case` names, whose path the case has to call.
fn named<'a>(operations: &BTreeMap<&str, Listed<'a>>, case: &Case) -> Listed<'a> {
    let Some(&operation) = operations.get(case.operation) else {
        panic!("{}: a case of an operation that is not in the document", case.operation);
    };
    let called = case.path.split('?').next().unwrap_or_default();
    let same = |(listed, called): (&str, &str)| listed == called || listed.starts_with('{') && !called.is_empty();
    assert!(
        operation.0.split('/').count() == called.split('/').count()
            && operation.0.split('/').zip(called.split('/')).all(same),
        "{}: the case calls {called}, and the document has {}",
        case.operation,
        operation.0
    );
    let needs_body = operation.2["requestBody"]["required"] == true;
    assert!(
        !(needs_body && case.body.is_empty() && case.status < 400),
        "{}: the document requires a body, and the case succeeds without one",
        case.operation
    );
    operation
}

/// The answer to `case`, sent with `key` and the headers of `server`, and naming another
/// version than the served one where a 406 is expected. A cookie among the headers is a
/// credential: it goes in place of the key, and not at all where there is no `key`.
async fn answer(server: Served, method: &str, case: &Case, key: Option<&str>, expected: u16) -> Answer {
    let mut request = Request::builder()
        .method(method.to_ascii_uppercase().as_str())
        .uri(case.path)
        .header("host", "localhost")
        .extension(ConnectInfo(SocketAddr::from((Ipv4Addr::LOCALHOST, 1))));
    let by_cookie = server.headers.iter().any(|(name, _)| name == header::COOKIE);
    if let Some(key) = key.filter(|_| !by_cookie) {
        request = request.header(header::AUTHORIZATION, format!("Bearer {key}"));
    }
    for (name, value) in &server.headers {
        if key.is_some() || name != header::COOKIE {
            request = request.header(name, value);
        }
    }
    if expected == 406 {
        request = request.header(API_VERSION_HEADER, "0.0");
    }
    if !case.body.is_empty() {
        request = request.header(header::CONTENT_TYPE, "application/json");
    }
    let request = request.body(Body::from(case.body)).unwrap();
    let response = server.app.clone().oneshot(request).await.unwrap();
    let (status, headers) = (response.status().as_u16(), response.headers().clone());
    let body = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
    Answer {
        operation: case.operation,
        expected,
        status,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

/// `server` behind a body limit of one byte, placed where the real application has it:
/// inside the access log. The limit reads the config of the runtime it is given, here one
/// of its own, as a managed config cannot be replaced.
async fn limited(server: Served) -> Served {
    let Served {
        state,
        headers,
        blocked,
        held,
        ..
    } = server;
    let limit = crate::testing::runtime("server: {max-request-body-bytes: 1}\n").await;
    let app = crate::app(state.rt.clone(), management::router(state.clone()));
    let app = crate::http::body_limit::layer(&limit, app);
    Served {
        app: crate::observability::api::router(&state.rt, app),
        state,
        headers,
        blocked,
        held,
    }
}

/// The answers of every case.
async fn answers(document: &Value) -> Vec<Answer> {
    answers_for(document, || AREAS.iter().copied().flatten()).await
}

async fn answers_for<'a, I>(document: &Value, cases: impl Fn() -> I) -> Vec<Answer>
where
    I: Iterator<Item = &'a Case>,
{
    let operations = listed(document);
    let mut answers = Vec::new();
    for case in cases() {
        let (_, method, _) = named(&operations, case);
        answers.push(answer((case.setup)().await, method, case, Some(KEY), case.status).await);
    }
    let mut guarded = BTreeSet::new();
    for case in cases().filter(|case| guarded.insert(case.operation)) {
        let (_, method, operation) = named(&operations, case);
        let lists = |status: &str| operation["responses"][status].is_object();
        if operation["security"] != json!([{}]) {
            let refused = if lists("401") { 401 } else { case.status };
            answers.push(answer((case.setup)().await, method, case, None, refused).await);
        }
        if lists("403") {
            answers.push(answer(unset(), method, case, None, 403).await);
        }
        let stopping = (case.setup)().await;
        stopping.state.begin_shutdown();
        answers.push(answer(stopping, method, case, Some(KEY), 503).await);
        if lists("406") {
            answers.push(answer((case.setup)().await, method, case, Some(KEY), 406).await);
        }
        if lists("413") {
            let limited = limited((case.setup)().await).await;
            static LARGE: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| " ".repeat((1 << 20) + 1));
            let case = Case { body: &LARGE, ..*case };
            answers.push(answer(limited, method, &case, Some(KEY), 413).await);
        }
    }
    answers
}

/// Why `body` does not fit `schema`, whose references point into the document.
fn unfit(document: &Value, schema: &Value, body: &Value) -> Option<String> {
    let mut root = schema.clone();
    root["components"] = document["components"].clone();
    let (mut compiler, mut schemas) = (boon::Compiler::new(), boon::Schemas::new());
    let failed = |error: boon::CompileError| format!("the schema does not compile: {error}");
    let compiled = compiler
        .add_resource("file:///answer.json", root)
        .map_err(failed)
        .and_then(|()| compiler.compile("file:///answer.json", &mut schemas).map_err(failed));
    match compiled {
        Ok(index) => schemas.validate(body, index).err().map(|error| error.to_string()),
        Err(error) => Some(error),
    }
}

/// Where `answer` differs from `response`, its status in the document.
fn differences(document: &Value, response: &Value, answer: &Answer) -> Vec<String> {
    let mut found = Vec::new();
    for name in response["headers"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, _)| name)
    {
        if !answer.headers.contains_key(name.as_str()) {
            found.push(format!("header {name} is missing"));
        }
    }
    let Some(content) = response["content"].as_object() else {
        if !answer.body.is_empty() {
            found.push(format!("a body where the document has none: {}", answer.body));
        }
        return found;
    };
    let sent = answer
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    let media = sent.unwrap_or_default().split(';').next().unwrap_or_default().trim();
    match content.get(media) {
        None => found.push(format!("content type {media:?} is not in the document")),
        Some(listed) if media == "application/json" || media.ends_with("+json") => {
            match serde_json::from_str(&answer.body) {
                Ok(body) => found.extend(unfit(document, &listed["schema"], &body)),
                Err(error) => found.push(format!("the body is not JSON: {error}")),
            }
        }
        Some(_) => {}
    }
    found
}

/// Every way the answers and the document disagree, each under its operation.
fn check(document: &Value, answers: &[Answer], exempt: &[Exemption]) -> Vec<String> {
    let operations = listed(document);
    let mut problems = Vec::new();
    for answer in answers {
        let name = format!("{} {}", answer.operation, answer.status);
        let (_, _, operation) = operations[answer.operation];
        if answer.status != answer.expected {
            let (expected, body) = (answer.expected, &answer.body);
            problems.push(format!("{name}: the case expects {expected}: {body}"));
        }
        let response = &operation["responses"][answer.status.to_string()];
        let response = match response["$ref"].as_str() {
            Some(at) => document.pointer(at.trim_start_matches('#')).unwrap_or(&Value::Null),
            None => response,
        };
        if response.is_null() {
            problems.push(format!("{name}: status not in the document"));
            continue;
        }
        let found = differences(document, response, answer);
        problems.extend(found.into_iter().map(|difference| format!("{name}: {difference}")));
    }
    for (id, (_, _, operation)) in &operations {
        let produced: BTreeSet<String> = (answers.iter())
            .filter(|answer| answer.operation == *id)
            .map(|answer| answer.status.to_string())
            .collect();
        if produced.is_empty() {
            problems.push(format!("{id}: no case"));
            continue;
        }
        for status in operation["responses"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(status, _)| status)
        {
            let exempted = exempt.iter().any(|(o, s, _)| o == id && s.to_string() == *status);
            if exempted == produced.contains(status) {
                let why = if exempted {
                    "exempt, yet produced"
                } else {
                    "no case produces this documented status"
                };
                problems.push(format!("{id} {status}: {why}"));
            }
        }
    }
    problems
}

/// An address with a fixed text in place of each random value of a sign-in's.
fn unrandomized(mut address: url::Url) -> String {
    let sent: Vec<(String, String)> = address.query_pairs().into_owned().collect();
    address
        .query_pairs_mut()
        .clear()
        .extend_pairs(sent.iter().map(|(name, value)| {
            let random = matches!(name.as_str(), "state" | "code_challenge" | "nonce");
            (name.as_str(), if random { "random" } else { value })
        }));
    address.into()
}

/// Replaces what differs between runs or releases: ids, times, release versions, the temporary
/// directory and what is derived from it. The API version stays as served.
fn fix(value: &mut Value) {
    match value {
        Value::String(text) => {
            let numbered = text.strip_prefix('v').is_some_and(|version| {
                version.split('.').count() == 3 && version.split('.').all(|part| part.parse::<u32>().is_ok())
            });
            if text.starts_with("/var/tmp/cooker-runtime-") {
                *text = match text.ends_with(".json").then(|| text.rsplit('/').next()).flatten() {
                    Some(file) => format!("/data/credentials/{file}"),
                    None => "/data/auths".to_owned(),
                };
            } else if uuid::Uuid::parse_str(text).is_ok() {
                *text = "01900000-0000-7000-8000-000000000000".to_owned();
            } else if chrono::DateTime::parse_from_rfc3339(text).is_ok() {
                *text = "2026-01-01T00:00:00Z".to_owned();
            } else if chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d").is_ok() {
                *text = "2026-01-01".to_owned();
            } else if numbered || text == management::access::VERSION {
                *text = "v1.2.3".to_owned();
            } else if let Some(address) = url::Url::parse(text).ok().filter(|address| address.query().is_some()) {
                *text = unrandomized(address);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(fix),
        Value::Object(map) => {
            map.values_mut().for_each(fix);
            if map.contains_key("verification_url")
                && let Some(ms) = map.get_mut("latency_ms")
            {
                *ms = 1.into();
            }
            // Keep the ten-minute spacing when replacing the clock with a fixed date.
            if let Some(Value::Array(windows)) = map.get_mut("recent_requests") {
                let end = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap();
                for (back, window) in windows.iter_mut().rev().enumerate() {
                    let start = end - chrono::Duration::minutes(back as i64 * 10);
                    window["start"] = start.to_rfc3339_opts(chrono::SecondsFormat::Secs, true).into();
                }
            }
            for (field, fixed) in [
                ("auth_index", "0123456789abcdef"),
                // Of a passkey ceremony; the user is the one member with a `displayName`.
                ("ceremony_id", "random"),
                ("challenge", "random"),
                ("dashboard_token", "random"),
                (if map.contains_key("displayName") { "id" } else { "" }, "random"),
            ] {
                if let Some(value) = map.get_mut(field) {
                    *value = fixed.into();
                }
            }
        }
        _ => {}
    }
}

/// `api/examples.json`: operation, status, and the body of the first such answer, as text
/// where it is not JSON.
fn examples(answers: &[Answer]) -> String {
    let mut examples: BTreeMap<&str, BTreeMap<u16, Value>> = BTreeMap::new();
    for answer in answers {
        let statuses = examples.entry(answer.operation).or_default();
        statuses.entry(answer.status).or_insert_with(|| {
            let text = || match answer.body.as_str() {
                "" => Value::Null,
                text => text.into(),
            };
            let mut body = serde_json::from_str(&answer.body).unwrap_or_else(|_| text());
            fix(&mut body);
            if answer.operation == "refreshCredential" && answer.status == 200 {
                // The renewed document includes the time of the grant.
                body["document_hash"] = "0".repeat(64).into();
            }
            if answer.operation == "fetchCredentialQuota" && answer.status == 200 {
                body["observed_at"] = "2027-01-01T00:00:00Z".into();
            }
            body
        });
    }
    serde_json::to_string_pretty(&examples).expect("a map of JSON values") + "\n"
}

#[tokio::test]
async fn every_answer_matches_the_document_and_the_examples_are_current() {
    let _catalogs = crate::testing::CATALOGS.lock().await;
    let api = committed();
    let answers = answers(&api).await;
    assert_eq!(check(&api, &answers, &EXEMPT.concat()), Vec::<String>::new());
    let path = api_file("examples.json");
    let generated = examples(&answers);
    if std::env::var_os("UPDATE_EXAMPLES").is_some() {
        std::fs::write(&path, &generated).unwrap();
    }
    let committed = std::fs::read_to_string(&path).unwrap_or_default();
    let differs = (committed != generated).then(|| {
        let pairs = committed.lines().zip(generated.lines()).enumerate();
        pairs
            .map(|(at, (old, new))| (at + 1, old, new))
            .find(|(_, old, new)| old != new)
    });
    assert!(
        differs.is_none(),
        "api/examples.json is out of date, first at {differs:?}: run `UPDATE_EXAMPLES=1 cargo test --locked \
         -p ck-server --lib v0::tests::contract`, and commit the file"
    );
}

#[test]
#[should_panic(expected = "getApiVersion: the case calls /admin/v0/server/latest-version, and the document has /admin")]
fn a_case_calls_the_path_of_its_operation() {
    let case = Case {
        operation: "getApiVersion",
        ..SERVER[0]
    };
    named(&listed(&committed()), &case);
}

#[tokio::test]
async fn planted_faults_are_reported_by_name() {
    let mut api = committed();
    // All planted faults use the release lookup. The full contract test calls every other route.
    api["paths"].as_object_mut().unwrap().retain(|path, _| path == VERSION);
    let real = answers_for(&api, || SERVER.iter().filter(|case| case.path == VERSION)).await;
    let report = |plant: fn(&mut Value, &mut Vec<Answer>), exempt: &[Exemption]| {
        let (mut api, mut answers) = (api.clone(), real.clone());
        plant(&mut api, &mut answers);
        check(&api, &answers, exempt)
    };
    assert_eq!(report(|_, _| {}, &[]), Vec::<String>::new());
    let wrong_type = report(|_, a| a[0].body = r#"{"latest_version":1}"#.into(), &[]);
    let missing_field = report(|_, a| a[0].body = "{}".into(), &[]);
    for found in [wrong_type, missing_field] {
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("getLatestVersion 200: "), "{found:?}");
        assert!(found[0].contains("latest_version"), "{found:?}");
    }
    let extra_status = report(
        |_, a| {
            a.push(Answer {
                expected: 418,
                status: 418,
                ..a[0].clone()
            });
        },
        &[],
    );
    assert_eq!(extra_status, ["getLatestVersion 418: status not in the document"]);
    let missing_header = report(
        |_, a| {
            a[0].headers.remove("x-request-id");
        },
        &[],
    );
    assert_eq!(missing_header, ["getLatestVersion 200: header X-Request-Id is missing"]);
    let uncovered = report(
        |api, _| api["paths"]["/planted"] = json!({"get": {"operationId": "planted", "responses": {}}}),
        &[],
    );
    assert_eq!(uncovered, ["planted: no case"]);
    let unproduced: fn(&mut Value, &mut Vec<Answer>) = |_, a| {
        a.retain(|answer| (answer.operation, answer.status) != ("getLatestVersion", 502));
    };
    assert_eq!(
        report(unproduced, &[]),
        ["getLatestVersion 502: no case produces this documented status"]
    );
    let reason = [("getLatestVersion", 502, "planted")];
    assert_eq!(report(unproduced, &reason), Vec::<String>::new());
    assert_eq!(
        report(|_, _| {}, &reason),
        ["getLatestVersion 502: exempt, yet produced"]
    );
}
