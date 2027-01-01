//! The router and each upstream wire agree on the effort sent to a registered model.

use std::fmt::Write as _;

use serde_json::{Value, json};

use super::stream_upstream::{Reply, StreamUpstream};
use super::{Duration, Runtime, serving};

const WORDS: [&str; 11] = [
    "none",
    "minimal",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
    "persistent",
    "bogus",
    "auto",
];
const CHAT: &str = "/v1/chat/completions";
const RESPONSES: &str = "/v1/responses";
const MESSAGES: &str = "/v1/messages";
const NESTED: &str = "reasoning.effort";
const FLAT: &str = "reasoning_effort";
const CLAUDE: &str = "output_config.effort";
const GEMINI: &str = "generationConfig.thinkingConfig.thinkingLevel";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
    Suffix,
    Responses,
    Chat,
    ChatNested,
    NestedSuffix,
    Claude,
    Gemini,
    Rule,
}

impl Way {
    fn request(self, model: &str, word: &str) -> (String, Value) {
        let chat = |model: &str| json!({"model":model,"stream":true,"messages":[{"role":"user","content":"hi"}]});
        let (path, body) = match self {
            Self::Suffix => (CHAT, chat(&format!("{model}({word})"))),
            Self::Rule => (CHAT, chat(&format!("{model}(high)"))),
            Self::Chat => {
                let mut body = chat(model);
                body[FLAT] = word.into();
                (CHAT, body)
            }
            Self::ChatNested | Self::NestedSuffix => {
                let mut body = if self == Self::NestedSuffix {
                    chat(&format!("{model}(high)"))
                } else {
                    chat(model)
                };
                body["reasoning"] = json!({"effort":word});
                (CHAT, body)
            }
            Self::Responses => (
                RESPONSES,
                json!({"model":model,"stream":true,"input":"hi","reasoning":{"effort":word}}),
            ),
            Self::Claude => (
                MESSAGES,
                json!({"model":model,"stream":true,"max_tokens":4096,
                "messages":[{"role":"user","content":"hi"}],"output_config":{"effort":word}}),
            ),
            Self::Gemini => {
                return (
                    format!("/v1beta/models/{model}:streamGenerateContent?alt=sse"),
                    json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}],
                    "generationConfig":{"thinkingConfig":{"thinkingLevel":word.to_ascii_uppercase()}}}),
                );
            }
        };
        (path.into(), body)
    }
}

struct Destination {
    family: &'static str,
    model: &'static str,
    path: &'static str,
    expected: [&'static str; WORDS.len()],
}

impl Destination {
    fn config(&self, url: &str) -> String {
        let mut text = "access: {api-keys: [demo-key]}\nrouting: {cooldown: {disable-cooling: true}}\n".to_owned();
        if self.family != "codex-login" {
            let name = if self.model == "deepseek-flash" {
                "deepseek"
            } else {
                "wire-test"
            };
            writeln!(text, "api-keys:\n  {}:\n    - {{name: {name}, base-url: '{url}/v1', keys: [{{api-key: test-upstream}}], models: [{{name: {}}}]}}", self.family, self.model).unwrap();
        }
        text.push_str("requests:\n  payload:\n    override:\n");
        for word in WORDS {
            writeln!(text, "      - models: [{{name: '{}', headers: {{x-test-effort: '{word}'}}}}]\n        params: {{'{}': '{word}'}}", self.model, self.path).unwrap();
        }
        text
    }

    fn add_login(&self, rt: &Runtime, url: &str) {
        if self.family != "codex-login" {
            return;
        }
        let doc = json!({"type":"codex","plan_type":"pro","access_token":"fake-access",
            "account_id":"fake-account","expired":"2099-01-01T00:00:00Z"});
        let auth = &rt.config().auth_dir;
        let mut credential =
            ck_provider::credentials::from_file(auth, &auth.join("up.json"), doc.to_string().as_bytes())
                .unwrap()
                .unwrap();
        credential.attributes.insert("base_url".into(), url.into());
        assert!(rt.store().add_runtime(credential));
    }

    fn sent_path(&self, way: Way) -> &str {
        match (self.family, way) {
            ("openai-compatibility", Way::ChatNested | Way::NestedSuffix) => NESTED,
            ("openai-compatibility", Way::Responses) if self.model != "deepseek-flash" => NESTED,
            _ => self.path,
        }
    }
}

#[tokio::test]
async fn reasoning_effort_matrix_reaches_configured_upstreams() {
    let rows = [
        Destination {
            family: "codex-login",
            model: "gpt-6.2-sol",
            path: NESTED,
            expected: [
                "low", "low", "low", "medium", "high", "xhigh", "max", "max", "max", "", "medium",
            ],
        },
        Destination {
            family: "openai-compatibility",
            model: "gpt-6-luna",
            path: FLAT,
            expected: [
                "none", "low", "low", "medium", "high", "xhigh", "max", "max", "max", "", "",
            ],
        },
        Destination {
            family: "xai",
            model: "grok-4.7",
            path: NESTED,
            expected: [
                "low", "low", "low", "medium", "high", "xhigh", "xhigh", "xhigh", "xhigh", "", "medium",
            ],
        },
        Destination {
            family: "gemini",
            model: "gemini-3.5-flash",
            path: GEMINI,
            expected: [
                "minimal", "minimal", "low", "medium", "high", "high", "high", "high", "high", "", "",
            ],
        },
        Destination {
            family: "claude",
            model: "claude-opus-5-5",
            path: CLAUDE,
            expected: [
                "low", "low", "low", "medium", "high", "xhigh", "max", "max", "max", "", "",
            ],
        },
        Destination {
            family: "openai-compatibility",
            model: "deepseek-flash",
            path: FLAT,
            expected: [
                "none", "minimal", "low", "medium", "high", "xhigh", "max", "max", "max", "", "",
            ],
        },
    ];
    let mut failures = Vec::new();
    for dest in rows {
        check_row(dest, &mut failures).await;
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

async fn check_row(dest: Destination, failures: &mut Vec<String>) {
    let mut ways = vec![
        Way::Suffix,
        Way::Responses,
        Way::Chat,
        Way::Claude,
        Way::Gemini,
        Way::Rule,
    ];
    if dest.family == "openai-compatibility" {
        ways.extend([Way::ChatNested, Way::NestedSuffix]);
    }
    let reply = || Reply::status(400, "application/json", "{}");
    let mut replies = vec![reply(); ways.len() * WORDS.len()];
    if dest.model == "deepseek-flash" {
        replies.insert(WORDS.len(), Reply::status(404, "application/json", "{}"));
    }
    let upstream = StreamUpstream::start(replies).await;
    let (rt, addr, server) = serving(&dest.config(&upstream.url())).await;
    dest.add_login(&rt, &upstream.url());
    crate::install_registry(&rt);
    let client = wreq::Client::new();
    for way in ways {
        for (word, expected) in WORDS.into_iter().zip(dest.expected) {
            let (path, body) = way.request(dest.model, word);
            let mut request = client
                .post(format!("http://{addr}{path}"))
                .bearer_auth("demo-key")
                .json(&body);
            if way == Way::Rule {
                request = request.header("x-test-effort", word);
            }
            let before = upstream.requests();
            let response = request.timeout(Duration::from_secs(15)).send().await.unwrap();
            let answer = response.text().await.unwrap();
            let captured = upstream.captured();
            assert!(captured.len() > before, "{} {way:?} {word}: {answer}", dest.model);
            let sent: Value = serde_json::from_slice(&captured.last().unwrap().body).unwrap();
            if way == Way::NestedSuffix {
                assert_eq!(sent[FLAT], "high", "{sent}");
            }
            let mut expected = expected;
            if word == "auto" && dest.model == "gpt-6-luna" && matches!(way, Way::Suffix | Way::Responses) {
                expected = "medium";
            }
            let actual = dest.sent_path(way).split('.').fold(&sent, |v, k| &v[k]);
            if actual.as_str().map(str::to_ascii_lowercase).as_deref() != (!expected.is_empty()).then_some(expected) {
                failures.push(format!(
                    "{} {way:?} {word} should send {expected:?}: {sent}",
                    dest.model
                ));
            }
        }
    }
    server.abort();
}

#[tokio::test]
async fn configured_gemini_preserves_native_budgets() {
    let upstream = StreamUpstream::start((0..3).map(|_| Reply::status(400, "application/json", "{}"))).await;
    let config = format!(
        "access: {{api-keys: [demo-key]}}\napi-keys:\n  gemini:\n    - {{base-url: '{}', keys: [{{api-key: test-upstream}}], models: [{{name: fixture, thinking: {{min: 1024, max: 8192}}}}]}}\n",
        upstream.url()
    );
    let rt = crate::testing::runtime(&config).await;
    for budget in [512, 0, -1] {
        let body = json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}],
            "generationConfig":{"thinkingConfig":{"thinkingBudget":budget}}});
        let answer =
            super::codex_bootstrap::ask(&rt, ("/v1beta/models/fixture:generateContent", &body.to_string())).await;
        let captured = upstream.captured();
        let sent: Value = serde_json::from_slice(&captured.last().unwrap_or_else(|| panic!("{answer}")).body).unwrap();
        assert_eq!(
            sent["generationConfig"]["thinkingConfig"]["thinkingBudget"], budget,
            "{sent}"
        );
    }
    assert_eq!(upstream.requests(), 3);
}
