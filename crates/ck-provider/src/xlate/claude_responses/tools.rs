//! Tool descriptors and Claude tool names.

use super::*;

// ---------------------------------------------------------------------------------------
// Tool declarations and Claude-safe names (*_request.go, *_tool_names.go)

fn unsupported_builtin(kind: &[u8]) -> bool {
    matches!(
        kind,
        b"image_generation" | b"file_search" | b"code_interpreter" | b"computer_use_preview"
    )
}

pub(crate) fn tool_name(tool: &Res<'_>) -> Vec<u8> {
    let name = trim_space(&tool.get("name").bytes()).to_vec();
    if !name.is_empty() {
        return name;
    }
    trim_space(&tool.get("function.name").bytes()).to_vec()
}

#[derive(Clone)]
pub(crate) struct Descriptor<'a> {
    pub name: Vec<u8>,
    pub child_name: Vec<u8>,
    pub namespace: Vec<u8>,
    pub kind: Vec<u8>,
    pub tool: Res<'a>,
    /// 0 top-level tools, 1 additional_tools, [`DISCOVERED`] tool_search_output results.
    pub priority: u8,
    pub direct: bool,
    pub order: usize,
    /// The Codex client tool_search declaration, which exists only with tool search on.
    pub client_search: bool,
}

/// Tools a tool_search_output loaded rank after every declared tool, so they append to
/// tools[] in discovery order.
pub(super) const DISCOVERED: u8 = 2;

/// responsesToolDescriptors: top-level tools, then additional_tools items, then (with
/// tool search) the tools tool_search_output items loaded, with namespace children
/// qualified. While the client tool_search declaration owns its name, declared
/// `defer_loading` tools stay hidden until a tool_search_output loads them.
pub(crate) fn tool_descriptors<'a>(root: &Res<'a>, tool_search: bool) -> Vec<Descriptor<'a>> {
    let mut sources: Vec<(Res<'a>, u8)> = vec![];
    let tools = root.get("tools");
    if tools.is_array() {
        sources.push((tools, 0));
    }
    let input = root.get("input");
    if input.is_array() {
        input.each(|_, item| {
            if item.get("type").str() == "additional_tools" {
                let tools = item.get("tools");
                if tools.is_array() {
                    sources.push((tools, 1));
                }
            }
            true
        });
        if tool_search {
            input.each(|_, item| {
                if item.get("type").str() == "tool_search_output" {
                    let tools = item.get("tools");
                    if tools.is_array() {
                        sources.push((tools, DISCOVERED));
                    }
                }
                true
            });
        }
    }
    let mut out: Vec<Descriptor<'a>> = vec![];
    for (tools, priority) in sources {
        append_descriptors(&mut out, &tools, priority, tool_search);
    }
    if !client_search_wins(&out) {
        return out;
    }
    let mut kept: Vec<Descriptor<'a>> = Vec::with_capacity(out.len());
    for mut d in out {
        if d.priority != DISCOVERED && d.tool.get("defer_loading").bool() {
            continue;
        }
        d.order = kept.len();
        kept.push(d);
    }
    kept
}

/// responsesClientToolSearchWins: the client tool_search declaration owns the
/// `tool_search` name. A same-named function that wins instead leaves no search tool,
/// so deferred tools must stay declared.
pub(super) fn client_search_wins(descriptors: &[Descriptor<'_>]) -> bool {
    let mut winner: Option<&Descriptor<'_>> = None;
    for d in descriptors.iter().filter(|d| d.name == TOOL_SEARCH) {
        if winner.is_none_or(|w| precedes(d, w)) {
            winner = Some(d);
        }
    }
    winner.is_some_and(|w| w.client_search)
}

/// appendResponsesToolDescriptors: the descriptors of one tools array.
pub(super) fn append_descriptors<'a>(out: &mut Vec<Descriptor<'a>>, tools: &Res<'a>, priority: u8, tool_search: bool) {
    let add = |out: &mut Vec<Descriptor<'a>>,
               tool: Res<'a>,
               name: Vec<u8>,
               child: Vec<u8>,
               ns: Vec<u8>,
               kind: &[u8],
               priority: u8,
               direct: bool| {
        if name.is_empty() {
            return;
        }
        let order = out.len();
        out.push(Descriptor {
            name,
            child_name: child,
            namespace: ns,
            kind: kind.to_vec(),
            tool,
            priority,
            direct,
            order,
            client_search: false,
        });
    };
    {
        tools.each(|_, tool| {
            let kind = trim_space(&tool.get("type").bytes()).to_vec();
            match kind.as_slice() {
                b"" | b"function" => add(
                    out,
                    tool.clone(),
                    tool_name(&tool),
                    vec![],
                    vec![],
                    b"function",
                    priority,
                    true,
                ),
                b"custom" => add(
                    out,
                    tool.clone(),
                    tool_name(&tool),
                    vec![],
                    vec![],
                    b"custom",
                    priority,
                    true,
                ),
                b"namespace" => {
                    let namespace = trim_space(&tool.get("name").bytes()).to_vec();
                    let children = tool.get("tools");
                    if children.is_array() {
                        children.each(|_, child| {
                            let child_name = tool_name(&child);
                            if child_name.is_empty() {
                                return true;
                            }
                            let qualified = qualify_namespace_name(&namespace, &child_name);
                            let ckind = trim_space(&child.get("type").bytes()).to_vec();
                            let ckind: &[u8] = match ckind.as_slice() {
                                b"" | b"function" => b"function",
                                b"custom" => b"custom",
                                _ => return true,
                            };
                            add(
                                out,
                                child.clone(),
                                qualified,
                                child_name,
                                namespace.clone(),
                                ckind,
                                priority,
                                false,
                            );
                            true
                        });
                    }
                }
                b"tool_search" if tool_search => {
                    // Hosted search cannot run on Claude, and the raw declaration must
                    // never reach Claude, so only client search is kept.
                    if is_client_tool_search(&tool) {
                        add(
                            out,
                            tool.clone(),
                            TOOL_SEARCH.to_vec(),
                            vec![],
                            vec![],
                            b"tool_search",
                            priority,
                            true,
                        );
                        if let Some(last) = out.last_mut() {
                            last.client_search = true;
                        }
                    }
                }
                b"web_search" => {
                    let access = tool.get("external_web_access");
                    if access.exists() && !access.bool() {
                        return true;
                    }
                    let mut name = trim_space(&tool.get("name").bytes()).to_vec();
                    if name.is_empty() {
                        name = b"web_search".to_vec();
                    }
                    add(out, tool.clone(), name, vec![], vec![], b"web_search", priority, true);
                }
                _ => {
                    if !unsupported_builtin(&kind) {
                        let name = trim_space(&tool.get("name").bytes()).to_vec();
                        add(out, tool.clone(), name, vec![], vec![], &kind, priority, true);
                    }
                }
            }
            true
        });
    }
}

/// responsesToolDescriptorPrecedes: top-level beats additional_tools beats discovered,
/// direct beats namespaced, then first wins.
fn precedes(d: &Descriptor<'_>, c: &Descriptor<'_>) -> bool {
    if d.priority != c.priority {
        d.priority < c.priority
    } else if d.direct != c.direct {
        d.direct
    } else {
        d.order < c.order
    }
}

/// responsesToolWinners: the descriptor each name resolves to ([`precedes`]).
pub(crate) fn tool_winners(descriptors: &[Descriptor<'_>]) -> HashMap<Vec<u8>, usize> {
    let mut winners: HashMap<Vec<u8>, usize> = HashMap::new();
    for d in descriptors {
        if winners.get(&d.name).is_none_or(|&w| precedes(d, &descriptors[w])) {
            winners.insert(d.name.clone(), d.order);
        }
    }
    winners
}

pub(super) fn tool_name_map(
    descriptors: &[Descriptor<'_>],
    winners: &HashMap<Vec<u8>, usize>,
    accepted: &HashSet<Vec<u8>>,
) -> HashMap<Vec<u8>, Vec<u8>> {
    let mut map: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
    let wins = |d: &Descriptor<'_>| winners.get(&d.name) == Some(&d.order);
    for d in descriptors {
        if wins(d) && d.direct && accepted.contains(&d.name) {
            map.insert(d.name.clone(), d.name.clone());
        }
    }
    for d in descriptors {
        if !wins(d) || d.direct || d.child_name.is_empty() || !accepted.contains(&d.name) {
            continue;
        }
        map.entry(d.child_name.clone()).or_insert_with(|| d.name.clone());
    }
    map
}

pub(super) fn tool_description(tool: &Res<'_>) -> Vec<u8> {
    let description = tool.get("description").bytes().into_owned();
    if !description.is_empty() {
        return description;
    }
    tool.get("function.description").bytes().into_owned()
}

fn tool_parameters<'a>(tool: &Res<'a>) -> Option<Res<'a>> {
    [
        "parameters",
        "parametersJsonSchema",
        "input_schema",
        "function.parameters",
        "function.parametersJsonSchema",
    ]
    .iter()
    .map(|p| tool.get(p))
    .find(Res::exists)
}

pub(super) fn descriptor_to_claude(d: &Descriptor<'_>, claude_name: &[u8]) -> Option<Vec<u8>> {
    let mut name = claude_name.to_vec();
    if name.is_empty() && !d.direct {
        name = d.name.clone();
    }
    let name = trim_space(&name).to_vec();
    if d.client_search {
        return Some(tool_search_tool_to_claude(&d.tool, claude_name));
    }
    let fallback = || common::sanitize_claude_function_name(&tool_name(&d.tool));
    match d.kind.as_slice() {
        b"function" => {
            let name = if name.is_empty() { fallback() } else { name };
            if name.is_empty() {
                return None;
            }
            let mut t = br#"{"name":"","description":"","input_schema":{"type":"object","properties":{}}}"#.to_vec();
            gj::set_str(&mut t, "name", name);
            let description = tool_description(&d.tool);
            if !description.is_empty() {
                gj::set_str(&mut t, "description", description);
            }
            let params = tool_parameters(&d.tool);
            let schema = common::normalize_claude_tool_input_schema(Some(params.as_ref().map_or(&b""[..], |p| &p.raw)));
            gj::set_raw(&mut t, "input_schema", schema);
            t = common::attach_cache_control(t, &d.tool);
            if !gj::get(&t, "cache_control").exists() {
                t = common::attach_cache_control(t, &d.tool.get("function"));
            }
            Some(t)
        }
        b"custom" => {
            let name = if name.is_empty() { fallback() } else { name };
            if name.is_empty() {
                return None;
            }
            let mut t = br#"{"name":"","description":"","input_schema":{"type":"object","properties":{"input":{"type":"string"}},"required":["input"]}}"#.to_vec();
            gj::set_str(&mut t, "name", name);
            let description = tool_description(&d.tool);
            if !description.is_empty() {
                gj::set_str(&mut t, "description", description);
            }
            if crate::xlate::apply_patch::is_custom_tool(&d.tool) {
                gj::set_str(&mut t, "description", crate::xlate::apply_patch::description(&d.tool));
                gj::set_raw(&mut t, "input_schema", crate::xlate::apply_patch::PARAMETERS);
            }
            Some(common::attach_cache_control(t, &d.tool))
        }
        b"web_search" => web_search_tool_to_claude(&d.tool),
        kind => {
            if unsupported_builtin(kind) || d.tool.get("name").bytes().is_empty() {
                return None;
            }
            Some(d.tool.raw.to_vec())
        }
    }
}

fn web_search_tool_to_claude(tool: &Res<'_>) -> Option<Vec<u8>> {
    let access = tool.get("external_web_access");
    if access.exists() && !access.bool() {
        return None;
    }
    let mut name = trim_space(&tool.get("name").bytes()).to_vec();
    if name.is_empty() {
        name = b"web_search".to_vec();
    }
    let mut t = br#"{"type":"web_search_20250305","name":""}"#.to_vec();
    gj::set_str(&mut t, "name", name);
    let max_uses = tool.get("max_uses");
    if max_uses.exists() {
        gj::set_int(&mut t, "max_uses", max_uses.int());
    }
    let domains = tool.get("filters.allowed_domains");
    if domains.is_array() {
        gj::set_raw(&mut t, "allowed_domains", &domains.raw);
    }
    let location = tool.get("user_location");
    if location.is_object() {
        gj::set_raw(&mut t, "user_location", &location.raw);
    }
    Some(t)
}

/// Claude-safe tool names: valid names are kept, invalid ones sanitized when that stays
/// unique, otherwise suffixed with a hash.
pub(crate) struct ToolNames {
    to_claude: HashMap<Vec<u8>, Vec<u8>>,
    from_claude: HashMap<Vec<u8>, Vec<u8>>,
}

fn valid_claude_name(name: &[u8]) -> bool {
    (1..=64).contains(&name.len())
        && name
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-')
}

impl ToolNames {
    pub(crate) fn build(root: &Res<'_>, tool_search: bool) -> Self {
        let descriptors = tool_descriptors(root, tool_search);
        let winners = tool_winners(&descriptors);
        Self::with_descriptors(root, &descriptors, &winners)
    }

    pub(crate) fn with_descriptors(
        root: &Res<'_>,
        descriptors: &[Descriptor<'_>],
        winners: &HashMap<Vec<u8>, usize>,
    ) -> Self {
        let mut names = ToolNames {
            to_claude: HashMap::new(),
            from_claude: HashMap::new(),
        };
        let mut taken: HashSet<Vec<u8>> = HashSet::new();
        let mut declared = vec![];
        for d in descriptors {
            if winners.get(&d.name) != Some(&d.order) {
                continue;
            }
            match d.kind.as_slice() {
                b"function" | b"custom" => declared.push(d.name.clone()),
                _ => names.assign(d.name.clone(), d.name.clone(), &mut taken),
            }
        }
        names.allocate(&declared, &mut taken);
        names.allocate(&history_tool_identities(root), &mut taken);
        names
    }

    pub(crate) fn claude_name(&self, identity: &[u8]) -> Vec<u8> {
        match self.to_claude.get(identity) {
            Some(name) => name.clone(),
            None => common::sanitize_claude_function_name(identity),
        }
    }

    pub(crate) fn identity(&self, claude_name: &[u8]) -> Vec<u8> {
        self.from_claude
            .get(claude_name)
            .cloned()
            .unwrap_or_else(|| claude_name.to_vec())
    }

    fn assign(&mut self, identity: Vec<u8>, name: Vec<u8>, taken: &mut HashSet<Vec<u8>>) {
        self.from_claude.insert(name.clone(), identity.clone());
        taken.insert(name.clone());
        self.to_claude.insert(identity, name);
    }

    fn allocate(&mut self, identities: &[Vec<u8>], taken: &mut HashSet<Vec<u8>>) {
        let mut changed = vec![];
        let mut seen = HashSet::new();
        for id in identities {
            if self.to_claude.contains_key(id) || id.is_empty() || !seen.insert(id.clone()) {
                continue;
            }
            if valid_claude_name(id) && !taken.contains(id) {
                self.assign(id.clone(), id.clone(), taken);
                continue;
            }
            changed.push(id.clone());
        }
        let mut count: BTreeMap<Vec<u8>, usize> = BTreeMap::new();
        for id in &changed {
            *count.entry(common::sanitize_claude_function_name(id)).or_default() += 1;
        }
        let mut hashed = vec![];
        for id in changed {
            let base = common::sanitize_claude_function_name(&id);
            if count[&base] == 1 && !taken.contains(&base) {
                self.assign(id, base, taken);
            } else {
                hashed.push(id);
            }
        }
        hashed.sort();
        for id in hashed {
            let mut base = common::sanitize_claude_function_name(&id);
            base.truncate(53);
            for n in 0.. {
                let mut seed = id.clone();
                if n > 0 {
                    seed.push(0);
                    seed.extend_from_slice(n.to_string().as_bytes());
                }
                let digest = common::hex(&Sha256::digest(&seed));
                let mut name = base.clone();
                name.push(b'_');
                name.extend_from_slice(&digest.as_bytes()[..10]);
                if !taken.contains(&name) {
                    self.assign(id, name, taken);
                    break;
                }
            }
        }
    }
}
