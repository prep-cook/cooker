//! Finding where stored items belong in a request.

use super::*;

// ---------------------------------------------------------------------------------------
// Request index

pub(super) struct Content<'a> {
    /// The content without the rewrites `parts` took since; see [`Content::raw`].
    pub(super) content: Res<'a>,
    pub(super) parts: Vec<Res<'a>>,
    /// Where the content sits in the payload indexed.
    span: Range<usize>,
    /// Rewritten since, so [`Index::payload`] writes it back.
    changed: bool,
}

impl<'a> Content<'a> {
    fn of(content: Res<'a>, span: Range<usize>) -> Self {
        let parts = content.get("parts");
        let parts = if parts.is_array() { parts.array() } else { vec![] };
        Content {
            content,
            parts,
            span,
            changed: false,
        }
    }

    /// The content with every part as it is now, put together in one pass.
    pub(super) fn raw(&self) -> Vec<u8> {
        let parts = self.content.get("parts");
        let old = if parts.is_array() { parts.array() } else { vec![] };
        let edits: Vec<_> = old
            .iter()
            .zip(&self.parts)
            .map(|(old, new)| {
                let start = old.index - self.content.index;
                (start..start + old.raw().len(), new.raw())
            })
            .collect();
        crate::replay::splice(self.content.raw(), &edits)
    }
}

pub(super) struct Located<'a> {
    pub(super) content: usize,
    pub(super) part: usize,
    pub(super) part_res: Res<'a>,
    pub(super) call: Res<'a>,
}

/// ID -> every (content, part) carrying it; replay reads the first.
type Ids = HashMap<Vec<u8>, BTreeSet<(usize, usize)>>;

/// A view of a payload (`antigravityReplayRequestIndex`), built once and kept current as
/// parts are rewritten.
pub(super) struct Index<'a> {
    pub(super) source: &'a [u8],
    pub(super) valid: bool,
    pub(super) contents: Vec<Content<'a>>,
    calls: Ids,
    pub(super) responses: Ids,
    chain: RefCell<Chain>,
    /// Bytes replay read or rewrote through this index; see [`MAX_REPLAY_WORK`].
    pub(super) work: Cell<usize>,
}

impl<'a> Index<'a> {
    pub(super) fn new(payload: &'a [u8]) -> Self {
        let root = gj::get(payload, "request.contents");
        let valid = root.is_array();
        let mut index = Index {
            source: payload,
            valid,
            contents: vec![],
            calls: Ids::new(),
            responses: Ids::new(),
            chain: RefCell::new(Chain::new(payload, valid)),
            work: Cell::new(0),
        };
        if valid {
            for (ci, content) in root.array().into_iter().enumerate() {
                let span = content.index..content.index + content.raw().len();
                index.contents.push(Content::of(content, span));
                for pi in 0..index.contents[ci].parts.len() {
                    index.list(ci, pi, true);
                }
            }
        }
        index
    }

    /// Records the call and response IDs of a part, or with `add` false forgets them.
    fn list(&mut self, ci: usize, pi: usize, add: bool) {
        let part = &self.contents[ci].parts[pi];
        for (member, ids) in [
            ("functionCall", &mut self.calls),
            ("functionResponse", &mut self.responses),
        ] {
            let value = part.get(member);
            if !value.exists() {
                continue;
            }
            let id = field(&value, "id");
            if id.is_empty() {
                continue;
            }
            if add {
                ids.entry(id).or_default().insert((ci, pi));
            } else if let Some(places) = ids.get_mut(&id) {
                places.remove(&(ci, pi));
                if places.is_empty() {
                    ids.remove(&id);
                }
            }
        }
    }

    /// Takes the content `grown` by a part at its end, then the rewritten `parts`, and brings
    /// the index up to date with them. A content is only put together again by
    /// [`Content::raw`], so many edits of one large content copy it once.
    pub(super) fn rewrite(&mut self, grown: Option<(usize, Vec<u8>)>, parts: Parts) {
        if let Some((ci, raw)) = grown {
            let listed = self.contents[ci].parts.len();
            let span = self.contents[ci].span.clone();
            self.contents[ci] = Content::of(gj::parse(&raw).into_owned(), span);
            self.contents[ci].changed = true;
            for pi in listed..self.contents[ci].parts.len() {
                self.list(ci, pi, true);
            }
            self.chain.get_mut().rewind(ci);
        }
        for ((ci, pi), raw) in parts {
            self.list(ci, pi, false);
            self.contents[ci].parts[pi] = gj::parse(&raw).into_owned();
            self.contents[ci].changed = true;
            self.list(ci, pi, true);
            self.chain.get_mut().rewind(ci);
        }
    }

    /// The payload with every rewritten content written over its old bytes.
    pub(super) fn payload(&self) -> Vec<u8> {
        let edits: Vec<_> = self
            .contents
            .iter()
            .filter(|c| c.changed)
            .map(|c| (c.span.clone(), c.raw()))
            .collect();
        crate::replay::splice(self.source, &edits)
    }

    pub(super) fn charge(&self, bytes: usize) {
        self.work.set(self.work.get() + bytes);
    }

    /// The context fingerprint before content `before`: system instruction, tools and
    /// tool config, then each earlier content's role and parts without signatures.
    pub(super) fn context(&self, before: i64) -> String {
        if !self.valid || before < 0 || before as usize > self.contents.len() {
            return String::new();
        }
        let (sum, again) = self.chain.borrow_mut().before(&self.contents, before as usize);
        self.charge(again);
        sum
    }

    pub(super) fn context_matches(&self, item: &Res<'_>, content: i64) -> bool {
        let expected = field(item, "contextHash");
        expected.is_empty() || expected == self.context(content).as_bytes()
    }

    pub(super) fn call(&self, id: &[u8]) -> Option<Located<'a>> {
        let &(content, part) = self.calls.get(trim_space(id))?.first()?;
        let part_res = self.contents[content].parts[part].clone();
        self.charge(part_res.raw().len());
        let call = part_res.get("functionCall");
        Some(Located {
            content,
            part,
            part_res,
            call,
        })
    }

    /// Charges a walk over the parts of content `ci`.
    pub(super) fn walk(&self, ci: usize) {
        self.charge(self.contents[ci].content.raw().len());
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
    pub(super) fn response_content(&self, item: &Res<'_>) -> Option<(usize, Vec<u8>)> {
        let call_id = field(item, "call_id");
        let stable = tool_use_id(&call_id, &field(item, "name"), item.get("args").raw());
        let mut candidates = vec![call_id.clone()];
        if !stable.is_empty() && stable != call_id {
            candidates.push(stable);
        }
        candidates.into_iter().find_map(|id| {
            let &(ci, _) = self.responses.get(trim_space(&id))?.first()?;
            Some((ci, id))
        })
    }

    /// `functionCallPartLocationForReplayWithSchemas`.
    pub(super) fn call_location(&self, item: &Res<'_>, schemas: &Schemas) -> Option<Located<'a>> {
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
                return Some(location);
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
            self.walk(content);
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
        self.charge(self.source.len());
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
    pub(super) fn provenance_location(&self, item: &Res<'_>, schemas: &Schemas) -> Option<Located<'a>> {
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
        call_matches(&location.call, item, schemas).then_some(location)
    }

    /// `thoughtSignaturePartIndex`: the part a signature belongs to. A target hash pins
    /// it to an unchanged part regardless of context; a positional legacy item needs an
    /// unchanged context.
    pub(super) fn signature_part(&self, item: &Res<'_>) -> Option<(usize, usize)> {
        let ci = item.get("contentIndex").int();
        if ci < 0 || ci as usize >= self.contents.len() {
            return None;
        }
        let content = &self.contents[ci as usize];
        if !is_model(&content.content) {
            return None;
        }
        self.walk(ci as usize);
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
        let mut items: Vec<Vec<u8>> = vec![];
        let (mut kept, mut bytes) = (0, 0);
        for (ci, content) in self.contents.iter().enumerate() {
            if !is_model(&content.content) || content.parts.is_empty() {
                continue;
            }
            let mut occurrences: HashMap<Vec<u8>, i64> = HashMap::new();
            let prints = part_fingerprints(&content.parts);
            for (pi, part) in content.parts.iter().enumerate() {
                bytes += items[kept..].iter().map(Vec::len).sum::<usize>();
                kept = items.len();
                // Past either bound of the ledger the whole turn is dropped: stop here.
                if items.len() > MAX_REPLAY_ITEMS || bytes > MAX_REPLAY_BYTES {
                    return Some(items);
                }
                if sig::is_server_tool_part(part) {
                    continue;
                }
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
                let target = if prints[pi].1.is_empty() && pi > 0 { pi - 1 } else { pi };
                let (kind, hash, occurrence) = &prints[target];
                if hash.is_empty() {
                    continue;
                }
                let mut item = signature_item(ci as i64, target as i64, &signature, kind, hash);
                if !gj::set_int(&mut item, "targetOccurrence", *occurrence) {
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
}
