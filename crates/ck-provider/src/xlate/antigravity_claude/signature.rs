//! Gemini signature carriers and thinking signature resolution.

use super::*;

// ---------------------------------------------------------------------------------------
// Gemini signature carriers (signature_validation.go)

const CARRIER_PREFIX: &[u8] = b"cpa-gemini-carrier-v1:";
pub(crate) const NEXT: &str = "next";
pub(crate) const PREVIOUS: &str = "previous";
pub(crate) const STANDALONE: &str = "standalone";
pub(crate) const TEXT: &str = "text";
pub(crate) const FUNCTION: &str = "function";
pub(crate) const ANY: &str = "any";

/// encodeGeminiClaudeCarrierSignature.
pub(crate) fn encode_carrier(raw_signature: &[u8], direction: &str, target: &str) -> Vec<u8> {
    use base64::Engine;
    let raw = trim_space(raw_signature);
    if raw.is_empty() {
        return vec![];
    }
    let encoded = crate::xlate::antigravity_support::gemini_responses::go_base64(false).encode(raw);
    [
        CARRIER_PREFIX,
        direction.as_bytes(),
        b":",
        target.as_bytes(),
        b":",
        encoded.as_bytes(),
    ]
    .concat()
}

/// decodeGeminiClaudeCarrierSignature's result: an unmarked signature passes through.
pub(super) struct Carrier {
    pub(super) signature: Vec<u8>,
    pub(super) direction: Vec<u8>,
    pub(super) target: Vec<u8>,
    pub(super) marked: bool,
    pub(super) ok: bool,
}

fn block_kind(marked: bool, target: &[u8]) -> BlockKind {
    if marked && target == FUNCTION.as_bytes() {
        BlockKind::GeminiFunctionCall
    } else {
        BlockKind::GeminiModelPart
    }
}

/// decodeGeminiClaudeCarrierSignature: a marked carrier is valid only with a known
/// direction and target and a Gemini-compatible, non-bypass inner signature.
pub(super) fn decode_carrier(raw_signature: &[u8]) -> Carrier {
    let raw = trim_space(raw_signature);
    let fail = Carrier {
        signature: vec![],
        direction: vec![],
        target: vec![],
        marked: true,
        ok: false,
    };
    let Some(rest) = raw.strip_prefix(CARRIER_PREFIX) else {
        return Carrier {
            signature: raw.to_vec(),
            direction: vec![],
            target: vec![],
            marked: false,
            ok: true,
        };
    };
    if raw.len() > sig::MAX_GEMINI_THOUGHT_SIGNATURE_LEN * 4 / 3 + 1024 {
        return fail;
    }
    let mut fields = rest.splitn(3, |&c| c == b':');
    let (Some(direction), Some(target), Some(payload)) = (fields.next(), fields.next(), fields.next()) else {
        return fail;
    };
    if ![NEXT, PREVIOUS, STANDALONE].iter().any(|d| d.as_bytes() == direction)
        || ![TEXT, FUNCTION, ANY].iter().any(|t| t.as_bytes() == target)
    {
        return fail;
    }
    let Some(decoded) = crate::xlate::antigravity_support::gemini_responses::go_base64_decode(payload, false) else {
        return fail;
    };
    if decoded.is_empty() || decoded.starts_with(CARRIER_PREFIX) {
        return fail;
    }
    let Some(normalized) =
        sig::compatible_signature_for_provider_block(Provider::Gemini, &decoded, block_kind(true, target))
    else {
        return fail;
    };
    if sig::is_gemini_bypass(sig::payload_without_provider_prefix(normalized.as_bytes())) {
        return fail;
    }
    Carrier {
        signature: normalized.into_bytes(),
        direction: direction.to_vec(),
        target: target.to_vec(),
        marked: true,
        ok: true,
    }
}

/// geminiClaudeSemanticTargetKind.
fn semantic_kind(block: &Res<'_>) -> &'static str {
    match block.get("type").bytes().as_ref() {
        b"text" => TEXT,
        b"tool_use" => FUNCTION,
        b"thinking" if !trim_space(&block.get("thinking").bytes()).is_empty() => TEXT,
        _ => "",
    }
}

/// Per block, the kind of the nearest semantic block before and after it, skipping empty
/// thinking blocks; `""` when there is none.
pub(super) fn neighbour_kinds(blocks: &[Res<'_>]) -> (Vec<&'static str>, Vec<&'static str>) {
    // `Some` for the blocks that end a walk over empty thinking.
    let stops: Vec<Option<&'static str>> = blocks
        .iter()
        .map(|block| {
            let kind = semantic_kind(block);
            let skipped = kind.is_empty()
                && block.get("type").bytes().as_ref() == b"thinking"
                && trim_space(&block.get("thinking").bytes()).is_empty();
            (!skipped).then_some(kind)
        })
        .collect();
    let nearest = |last: &mut &'static str, stop: &Option<&'static str>| {
        let found = *last;
        *last = stop.unwrap_or(found);
        Some(found)
    };
    let before = stops.iter().scan("", nearest).collect();
    let mut after: Vec<_> = stops.iter().rev().scan("", nearest).collect();
    after.reverse();
    (before, after)
}

/// geminiClaudeIsValidNonEmptyThinking: a thinking signature valid in place, given the
/// kind of the next semantic block.
fn valid_non_empty_thinking(raw: &[u8], next_kind: &str) -> bool {
    if raw.is_empty() {
        return false;
    }
    let carrier = decode_carrier(raw);
    if !carrier.ok {
        return sig::compatible_signature_for_provider_block(Provider::Gemini, raw, BlockKind::GeminiModelPart)
            .is_some();
    }
    let kind = block_kind(carrier.marked, &carrier.target);
    if sig::compatible_signature_for_provider_block(Provider::Gemini, &carrier.signature, kind).is_none() {
        return false;
    }
    if carrier.marked {
        let (direction, target) = (carrier.direction.as_slice(), carrier.target.as_slice());
        if direction == PREVIOUS.as_bytes() || (direction == STANDALONE.as_bytes() && target == FUNCTION.as_bytes()) {
            return false;
        }
        if direction == NEXT.as_bytes()
            && (next_kind.is_empty() || (target != ANY.as_bytes() && target != next_kind.as_bytes()))
        {
            return false;
        }
    }
    true
}

/// geminiClaudePrecomputeCarrierContext: for each block, the kind of the next semantic
/// block and whether a valid `previous` carrier trails it.
fn carrier_context(blocks: &[Res<'_>]) -> (Vec<&'static str>, Vec<bool>) {
    let n = blocks.len();
    let (mut next_kind, mut trailing) = (vec![""; n], vec![false; n]);
    let mut previous_target: Option<Vec<u8>> = None;
    let mut latest: Option<usize> = None;
    let mut current = "";
    for i in (0..n).rev() {
        let block = &blocks[i];
        next_kind[i] = current;
        match block.get("type").bytes().as_ref() {
            b"thinking" => {
                let text = trim_space(&block.get("thinking").bytes()).to_vec();
                let raw = trim_space(&block.get("signature").bytes()).to_vec();
                if text.is_empty() {
                    let carrier = decode_carrier(&raw);
                    previous_target = (carrier.ok
                        && carrier.marked
                        && carrier.direction == PREVIOUS.as_bytes()
                        && sig::compatible_signature_for_provider_block(
                            Provider::Gemini,
                            &carrier.signature,
                            block_kind(true, &carrier.target),
                        )
                        .is_some())
                    .then_some(carrier.target);
                    continue;
                }
                if !raw.is_empty() && !valid_non_empty_thinking(&raw, current) {
                    previous_target = None;
                    latest = None;
                    current = "";
                    continue;
                }
                current = TEXT;
                if previous_target
                    .as_deref()
                    .is_some_and(|t| t == ANY.as_bytes() || t == TEXT.as_bytes())
                    || latest.is_some_and(|l| trailing[l])
                {
                    trailing[i] = true;
                }
                previous_target = None;
                latest = Some(i);
            }
            kind @ (b"text" | b"tool_use") => {
                let semantic = if kind == b"tool_use" { FUNCTION } else { TEXT };
                current = semantic;
                if previous_target
                    .as_deref()
                    .is_some_and(|t| t == ANY.as_bytes() || t == semantic.as_bytes())
                {
                    trailing[i] = true;
                }
                previous_target = None;
                latest = Some(i);
            }
            _ => {
                previous_target = None;
                latest = None;
                current = "";
            }
        }
    }
    (next_kind, trailing)
}

/// StripInvalidGeminiSignatureThinkingBlocks: assistant thinking blocks keep only
/// signatures (or carriers in a valid position) that can be replayed to Gemini; an
/// unsigned non-empty thought survives when a carrier covers it.
pub(crate) fn strip_invalid_gemini_signature_thinking_blocks(payload: &[u8]) -> Vec<u8> {
    let messages = gj::get(payload, "messages");
    if !messages.is_array() {
        return payload.to_vec();
    }
    let mut changed = false;
    let mut message_items: Vec<Vec<u8>> = Vec::new();
    for message in messages.array() {
        let mut message_json = message.raw().to_vec();
        let content = message.get("content");
        if !content.is_array() {
            message_items.push(message_json);
            continue;
        }
        let assistant = message.get("role").bytes().eq_ignore_ascii_case(b"assistant");
        let blocks = content.array();
        let (next_kind, trailing) = carrier_context(&blocks);
        let mut content_changed = false;
        let mut items: Vec<&[u8]> = Vec::with_capacity(blocks.len());
        let mut pending_target: Vec<u8> = Vec::new();
        let mut previous_kind = "";
        for (index, block) in blocks.iter().enumerate() {
            let kind = block.get("type").bytes();
            if kind.as_ref() != b"thinking" {
                pending_target.clear();
                previous_kind = match kind.as_ref() {
                    b"tool_use" => FUNCTION,
                    b"text" => TEXT,
                    _ => "",
                };
                items.push(block.raw());
                continue;
            }
            let raw = trim_space(&block.get("signature").bytes()).to_vec();
            let text = trim_space(&block.get("thinking").bytes()).to_vec();
            let pending = pending_target.as_slice();
            if assistant
                && raw.is_empty()
                && !text.is_empty()
                && (pending == ANY.as_bytes() || pending == TEXT.as_bytes() || trailing[index])
            {
                pending_target.clear();
                previous_kind = TEXT;
                items.push(block.raw());
                continue;
            }
            let carrier = decode_carrier(&raw);
            let block_kind = block_kind(carrier.marked, &carrier.target);
            let target = carrier.target.as_slice();
            let mut misplaced = false;
            if carrier.marked {
                let direction = carrier.direction.as_slice();
                if direction == NEXT.as_bytes() {
                    let next = next_kind[index];
                    misplaced = next.is_empty() || (target != ANY.as_bytes() && target != next.as_bytes());
                } else if direction == PREVIOUS.as_bytes() {
                    misplaced =
                        previous_kind.is_empty() || (target != ANY.as_bytes() && target != previous_kind.as_bytes());
                } else if direction == STANDALONE.as_bytes() {
                    misplaced = !text.is_empty() && target == FUNCTION.as_bytes();
                }
                if !text.is_empty() && direction == PREVIOUS.as_bytes() {
                    misplaced = true;
                }
            }
            let inner = if carrier.marked {
                carrier.signature.as_slice()
            } else {
                raw.as_slice()
            };
            let drop = !carrier.ok
                || !assistant
                || misplaced
                || sig::compatible_signature_for_provider_block(Provider::Gemini, inner, block_kind).is_none();
            if drop {
                pending_target.clear();
                if !text.is_empty() {
                    previous_kind = "";
                }
                content_changed = true;
                continue;
            }
            pending_target = if carrier.marked && carrier.direction == NEXT.as_bytes() {
                carrier.target.clone()
            } else {
                Vec::new()
            };
            if !text.is_empty() {
                previous_kind = TEXT;
            }
            items.push(block.raw());
        }
        if content_changed {
            gj::set_raw(&mut message_json, "content", gj::join(&items));
            changed = true;
        }
        message_items.push(message_json);
    }
    if !changed {
        return payload.to_vec();
    }
    gj::try_set_raw(payload, "messages", gj::join(&message_items)).unwrap_or_else(|_| payload.to_vec())
}

// ---------------------------------------------------------------------------------------
// Signature resolution

pub(super) fn provider(model: &str) -> Provider {
    sig::provider_from_model_name(model)
}

/// resolveProviderCompatibleSignature, except that a valid Claude signature, on a thinking
/// block or a tool call, goes upstream as the client holds it (ruling 68): only CLIProxyAPI's
/// legacy `<group>#` prefix comes off, without its double-layer rewrite.
pub(crate) fn provider_compatible(target: Provider, raw: &[u8], kind: BlockKind) -> Vec<u8> {
    if raw.is_empty() {
        return vec![];
    }
    if target == Provider::Claude {
        if compatible_antigravity_claude_thinking_signature(raw).is_none() {
            return vec![];
        }
        // The check reads a trimmed view; the bytes stay as held, whitespace included, less only
        // a legacy prefix.
        let lead = trim_space(raw).as_ptr() as usize - raw.as_ptr() as usize;
        return match sig::split_provider_prefix(raw) {
            Some(_) => {
                let hash = lead + raw[lead..].iter().position(|b| *b == b'#').unwrap_or(0);
                [&raw[..lead], &raw[hash + 1..]].concat()
            }
            None => raw.to_vec(),
        };
    }
    sig::compatible_signature_for_provider_block(target, raw, kind)
        .map(String::into_bytes)
        .unwrap_or_default()
}

/// resolveThinkingSignature: Gemini targets unwrap carriers; Claude targets keep a valid
/// client signature (ruling 68); others use the client signature or, without one, the signature
/// cache (cache mode), or the bypass rules.
pub(super) fn resolve_thinking_signature(model: &str, text: &[u8], raw: &[u8]) -> Vec<u8> {
    let target = provider(model);
    if target == Provider::Gemini {
        let carrier = decode_carrier(raw);
        if !carrier.ok {
            return vec![];
        }
        return provider_compatible(target, &carrier.signature, block_kind(carrier.marked, &carrier.target));
    }
    // Owner ruling 68: an unsigned block for a Claude model gets no cached signature.
    // CLIProxyAPI and OmniRoute both drop unsigned and invalid blocks.
    if target == Provider::Claude {
        return provider_compatible(target, raw, BlockKind::Unknown);
    }
    if replay_cache::signature_cache_enabled() {
        if !raw.is_empty() {
            return provider_compatible(target, raw, BlockKind::Unknown);
        }
        if !text.is_empty() {
            let cached = replay_cache::cached_signature(model, text);
            if !cached.is_empty() {
                return cached;
            }
        }
        return vec![];
    }
    let signature = provider_compatible(target, raw, BlockKind::Unknown);
    if !signature.is_empty() {
        return signature;
    }
    bypass_signature(target, raw)
}

/// resolveBypassModeSignatureForProvider.
fn bypass_signature(target: Provider, raw: &[u8]) -> Vec<u8> {
    if raw.is_empty() {
        return vec![];
    }
    match target {
        Provider::Unknown => {
            let options = ClaudeValidation {
                strict: replay_cache::signature_bypass_strict(),
                ..ClaudeValidation::default()
            };
            sig::normalize_claude_thinking_signature(raw, options)
                .map(String::into_bytes)
                .unwrap_or_default()
        }
        _ => vec![],
    }
}

/// hasResolvedThinkingSignature.
pub(super) fn has_resolved_signature(model: &str, signature: &[u8]) -> bool {
    let target = provider(model);
    if target == Provider::Claude {
        return compatible_antigravity_claude_thinking_signature(signature).is_some();
    }
    if sig::compatible_signature_for_provider(target, signature).is_some() {
        return true;
    }
    if replay_cache::signature_cache_enabled() {
        return replay_cache::has_valid_signature(model, signature);
    }
    !signature.is_empty()
}

/// resolveToolUseThoughtSignature: a compatible signature field, else the Gemini bypass
/// sentinel (never for Claude targets).
pub(super) fn tool_use_signature(model: &str, block: &Res<'_>) -> Vec<u8> {
    let target = provider(model);
    let kind = if target == Provider::Gemini {
        BlockKind::GeminiFunctionCall
    } else {
        BlockKind::Unknown
    };
    for path in [
        "signature",
        "thought_signature",
        "extra_content.google.thought_signature",
    ] {
        let value = block.get(path);
        if value.exists() {
            let signature = provider_compatible(target, &value.bytes(), kind);
            if !signature.is_empty() {
                return signature;
            }
        }
    }
    if target == Provider::Claude {
        vec![]
    } else {
        crate::signature::GEMINI_SKIP_THOUGHT_SIGNATURE_VALIDATOR
            .as_bytes()
            .to_vec()
    }
}
