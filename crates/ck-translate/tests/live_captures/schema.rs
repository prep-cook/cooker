use super::*;

fn captures() -> Vec<(Source, &'static str, BodyMode, Vec<u8>)> {
    let mut captures = [
        (Source::Anthropic, "a1b_chat_nonstream.json"),
        (Source::Anthropic, "a1b_chat_stream.sse"),
        (Source::Anthropic, "a2_tools_t1_stream.sse"),
        (Source::Anthropic, "b3_think_stream.sse"),
        (Source::Chat, "ds-chat-text.json"),
        (Source::Chat, "relay-chat-tools1.sse"),
        (Source::Responses, "relay-chat2resp.json"),
        (Source::Responses, "relay-medium-resp-reason1.sse"),
        (Source::Responses, "relay-resp-func1.sse"),
        (Source::Responses, "openai-web-search.sse"),
    ]
    .map(|(source, name)| {
        let mode = if name.ends_with(".sse") {
            BodyMode::Streaming
        } else {
            BodyMode::Buffered
        };
        let input = if name == "a1b_chat_stream.sse" {
            String::from_utf8(fixture(name))
                .unwrap()
                .replace("\ndata:", "\n: note\nid: 7\ndata:")
                .into_bytes()
        } else {
            fixture(name)
        };
        (source, name, mode, input)
    })
    .to_vec();
    let claude: Value = serde_json::from_str(include_str!("../fixtures/pairs/openai-response-claude.json")).unwrap();
    let name = "TestClaudeResponsesAdjacentCitedTextBlocksShareMessage:82";
    let row = claude["fixtures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
        .unwrap();
    let input = row["input"]
        .as_str()
        .unwrap()
        .lines()
        .map(|line| format!("{line}\n\n"))
        .collect::<String>();
    captures.push((Source::Anthropic, name, BodyMode::Streaming, input.into_bytes()));

    let gemini: Value = serde_json::from_str(include_str!("../fixtures/recorded_gemini_answers.json")).unwrap();
    let name = "gemini-up/non-stream/0";
    let row = gemini["fixtures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
        .unwrap();
    captures.push((
        Source::Gemini,
        name,
        BodyMode::Buffered,
        row["input"].as_str().unwrap().as_bytes().to_vec(),
    ));

    let gemini: Value = serde_json::from_str(include_str!("../fixtures/pairs/gemini-gemini.json")).unwrap();
    let name = "gemini-up/grounding";
    let row = gemini["fixtures"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
        .unwrap();
    let input = row["lines"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .filter(|line| *line != "data: [DONE]")
        .map(|line| format!("{line}\n\n"))
        .collect::<String>();
    captures.push((Source::Gemini, name, BodyMode::Streaming, input.into_bytes()));
    captures
}

#[test]
fn recorded_answers_use_only_the_client_protocols_members() {
    let mut failures = Vec::new();
    for (source, name, upstream, input) in captures() {
        for client in [Client::Anthropic, Client::Responses, Client::Chat, Client::Gemini] {
            // Native replays keep even undocumented upstream extensions.
            if matches!(
                (source, client),
                (Source::Anthropic, Client::Anthropic)
                    | (Source::Responses, Client::Responses)
                    | (Source::Chat, Client::Chat)
                    | (Source::Gemini, Client::Gemini)
            ) {
                continue;
            }
            for mode in [BodyMode::Buffered, BodyMode::Streaming] {
                let out = run(source, upstream, &input, client, mode);
                let rows = if mode == BodyMode::Buffered {
                    vec![serde_json::from_slice(&out).unwrap()]
                } else {
                    stream_rows(&out, client, name)
                };
                assert!(!rows.is_empty(), "{name} to {client:?} {mode:?}");
                for row in &rows {
                    let mut invalid = Vec::new();
                    match client {
                        Client::Anthropic => messages(row, &mut invalid),
                        Client::Responses => responses(row, &mut invalid),
                        Client::Chat => chat(row, &mut invalid),
                        Client::Gemini => gemini_body(row, &mut invalid),
                    }
                    if !invalid.is_empty() {
                        failures.push(format!(
                            "{source:?} to {client:?} {mode:?} {name}: {}",
                            invalid.join(", ")
                        ));
                    }
                }
            }
        }
    }
    failures.sort();
    failures.dedup();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn stream_rows(out: &[u8], client: Client, name: &str) -> Vec<Value> {
    std::str::from_utf8(out)
        .unwrap()
        .split_terminator("\n\n")
        .filter_map(|record| {
            let data = if matches!(client, Client::Chat | Client::Gemini) {
                record
                    .strip_prefix("data: ")
                    .unwrap_or_else(|| panic!("{name} to {client:?}: {record}"))
            } else {
                record
                    .split_once("\ndata: ")
                    .unwrap_or_else(|| panic!("{name} to {client:?}: {record}"))
                    .1
            };
            (data != "[DONE]").then(|| serde_json::from_str(data).unwrap())
        })
        .collect()
}

fn only(object: &Value, allowed: &str, invalid: &mut Vec<String>) {
    if let Some(fields) = object.as_object() {
        for field in fields.keys() {
            if !allowed.split_ascii_whitespace().any(|key| key == field) {
                invalid.push(format!("unexpected {field} (in {allowed})"));
            }
        }
    }
}

fn rows(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

// https://platform.claude.com/docs/en/api/messages
fn messages(row: &Value, bad: &mut Vec<String>) {
    let message = match row["type"].as_str().unwrap() {
        "message" => row,
        "message_start" => {
            only(row, "type message", bad);
            &row["message"]
        }
        "message_delta" => {
            only(row, "type delta usage", bad);
            only(&row["delta"], "container stop_details stop_reason stop_sequence", bad);
            messages_usage(&row["usage"], bad);
            return;
        }
        "content_block_start" => {
            only(row, "type index content_block", bad);
            messages_block(&row["content_block"], bad);
            return;
        }
        "content_block_delta" => {
            only(row, "type index delta", bad);
            let delta = &row["delta"];
            only(
                delta,
                match delta["type"].as_str().unwrap() {
                    "text_delta" => "type text",
                    "thinking_delta" => "type thinking",
                    "signature_delta" => "type signature",
                    "input_json_delta" => "type partial_json",
                    "citations_delta" => "type citation",
                    kind => panic!("unknown Messages delta {kind}"),
                },
                bad,
            );
            if let Some(citation) = delta.get("citation") {
                messages_citation(citation, bad);
            }
            return;
        }
        "content_block_stop" => return only(row, "type index", bad),
        "message_stop" | "ping" => return only(row, "type", bad),
        kind => panic!("unknown Messages event {kind}"),
    };
    only(
        message,
        "id type role model content stop_reason stop_sequence stop_details usage container",
        bad,
    );
    messages_usage(&message["usage"], bad);
    only(&message["container"], "id expires_at", bad);
    for block in rows(&message["content"]) {
        messages_block(block, bad);
    }
}

fn messages_usage(usage: &Value, bad: &mut Vec<String>) {
    only(
        usage,
        "input_tokens output_tokens cache_creation cache_creation_input_tokens cache_read_input_tokens inference_geo server_tool_use service_tier speed",
        bad,
    );
    only(
        &usage["cache_creation"],
        "ephemeral_5m_input_tokens ephemeral_1h_input_tokens",
        bad,
    );
    only(&usage["server_tool_use"], "web_search_requests web_fetch_requests", bad);
}

fn messages_block(block: &Value, bad: &mut Vec<String>) {
    only(
        block,
        match block["type"].as_str().unwrap() {
            "text" => "type text citations cache_control",
            "thinking" => "type thinking signature",
            "redacted_thinking" => "type data",
            "tool_use" | "server_tool_use" => "type id name input caller",
            "web_search_tool_result" => "type tool_use_id content caller",
            kind => panic!("unknown Messages block {kind}"),
        },
        bad,
    );
    for citation in rows(&block["citations"]) {
        messages_citation(citation, bad);
    }
    if block["type"] == "web_search_tool_result" {
        for result in rows(&block["content"]) {
            only(result, "type url title encrypted_content page_age", bad);
        }
    }
}

fn messages_citation(citation: &Value, bad: &mut Vec<String>) {
    only(
        citation,
        match citation["type"].as_str().unwrap() {
            "web_search_result_location" => "type url title cited_text encrypted_index",
            "char_location" => "type cited_text document_index document_title file_id start_char_index end_char_index",
            "page_location" => {
                "type cited_text document_index document_title file_id start_page_number end_page_number"
            }
            "content_block_location" => {
                "type cited_text document_index document_title file_id start_block_index end_block_index"
            }
            "search_result_location" => {
                "type cited_text search_result_index source title start_block_index end_block_index"
            }
            kind => {
                bad.push(format!("unknown Messages citation {kind}"));
                return;
            }
        },
        bad,
    );
}

// https://platform.openai.com/docs/api-reference/responses
fn responses(row: &Value, bad: &mut Vec<String>) {
    let data = if let Some(kind) = row["type"].as_str() {
        let fields = match kind {
            "response.created"
            | "response.in_progress"
            | "response.completed"
            | "response.incomplete"
            | "response.failed" => "response",
            "response.output_item.added" | "response.output_item.done" => "output_index item",
            "response.web_search_call.in_progress"
            | "response.web_search_call.searching"
            | "response.web_search_call.completed" => "item_id output_index",
            "response.content_part.added" | "response.content_part.done" => "item_id output_index content_index part",
            "response.reasoning_summary_part.added" | "response.reasoning_summary_part.done" => {
                "item_id output_index summary_index part"
            }
            "response.output_text.delta" => "item_id output_index content_index delta logprobs",
            "response.output_text.done" => "item_id output_index content_index text logprobs",
            "response.refusal.delta" => "item_id output_index content_index delta",
            "response.refusal.done" => "item_id output_index content_index refusal",
            "response.reasoning_summary_text.delta" => "item_id output_index summary_index delta",
            "response.reasoning_summary_text.done" => "item_id output_index summary_index text",
            "response.reasoning_text.delta" => "item_id output_index content_index delta",
            "response.reasoning_text.done" => "item_id output_index content_index text",
            "response.function_call_arguments.delta" => "item_id output_index delta",
            "response.function_call_arguments.done" => "item_id output_index arguments name",
            "response.output_text.annotation.added" => "item_id output_index content_index annotation_index annotation",
            kind => panic!("unknown Responses event {kind}"),
        };
        only(row, &format!("type sequence_number {fields}"), bad);
        if let Some(item) = row.get("item") {
            response_item(item, bad);
        }
        if let Some(part) = row.get("part") {
            response_part(part, bad);
        }
        if let Some(annotation) = row.get("annotation") {
            response_annotation(annotation, bad);
        }
        &row["response"]
    } else {
        row
    };
    only(
        data,
        "id object created_at completed_at status error incomplete_details instructions max_output_tokens max_tool_calls metadata model output parallel_tool_calls previous_response_id prompt prompt_cache_key prompt_cache_retention reasoning safety_identifier service_tier store temperature text tool_choice tools top_logprobs top_p truncation usage user background conversation",
        bad,
    );
    only(
        &data["usage"],
        "input_tokens input_tokens_details output_tokens output_tokens_details total_tokens",
        bad,
    );
    only(
        &data["usage"]["input_tokens_details"],
        "cached_tokens cache_write_tokens audio_tokens",
        bad,
    );
    only(
        &data["usage"]["output_tokens_details"],
        "reasoning_tokens audio_tokens",
        bad,
    );
    for item in rows(&data["output"]) {
        response_item(item, bad);
    }
}

fn response_item(item: &Value, bad: &mut Vec<String>) {
    only(
        item,
        match item["type"].as_str().unwrap() {
            "message" => "type id status role content phase",
            "reasoning" => "type id status summary content encrypted_content",
            "function_call" => "type id status call_id name arguments namespace",
            "compaction" => "type id encrypted_content",
            "web_search_call" => "type id status action",
            kind => panic!("unknown Responses item {kind}"),
        },
        bad,
    );
    only(&item["action"], "type query queries sources", bad);
    for part in rows(&item["content"]).chain(rows(&item["summary"])) {
        response_part(part, bad);
    }
}

fn response_part(part: &Value, bad: &mut Vec<String>) {
    only(
        part,
        match part["type"].as_str().unwrap() {
            "output_text" => "type text annotations logprobs",
            "summary_text" | "reasoning_text" => "type text",
            "refusal" => "type refusal",
            kind => panic!("unknown Responses part {kind}"),
        },
        bad,
    );
    for annotation in rows(&part["annotations"]) {
        response_annotation(annotation, bad);
    }
}

fn response_annotation(annotation: &Value, bad: &mut Vec<String>) {
    only(
        annotation,
        match annotation["type"].as_str().unwrap_or("") {
            "url_citation" => "type url title start_index end_index",
            "file_citation" => "type file_id filename index",
            "container_file_citation" => "type file_id container_id filename start_index end_index",
            "file_path" => "type file_id index",
            kind => {
                bad.push(format!("unknown Responses annotation {kind}"));
                return;
            }
        },
        bad,
    );
}

// https://platform.openai.com/docs/api-reference/chat
fn chat(body: &Value, bad: &mut Vec<String>) {
    assert!(
        matches!(
            body["object"].as_str(),
            Some("chat.completion" | "chat.completion.chunk")
        ),
        "{body}"
    );
    only(
        body,
        "id object created model choices usage service_tier system_fingerprint",
        bad,
    );
    // The last five are xAI's: its Chat API has them too, and docs/CONFIGURATION.md promises them.
    only(
        &body["usage"],
        "prompt_tokens completion_tokens total_tokens prompt_tokens_details completion_tokens_details cost_in_usd_ticks cost_in_nano_usd num_sources_used num_server_side_tools_used server_side_tool_usage_details",
        bad,
    );
    only(
        &body["usage"]["prompt_tokens_details"],
        "cached_tokens cache_write_tokens audio_tokens",
        bad,
    );
    only(
        &body["usage"]["completion_tokens_details"],
        "reasoning_tokens audio_tokens accepted_prediction_tokens rejected_prediction_tokens",
        bad,
    );
    for choice in rows(&body["choices"]) {
        only(choice, "index message delta finish_reason logprobs", bad);
        let message = choice.get("message").unwrap_or(&choice["delta"]);
        // Chat-compatible reasoning models document reasoning_content alongside content.
        only(
            message,
            "role content refusal annotations audio tool_calls function_call reasoning_content",
            bad,
        );
        for call in rows(&message["tool_calls"]) {
            only(call, "index id type function custom", bad);
            only(&call["function"], "name arguments", bad);
            only(&call["custom"], "name input", bad);
        }
        for annotation in rows(&message["annotations"]) {
            assert_eq!(annotation["type"], "url_citation");
            only(annotation, "type url_citation", bad);
            only(&annotation["url_citation"], "url title start_index end_index", bad);
        }
    }
}

// https://ai.google.dev/api/generate-content
fn gemini_body(body: &Value, bad: &mut Vec<String>) {
    only(
        body,
        "candidates promptFeedback usageMetadata modelVersion responseId modelStatus",
        bad,
    );
    only(
        &body["usageMetadata"],
        "promptTokenCount cachedContentTokenCount candidatesTokenCount toolUsePromptTokenCount thoughtsTokenCount totalTokenCount promptTokensDetails cacheTokensDetails candidatesTokensDetails toolUsePromptTokensDetails trafficType",
        bad,
    );
    for candidate in rows(&body["candidates"]) {
        only(
            candidate,
            "content finishReason finishMessage safetyRatings citationMetadata groundingMetadata index tokenCount avgLogprobs logprobsResult urlContextMetadata",
            bad,
        );
        only(&candidate["content"], "role parts", bad);
        for part in rows(&candidate["content"]["parts"]) {
            only(
                part,
                "text thought thoughtSignature inlineData fileData functionCall functionResponse executableCode codeExecutionResult videoMetadata mediaResolution",
                bad,
            );
            only(&part["functionCall"], "id name args willContinue partialArgs", bad);
            only(
                &part["functionResponse"],
                "id name response parts willContinue scheduling",
                bad,
            );
        }
    }
}

pub(super) fn validate_messages_wire(out: &[u8], mode: BodyMode) {
    let wire = if mode == BodyMode::Buffered {
        vec![serde_json::from_slice(out).unwrap()]
    } else {
        stream_rows(out, Client::Anthropic, "web search")
    };
    let mut invalid = Vec::new();
    for row in &wire {
        messages(row, &mut invalid);
    }
    assert!(invalid.is_empty(), "{invalid:?}");
}
