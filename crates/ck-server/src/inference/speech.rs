//! Normalizes OpenAI speech aliases and native xAI speech options at the client boundary.

use ck_provider::gostr::{GoStr, trim_space};
use ck_provider::json::{self as gj, Kind};
use ck_provider::registry::dynamic::Registry;

use crate::http::gojson::trim;

pub(crate) const DEFAULT_MODEL: &str = "grok-tts";
const VOICE_MODEL: &str = "grok-voice-tts-1.0";
const DEFAULT_VOICE: &str = "eve";
const MAX_RUNES: usize = 60_000;
const MAX_BODY: usize = 1 << 20;
// Normalization can expand one invalid byte to `\ufffd` plus defaults.
pub(crate) const DECODED_LIMIT: u64 = 8 * MAX_BODY as u64;
const DEFAULT_SAMPLE_RATE: i64 = 24_000;

/// `openAISpeechVoices`: OpenAI voice names on Grok voices. Other names pass through, so
/// Grok voice IDs keep working.
const VOICES: [(&str, &str); 11] = [
    ("alloy", "ara"),
    ("ash", "orion"),
    ("ballad", "luna"),
    ("coral", "celeste"),
    ("echo", "rex"),
    ("fable", "sal"),
    ("onyx", "leo"),
    ("nova", "eve"),
    ("sage", "iris"),
    ("shimmer", "aurora"),
    ("verse", "lumen"),
];

/// The baseline validation order is body size, model alias, then speech options.
pub(crate) fn request(body: &[u8], registry: &Registry) -> Result<(String, Vec<u8>), String> {
    if body.len() > MAX_BODY {
        return Err("request body is larger than 1MB".into());
    }
    let requested = gj::get(body, "model").str();
    let requested = trim(&requested);
    let discovered = registry.discovered_alias(requested);
    let model = routing_model(discovered.unwrap_or(requested))
        .ok_or_else(|| format!("Model {requested} is not supported on /v1/audio/speech. Use {DEFAULT_MODEL}."))?;
    Ok((
        if discovered.is_some() { requested } else { model }.to_owned(),
        normalize(body, model)?,
    ))
}

/// `speechRoutingModel`: the OpenAI TTS models and Grok TTS route to `grok-tts`; the
/// voice model routes to itself; anything else is refused.
fn routing_model(model: &str) -> Option<&'static str> {
    match model_base(model).as_str() {
        "" | "tts-1" | "tts-1-hd" | "gpt-4o-mini-tts" | DEFAULT_MODEL => Some(DEFAULT_MODEL),
        VOICE_MODEL => Some(VOICE_MODEL),
        _ => None,
    }
}

/// `speechModelBase`: no provider prefix, no `(...)` suffix, lower case.
pub(super) fn model_base(model: &str) -> String {
    let mut model = trim(model);
    let lower = model.go_lower();
    if let Some(prefix) = ["xai/", "x-ai/", "grok/"].into_iter().find(|p| lower.starts_with(p)) {
        model = trim(model.get(prefix.len()..).unwrap_or(model));
    }
    if let Some(open) = model.rfind('(')
        && open > 0
        && model.ends_with(')')
    {
        model = trim(&model[..open]);
    }
    trim(model).go_lower()
}

/// `buildXAISpeechPayload`, as the OpenAI speech request the speech codec decodes: Go's
/// checks and defaults (`input` else `text`, at most 60,000 runes; `voice` else `voice_id`,
/// mapped; `language` else `auto`; a positive `speed`; the output format). Strings stay Go
/// byte strings: an invalid UTF-8 byte counts as one rune and marshals as one `\ufffd`. MP3
/// sends no `output_format`.
fn normalize(raw: &[u8], model: &str) -> Result<Vec<u8>, String> {
    if !gj::valid(raw) {
        return Err("body must be valid JSON".into());
    }
    let string = |path: &str| gj::get(raw, path).bytes().into_owned();
    let mut input = trim_space(&string("input")).to_vec();
    if input.is_empty() {
        input = trim_space(&string("text")).to_vec();
    }
    if input.is_empty() {
        return Err("input is required".into());
    }
    let runes: usize = input
        .utf8_chunks()
        .map(|c| c.valid().chars().count() + c.invalid().len())
        .sum();
    if runes > MAX_RUNES {
        return Err("input is longer than 60000 characters".into());
    }
    let mut voice = trim_space(&string("voice")).to_vec();
    if voice.is_empty() {
        voice = string("voice_id");
    }
    let mut language = trim_space(&string("language")).to_vec();
    if language.is_empty() {
        language = b"auto".to_vec();
    }
    let output = output_format(raw)?;
    let speed = gj::get(raw, "speed");
    let speed = if speed.kind == Kind::Number && speed.float() > 0.0 {
        let value = speed.float();
        // json.Marshal refuses an infinite float64 (a number too large to parse).
        Some(gj::json_float(value).ok_or_else(|| format!("json: unsupported value: {}", gj::fmt_float(value)))?)
    } else {
        None
    };
    let mut body = br#"{"model":"#.to_vec();
    body.extend(gj::quote(model.as_bytes()));
    body.extend(br#","input":"#);
    body.extend(gj::quote(&input));
    body.extend(br#","voice":"#);
    body.extend(gj::quote(map_voice(&voice).as_bytes()));
    body.extend(br#","language":"#);
    body.extend(gj::quote(&language));
    if let Some(speed) = &speed {
        body.extend(format!(r#","speed":{speed}"#).bytes());
    }
    if let Some((codec, rate)) = output {
        body.extend(format!(r#","output_format":{{"codec":"{codec}","sample_rate":{rate}}}"#).bytes());
    }
    body.push(b'}');
    Ok(body)
}

/// `mapXAISpeechVoice`: lower case (Go's `strings.ToLower` turns each invalid byte into
/// U+FFFD), OpenAI names mapped.
fn map_voice(voice: &[u8]) -> String {
    let voice: String = trim_space(voice)
        .utf8_chunks()
        .flat_map(|c| {
            c.valid()
                .chars()
                .chain(std::iter::repeat_n('\u{FFFD}', c.invalid().len()))
        })
        .collect::<String>()
        .go_lower();
    if voice.is_empty() {
        return DEFAULT_VOICE.into();
    }
    VOICES
        .iter()
        .find(|(openai, _)| *openai == voice)
        .map_or(voice.clone(), |(_, grok)| (*grok).to_owned())
}

/// `speechOutputFormat`: `response_format` (at 24 kHz), else a native `output_format`
/// object, else MP3. MP3 sends no `output_format`.
type Output = Option<(&'static str, i64)>;

fn output_format(raw: &[u8]) -> Result<Output, String> {
    let response_format = trim(&gj::get(raw, "response_format").str()).go_lower();
    if !response_format.is_empty() {
        return codec_format(&response_format, DEFAULT_SAMPLE_RATE);
    }
    let native = gj::get(raw, "output_format");
    if !native.exists() {
        return Ok(None);
    }
    if !native.is_object() {
        return Err("output_format must be an object".into());
    }
    let codec = trim(&native.get("codec").str()).go_lower();
    let mut rate = DEFAULT_SAMPLE_RATE;
    let given = native.get("sample_rate");
    if given.exists() && given.kind == Kind::Number && given.float() > 0.0 {
        // Go's `int(float64)`: truncation, and MinInt64 past the range on amd64.
        let value = given.float();
        rate = if value < i64::MAX as f64 {
            value as i64
        } else {
            i64::MIN
        };
    }
    codec_format(&codec, rate)
}

/// `speechCodecFormat`.
fn codec_format(codec: &str, rate: i64) -> Result<Output, String> {
    let rate = if rate <= 0 { DEFAULT_SAMPLE_RATE } else { rate };
    match codec {
        "" | "mp3" => Ok(None),
        "wav" => Ok(Some(("wav", rate))),
        "pcm" => Ok(Some(("pcm", rate))),
        _ => Err("response_format must be mp3, wav, or pcm".into()),
    }
}
