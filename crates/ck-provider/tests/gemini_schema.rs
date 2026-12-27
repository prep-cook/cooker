//! Differential test for ck_provider::gemini_schema against the pinned Go cleaners
//! (recorded at v8.0.35). One test per
//! cleaner, so nextest runs them in parallel: Go's own reference-budget inputs make the
//! cleaners quadratic for seconds per call, in Go as here.

use ck_provider::gemini_schema as gs;
use serde_json::Value;

fn bytes(v: &Value) -> Vec<u8> {
    v.as_str().unwrap().chars().map(|c| c as u32 as u8).collect()
}

/// The bytes expected where the recorded Go cleaner is wrong and has been fixed since: a
/// property named like a keyword is not that keyword (`inline_local_refs` never read it so),
/// and `OBJECT` in capitals is an object.
fn since_fixed(name: &str, input: &[u8]) -> Option<Vec<u8>> {
    if input == br#"{"type":"object","properties":{"const":{"type":"string"}}}"# {
        return (name != "inline_local_refs").then(|| input.to_vec());
    }
    // Go reads `|`, `#` and `@` in a property's name as a path.
    if input.starts_with(br#"{"properties":{"p|q""#) {
        let hash = match name {
            "gemini" | "gemini_json_schema" => r#""enum":["a","b"],"type":"string","description":"Allowed: a, b""#,
            "antigravity_response" => r#""enum":["a","b"],"description":"Allowed: a, b""#,
            "inline_local_refs" => return None,
            _ => r#""description":"Allowed: a, b""#,
        };
        let properties = format!(r##""#hash":{{{hash}}},"@at":{{}},"p|q":{{"type":"string"}}"##);
        let literal = format!(r##"{{"properties":{{{properties}}},"required":["p|q","#hash"],"type":"object"}}"##);
        return Some(literal.into_bytes());
    }
    let catalog = String::from_utf8_lossy(input).contains(r#""catalog""#);
    (name == "antigravity" && catalog).then(|| OBJECT_PLACEHOLDERS.to_vec())
}

/// The input, with the placeholder of `object` on each nested object without `required`.
const OBJECT_PLACEHOLDERS: &[u8] = br#"{
		"type": "OBJECT",
		"properties": {
			"summary": {"type": "STRING"},
			"brands": {
				"type": "ARRAY",
				"items": {"type": "STRING"}
			},
			"catalog": {
				"type": "OBJECT",
				"properties": {
					"items": {
						"type": "ARRAY",
						"items": {
							"type": "OBJECT",
							"properties": {"id": {"type": "STRING"},"_":{"type":"boolean"}}
						,"required":["_"]}
					}
				,"_":{"type":"boolean"}}
			,"required":["_"]}
		}
	}"#;

fn matches_go(name: &str, clean: fn(&[u8], &mut gs::SchemaWork) -> Vec<u8>) {
    use std::io::Read;
    let gz = include_bytes!("fixtures/gemini_schema.json.gz");
    let mut text = String::new();
    flate2::read::GzDecoder::new(&gz[..])
        .read_to_string(&mut text)
        .expect("fixture gzip");
    let fixtures: Vec<Value> = serde_json::from_str(&text).expect("fixture JSON");
    let mut failures = vec![];
    for f in &fixtures {
        let input = bytes(&f["input"]);
        let want = bytes(&f["outputs"][name]);
        let got = clean(&input, &mut gs::SchemaWork::default());
        let same = got == since_fixed(name, &input).unwrap_or_else(|| want.clone());
        if !same {
            let cut = |b: &[u8]| String::from_utf8_lossy(&b[..b.len().min(2000)]).into_owned();
            failures.push(format!(
                "{}\n  go:   {}\n  rust: {}",
                cut(&input),
                cut(&want),
                cut(&got)
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{name}: {} of {} outputs differ:\n{}",
        failures.len(),
        fixtures.len(),
        failures.iter().take(12).cloned().collect::<Vec<_>>().join("\n")
    );
}

#[test]
fn gemini_matches_go() {
    matches_go("gemini", gs::for_gemini);
}

#[test]
fn gemini_json_schema_matches_go() {
    matches_go("gemini_json_schema", gs::for_gemini_json_schema);
}

#[test]
fn antigravity_matches_go() {
    matches_go("antigravity", gs::for_antigravity);
}

#[test]
fn antigravity_tool_matches_go() {
    matches_go("antigravity_tool", |s, work| gs::for_antigravity_tool(s, false, work));
}

#[test]
fn antigravity_claude_tool_matches_go() {
    matches_go("antigravity_claude_tool", |s, work| {
        gs::for_antigravity_claude_tool(s, false, work)
    });
}

#[test]
fn antigravity_response_matches_go() {
    matches_go("antigravity_response", gs::for_antigravity_response);
}

#[test]
fn inline_local_refs_matches_go() {
    matches_go("inline_local_refs", |s, _| gs::inline_local_refs(s));
}

/// A chain of 1,000 definitions in a 5-deep schema expands to about 2,000 nesting levels
/// within the inlining budget. Inlining and cleaning run on their own deep stack, so a
/// caller on a 2 MiB worker stack completes instead of aborting.
#[test]
fn a_definition_chain_expands_on_a_small_stack() {
    const N: usize = 1000;
    let mut defs = String::new();
    for i in 0..N {
        defs += &format!(
            r##""D{i}":{{"type":"object","properties":{{"a":{{"$ref":"#/$defs/D{}"}}}}}},"##,
            i + 1
        );
    }
    defs += &format!(r#""D{N}":{{"type":"string"}}"#);
    let schema = format!(
        r##"{{"type":"object","properties":{{"x":{{"type":"object","properties":{{"y":{{"$ref":"#/$defs/D0"}}}}}}}},"$defs":{{{defs}}}}}"##
    );
    let (cleaned, inlined) = std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            (
                gs::for_gemini(schema.as_bytes(), &mut gs::SchemaWork::default()),
                gs::inline_local_refs(schema.as_bytes()),
            )
        })
        .unwrap()
        .join()
        .unwrap();
    for out in [&cleaned, &inlined] {
        let expanded = out.windows(5).filter(|w| w == br#""a":{"#).count();
        assert!(expanded >= N, "{expanded} of {N} references expanded");
    }
}
