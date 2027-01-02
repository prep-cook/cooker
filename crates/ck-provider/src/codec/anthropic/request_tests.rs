//! Replay the canonical requests at the Messages destination fence.
use super::{AnthropicCapability, Budget, Egress};
use crate::codec::{
    Capability, Error, Operation, RequestEgress, RequestFence, Result, document::Document, media::Registry,
    source::Source,
};
use ck_stream::{FRAME_BYTES, Store};
use serde_json::{Value, json};

fn with_document<T>(input: Value, run: impl FnOnce(Document, &mut ck_stream::Writer) -> Result<T>) -> Result<T> {
    let directory = std::env::temp_dir().join(format!("ck-messages-{}", uuid::Uuid::new_v4()));
    let mut config = ck_stream::Config::new(directory.clone());
    config.pool_bytes = Some(8 * FRAME_BYTES);
    config.max_event_bytes = FRAME_BYTES;
    config.header_slots = 4;
    config.workers = 1;
    let mut store = Store::with_clock(config, std::sync::Arc::new(ck_stream::ManualClock::default())).unwrap();
    let result = (|| {
        let mut owner = store.create()?;
        let mut source = Source::new(&mut owner)?;
        let body = serde_json::to_vec(&input).unwrap();
        source.push_bytes(&mut owner, &body)?;
        let doc = Document::parse(&mut owner, source, body.len() as u64)?;
        run(doc, &mut owner)
    })();
    store.shutdown().unwrap();
    std::fs::remove_dir_all(directory).unwrap();
    result
}

fn encode(input: Value, policy: Budget) -> Result<Value> {
    encode_for(input, policy, true)
}

fn encode_for(input: Value, policy: Budget, web_search: bool) -> Result<Value> {
    with_document(input, |mut doc, owner| {
        let messages = doc.required(doc.root(), "messages")?;
        let mut message = doc.node(messages)?.first;
        let mut index = 0;
        while let Some(node) = message {
            message = doc.node(node)?.next;
            crate::codec::chat::request_controls::message(&mut doc, owner, node, index)?;
            index += 1;
        }
        let media = Registry::new(owner)?;
        let capability = AnthropicCapability {
            default_max_tokens: Some(8192),
            allow_missing_max_tokens: false,
            budget: policy,
            count_fragments: false,
            sampling: None,
            web_search,
        };
        let request = crate::codec::OwnedRequest {
            document: doc,
            media,
            operation: Operation::Generate,
        };
        let ready = request
            .fence(|view| RequestFence::default().end(view, &capability))
            .map_err(|refusal| refusal.0)?;
        let lease = Egress {
            destination: capability.destination(),
            upstream_stream: true,
            default_max_tokens: capability.default_max_tokens,
        }
        .encode(&ready.validated(), owner)?;
        let mut bytes = Vec::new();
        while bytes.len() < lease.len() {
            bytes.extend_from_slice(lease.chunk(bytes.len())?);
        }
        Ok(serde_json::from_slice(&bytes).unwrap())
    })
}

fn model(id: &str) -> Budget {
    let support = crate::registry::pinned().lookup(id).unwrap().thinking.clone().unwrap();
    Budget::Supported {
        support: support.into(),
        convert_native_effort: false,
    }
}

#[test]
fn tool_choice_propagates_an_invalid_tools_position() {
    use super::super::request_encode::has_tools;
    with_document(json!({"tools":[]}), |doc, _| {
        assert!(!has_tools(&doc, doc.member(doc.root(), "tools")?)?);
        assert!(matches!(has_tools(&doc, Some(usize::MAX)), Err(Error::Position)));
        Ok(())
    })
    .unwrap();
}

#[test]
fn codex_instructions_and_developer_blocks_precede_the_first_user_turn() {
    let input = json!({"model":"alias","stream":true,"messages":[
        {"role":"developer","content":"Instructions"},
        {"role":"developer","content":[{"type":"text","text":"First"},{"type":"text","text":"Second"}]},
        {"role":"user","content":[{"type":"text","text":"Context"}]},
        {"role":"user","content":[{"type":"text","text":"Question"}]}
    ],"tools":[{"type":"function","function":{"name":"read","description":"Read","strict":false,"parameters":{"type":"object"}}}],
    "tool_choice":"auto","parallel_tool_calls":true,"store":false,"prompt_cache_key":"local",
    "x_ck":{"original_protocol":"responses","thinking":{"include":"auto"},
        "tools":[{"pointer":"/tools/1","declaration":{"type":"web_search","external_web_access":true}}],
        "provider_parameters":{"responses":{"include":["reasoning.encrypted_content"],"text":{"verbosity":"low"}}}}});
    let expected = json!({"model":"alias","stream":true,"max_tokens":8192,
        "system":[{"type":"text","text":"Instructions"},{"type":"text","text":"First"},{"type":"text","text":"Second"}],
        "messages":[{"role":"user","content":[{"type":"text","text":"Context"}]},
                    {"role":"user","content":[{"type":"text","text":"Question"}]}],
        "tools":[{"name":"read","description":"Read","strict":false,"input_schema":{"type":"object"}},
            {"type":"web_search_20250305","name":"web_search"}],
        "tool_choice":{"type":"auto","disable_parallel_tool_use":false}});
    assert_eq!(encode(input, Budget::Unknown).unwrap(), expected);
}

#[test]
fn claude_code_keeps_the_mid_conversation_system_turn_and_native_controls() {
    let messages = json!([
        {"role":"user","content":[{"type":"text","text":"Context"},{"type":"text","text":"Question"}]},
        {"role":"system","content":[{"type":"text","text":"Tools","cache_control":{"type":"ephemeral"}}]}
    ]);
    let system = json!([{"type":"text","text":"First"},
        {"type":"text","text":"Second","cache_control":{"type":"ephemeral"}},
        {"type":"text","text":"Third","cache_control":{"type":"ephemeral"}}]);
    let thinking = json!({"type":"adaptive","display":"omitted"});
    let management = json!({"edits":[{"type":"clear_thinking_20251015","keep":"all"}]});
    let input = json!({"model":"alias","max_tokens":32000,"stream":true,"metadata":{"user_id":"local"},
        "messages":[{"role":"system","content":system},messages[0],messages[1]],
        "tools":[{"type":"function","function":{"name":"read","parameters":{"type":"object"}}}],
        "x_ck":{"original_protocol":"anthropic","thinking":{"native":thinking,"enabled":true,"effort":"high"},
        "provider_parameters":{"anthropic":{"context_management":management}}}});
    let expected = json!({"model":"alias","max_tokens":32000,"stream":true,"metadata":{"user_id":"local"},
        "system":system,"messages":messages,"tools":[{"name":"read","input_schema":{"type":"object"}}],
        "thinking":thinking,"output_config":{"effort":"high"},"context_management":management});
    assert_eq!(encode(input, model("claude-opus-4-7")).unwrap(), expected);
}

#[test]
fn chat_effort_fits_sonnet_45_and_later_instructions_stay_in_order() {
    let body = json!({"model":"claude-sonnet-4-5-20250929","messages":[
        {"role":"system","content":"First"},{"role":"developer","content":"Second"},
        {"role":"user","content":"Question"},{"role":"assistant","content":"Answer"},
        {"role":"developer","content":"Last"}],"stop":"end","max_tokens":4096,"store":true,"metadata":{"client":"local"},
        "x_ck":{"original_protocol":"chat","thinking":{"effort":"high"}}});
    let expected = json!({"model":"claude-sonnet-4-5-20250929","stream":true,"max_tokens":4096,
        "system":[{"type":"text","text":"First"},{"type":"text","text":"Second"}],
        "messages":[{"role":"user","content":"Question"},{"role":"assistant","content":"Answer"},{"role":"user","content":"Last"}],
        "stop_sequences":["end"],"thinking":{"type":"enabled","budget_tokens":4095}});
    assert_eq!(encode(body, Budget::Unknown).unwrap(), expected);
}

#[test]
fn effort_respects_minimum_budgets_and_snaps_on_hybrid_models() {
    let mut input = json!({"model":"alias","messages":[{"role":"user","content":"Hello"}],
        "x_ck":{"original_protocol":"chat","thinking":{"effort":"minimal"}}});
    let manual = model("claude-sonnet-4-5-20250929");
    let out = encode(input.clone(), manual).unwrap();
    assert_eq!(out["thinking"], json!({"type":"enabled","budget_tokens":1024}));
    assert!(out.get("output_config").is_none());
    input["x_ck"]["thinking"] = json!({"enabled":true,"budget_tokens":2048});
    let out = encode(input.clone(), model("claude-opus-4-7")).unwrap();
    assert_eq!(out["thinking"], json!({"type":"adaptive"}));
    assert_eq!(out["output_config"], json!({"effort":"medium"}));
    input["x_ck"]["thinking"] = json!({"native":{"effort":"xhigh"}});
    let out = encode(input, model("claude-sonnet-4-6")).unwrap();
    assert_eq!(out["thinking"], json!({"type":"adaptive"}));
    assert_eq!(out["output_config"], json!({"effort":"high"}));
}

#[test]
fn omit_foreign_reasoning_without_dropping_calls_or_their_results() {
    let input = json!({"model":"alias","messages":[{"role":"user","content":"Question"},
        {"role":"assistant","content":[{"type":"reasoning_summary","text":"foreign"},{"type":"encrypted","replay_index":0}]},
        {"role":"assistant","content":[{"type":"reasoning","text":"foreign"}],
            "tool_calls":[{"id":"a","type":"function","arguments_format":"json","function":{"name":"read","arguments":{}}}]},
        {"role":"tool","tool_call_id":"a","content":"done"}],
        "x_ck":{"original_protocol":"responses","replay":[{"message_index":1,"block_index":1,"kind":"responses_encrypted","signature":"foreign"}]}});
    let out = encode(input.clone(), Budget::Unknown).unwrap();
    assert_eq!(
        out["messages"],
        json!([{"role":"user","content":"Question"},
        {"role":"assistant","content":[{"type":"tool_use","name":"read","id":"a","input":{}}]},
        {"role":"user","content":[{"type":"tool_result","tool_use_id":"a","content":"done"}]}])
    );
    let mut unmatched = input;
    unmatched["messages"][3]["tool_call_id"] = json!("other");
    assert!(matches!(encode(unmatched, Budget::Unknown), Err(Error::Schema)));
}

/// The thinking after a left-out search goes too, and does not hide the result behind an instruction.
#[test]
fn omit_thinking_after_a_search_and_keep_the_result_first() {
    let out = encode(json!({"model":"alias","messages":[{"role":"user","content":"Question"},
        {"role":"assistant","content":[{"type":"reasoning","text":"before"}],
            "tool_calls":[{"id":"a","type":"function","arguments_format":"json","function":{"name":"read","arguments":{}}}]},
        {"role":"assistant","content":[{"type":"opaque","protocol":"responses","value":{"type":"web_search_call","status":"completed"}}]},
        {"role":"assistant","content":[{"type":"reasoning","text":"after"}]},
        {"role":"developer","content":"be brief"},
        {"role":"tool","tool_call_id":"a","content":"done"}],
        "x_ck":{"original_protocol":"responses","replay":[
            {"message_index":1,"block_index":0,"kind":"anthropic","signature":"one"},
            {"message_index":3,"block_index":0,"kind":"anthropic","signature":"two"}]}}), Budget::Unknown).unwrap();
    assert_eq!(
        out["messages"],
        json!([{"role":"user","content":"Question"},
        {"role":"assistant","content":[{"type":"thinking","thinking":"before","signature":"one"},
            {"type":"tool_use","name":"read","id":"a","input":{}}]},
        {"role":"user","content":[{"type":"tool_result","tool_use_id":"a","content":"done"},
            {"type":"text","text":"be brief"}]}])
    );
}

#[test]
fn forced_tools_must_exist_and_cannot_force_manual_thinking() {
    let mut body = json!({"model":"alias","messages":[{"role":"user","content":"Question"}],
        "tools":[{"type":"function","function":{"name":"read","parameters":{"type":"object"}}}],
        "tool_choice":{"type":"function","function":{"name":"read"}},"x_ck":{"original_protocol":"responses"}});
    let manual = model("claude-sonnet-4-5-20250929");
    assert_eq!(
        encode(body.clone(), manual.clone()).unwrap()["tool_choice"],
        json!({"type":"tool","name":"read"})
    );
    body["x_ck"]["thinking"] = json!({"effort":"medium"});
    assert!(matches!(encode(body.clone(), manual.clone()), Err(Error::Unsupported)));
    body["tool_choice"] = json!({"type":"web_search"});
    assert!(matches!(encode(body.clone(), manual.clone()), Err(Error::Unsupported)));
    body["tool_choice"] = json!({"type":"function","function":{"name":"missing"}});
    assert!(matches!(encode(body, manual), Err(Error::Schema)));
}

#[test]
fn hosted_only_requests_omit_optional_choice_but_cannot_force_it() {
    let mut body = json!({"model":"alias","messages":[{"role":"user","content":"Question"}],
        "tools":[],"tool_choice":"auto","parallel_tool_calls":true,
        "x_ck":{"original_protocol":"responses","tools":[{"declaration":{"type":"web_search","external_web_access":false}}]}});
    let out = encode(body.clone(), Budget::Unknown).unwrap();
    assert_eq!(
        out,
        json!({"model":"alias","messages":[{"role":"user","content":"Question"}],"max_tokens":8192,"stream":true})
    );
    body["tool_choice"] = json!("required");
    assert!(matches!(encode(body, Budget::Unknown), Err(Error::Schema)));
}

#[test]
fn a_none_tool_choice_carries_no_parallel_flag() {
    let input = json!({"model":"alias","messages":[{"role":"user","content":"Question"}],
        "tools":[{"type":"function","function":{"name":"read","parameters":{"type":"object"}}}],
        "tool_choice":"none","parallel_tool_calls":false,
        "x_ck":{"original_protocol":"chat"}});
    let out = encode(input, Budget::Unknown).unwrap();
    assert_eq!(out["tool_choice"], json!({"type":"none"}));
}

#[test]
fn translated_format_keeps_the_schema_without_openai_wrappers() {
    let schema = json!({"type":"object","properties":{},"additionalProperties":false});
    let input = json!({"model":"claude-opus-4-7","messages":[{"role":"user","content":"Question"}],
        "response_format":{"type":"json_schema","json_schema":{"schema":schema,"name":"result","strict":true}},
        "x_ck":{"original_protocol":"responses","thinking":{"effort":"medium","include":"auto"}}});
    let out = encode(input, model("claude-opus-4-7")).unwrap();
    assert_eq!(
        out["output_config"],
        json!({"format":{"type":"json_schema","schema":schema},"effort":"medium"})
    );
    assert_eq!(out["thinking"], json!({"type":"adaptive"}));
}

#[test]
fn an_allow_list_keeps_only_the_client_tools_it_names() {
    use super::super::request_tools::{client_tools, write};
    let function = |i| json!({"type":"function","function":{"name":format!("f{i}")}});
    let input = json!({
        "messages": [],
        "x_ck": {"original_protocol":"responses","tools":[{"pointer":"/tools/0","declaration":{"type":"custom","name":"patch"}}]},
        "tools": (0..80).map(function).collect::<Vec<_>>(),
        "tool_choice": {"type":"allowed_tools","mode":"auto","tools":[{"type":"function","name":"f7"},{"type":"custom","name":"patch"}]},
    });
    with_document(input, |doc, owner| {
        let tools = client_tools(&doc)?;
        let lease = crate::codec::encode::scratch(owner, |e| {
            e.bytes(b"{\"_\":0")?;
            write(&doc, &tools, None, e)?;
            e.bytes(b"}")
        })?;
        let mut bytes = Vec::new();
        while bytes.len() < lease.len() {
            bytes.extend_from_slice(lease.chunk(bytes.len())?);
        }
        let out: Value = serde_json::from_slice(&bytes).unwrap();
        let names: Vec<_> = out["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].clone())
            .collect();
        assert_eq!(names, ["patch", "f7"]);
        Ok(())
    })
    .unwrap();
}

#[test]
fn an_allow_list_names_tools_by_namespace_and_kind() {
    use super::super::request_tools::{choice, client_tools};
    let search = json!({"type":"function","name":"search"});
    let choose = |entry: Value| {
        let input = json!({
            "messages": [],
            "x_ck": {"original_protocol":"responses","tools":[
                {"pointer":"/tools/0","declaration":{"type":"namespace","name":"docs","tools":[search]}}]},
            "tools": [{"type":"function","function":{"name":"search"}}],
            "tool_choice": {"type":"allowed_tools","mode":"auto","tools":[entry]},
        });
        with_document(input, |doc, _| {
            let tools = client_tools(&doc)?;
            let (_, names) = choice(&doc, doc.required(doc.root(), "tool_choice")?, &tools, false)?;
            Ok(names.into_iter().map(|tool| tool.wire().to_owned()).collect::<Vec<_>>())
        })
    };
    assert_eq!(choose(search.clone()).unwrap(), ["search"]);
    let nested = json!({"type":"function","namespace":"docs","name":"search"});
    assert_eq!(choose(nested).unwrap(), ["docs__search"]);
    for entry in [
        json!({"type":"custom","name":"search"}),
        json!({"type":"function","namespace":"mail","name":"search"}),
    ] {
        assert!(matches!(choose(entry), Err(Error::Schema)));
    }
}

#[test]
fn web_search_limits_and_thinking_follow_the_messages_contract() {
    let mut body = json!({"model":"alias","messages":[{"role":"user","content":"Question"}],
        "tools":[],"tool_choice":{"type":"web_search"},
        "x_ck":{"original_protocol":"responses","tools":[{"declaration":{"type":"web_search"}}]}});
    for options in [
        json!({"max_uses":0}),
        json!({"filters":{"allowed_domains":["example.test"],"blocked_domains":["example.org"]}}),
    ] {
        let mut invalid = body.clone();
        invalid["x_ck"]["tools"][0]["declaration"]
            .as_object_mut()
            .unwrap()
            .extend(options.as_object().unwrap().clone());
        assert!(matches!(encode(invalid, Budget::Unknown), Err(Error::Schema)));
    }
    body["x_ck"]["thinking"] = json!({"effort":"medium"});
    assert!(matches!(
        encode(body, model("claude-sonnet-4-5-20250929")),
        Err(Error::Unsupported)
    ));
}

#[test]
fn live_web_search_optional_and_forced_choices() {
    let mut body = json!({"model":"alias","messages":[{"role":"user","content":"Question"}],
        "tools":[],"tool_choice":"auto","parallel_tool_calls":true,
        "x_ck":{"original_protocol":"responses","tools":[{"declaration":{"type":"web_search"}}]}});
    let sent = encode(body.clone(), Budget::Unknown).unwrap();
    assert_eq!(
        sent["tools"],
        json!([{"type":"web_search_20250305","name":"web_search"}])
    );
    assert_eq!(
        sent["tool_choice"],
        json!({"type":"auto","disable_parallel_tool_use":false})
    );
    let dropped = encode_for(body.clone(), Budget::Unknown, false).unwrap();
    assert!(dropped.get("tools").is_none());
    assert!(dropped.get("tool_choice").is_none());
    body["tool_choice"] = json!("required");
    assert!(matches!(
        encode_for(body.clone(), Budget::Unknown, false),
        Err(Error::Schema)
    ));
    body["tool_choice"] = json!({"type":"web_search"});
    assert!(matches!(
        encode_for(body, Budget::Unknown, false),
        Err(Error::Unsupported)
    ));
}

#[test]
fn web_search_allow_list_distinguishes_function_from_hosted_tool() {
    let hosted = json!({"type":"web_search"});
    let function = json!({"type":"function","name":"web_search"});
    let mut body = json!({"model":"alias","messages":[{"role":"user","content":"Question"}],
        "tools":[{"type":"function","function":{"name":"web_search","parameters":{"type":"object"}}}],
        "x_ck":{"original_protocol":"responses","tools":[{"pointer":"/tools/1","declaration":hosted}]},
        "tool_choice":{"type":"allowed_tools","mode":"required","tools":[function]}});
    let sent = encode(body.clone(), Budget::Unknown).unwrap();
    assert_eq!(
        sent["tools"],
        json!([{"name":"web_search","input_schema":{"type":"object"}}])
    );
    assert_eq!(sent["tool_choice"], json!({"type":"tool","name":"web_search"}));
    body["tool_choice"]["tools"] = json!([hosted]);
    let sent = encode(body.clone(), Budget::Unknown).unwrap();
    assert_eq!(
        sent["tools"],
        json!([{"type":"web_search_20250305","name":"web_search"}])
    );
    assert_eq!(sent["tool_choice"], json!({"type":"tool","name":"web_search"}));
    body["tool_choice"]["tools"] = json!([hosted, function]);
    assert!(matches!(encode(body.clone(), Budget::Unknown), Err(Error::Unsupported)));
    body["tool_choice"] = json!("auto");
    assert!(matches!(encode(body, Budget::Unknown), Err(Error::Unsupported)));
}

#[test]
fn web_search_domains_must_be_arrays_of_strings() {
    for filter in [
        json!({"filters":{"allowed_domains":"example.test"}}),
        json!({"filters":{"blocked_domains":["example.test",null]}}),
        json!({"excludeDomains":false}),
        json!({"exclude_domains":[1]}),
        json!({"excludeDomains":[],"exclude_domains":[false]}),
    ] {
        let mut tool = filter;
        tool["type"] = json!("web_search");
        let body = json!({"model":"alias","messages":[{"role":"user","content":"Question"}],
            "tools":[],"x_ck":{"original_protocol":"responses","tools":[{"declaration":tool}]}});
        assert!(matches!(encode(body, Budget::Unknown), Err(Error::Schema)), "{tool}");
    }
}

#[test]
fn web_search_checks_later_filters() {
    let body = json!({"model":"alias","messages":[{"role":"user","content":"Question"}],
    "tools":[],"x_ck":{"original_protocol":"responses","tools":[
        {"declaration":{"type":"web_search"}},
        {"declaration":{"type":"web_search_preview","filters":{"allowed_domains":"example.test"}}}
    ]}});
    assert!(matches!(encode(body, Budget::Unknown), Err(Error::Schema)));
}
