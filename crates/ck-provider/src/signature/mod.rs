//! Thought-signature provenance (internal/signature): which provider family can replay
//! a signed reasoning block, and the request sanitizers built on that decision.
//!
//! Every validator is a structural check on the signature bytes; nothing here verifies
//! cryptography. Detection order and envelope rules follow Go exactly because a wrong
//! claim either drops valid history or replays a foreign signature upstream (400).

use crate::gostr::{GoStr, lower_bytes, trim_space};
mod claude;
mod claude_messages;
mod gemini;
mod gemini_sanitize;
mod gpt;
mod grok;
mod kimi;
pub(crate) mod wire;

pub use claude::*;
pub use claude_messages::*;
pub use gemini::*;
pub use gemini_sanitize::*;
pub use gpt::*;
pub use grok::*;
pub use kimi::*;

/// Go `base64.RawURLEncoding.DecodeString`; `Err` is Go's error text
/// (`illegal base64 data at input byte N`).
pub fn raw_url_base64_decode(src: &[u8]) -> Result<Vec<u8>, String> {
    wire::RAW_URL.decode(src)
}

/// Go `base64.StdEncoding.DecodeString`; `Err` is Go's error text.
pub fn std_base64_decode(src: &[u8]) -> Result<Vec<u8>, String> {
    wire::STD.decode(src)
}

/// A validation failure. The text matches Go's error string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

pub(crate) fn err<T>(message: impl Into<String>) -> Result<T, Error> {
    Err(Error(message.into()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Provider {
    /// Go's zero value `""`: behaves like `Unknown` but is reported as empty and does
    /// not trigger the model-name fallback in the Claude Messages sanitizer.
    #[default]
    Empty,
    Unknown,
    Claude,
    Gemini,
    GeminiBypass,
    Gpt,
    Kimi,
    /// Target-only: detection never returns it.
    Grok,
    Swe,
}

impl Provider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "",
            Self::Unknown => "unknown",
            Self::Claude => "claude",
            Self::Gemini => "gemini",
            Self::GeminiBypass => "gemini_bypass",
            Self::Gpt => "gpt",
            Self::Kimi => "kimi",
            Self::Grok => "grok",
            Self::Swe => "swe",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlockKind {
    Unknown,
    ClaudeThinking,
    GeminiModelPart,
    GeminiFunctionCall,
    GptReasoning,
}

#[derive(Debug, PartialEq, Eq)]
enum Decision {
    Preserve(String),
    DropBlock,
    DropSignature,
    ReplaceWithGeminiBypass,
    NoCompatibleReplacement,
}

/// `SignatureProviderFromModelName`.
pub fn provider_from_model_name(model: &str) -> Provider {
    let lower = model.trim().go_lower();
    let has = |s: &str| lower.contains(s);
    let starts = |s: &str| lower.starts_with(s);
    if has("claude") {
        Provider::Claude
    } else if has("gemini") {
        Provider::Gemini
    } else if has("gpt") || has("openai") || has("codex") || starts("o1") || starts("o3") || starts("o4") {
        Provider::Gpt
    } else if has("kimi") || has("moonshot") || starts("k2") || starts("k3") {
        Provider::Kimi
    } else if has("grok") {
        Provider::Grok
    } else if has("swe-") {
        Provider::Swe
    } else {
        Provider::Unknown
    }
}

/// Base64 first characters a self-describing envelope can start with (Claude CAIS
/// `C`, Claude/Gemini `E`, Antigravity double-layer CAQS `Q`, Claude double layer `R`,
/// GPT Fernet `g`).
const SELF_DESCRIBING_FIRST_CHARS: &[u8] = b"CEQRg";

/// The alphanumeric base64 core plus `extra`, as Go's `base64AlphabetSet`.
pub(crate) fn in_base64_alphabet(b: u8, extra: &[u8]) -> bool {
    b.is_ascii_alphanumeric() || extra.contains(&b)
}

/// First byte outside the alphabet with the rune Go's `utf8.DecodeRuneInString`
/// reports there (U+FFFD for an invalid sequence).
pub(crate) fn first_invalid_char(sig: &[u8], extra: &[u8]) -> Option<(usize, u32)> {
    let index = sig.iter().position(|b| !in_base64_alphabet(*b, extra))?;
    let rune = crate::json::decode_rune(&sig[index..]).0.map_or(0xfffd, |c| c as u32);
    Some((index, rune))
}

pub(crate) fn maybe_self_describing_envelope(sig: &[u8]) -> bool {
    sig.first().is_some_and(|b| SELF_DESCRIBING_FIRST_CHARS.contains(b))
}

/// Identifies a replay signature by its envelope, independent of the block it came from.
pub fn detect_provider(raw: impl AsRef<[u8]>) -> Provider {
    let sig = trim_space(raw.as_ref());
    if sig.is_empty() {
        return Provider::Unknown;
    }
    if let Some((prefixed, unprefixed)) = split_provider_prefix(sig) {
        // A second prefix would let detection and the replayed payload disagree.
        if unprefixed.contains(&b'#') {
            return Provider::Unknown;
        }
        return match prefixed {
            Provider::Gemini if is_gemini_bypass(unprefixed) => Provider::GeminiBypass,
            Provider::Gemini if is_recognized_gemini_signature(unprefixed) => Provider::Gemini,
            Provider::Claude
                if is_valid_claude_thinking_signature(unprefixed, ClaudeValidation::STRICT)
                    || is_valid_claude_cais_signature(unprefixed) =>
            {
                Provider::Claude
            }
            Provider::Gpt if is_valid_gpt_reasoning_signature(unprefixed) => Provider::Gpt,
            Provider::Swe if unprefixed.starts_with(b"sealed.v1.") => Provider::Swe,
            _ => Provider::Unknown,
        };
    }
    if sig.contains(&b'#') {
        return Provider::Unknown;
    }
    if is_gemini_bypass(sig) {
        return Provider::GeminiBypass;
    }
    if sig.starts_with(b"sealed.v1.") {
        return Provider::Swe;
    }
    if maybe_self_describing_envelope(sig) {
        if is_valid_gpt_reasoning_signature(sig) {
            return Provider::Gpt;
        }
        if is_valid_claude_cais_signature(sig) {
            return Provider::Claude;
        }
        if is_valid_claude_thinking_signature(sig, ClaudeValidation::STRICT) {
            return Provider::Claude;
        }
        if is_recognized_gemini_signature(sig) {
            return Provider::Gemini;
        }
    }
    if is_valid_kimi_thinking_signature(sig) {
        return Provider::Kimi;
    }
    Provider::Unknown
}

fn decide_compatibility(target: Provider, raw: &[u8], block_kind: BlockKind) -> Decision {
    let target = normalize_target(target);
    let detected = detect_provider(raw);
    // The double-wrapped envelope cannot be replayed to native Claude.
    if target == Provider::Claude
        && detected == Provider::Claude
        && payload_without_provider_prefix(raw).starts_with(b"Q")
    {
        return Decision::DropBlock;
    }
    if provider_matches_target(target, detected) {
        let normalized = normalize_compatible_signature(target, raw);
        if !normalized.is_empty() {
            return Decision::Preserve(normalized);
        }
    }
    match target {
        Provider::Gemini
            if matches!(
                block_kind,
                BlockKind::GeminiFunctionCall | BlockKind::GeminiModelPart | BlockKind::Unknown
            ) =>
        {
            Decision::ReplaceWithGeminiBypass
        }
        Provider::Gemini | Provider::Claude | Provider::Gpt | Provider::Swe | Provider::Grok => Decision::DropBlock,
        Provider::Kimi => Decision::DropSignature,
        _ => Decision::NoCompatibleReplacement,
    }
}

/// `SplitSignatureProviderPrefix`: `Some((provider, rest))` for this proxy's
/// `provider#signature` cache envelope.
pub fn split_provider_prefix(raw: &[u8]) -> Option<(Provider, &[u8])> {
    let raw = trim_space(raw);
    let hash = raw.iter().position(|b| *b == b'#')?;
    match provider_from_cache_prefix(&raw[..hash]) {
        Provider::Unknown => None,
        provider => Some((provider, trim_space(&raw[hash + 1..]))),
    }
}

/// `SignatureProviderFromCachePrefix`.
pub fn provider_from_cache_prefix(prefix: &[u8]) -> Provider {
    match lower_bytes(trim_space(prefix)).as_str() {
        "claude" | "anthropic" | "cais" | "claude-cais" | "claude_cais" | "ccmax" | "claude-code-max"
        | "claude_code_max" => Provider::Claude,
        "gemini" | "google" => Provider::Gemini,
        "openai" | "gpt" | "codex" => Provider::Gpt,
        "swe" | "sealed" => Provider::Swe,
        _ => Provider::Unknown,
    }
}

/// `SignaturePayloadWithoutProviderPrefix`: the value to replay upstream.
pub fn payload_without_provider_prefix(raw: &[u8]) -> &[u8] {
    match split_provider_prefix(raw) {
        Some((_, rest)) => rest,
        None => trim_space(raw),
    }
}

/// `CompatibleSignatureForProvider`.
pub fn compatible_signature_for_provider(target: Provider, raw: impl AsRef<[u8]>) -> Option<String> {
    compatible_signature_for_provider_block(target, raw, BlockKind::Unknown)
}

/// `CompatibleSignatureForProviderBlock`.
pub fn compatible_signature_for_provider_block(
    target: Provider,
    raw: impl AsRef<[u8]>,
    block_kind: BlockKind,
) -> Option<String> {
    match decide_compatibility(target, raw.as_ref(), block_kind) {
        Decision::Preserve(signature) => Some(signature),
        _ => None,
    }
}

/// `CompatibleAntigravityClaudeThinkingSignature`: the double-layer `R` form, or a `Q`
/// envelope unchanged, only for signatures strictly identifiable as Claude.
pub fn compatible_antigravity_claude_thinking_signature(raw: impl AsRef<[u8]>) -> Option<String> {
    let raw = raw.as_ref();
    if detect_provider(raw) != Provider::Claude {
        return None;
    }
    normalize_claude_thinking_signature(payload_without_provider_prefix(raw), ClaudeValidation::STRICT).ok()
}

pub(crate) fn normalize_target(provider: Provider) -> Provider {
    if provider == Provider::GeminiBypass {
        Provider::Gemini
    } else {
        provider
    }
}

fn provider_matches_target(target: Provider, detected: Provider) -> bool {
    match target {
        Provider::Gemini => matches!(detected, Provider::Gemini | Provider::GeminiBypass),
        Provider::Claude | Provider::Gpt | Provider::Swe | Provider::Kimi => detected == target,
        _ => false,
    }
}

/// Valid signatures are base64 (plus Go's skipped CR/LF), so they are always ASCII.
pub(crate) fn ascii(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn normalize_compatible_signature(target: Provider, raw: &[u8]) -> String {
    let payload = payload_without_provider_prefix(raw);
    let ok = |valid: bool| if valid { ascii(payload) } else { String::new() };
    match normalize_target(target) {
        Provider::Claude => {
            if is_valid_claude_cais_signature(payload) {
                return ascii(payload);
            }
            normalize_claude_provider_native_thinking_signature(payload, ClaudeValidation::default())
                .unwrap_or_default()
        }
        Provider::Gemini => ok(is_gemini_bypass(payload) || is_recognized_gemini_signature(payload)),
        Provider::Gpt => ok(is_valid_gpt_reasoning_signature(payload)),
        Provider::Swe => ok(payload.starts_with(b"sealed.v1.")),
        Provider::Kimi => ok(is_valid_kimi_thinking_signature(payload)),
        _ => String::new(),
    }
}

pub(crate) fn is_recognized_gemini_signature(raw: &[u8]) -> bool {
    validate_gemini_signature(raw).is_ok()
}

/// `IsRecognizedReasoningSignature`: structurally valid for any known provider.
pub fn is_recognized_reasoning_signature(raw: impl AsRef<[u8]>) -> bool {
    let sig = trim_space(raw.as_ref());
    if sig.is_empty() {
        return false;
    }
    detect_provider(sig) != Provider::Unknown || is_valid_grok_encrypted_content(sig)
}

#[cfg(test)]
mod tests;
