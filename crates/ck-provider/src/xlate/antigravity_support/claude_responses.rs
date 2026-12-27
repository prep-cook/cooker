//! The items of `claude_responses` the Antigravity pairs reach (owner ruling 68-70: Antigravity keeps
//! its pair conversions as adapter internals).

use crate::json::{self as gj, Res};
use crate::xlate::common::trim_space;
use std::collections::{BTreeSet, HashMap, VecDeque};

/// common.ExtractResponsesCallID.
pub(crate) fn extract_call_id(node: &Res<'_>) -> Vec<u8> {
    for key in ["call_id", "tool_call_id", "callId"] {
        let id = trim_space(&node.get(key).bytes()).to_vec();
        if !id.is_empty() {
            return id;
        }
    }
    let id = trim_space(&node.get("id").bytes()).to_vec();
    if id.starts_with(b"fco_") { vec![] } else { id }
}

fn is_output_type(item: &Res<'_>) -> bool {
    matches!(
        &*item.get("type").bytes(),
        b"function_call_output" | b"custom_tool_call_output"
    )
}

/// A call ID with its waiting calls.
#[derive(Default)]
struct CallId {
    id: Vec<u8>,
    /// The name of its latest call, as a number in `Waiting::names`.
    name: usize,
    /// Its waiting calls, oldest first.
    calls: VecDeque<usize>,
    /// Outputs that carry the ID and no call has taken. While any is left, its calls take no
    /// output without an ID.
    explicit: usize,
}

/// The calls that wait for outputs, indexed so that a run of outputs costs what it holds
/// rather than what waits. Names are numbered, 0 being the empty one, so a long name is
/// hashed once per item and never copied or compared again.
#[derive(Default)]
struct Waiting {
    names: HashMap<Vec<u8>, usize>,
    numbers: HashMap<Vec<u8>, usize>,
    ids: Vec<CallId>,
    /// The ID of every call, in call order, as a position in `ids`.
    calls: Vec<usize>,
    /// `(name, oldest waiting call)` of every ID that can take an output without an ID.
    free: BTreeSet<(usize, usize)>,
    /// The calls of `free` that have a name.
    free_named: BTreeSet<usize>,
}

impl Waiting {
    fn number(&mut self, id: Vec<u8>) -> usize {
        let next = self.ids.len();
        let at = *self.numbers.entry(id.clone()).or_insert(next);
        if at == next {
            self.ids.push(CallId {
                id,
                ..CallId::default()
            });
        }
        at
    }

    fn unlist(&mut self, at: usize) {
        if let Some(&call) = self.ids[at].calls.front() {
            self.free.remove(&(self.ids[at].name, call));
            self.free_named.remove(&call);
        }
    }

    fn list(&mut self, at: usize) {
        let id = &self.ids[at];
        if id.explicit == 0
            && let Some(&call) = id.calls.front()
        {
            self.free.insert((id.name, call));
            if id.name != 0 {
                self.free_named.insert(call);
            }
        }
    }

    fn push(&mut self, id: Vec<u8>, name: &[u8]) {
        let at = self.number(id);
        let next = self.names.len() + 1;
        let name = if name.is_empty() {
            0
        } else {
            *self.names.entry(name.to_vec()).or_insert(next)
        };
        self.unlist(at);
        self.ids[at].name = name;
        self.ids[at].calls.push_back(self.calls.len());
        self.calls.push(at);
        self.list(at);
    }

    /// Takes the oldest waiting call of an ID; `carried`: for an output that carries it.
    fn take(&mut self, at: usize, carried: bool) -> bool {
        if self.ids[at].calls.is_empty() {
            return false;
        }
        self.unlist(at);
        if carried {
            self.ids[at].explicit -= 1;
        }
        self.ids[at].calls.pop_front();
        self.list(at);
        true
    }

    /// The oldest call named `name` that can take an output without an ID.
    fn first_free(&self, name: usize) -> Option<usize> {
        let first = self.free.range((name, 0)..).next();
        first.filter(|free| free.0 == name).map(|free| free.1)
    }

    /// Gives the waiting calls the outputs of one run: by ID, then by name, then in order.
    /// Returns each output taken, by its position in the run, with its ID's number.
    fn answer(&mut self, outputs: &[Res<'_>]) -> Vec<(usize, usize)> {
        let mut taken = vec![];
        let mut without_id = vec![];
        for (o, output) in outputs.iter().enumerate() {
            let id = extract_call_id(output);
            if id.is_empty() {
                without_id.push(o);
            } else if let Some(&at) = self.numbers.get(&id)
                && self.take(at, true)
            {
                taken.push((o, at));
            }
        }
        let (mut unnamed, mut named) = (VecDeque::new(), VecDeque::new());
        for o in without_id {
            let name = trim_space(&outputs[o].get("name").bytes()).to_vec();
            if name.is_empty() {
                unnamed.push_back(o);
                continue;
            }
            match self.names.get(&name).and_then(|&name| self.first_free(name)) {
                Some(call) => {
                    let at = self.calls[call];
                    self.take(at, false);
                    taken.push((o, at));
                }
                None => named.push_back(o),
            }
        }
        // In order: a named call takes only unnamed outputs now, a call without a name any.
        loop {
            let with_name = self.free_named.first().copied().filter(|_| !unnamed.is_empty());
            let without_name = self.first_free(0).filter(|_| !unnamed.is_empty() || !named.is_empty());
            let Some(call) = with_name.into_iter().chain(without_name).min() else {
                break;
            };
            let at = self.calls[call];
            let from_named =
                self.ids[at].name == 0 && named.front().is_some_and(|n| unnamed.front().is_none_or(|u| n < u));
            let next = if from_named {
                named.pop_front()
            } else {
                unnamed.pop_front()
            };
            let Some(o) = next else { break };
            self.take(at, false);
            taken.push((o, at));
        }
        taken
    }
}

/// common.NormalizeResponsesToolCallOutputs: assigns call IDs to outputs that lack one,
/// matching pending calls by explicit ID, then by name, then in order.
pub(crate) fn normalize_tool_call_outputs<'a>(items: Vec<Res<'a>>) -> Vec<Res<'a>> {
    let mut normalized = items;
    let mut waiting = Waiting::default();
    for item in &normalized {
        if is_output_type(item) {
            let id = extract_call_id(item);
            if !id.is_empty() {
                let at = waiting.number(id);
                waiting.ids[at].explicit += 1;
            }
        }
    }
    let mut i = 0;
    while i < normalized.len() {
        match &*normalized[i].get("type").bytes() {
            b"function_call" | b"custom_tool_call" => {
                let id = extract_call_id(&normalized[i]);
                if !id.is_empty() {
                    waiting.push(id, &normalized[i].get("name").bytes());
                }
                i += 1;
            }
            b"function_call_output" | b"custom_tool_call_output" => {
                let start = i;
                while i < normalized.len() && is_output_type(&normalized[i]) {
                    i += 1;
                }
                for (o, at) in waiting.answer(&normalized[start..i]) {
                    let id = &waiting.ids[at].id;
                    if *normalized[start + o].get("call_id").bytes() != **id {
                        let mut raw = normalized[start + o].raw.to_vec();
                        gj::set_str(&mut raw, "call_id", id);
                        normalized[start + o] = gj::parse(&raw).into_owned();
                    }
                }
            }
            _ => i += 1,
        }
    }
    normalized
}

/// util.QualifyResponsesNamespaceToolName.
pub(crate) fn qualify_namespace_name(namespace: &[u8], child: &[u8]) -> Vec<u8> {
    let child = trim_space(child);
    let namespace = trim_space(namespace);
    if child.is_empty() || namespace.is_empty() || child.starts_with(b"mcp__") {
        return child.to_vec();
    }
    let mut prefixed = namespace.to_vec();
    prefixed.extend_from_slice(b"__");
    if child == namespace || child.starts_with(&prefixed) {
        return child.to_vec();
    }
    if namespace.ends_with(b"__") {
        return [namespace, child].concat();
    }
    [&prefixed[..], child].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call_ids(items: &[Res<'_>]) -> Vec<String> {
        let outputs = items.iter().filter(|item| is_output_type(item));
        outputs.map(|item| item.get("call_id").str().into_owned()).collect()
    }

    #[test]
    fn outputs_match_by_id_then_name_then_order() {
        let raw = br#"[{"type":"function_call","call_id":"a","name":"f"},{"type":"function_call","call_id":"a","name":"g"},{"type":"function_call","call_id":"b"},{"type":"function_call_output","name":"g"},{"type":"function_call_output"},{"type":"function_call_output","call_id":"a"}]"#;
        let out = normalize_tool_call_outputs(gj::parse(raw).array());
        assert_eq!(call_ids(&out), ["a", "b", "a"]);
    }

    /// Runs that answer nothing while every call waits, then outputs named in the reverse
    /// order of the calls.
    #[test]
    fn many_waiting_calls_are_matched() {
        const CALLS: usize = 30_000;
        let calls = (0..CALLS).map(|i| format!(r#"{{"type":"function_call","call_id":"c{i}","name":"f{i}"}}"#));
        let strays =
            (0..CALLS).map(|i| format!(r#"{{"type":"function_call_output","call_id":"x{i}"}},{{"type":"message"}}"#));
        let named = (0..CALLS)
            .rev()
            .map(|i| format!(r#"{{"type":"function_call_output","name":"f{i}"}}"#));
        let raw = format!("[{}]", calls.chain(strays).chain(named).collect::<Vec<_>>().join(","));
        let out = normalize_tool_call_outputs(gj::parse(raw.as_bytes()).array());
        let ids = call_ids(&out);
        assert_eq!(ids.len(), 2 * CALLS);
        let want = (0..CALLS).rev().map(|i| format!("c{i}"));
        assert!(ids[CALLS..].iter().cloned().eq(want));
    }
}
