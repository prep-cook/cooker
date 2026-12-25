//! Wire policy shared by the Responses HTTP adapters; Flow owns history and learned state.

use ck_data_control::continuation::{NativeBinding, NativeBindingKey};
use sha2::{Digest, Sha256};
use std::sync::{Arc, PoisonError};

use crate::codec::{self, document::Document, responses::response::Ingress};
use crate::json as gj;
use crate::openai_compat_http::GoHeaders;
use crate::openai_compat_payload as payload;
use crate::types::{Attempt, NativeAttempt, NativeObservation, Request};

pub(crate) fn input_start(request: &Request<'_>) -> Option<usize> {
    request.native.filter(|state| state.allow_storage)?;
    request.native_lookup?;
    let doc = request.validated().view().document;
    let x = doc.member(doc.root(), "x_ck").ok()??;
    let node = doc.member(x, "native_input_start").ok()??;
    usize::try_from(doc.unsigned(node).ok()?).ok()
}

pub(crate) struct Target<'a> {
    pub endpoint: &'a str,
    pub headers: &'a GoHeaders,
    pub provider: &'a str,
    pub model: &'a str,
    pub entry_enabled: bool,
    /// xAI sends false even when the client did not explicitly opt out.
    pub explicit_off: bool,
}

/// A provider-shaped native candidate, still subject to exact fingerprint matching.
pub(crate) struct Alternate<'a> {
    pub headers: &'a GoHeaders,
    pub body: Vec<u8>,
}

#[derive(Default)]
pub(crate) struct Wire {
    sent: Option<Arc<NativeBinding>>,
    stored_key: Option<NativeBindingKey>,
    pub uses_alternate: bool,
}

impl Wire {
    /// The delta builder receives the final, already policy-shaped input. It must not
    /// return a tail if payload rules or provider rewrites made the cut ambiguous.
    pub fn prepare(
        request: &Request<'_>,
        attempt: &Attempt<'_>,
        target: Target<'_>,
        body: &mut Vec<u8>,
        alternate: Option<Alternate<'_>>,
        delta: impl FnOnce(&[u8]) -> Option<Vec<u8>>,
    ) -> codec::Result<Self> {
        let mut wire = Self::default();
        let Some(native) = request.native else { return Ok(wire) };
        gj::delete(body, "previous_response_id");
        if !target.explicit_off {
            gj::delete(body, "store");
        }
        let allowed = native.allow_storage
            && attempt
                .cfg
                .native_allowed(target.provider, target.model, target.entry_enabled);
        if allowed {
            payload::set_bool_if_different(body, "store", true);
            let key = binding_key(attempt, &target, target.headers, body);
            let delta = request.native_lookup.and_then(|lookup| {
                let (observed, alternate) = if let Some(observed) = lookup(key) {
                    (observed, None)
                } else {
                    let mut candidate = alternate?;
                    gj::delete(&mut candidate.body, "previous_response_id");
                    payload::set_bool_if_different(&mut candidate.body, "store", true);
                    let key = binding_key(attempt, &target, candidate.headers, &candidate.body);
                    (lookup(key)?, Some(candidate.body))
                };
                delta(gj::get(body, "input").raw()).map(|input| (input, observed, alternate))
            });
            let learn = native_target(target.endpoint, attempt, target.headers, target.provider, target.model);
            if request.native_storage(learn, delta.is_some()) {
                if let Some((input, observed, alternate)) = delta {
                    if let Some(alternate) = alternate {
                        *body = alternate;
                        wire.uses_alternate = true;
                    }
                    *body = gj::try_set_raw(body, "input", input).map_err(|_| codec::Error::Schema)?;
                    *body = gj::try_set_str(body, "previous_response_id", observed.reference.as_bytes())
                        .map_err(|_| codec::Error::Schema)?;
                    wire.sent = Some(observed);
                } else {
                    wire.stored_key = Some(key);
                }
                return Ok(wire);
            }
            if !target.explicit_off {
                gj::delete(body, "store");
            }
        }
        if target.explicit_off || gj::get(request.client.original, "store").kind == gj::Kind::False {
            payload::set_bool_if_different(body, "store", false);
        }
        Ok(wire)
    }

    pub fn observe(self, native: Option<&NativeAttempt>, ingress: &mut Ingress, stream: bool) {
        let Some(native) = native else { return };
        let Self {
            mut sent, stored_key, ..
        } = self;
        if sent.is_some() {
            ingress.hide_private_reference();
        }
        if stream && let Some(sent) = sent.take() {
            let observation = native.observation.clone();
            ingress.confirm_opening(Box::new(move |opening| {
                let confirmed = opening.is_some_and(|(doc, root)| native_echo(doc, root, &sent.reference));
                if !confirmed {
                    *observation.lock().unwrap_or_else(PoisonError::into_inner) = NativeObservation::Repair {
                        missing_echo: true,
                        rejected: Some(sent.clone()),
                    };
                }
                confirmed
            }));
        }
        if stored_key.is_some() || sent.is_some() {
            let observation = native.observation.clone();
            ingress.on_completed(Box::new(move |doc, root| {
                let value = if let Some(sent) = &sent {
                    if native_echo(doc, root, &sent.reference) {
                        NativeObservation::None
                    } else {
                        NativeObservation::Repair {
                            missing_echo: true,
                            rejected: Some(sent.clone()),
                        }
                    }
                } else if let Some(key) = stored_key
                    && let Some(reference) = native_stored_id(doc, root)
                {
                    NativeObservation::Stored(NativeBinding { key, reference })
                } else {
                    NativeObservation::None
                };
                *observation.lock().unwrap_or_else(PoisonError::into_inner) = value;
            }));
        }
    }

    pub fn refused(&self, native: Option<&NativeAttempt>, status: u16, body: &[u8]) -> bool {
        let Some(native) = native else { return false };
        if !native_reference_refused(status, body, self.sent.is_some(), self.stored_key.is_some()) {
            return false;
        }
        *native.observation.lock().unwrap_or_else(PoisonError::into_inner) = NativeObservation::Repair {
            missing_echo: false,
            rejected: self.sent.clone(),
        };
        true
    }
}

fn binding_key(attempt: &Attempt<'_>, target: &Target<'_>, headers: &GoHeaders, body: &[u8]) -> NativeBindingKey {
    let mut identity = identity(attempt, target.endpoint, headers);
    hash_part(&mut identity, target.provider);
    hash_part(&mut identity, target.model);
    NativeBindingKey {
        target: identity.finalize().into(),
        envelope: native_key(Sha256::new(), target.model, body),
    }
}

/// Hash the effective request headers (including custom Authorization, Host or tenant
/// headers). A rotated credential revision or client-supplied header never shares a fact.
pub(crate) fn identity(attempt: &Attempt<'_>, endpoint: &str, headers: &GoHeaders) -> Sha256 {
    let mut key = Sha256::new();
    key.update(attempt.credential.revision.to_le_bytes());
    hash_part(&mut key, &attempt.credential.id);
    hash_part(&mut key, endpoint);
    for (name, value) in headers.pairs() {
        hash_part(&mut key, name);
        hash_part(&mut key, value);
    }
    key
}

pub(crate) fn hash_part(key: &mut Sha256, value: &str) {
    key.update(value.len().to_le_bytes());
    key.update(value.as_bytes());
}

// Unlike the binding fingerprint, this key excludes the request envelope, routing
// session and credential revision. Hash effective authentication/authority, never
// retain their values in the learned table.
fn native_target(endpoint: &str, attempt: &Attempt<'_>, headers: &GoHeaders, provider: &str, model: &str) -> [u8; 32] {
    let mut key = Sha256::new();
    for value in [provider, &attempt.credential.id, endpoint, model] {
        hash_part(&mut key, value);
    }
    for header in [
        "Authorization",
        "Cookie",
        "Host",
        "OpenAI-Organization",
        "OpenAI-Project",
        "X-Api-Key",
        "Api-Key",
    ] {
        hash_part(&mut key, headers.get(header).unwrap_or_default());
    }
    key.finalize().into()
}

pub(crate) fn native_key(mut identity: Sha256, model: &str, body: &[u8]) -> [u8; 32] {
    hash_part(&mut identity, model);
    let mut fields = Vec::new();
    gj::parse(body).each(|k, v| {
        let k = k.str();
        if !matches!(k.as_ref(), "input" | "previous_response_id" | "stream" | "type") {
            fields.push((k, Sha256::digest(v.raw())));
        }
        true
    });
    fields.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    for (name, raw) in fields {
        hash_part(&mut identity, &name);
        identity.update(raw);
    }
    identity.finalize().into()
}

pub(crate) fn native_delta(input: &[u8], mark: usize) -> Option<Vec<u8>> {
    if input.first() != Some(&b'[') || input.last() != Some(&b']') {
        return None;
    }
    let tail = input.get(mark..input.len() - 1)?;
    let tail = if mark == 1 { tail } else { tail.strip_prefix(b",")? };
    if tail.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(tail.len() + 2);
    out.push(b'[');
    out.extend_from_slice(tail);
    out.push(b']');
    Some(out)
}

fn native_echo(doc: &Document, response: usize, reference: &str) -> bool {
    doc.member(response, "previous_response_id")
        .ok()
        .flatten()
        .is_some_and(|node| doc.string_is(node, reference).unwrap_or(false))
}

fn native_stored_id(doc: &Document, root: usize) -> Option<std::sync::Arc<str>> {
    let status = doc.required(root, "status").ok()?;
    let store = doc.required(root, "store").ok()?;
    if !doc.string_is(status, "completed").ok()?
        || !matches!(doc.node(store).ok()?.value, codec::document::Value::Bool(true))
    {
        return None;
    }
    for field in ["error", "incomplete_details"] {
        if let Some(node) = doc.member(root, field).ok()?
            && !matches!(doc.node(node).ok()?.value, codec::document::Value::Null)
        {
            return None;
        }
    }
    let id = doc.required(root, "id").ok()?;
    let mut chars = doc.chars(id).ok()?;
    let mut value = String::new();
    while let Some(c) = chars.next_scalar().ok()? {
        value.push(c);
        if value.len() > NativeBinding::MAX_REFERENCE_BYTES {
            return None;
        }
    }
    (!value.trim().is_empty()).then(|| value.into())
}

fn native_reference_refused(status: u16, body: &[u8], sent_reference: bool, sent_store: bool) -> bool {
    if status != 400 || (!sent_reference && !sent_store) {
        return false;
    }
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    let detail = value.get("error").unwrap_or(&value);
    if detail.get("type").and_then(serde_json::Value::as_str) != Some("invalid_request_error") {
        return false;
    }
    for field in ["status", "code", "param", "type"] {
        if let (Some(outer), Some(inner)) = (value.get(field), detail.get(field))
            && outer != inner
        {
            return false;
        }
    }
    if [value.get("status"), detail.get("status")]
        .into_iter()
        .flatten()
        .any(|v| v.as_u64() != Some(400))
    {
        return false;
    }
    match detail.get("code").and_then(serde_json::Value::as_str) {
        Some("previous_response_not_found") => sent_reference,
        Some("unsupported_parameter" | "unknown_parameter") => {
            match detail.get("param").and_then(serde_json::Value::as_str) {
                Some("previous_response_id") => sent_reference,
                Some("store") => sent_store,
                _ => false,
            }
        }
        _ => false,
    }
}

#[cfg(test)]
#[path = "native_responses_tests.rs"]
mod tests;
