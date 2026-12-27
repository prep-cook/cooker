//! What one stored item changes in a request.

use super::*;

/// Rewritten parts by content and part.
pub(super) type Parts = BTreeMap<(usize, usize), Vec<u8>>;

/// The effect of one item.
pub(super) enum Edit {
    /// First the content that gained a part at its end, if any, then single parts rewritten.
    Parts {
        grown: Option<(usize, Vec<u8>)>,
        parts: Parts,
    },
    /// A whole new payload, to be indexed anew: a content was added.
    Payload(Vec<u8>),
}

/// Function responses found by ID: where each sits, and its part.
type Answers<'i, 'a> = Vec<((usize, usize), &'i Res<'a>)>;

impl<'a> Index<'a> {
    /// One item of `insertAntigravityReasoningReplayItemsWithSchemas`: what it changes,
    /// or `None` when it changes nothing.
    pub(super) fn insert(&self, item: &Res<'_>, schemas: &Schemas) -> Option<Edit> {
        match field(item, "type").as_slice() {
            b"thought_signature" => self.sign(item),
            b"function_call_part" => self.merge_call(item, schemas),
            _ => None,
        }
    }

    /// The part at `place` as `parts` rewrites it so far, to be rewritten further.
    fn edited<'p>(&self, parts: &'p mut Parts, place: (usize, usize)) -> &'p mut Vec<u8> {
        let part = &self.contents[place.0].parts[place.1];
        parts.entry(place).or_insert_with(|| part.raw().to_vec())
    }

    /// Puts `signature` on the part at `place` and takes it off every other part of that
    /// content (`antigravityRemoveThoughtSignatureFromOtherParts`): it belongs to one part.
    fn sign_part(&self, parts: &mut Parts, place: (usize, usize), signature: &[u8]) {
        self.walk(place.0);
        for (pi, part) in self.contents[place.0].parts.iter().enumerate() {
            if pi != place.1 && ag::native_part_signature(part) == signature {
                let part = self.edited(parts, (place.0, pi));
                for f in SIGNATURE_FIELDS {
                    delete_go(part, f);
                }
            }
        }
        set_str_go(self.edited(parts, place), "thoughtSignature", signature);
    }

    /// A thought signature put on the part it belongs to.
    fn sign(&self, item: &Res<'_>) -> Option<Edit> {
        let signature = field(item, "thoughtSignature");
        if signature.is_empty() {
            return None;
        }
        let (ci, pi) = self.signature_part(item)?;
        if has_native_signature(&self.contents[ci].parts[pi].get("thoughtSignature").bytes()) {
            return None;
        }
        let mut parts = Parts::new();
        self.sign_part(&mut parts, (ci, pi), &signature);
        Some(Edit::Parts { grown: None, parts })
    }

    /// The function responses under the trimmed ID `id`.
    fn answers(&self, id: &[u8]) -> Answers<'_, 'a> {
        let places = self.responses.get(id).into_iter().flatten();
        places
            .map(|&(ci, pi)| {
                let part = &self.contents[ci].parts[pi];
                self.charge(part.raw().len());
                ((ci, pi), part)
            })
            .collect()
    }

    /// `restoreAntigravityFunctionResponseReplayIdentity`: `answers` take the native ID and
    /// name.
    fn rename(&self, parts: &mut Parts, answers: &[((usize, usize), &Res<'_>)], native_id: &[u8], native_name: &[u8]) {
        for &(place, _) in answers {
            let part = self.edited(parts, place);
            set_str_go(part, "functionResponse.id", native_id);
            set_str_go(part, "functionResponse.name", native_name);
        }
    }

    /// `restoreAntigravityNativeFunctionCallReplay`: a located call back to its native
    /// identity and signature, and its responses with it. A call whose ID is neither native
    /// nor provenance (and not a schema-matched `legacy` ID) only gets the signature.
    fn restore(&self, location: &Located<'_>, item: &Res<'_>, legacy: bool) -> Option<Edit> {
        let place = (location.content, location.part);
        let current_id = field(&location.call, "id");
        let native_id = field(item, "call_id");
        let native_name = field(item, "name");
        let signature = field(item, "thoughtSignature");
        let mut parts = Parts::new();
        if !(current_id == native_id || ag::is_claude_provenance_id(&current_id) || legacy) {
            if signature.is_empty() || has_native_signature(&location.part_res.get("thoughtSignature").bytes()) {
                return None;
            }
            self.sign_part(&mut parts, place, &signature);
            return Some(Edit::Parts { grown: None, parts });
        }
        let answers = if current_id == native_id {
            vec![]
        } else {
            self.answers(&current_id)
        };
        // `antigravityFunctionResponsesCanRestoreID`: no response names another tool.
        let same_tool = answers.iter().all(|(_, part)| {
            let name = field(part, "functionResponse.name");
            name.is_empty() || name == b"unknown" || name == native_name
        });
        if !same_tool {
            return None;
        }
        let call = native_call(item, &current_id)?;
        let part = self.edited(&mut parts, place);
        gj::set_raw(part, "functionCall", &call);
        for f in SIGNATURE_FIELDS {
            delete_go(part, f);
        }
        if !signature.is_empty() {
            self.sign_part(&mut parts, place, &signature);
        }
        if !native_id.is_empty() {
            self.rename(&mut parts, &answers, &native_id, &native_name);
        }
        let changed = parts
            .iter()
            .any(|(&(ci, pi), new)| new != self.contents[ci].parts[pi].raw());
        changed.then_some(Edit::Parts { grown: None, parts })
    }

    /// `mergeAntigravityFunctionCallPartReplayWithSchemas`. Every lookup reads this
    /// index before the payload changes.
    fn merge_call(&self, item: &Res<'_>, schemas: &Schemas) -> Option<Edit> {
        let name = field(item, "name");
        let args = item.get("args");
        let call_id = field(item, "call_id");
        let signature = field(item, "thoughtSignature");
        if name.is_empty() || !args.exists() {
            return None;
        }
        if let Some(location) = self.call_location(item, schemas) {
            return self.restore(&location, item, schemas.contains_key(&name));
        }
        // The context drifted, but an exact provenance ID proves the call's identity, and
        // Gemini validates a signature's own integrity only: restore both.
        if let Some(location) = self.provenance_location(item, schemas) {
            return self.restore(&location, item, false);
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
            let response_id = trim_space(&response_id);
            if response > 0
                && is_model(&self.contents[response - 1].content)
                && self.context_matches(item, response as i64 - 1)
                && let Some(content) = self.append_call(response - 1, &name, &call_id, &signature, &args)
            {
                let mut parts = Parts::new();
                if response_id != call_id {
                    self.rename(&mut parts, &self.answers(response_id), &call_id, &name);
                }
                return Some(Edit::Parts {
                    grown: Some((response - 1, content)),
                    parts,
                });
            }
            if self.context_matches(item, response as i64) {
                self.charge(self.source.len());
                let payload = self.payload();
                if let Some(updated) = insert_call_before(&payload, response, &name, &call_id, &signature, &args) {
                    let updated = restore_response_identity(updated, response_id, &call_id, &name);
                    return Some(Edit::Payload(updated));
                }
            }
        }
        self.place_call(item)
    }

    /// Content `ci` with `part` added after its parts.
    fn append(&self, ci: usize, part: &[u8]) -> Option<Vec<u8>> {
        self.walk(ci);
        let content = &self.contents[ci];
        let listed = content.content.get("parts").is_array();
        let mut out = content.raw();
        gj::set_raw(&mut out, if listed { "parts.-1" } else { "parts.0" }, part).then_some(out)
    }

    /// `appendAntigravityFunctionCallToModelContent`: a parallel call appended to a model
    /// turn; the turn's first call gets the bypass signature when it has none.
    fn append_call(&self, ci: usize, name: &[u8], call_id: &[u8], signature: &[u8], args: &Res<'_>) -> Option<Vec<u8>> {
        let content = &self.contents[ci];
        if !content.content.get("parts").is_array() {
            return None;
        }
        let mut members = vec![("functionCall", value_call(name, call_id, args)?)];
        let first = !content.parts.iter().any(|part| part.get("functionCall").exists());
        let signature = if signature.is_empty() && first {
            BYPASS
        } else {
            signature
        };
        if !signature.is_empty() {
            members.push(("thoughtSignature", quoted(signature)));
        }
        self.append(ci, &object(&members))
    }

    /// The item's call at its recorded position, when no response locates it.
    fn place_call(&self, item: &Res<'_>) -> Option<Edit> {
        let ci = usize::try_from(item.get("contentIndex").int()).ok()?;
        if ci >= self.contents.len() || !self.context_matches(item, ci as i64) {
            return None;
        }
        let signature = field(item, "thoughtSignature");
        let existing = usize::try_from(item.get("partIndex").int())
            .ok()
            .and_then(|pi| Some((pi, self.contents[ci].parts.get(pi)?)))
            .filter(|(_, part)| part.kind != Kind::Null);
        let mut parts = Parts::new();
        let Some((pi, part)) = existing else {
            let mut members = vec![("functionCall", recorded_call(item))];
            if !signature.is_empty() {
                members.push(("thoughtSignature", quoted(&signature)));
            }
            let content = self.append(ci, &object(&members))?;
            return Some(Edit::Parts {
                grown: Some((ci, content)),
                parts,
            });
        };
        if !signature.is_empty() && !has_native_signature(&part.get("thoughtSignature").bytes()) {
            self.sign_part(&mut parts, (ci, pi), &signature);
        }
        if !part.get("functionCall").exists() {
            gj::set_raw(self.edited(&mut parts, (ci, pi)), "functionCall", recorded_call(item));
        }
        (!parts.is_empty()).then_some(Edit::Parts { grown: None, parts })
    }
}

/// The `functionCall` an item recorded.
fn recorded_call(item: &Res<'_>) -> Vec<u8> {
    let args = item.get("args");
    let call_id = field(item, "call_id");
    let mut members = vec![];
    if args.kind == Kind::String {
        members.push(("args", quoted(&args.bytes())));
    } else if let Some(parsed) = GoValue::parse_f64(args.raw()) {
        members.push(("args", parsed.marshal()));
    }
    if !call_id.is_empty() {
        members.push(("id", quoted(&call_id)));
    }
    members.push(("name", quoted(&field(item, "name"))));
    object(&members)
}
