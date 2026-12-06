// Source: moved from crates/ck-provider/src/xlate/gemini_chat_request.rs (prep-cook/cooker 546ca49d crates/ck-translate/src/gemini_chat_request.rs)
//! The items of `gemini_chat_request` the Antigravity pairs reach (owner ruling 68-70: Antigravity keeps
//! its pair conversions as adapter internals; the other pair files go in step 2b).

use crate::json::{self as gj, Res};

pub(crate) fn text_part(text: &[u8]) -> Vec<u8> {
    let mut part = br#"{"text":""}"#.to_vec();
    gj::set_str(&mut part, "text", text);
    part
}

pub(crate) fn content_node(role: impl AsRef<[u8]>, parts: &[Vec<u8>]) -> Vec<u8> {
    let mut content = br#"{"role":"","parts":[]}"#.to_vec();
    gj::set_str(&mut content, "role", role.as_ref());
    gj::set_raw(&mut content, "parts", gj::join(parts));
    content
}

pub(crate) fn audio_mime(format: &[u8]) -> Vec<u8> {
    match format {
        b"" | b"wav" => b"audio/wav".to_vec(),
        b"mp3" => b"audio/mpeg".to_vec(),
        b"ogg" => b"audio/ogg".to_vec(),
        b"flac" => b"audio/flac".to_vec(),
        b"aac" => b"audio/aac".to_vec(),
        b"webm" => b"audio/webm".to_vec(),
        b"pcm16" => b"audio/pcm".to_vec(),
        b"g711_ulaw" | b"g711_alaw" => b"audio/basic".to_vec(),
        other => [&b"audio/"[..], other].concat(),
    }
}

/// The function object with `parameters` renamed to `parametersJsonSchema`, or an empty
/// object schema added. `None` where Go's sjson edits fail and the tool is skipped.
pub(crate) fn function_declaration(f: &Res<'_>) -> Option<Vec<u8>> {
    let raw = f.raw.to_vec();
    if f.get("parameters").exists() {
        // util.RenameKey, falling back to an empty object schema when it fails.
        let value = gj::get(&raw, "parameters");
        if let Ok(renamed) = gj::try_set_raw(&raw, "parametersJsonSchema", &value.raw)
            .and_then(|next| gj::try_delete(&next, "parameters"))
        {
            return Some(renamed);
        }
    }
    let with_type = gj::try_set_str(&raw, "parametersJsonSchema.type", "object").ok()?;
    gj::try_set_raw(&with_type, "parametersJsonSchema.properties", b"{}").ok()
}
