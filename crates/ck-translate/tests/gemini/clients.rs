//! Requests as Codex CLI, Claude Code and a Chat client send them, shortened, reach Gemini.
use super::{bytes, identity, semantic::Mapped};
use ck_provider::codec::{self, Operation, RequestEgress, RequestIngress, event::Direction};
use ck_translate::{anthropic, chat, responses};
use serde_json::{Value, json};

const MARKER: &str = "skip_thought_signature_validator";

fn encode(mut m: Mapped, mut ingress: impl RequestIngress, input: &Value) -> codec::Result<Value> {
    ingress.advance(&mut m.writer, &serde_json::to_vec(input).unwrap())?;
    let ready = ingress.finish(&mut m.writer, &ck_provider::codec::gemini::request::GeminiCapability)?;
    let output = ck_provider::codec::gemini::request::Egress {
        destination: "gemini",
        upstream_stream: true,
    }
    .encode(&ready, &mut m.writer)?;
    Ok(serde_json::from_slice(&bytes(&output)).unwrap())
}
macro_rules! from {
    ($name:ident, $module:ident) => {
        pub(super) fn $name(input: &Value) -> codec::Result<Value> {
            let mut m = Mapped::new();
            let ingress = $module::request::Ingress::new(
                &mut m.writer,
                &m.store,
                identity(Direction::Request),
                Operation::Generate,
                1024 * 1024,
            )?;
            encode(m, ingress, input)
        }
    };
}
from!(codex, responses);
from!(claude, anthropic);
from!(openai, chat);

fn text(value: &str) -> Value {
    json!({"type":"input_text","text":value})
}

#[test]
fn codex_cli_request_reaches_gemini() {
    let schema =
        json!({"type":"object","properties":{"cmd":{"type":"string"}},"required":["cmd"],"additionalProperties":false});
    let input = json!({
        "model":"gm-model",
        "instructions":"You are Codex.",
        "input":[
            {"type":"message","role":"developer","content":[text("<permissions instructions>")]},
            {"type":"message","role":"user","content":[text("<environment_context>"), text("say hi")]},
            {"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"Run it."}],"content":null,"encrypted_content":"gAAAforeign"},
            {"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"ls\"}","call_id":"call_1"},
            {"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"pwd\"}","call_id":"call_2"},
            {"type":"message","role":"developer","content":[text("Approved command prefix saved")]},
            {"type":"function_call_output","call_id":"call_1","output":"a.txt"},
            {"type":"function_call_output","call_id":"call_2","output":[text("/w"), {"type":"input_image","image_url":"data:image/png;base64,aGk="}]},
            {"type":"message","role":"developer","content":[text("Be brief.")]}
        ],
        "tools":[
            {"type":"function","name":"exec_command","description":"Runs a command","strict":false,"parameters":schema},
            {"type":"web_search","external_web_access":false}
        ],
        "tool_choice":"auto",
        "parallel_tool_calls":false,
        "reasoning":{"effort":"high","summary":"auto"},
        "text":{"verbosity":"low"},
        "store":false,
        "stream":true,
        "include":["reasoning.encrypted_content"],
        "prompt_cache_key":"cache",
        "client_metadata":{"x-codex-installation-id":"id"}
    });
    let call = |id: &str, cmd: &str| json!({"functionCall":{"name":"exec_command","id":id,"args":{"cmd":cmd}}});
    let mut first = call("call_1", "ls");
    first["thoughtSignature"] = MARKER.into();
    assert_eq!(
        codex(&input).unwrap(),
        json!({
            "contents":[
                {"role":"user","parts":[{"text":"<environment_context>"},{"text":"say hi"}]},
                {"role":"model","parts":[first, call("call_2", "pwd")]},
                {"role":"user","parts":[
                    {"functionResponse":{"name":"exec_command","id":"call_1","response":{"result":"a.txt"}}},
                    {"functionResponse":{"name":"exec_command","id":"call_2","response":{"result":"/w"}}},
                    {"inlineData":{"data":"aGk=","mimeType":"image/png"}}
                ]},
                {"role":"user","parts":[{"text":"Approved command prefix saved"}]},
                {"role":"user","parts":[{"text":"Be brief."}]}
            ],
            "systemInstruction":{"parts":[{"text":"You are Codex."},{"text":"<permissions instructions>"}]},
            "generationConfig":{"thinkingConfig":{"thinkingLevel":"high","includeThoughts":true}},
            "tools":[{"functionDeclarations":[{"name":"exec_command","description":"Runs a command","parametersJsonSchema":schema}]}],
            "toolConfig":{"functionCallingConfig":{"mode":"AUTO"}}
        })
    );
}

// The captured session also has a `system` message after the first user turn, which the client
// ingress refuses for every destination; the Chat request below covers a later system message.
#[test]
fn claude_code_request_reaches_gemini() {
    let schema = json!({"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","properties":{"prompt":{"type":"string"}},"additionalProperties":false});
    let cache = json!({"type":"ephemeral"});
    let input = json!({
        "model":"gm-model",
        "messages":[
            {"role":"user","content":[{"type":"text","text":"<system-reminder>"},{"type":"text","text":"say hi"}]},
            {"role":"assistant","content":[
                {"type":"thinking","thinking":"fake thinking","signature":""},
                {"type":"thinking","thinking":"","signature":""},
                {"type":"tool_use","id":"call_1","name":"Agent","input":{"prompt":"x"}}
            ]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_1","content":"InputValidationError","is_error":true,"cache_control":cache}]}
        ],
        "system":[
            {"type":"text","text":"x-anthropic-billing-header: cc_version=2.1.357"},
            {"type":"text","text":"You are a Claude agent.","cache_control":cache}
        ],
        "tools":[
            {"name":"Agent","description":"Launch an agent","input_schema":schema},
            {"type":"web_search_20250305","name":"web_search","max_uses":8},
            {"type":"tool_search_tool_regex_20251119","name":"tool_search_tool_regex"}
        ],
        "metadata":{"user_id":"u"},
        "max_tokens":32000,
        "thinking":{"type":"adaptive","display":"omitted"},
        "context_management":{"edits":[{"type":"clear_thinking_20251015","keep":"all"}]},
        "output_config":{"effort":"high"},
        "stream":true
    });
    assert_eq!(
        claude(&input).unwrap(),
        json!({
            "contents":[
                {"role":"user","parts":[{"text":"<system-reminder>"},{"text":"say hi"}]},
                {"role":"model","parts":[{"functionCall":{"name":"Agent","id":"call_1","args":{"prompt":"x"}},"thoughtSignature":MARKER}]},
                {"role":"user","parts":[{"functionResponse":{"name":"Agent","id":"call_1","response":{"error":"InputValidationError"}}}]}
            ],
            "systemInstruction":{"parts":[{"text":"You are a Claude agent."}]},
            "generationConfig":{"maxOutputTokens":32000,"thinkingConfig":{"thinkingLevel":"high"}},
            "tools":[{"functionDeclarations":[{"name":"Agent","description":"Launch an agent","parametersJsonSchema":schema}]}]
        })
    );
}

#[test]
fn chat_request_with_system_and_developer_messages_reaches_gemini() {
    let input = json!({
        "model":"gm-model",
        "messages":[
            {"role":"system","content":"one"},
            {"role":"developer","content":"two"},
            {"role":"user","content":"weather?"},
            {"role":"assistant","content":null,"reasoning_content":"think","tool_calls":[{"id":"c","type":"function","function":{"name":"get_weather","arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"c","content":"sunny"},
            {"role":"system","content":"three"}
        ],
        "tools":[{"type":"function","function":{"name":"get_weather","strict":true}}],
        "tool_choice":{"type":"function","function":{"name":"get_weather"}},
        "presence_penalty":0.0,
        "frequency_penalty":0.5,
        "parallel_tool_calls":false,
        "store":true,
        "service_tier":"auto",
        "logit_bias":{}
    });
    assert_eq!(
        openai(&input).unwrap(),
        json!({
            "contents":[
                {"role":"user","parts":[{"text":"weather?"}]},
                {"role":"model","parts":[{"functionCall":{"name":"get_weather","id":"c","args":{}},"thoughtSignature":MARKER}]},
                {"role":"user","parts":[{"functionResponse":{"name":"get_weather","id":"c","response":{"result":"sunny"}}}]},
                {"role":"user","parts":[{"text":"three"}]}
            ],
            "systemInstruction":{"parts":[{"text":"one"},{"text":"two"}]},
            "generationConfig":{"frequencyPenalty":0.5},
            "tools":[{"functionDeclarations":[{"name":"get_weather"}]}],
            "toolConfig":{"functionCallingConfig":{"mode":"ANY","allowedFunctionNames":["get_weather"]}}
        })
    );
}

/// Gemini 3 refuses a turn whose first call has no signature, so that call of every translated
/// turn carries Google's marker, and a parallel call behind it none.
#[test]
fn the_first_translated_call_of_every_turn_carries_the_signature_marker() {
    let calls = |ids: &[&str]| {
        let calls: Vec<Value> = ids
            .iter()
            .map(|id| json!({"id":id,"type":"function","function":{"name":"f","arguments":"{}"}}))
            .collect();
        json!({"role":"assistant","content":null,"tool_calls":calls})
    };
    let result = |id: &str| json!({"role":"tool","tool_call_id":id,"content":"ok"});
    let input = json!({"model":"m","messages":[
        {"role":"user","content":"go"},
        calls(&["a"]),
        result("a"),
        calls(&["b", "c"]),
        result("b"),
        result("c")
    ]});
    let out = openai(&input).unwrap();
    let signatures: Vec<&Value> = out["contents"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|turn| turn["parts"].as_array().unwrap())
        .filter(|part| part.get("functionCall").is_some())
        .map(|part| &part["thoughtSignature"])
        .collect();
    assert_eq!(json!(signatures), json!([MARKER, MARKER, null]), "{out}");
}

/// A forced hosted or unknown tool is refused.
#[test]
fn tools_gemini_cannot_honour_are_refused() {
    let input = |tools: Value, choice: Value| json!({"model":"m","input":"hi","tools":tools,"tool_choice":choice});
    let search = json!({"type":"web_search"});
    let function = json!({"type":"function","name":"f","parameters":{}});
    for (tools, choice) in [
        (json!([search, function]), json!({"type":"web_search"})),
        (json!([search]), json!("required")),
        (json!([function]), json!({"type":"function","name":"g"})),
        (json!([function]), json!({"type":"custom","name":"f"})),
        (
            json!([{"type":"namespace","name":"n","tools":[function]}]),
            json!({"type":"function","name":"f"}),
        ),
        (json!([{"type":"local_shell"}]), json!("auto")),
    ] {
        let result = codex(&input(tools, choice.clone()));
        assert!(matches!(result, Err(codec::Error::Unsupported)), "{choice}: {result:?}");
    }
    let forced = json!({"model":"m","max_tokens":1,"messages":[{"role":"user","content":"x"}],
        "tools":[{"type":"web_search_20250305","name":"web_search"}],"tool_choice":{"type":"tool","name":"web_search"}});
    assert!(matches!(claude(&forced), Err(codec::Error::Unsupported)));
    let only = codex(&input(json!([search]), json!("auto"))).unwrap();
    assert_eq!(
        only,
        json!({"tools":[{"googleSearch":{}}],"contents":[{"role":"user","parts":[{"text":"hi"}]}]})
    );
    let allowed = json!({"type":"allowed_tools","mode":"required","tools":[{"type":"function","name":"f"}]});
    let out = codex(&input(json!([function]), allowed)).unwrap();
    assert_eq!(
        out["toolConfig"],
        json!({"functionCallingConfig":{"mode":"ANY","allowedFunctionNames":["f"]}})
    );
}

/// A choice names a namespace's or custom tool by the function name it is sent under, which no
/// other tool has.
#[test]
fn a_choice_names_the_function_a_client_tool_is_sent_as() {
    let forced = |choice: Value| {
        let function = |name: &str| json!({"type":"function","name":name,"parameters":{"type":"object"}});
        let input = json!({"model":"m","input":"hi","tool_choice":choice,"tools":[
            {"type":"namespace","name":"n","tools":[function("f"), {"type":"custom","name":"c"}]},
            function("n__f"),
            {"type":"custom","name":"notes"}
        ]});
        let out = codex(&input).unwrap();
        let names: Vec<&Value> = out["tools"][0]["functionDeclarations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| &tool["name"])
            .collect();
        assert_eq!(names, ["n__f_2", "n__c", "n__f", "notes"]);
        out["toolConfig"]["functionCallingConfig"].clone()
    };
    let any = |names: &[&str]| json!({"mode":"ANY","allowedFunctionNames":names});
    let namespaced = json!({"type":"function","namespace":"n","name":"f"});
    let custom = json!({"type":"custom","name":"notes"});
    assert_eq!(forced(namespaced.clone()), any(&["n__f_2"]));
    assert_eq!(forced(json!({"type":"function","name":"n__f"})), any(&["n__f"]));
    assert_eq!(forced(custom.clone()), any(&["notes"]));
    assert_eq!(
        forced(json!({"type":"allowed_tools","mode":"required","tools":[namespaced, custom]})),
        any(&["n__f_2", "notes"])
    );
    assert_eq!(forced(json!("required")), json!({"mode":"ANY"}));
}

/// `additional_tools` items declare tools too; the item itself is no turn. Plain functions alone
/// go out as they always did.
#[test]
fn additional_tools_are_declared_beside_the_others() {
    let input =
        |items: Value| json!({"model":"m","input":items,"tools":[{"type":"function","name":"f","description":null}]});
    let hi = json!({"type":"message","role":"user","content":[text("hi")]});
    let more =
        json!({"type":"additional_tools","tools":[{"type":"function","name":"g","parameters":{"type":"object"}}]});
    let plain = codex(&input(json!([hi]))).unwrap();
    assert_eq!(plain["tools"], json!([{"functionDeclarations":[{"name":"f"}]}]));
    let out = codex(&input(json!([more, hi]))).unwrap();
    assert_eq!(out["contents"], plain["contents"]);
    assert_eq!(out["tools"][0]["functionDeclarations"][1]["name"], "g", "{out}");
    let alone = codex(&json!({"model":"m","input":[more, hi]})).unwrap();
    assert_eq!(alone["contents"], plain["contents"]);
    assert_eq!(alone["tools"][0]["functionDeclarations"][0]["name"], "g", "{alone}");
}

/// A search Codex ran at its own provider is left out of the history, so the conversation goes
/// on at Gemini. Other hosted tools' items are still refused.
#[test]
fn a_hosted_search_of_the_history_is_left_out() {
    let input = |hosted: &str| {
        let item = json!({"type":hosted,"id":"ws_1","status":"completed"});
        json!({"model":"m","input":[
            {"type":"message","role":"user","content":[text("x")]},
            item,
            {"type":"function_call","call_id":"c","name":"f","arguments":"{}"},
            item,
            {"type":"function_call_output","call_id":"c","output":"ok"}
        ]})
    };
    assert_eq!(
        codex(&input("web_search_call")).unwrap()["contents"],
        json!([
            {"role":"user","parts":[{"text":"x"}]},
            {"role":"model","parts":[{"functionCall":{"name":"f","id":"c","args":{}},"thoughtSignature":MARKER}]},
            {"role":"user","parts":[{"functionResponse":{"name":"f","id":"c","response":{"result":"ok"}}}]}
        ])
    );
    let refused = codex(&input("file_search_call"));
    assert!(matches!(refused, Err(codec::Error::Unsupported)), "{refused:?}");
}

/// A result's non-text block, a tool reference here, is passed as its JSON text.
#[test]
fn tool_result_blocks_without_a_gemini_form_are_passed_as_json_text() {
    let input = json!({"model":"m","max_tokens":1,"messages":[
        {"role":"user","content":"x"},
        {"role":"assistant","content":[{"type":"tool_use","id":"c","name":"ToolSearch","input":{}}]},
        {"role":"user","content":[{"type":"tool_result","tool_use_id":"c","content":[{"type":"tool_reference","tool_name":"Read"}]}]}
    ]});
    let out = claude(&input).unwrap();
    let result = out["contents"][2]["parts"][0]["functionResponse"]["response"]["result"]
        .as_str()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(result).unwrap(),
        json!({"type":"tool_reference","tool_name":"Read"})
    );
}

/// An empty reasoning item between a call and its output ends no turn and is not sent.
#[test]
fn empty_reasoning_item_keeps_the_call_answered() {
    let input = json!({"model":"m","input":[
        {"type":"message","role":"user","content":[text("x")]},
        {"type":"function_call","call_id":"c","name":"f","arguments":"{}"},
        {"type":"reasoning","summary":[]},
        {"type":"function_call_output","call_id":"c","output":"ok"}
    ]});
    assert_eq!(
        codex(&input).unwrap()["contents"],
        json!([
            {"role":"user","parts":[{"text":"x"}]},
            {"role":"model","parts":[{"functionCall":{"name":"f","id":"c","args":{}},"thoughtSignature":MARKER}]},
            {"role":"user","parts":[{"functionResponse":{"name":"f","id":"c","response":{"result":"ok"}}}]}
        ])
    );
}

/// Images of parallel results stay with their own response, inside it for Gemini 3.
#[test]
fn parallel_result_images_stay_with_their_response() {
    let input = |model: &str| {
        let call = |id: &str| json!({"type":"function_call","call_id":id,"name":"f","arguments":"{}"});
        let output = |id: &str, data: &str| {
            json!({"type":"function_call_output","call_id":id,
                "output":[{"type":"input_image","image_url":format!("data:image/png;base64,{data}")}]})
        };
        json!({"model":model,"input":[call("a"), call("b"), output("b", "Yg=="), output("a", "YQ==")]})
    };
    let response = |id: &str| json!({"functionResponse":{"name":"f","id":id,"response":{"result":""}}});
    let image = |data: &str| json!({"inlineData":{"data":data,"mimeType":"image/png"}});
    assert_eq!(
        codex(&input("gemini-2.5-pro")).unwrap()["contents"][1]["parts"],
        json!([response("a"), image("YQ=="), response("b"), image("Yg==")])
    );
    let nested = |id: &str, data: &str| {
        let mut part = response(id);
        part["functionResponse"]["parts"] = json!([image(data)]);
        part
    };
    assert_eq!(
        codex(&input("gemini-3-pro-preview")).unwrap()["contents"][1]["parts"],
        json!([nested("a", "YQ=="), nested("b", "Yg==")])
    );
}

/// A forced MCP tool does not select the function that shares its name.
#[test]
fn forced_mcp_tool_is_not_a_function_of_that_name() {
    let input = json!({"model":"m","input":"hi",
        "tools":[{"type":"mcp","server_label":"s"},{"type":"function","name":"f","parameters":{}}],
        "tool_choice":{"type":"mcp","server_label":"s","name":"f"}});
    let result = codex(&input);
    assert!(matches!(result, Err(codec::Error::Unsupported)), "{result:?}");
}

/// A choice Gemini has no mode for is refused by the check, before anything is encoded.
#[test]
fn malformed_tool_choice_is_refused_at_the_check() {
    let mut m = Mapped::new();
    let mut ingress = responses::request::Ingress::new(
        &mut m.writer,
        &m.store,
        identity(Direction::Request),
        Operation::Generate,
        1024 * 1024,
    )
    .unwrap();
    ingress
        .advance(&mut m.writer, br#"{"model":"m","input":"hi","tool_choice":"bogus"}"#)
        .unwrap();
    let checked = ingress.finish(&mut m.writer, &ck_provider::codec::gemini::request::GeminiCapability);
    assert!(matches!(checked.map(drop), Err(codec::Error::Unsupported)));
}

/// The billing line is Claude Code's; another client's text of that shape is its own.
#[test]
fn only_a_claude_client_loses_the_billing_line() {
    let line = "x-anthropic-billing-header: explain this term";
    let chat = json!({"model":"m","messages":[
        {"role":"system","content":[{"type":"text","text":line}]},
        {"role":"user","content":"x"}
    ]});
    assert_eq!(
        openai(&chat).unwrap()["systemInstruction"]["parts"],
        json!([{"text":line}])
    );
}

#[test]
fn only_a_model_turn_gets_a_replayed_message_signature() {
    // Protobuf field 2 holding field 1, the form of a Gemini thought signature.
    let content = json!([text("hi")]);
    let message = |role: &str| json!({"type":"message","role":role,"content":content,"encrypted_content":"EgMKAQE="});
    let input = json!({"model":"gm-model",
        "input":[message("developer"), message("user"), message("developer")]});
    let got = codex(&input).unwrap().to_string();
    assert!(!got.contains("thoughtSignature"), "{got}");
}

#[test]
fn gemini_search_declarations_and_restrictions() {
    let tools = json!([{"googleSearch":{}}]);
    let responses = |tool: Value| codex(&json!({"model":"m","input":"hi","tools":[tool]})).unwrap();
    for kind in [
        "web_search",
        "web_search_preview",
        "web_search_preview_2025_03_11",
        "web_search_2025_08_26",
    ] {
        let sent = responses(
            json!({"type":kind,"search_context_size":"high","user_location":{"type":"approximate","city":"Paris"}}),
        );
        assert_eq!(sent["tools"], tools);
    }
    for restricted in [
        json!({"external_web_access":false}),
        json!({"filters":{"allowed_domains":["example.invalid"]}}),
        json!({"filters":{"blocked_domains":["example.invalid"]}}),
    ] {
        let mut tool = restricted;
        tool["type"] = json!("web_search");
        assert!(responses(tool).get("tools").is_none());
    }
    let chat = json!({"model":"m","messages":[{"role":"user","content":"hello"}],"web_search_options":{},"tool_choice":"none"});
    assert!(openai(&chat).unwrap().get("tools").is_none());
    let mut request = json!({"model":"m","max_tokens":8,"messages":[{"role":"user","content":"hi"}],"tools":[{"type":"web_search_20250305","name":"web_search","blocked_domains":["example.invalid"]}]});
    assert!(claude(&request).unwrap().get("tools").is_none());
    request["tools"][0]["blocked_domains"] = json!([]);
    assert_eq!(claude(&request).unwrap()["tools"], tools);
}
