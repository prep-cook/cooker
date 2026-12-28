//! Merging a stream into one response.

use super::*;

// ---------------------------------------------------------------------------------------
// Merged streams (convertStreamToNonStream)

/// A run of text or thought parts merged into one part.
#[derive(Default)]
struct Pending {
    pub(super) kind: Option<bool>,
    pub(super) text: Vec<u8>,
    pub(super) signature: Vec<u8>,
}

impl Pending {
    /// `flushPending`: blank text runs vanish; a blank thought survives with a signature.
    fn flush(&mut self, parts: &mut Vec<Vec<u8>>) {
        let Some(thought) = self.kind.take() else {
            return;
        };
        let text = std::mem::take(&mut self.text);
        let signature = std::mem::take(&mut self.signature);
        let blank = trim_space(&text).is_empty();
        if !thought {
            if !blank {
                let mut part = b"{\"text\":".to_vec();
                gj::marshal_str(&mut part, &text, true);
                part.push(b'}');
                parts.push(part);
            }
            return;
        }
        if blank && signature.is_empty() {
            return;
        }
        // map[string]interface{} marshals with sorted keys.
        let mut part = b"{\"text\":".to_vec();
        gj::marshal_str(&mut part, &text, true);
        part.extend_from_slice(b",\"thought\":true");
        if !signature.is_empty() {
            part.extend_from_slice(b",\"thoughtSignature\":");
            gj::marshal_str(&mut part, &signature, true);
        }
        part.push(b'}');
        parts.push(part);
    }

    fn extend(&mut self, parts: &mut Vec<Vec<u8>>, items: &Res<'_>) {
        if !items.is_array() {
            return;
        }
        for part in items.array() {
            let call = part.get("functionCall").exists();
            let inline = part.get("inlineData").exists() || part.get("inline_data").exists();
            if call || inline {
                self.flush(parts);
                parts.push(normalized_part(&part));
                continue;
            }
            let thought = part.get("thought").bool();
            if thought || part.get("text").exists() {
                if self.kind.is_some_and(|k| k != thought) {
                    self.flush(parts);
                }
                self.kind = Some(thought);
                self.text.extend_from_slice(&part.get("text").bytes());
                let mut signature = part.get("thoughtSignature").bytes().into_owned();
                if signature.is_empty() {
                    signature = part.get("thought_signature").bytes().into_owned();
                }
                if thought && !signature.is_empty() {
                    self.signature = signature;
                }
                continue;
            }
            self.flush(parts);
            parts.push(normalized_part(&part));
        }
    }
}

/// A part kept as is, through Go's map round trip: sorted keys, float64 numbers, the
/// signature as `thoughtSignature` and `inline_data` as `inlineData`.
fn normalized_part(part: &Res<'_>) -> Vec<u8> {
    let mut map = GoValue::parse_f64(part.raw())
        .and_then(|v| v.into_object().ok())
        .unwrap_or_default();
    let mut signature = part.get("thoughtSignature").bytes().into_owned();
    if signature.is_empty() {
        signature = part.get("thought_signature").bytes().into_owned();
    }
    if !signature.is_empty() {
        map.insert(
            "thoughtSignature".into(),
            GoValue::String(String::from_utf8_lossy(&signature).into_owned()),
        );
        map.remove("thought_signature");
    }
    if let Some(inline) = map.remove("inline_data") {
        map.insert("inlineData".into(), inline);
    }
    GoValue::Object(map).marshal()
}

/// `convertStreamToNonStream`: the stream's `response` objects (or bare Gemini answers)
/// merged into one, text and thought runs joined, the last trace ID, role, finish
/// reason, model version, response ID and usage kept (zero usage when none).
pub(crate) fn merge_stream(stream: &[u8]) -> Vec<u8> {
    let mut template: Vec<u8> = Vec::new();
    let (mut trace, mut finish, mut version, mut response_id, mut role) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), None::<Vec<u8>>);
    let mut usage: Option<Vec<u8>> = None;
    let mut block = None;
    let mut parts: Vec<Vec<u8>> = Vec::new();
    let mut pending = Pending::default();
    for line in stream.split(|b| *b == b'\n') {
        let line = trim_space(line);
        if line.is_empty() || !gj::valid(line) {
            continue;
        }
        let root = gj::parse(line);
        let mut response = root.get("response");
        if !response.exists() {
            let block_usage = block.is_some() && root.get("*sageMetadata").exists();
            if !root.get("candidates").exists() && !crate::gemini_stream::prompt_blocked(&root) && !block_usage {
                continue;
            }
            response = root.clone();
        }
        template = response.raw().to_vec();
        let text_of = |r: Res<'_>| (r.exists() && !r.bytes().is_empty()).then(|| r.bytes().into_owned());
        if let Some(t) = text_of(root.get("traceId")) {
            trace = t;
        }
        let r = response.get("candidates.0.content.role");
        if r.exists() {
            role = Some(r.bytes().into_owned());
        }
        if let Some(f) = text_of(response.get("candidates.0.finishReason")) {
            finish = f;
        }
        if let Some(v) = text_of(response.get("modelVersion")) {
            version = v;
        }
        if let Some(id) = text_of(response.get("responseId")) {
            response_id = id;
        }
        if crate::gemini_stream::prompt_blocked(&response) {
            block = Some(response.get("promptFeedback").raw().to_vec());
        }
        // Without a candidate finish, a block's usage can arrive under the filtered name.
        let filtered = block.as_ref().map(|_| response.get("cpaUsageMetadata"));
        if let Some(u) = [response.get("usageMetadata"), root.get("usageMetadata")]
            .into_iter()
            .chain(filtered)
            .find(Res::exists)
        {
            usage = Some(u.raw().to_vec());
        }
        pending.extend(&mut parts, &response.get("candidates.0.content.parts"));
    }
    pending.flush(&mut parts);
    if template.is_empty() {
        template = br#"{"candidates":[{"content":{"role":"model","parts":[]}}]}"#.to_vec();
    }
    // A block without a finish reason leaves no candidate: an unfinished one would hide the block.
    let answered = block.is_none() || !finish.is_empty();
    if let Some(feedback) = block {
        gj::set_raw(&mut template, "promptFeedback", feedback);
    }
    if answered {
        gj::set_raw(&mut template, "candidates.0.content.parts", gj::join(&parts));
        if let Some(role) = role.filter(|r| !r.is_empty()) {
            gj::set_str(&mut template, "candidates.0.content.role", role);
        }
    }
    if !finish.is_empty() {
        gj::set_str(&mut template, "candidates.0.finishReason", finish);
    }
    if !version.is_empty() {
        gj::set_str(&mut template, "modelVersion", version);
    }
    if !response_id.is_empty() {
        gj::set_str(&mut template, "responseId", response_id);
    }
    match usage {
        Some(usage) => {
            gj::set_raw(&mut template, "usageMetadata", usage);
        }
        None => zero_usage(&mut template),
    }
    let mut out = br#"{"response":{},"traceId":""}"#.to_vec();
    gj::set_raw(&mut out, "response", template);
    if !trace.is_empty() {
        gj::set_str(&mut out, "traceId", trace);
    }
    out
}

/// Zero counts for an answer that has none.
fn zero_usage(response: &mut Vec<u8>) {
    if gj::get(response, "usageMetadata").exists() {
        return;
    }
    for key in ["promptTokenCount", "candidatesTokenCount", "totalTokenCount"] {
        gj::set_int(response, &format!("usageMetadata.{key}"), 0);
    }
}
