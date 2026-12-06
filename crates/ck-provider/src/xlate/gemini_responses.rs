// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/gemini_responses.rs
//! OpenAI Responses -> Gemini request (internal/translator/gemini/openai/responses:
//! gemini_openai-responses_request.go, signature_carrier.go, trailing_signature.go).
//!
//! Reasoning signatures travel in `encrypted_content`. Signatures that cannot sit on the
//! reasoning item itself are "carriers": `cpa-gemini-responses-carrier-v1:` +
//! direction + target + base64, which the response side emits and this side restores
//! next to the text or function call they belong to.

pub(crate) use crate::xlate::antigravity_support::gemini_responses::*;

// ---------------------------------------------------------------------------------------
// Go base64 (encoding/base64 skips CR and LF and accepts non-zero trailing bits)

// ---------------------------------------------------------------------------------------
// Carriers (signature_carrier.go)

// ---------------------------------------------------------------------------------------
// Client tool_search history (gemini_openai-responses_tool_search.go)

// ---------------------------------------------------------------------------------------
// Trailing text signatures (trailing_signature.go)

// ---------------------------------------------------------------------------------------
// Request conversion

/// ConvertOpenAIResponsesRequestToGemini.
pub(crate) fn convert(model: &str, raw: &[u8]) -> Result<Vec<u8>, crate::xlate::Error> {
    convert_with_sources(model, raw).map(|(out, _)| out)
}

#[cfg(test)]
mod tests {
    /// Each function call part names the reasoning item its signature comes from, by call
    /// occurrence: whether the item comes before the call or rides after it as a carrier, and
    /// when two calls share a call ID. An unproven item names none.
    #[test]
    fn each_function_call_part_names_the_item_its_signature_comes_from() {
        let call = |id: &str| format!(r#"{{"type":"function_call","call_id":"{id}","name":"f","arguments":"{{}}"}}"#);
        let output = |id: &str| format!(r#"{{"type":"function_call_output","call_id":"{id}","output":"ok"}}"#);
        let reasoning =
            |proof: &str| format!(r#"{{"type":"reasoning","summary":[],"encrypted_content":" S\n"{proof}}}"#);
        // (case, items, identity per function call part)
        let rows = [
            (
                "reasoning before each call",
                vec![
                    reasoning(r#","_ck_proven":3"#),
                    call("a"),
                    reasoning(r#","_ck_proven":5"#),
                    call("b"),
                ],
                vec![Some("3"), Some("5")],
            ),
            (
                "two calls sharing a call ID",
                vec![
                    reasoning(r#","_ck_proven":3"#),
                    call("a"),
                    reasoning(r#","_ck_proven":5"#),
                    call("a"),
                ],
                vec![Some("3"), Some("5")],
            ),
            (
                "a carrier after the call",
                vec![call("a"), reasoning(r#","_ck_proven":7"#), output("a")],
                vec![Some("7")],
            ),
            ("an unproven item", vec![reasoning(""), call("a")], vec![None]),
        ];
        for (case, items, want) in rows {
            let raw = format!(r#"{{"input":[{}]}}"#, items.join(","));
            let (_, got) = super::convert_with_sources("claude-sonnet-4-6", raw.as_bytes()).unwrap();
            let want: Vec<Option<Vec<u8>>> = want.iter().map(|w| w.map(|p| p.as_bytes().to_vec())).collect();
            assert_eq!(got, want, "{case}");
        }
    }

    /// openAIResponsesDiscoveredToolNames: a replayed tool_search_output lists each
    /// discovered tool once, by its Gemini name, in first-seen order (a namespace child and
    /// the same qualified name declared directly are one tool).
    #[test]
    fn discovered_tools_are_listed_once() {
        let raw = br#"{"tools":[{"type":"tool_search","execution":"client"}],"input":[{"type":"tool_search_call","call_id":"ts1","arguments":{"query":"q"}},{"type":"tool_search_output","call_id":"ts1","tools":[{"type":"function","name":"b"},{"type":"namespace","name":"ns","tools":[{"type":"function","name":"run"}]},{"type":"function","name":"b"},{"type":"function","name":"ns__run"},{"type":"function","name":"a"}]}]}"#;
        let out = String::from_utf8(super::convert("gemini-2.5-flash", raw).unwrap()).unwrap();
        assert!(
            out.contains(r#"{\"status\":\"completed\",\"tools\":[\"b\",\"ns__run\",\"a\"]}"#),
            "{out}"
        );
    }
}
