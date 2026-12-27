//! Schemas that would cost gigabytes of memory, minutes of a worker or the process itself
//! without the cleaner's limits.

use ck_provider::format::Format;
use ck_provider::gemini_schema as gs;
use ck_provider::xlate::{RequestCtx, translate_request};
use serde_json::{Value, json};

/// What a schema past the limits becomes.
const TYPED: &[u8] = br#"{"type":"object"}"#;

fn parsed(out: &[u8]) -> Value {
    serde_json::from_slice(out).expect("cleaned JSON")
}

/// Cleans the only schema of a request.
fn for_gemini(schema: &[u8]) -> Vec<u8> {
    gs::for_gemini(schema, &mut gs::SchemaWork::default())
}

/// Runs `f` on a stack the size of an async worker's.
fn on_worker_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap()
}

/// `levels` objects, each the property `a` of the one above.
fn nested(levels: usize) -> String {
    r#"{"type":"object","properties":{"a":"#.repeat(levels) + r#"{"type":"string"}"# + &"}}".repeat(levels)
}

/// One path per keyword under the long name would hold a gigabyte.
#[test]
fn a_long_name_above_many_keywords_keeps_only_the_type() {
    let children: Vec<String> = (0..1000).map(|i| format!(r#""p{i}":{{"type":"string"}}"#)).collect();
    let schema = format!(
        r#"{{"type":"object","properties":{{"{}":{{"type":"object","properties":{{{}}}}}}}}}"#,
        "n".repeat(1 << 20),
        children.join(",")
    );
    assert_eq!(for_gemini(schema.as_bytes()), TYPED);
}

/// Removing each keyword rewrites the whole document.
#[test]
fn too_many_keywords_to_rewrite_one_by_one_keep_only_the_type() {
    let props: Vec<String> = (0..100_000).map(|i| format!(r#""p{i}":{{"title":"t"}}"#)).collect();
    let schema = format!(r#"{{"type":"object","properties":{{{}}}}}"#, props.join(","));
    assert_eq!(for_gemini(schema.as_bytes()), TYPED);
}

#[test]
fn a_deep_schema_without_references_is_cleaned_off_the_worker_stack() {
    let schema = nested(1000);
    let input = schema.clone();
    let out = on_worker_stack(move || for_gemini(input.as_bytes()));
    assert!(out == schema.as_bytes(), "a clean schema changed");
}

#[test]
fn a_schema_past_the_depth_limit_keeps_only_the_type() {
    let schema = nested(10_000);
    let (cleaned, inlined) =
        on_worker_stack(move || (for_gemini(schema.as_bytes()), gs::inline_local_refs(schema.as_bytes())));
    assert_eq!(cleaned, TYPED);
    assert_eq!(inlined, TYPED);
}

/// As an array index this name would be padded with gigabytes of `null`.
#[test]
fn a_property_named_by_digits_is_a_member() {
    let out = for_gemini(br#"{"type":"object","then":{"properties":{"2000000000":{"type":"string"}}}}"#);
    assert_eq!(
        parsed(&out),
        json!({"type": "object", "properties": {"2000000000": {"type": "string"}}})
    );
}

/// Each reference past the budget would copy the megabyte `type`.
#[test]
fn references_past_the_budget_do_not_copy_a_huge_type() {
    let refs: Vec<String> = (0..20_000)
        .map(|i| format!(r##""p{i}":{{"$ref":"#/$defs/Big"}}"##))
        .collect();
    let schema = format!(
        r#"{{"type":"object","properties":{{{}}},"$defs":{{"Big":{{"type":"{}"}}}}}}"#,
        refs.join(","),
        "t".repeat(1 << 20)
    );
    let out = gs::inline_local_refs(schema.as_bytes());
    assert!(out.len() < 4 << 20, "{} bytes", out.len());
    assert_eq!(parsed(&out)["properties"]["p19999"], json!({"description": "See: Big"}));
}

/// Without the limits each level doubles what the level below wrote.
#[test]
fn nesting_does_not_double_what_the_passes_copy() {
    let lifted = r#"{"then":{"properties":{"a":"#.repeat(30) + r#"{"type":"string"}"# + &"}}}".repeat(30);
    let quoted_union =
        r#"{"anyOf":[{"type":"string"}],"oneOf":["#.repeat(30) + r#"{"type":"string"}"# + &"]}".repeat(30);
    let quoted_types = r#"{"type":["string","#.repeat(30) + r#""null""# + &"]}".repeat(30);
    for schema in [lifted, quoted_union, quoted_types] {
        let out = for_gemini(schema.as_bytes());
        assert!(out.len() < 256 << 10, "{} bytes from {schema}", out.len());
    }
}

#[test]
fn one_oversized_value_is_not_quoted_in_a_hint() {
    let big = "x".repeat(70 << 10);
    type Clean = fn(&[u8]) -> Vec<u8>;
    let cases: [(Clean, String); 5] = [
        // A container constraint quoted in the description.
        (
            for_gemini,
            format!(r#"{{"type":"string","contains":{{"description":"{big}"}}}}"#),
        ),
        // `not` quoted in the description.
        (
            |s| gs::for_antigravity(s, &mut gs::SchemaWork::default()),
            format!(r#"{{"type":"string","not":{{"description":"{big}"}}}}"#),
        ),
        // A `oneOf` beside an `anyOf`, quoted in the description.
        (
            for_gemini,
            format!(r#"{{"anyOf":[{{"type":"string"}},{{"type":"number"}}],"oneOf":[{{"description":"{big}"}}]}}"#),
        ),
        // The types a flattened union accepts.
        (
            |s| gs::for_antigravity_claude_tool(s, false, &mut gs::SchemaWork::default()),
            format!(r#"{{"anyOf":[{{"type":"object","properties":{{"a":{{"type":"string"}}}}}},{{"type":"{big}"}}]}}"#),
        ),
        // The types a type list accepts.
        (for_gemini, format!(r#"{{"type":["string","{big}"]}}"#)),
    ];
    for (i, (clean, schema)) in cases.into_iter().enumerate() {
        let out = clean(schema.as_bytes());
        assert!(out.len() < 1024, "case {i}: {} bytes", out.len());
    }
}

/// Every copy is needed: a schema that lost one branch would mean something else.
#[test]
fn branches_that_copy_large_properties_are_all_kept() {
    let big = "x".repeat(25 << 10);
    let schema = format!(
        r##"{{"type":"object","properties":{{"a":{{"$ref":"#/$defs/Big"}},"b":{{"$ref":"#/$defs/Big"}},"c":{{"$ref":"#/$defs/Big"}}}},"anyOf":[{{"required":["a"]}},{{"required":["b"]}},{{"required":["c"]}}],"$defs":{{"Big":{{"type":"string","description":"{big}"}}}}}}"##
    );
    let out = parsed(&for_gemini(schema.as_bytes()));
    let big = json!({"type": "string", "description": big});
    let branch = |name: &str| json!({"type": "object", "properties": {name: big}, "required": [name]});
    assert!(out["properties"] == json!({"a": big, "b": big, "c": big}));
    assert!(out["anyOf"] == json!([branch("a"), branch("b"), branch("c")]));
}

#[test]
fn a_large_property_of_a_conditional_is_kept() {
    let property = json!({"type": "string", "description": "x".repeat(70 << 10)});
    let schema = json!({"type": "object", "then": {"properties": {"a": property}}});
    let out = for_gemini(schema.to_string().as_bytes());
    assert!(parsed(&out) == json!({"type": "object", "properties": {"a": property}}));
}

/// The copies that fit are not sent without the one that does not.
#[test]
fn a_schema_past_the_copy_limit_keeps_only_the_type() {
    let big = "x".repeat(70 << 10);
    let union = json!({
        "type": "object",
        "properties": {"p": {"type": "string", "description": big}},
        "anyOf": vec![json!({"required": ["p"]}); 4],
    });
    let conditional = json!({
        "type": "object",
        "then": {"properties": {"a": {"type": "string"}, "b": {"type": "string", "description": big.repeat(4)}}},
    });
    for schema in [union, conditional] {
        assert_eq!(for_gemini(schema.to_string().as_bytes()), TYPED);
    }
}

/// `levels` conditionals, each the property `a` of the one above. Lifting doubles the
/// nodes at each level.
fn conditionals(levels: usize) -> String {
    r#"{"then":{"properties":{"a":"#.repeat(levels) + r#"{"type":"string"}"# + &"}}}".repeat(levels)
}

/// The copies are small, but each path to one repeats the megabyte name.
#[test]
fn copies_below_a_long_name_count_their_paths() {
    let schema = format!(
        r#"{{"type":"object","properties":{{"{}":{}}}}}"#,
        "n".repeat(1 << 20),
        conditionals(7)
    );
    assert_eq!(for_gemini(schema.as_bytes()), TYPED);
}

/// A schema of a few hundred bytes that grows to 7,000 nodes costs what it grows to.
#[test]
fn copies_count_against_the_work_of_the_request() {
    let schema = conditionals(10);
    let mut work = gs::SchemaWork::default();
    let outs: Vec<Vec<u8>> = (0..6).map(|_| gs::for_gemini(schema.as_bytes(), &mut work)).collect();
    assert!(outs[0] != TYPED);
    assert_eq!(outs[5], TYPED);
}

/// A schema that costs over half of what one request may: many nodes, and no keyword for
/// a pass to find.
fn costly_schema() -> String {
    let props: Vec<String> = (0..11_000).map(|i| format!(r#""p{i}":{{}}"#)).collect();
    format!(r#"{{"type":"object","properties":{{{}}}}}"#, props.join(","))
}

#[test]
fn the_schemas_of_one_request_share_the_work() {
    let costly = costly_schema();
    let small = br#"{"type":"object","properties":{"a":{"type":"string"}}}"#;
    let mut work = gs::SchemaWork::default();
    assert!(gs::for_gemini(costly.as_bytes(), &mut work) == costly.as_bytes());
    assert_eq!(gs::for_gemini(costly.as_bytes(), &mut work), TYPED);
    assert_eq!(gs::for_gemini(small, &mut work), small);
}

#[test]
fn the_tools_of_one_translated_request_share_the_work() {
    let costly: Value = serde_json::from_str(&costly_schema()).unwrap();
    let chat = |name: &str| json!({"type": "function", "function": {"name": name, "parameters": costly}});
    let claude = |name: &str| json!({"name": name, "input_schema": costly});
    let responses = |name: &str| json!({"type": "function", "name": name, "parameters": costly});
    let turn = json!([{"role": "user", "content": "hi"}]);
    let claude = json!({"max_tokens": 10, "messages": turn, "tools": [claude("a"), claude("b")]});
    let cases = [
        (
            Format::OpenAI,
            Format::Gemini,
            json!({"messages": turn, "tools": [chat("a"), chat("b")]}),
        ),
        (
            Format::OpenAIResponse,
            Format::Gemini,
            json!({"input": turn, "tools": [responses("a"), responses("b")]}),
        ),
        (Format::Claude, Format::Gemini, claude.clone()),
        (Format::Claude, Format::Antigravity, claude),
    ];
    for (client, upstream, body) in cases {
        let ctx = RequestCtx {
            model: "gemini-3-pro",
            stream: false,
            tool_search: false,
        };
        let out = parsed(&translate_request(client, upstream, &ctx, body.to_string().as_bytes()).unwrap());
        let root = if upstream == Format::Antigravity {
            &out["request"]
        } else {
            &out
        };
        let declarations = &root["tools"][0]["functionDeclarations"];
        let properties = |i: usize| declarations[i]["parametersJsonSchema"]["properties"].as_object();
        let route = format!("{} to {}", client.as_str(), upstream.as_str());
        assert_eq!(properties(0).map(|p| p.len()), Some(11_000), "{route}");
        assert!(properties(1).is_none_or(|p| p.len() <= 1), "{route}");
    }
}

/// `count` described and bounded properties, in at least `bytes`.
fn real_schema(count: usize, bytes: usize) -> String {
    let description = "d".repeat(bytes / count - 50);
    let props: Vec<String> = (0..count)
        .map(|i| format!(r#""property_{i}":{{"type":"string","description":"{description}","maxLength":100}}"#))
        .collect();
    let schema = format!(r#"{{"type":"object","properties":{{{}}}}}"#, props.join(","));
    assert!(schema.len() >= bytes);
    schema
}

#[test]
fn large_real_requests_stay_under_the_limit() {
    for (tools, count, bytes) in [(128, 60, 8 << 10), (1, 500, 200_000)] {
        let schema = real_schema(count, bytes);
        let mut work = gs::SchemaWork::default();
        for tool in 0..tools {
            let out = parsed(&gs::for_gemini(schema.as_bytes(), &mut work));
            let properties = out["properties"].as_object();
            assert_eq!(properties.map(|p| p.len()), Some(count), "tool {tool} of {tools}");
        }
    }
}

/// A windowed search compares megabytes at each of these positions.
#[test]
fn a_hint_is_looked_up_in_a_repetitive_description_in_one_pass() {
    let unit = "(pattern: ";
    let description = unit.repeat(400_000);
    let pattern = unit.repeat(200_000) + "b";
    let schema = format!(r#"{{"type":"string","description":"{description}","pattern":"{pattern}"}}"#);
    let out = for_gemini(schema.as_bytes());
    let expected = format!("{description} (pattern: {pattern})");
    assert!(parsed(&out)["description"] == expected.as_str(), "hint not appended");
}
