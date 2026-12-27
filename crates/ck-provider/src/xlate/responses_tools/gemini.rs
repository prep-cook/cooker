//! Responses tools as Gemini function declarations.

use super::*;
use crate::gemini_schema::{SchemaWork, for_gemini_json_schema};

/// util.BuildGeminiFunctionDeclarations: Gemini `functionDeclarations`, the forward map
/// (Responses name to Gemini name) and the reverse identity map.
pub(crate) type Declarations = (Vec<Vec<u8>>, HashMap<Vec<u8>, Vec<u8>>, HashMap<Vec<u8>, Identity>);

pub(crate) fn gemini_function_declarations(root: &Res<'_>) -> Declarations {
    let descriptors = descriptors_with(root, true);
    let winning = winning_descriptors(&descriptors);
    let search_history = has_search_history(root);
    let mut declarations = vec![];
    let mut forward: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
    let mut reverse: HashMap<Vec<u8>, Identity> = HashMap::new();
    if winning.is_empty() {
        if search_history {
            forward.insert(CLIENT_TOOL_SEARCH_KEY.to_vec(), TOOL_SEARCH_NAME.to_vec());
            forward.insert(TOOL_SEARCH_NAME.to_vec(), TOOL_SEARCH_NAME.to_vec());
            reverse.insert(TOOL_SEARCH_NAME.to_vec(), search_shim(TOOL_SEARCH_NAME));
        }
        return (declarations, forward, reverse);
    }
    let client_search = winning.iter().any(|d| d.client_search);
    let names: Vec<&[u8]> = winning
        .iter()
        .filter(|d| !d.client_search)
        .map(|d| d.name.as_slice())
        .collect();
    let user_owns_tool_search = names.contains(&TOOL_SEARCH_NAME);
    let mut sanitized = sanitize_names(&names);
    let mut search_name = vec![];
    if client_search || search_history {
        search_name = reserve_search_name(&mut sanitized, user_owns_tool_search);
        forward.insert(CLIENT_TOOL_SEARCH_KEY.to_vec(), search_name.clone());
        forward.insert(search_name.clone(), search_name.clone());
        if !user_owns_tool_search {
            forward.insert(TOOL_SEARCH_NAME.to_vec(), search_name.clone());
        }
        reverse.insert(search_name.clone(), search_shim(TOOL_SEARCH_NAME));
    }
    let mut work = SchemaWork::default();
    for d in &winning {
        let gemini_name = if d.client_search {
            search_name.clone()
        } else {
            match sanitized.get(&d.name) {
                Some(mapped) if !mapped.is_empty() => mapped.clone(),
                _ => sanitize_function_name(&d.name),
            }
        };
        if !d.client_search {
            forward.insert(d.name.clone(), gemini_name.clone());
        }
        forward.insert(gemini_name.clone(), gemini_name.clone());
        let apply_patch = crate::xlate::apply_patch::is_custom_tool(&d.tool);
        let identity = Identity {
            name: d.local_name.clone(),
            namespace: d.namespace.clone(),
            custom: d.custom,
            apply_patch,
            tool_search: d.client_search,
        };
        if !d.client_search && d.name != gemini_name {
            reverse.insert(d.name.clone(), identity.clone());
        }
        reverse.insert(gemini_name.clone(), identity);

        declarations.push(function_declaration(d, &gemini_name, apply_patch, &mut work));
    }
    add_local_aliases(&mut forward, &winning);
    (declarations, forward, reverse)
}

/// The winning descriptor of each name, in declaration order.
fn winning_descriptors<'d, 'a>(descriptors: &'d [Descriptor<'a>]) -> Vec<&'d Descriptor<'a>> {
    // Winners per name, kept apart for the client tool_search shim and a user tool of the
    // same name.
    let mut winners: HashMap<(&[u8], bool), usize> = HashMap::new();
    for d in descriptors {
        let key = (d.name.as_slice(), d.client_search);
        let better = winners.get(&key).is_none_or(|&w| {
            let c = &descriptors[w];
            if d.priority != c.priority {
                d.priority < c.priority
            } else if d.direct != c.direct {
                d.direct
            } else {
                d.order < c.order
            }
        });
        if better {
            winners.insert(key, d.order);
        }
    }
    descriptors
        .iter()
        .filter(|d| winners[&(d.name.as_slice(), d.client_search)] == d.order)
        .collect()
}

fn has_search_history(root: &Res<'_>) -> bool {
    let input = root.get("input");
    let mut search_history = false;
    if input.is_array() {
        input.each(|_, item| {
            let kind = item.get("type").bytes();
            search_history = matches!(kind.as_ref(), b"tool_search_call" | b"tool_search_output")
                && is_client_tool_search_item(&item);
            !search_history
        });
    }
    search_history
}

fn search_shim(name: &[u8]) -> Identity {
    Identity {
        name: name.to_vec(),
        tool_search: true,
        ..Default::default()
    }
}

/// The Gemini name of the tool_search shim, moving aside a tool that sanitized to it.
fn reserve_search_name(sanitized: &mut HashMap<Vec<u8>, Vec<u8>>, user_owns_tool_search: bool) -> Vec<u8> {
    let mut used: HashMap<Vec<u8>, Vec<u8>> = sanitized
        .iter()
        .map(|(original, mapped)| (mapped.clone(), original.clone()))
        .collect();
    if user_owns_tool_search {
        disambiguate(TOOL_SEARCH_NAME, CLIENT_TOOL_SEARCH_KEY, &used)
    } else {
        // Reserve "tool_search" for the shim; a tool that sanitized to it (say
        // "tool.search") moves to a suffixed name.
        let colliding = used.insert(TOOL_SEARCH_NAME.to_vec(), CLIENT_TOOL_SEARCH_KEY.to_vec());
        if let Some(original) = colliding.filter(|o| o != TOOL_SEARCH_NAME) {
            let moved = disambiguate(TOOL_SEARCH_NAME, &original, &used);
            used.insert(moved.clone(), original.clone());
            sanitized.insert(original, moved);
        }
        TOOL_SEARCH_NAME.to_vec()
    }
}

fn function_declaration(d: &Descriptor<'_>, gemini_name: &[u8], apply_patch: bool, work: &mut SchemaWork) -> Vec<u8> {
    let mut decl = br#"{"name":"","description":"","parametersJsonSchema":{}}"#.to_vec();
    gj::set_str(&mut decl, "name", gemini_name);
    let description = tool_description(&d.tool);
    if !description.is_empty() {
        gj::set_str(&mut decl, "description", &description);
    }
    if apply_patch {
        gj::set_str(
            &mut decl,
            "description",
            crate::xlate::apply_patch::description(&d.tool),
        );
        gj::set_raw(&mut decl, "parametersJsonSchema", crate::xlate::apply_patch::PARAMETERS);
    } else if d.custom {
        gj::set_raw(
            &mut decl,
            "parametersJsonSchema",
            br#"{"type":"object","properties":{"input":{"type":"string"}},"required":["input"]}"#,
        );
    } else if d.client_search {
        gj::set_raw(&mut decl, "parametersJsonSchema", tool_search_parameters(&d.tool, work));
    } else if let Some(params) = tool_parameters(&d.tool) {
        gj::set_raw(
            &mut decl,
            "parametersJsonSchema",
            for_gemini_json_schema(&params.raw, work),
        );
    }
    decl
}

/// Local-name aliases come last, so a namespace child's local name never shadows a
/// direct tool or the search shim.
fn add_local_aliases(forward: &mut HashMap<Vec<u8>, Vec<u8>>, winning: &[&Descriptor<'_>]) {
    for d in winning {
        if !d.client_search
            && !d.local_name.is_empty()
            && d.local_name != d.name
            && !forward.contains_key(&d.local_name)
        {
            let mapped = forward[&d.name].clone();
            forward.insert(d.local_name.clone(), mapped);
        }
    }
}

/// buildGeminiToolSearchParametersSchema: the declared schema when it cleans to an object.
fn tool_search_parameters(tool: &Res<'_>, work: &mut SchemaWork) -> Vec<u8> {
    if let Some(params) = tool_parameters(tool).filter(Res::is_object) {
        let cleaned = for_gemini_json_schema(&params.raw, work);
        if gj::valid(&cleaned) && gj::parse(&cleaned).is_object() {
            return cleaned;
        }
    }
    TOOL_SEARCH_DEFAULT_PARAMETERS.to_vec()
}
