//! Responses tool declarations shared by the Responses converters
//! (internal/util/responses_tools.go).

use std::collections::{HashMap, HashSet};

use crate::json::{self as gj, Kind, Res};
use sha2::{Digest, Sha256};

use crate::xlate::antigravity_support::claude_responses::qualify_namespace_name;
use crate::xlate::common::{sanitize_function_name, trim_space};

mod gemini;
pub(crate) use gemini::gemini_function_declarations;

/// util.ResponsesToolIdentity: the client-side identity behind an upstream function name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Identity {
    pub name: Vec<u8>,
    pub namespace: Vec<u8>,
    pub custom: bool,
    /// From the winning original declaration, never from the upstream name.
    pub apply_patch: bool,
    /// The function shim standing in for a client-executed `tool_search` declaration.
    pub tool_search: bool,
}

/// util.ResponsesToolSearchFunctionName: the function exposed for a client tool_search.
pub(crate) const TOOL_SEARCH_NAME: &[u8] = b"tool_search";
/// util.ResponsesClientToolSearchKey: the forward-map key of the client tool_search shim.
/// The NUL byte cannot appear in a declared tool name.
pub(crate) const CLIENT_TOOL_SEARCH_KEY: &[u8] = b"\x00client_tool_search";
const TOOL_SEARCH_DEFAULT_PARAMETERS: &[u8] = br#"{"type":"object","properties":{"query":{"type":"string","description":"Search query for deferred tools."},"limit":{"type":"number","description":"Maximum number of tools to return."}},"required":["query"],"additionalProperties":false}"#;
/// util.ResponsesDiscoveredToolPriority: tools loaded by a tool_search_output.
const DISCOVERED_PRIORITY: u8 = 2;

/// util.IsResponsesClientToolSearchItem: a tool_search_call or tool_search_output of a
/// client-executed search (hosted search sets `execution` to "server").
pub(crate) fn is_client_tool_search_item(item: &Res<'_>) -> bool {
    matches!(trim_space(&item.get("execution").bytes()), b"" | b"client")
}

/// Whether `tool` declares a namespace. [`descriptors`] copies its name for each nested tool,
/// so whatever bounds those copies must recognise it the same way.
pub(crate) fn is_namespace(tool: &Res<'_>) -> bool {
    trim_space(&tool.get("type").bytes()) == b"namespace"
}

/// util.ResponsesToolDescriptor.
pub(crate) struct Descriptor<'a> {
    pub name: Vec<u8>,
    pub local_name: Vec<u8>,
    pub namespace: Vec<u8>,
    pub custom: bool,
    pub tool: Res<'a>,
    priority: u8,
    direct: bool,
    pub order: usize,
    /// A client-executed tool_search declaration.
    client_search: bool,
}

fn precedence(d: &Descriptor<'_>) -> (u8, bool, usize) {
    (d.priority, !d.direct, d.order)
}

fn tool_name(tool: &Res<'_>) -> Vec<u8> {
    let name = trim_space(&tool.get("name").bytes()).to_vec();
    if !name.is_empty() {
        return name;
    }
    trim_space(&tool.get("function.name").bytes()).to_vec()
}

/// util.ResponsesToolDescription.
pub(crate) fn tool_description(tool: &Res<'_>) -> Vec<u8> {
    let description = tool.get("description").bytes();
    if !description.is_empty() {
        return description.into_owned();
    }
    tool.get("function.description").bytes().into_owned()
}

/// util.ResponsesToolParameters.
pub(crate) fn tool_parameters<'a>(tool: &Res<'a>) -> Option<Res<'a>> {
    [
        "parameters",
        "parametersJsonSchema",
        "input_schema",
        "function.parameters",
        "function.parametersJsonSchema",
    ]
    .iter()
    .map(|path| tool.get(*path))
    .find(Res::exists)
}

/// util.CollectResponsesToolDescriptors: function and custom tools from `tools` and from
/// `additional_tools` input items, with namespace children qualified.
pub(crate) fn descriptors<'a>(root: &Res<'a>) -> Vec<Descriptor<'a>> {
    descriptors_with(root, false)
}

/// collectResponsesToolDescriptors: with `client_search`, also the client tool_search
/// declaration and the tools its `tool_search_output` items loaded; when a client search is
/// declared, `defer_loading` tools stay out until a search loads them.
fn descriptors_with<'a>(root: &Res<'a>, client_search: bool) -> Vec<Descriptor<'a>> {
    let mut sources: Vec<(Res<'a>, u8)> = vec![];
    let tools = root.get("tools");
    if tools.is_array() {
        sources.push((tools, 0));
    }
    let input = root.get("input");
    if input.is_array() {
        input.each(|_, item| {
            if item.get("type").bytes().as_ref() == b"additional_tools" {
                let tools = item.get("tools");
                if tools.is_array() {
                    sources.push((tools, 1));
                }
            }
            true
        });
        if client_search {
            input.each(|_, item| {
                if item.get("type").bytes().as_ref() == b"tool_search_output" && is_client_tool_search_item(&item) {
                    let tools = item.get("tools");
                    if tools.is_array() {
                        sources.push((tools, DISCOVERED_PRIORITY));
                    }
                }
                true
            });
        }
    }
    let mut out: Vec<Descriptor<'a>> = vec![];
    let mut add = |tool: &Res<'a>,
                   name: Vec<u8>,
                   local: Vec<u8>,
                   namespace: Vec<u8>,
                   custom: bool,
                   priority: u8,
                   direct: bool,
                   search: bool| {
        if name.is_empty() {
            return;
        }
        let order = out.len();
        out.push(Descriptor {
            name,
            local_name: local,
            namespace,
            custom,
            tool: tool.clone(),
            priority,
            direct,
            order,
            client_search: search,
        });
    };
    for (tools, priority) in sources {
        tools.each(|_, tool| {
            match trim_space(&tool.get("type").bytes()) {
                kind @ (b"" | b"function" | b"custom") => {
                    let name = tool_name(&tool);
                    add(
                        &tool,
                        name.clone(),
                        name,
                        vec![],
                        kind == b"custom",
                        priority,
                        true,
                        false,
                    );
                }
                _ if is_namespace(&tool) => {
                    let namespace = trim_space(&tool.get("name").bytes()).to_vec();
                    let mut children = tool.get("tools");
                    if !children.is_array() {
                        children = tool.get("children");
                    }
                    if children.is_array() {
                        children.each(|_, child| {
                            let child_name = tool_name(&child);
                            if child_name.is_empty() {
                                return true;
                            }
                            let qualified = qualify_namespace_name(&namespace, &child_name);
                            if let kind @ (b"" | b"function" | b"custom") = trim_space(&child.get("type").bytes()) {
                                add(
                                    &child,
                                    qualified,
                                    child_name,
                                    namespace.clone(),
                                    kind == b"custom",
                                    priority,
                                    false,
                                    false,
                                );
                            }
                            true
                        });
                    }
                }
                b"tool_search"
                    if client_search
                        && priority < DISCOVERED_PRIORITY
                        && trim_space(&tool.get("execution").bytes()) == b"client" =>
                {
                    let name = TOOL_SEARCH_NAME.to_vec();
                    add(&tool, name.clone(), name, vec![], false, priority, true, true);
                }
                _ => {}
            }
            true
        });
    }
    if !client_search || !out.iter().any(|d| d.client_search) {
        return out;
    }
    let mut kept: Vec<Descriptor<'a>> = out
        .into_iter()
        .filter(|d| d.client_search || d.priority == DISCOVERED_PRIORITY || !d.tool.get("defer_loading").bool())
        .collect();
    for (order, d) in kept.iter_mut().enumerate() {
        d.order = order;
    }
    kept
}

/// util.CollectResponsesToolWinners: per name, top-level beats additional_tools, direct
/// beats namespaced, then first wins. Values are descriptor orders.
pub(crate) fn winners(descriptors: &[Descriptor<'_>]) -> HashMap<Vec<u8>, usize> {
    let mut winners: HashMap<Vec<u8>, usize> = HashMap::new();
    for d in descriptors {
        let better = winners
            .get(&d.name)
            .is_none_or(|&w| precedence(d) < precedence(&descriptors[w]));
        if better {
            winners.insert(d.name.clone(), d.order);
        }
    }
    winners
}

/// sanitizeResponsesToolNames: Gemini-safe names; names whose sanitized forms collide get
/// a sha256-derived suffix, assigned in sorted name order.
fn sanitize_names(names: &[&[u8]]) -> HashMap<Vec<u8>, Vec<u8>> {
    let mut seen: HashSet<&[u8]> = HashSet::new();
    let mut base_counts: HashMap<Vec<u8>, usize> = HashMap::new();
    for &name in names {
        if name.is_empty() || !seen.insert(name) {
            continue;
        }
        *base_counts.entry(sanitize_function_name(name)).or_default() += 1;
    }
    let mut unique: Vec<&[u8]> = seen.into_iter().collect();
    unique.sort_unstable();
    let mut out = HashMap::new();
    let mut used: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
    for name in unique {
        let base = sanitize_function_name(name);
        let mapped = if base_counts[&base] > 1 || used.contains_key(&base) {
            disambiguate(&base, name, &used)
        } else {
            base
        };
        used.insert(mapped.clone(), name.to_vec());
        out.insert(name.to_vec(), mapped);
    }
    out
}

/// util.functionNamesFromRequest: declared function names of a request's `tools`
/// (nested `tools`, Gemini declarations, OpenAI `function.name`, then `name`).
fn function_names_from_request(raw: &[u8]) -> Vec<Vec<u8>> {
    fn collect(tool: &Res<'_>, names: &mut Vec<Vec<u8>>) {
        let nested = tool.get("tools");
        if nested.is_array() {
            nested.each(|_, t| {
                collect(&t, names);
                true
            });
            return;
        }
        let mut declared = false;
        for key in ["functionDeclarations", "function_declarations"] {
            let declarations = tool.get(key);
            if declarations.is_array() {
                declared = true;
                declarations.each(|_, d| {
                    let name = d.get("name").bytes();
                    if !name.is_empty() {
                        names.push(name.into_owned());
                    }
                    true
                });
            }
        }
        if declared {
            return;
        }
        for path in ["function.name", "name"] {
            let name = tool.get(path).bytes();
            if !name.is_empty() {
                names.push(name.into_owned());
                return;
            }
        }
    }
    if raw.is_empty() || !gj::valid(raw) {
        return vec![];
    }
    let tools = gj::get(raw, "tools");
    let mut names = vec![];
    if tools.is_array() {
        tools.each(|_, tool| {
            collect(&tool, &mut names);
            true
        });
    }
    names
}

/// util.SanitizedFunctionNameMap: declared name -> collision-free Gemini-safe name.
pub(crate) fn sanitized_function_name_map(raw: &[u8]) -> HashMap<Vec<u8>, Vec<u8>> {
    let names = function_names_from_request(raw);
    let names: Vec<&[u8]> = names.iter().map(Vec::as_slice).collect();
    sanitize_names(&names)
}

/// util.MapSanitizedFunctionName: the request-specific name, else the sanitized name.
pub(crate) fn map_sanitized_function_name(map: &HashMap<Vec<u8>, Vec<u8>>, name: &[u8]) -> Vec<u8> {
    match map.get(name) {
        Some(mapped) if !mapped.is_empty() => mapped.clone(),
        _ => sanitize_function_name(name),
    }
}

/// util.DisambiguatedToolNameMap: sanitized name -> declared name, for names that changed.
pub(crate) fn disambiguated_tool_name_map(raw: &[u8]) -> HashMap<Vec<u8>, Vec<u8>> {
    sanitized_function_name_map(raw)
        .into_iter()
        .filter(|(original, sanitized)| original != sanitized)
        .map(|(original, sanitized)| (sanitized, original))
        .collect()
}

fn disambiguate(base: &[u8], original: &[u8], used: &HashMap<Vec<u8>, Vec<u8>>) -> Vec<u8> {
    for attempt in 0u64.. {
        let mut hasher = Sha256::new();
        hasher.update(original);
        hasher.update(format!("\x00{attempt}"));
        let digest = hasher.finalize();
        let suffix = format!("_{}", crate::xlate::common::hex(&digest[..6]));
        let prefix = &base[..base.len().min(64 - suffix.len())];
        let candidate = [prefix, suffix.as_bytes()].concat();
        if !used.contains_key(&candidate) {
            return candidate;
        }
    }
    unreachable!("an unused suffix always exists")
}

/// util.ResponsesToolReverseIdentityMap over a raw Responses request (or a `request`
/// wrapper holding one).
pub(crate) fn reverse_identity_map(raw: &[u8]) -> HashMap<Vec<u8>, Identity> {
    if raw.is_empty() || !gj::valid(raw) {
        return HashMap::new();
    }
    let mut root = gj::parse(raw);
    let req = root.get("request");
    if req.exists() && (req.get("model").exists() || req.get("input").exists() || req.get("tools").exists()) {
        root = req;
    }
    gemini::assign_names(&root, false).2
}

/// util.MapResponsesClientToolSearchName: the Gemini name of the client tool_search shim.
pub(crate) fn client_tool_search_name(forward: &HashMap<Vec<u8>, Vec<u8>>) -> Vec<u8> {
    match forward.get(CLIENT_TOOL_SEARCH_KEY) {
        Some(mapped) if !mapped.is_empty() => mapped.clone(),
        _ => TOOL_SEARCH_NAME.to_vec(),
    }
}

/// util.ConvertResponsesToolChoiceToGemini: the `functionCallingConfig` object.
pub(crate) fn tool_choice_to_gemini(choice: &Res<'_>, forward: &HashMap<Vec<u8>, Vec<u8>>) -> Option<Vec<u8>> {
    if !choice.exists() {
        return None;
    }
    let mode_of = |s: &[u8]| -> Option<&'static str> {
        match crate::xlate::common::go_lower(trim_space(s)).as_slice() {
            b"none" => Some("NONE"),
            b"auto" => Some("AUTO"),
            b"required" | b"any" => Some("ANY"),
            _ => None,
        }
    };
    let mut mode = None;
    let mut allowed: Vec<Vec<u8>> = vec![];
    if choice.kind == Kind::String {
        mode = mode_of(&choice.s);
    } else if choice.is_object() {
        let kind = crate::xlate::common::go_lower(trim_space(&choice.get("type").bytes()));
        match kind.as_slice() {
            b"tool_search" => {
                mode = Some("ANY");
                allowed.push(client_tool_search_name(forward));
            }
            b"function" | b"custom" | b"tool" | b"" => {
                mode = Some("ANY");
                let first = |paths: [&str; 3]| -> Vec<u8> {
                    paths
                        .iter()
                        .map(|p| trim_space(&choice.get(*p).bytes()).to_vec())
                        .find(|v| !v.is_empty())
                        .unwrap_or_default()
                };
                let mut name = first(["name", "function.name", "custom.name"]);
                let namespace = first(["namespace", "function.namespace", "custom.namespace"]);
                if !namespace.is_empty() {
                    name = qualify_namespace_name(&namespace, &name);
                }
                if !name.is_empty() {
                    allowed.push(map_sanitized_function_name(forward, &name));
                }
            }
            other => mode = mode_of(other),
        }
    }
    let mode = mode?;
    let mut cfg = br#"{"mode":""}"#.to_vec();
    gj::set_str(&mut cfg, "mode", mode);
    if !allowed.is_empty() {
        gj::set_strs(&mut cfg, "allowedFunctionNames", &allowed);
    }
    Some(cfg)
}

/// util.UnwrapResponsesCustomToolInput: the `input` of `{"input": ...}` arguments, a bare
/// JSON string's value, or the trimmed arguments.
pub(crate) fn unwrap_custom_tool_input(arguments: &[u8]) -> Vec<u8> {
    let arguments = trim_space(arguments);
    if arguments.is_empty() || arguments == b"{}" {
        return vec![];
    }
    if gj::valid(arguments) {
        let parsed = gj::parse(arguments);
        let v = parsed.get("input");
        if v.exists() {
            return if v.kind == Kind::String {
                v.s.to_vec()
            } else {
                v.raw.to_vec()
            };
        }
        if parsed.kind == Kind::String {
            return parsed.s.to_vec();
        }
    }
    arguments.to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colliding_sanitized_names_get_go_hash_suffixes() {
        // "a b" and "a_b" both sanitize to "a_b" ("." is allowed and stays); Go suffixes
        // every colliding name with sha256("<name>\x00<attempt>")[:6] in hex.
        let names: [&[u8]; 3] = [b"a_b", b"a b", b"a.b"];
        let out = sanitize_names(&names);
        assert_eq!(out[&b"a.b".to_vec()], b"a.b");
        let expect = |name: &[u8]| {
            let digest = Sha256::digest([name, b"\x000"].concat());
            format!("a_b_{}", crate::xlate::common::hex(&digest[..6])).into_bytes()
        };
        assert_eq!(out[&b"a b".to_vec()], expect(b"a b"));
        assert_eq!(out[&b"a_b".to_vec()], expect(b"a_b"));
        assert_ne!(out[&b"a b".to_vec()], out[&b"a_b".to_vec()]);
    }

    #[test]
    fn namespace_children_fall_back_to_children_key() {
        let raw = br#"{"tools":[{"type":"namespace","name":"ns","children":[{"type":"function","name":"run"}]}]}"#;
        let (decls, forward, reverse) = gemini_function_declarations(&gj::parse(raw));
        assert_eq!(decls.len(), 1);
        assert_eq!(forward[&b"run".to_vec()], b"ns__run");
        assert_eq!(reverse[&b"ns__run".to_vec()].namespace, b"ns");
    }

    // Go internal/util/responses_tools_test.go cases the translator goldens cannot
    // harvest (they only see the translated request); expectations were checked against
    // Go's BuildGeminiFunctionDeclarations at ae3ee3be.

    #[test]
    fn dotted_user_tool_keeps_its_name_beside_the_tool_search_shim() {
        let raw = br#"{"tools":[{"type":"function","name":"tool.search","description":"dotted user tool"},{"type":"tool_search","execution":"client","description":"client search"}]}"#;
        let (decls, forward, reverse) = gemini_function_declarations(&gj::parse(raw));
        let names: Vec<_> = decls.iter().map(|d| gj::get(d, "name").bytes().to_vec()).collect();
        assert_eq!(names, [b"tool.search".to_vec(), b"tool_search".to_vec()]);
        assert_eq!(client_tool_search_name(&forward), b"tool_search");
        assert_eq!(forward[&b"tool.search".to_vec()], b"tool.search");
        let dotted = &reverse[&b"tool.search".to_vec()];
        assert!(!dotted.tool_search && dotted.name == b"tool.search");
        assert!(reverse[&b"tool_search".to_vec()].tool_search);
    }

    #[test]
    fn response_identities_match_request_names() {
        let raw = br#"{"tools":[{"type":"function","name":"a b"},{"type":"function","name":"a_b"},{"type":"namespace","name":"ns","tools":[{"type":"function","name":"lookup"}]},{"type":"function","name":"tool_search"},{"type":"tool_search","execution":"client"}]}"#;
        let (decls, forward, expected) = gemini_function_declarations(&gj::parse(raw));
        let reverse = reverse_identity_map(raw);
        assert_eq!(decls.len(), 5);
        assert_eq!(reverse.len(), expected.len());
        for (name, identity) in expected {
            let actual = &reverse[&name];
            assert_eq!(
                (&actual.name, &actual.namespace, actual.tool_search),
                (&identity.name, &identity.namespace, identity.tool_search)
            );
        }
        assert_eq!(forward[b"lookup".as_slice()], b"ns__lookup");
        assert!(reverse[&client_tool_search_name(&forward)].tool_search);
    }

    #[test]
    fn tool_search_shim_parameters_fall_back_only_for_a_non_object() {
        let schema = |params: &str| {
            let raw = format!(r#"{{"tools":[{{"type":"tool_search","execution":"client","parameters":{params}}}]}}"#);
            let (decls, _, _) = gemini_function_declarations(&gj::parse(raw.as_bytes()));
            assert_eq!(decls.len(), 1);
            gj::get(&decls[0], "parametersJsonSchema").raw().to_vec()
        };
        // Not an object: the default schema.
        assert_eq!(schema("[1]"), TOOL_SEARCH_DEFAULT_PARAMETERS);
        // An object that cleans to an empty object keeps it (no default).
        assert_eq!(schema(r##"{"$ref":"#/$defs/A","$defs":{"A":true}}"##), b"{}");
    }

    #[test]
    fn server_executed_tool_search_is_dropped() {
        let raw = br#"{"tools":[{"type":"tool_search"},{"type":"tool_search","execution":"server"}]}"#;
        let (decls, forward, reverse) = gemini_function_declarations(&gj::parse(raw));
        assert!(decls.is_empty() && forward.is_empty() && reverse.is_empty());
    }
}
