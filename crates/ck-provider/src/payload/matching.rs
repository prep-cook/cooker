//! Deciding which rules match a request.

use super::*;

pub(super) fn is_images_path(path: &str) -> bool {
    let path = path.trim();
    !path.is_empty() && (path.ends_with("/images/generations") || path.ends_with("/images/edits"))
}

pub(super) fn rules_match(models: &[ModelRule], req: &Request<'_>, payload: &[u8], candidates: &[String]) -> bool {
    candidates.iter().any(|model| {
        models.iter().any(|entry| {
            let name = entry.name.trim();
            if name.is_empty() {
                return false;
            }
            let protocol = entry.protocol.trim();
            if !protocol.is_empty() && !req.protocol.is_empty() && !protocols_equal(protocol, req.protocol) {
                return false;
            }
            from_protocol_matches(&entry.from_protocol, req.from_protocol)
                && headers_match(req.headers, &entry.headers)
                && match_pattern(name, model)
                && conditions_match(payload, req.root, entry)
        })
    })
}

fn conditions_match(payload: &[u8], root: &str, rule: &ModelRule) -> bool {
    let each = |conditions: &[Vec<(String, Param)>], want: bool| {
        conditions.iter().flatten().all(|(path, value)| {
            path.trim().is_empty() || path_matches_value(payload, &build_path(root, path), value) == want
        })
    };
    let exists = |paths: &[String], want: bool| {
        paths
            .iter()
            .all(|p| p.trim().is_empty() || path_exists(payload, &build_path(root, p)) == want)
    };
    each(&rule.matches, true)
        && each(&rule.not_matches, false)
        && exists(&rule.exist, true)
        && exists(&rule.not_exist, false)
}

fn path_matches_value(payload: &[u8], path: &str, value: &Param) -> bool {
    let Some(expected) = value.marshal().and_then(|m| GoValue::parse_f64(&m)) else {
        return false;
    };
    any_target(payload, path, |r| {
        r.exists() && GoValue::parse_f64(r.raw().trim_ascii()).is_some_and(|actual| actual == expected)
    })
}

fn path_exists(payload: &[u8], path: &str) -> bool {
    any_target(payload, path, |r| r.exists() && r.kind != Kind::Null)
}

/// Whether any resolved path's value passes `test`, reading inside each target's element.
fn any_target(payload: &[u8], path: &str, test: impl Fn(&Res<'_>) -> bool) -> bool {
    let targets = resolve_targets(payload, path);
    match locals(&targets, Mode::Any) {
        Some(locals) => locals
            .iter()
            .any(|l| test(&get_at(&payload[l.elem.0..l.elem.1], &l.rest))),
        None => targets.iter().any(|t| test(&json::get(payload, &t.path))),
    }
}

/// `gjson.GetBytes(source, path).Exists()` for each target. Every source value on the way to
/// an array a target reads is parsed once, so the check stays linear in the source.
pub(super) fn in_source(source: &[u8], targets: &[Target]) -> Vec<bool> {
    let Some(locals) = locals(targets, Mode::Any) else {
        return targets.iter().map(|t| json::get(source, &t.path).exists()).collect();
    };
    let mut nodes = HashMap::new();
    targets
        .iter()
        .zip(locals)
        .map(|(t, l)| {
            read_node(&mut nodes, source, &l.base);
            // A path through a scalar is missing, as in a whole-source get.
            let holds = |item: &Res<'_>| {
                l.rest.is_empty() || (matches!(item.raw().first(), Some(b'{' | b'[')) && item.get(&l.rest).exists())
            };
            match &nodes[l.base.as_str()] {
                Node::Missing => false,
                Node::Array(items) => items.get(l.index).is_some_and(holds),
                Node::Object(keys) => keys
                    .get(l.index.to_string().as_bytes())
                    .is_some_and(|items| items.iter().any(holds)),
                // ponytail: O(N × source) when a key on the route is duplicated (Go has
                // the same shape); indexing the ordered duplicate candidates once would make
                // it linear.
                Node::Ambiguous => json::get(source, &t.path).exists(),
            }
        })
        .collect()
}

/// What the source holds at a plain path, read once for all the targets under it.
enum Node<'s> {
    Missing,
    Array(Vec<Res<'s>>),
    Object(HashMap<Vec<u8>, Vec<Res<'s>>>),
    Ambiguous,
}

impl<'s> Node<'s> {
    fn of(bytes: &'s [u8]) -> Self {
        let value = json::parse(bytes);
        match value.raw().first() {
            Some(b'[') => Node::Array(value.array()),
            // A numeric part reads an object key in gjson, which tries each member with
            // that key in turn.
            Some(b'{') => {
                let mut keys: HashMap<Vec<u8>, Vec<Res<'s>>> = HashMap::new();
                value.each(|k, v| {
                    keys.entry(k.bytes().into_owned()).or_default().push(v);
                    true
                });
                Node::Object(keys)
            }
            _ => Node::Missing,
        }
    }

    /// The value one plain path part below, as [`route`] steps to it.
    fn child(&self, part: &str) -> Node<'s> {
        let found = match self {
            Node::Missing => return Node::Missing,
            Node::Ambiguous => return Node::Ambiguous,
            Node::Object(keys) => match keys.get(part.as_bytes()).map(Vec::as_slice) {
                Some([one]) => Some(one),
                Some(_) => return Node::Ambiguous,
                None => None,
            },
            Node::Array(items) => {
                if !part.bytes().all(|c| c.is_ascii_digit()) || (part.len() > 1 && part.starts_with('0')) {
                    return Node::Ambiguous;
                }
                let Ok(index) = part.parse::<usize>() else {
                    return Node::Ambiguous;
                };
                items.get(index)
            }
        };
        match found.map(|value| &value.raw) {
            None => Node::Missing,
            Some(&std::borrow::Cow::Borrowed(bytes)) => Node::of(bytes),
            Some(_) => Node::Ambiguous,
        }
    }
}

/// Fills `nodes` with the source value at `path` and at every path above it.
fn read_node<'p, 's>(nodes: &mut HashMap<&'p str, Node<'s>>, source: &'s [u8], path: &'p str) {
    if nodes.contains_key(path) {
        return;
    }
    let node = if path.is_empty() {
        Node::of(source)
    } else {
        let (parent, part) = path.rsplit_once('.').unwrap_or(("", path));
        read_node(nodes, source, parent);
        nodes[parent].child(part)
    };
    nodes.insert(path, node);
}

fn protocols_equal(left: &str, right: &str) -> bool {
    fn is_responses(p: &str) -> bool {
        ["responses", "response", "openai-response", "openai-responses"]
            .iter()
            .any(|name| p.eq_ignore_ascii_case(name))
    }
    left.go_eq_fold(right) || (is_responses(left) && is_responses(right))
}

fn from_protocol_matches(pattern: &str, from: &str) -> bool {
    let (pattern, from) = (pattern.trim().go_lower(), from.trim().go_lower());
    pattern.is_empty() || (!from.is_empty() && protocols_equal(&pattern, &from))
}

fn headers_match(headers: Option<&HeaderMap>, rules: &[(String, String)]) -> bool {
    rules.iter().all(|(key, pattern)| {
        let key = key.trim();
        if key.is_empty() {
            return true;
        }
        let Some(headers) = headers else { return false };
        headers
            .get_all(key)
            .iter()
            .any(|v| match_pattern(pattern, &String::from_utf8_lossy(v.as_bytes())))
    })
}

/// Go `payloadModelCandidates`: the upstream model, the client's suffix-free model and,
/// when it has a thinking suffix, the client's model as written, deduplicated by
/// `strings.ToLower` key (σ and ς stay distinct; `İ` and `i` collapse).
pub(super) fn model_candidates(model: &str, requested: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |v: &str| {
        let v = v.trim();
        if !v.is_empty() && seen.insert(v.go_lower()) {
            out.push(v.to_owned());
        }
    };
    add(model);
    if !requested.is_empty() {
        let parsed = crate::thinking::parse_suffix(requested);
        add(&parsed.model_name);
        if parsed.has_suffix {
            add(requested);
        }
    }
    out
}

/// Go `matchModelPattern`: `*` matches any run of bytes; whole-string match.
pub fn match_pattern(pattern: &str, model: &str) -> bool {
    let (p, s) = (pattern.trim().as_bytes(), model.trim().as_bytes());
    if p.is_empty() {
        return false;
    }
    if p == b"*" {
        return true;
    }
    let (mut pi, mut si, mut star, mut mark) = (0, 0, None, 0);
    while si < s.len() {
        if pi < p.len() && p[pi] == s[si] {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            mark = si;
            pi += 1;
        } else if let Some(star) = star {
            pi = star + 1;
            mark += 1;
            si = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_aliases_match_both_protocol_selectors() {
        let mut req = Request {
            target_executor: "openai",
            model: "m",
            requested_model: "m",
            protocol: "openai-response",
            from_protocol: "openai-response",
            root: "",
            original: b"",
            request_path: "",
            headers: None,
        };
        for alias in ["responses", "Response", "openai-response", "openai-responses"] {
            let rule = ModelRule {
                name: "*".into(),
                protocol: alias.into(),
                from_protocol: alias.into(),
                ..ModelRule::default()
            };
            assert!(rules_match(&[rule], &req, b"{}", &["m".into()]));
        }
        let mut rule = ModelRule {
            name: "*".into(),
            protocol: "responses".into(),
            from_protocol: "responses".into(),
            ..ModelRule::default()
        };
        req.protocol = "";
        assert!(rules_match(std::slice::from_ref(&rule), &req, b"{}", &["m".into()]));
        req.from_protocol = "";
        assert!(!rules_match(std::slice::from_ref(&rule), &req, b"{}", &["m".into()]));
        rule.from_protocol.clear();
        assert!(rules_match(&[rule], &req, b"{}", &["m".into()]));
    }
}
