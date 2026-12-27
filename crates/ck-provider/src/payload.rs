//! Config payload rules applied to the final provider body (Go
//! internal/runtime/executor/helps/payload_helpers.go `ApplyPayloadConfigWith*`), plus
//! the Codex-client tool schema integer normalization (Go
//! internal/client/codex/tool-schema `NormalizeCodexToolIntegerTypes`).
//!
//! Order, as in Go:
//! 1. Codex clients (User-Agent contains `codex`) sent to a non-Codex executor get
//!    `number` tool parameters of known Codex tools rewritten to `integer`.
//! 2. `disable-image-generation` strips the `image_generation` tool, also from
//!    `input[].additional_tools`, and tool choice.
//! 3. `requests.payload` rules, for the upstream model, the client's model and its
//!    suffix-free base: `default` and `default-raw` set fields missing from the original
//!    request (first write wins), `override` and `override-raw` set fields (last write
//!    wins), `filter` deletes fields.
//!
//! Edits go through `crate::json` (tidwall sjson semantics), so untouched bytes stay
//! byte for byte.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use ck_config::Config;
use http::HeaderMap;
use serde_yaml_ng::Value as Yaml;

use crate::exec::{ExecError, FailureScope};
use crate::gostr::GoStr;
use crate::json::{self, GoValue, Kind, Res};
mod baseline;

mod rules;
use rules::*;
pub use rules::{ImageGeneration, Request, RuleError, Rules};
mod matching;
use matching::*;
mod targets;
use targets::*;
mod query;
use query::*;
mod tool_removal;
use tool_removal::*;
mod codex_tools;
pub use codex_tools::{is_codex_user_agent, normalize_codex_tool_integer_types};

/// `array` with each element `edit` returns bytes for replaced, the bytes between elements
/// kept: one pass, where editing the document by path rescans it for every element. `None`
/// when nothing changes or `array` is not an array.
pub(crate) fn rewrite_elements(array: &Res<'_>, mut edit: impl FnMut(&Res<'_>) -> Option<Vec<u8>>) -> Option<Vec<u8>> {
    if !array.is_array() {
        return None;
    }
    let raw = array.raw();
    let mut out: Option<Vec<u8>> = None;
    let mut offset = 0;
    for element in array.array() {
        let Some(updated) = edit(&element) else {
            continue;
        };
        let start = element.index.saturating_sub(array.index);
        let buf = out.get_or_insert_with(|| Vec::with_capacity(raw.len()));
        buf.extend_from_slice(&raw[offset..start]);
        buf.extend_from_slice(&updated);
        offset = start + element.raw().len();
    }
    let mut out = out?;
    out.extend_from_slice(&raw[offset..]);
    Some(out)
}

/// `part` split at each `|` that is not escaped or inside parentheses: gjson pipes.
fn pipe_parts(part: &str) -> Vec<&str> {
    let (mut out, mut start, mut depth, mut escaped) = (Vec::new(), 0, 0usize, false);
    for (i, c) in part.bytes().enumerate() {
        match c {
            _ if escaped => escaped = false,
            b'\\' => escaped = true,
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b'|' if depth == 0 => {
                out.push(&part[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&part[start..]);
    out
}

/// Whether a path uses syntax the payload editor cannot read. Allowed: dot-separated plain keys and indexes with `\\`
/// escapes and `*`/`?` wildcards, a bare `#` (count or `#.key`), `@this` without
/// arguments, `|` pipes between such parts, and whole `#(query)` or `#(query)#` parts
/// with a simple predicate (no `@`, `|` or nested query). Everything else (subselectors,
/// modifiers, static values, JSON lines, `#[...]` and queries after a pipe) is gjson
/// syntax `crate::json` and the query resolver do not implement.
fn unported(path: &str) -> bool {
    let path = path.trim();
    path.is_empty()
        || !split_path(path).into_iter().all(|part| match query_part(part) {
            Some((query, _)) => simple_query(query),
            None => pipe_parts(part).into_iter().all(plain_read),
        })
}

/// A query predicate the resolver reads as gjson does: each `&&`/`||` term is one gjson
/// query that ends where the term ends, and its path is a plain read.
fn simple_query(query: &str) -> bool {
    !query.contains(['@', '|'])
        && !query.contains("#(")
        && !query.contains("#[")
        && split_logical(query, "||").into_iter().all(|or| {
            split_logical(or, "&&").into_iter().all(|term| {
                let term = format!("#({})", term.trim());
                match json::parse_query(term.as_bytes()) {
                    None => true,
                    Some((query, end)) => {
                        end == term.len()
                            && (query.path.is_empty()
                                || std::str::from_utf8(&query.path).is_ok_and(|path| !unported(path)))
                    }
                }
            })
        })
}

/// A part `crate::json::get` reads as gjson does, between dots or pipes: gjson
/// reads `@` and `!` as syntax only at a part's start.
fn plain_read(part: &str) -> bool {
    if part == "#" || part == "@this" {
        return true;
    }
    let mut escaped = false;
    !part.is_empty()
        && !part.starts_with(['@', '!'])
        && part.bytes().all(|c| {
            if escaped {
                escaped = false;
                return true;
            }
            escaped = c == b'\\';
            !b"[]{}()#|\"'".contains(&c)
        })
}

/// [`apply_tracked`] without tracking.
pub fn apply(rules: &Rules, req: &Request<'_>, payload: Vec<u8>) -> Result<Vec<u8>, ExecError> {
    Ok(apply_tracked(rules, req, payload, &[])?.0)
}

/// Go `ApplyPayloadConfigWithTrackedPathsForExecutor`: the edited body and the tracked
/// paths an applied rule targeted (the path itself, an ancestor or a descendant). A request
/// the default rules would grow past [`MAX_DEFAULT_BYTES`] is refused.
pub fn apply_tracked(
    rules: &Rules,
    req: &Request<'_>,
    payload: Vec<u8>,
    tracked: &[&str],
) -> Result<(Vec<u8>, BTreeSet<String>), ExecError> {
    let mut touched = BTreeSet::new();
    if payload.is_empty() {
        return Ok((payload, touched));
    }
    let out = if normalize_codex_tools(req) {
        codex_tools::normalize_owned(payload)
    } else {
        payload
    };
    let mut mark = |resolved: &str| {
        for t in tracked.iter().map(|t| t.trim()).filter(|t| !t.is_empty()) {
            if targets_path(resolved, t) {
                touched.insert(t.to_owned());
            }
        }
    };
    let out = edit(rules, req, out, &mut mark)?;
    Ok((out, touched))
}

fn normalize_codex_tools(req: &Request<'_>) -> bool {
    req.headers.is_some_and(is_codex_user_agent)
        && !matches!(
            req.target_executor.trim().go_lower().as_str(),
            "codex" | "codex-websockets" | "codex_websockets"
        )
}

pub(crate) fn may_edit(rules: &Rules, req: &Request<'_>) -> bool {
    rules.has_rules() || normalize_codex_tools(req) || strip_image_generation(rules.image_generation, req.request_path)
}

/// The most the `default` and `default-raw` rules may add to one request: the size of a whole
/// request at the server's own limit. A rule on every element of an array the client fills
/// writes its value once per element, so a few bytes sent could otherwise become gigabytes.
const MAX_DEFAULT_BYTES: usize = 64 << 20;

/// What the default rules did to one request so far.
struct Defaults<'s> {
    /// The original request: a field it has gets no default.
    source: &'s [u8],
    /// The paths written, as the first default for a path wins.
    written: HashSet<String>,
    /// The bytes added, over all rules.
    added: usize,
}

impl<'s> Defaults<'s> {
    fn new(source: &'s [u8]) -> Self {
        Self {
            source,
            written: HashSet::new(),
            added: 0,
        }
    }

    /// Writes one default with `set` at every target of `path` that has none.
    fn set(
        &mut self,
        out: &mut Vec<u8>,
        path: &str,
        mark: &mut dyn FnMut(&str),
        set: impl Fn(&[u8], &str) -> Option<Vec<u8>>,
    ) -> Result<(), ExecError> {
        let targets = resolve_targets(out, path);
        let in_source = in_source(self.source, &targets);
        let mut n = 0;
        each_target(out, &targets, Mode::Any, |doc, path, resolved| {
            n += 1;
            if self.added > MAX_DEFAULT_BYTES || in_source[n - 1] || self.written.contains(resolved) {
                return None;
            }
            let next = set(doc, path)?;
            self.added += next.len().saturating_sub(doc.len());
            self.written.insert(resolved.to_owned());
            mark(resolved);
            Some(next)
        });
        if self.added > MAX_DEFAULT_BYTES {
            return Err(ExecError::local(
                400,
                FailureScope::Request,
                "the configured default fields would add more than 64 MiB to this request",
            ));
        }
        Ok(())
    }
}

fn edit(rules: &Rules, req: &Request<'_>, mut out: Vec<u8>, mark: &mut dyn FnMut(&str)) -> Result<Vec<u8>, ExecError> {
    // Go: defaults check the original request, else the body as it entered (after the
    // Codex normalization, before image-generation stripping).
    let entered = req.original.is_empty().then(|| rules.baseline(req.root, &out));
    let source: &[u8] = entered.as_ref().and_then(Option::as_deref).unwrap_or(req.original);
    if strip_image_generation(rules.image_generation, req.request_path) {
        out = remove_tool_type(out, req.root, "image_generation");
        out = remove_tool_choice(&out, &build_path(req.root, "tool_choice"), "image_generation");
    }
    let (model, requested) = (req.model.trim(), req.requested_model.trim());
    if !rules.has_rules() || (model.is_empty() && requested.is_empty()) {
        return Ok(out);
    }
    let candidates = model_candidates(model, requested);
    let matches = |models: &[ModelRule], out: &[u8]| rules_match(models, req, out, &candidates);

    let mut defaults = Defaults::new(source);
    for rule in &rules.default {
        if !matches(&rule.models, &out) {
            continue;
        }
        for (path, value) in &rule.params {
            let full = build_path(req.root, path);
            defaults.set(&mut out, &full, mark, |doc, path| sjson_set(doc, path, value))?;
        }
    }
    for rule in &rules.default_raw {
        if !matches(&rule.models, &out) {
            continue;
        }
        for (path, value) in &rule.params {
            let full = build_path(req.root, path);
            defaults.set(&mut out, &full, mark, |doc, path| {
                set_raw_at(doc, path, &raw_value(value)?)
            })?;
        }
    }
    for rule in &rules.overrides {
        if !matches(&rule.models, &out) {
            continue;
        }
        for (path, value) in &rule.params {
            let full = build_path(req.root, path);
            if full.is_empty() {
                continue;
            }
            let targets = resolve_targets(&out, &full);
            each_target(&mut out, &targets, Mode::Any, |doc, path, resolved| {
                let next = set_if_different(doc, path, value).ok()?;
                mark(resolved);
                next
            });
        }
    }
    for rule in &rules.override_raw {
        if !matches(&rule.models, &out) {
            continue;
        }
        for (path, value) in &rule.params {
            let full = build_path(req.root, path);
            if full.is_empty() {
                continue;
            }
            let Some(raw) = raw_value(value) else { continue };
            let targets = resolve_targets(&out, &full);
            each_target(&mut out, &targets, Mode::Any, |doc, path, resolved| {
                let current = get_at(doc, path);
                let same = current.exists()
                    && current.indexes.as_ref().is_none_or(Vec::is_empty)
                    && current.raw() == raw.as_slice();
                if same {
                    mark(resolved);
                    return None;
                }
                let next = set_raw_at(doc, path, &raw)?;
                mark(resolved);
                Some(next)
            });
        }
    }
    for rule in &rules.filter {
        if !matches(&rule.models, &out) {
            continue;
        }
        for path in &rule.params {
            let full = build_path(req.root, path);
            if full.is_empty() {
                continue;
            }
            let mut targets = resolve_targets(&out, &full);
            if let Some(next) = locals(&targets, Mode::Delete).and_then(|l| delete_elements(&out, &l)) {
                out = next;
                targets.iter().for_each(|t| mark(&t.path));
                continue;
            }
            // Go deletes in reverse, so earlier indexes still name the same elements. Edits
            // inside separate elements do not depend on their order.
            if locals(&targets, Mode::Fields).is_none() {
                targets.reverse();
            }
            each_target(&mut out, &targets, Mode::Fields, |doc, path, resolved| {
                let next = json::try_delete(doc, path).ok()?;
                mark(resolved);
                Some(next)
            });
        }
    }
    Ok(out)
}

/// `sjson.SetBytes(doc, path, value)` for a configured value: the new document, or
/// `None` when sjson returns an error.
fn sjson_set(doc: &[u8], path: &str, value: &Param) -> Option<Vec<u8>> {
    match value {
        Param::Str(s) if path.is_empty() => Some(json::stringify(s.as_bytes())),
        Param::Str(s) => json::try_set_str(doc, path, s).ok(),
        other => set_raw_at(doc, path, &other.sjson_raw()?),
    }
}

/// Go `setPayloadValueIfDifferentTracked`: an equal value counts as applied and leaves
/// the document as it is (`Ok(None)`); `Err` when sjson returns an error.
fn set_if_different(doc: &[u8], path: &str, value: &Param) -> Result<Option<Vec<u8>>, ()> {
    let current = get_at(doc, path);
    let same = match value {
        Param::Str(s) => current.kind == Kind::String && *current.str() == **s,
        Param::Bool(b) => current.kind == if *b { Kind::True } else { Kind::False },
        Param::Null => current.raw() == b"null",
        other => {
            let expected = other.sjson_raw().ok_or(())?;
            if current.indexes.as_ref().is_none_or(Vec::is_empty) && current.raw() == expected.as_slice() {
                return Ok(None);
            }
            return set_raw_at(doc, path, &expected).map(Some).ok_or(());
        }
    };
    if same {
        return Ok(None);
    }
    sjson_set(doc, path, value).map(Some).ok_or(())
}

/// Go `payloadRawValue`: strings are raw JSON as written; other values are marshaled.
fn raw_value(value: &Param) -> Option<Vec<u8>> {
    match value {
        Param::Null => None,
        Param::Str(s) => Some(s.as_bytes().to_vec()),
        other => other.marshal(),
    }
}

fn strip_image_generation(mode: ImageGeneration, request_path: &str) -> bool {
    match mode {
        ImageGeneration::All => true,
        ImageGeneration::Chat => !is_images_path(request_path),
        _ => false,
    }
}
