//! The bytes `Shape::generate` and `Shape::compact` send for generated uploads, pinned by
//! digest: how the members are edited must not change one of them.

use std::path::Path;
use std::sync::Arc;

use serde_json::json;
use sha2::{Digest, Sha256};

use super::{Call, Settings, Shape, View, request};
use crate::codec::anthropic::request::{AnthropicCapability, Budget};
use crate::codec::document::Document;
use crate::codec::event::{Direction, Identity, LocalId};
use crate::codec::media::Registry;
use crate::codec::source::Source;
use crate::codec::{Fenced, Operation, OwnedRequest, RequestFence};
use crate::codex_upload::Upload;
use crate::credential::Credential;
use crate::exec::{Caller, UsageSink};
use crate::types::{Attempt, Client, Request};

const CASES: usize = 2400;
const BLOCK: usize = 240;

struct Seed(u64);

impl Seed {
    fn next(&mut self, below: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % below as u64) as usize
    }

    fn one_in(&mut self, n: usize) -> bool {
        self.next(n) == 0
    }

    fn pick<'a>(&mut self, of: &[&'a str]) -> &'a str {
        of[self.next(of.len())]
    }

    fn space(&mut self) -> &'static str {
        if self.one_in(12) { " " } else { "" }
    }

    /// `name` as a quoted key, now and then with its last letter escaped.
    fn key(&mut self, name: &str) -> String {
        match name.chars().last() {
            Some(last) if self.one_in(15) => {
                format!("\"{}\\u{:04x}\"", &name[..name.len() - 1], last as u32)
            }
            _ => format!("\"{name}\""),
        }
    }

    fn object(&mut self, mut members: Vec<(&str, String)>) -> String {
        for i in (1..members.len()).rev() {
            members.swap(i, self.next(i + 1));
        }
        let mut out = String::from("{");
        for (i, (name, value)) in members.into_iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(self.space());
            out.push_str(&self.key(name));
            out.push(':');
            out.push_str(self.space());
            out.push_str(&value);
        }
        out.push('}');
        out
    }
}

fn part(seed: &mut Seed) -> String {
    let text = seed.pick(&["hi", "a\\nb \\\"c\\\"", "<&> web_search_call", "é \\u001b[0m"]);
    let mut part = match seed.next(8) {
        0 => vec![
            ("type", r#""input_audio""#.into()),
            (
                "input_audio",
                format!(r#"{{"data":"QUJD","format":"{}"}}"#, seed.pick(&["mp3", "wav"])),
            ),
        ],
        1 => vec![("type", r#""reasoning_text""#.into()), ("text", format!("\"{text}\""))],
        _ => vec![("type", r#""input_text""#.into()), ("text", format!("\"{text}\""))],
    };
    if seed.one_in(10) {
        part.push(("prompt_cache_breakpoint", r#"{"mode":"explicit"}"#.into()));
    }
    seed.object(part)
}

fn parts(seed: &mut Seed) -> String {
    let parts: Vec<String> = (0..seed.next(3)).map(|_| part(seed)).collect();
    format!("[{}]", parts.join(","))
}

fn item_id(seed: &mut Seed) -> String {
    let long = "x".repeat(70);
    match seed.next(5) {
        0 => format!("\"{long}\""),
        1 => r#""msg_1""#.into(),
        2 => r#""1""#.into(),
        3 => r#""fc_1""#.into(),
        _ => format!("\"id{}\"", seed.next(9)),
    }
}

type Members = Vec<(&'static str, String)>;

/// The items only some conversations carry, which take the slower ways.
fn rare_item(seed: &mut Seed, kind: usize) -> Members {
    match kind {
        7 => vec![
            ("type", r#""web_search_call""#.into()),
            ("status", r#""completed""#.into()),
        ],
        8 => vec![
            ("type", r#""configuration_update""#.into()),
            (
                "reasoning",
                format!(r#"{{"effort":"{}"}}"#, seed.pick(&["low", "high"])),
            ),
        ],
        9 => vec![
            ("type", r#""agent_message""#.into()),
            ("author", r#""a""#.into()),
            (
                "content",
                r#"[{"type":"encrypted_content","encrypted_content":"e"}]"#.into(),
            ),
        ],
        _ => vec![
            ("type", r#""additional_tools""#.into()),
            (
                "tools",
                r#"[{"type":"image_generation"},{"type":"function","name":"wait_agent","parameters":{"properties":{"message":{"type":"string","encrypted":true}}}}]"#.into(),
            ),
        ],
    }
}

/// `rare` lets the item be one of [`rare_item`].
fn item(seed: &mut Seed, rare: bool) -> String {
    let mut item: Members = match seed.next(if rare { 11 } else { 7 }) {
        0 | 1 => vec![
            ("type", r#""message""#.into()),
            (
                "role",
                format!("\"{}\"", seed.pick(&["user", "system", "assistant", "developer"])),
            ),
            ("content", parts(seed)),
        ],
        2 => vec![
            ("type", r#""function_call""#.into()),
            ("call_id", format!("\"c{}\"", seed.next(3))),
            ("name", r#""f""#.into()),
            ("arguments", r#""{\"input\":1}""#.into()),
        ],
        3 => vec![
            ("type", r#""function_call_output""#.into()),
            ("call_id", format!("\"c{}\"", seed.next(3))),
            ("output", parts(seed)),
        ],
        4 => vec![
            ("type", r#""reasoning""#.into()),
            ("summary", "[]".into()),
            ("content", parts(seed)),
            ("encrypted_content", format!("\"{}\"", seed.pick(&["", "bad", " pad "]))),
        ],
        5 => vec![
            ("type", r#""custom_tool_call_output""#.into()),
            ("call_id", r#""c1""#.into()),
            ("output", r#""done""#.into()),
        ],
        6 => vec![("role", r#""system""#.into()), ("content", r#""s""#.into())],
        kind => rare_item(seed, kind),
    };
    if seed.one_in(2) {
        item.push(("id", item_id(seed)));
    }
    if seed.one_in(20) {
        item.push(("prompt_cache_breakpoint", "true".into()));
    }
    seed.object(item)
}

fn input(seed: &mut Seed) -> String {
    match seed.next(12) {
        0 => "null".into(),
        1 => r#""a string web_search_call""#.into(),
        2 => "[]".into(),
        _ => {
            let rare = seed.one_in(2);
            let items: Vec<String> = (0..1 + seed.next(6)).map(|_| item(seed, rare)).collect();
            format!("[{}]", items.join(&format!(",{}", seed.space())))
        }
    }
}

const TOOLS: [&str; 4] = [
    "[]",
    r#"[{"type":"web_search_preview"},{"type":"function","name":"input","parameters":{"type":"object","properties":{"input":{"anyOf":[{"const":"a"},{"const":"b"}]}}}}]"#,
    r#"[{"type":"namespace","name":"collaboration","tools":[{"type":"function","name":"spawn_agent"},{"type":"function","name":"send_message","parameters":{"properties":{"message":{"type":"string","encrypted":true}}}}]}]"#,
    r#"[{"type":"image_generation","model":"gpt-image-2"}]"#,
];

/// The members beside `model` and `input`, each with values that move a rule.
const OPTIONAL: [(&str, &[&str]); 24] = [
    ("store", &["true", "false"]),
    ("parallel_tool_calls", &["true", "false", "null"]),
    (
        "include",
        &[r#"["web_search_call.results"]"#, r#"["reasoning.encrypted_content"]"#],
    ),
    ("max_completion_tokens", &["10"]),
    ("temperature", &["1"]),
    ("top_p", &["0.5"]),
    ("service_tier", &[r#""fast""#, r#""priority""#, r#""flex""#]),
    ("truncation", &[r#""auto""#]),
    ("prompt_cache_retention", &[r#""24h""#]),
    ("user", &[r#""u""#]),
    ("context_management", &[r#"[{"type":"compaction"}]"#]),
    ("tool_choice", &[r#""auto""#, r#"{"type":"web_search_preview"}"#]),
    ("previous_response_id", &[r#""resp_1""#]),
    ("generate", &["false"]),
    ("safety_identifier", &[r#""s""#]),
    (
        "stream_options",
        &[r#"{"reasoning_summary_delivery":"sequential_cutoff"}"#, "{}"],
    ),
    ("max_output_tokens", &["1", "100"]),
    ("stream", &["true", "false"]),
    ("instructions", &[r#""""#, "null", r#""be brief""#]),
    (
        "reasoning",
        &[r#"{"effort":"low","summary":"auto"}"#, r#"{"effort":"none"}"#, "{}"],
    ),
    (
        "metadata",
        &[r#"{"user_id":"u_session_abc-1","input":[1]}"#, r#"{"input":"x"}"#],
    ),
    ("prompt_cache_key", &[r#""k1""#]),
    (
        "client_metadata",
        &[r#"{"ws_request_header_x_openai_internal_codex_responses_lite":"true"}"#],
    ),
    ("tools", &TOOLS),
];

fn upload(seed: &mut Seed) -> String {
    let mut members: Vec<(&str, String)> = Vec::new();
    if !seed.one_in(10) {
        members.push(("model", r#""gpt-5.5""#.into()));
    }
    for (name, values) in OPTIONAL {
        if seed.one_in(3) {
            members.push((name, seed.pick(values).into()));
        }
    }
    if !seed.one_in(12) {
        members.push(("input", input(seed)));
        if seed.one_in(10) {
            members.push(("input", input(seed)));
        }
    }
    if !members.is_empty() && seed.one_in(10) {
        let (name, value) = members[seed.next(members.len())].clone();
        members.push((name, value));
    }
    seed.object(members)
}

const PAYLOAD: &str = r##"
requests:
  payload:
    default:
      - models: [{name: "*"}]
        params: {"reasoning.effort": "low", "metadata.tag": "d", "input.0.tag": "first"}
    override:
      - models: [{name: "gpt-*"}]
        params: {'input.#(type=="message").seen': true}
    filter:
      - models: [{name: "*"}]
        params: ["input.1.id", "safety_identifier"]
"##;

const CONFIGS: [&str; 4] = [
    "{}",
    PAYLOAD,
    "client:\n  codex:\n    optimize-multi-agent-v2: true\nupstream:\n  codex:\n    orphan-delegation-compatibility: true\n",
    "multimedia: {disable-image-generation: true}",
];

fn credential(document: serde_json::Value) -> Credential {
    let document = document.as_object().unwrap().clone();
    crate::credentials::from_document(Path::new("/auth"), Path::new("/auth/codex.json"), document)
        .unwrap()
        .unwrap()
}

#[test]
fn vscode_http_and_compact_authorization() {
    check_authorization(Call::Stream);
    check_authorization(Call::Compact);
}

#[test]
fn vscode_websocket_authorization() {
    check_authorization(Call::Websocket);
}

fn check_authorization(call: Call) {
    let cfg = ck_config::Config::parse("{}").unwrap();
    let account = credential(json!({
        "type": "codex", "use_siwc": true, "access_token": "outer",
        "siwc": {"access_token": "nested"}
    }));
    for (ua, first_party) in [
        (Some("codex_vscode/1.0"), true),
        (Some("codex_vscode"), true),
        (Some("codex_vscode (Linux)"), true),
        (Some(" Codex_VSCode\t(Linux)"), true),
        (Some("codex_vscode_other/1"), false),
        (Some("proxy codex_vscode/1"), false),
        (Some("codex_cli_rs/1.0"), true),
        (None, false),
    ] {
        let mut client = http::HeaderMap::new();
        if let Some(ua) = ua {
            client.insert("user-agent", ua.parse().unwrap());
        }
        let view = View::for_responses(&account, &cfg, &client).unwrap();
        let settings = Settings::scoped(&cfg, &view);
        let sent = match call {
            Call::Websocket => request::ws_headers(&view, &settings, &client, "{}", "m", None, true),
            _ => request::http_headers(&view, &settings, &client, "{}", "m", None, call != Call::Compact),
        };
        let expected = if first_party { "Bearer outer" } else { "Bearer nested" };
        assert!(request::header(&sent, "authorization") == expected, "{call:?} {ua:?}");
        let base = if first_party {
            request::DEFAULT_BASE_URL
        } else {
            crate::codex_siwc::RESOURCE
        };
        assert_eq!(view.base_url, base, "{call:?} {ua:?}");
    }
}

#[test]
fn vscode_does_not_require_an_unused_siwc_token() {
    let cfg = ck_config::Config::parse("{}").unwrap();
    let account = credential(json!({"type": "codex", "use_siwc": true, "access_token": "outer"}));
    let mut client = http::HeaderMap::new();
    let error = View::for_responses(&account, &cfg, &client).err().unwrap();
    assert_eq!(error.status, 401);
    client.insert("user-agent", "codex_vscode/1.0".parse().unwrap());
    let view = View::for_responses(&account, &cfg, &client).unwrap();
    assert!(!view.siwc);
}

fn credentials() -> [Credential; 3] {
    let account = json!({"type":"codex","access_token":"fixture","plan_type":"plus"});
    let oauth = credential(account.clone());
    let mut key = oauth.clone();
    key.attributes.insert("api_key".into(), "test".into());
    key.attributes.insert("auth_kind".into(), "api_key".into());
    key.attributes
        .insert("base_url".into(), "https://gateway.invalid/v1".into());
    let siwc = credential(json!({"type":"codex","use_siwc":true,"siwc":{"access_token":"fixture"}}));
    [oauth, key, siwc]
}

/// The smallest document that states the client's protocol.
fn document(owner: &mut ck_stream::Writer, protocol: &str) -> Fenced {
    let stand_in = json!({"model": "m", "stream": true, "max_tokens": 1,
        "messages": [{"role": "user", "content": "x"}], "x_ck": {"original_protocol": protocol}})
    .to_string();
    let mut source = Source::new(owner).unwrap();
    source.push_bytes(owner, stand_in.as_bytes()).unwrap();
    let request = OwnedRequest {
        document: Document::parse(owner, source, stand_in.len() as u64).unwrap(),
        media: Registry::new(owner).unwrap(),
        operation: Operation::Generate,
    };
    let capability = AnthropicCapability {
        default_max_tokens: None,
        allow_missing_max_tokens: false,
        budget: Budget::Unknown,
        count_fragments: false,
        sampling: None,
        web_search: false,
    };
    let fenced = request.fence(|view| RequestFence::default().end(view, &capability));
    fenced.unwrap_or_else(|refused| panic!("the stand-in was refused: {:?}", refused.0))
}

fn headers(kind: usize) -> http::HeaderMap {
    let mut headers = http::HeaderMap::new();
    if kind > 0 {
        headers.insert("user-agent", "codex_cli_rs/0.150.0".parse().unwrap());
    }
    if kind == 2 {
        headers.insert("x-openai-internal-codex-responses-lite", "true".parse().unwrap());
    }
    if kind == 3 {
        headers.insert("x-openai-subagent", "collab_spawn".parse().unwrap());
    }
    headers
}

fn replay_cache(credentials: &[Credential]) -> Arc<crate::codex_replay::Cache> {
    let cache = Arc::new(crate::codex_replay::Cache::default());
    let turn = [
        br#"{"type":"cpa_codex_replay_turn","id":"t1","call_ids":["c1"]}"#.to_vec(),
        br#"{"type":"function_call","call_id":"c1","name":"replayed","arguments":"{}"}"#.to_vec(),
    ];
    for credential in credentials {
        let owner = crate::codex_shape::replay_owner("client", &credential.id);
        let session = format!("{owner}\0claude:abc-1:agent:main");
        for model in ["gpt-5.5", "gpt-6-luna"] {
            assert!(cache.append(model, &session, &turn));
        }
    }
    cache
}

/// What the attempts of the cases share.
struct Fixture {
    store: ck_stream::Store,
    credentials: [Credential; 3],
    configs: [ck_config::Config; 4],
    cache: Arc<crate::codex_replay::Cache>,
}

impl Fixture {
    /// Shapes one generated upload for a generated attempt: the body with its cache key and
    /// namespace flag, or the refusal.
    fn send(&mut self, seed: &mut Seed) -> Result<String, String> {
        let body = upload(seed).into_bytes();
        let headers = headers(seed.next(4));
        let call = [Call::Stream, Call::NonStream, Call::Websocket, Call::Compact][seed.next(4)];
        let protocol = ["anthropic", "responses", "chat"][seed.next(3)];
        let model = seed.pick(&["gpt-5.5", "gpt-5.5(high)", "gpt-6-luna"]);
        let attempt = Attempt {
            credential: &self.credentials[seed.next(3)],
            cfg: &self.configs[seed.next(CONFIGS.len())],
            model,
            headers: &headers,
            resolved_model: None,
            identity: Identity {
                request_id: LocalId::new("request").unwrap(),
                stream_id: LocalId::new("stream").unwrap(),
                attempt: 1,
                direction: Direction::Response,
            },
        };
        let caller = Caller {
            principal: "client".into(),
            source: "authorization",
            provider: String::new(),
        };
        let usage = UsageSink::default();
        let client = Client {
            caller: &caller,
            headers: &headers,
            route: if seed.one_in(2) {
                "/v1/responses"
            } else {
                "/v1/messages"
            },
            alt: None,
            streaming: None,
            session: None,
            execution_session: seed.one_in(5).then_some("turns"),
            derived_session: seed.one_in(5).then_some("ctx:v1:abc"),
            usage: &usage,
            original: &body,
        };
        let mut owner = self.store.create().unwrap();
        let request = Request::owned(document(&mut owner, protocol), client);
        let upload = Upload::park(body.clone());
        let shape = Shape::new(&attempt, &request, &upload).unwrap();
        // Pin body edits for each credential kind independently of client token selection.
        let view = View::for_request(attempt.credential, attempt.cfg);
        let settings = Settings::scoped(attempt.cfg, &view);
        let shaped = match call {
            Call::Compact => shape.compact(upload, &view, &settings),
            call => shape.generate(upload, &view, &settings, call, &self.cache),
        };
        match shaped {
            Ok(shaped) => Ok(format!("{}\n{:?}\n{}", shaped.text, shaped.cache, shaped.optimized)),
            Err(error) => Err(format!("{} {}", error.status, String::from_utf8_lossy(&error.body))),
        }
    }
}

/// Recorded from the code that edited every member on the whole upload.
const WANT: [&str; CASES / BLOCK] = [
    "e7964f03da398b4f",
    "6de31a1b4d34e75e",
    "ca63c7e2c06ea711",
    "750c2a2a746320db",
    "26be1ba902e74dbd",
    "9ae19452a208ebcf",
    "a0a21c5c8c055b27",
    "53a064eecccf37dd",
    "1281a87f01dc398a",
    "e00713799e97d8ac",
];

#[test]
fn generated_uploads_are_sent_byte_for_byte() {
    let directory = std::env::temp_dir().join(format!("ck-codex-bytes-{}", uuid::Uuid::new_v4()));
    let mut config = ck_stream::Config::new(directory.clone());
    config.pool_bytes = Some(64 * ck_stream::FRAME_BYTES);
    config.header_slots = 4;
    config.workers = 1;
    let credentials = credentials();
    let mut fixture = Fixture {
        store: ck_stream::Store::open(config).unwrap(),
        configs: CONFIGS.map(|yaml| ck_config::Config::parse(yaml).unwrap()),
        cache: replay_cache(&credentials),
        credentials,
    };
    let mut seed = Seed(0x9e37_79b9_7f4a_7c15);
    let (mut digests, mut block) = (Vec::new(), Sha256::new());
    let (mut replayed, mut kept) = (0, 0);
    for case in 0..CASES {
        let sent = fixture.send(&mut seed);
        kept += usize::from(sent.is_ok());
        let sent = sent.unwrap_or_else(|refusal| refusal);
        replayed += usize::from(sent.contains(r#""name":"replayed""#));
        block.update(format!("{case}\n{sent}\n").as_bytes());
        if (case + 1) % BLOCK == 0 {
            digests.push(crate::codex_replay::hex(&std::mem::take(&mut block).finalize()[..8]));
        }
    }
    fixture.store.shutdown().unwrap();
    std::fs::remove_dir_all(directory).unwrap();
    assert!(replayed > 20 && kept > CASES / 2, "replayed {replayed}, sent {kept}");
    assert_eq!(digests, WANT);
}

/// A `default` rule writes only what the request lacks, so its view of the request holds the
/// parked items too.
#[test]
fn payload_defaults_see_the_parked_items() {
    let settings = crate::codex_request::Settings {
        payload: crate::payload::Rules::of(&ck_config::Config::parse(PAYLOAD).unwrap()),
        ..Default::default()
    };
    let body = br#"{"model":"m","input":[{"tag":"mine"}]}"#;
    let mut upload = Upload::park(body.to_vec());
    let seen = super::baseline(&mut upload, &settings);
    assert!(crate::json::get(&seen, "input.0.tag").exists());
    assert_eq!(upload.join(), body);
}
