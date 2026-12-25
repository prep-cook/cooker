//! Declared tools of a Responses request and their Chat names.

use super::*;

// ---------------------------------------------------------------------------------------
// Tool declarations and Chat names (openai_openai-responses_tools.go)

const NAME_LIMIT: usize = 64;

/// One function or custom tool declaration and its Chat Completions name.
#[derive(Clone, Debug)]
pub(crate) struct Declaration {
    pub tool: Vec<u8>,
    pub chat_name: Vec<u8>,
    pub local_name: Vec<u8>,
    pub namespace: Vec<u8>,
    pub custom: bool,
}

/// rawResponsesNamespaceQualifiedName (the namespace is not trimmed).
fn raw_qualified(namespace: &[u8], child: &[u8]) -> Vec<u8> {
    let child = trim_space(child);
    if child.is_empty() || namespace.is_empty() || child.starts_with(b"mcp__") {
        return child.to_vec();
    }
    if child == namespace || child.starts_with(&[namespace, b"__"].concat()) {
        return child.to_vec();
    }
    if namespace.ends_with(b"__") {
        return [namespace, child].concat();
    }
    [namespace, b"__", child].concat()
}

/// capResponsesChatToolName: the last 64 bytes, without leading `_` or `-`.
fn cap_name(name: &[u8]) -> Vec<u8> {
    if name.len() <= NAME_LIMIT {
        return name.to_vec();
    }
    let truncated = &name[name.len() - NAME_LIMIT..];
    let start = truncated.iter().position(|&c| c != b'_' && c != b'-');
    match start {
        Some(start) => truncated[start..].to_vec(),
        None => truncated.to_vec(),
    }
}

fn qualify(namespace: &[u8], child: &[u8]) -> Vec<u8> {
    cap_name(&raw_qualified(namespace, child))
}

fn tool_name(tool: &Res<'_>) -> Vec<u8> {
    crate::xlate::claude_responses::tool_name(tool)
}

/// walkResponsesToolDeclarations: function and custom tools from `tools` and
/// `additional_tools`, namespace children qualified, long names disambiguated.
fn declarations(root: &Res<'_>) -> Vec<Declaration> {
    let mut out: Vec<Declaration> = vec![];
    let mut emit = |tool: &Res<'_>, namespace: &[u8]| {
        let custom = match trim_space(&tool.get("type").bytes()) {
            b"" | b"function" => false,
            b"custom" => true,
            _ => return,
        };
        let local = tool_name(tool);
        if local.is_empty() {
            return;
        }
        out.push(Declaration {
            tool: tool.raw.to_vec(),
            chat_name: qualify(namespace, &local),
            local_name: local,
            namespace: namespace.to_vec(),
            custom,
        });
    };
    let mut scan = |tools: Res<'_>| {
        if !tools.is_array() {
            return;
        }
        tools.each(|_, tool| {
            if trim_space(&tool.get("type").bytes()) == b"namespace" {
                let children = tool.get("tools");
                if children.is_array() {
                    let namespace = trim_space(&tool.get("name").bytes()).to_vec();
                    children.each(|_, child| {
                        emit(&child, &namespace);
                        true
                    });
                }
                return true;
            }
            emit(&tool, b"");
            true
        });
    };
    scan(root.get("tools"));
    let input = root.get("input");
    if input.is_array() {
        input.each(|_, item| {
            if item.get("type").bytes().as_ref() == b"additional_tools" {
                scan(item.get("tools"));
            }
            true
        });
    }
    disambiguate(&mut out);
    out
}

/// disambiguateResponsesChatToolNames: capped long names that collide with another
/// identity (or with an ambiguous local name) get `_1`, `_2`, ... suffixes.
fn disambiguate(declarations: &mut [Declaration]) {
    let mut claimed: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
    let claim =
        |claimed: &mut HashMap<Vec<u8>, Vec<u8>>, candidate: &[u8], identity: &[u8]| match claimed.get(candidate) {
            None => {
                claimed.insert(candidate.to_vec(), identity.to_vec());
                true
            }
            Some(owner) => owner == identity,
        };
    let mut long = vec![];
    let mut identities = vec![];
    // Local name -> owning identity; empty: several identities.
    let mut local_owners: Vec<(Vec<u8>, Vec<u8>)> = vec![];
    for (i, d) in declarations.iter().enumerate() {
        let identity = raw_qualified(&d.namespace, &d.local_name);
        if identity.len() > NAME_LIMIT {
            long.push(i);
        } else {
            claim(&mut claimed, &identity, &identity);
        }
        let local = &d.local_name;
        if !(local.is_empty() || *local == identity || local.len() > NAME_LIMIT) {
            match local_owners.iter_mut().find(|(l, _)| l == local) {
                None => local_owners.push((local.clone(), identity.clone())),
                Some((_, owner)) if !owner.is_empty() && *owner != identity => owner.clear(),
                _ => {}
            }
        }
        identities.push(identity);
    }
    let mut ambiguous: HashSet<Vec<u8>> = HashSet::new();
    for (local, owner) in &local_owners {
        claim(&mut claimed, local, owner);
        if owner.is_empty() {
            ambiguous.insert(local.clone());
        }
    }
    for i in long {
        let identity = &identities[i];
        let name = declarations[i].chat_name.clone();
        if !ambiguous.contains(&name) && claim(&mut claimed, &name, identity) {
            continue;
        }
        for suffix in 1.. {
            let candidate = cap_name(&[&name[..], format!("_{suffix}").as_bytes()].concat());
            if ambiguous.contains(&candidate) {
                continue;
            }
            if claim(&mut claimed, &candidate, identity) {
                declarations[i].chat_name = candidate;
                break;
            }
        }
    }
}

/// responsesToolIndex: Chat names for declared tools and their reverse identities.
pub(crate) struct ToolIndex {
    declarations: Vec<Declaration>,
    pub by_chat: HashMap<Vec<u8>, Declaration>,
    by_identity: HashMap<(Vec<u8>, Vec<u8>), Vec<u8>>,
    by_raw: HashMap<Vec<u8>, Vec<u8>>,
    /// Empty: several distinct emitted tools share the local name.
    by_local: HashMap<Vec<u8>, Vec<u8>>,
    pub custom: HashSet<Vec<u8>>,
}

impl ToolIndex {
    pub(crate) fn new(root: &Res<'_>) -> Self {
        let mut index = ToolIndex {
            declarations: vec![],
            by_chat: HashMap::new(),
            by_identity: HashMap::new(),
            by_raw: HashMap::new(),
            by_local: HashMap::new(),
            custom: HashSet::new(),
        };
        for d in declarations(root) {
            index.declarations.push(d.clone());
            index
                .by_identity
                .entry((d.namespace.clone(), d.local_name.clone()))
                .or_insert_with(|| d.chat_name.clone());
            index
                .by_raw
                .entry(raw_qualified(&d.namespace, &d.local_name))
                .or_insert_with(|| d.chat_name.clone());
            if index.by_chat.contains_key(&d.chat_name) {
                continue;
            }
            match index.by_local.get_mut(&d.local_name) {
                Some(existing) => existing.clear(),
                None => {
                    index.by_local.insert(d.local_name.clone(), d.chat_name.clone());
                }
            }
            if d.custom {
                index.custom.insert(d.chat_name.clone());
            }
            index.by_chat.insert(d.chat_name.clone(), d);
        }
        index
    }

    pub(crate) fn from_raw(raw: &[u8]) -> Self {
        Self::new(&gj::parse(raw))
    }

    pub(crate) fn namespace_name(&self, namespace: &[u8], name: &[u8]) -> Vec<u8> {
        if let Some(chat) = self.by_identity.get(&(namespace.to_vec(), name.to_vec())) {
            return chat.clone();
        }
        self.avoid_alias(qualify(namespace, name))
    }

    pub(crate) fn canonical_name(&self, name: &[u8]) -> Vec<u8> {
        if self.by_chat.contains_key(name) {
            return name.to_vec();
        }
        if let Some(chat) = self.by_raw.get(name) {
            return chat.clone();
        }
        if let Some(chat) = self.by_local.get(name).filter(|c| !c.is_empty()) {
            return chat.clone();
        }
        self.avoid_alias(cap_name(name))
    }

    fn avoid_alias(&self, candidate: Vec<u8>) -> Vec<u8> {
        if !self.by_chat.contains_key(&candidate) {
            return candidate;
        }
        (1..)
            .map(|suffix| cap_name(&[&candidate[..], format!("_{suffix}").as_bytes()].concat()))
            .find(|variant| !self.by_chat.contains_key(variant))
            .unwrap()
    }

    /// applyIdentity: the declared local name and namespace for a Chat name.
    pub(crate) fn apply_identity(&self, item: &mut Vec<u8>, qualified: &[u8], path: &str) {
        let mut name = trim_space(qualified).to_vec();
        let mut namespace = vec![];
        if let Some(d) = self.by_chat.get(&name) {
            name = d.local_name.clone();
            namespace = d.namespace.clone();
        }
        let at = |key: &str| {
            if path.is_empty() {
                key.to_owned()
            } else {
                format!("{path}.{key}")
            }
        };
        gj::set_str(item, &at("name"), &name);
        if namespace.is_empty() {
            gj::delete(item, &at("namespace"));
        } else {
            gj::set_str(item, &at("namespace"), &namespace);
        }
    }

    pub(crate) fn single_custom_name(&self) -> (Vec<u8>, bool) {
        if self.custom.len() == 1 {
            let name = self.custom.iter().next().unwrap().clone();
            return (name, self.by_chat.len() == 1);
        }
        (vec![], false)
    }

    pub(crate) fn is_apply_patch(&self, name: &[u8]) -> bool {
        self.by_chat
            .get(name)
            .is_some_and(|d| d.custom && crate::xlate::apply_patch::is_custom_tool(&gj::parse(&d.tool)))
    }

    pub(crate) fn has_apply_patch(&self) -> bool {
        self.by_chat.keys().any(|name| self.is_apply_patch(name))
    }

    /// The Chat Completions `tools`, one per distinct Chat name.
    pub(super) fn chat_tools(&self) -> Vec<Vec<u8>> {
        let mut seen: HashSet<&[u8]> = HashSet::new();
        let mut out = vec![];
        for d in &self.declarations {
            if seen.contains(d.chat_name.as_slice()) {
                continue;
            }
            let tool = gj::parse(&d.tool);
            let converted = if d.custom {
                custom_tool(&tool, &d.chat_name)
            } else {
                function_tool(&tool, &d.chat_name)
            };
            if let Some(converted) = converted {
                out.push(converted);
                seen.insert(&d.chat_name);
            }
        }
        out
    }
}

fn override_name(tool: &Res<'_>, name: &[u8]) -> Vec<u8> {
    let name = trim_space(name);
    if name.is_empty() {
        tool_name(tool)
    } else {
        name.to_vec()
    }
}

/// convertResponsesCustomToolToOpenAIChat.
fn custom_tool(tool: &Res<'_>, name: &[u8]) -> Option<Vec<u8>> {
    let name = override_name(tool, name);
    if name.is_empty() {
        return None;
    }
    let mut out = br#"{"type":"function","function":{"name":"","description":"","parameters":{"type":"object","properties":{"input":{"type":"string"}},"required":["input"]}}}"#.to_vec();
    gj::set_str(&mut out, "function.name", &name);
    let description = tool_description(tool);
    if !description.is_empty() {
        gj::set_str(&mut out, "function.description", &description);
    }
    if crate::xlate::apply_patch::is_custom_tool(tool) {
        gj::set_str(
            &mut out,
            "function.description",
            crate::xlate::apply_patch::description(tool),
        );
        gj::set_raw(&mut out, "function.parameters", crate::xlate::apply_patch::PARAMETERS);
    }
    Some(out)
}

/// convertResponsesFunctionToolToOpenAIChat.
fn function_tool(tool: &Res<'_>, name: &[u8]) -> Option<Vec<u8>> {
    let name = override_name(tool, name);
    if name.is_empty() {
        return None;
    }
    let mut out = br#"{"type":"function","function":{"name":"","description":"","parameters":{}}}"#.to_vec();
    gj::set_str(&mut out, "function.name", &name);
    let description = tool_description(tool);
    if !description.is_empty() {
        gj::set_str(&mut out, "function.description", &description);
    }
    if let Some(parameters) = tool_parameters(tool) {
        gj::set_raw(&mut out, "function.parameters", &parameters.raw);
    }
    Some(out)
}

/// responsesToolOutputText.
pub(super) fn tool_output_text(output: &Res<'_>) -> Vec<u8> {
    if output.kind == Kind::String {
        return output.s.to_vec();
    }
    if output.is_array() {
        let mut out = vec![];
        output.each(|_, part| {
            if part.kind == Kind::String {
                out.extend_from_slice(&part.s);
            } else {
                let text = part.get("text");
                if text.exists() {
                    out.extend_from_slice(&text.bytes());
                }
            }
            true
        });
        return out;
    }
    output.raw.to_vec()
}

/// unwrapCustomToolInput: the `input` of the arguments, else the arguments.
pub(crate) fn unwrap_custom_tool_input(arguments: &[u8]) -> Vec<u8> {
    let v = gj::get(arguments, "input");
    if !v.exists() {
        return arguments.to_vec();
    }
    if v.kind == Kind::String {
        v.s.to_vec()
    } else {
        v.raw.to_vec()
    }
}
