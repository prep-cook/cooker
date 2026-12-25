//! The tool dispatcher and the expansion of its calls.

use super::*;

// ---------------------------------------------------------------------------------------
// Executor state

#[derive(Default)]
pub(super) struct DispatcherCall {
    pub(super) namespace: Vec<u8>,
    pub(super) events: Vec<Vec<u8>>,
    snapshots: Vec<Vec<u8>>,
    source: Vec<u8>,
    originals: Vec<Vec<u8>>,
    pub(super) completed: bool,
    pub(super) ordinary: bool,
    pub(super) index: i64,
    name: Vec<u8>,
    arguments: Vec<u8>,
}

/// helps.ApplyPatchResponsesState: the bridge as owned by a non-Codex executor for one
/// request, plus xAI's folded namespace dispatchers (a dispatcher function standing for a
/// namespace, whose arguments wrap `{"name": child, "arguments": ...}`).
pub struct State {
    pub bridge: Bridge,
    tools: HashMap<Vec<u8>, Tool>,
    dispatchers: HashMap<Vec<u8>, Vec<u8>>,
    by_key: HashMap<Vec<u8>, usize>,
    pub(super) records: Vec<DispatcherCall>,
    pub(super) upstream: Option<Vec<u8>>,
    pub(super) event_line: Option<Vec<u8>>,
    pub(super) active: bool,
    pub(super) failed: bool,
    pub(super) closed: bool,
    pub(super) transport_done: bool,
}

fn dispatcher_keys(root: &Res<'_>) -> Vec<Vec<u8>> {
    let mut keys = vec![];
    for path in ["item.id", "item_id"] {
        let id = root.get(path).bytes();
        if !id.is_empty() {
            keys.push([&b"item:"[..], &id].concat());
        }
    }
    for path in ["item.call_id", "call_id"] {
        let id = root.get(path).bytes();
        if !id.is_empty() {
            keys.push([&b"call:"[..], &id].concat());
        }
    }
    let index = root.get("output_index");
    if index.exists() {
        keys.push(format!("index:{}", index.int()).into_bytes());
    }
    keys
}

/// patchDispatcherArguments: a wrapper's `arguments` as a string (raw JSON if not one).
fn dispatcher_arguments(wrapper: &Res<'_>) -> Vec<u8> {
    let arguments = wrapper.get("arguments");
    if arguments.kind == Kind::String {
        arguments.s.to_vec()
    } else {
        arguments.raw.to_vec()
    }
}

fn dispatcher_event_name(root: &Res<'_>) -> Vec<u8> {
    if root.get("item").exists() {
        str_of(&root.get("item.name"))
    } else {
        str_of(&root.get("name"))
    }
}

pub(super) fn is_terminal(kind: &[u8]) -> bool {
    matches!(kind, b"response.completed" | b"response.incomplete" | b"response.done")
}

impl State {
    /// NewApplyPatchResponsesState. `original` is the client's request; `declarations` the
    /// Responses-shaped request whose tools decide the winners (for Chat clients the
    /// ordinary function of a patch name wins over the custom tool).
    pub fn new(source: Format, original: &[u8], declarations: &[u8]) -> Self {
        let declarations = if source == Format::OpenAI {
            prefer_chat_function_patch_tools(original, declarations)
        } else {
            declarations.to_vec()
        };
        let tools = winner_tools(&declarations);
        let active = tools.values().any(|t| t.patch);
        Self {
            bridge: Bridge::new(&declarations),
            tools,
            dispatchers: HashMap::new(),
            by_key: HashMap::new(),
            records: vec![],
            upstream: None,
            event_line: None,
            active,
            failed: false,
            closed: false,
            transport_done: false,
        }
    }

    /// Whether a winning custom `apply_patch` declaration makes this state convert.
    pub fn active(&self) -> bool {
        self.active
    }

    /// AddDispatcher: marks an xAI folded dispatcher `name` for `namespace`, only when the
    /// namespace holds a winning custom patch tool.
    pub fn add_dispatcher(&mut self, name: &str, namespace: &str) {
        if self
            .tools
            .values()
            .any(|d| d.namespace == namespace.as_bytes() && d.patch)
        {
            self.dispatchers
                .insert(name.as_bytes().to_vec(), namespace.as_bytes().to_vec());
        }
    }

    fn dispatcher_namespace(&self, name: &[u8]) -> &[u8] {
        self.dispatchers.get(name).map_or(b"", Vec::as_slice)
    }

    pub(super) fn dispatcher(&self, root: &Res<'_>) -> Option<usize> {
        let matched: HashSet<usize> = dispatcher_keys(root)
            .iter()
            .filter_map(|key| self.by_key.get(key).copied())
            .collect();
        (0..self.records.len()).find(|i| matched.contains(i))
    }

    fn new_candidate(&mut self, root: &Res<'_>) -> usize {
        self.records.push(DispatcherCall {
            index: -1,
            ..DispatcherCall::default()
        });
        let call = self.records.len() - 1;
        for key in dispatcher_keys(root) {
            self.by_key.entry(key).or_insert(call);
        }
        call
    }

    pub(super) fn clear(&mut self) {
        self.by_key.clear();
        self.records.clear();
        self.upstream = None;
    }

    /// RememberDispatcherEvent: the upstream event as received, before the executor
    /// restores namespaces. Call it before [`Self::transform`] for the restored event.
    pub fn remember_dispatcher_event(&mut self, event: &[u8]) {
        if self.failed || self.closed || self.transport_done || self.dispatchers.is_empty() {
            return;
        }
        self.upstream = Some(event.to_vec());
        self.remember_dispatcher_arguments(event);
    }

    /// RememberDispatcherArguments: keeps a full `arguments.done` snapshot on every
    /// matched candidate, including unnamed calls.
    pub fn remember_dispatcher_arguments(&mut self, event: &[u8]) {
        if self.failed
            || self.closed
            || self.transport_done
            || self.dispatchers.is_empty()
            || &*gj::get(event, "type").bytes() != b"response.function_call_arguments.done"
        {
            return;
        }
        self.upstream = Some(event.to_vec());
        let root = gj::parse(event);
        if self.dispatcher(&root).is_none() {
            self.new_candidate(&root);
        }
        let mut seen = HashSet::new();
        for key in dispatcher_keys(&root) {
            if let Some(&call) = self.by_key.get(&key)
                && seen.insert(call)
            {
                self.records[call].snapshots.push(event.to_vec());
            }
        }
    }

    pub(super) fn expand_dispatcher(&mut self, event: Vec<u8>, original: &[u8]) -> Result<Vec<Vec<u8>>, String> {
        let event_copy = event.clone();
        let root = gj::parse(&event_copy);
        let raw = gj::parse(original);
        let kind = str_of(&root.get("type"));
        let mut call = self.dispatcher(&root);
        let raw_name = dispatcher_event_name(&raw);
        let declared_namespace = self.dispatchers.get(&raw_name).cloned();
        let declared = declared_namespace.is_some();
        if call.is_none() && !self.dispatchers.is_empty() {
            let raw_function = &*raw.get("item.type").bytes() == b"function_call";
            let added = kind == b"response.output_item.added" && raw_function;
            if (declared && raw_function)
                || added
                || kind == b"response.function_call_arguments.delta"
                || kind == b"response.function_call_arguments.done"
            {
                call = Some(self.new_candidate(&root));
            }
        }
        let Some(c) = call else {
            return Ok(vec![event]);
        };
        self.bridge.check_identity(&event)?;
        for key in dispatcher_keys(&root) {
            self.by_key.entry(key).or_insert(c);
        }
        if self.records[c].index < 0 && root.get("output_index").exists() {
            self.records[c].index = root.get("output_index").int();
        }
        if self.records[c].ordinary && !declared {
            return Ok(vec![event]);
        }
        self.records[c].events.push(event.clone());
        self.records[c].originals.push(original.to_vec());
        if let Some(namespace) = declared_namespace {
            let record = &mut self.records[c];
            if !record.namespace.is_empty() && record.namespace != namespace {
                return Err("conflicting apply_patch dispatcher namespace".into());
            }
            record.namespace = namespace;
            record.ordinary = false;
        }
        if kind == b"response.function_call_arguments.delta" {
            let delta = str_of(&root.get("delta"));
            if self.records[c].completed && !delta.is_empty() {
                let record = &self.records[c];
                let child = qualify_namespace_name(&record.namespace, &record.name);
                if self.tools.get(&child).is_some_and(|t| t.patch) {
                    return Err("apply_patch dispatcher arguments received after completion".into());
                }
                return Ok(vec![event]);
            }
            self.records[c].source.extend_from_slice(&delta);
        }
        if self.records[c].namespace.is_empty() {
            if !raw_name.is_empty() {
                // A late ordinary name releases untouched arguments, even wrapper-shaped ones.
                let record = &mut self.records[c];
                record.ordinary = true;
                record.originals.clear();
                return Ok(std::mem::take(&mut record.events));
            }
            return Ok(vec![]);
        }
        let completed = self.records[c].completed;
        if kind == b"response.function_call_arguments.delta" && !completed {
            return Ok(vec![]);
        }
        let continuation = completed
            && matches!(
                kind.as_slice(),
                b"response.function_call_arguments.done"
                    | b"response.function_call_arguments.delta"
                    | b"response.output_item.added"
            );
        if kind != b"response.output_item.done" && !continuation {
            return Ok(vec![]);
        }
        let path =
            if kind == b"response.function_call_arguments.done" || kind == b"response.function_call_arguments.delta" {
                ""
            } else {
                "item."
            };
        let at = |field: &str| format!("{path}{field}");
        let namespace = self.records[c].namespace.clone();
        let mut wrappers: Vec<Vec<u8>> = vec![];
        {
            let record = &self.records[c];
            if !record.source.is_empty() {
                wrappers.push(record.source.clone());
            }
            for snapshot in &record.snapshots {
                let arguments = str_of(&gj::get(snapshot, "arguments"));
                if gj::get(&arguments, "name").exists() {
                    wrappers.push(arguments);
                }
            }
            for pending in &record.originals {
                let p = gj::parse(pending);
                let arguments = str_of(&p.get("item.arguments"));
                let name = dispatcher_event_name(&p);
                if (name.is_empty() || self.dispatcher_namespace(&name) == namespace.as_slice())
                    && gj::get(&arguments, "name").exists()
                {
                    wrappers.push(arguments);
                }
            }
            // Callers without a pre-restoration copy keep the full-source contract.
            if wrappers.is_empty() {
                for pending in &record.events {
                    let arguments = str_of(&gj::get(pending, "arguments"));
                    if !gj::get(&arguments, "name").bytes().is_empty() {
                        wrappers.push(arguments);
                    }
                }
            }
        }
        let mut source: Vec<u8> = vec![];
        for wrapper in &wrappers {
            if gj::valid(wrapper) && !gj::get(wrapper, "name").bytes().is_empty() {
                source = wrapper.clone();
            }
        }
        let source = gj::parse(&source);
        let mut event = event;
        let mut name = str_of(&root.get(&at("name")));
        if name.is_empty() || self.dispatcher_namespace(&name) == namespace.as_slice() {
            name = str_of(&source.get("name"));
            if name.is_empty() {
                name = self.records[c].name.clone();
            }
            gj::set_str(&mut event, &at("name"), &name);
            gj::set_str(&mut event, &at("namespace"), &namespace);
        }
        if root.get(&at("namespace")).bytes().is_empty() {
            gj::set_str(&mut event, &at("namespace"), &namespace);
        }
        if declared || dispatcher_event_name(&raw).is_empty() || kind == b"response.function_call_arguments.done" {
            let wrapper_raw = str_of(&raw.get(&at("arguments")));
            let wrapper = gj::parse(&wrapper_raw);
            if !wrapper.get("name").bytes().is_empty() {
                gj::set_str(&mut event, &at("arguments"), dispatcher_arguments(&wrapper));
            }
        }
        if !root.get(&at("arguments")).exists() {
            let mut encoded = dispatcher_arguments(&source);
            if encoded.is_empty() {
                encoded = self.records[c].arguments.clone();
            }
            if !encoded.is_empty() {
                gj::set_str(&mut event, &at("arguments"), &encoded);
            }
        }
        if let Some(last) = self.records[c].events.last_mut() {
            *last = event.clone();
        }
        let updated = gj::parse(&event);
        let child = self
            .tools
            .get(&qualify_namespace_name(&namespace, &name))
            .cloned()
            .unwrap_or_default();
        let patch = child.patch;
        let mut final_arguments = str_of(&updated.get(&at("arguments")));
        if kind == b"response.output_item.added" && final_arguments.is_empty() {
            final_arguments = self.records[c].arguments.clone();
        }
        if patch {
            for snapshot in &self.records[c].snapshots {
                if gj::get(snapshot, "arguments").kind != Kind::String {
                    return Err("apply_patch dispatcher arguments snapshot must be a string".into());
                }
            }
        }
        for wrapper_raw in &wrappers {
            let wrapper = gj::parse(wrapper_raw);
            let wrapped = qualify_namespace_name(&namespace, &wrapper.get("name").bytes());
            if !patch && !self.tools.get(&wrapped).is_some_and(|t| t.patch) {
                continue;
            }
            let input = apply_patch::unwrap_input(&dispatcher_arguments(&wrapper));
            let last = apply_patch::unwrap_input(&final_arguments);
            if !gj::valid(wrapper_raw)
                || *wrapper.get("name").bytes() != *name
                || input.is_none()
                || last.is_none()
                || input != last
            {
                return Err("conflicting apply_patch dispatcher arguments".into());
            }
        }
        // Completed aliases and source evidence stay until the response closes; repeated
        // snapshots validate only the new event and never replay completed progress.
        let start = if self.records[c].completed {
            self.records[c].events.len() - 1
        } else {
            0
        };
        let mut out = vec![];
        for i in start..self.records[c].events.len() {
            let mut pending = self.records[c].events[i].clone();
            let pending_copy = pending.clone();
            let p = gj::parse(&pending_copy);
            let original_root = gj::parse(&self.records[c].originals[i]);
            if patch {
                for namespace_path in ["namespace", "item.namespace"] {
                    let supplied = original_root.get(namespace_path).bytes();
                    if !supplied.is_empty() && *supplied != *namespace {
                        return Err("conflicting apply_patch dispatcher namespace".into());
                    }
                }
                for supplied in [dispatcher_event_name(&original_root), dispatcher_event_name(&p)] {
                    if !supplied.is_empty()
                        && self.dispatcher_namespace(&supplied) != namespace.as_slice()
                        && qualify_namespace_name(&namespace, &supplied) != child.name
                    {
                        return Err("conflicting apply_patch dispatcher child".into());
                    }
                }
            }
            let pending_kind = str_of(&p.get("type"));
            let pending_path = match pending_kind.as_slice() {
                b"response.function_call_arguments.delta" => {
                    if patch {
                        // A dispatcher envelope is not incremental child input.
                        continue;
                    }
                    ""
                }
                b"response.output_item.added" | b"response.output_item.done" => "item.",
                b"response.function_call_arguments.done" => "",
                _ => {
                    out.push(pending);
                    continue;
                }
            };
            if pending_kind != b"response.function_call_arguments.delta" {
                let pat = |field: &str| format!("{pending_path}{field}");
                let pending_name = p.get(&pat("name")).bytes();
                if pending_name.is_empty() || self.dispatcher_namespace(&pending_name) == namespace.as_slice() {
                    gj::set_str(&mut pending, &pat("name"), &name);
                    gj::set_str(&mut pending, &pat("namespace"), &namespace);
                }
                if p.get(&pat("namespace")).bytes().is_empty() {
                    gj::set_str(&mut pending, &pat("namespace"), &namespace);
                }
                // Only real upstream wrappers are unwrapped, not restored child contents.
                let arguments = original_root.get(&pat("arguments"));
                if patch && arguments.exists() && arguments.kind != Kind::String {
                    return Err("apply_patch dispatcher arguments snapshot must be a string".into());
                }
                let original_name = dispatcher_event_name(&original_root);
                if !arguments.bytes().is_empty()
                    && (original_name.is_empty()
                        || self.dispatcher_namespace(&original_name) == namespace.as_slice()
                        || pending_path.is_empty())
                {
                    let wrapper_raw = str_of(&arguments);
                    let wrapper = gj::parse(&wrapper_raw);
                    let wrapper_name = wrapper.get("name").bytes();
                    if !wrapper_name.is_empty() {
                        if patch && *wrapper_name != *name {
                            return Err("conflicting apply_patch dispatcher snapshot".into());
                        }
                        gj::set_str(&mut pending, &pat("arguments"), dispatcher_arguments(&wrapper));
                    }
                }
            }
            out.push(pending);
        }
        let record = &mut self.records[c];
        record.completed = true;
        record.name = name;
        record.arguments = final_arguments;
        Ok(out)
    }
}
