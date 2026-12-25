//! The apply_patch Responses bridge for executors whose upstream speaks the Responses
//! wire but cannot take Codex's freeform `custom` apply_patch tool.
//!
//! - [`normalize_request`] (translator/common NormalizeApplyPatchResponsesRequest) and
//!   [`normalize_executor_request`] (helps NormalizeApplyPatchResponsesRequest) declare the
//!   winning custom `apply_patch` tool as a JSON function with one `input` string and turn
//!   custom patch history into function calls.
//! - [`Bridge`] (common ApplyPatchResponsesBridge) turns the upstream's function-call
//!   events and terminal envelopes back into the custom tool the client declared, failing
//!   the response once on invalid or conflicting patch input.
//! - [`State`] (helps ApplyPatchResponsesState) is what Kimi, Meta and xAI own per
//!   request: the bridge plus xAI's folded namespace dispatchers, `[DONE]` and EOF checks,
//!   and SSE framing.
//!
//! Everything works on JSON event payloads except [`State::stream`] and
//! [`State::finish_stream`], which take and return SSE lines. A failure yields one
//! `response.failed` payload plus an error; the executor then ends the response with HTTP
//! 502 and [`crate::xlate::APPLY_PATCH_UPSTREAM_ERROR`], as Go's executors do.

use std::collections::{HashMap, HashSet};

use crate::format::Format;
use crate::json::{self as gj, AnyValue, Kind, Res};

use crate::xlate::apply_patch::{self, CallState, InputDecoder};
use crate::xlate::claude_responses::qualify_namespace_name;
use crate::xlate::common::trim_space;
use crate::xlate::responses_tools;

mod dispatcher;
mod dispatcher_stream;
mod events;
mod request;

pub use dispatcher::State;
use dispatcher::*;
use request::*;
pub use request::{normalize_executor_request, normalize_request};

/// A transform result: zero or more payloads (or SSE lines) and, on failure, the error
/// Go returns next to them (its text is internal; clients only see the sanitized event).
pub type Transformed = (Vec<Vec<u8>>, Option<String>);

// ---------------------------------------------------------------------------------------
// Bridge

#[derive(Default)]
struct Record {
    state: CallState,
    kind: Vec<u8>,
    qualified: Vec<u8>,
    source: Vec<u8>,
    patch: bool,
    named: bool,
    added: bool,
    input_done: bool,
    item_done: bool,
    snapshot: Vec<u8>,
    completed_item: Vec<u8>,
    has_snapshot: bool,
    pending: Vec<Vec<u8>>,
    evidence: Option<String>,
}

impl Record {
    fn new() -> Self {
        Self {
            state: CallState {
                output_index: -1,
                ..CallState::default()
            },
            ..Self::default()
        }
    }

    fn identity_ready(&self) -> bool {
        !self.state.item_id.is_empty() && !self.state.call_id.is_empty() && self.state.output_index >= 0
    }
}

const IDENTITY_CONFLICT: &str = "conflicting apply_patch call identity";

/// common.ApplyPatchResponsesBridge: one response's apply_patch conversion, local to that
/// response. Identity evidence is kept even before a call receives its name.
pub struct Bridge {
    error: Option<String>,
    tools: HashMap<Vec<u8>, Tool>,
    records: Vec<Record>,
    by_item_id: HashMap<Vec<u8>, usize>,
    by_call_id: HashMap<Vec<u8>, usize>,
    by_output_index: HashMap<i64, usize>,
    sequence: i64,
    last_sequence: i64,
    response_id: Vec<u8>,
    failed: bool,
    terminal: bool,
    active: bool,
    converted: bool,
}

impl Bridge {
    /// NewApplyPatchResponsesBridge: resolves the client's original declarations, before
    /// any normalization. Inactive (pure passthrough) unless a custom `apply_patch` wins.
    pub fn new(original_request: &[u8]) -> Self {
        let tools = winner_tools(original_request);
        let active = tools.values().any(|t| t.patch);
        Self {
            error: None,
            tools,
            records: vec![],
            by_item_id: HashMap::new(),
            by_call_id: HashMap::new(),
            by_output_index: HashMap::new(),
            sequence: 0,
            last_sequence: 0,
            response_id: vec![],
            failed: false,
            terminal: false,
            active,
            converted: false,
        }
    }

    /// ToolInputError: the retained conversion failure, if any.
    pub fn tool_input_error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    fn next(&mut self) -> i64 {
        self.sequence += 1;
        self.sequence
    }

    fn failure(&mut self, err: String) -> Transformed {
        if self.failed || self.terminal {
            return (vec![], None);
        }
        self.failed = true;
        self.error = Some(err.clone());
        let sequence = self.next();
        (vec![apply_patch::failure(&self.response_id, sequence)], Some(err))
    }

    /// Fail: terminates the response with the same one-shot failure contract.
    pub fn fail(&mut self, err: &str) -> Transformed {
        self.failure(err.to_owned())
    }

    fn descriptor(&self, item: &Res<'_>) -> Option<Tool> {
        let name = qualify_namespace_name(&item.get("namespace").bytes(), &item.get("name").bytes());
        self.tools.get(&name).cloned()
    }

    /// resolve: checks every supplied identity key. Conflicting keys and several matched
    /// records keep their evidence until patch provenance is known.
    fn resolve(&mut self, event: &Res<'_>, item: &Res<'_>) -> Result<usize, String> {
        let ids = [str_of(&event.get("item_id")), str_of(&item.get("id"))];
        let calls = [str_of(&event.get("call_id")), str_of(&item.get("call_id"))];
        let index = event.get("output_index");
        let index_value = index.exists().then(|| index.int());
        let mut matched: HashSet<usize> = HashSet::new();
        for id in ids.iter().filter(|id| !id.is_empty()) {
            if let Some(&r) = self.by_item_id.get(id) {
                matched.insert(r);
            }
        }
        for id in calls.iter().filter(|id| !id.is_empty()) {
            if let Some(&r) = self.by_call_id.get(id) {
                matched.insert(r);
            }
        }
        if let Some(i) = index_value
            && let Some(&r) = self.by_output_index.get(&i)
        {
            matched.insert(r);
        }
        let r = match (0..self.records.len()).find(|i| matched.contains(i)) {
            Some(r) => r,
            None => {
                self.records.push(Record::new());
                self.records.len() - 1
            }
        };
        let mut bad = matched.len() > 1;
        {
            let state = &self.records[r].state;
            for id in ids.iter().filter(|id| !id.is_empty()) {
                if !state.item_id.is_empty() && state.item_id != *id {
                    bad = true;
                }
            }
            for id in calls.iter().filter(|id| !id.is_empty()) {
                if !state.call_id.is_empty() && state.call_id != *id {
                    bad = true;
                }
            }
            if let Some(i) = index_value
                && state.output_index >= 0
                && state.output_index != i
            {
                bad = true;
            }
        }
        if !ids[0].is_empty() && !ids[1].is_empty() && ids[0] != ids[1] {
            bad = true;
        }
        if !calls[0].is_empty() && !calls[1].is_empty() && calls[0] != calls[1] {
            bad = true;
        }
        let descriptor = self.descriptor(item);
        let mut incoming_patch =
            descriptor.as_ref().is_some_and(|d| d.patch) && &*item.get("type").bytes() != b"custom_tool_call";
        if bad {
            self.records[r].evidence = Some(IDENTITY_CONFLICT.into());
            for &candidate in &matched {
                self.records[candidate].evidence = Some(IDENTITY_CONFLICT.into());
                if self.records[candidate].patch {
                    incoming_patch = true;
                }
            }
            // Unmatched conflicting keys alias this record too, so their later patch
            // provenance cannot create a fresh record and erase the contradiction.
            for id in ids.iter().filter(|id| !id.is_empty()) {
                self.by_item_id.entry(id.clone()).or_insert(r);
            }
            for id in calls.iter().filter(|id| !id.is_empty()) {
                self.by_call_id.entry(id.clone()).or_insert(r);
            }
            if let Some(i) = index_value {
                self.by_output_index.entry(i).or_insert(r);
            }
            if self.records[r].patch || incoming_patch {
                return Err(IDENTITY_CONFLICT.into());
            }
        } else {
            for id in ids.iter().filter(|id| !id.is_empty()) {
                self.records[r].state.item_id = id.clone();
                self.by_item_id.insert(id.clone(), r);
            }
            for id in calls.iter().filter(|id| !id.is_empty()) {
                self.records[r].state.call_id = id.clone();
                self.by_call_id.insert(id.clone(), r);
            }
            if let Some(i) = index_value {
                self.records[r].state.output_index = i;
                self.by_output_index.insert(i, r);
            }
        }
        let record = &mut self.records[r];
        let kind = str_of(&item.get("type"));
        if !kind.is_empty() {
            if !record.kind.is_empty() && record.kind != kind {
                record.evidence = Some("conflicting apply_patch call type".into());
            }
            if record.kind.is_empty() {
                record.kind = kind;
            }
        }
        let name = str_of(&item.get("name"));
        if !name.is_empty() {
            let namespace = str_of(&item.get("namespace"));
            let qualified = match &descriptor {
                Some(d) => d.name.clone(),
                None => qualify_namespace_name(&namespace, &name),
            };
            if record.named && record.qualified != qualified {
                record.evidence = Some("conflicting apply_patch call name".into());
            }
            record.named = true;
            record.qualified = qualified;
            record.state.name = name;
            record.state.namespace = namespace;
            if let Some(d) = &descriptor {
                record.state.name = d.local_name.clone();
                record.state.namespace = d.namespace.clone();
            }
        }
        if incoming_patch {
            record.patch = true;
        }
        if record.patch
            && let Some(evidence) = &record.evidence
        {
            return Err(evidence.clone());
        }
        Ok(r)
    }

    /// CheckIdentity: records every key of `event` before a folded dispatcher reveals its
    /// child. The item's name and namespace are withheld: a dispatcher name is not the
    /// selected child's name.
    pub fn check_identity(&mut self, event: &[u8]) -> Result<(), String> {
        let root = gj::parse(event);
        let item = root.get("item");
        let mut stripped = vec![];
        if item.exists() {
            stripped = item.raw.to_vec();
            gj::delete(&mut stripped, "name");
            gj::delete(&mut stripped, "namespace");
        }
        let item = gj::parse(&stripped);
        self.resolve(&root, &item).map(|_| ())
    }

    fn restore_item(&self, mut item: Vec<u8>, r: usize, input: &[u8], added: bool) -> Vec<u8> {
        let record = &self.records[r];
        if record.patch {
            gj::set_str(&mut item, "type", "custom_tool_call");
            gj::delete(&mut item, "arguments");
            gj::set_str(&mut item, "input", input);
        }
        if let Some(d) = self.tools.get(&record.qualified)
            && !d.namespace.is_empty()
        {
            gj::set_str(&mut item, "name", &d.local_name);
            gj::set_str(&mut item, "namespace", &d.namespace);
        }
        if record.patch && !added {
            if !record.state.item_id.is_empty() {
                gj::set_str(&mut item, "id", &record.state.item_id);
            }
            if !record.state.call_id.is_empty() {
                gj::set_str(&mut item, "call_id", &record.state.call_id);
            }
            gj::set_str(&mut item, "name", &record.state.name);
        }
        item
    }

    fn item_event(&mut self, kind: &str, item: &[u8], r: usize) -> Vec<u8> {
        let mut out = br#"{"type":"","output_index":0,"sequence_number":0,"item":{}}"#.to_vec();
        gj::set_str(&mut out, "type", kind);
        gj::set_int(&mut out, "output_index", self.records[r].state.output_index);
        let sequence = self.next();
        gj::set_int(&mut out, "sequence_number", sequence);
        gj::set_raw(&mut out, "item", item);
        out
    }

    fn snapshot(&mut self, r: usize, arguments: &Res<'_>, last: bool) -> Result<(), String> {
        if !arguments.exists() {
            return Ok(());
        }
        if arguments.kind != Kind::String {
            return Err("apply_patch arguments snapshot must be a string".into());
        }
        if arguments.s.is_empty() && !last {
            return Ok(());
        }
        let mut decoder = InputDecoder::default();
        decoder.finish(&arguments.s)?;
        let record = &mut self.records[r];
        if record.has_snapshot {
            let mut previous = InputDecoder::default();
            let _ = previous.finish(&record.snapshot);
            if previous.input() != decoder.input() {
                return Err("conflicting apply_patch arguments snapshot".into());
            }
        }
        if !decoder.input().starts_with(record.state.decoder.input()) {
            return Err("apply_patch snapshot conflicts with streamed input".into());
        }
        record.snapshot = arguments.s.to_vec();
        record.has_snapshot = true;
        Ok(())
    }
}

/// patchEnvelopeItem.
fn envelope_item(index: i64, item: &Res<'_>) -> Vec<u8> {
    let mut out = br#"{"type":"response.output_item.done","output_index":0,"item":{}}"#.to_vec();
    gj::set_int(&mut out, "output_index", index);
    gj::set_raw(&mut out, "item", &item.raw);
    out
}
