//! Finding where stored items belong in a request.

use super::*;

// ---------------------------------------------------------------------------------------
// Request index

pub(super) struct Content<'a> {
    pub(super) content: Res<'a>,
    pub(super) parts: Vec<Res<'a>>,
}

#[derive(Clone)]
pub(super) struct Located<'a> {
    pub(super) content: usize,
    pub(super) part: usize,
    part_res: Res<'a>,
    pub(super) call: Res<'a>,
}

/// The running SHA-256 of the replay context, summed after every content boundary.
struct Fingerprints {
    hasher: Sha256,
    wrote: bool,
    sums: Vec<String>,
}

impl Fingerprints {
    fn write(&mut self, data: &[u8]) {
        if !data.is_empty() {
            self.hasher.update(data);
            self.wrote = true;
        }
    }

    /// The empty fingerprint until a byte was hashed.
    pub(super) fn sum(&self) -> String {
        if self.wrote {
            hex(&self.hasher.clone().finalize())
        } else {
            String::new()
        }
    }
}

/// A view of one exact payload revision (`antigravityReplayRequestIndex`); rebuilt after
/// every change.
pub(super) struct Index<'a> {
    pub(super) valid: bool,
    pub(super) contents: Vec<Content<'a>>,
    pub(super) calls: HashMap<Vec<u8>, Located<'a>>,
    pub(super) responses: HashMap<Vec<u8>, usize>,
    fingerprints: RefCell<Fingerprints>,
}

impl<'a> Index<'a> {
    pub(super) fn new(payload: &'a [u8]) -> Self {
        let root = gj::get(payload, "request.contents");
        let valid = root.is_array();
        let mut contents = vec![];
        let mut calls = HashMap::new();
        let mut responses = HashMap::new();
        if valid {
            for (ci, content) in root.array().into_iter().enumerate() {
                let parts = content.get("parts");
                let parts = if parts.is_array() { parts.array() } else { vec![] };
                for (pi, part) in parts.iter().enumerate() {
                    let call = part.get("functionCall");
                    if call.exists() {
                        let id = field(&call, "id");
                        if !id.is_empty() {
                            calls.entry(id).or_insert_with(|| Located {
                                content: ci,
                                part: pi,
                                part_res: part.clone(),
                                call: call.clone(),
                            });
                        }
                    }
                    let response = part.get("functionResponse");
                    if response.exists() {
                        let id = field(&response, "id");
                        if !id.is_empty() {
                            responses.entry(id).or_insert(ci);
                        }
                    }
                }
                contents.push(Content { content, parts });
            }
        }
        let mut fingerprints = Fingerprints {
            hasher: Sha256::new(),
            wrote: false,
            sums: vec![],
        };
        if valid {
            for path in ["request.systemInstruction", "request.tools", "request.toolConfig"] {
                let value = gj::get(payload, path);
                if value.exists() {
                    fingerprints.write(path.as_bytes());
                    fingerprints.write(b"\x00");
                    fingerprints.write(&canonical(value.raw()));
                    fingerprints.write(b"\x00");
                }
            }
        }
        let first = fingerprints.sum();
        fingerprints.sums.push(first);
        Index {
            valid,
            contents,
            calls,
            responses,
            fingerprints: RefCell::new(fingerprints),
        }
    }

    /// The context fingerprint before content `before`: system instruction, tools and
    /// tool config, then each earlier content's role and parts without signatures.
    pub(super) fn context(&self, before: i64) -> String {
        if !self.valid || before < 0 || before as usize > self.contents.len() {
            return String::new();
        }
        let before = before as usize;
        let mut f = self.fingerprints.borrow_mut();
        while f.sums.len() <= before {
            let content = &self.contents[f.sums.len() - 1];
            f.write(lower_bytes(trim_space(&content.content.get("role").bytes())).as_bytes());
            f.write(b"\x00");
            for part in &content.parts {
                let mut normalized = part.raw().to_vec();
                for path in SIGNATURE_FIELDS {
                    delete_go(&mut normalized, path);
                }
                f.write(&canonical(&normalized));
                f.write(b"\x00");
            }
            let sum = f.sum();
            f.sums.push(sum);
        }
        f.sums[before].clone()
    }

    fn context_matches(&self, item: &Res<'_>, content: i64) -> bool {
        let expected = field(item, "contextHash");
        expected.is_empty() || expected == self.context(content).as_bytes()
    }

    pub(super) fn call(&self, id: &[u8]) -> Option<&Located<'a>> {
        self.calls.get(trim_space(id))
    }

    /// `pendingModelContentIndex`: where the answer's parts go, and its first part index.
    pub(super) fn pending_model_content(&self) -> (i64, i64) {
        let Some(last) = self.contents.last() else {
            return (0, 0);
        };
        if is_model(&last.content) && !last.parts.iter().any(|p| p.get("functionResponse").exists()) {
            return (self.contents.len() as i64 - 1, last.parts.len() as i64);
        }
        (self.contents.len() as i64, 0)
    }

    /// `functionResponseContentIndexForReplay`: the content holding the call's response,
    /// under its native or provenance ID, and the ID it used.
    fn response_content(&self, item: &Res<'_>) -> Option<(usize, Vec<u8>)> {
        let call_id = field(item, "call_id");
        let stable = tool_use_id(&call_id, &field(item, "name"), item.get("args").raw());
        let mut candidates = vec![call_id.clone()];
        if !stable.is_empty() && stable != call_id {
            candidates.push(stable);
        }
        candidates
            .into_iter()
            .find_map(|id| self.responses.get(trim_space(&id)).map(|&ci| (ci, id)))
    }

    /// `functionCallPartLocationForReplayWithSchemas`.
    fn call_location(&self, item: &Res<'_>, schemas: &Schemas) -> Option<Located<'a>> {
        let name = field(item, "name");
        let args = item.get("args");
        if name.is_empty() || !args.exists() {
            return None;
        }
        let mut call_id = field(item, "call_id");
        if call_id.is_empty() {
            call_id = field(item, "id");
        }
        let stable = tool_use_id(&call_id, &name, args.raw());
        let mut candidates = vec![call_id.clone()];
        if !stable.is_empty() && stable != call_id {
            candidates.push(stable.clone());
        }
        for candidate in candidates.iter().filter(|c| !c.is_empty()) {
            let Some(location) = self.call(candidate) else {
                continue;
            };
            // An exact ID match decides: a drifted context or changed call rejects it.
            if self.context_matches(item, location.content as i64) && call_matches(&location.call, item, schemas) {
                return Some(location.clone());
            }
            return None;
        }
        let eligible = |part: &Res<'a>| {
            let call = part.get("functionCall");
            let id = call.get("id").bytes();
            let mismatched = ag::is_claude_provenance_id(&id) && *id != *stable;
            (call.exists() && !mismatched && call_matches(&call, item, schemas)).then_some(call)
        };
        let cached = item.get("contentIndex").int();
        let occurrence = item.get("targetOccurrence");
        if occurrence.exists() {
            if cached < 0 || cached as usize >= self.contents.len() || !self.context_matches(item, cached) {
                return None;
            }
            let content = cached as usize;
            return self.contents[content]
                .parts
                .iter()
                .enumerate()
                .filter_map(|(pi, part)| eligible(part).map(|call| (pi, part, call)))
                .nth(usize::try_from(occurrence.int()).ok()?)
                .map(|(part, part_res, call)| Located {
                    content,
                    part,
                    part_res: part_res.clone(),
                    call,
                });
        }
        let mut matches = vec![];
        for (ci, content) in self.contents.iter().enumerate() {
            if !self.context_matches(item, ci as i64) {
                continue;
            }
            for (pi, part) in content.parts.iter().enumerate() {
                if let Some(call) = eligible(part) {
                    matches.push(Located {
                        content: ci,
                        part: pi,
                        part_res: part.clone(),
                        call,
                    });
                }
            }
        }
        if matches.len() == 1 { matches.pop() } else { None }
    }

    /// `functionCallProvenanceLocation`: the call under the item's provenance ID, whatever
    /// the context.
    fn provenance_location(&self, item: &Res<'_>, schemas: &Schemas) -> Option<Located<'a>> {
        let name = field(item, "name");
        let args = item.get("args");
        let call_id = field(item, "call_id");
        if name.is_empty() || !args.exists() || call_id.is_empty() {
            return None;
        }
        let stable = tool_use_id(&call_id, &name, args.raw());
        if stable.is_empty() || stable == call_id {
            return None;
        }
        let location = self.call(&stable)?;
        call_matches(&location.call, item, schemas).then(|| location.clone())
    }

    /// `thoughtSignaturePartIndex`: the part a signature belongs to. A target hash pins
    /// it to an unchanged part regardless of context; a positional legacy item needs an
    /// unchanged context.
    fn signature_part(&self, item: &Res<'_>) -> Option<(usize, usize)> {
        let ci = item.get("contentIndex").int();
        if ci < 0 || ci as usize >= self.contents.len() {
            return None;
        }
        let content = &self.contents[ci as usize];
        if !is_model(&content.content) {
            return None;
        }
        let parts = &content.parts;
        let kind = field(item, "targetKind");
        let hash = field(item, "targetHash");
        let matches = |part: &Res<'_>| {
            let (k, f) = fingerprint(part);
            f.as_bytes() == hash && (kind.is_empty() || k.as_bytes() == kind)
        };
        let candidate = usize::try_from(item.get("partIndex").int())
            .ok()
            .filter(|&c| c < parts.len());
        let part = if !hash.is_empty() {
            let occurrence = item.get("targetOccurrence");
            if occurrence.exists() {
                let wanted = usize::try_from(occurrence.int()).ok()?;
                parts
                    .iter()
                    .enumerate()
                    .filter(|(_, part)| matches(part))
                    .nth(wanted)
                    .map(|(pi, _)| pi)
            } else {
                candidate
                    .filter(|&c| matches(&parts[c]))
                    .or_else(|| parts.iter().position(matches))
            }
        } else {
            if !self.context_matches(item, ci) {
                return None;
            }
            let semantic = |part: &Res<'_>| !fingerprint(part).0.is_empty();
            candidate
                .filter(|&c| parts[c].kind != Kind::Null && semantic(&parts[c]))
                .or_else(|| parts.iter().rposition(semantic))
        };
        part.map(|pi| (ci as usize, pi))
    }

    /// `reasoningReplayItemsFromRequest`: the signatures and calls the request already
    /// carries, as ledger items. `None` when the contents are not an array.
    pub(super) fn items_from_request(&self) -> Option<Vec<Vec<u8>>> {
        if !self.valid {
            return None;
        }
        let mut items = vec![];
        for (ci, content) in self.contents.iter().enumerate() {
            if !is_model(&content.content) || content.parts.is_empty() {
                continue;
            }
            let mut occurrences: HashMap<Vec<u8>, i64> = HashMap::new();
            for (pi, part) in content.parts.iter().enumerate() {
                let mut signature = ag::native_part_signature(part);
                if !has_native_signature(&signature) {
                    signature.clear();
                }
                let call = part.get("functionCall");
                if call.exists() {
                    let key = call_key(&call.get("name").bytes(), call.get("args").raw(), b"");
                    let occurrence = occurrences.get(&key).copied().unwrap_or(0);
                    if !key.is_empty() {
                        occurrences.insert(key, occurrence + 1);
                    }
                    if let Some(item) = call_item(ci as i64, pi as i64, occurrence, &call, &signature) {
                        items.push(with_context_hash(item, &self.context(ci as i64)));
                    }
                    continue;
                }
                if signature.is_empty() {
                    continue;
                }
                let mut target = pi;
                let (mut kind, mut hash) = fingerprint(part);
                if hash.is_empty() && pi > 0 {
                    target = pi - 1;
                    (kind, hash) = fingerprint(&content.parts[target]);
                }
                if hash.is_empty() {
                    continue;
                }
                let mut item = signature_item(ci as i64, target as i64, &signature, kind, &hash);
                if !gj::set_int(
                    &mut item,
                    "targetOccurrence",
                    part_occurrence(&content.parts, target, kind, &hash),
                ) {
                    item.clear();
                }
                items.push(with_context_hash(item, &self.context(ci as i64)));
            }
        }
        Some(items)
    }

    /// One item of `filterAntigravityReasoningReplayItemsForRequestWithIndex`: whether
    /// replaying it can change the request.
    pub(super) fn eligible(&self, item: &Res<'_>, schemas: &Schemas) -> bool {
        match field(item, "type").as_slice() {
            b"function_call_part" => {
                let signature = field(item, "thoughtSignature");
                if let Some(location) = self.call_location(item, schemas) {
                    let restore = field(&location.call, "id") != field(item, "call_id")
                        || canonical(location.call.get("args").raw()) != canonical(item.get("args").raw());
                    return restore
                        || !(signature.is_empty()
                            || has_native_signature(&location.part_res.get("thoughtSignature").bytes()));
                }
                // An exact provenance ID restores the native identity even under drift.
                if self.provenance_location(item, schemas).is_some() {
                    return true;
                }
                if field(item, "call_id").is_empty() {
                    return false;
                }
                let Some((response, _)) = self.response_content(item) else {
                    return false;
                };
                self.context_matches(item, response as i64)
                    || (response > 0
                        && is_model(&self.contents[response - 1].content)
                        && self.context_matches(item, response as i64 - 1))
            }
            b"thought_signature" => !self.signature_part(item).is_some_and(|(ci, pi)| {
                has_native_signature(&self.contents[ci].parts[pi].get("thoughtSignature").bytes())
            }),
            _ => false,
        }
    }

    /// One item of `insertAntigravityReasoningReplayItemsWithSchemas`: the updated
    /// payload, or `None` when the item changes nothing.
    pub(super) fn insert(&self, payload: &[u8], item: &Res<'_>, schemas: &Schemas) -> Option<Vec<u8>> {
        match field(item, "type").as_slice() {
            b"thought_signature" => {
                let signature = field(item, "thoughtSignature");
                if signature.is_empty() {
                    return None;
                }
                let (ci, pi) = self.signature_part(item)?;
                let part_path = format!("request.contents.{ci}.parts.{pi}");
                let path = format!("{part_path}.thoughtSignature");
                if has_native_signature(&gj::get(payload, &path).bytes()) {
                    return None;
                }
                let content = item.get("contentIndex").int();
                let mut out = remove_signature_elsewhere(payload.to_vec(), content, &signature, &part_path);
                gj::set_str(&mut out, &path, &signature).then_some(out)
            }
            b"function_call_part" => self.merge_call(payload, item, schemas),
            _ => None,
        }
    }

    /// `mergeAntigravityFunctionCallPartReplayWithSchemas`. Every lookup reads this
    /// index before the payload changes.
    fn merge_call(&self, payload: &[u8], item: &Res<'_>, schemas: &Schemas) -> Option<Vec<u8>> {
        let name = field(item, "name");
        let args = item.get("args");
        let call_id = field(item, "call_id");
        let signature = field(item, "thoughtSignature");
        if name.is_empty() || !args.exists() {
            return None;
        }
        if let Some(location) = self.call_location(item, schemas) {
            let legacy = schemas.contains_key(&name);
            return restore_native_call(payload, location.content, location.part, item, legacy, true);
        }
        // The context drifted, but an exact provenance ID proves the call's identity, and
        // Gemini validates a signature's own integrity only: restore both.
        if let Some(location) = self.provenance_location(item, schemas) {
            return restore_native_call(payload, location.content, location.part, item, false, true);
        }
        if call_id.is_empty() {
            // Only an exact semantic match may carry a signature without a native ID.
            return None;
        }
        let stable = tool_use_id(&call_id, &name, args.raw());
        if self.call(&call_id).is_some() || (!stable.is_empty() && self.call(&stable).is_some()) {
            // The client changed a call that is still in the history: never sign it or
            // insert a second copy.
            return None;
        }
        if let Some((response, response_id)) = self.response_content(item) {
            if response > 0
                && is_model(&self.contents[response - 1].content)
                && self.context_matches(item, response as i64 - 1)
                && let Some(updated) = append_call(payload, response - 1, &name, &call_id, &signature, &args)
            {
                return Some(restore_response_identity(updated, &response_id, &call_id, &name));
            }
            if self.context_matches(item, response as i64)
                && let Some(updated) = insert_call_before(payload, response, &name, &call_id, &signature, &args)
            {
                return Some(restore_response_identity(updated, &response_id, &call_id, &name));
            }
        }
        let ci = resolve_content_index(payload, item.get("contentIndex").int());
        if ci < 0 || !self.context_matches(item, ci) {
            return None;
        }
        let pi = item.get("partIndex").int();
        let call = || {
            let mut members = vec![];
            if args.kind == Kind::String {
                members.push(("args", quoted(&args.bytes())));
            } else if let Some(parsed) = GoValue::parse_f64(args.raw()) {
                members.push(("args", parsed.marshal()));
            }
            if !call_id.is_empty() {
                members.push(("id", quoted(&call_id)));
            }
            members.push(("name", quoted(&name)));
            object(&members)
        };
        let Some(part_path) = existing_part_path(payload, ci, pi) else {
            let mut members = vec![("functionCall", call())];
            if !signature.is_empty() {
                members.push(("thoughtSignature", quoted(&signature)));
            }
            let mut out = payload.to_vec();
            return gj::set_raw(&mut out, &part_write_path(payload, ci, pi), object(&members)).then_some(out);
        };
        let mut out = payload.to_vec();
        let mut changed = false;
        let signature_path = format!("{part_path}.thoughtSignature");
        if !signature.is_empty() && !has_native_signature(&gj::get(&out, &signature_path).bytes()) {
            out = remove_signature_elsewhere(out, ci, &signature, &part_path);
            changed |= gj::set_str(&mut out, &signature_path, &signature);
        }
        let call_path = format!("{part_path}.functionCall");
        if !gj::get(&out, &call_path).exists() {
            changed |= gj::set_raw(&mut out, &call_path, call());
        }
        changed.then_some(out)
    }
}

/// `antigravityRemoveThoughtSignatureFromOtherParts`: one signature belongs to one part.
pub(super) fn remove_signature_elsewhere(mut out: Vec<u8>, content: i64, signature: &[u8], keep: &str) -> Vec<u8> {
    let signature = trim_space(signature);
    let parts_path = format!("request.contents.{content}.parts");
    let parts = gj::get(&out, &parts_path);
    if signature.is_empty() || !parts.is_array() {
        return out;
    }
    let paths: Vec<String> = parts
        .array()
        .iter()
        .enumerate()
        .map(|(pi, part)| (format!("{parts_path}.{pi}"), part))
        .filter(|(path, part)| path != keep && ag::native_part_signature(part) == signature)
        .map(|(path, _)| path)
        .collect();
    for path in paths {
        for f in SIGNATURE_FIELDS {
            delete_go(&mut out, &format!("{path}.{f}"));
        }
    }
    out
}

/// `antigravityReasoningReplayResolveContentIndex`.
fn resolve_content_index(payload: &[u8], cached: i64) -> i64 {
    let contents = gj::get(payload, "request.contents");
    if !contents.is_array() {
        return cached;
    }
    if cached >= 0 && (cached as usize) < contents.array().len() {
        cached
    } else {
        -1
    }
}

/// `antigravityExistingReplayPartPath`.
fn existing_part_path(payload: &[u8], content: i64, part: i64) -> Option<String> {
    if content < 0 || part < 0 {
        return None;
    }
    let parts_path = format!("request.contents.{content}.parts");
    let parts = gj::get(payload, &parts_path);
    if !parts.is_array() {
        return None;
    }
    let parts = parts.array();
    match parts.get(part as usize) {
        Some(p) if p.kind != Kind::Null => Some(format!("{parts_path}.{part}")),
        _ => None,
    }
}

/// `antigravityReplayPartWritePath`.
fn part_write_path(payload: &[u8], content: i64, part: i64) -> String {
    if let Some(path) = existing_part_path(payload, content, part) {
        return path;
    }
    let parts_path = format!("request.contents.{content}.parts");
    if gj::get(payload, &parts_path).is_array() {
        format!("{parts_path}.-1")
    } else {
        format!("{parts_path}.0")
    }
}
