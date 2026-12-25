//! Claude Messages responses -> OpenAI Responses
//! (internal/translator/claude/openai/responses/claude_openai-responses_response.go),
//! including the apply_patch bridge: a declared `apply_patch` custom tool streams its
//! decoded patch input, and invalid or conflicting input fails the response.
//
// ponytail: Go finalizes pending tool items in map order, which is random when several
// are open at once; this port uses ascending block index.

use crate::json::{self as gj, Kind, Res};
pub(crate) use crate::xlate::antigravity_support::claude_responses_response::*;
use crate::xlate::apply_patch::CallState;
use crate::xlate::{
    Error, Registered, RequestCtx, ResponseCtx,
    claude_responses::{
        REDACTED_THINKING_PREFIX, TOOL_SEARCH_ID_PREFIX, ToolNames, split_qualified_call, tool_descriptors,
        tool_winners, web_search_call_id,
    },
    common::{self, now_unix, sse_event, trim_space},
    stream::GoStream,
};
use std::collections::{BTreeMap, HashMap, HashSet};

mod emit;
mod events;
mod items;
mod non_stream;

pub(crate) use items::unwrap_custom_tool_input;
use items::*;
pub use non_stream::non_stream;

pub static PAIR: Registered = registered!(
    OpenAIResponse -> Claude,
    request: request,
    non_stream: non_stream,
    go_stream: go_stream,
    token_count: None,
);

fn request(ctx: &RequestCtx<'_>, body: &[u8]) -> Result<Vec<u8>, Error> {
    crate::xlate::claude_responses::convert(ctx.model, body, ctx.stream, false, ctx.tool_search)
}

struct ReasoningItem {
    id: Vec<u8>,
    output_index: i64,
    text: Vec<u8>,
    signature: Vec<u8>,
    status: &'static str,
}

/// claudeToResponsesState. Maps mirror Go's so presence checks keep their meaning.
struct State {
    model: Vec<u8>,
    original: Vec<u8>,
    translated: Vec<u8>,
    request: Vec<u8>,
    tools: Tools,
    completed: bool,
    /// ApplyPatchErrorState: an invalid apply_patch call failed the response.
    tool_error: bool,
    patch_calls: HashMap<i64, CallState>,
    func_input_snapshot: HashMap<i64, Vec<u8>>,
    func_snapshot_errors: HashSet<i64>,
    func_identity_conflicts: HashSet<i64>,
    seq: i64,
    response_id: Vec<u8>,
    created_at: i64,
    next_output_index: i64,
    current_msg_id: Vec<u8>,
    current_fc_id: Vec<u8>,
    in_text_block: bool,
    in_func_block: bool,
    message_open: bool,
    content_part_open: bool,
    message_output_index: i64,
    func_item_added: HashSet<i64>,
    func_args_sent: HashMap<i64, usize>,
    func_block_stopped: HashSet<i64>,
    func_args: BTreeMap<i64, Vec<u8>>,
    func_args_done: HashSet<i64>,
    func_item_done: HashSet<i64>,
    func_item_status: HashMap<i64, &'static str>,
    func_names: HashMap<i64, Vec<u8>>,
    func_call_ids: BTreeMap<i64, Vec<u8>>,
    func_custom: HashMap<i64, bool>,
    func_output_indices: HashMap<i64, i64>,
    text: Vec<u8>,
    annotations: Vec<Vec<u8>>,
    message_items: Vec<MessageItem>,
    reasoning_active: bool,
    reasoning_deltas_done: bool,
    reasoning_item_id: Vec<u8>,
    reasoning: Vec<u8>,
    reasoning_signature: Vec<u8>,
    reasoning_index: i64,
    reasoning_items: Vec<ReasoningItem>,
    web_by_block: HashMap<i64, usize>,
    web_by_tool: HashMap<Vec<u8>, usize>,
    web: Vec<WebSearch>,
    stop_reason: Vec<u8>,
    usage: Usage,
}

pub fn go_stream(ctx: &ResponseCtx<'_>) -> Box<dyn GoStream> {
    let request = pick_request(ctx.original_request, ctx.translated_request).to_vec();
    Box::new(State {
        model: ctx.model.as_bytes().to_vec(),
        original: ctx.original_request.to_vec(),
        translated: ctx.translated_request.to_vec(),
        tools: Tools::new(&request, ctx.tool_search),
        request,
        completed: false,
        tool_error: false,
        patch_calls: HashMap::new(),
        func_input_snapshot: HashMap::new(),
        func_snapshot_errors: HashSet::new(),
        func_identity_conflicts: HashSet::new(),
        seq: 0,
        response_id: vec![],
        created_at: 0,
        next_output_index: 0,
        current_msg_id: vec![],
        current_fc_id: vec![],
        in_text_block: false,
        in_func_block: false,
        message_open: false,
        content_part_open: false,
        message_output_index: -1,
        func_item_added: HashSet::new(),
        func_args_sent: HashMap::new(),
        func_block_stopped: HashSet::new(),
        func_args: BTreeMap::new(),
        func_args_done: HashSet::new(),
        func_item_done: HashSet::new(),
        func_item_status: HashMap::new(),
        func_names: HashMap::new(),
        func_call_ids: BTreeMap::new(),
        func_custom: HashMap::new(),
        func_output_indices: HashMap::new(),
        text: vec![],
        annotations: vec![],
        message_items: vec![],
        reasoning_active: false,
        reasoning_deltas_done: false,
        reasoning_item_id: vec![],
        reasoning: vec![],
        reasoning_signature: vec![],
        reasoning_index: -1,
        reasoning_items: vec![],
        web_by_block: HashMap::new(),
        web_by_tool: HashMap::new(),
        web: vec![],
        stop_reason: vec![],
        usage: Usage::default(),
    })
}

fn event(name: &str, payload: &[u8]) -> Vec<u8> {
    sse_event(name, payload)
}

impl State {}

impl GoStream for State {
    fn line(&mut self, line: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        self.convert(line)
    }

    fn tool_input_failed(&self) -> bool {
        self.tool_error
    }

    /// FinalizeToolInput: a patch-enabled stream that ends before message_stop fails.
    fn finalize_tool_input(&mut self) -> Vec<Vec<u8>> {
        if self.tool_error || self.completed {
            return vec![];
        }
        if !self
            .tools
            .winners
            .keys()
            .any(|identity| self.tools.is_apply_patch(identity))
        {
            return vec![];
        }
        self.tool_error = true;
        let seq = self.next_seq();
        vec![event(
            "response.failed",
            &crate::xlate::apply_patch::failure(&self.response_id, seq),
        )]
    }
}
