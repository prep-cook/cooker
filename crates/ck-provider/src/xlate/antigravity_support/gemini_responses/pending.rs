//! The function calls that wait for their outputs during the walk over `input`.

use super::*;
use std::collections::{BTreeSet, VecDeque};

/// The waiting calls, indexed so that neither a message nor a run of outputs costs what
/// waits. Positions are those of the items in walk order.
pub(super) struct Pending {
    /// Per call ID, the position just past its last output.
    last_output: HashMap<Vec<u8>, usize>,
    /// The position just past the last message or call.
    turns_end: usize,
    /// The ID of every call pushed, in call order.
    ids: Vec<Vec<u8>>,
    /// `(end of its ID's last output, call)` of every waiting call.
    waiting: BTreeSet<(usize, usize)>,
    /// The waiting calls of each ID, oldest first.
    by_id: HashMap<Vec<u8>, VecDeque<usize>>,
}

impl Pending {
    pub(super) fn new(items: &[Res<'_>]) -> Self {
        let mut last_output = HashMap::new();
        let mut turns_end = 0;
        for (i, item) in items.iter().enumerate() {
            let kind = item_type(item);
            if is_tool_output(item) {
                last_output.insert(extract_call_id(item), i + 1);
            } else if kind == b"message" || (kind.is_empty() && !field(item, "role").is_empty()) || is_tool_call(item) {
                turns_end = i + 1;
            }
        }
        Self {
            last_output,
            turns_end,
            ids: vec![],
            waiting: BTreeSet::new(),
            by_id: HashMap::new(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.waiting.is_empty()
    }

    /// Whether a message or a call stands at `from` or after it.
    pub(super) fn has_turn_from(&self, from: usize) -> bool {
        self.turns_end > from
    }

    /// Whether an item at `from` or after it answers a waiting call.
    pub(super) fn answered_from(&self, from: usize) -> bool {
        self.waiting.last().is_some_and(|&(end, _)| end > from)
    }

    pub(super) fn push(&mut self, id: Vec<u8>) {
        let call = self.ids.len();
        let end = self.last_output.get(&id).copied().unwrap_or(0);
        self.waiting.insert((end, call));
        self.by_id.entry(id.clone()).or_default().push_back(call);
        self.ids.push(id);
    }

    /// Takes the oldest waiting call of `id`.
    pub(super) fn take(&mut self, id: &[u8]) -> Option<usize> {
        let call = self.by_id.get_mut(id)?.pop_front()?;
        let end = self.last_output.get(id).copied().unwrap_or(0);
        self.waiting.remove(&(end, call));
        Some(call)
    }

    /// Takes every call that no item at `from` or after it answers.
    pub(super) fn take_unanswered(&mut self, from: usize) -> Vec<usize> {
        let mut calls = vec![];
        while let Some(&(end, call)) = self.waiting.first()
            && end <= from
        {
            self.waiting.pop_first();
            // The calls of one ID share `end`, so they all leave together.
            self.by_id.remove(&self.ids[call]);
            calls.push(call);
        }
        calls
    }

    /// Takes every waiting call, in call order.
    pub(super) fn take_all(&mut self) -> Vec<usize> {
        let mut calls: Vec<usize> = std::mem::take(&mut self.waiting)
            .into_iter()
            .map(|(_, call)| call)
            .collect();
        calls.sort_unstable();
        self.by_id.clear();
        calls
    }

    pub(super) fn id(&self, call: usize) -> &[u8] {
        &self.ids[call]
    }
}
