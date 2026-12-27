//! Speech formats and size limit.

use super::*;
use crate::classify::model_not_found_identifier;

/// Go's `openai-speech` handler type, the speech request's source format.
pub(super) const SPEECH_SOURCE: &str = "openai-speech";

/// `xaiSpeechModelUnavailablePatterns` as whole messages, without `the` and the model's name.
const SPEECH_MODEL_MESSAGES: [&str; 13] = [
    "model_not_found",
    "model_not_supported",
    "model is not supported",
    "model is unsupported",
    "model not supported",
    "unsupported model",
    "model is not available",
    "model not available",
    "model is unavailable",
    "model unavailable",
    "model is not available for your plan",
    "model is not available for your account",
    "requested model is not supported",
];
/// The words of the longest of them, with `the` and the model's name.
const SPEECH_MODEL_WORDS: usize = 10;

/// `xaiSpeechModelUnavailable`: the error body says the speech model itself is missing,
/// unsupported or unavailable, rather than a request value being wrong. It says so in its code
/// or type, or as a whole message. A message that repeats the client's `voice` is about the
/// voice, so a voice named like the words above cools nothing.
pub(super) fn speech_model_unavailable(body: &[u8], model: &str, voice: &str) -> bool {
    let (model, voice) = (model.go_lower(), voice.go_lower());
    let voice = words(&voice);
    let names_model = |message: &str| {
        let message = message.go_lower();
        let said = words(&message);
        if said.len() > SPEECH_MODEL_WORDS || (!voice.is_empty() && said.windows(voice.len()).any(|w| w == voice)) {
            return false;
        }
        let rest: Vec<_> = said.into_iter().filter(|w| *w != "the" && *w != model).collect();
        SPEECH_MODEL_MESSAGES.contains(&rest.join(" ").as_str())
    };
    if !gj::valid(body) {
        return names_model(&String::from_utf8_lossy(body));
    }
    let states = |path: &&str| {
        let code = gj::get(body, path).str().trim().go_lower();
        code == "model_not_supported" || model_not_found_identifier(&code)
    };
    ["code", "error.code", "type", "error.type"].iter().any(states)
        || ["error", "error.message", "message", "detail"]
            .iter()
            .any(|path| names_model(&gj::get(body, path).str()))
}

/// The words of `text` without the punctuation around them.
fn words(text: &str) -> Vec<&str> {
    text.split_whitespace()
        .map(|word| word.trim_matches(|c: char| c.is_ascii_punctuation()))
        .filter(|word| !word.is_empty())
        .collect()
}

/// The voice the client asked for.
pub(super) fn speech_voice(doc: &Document) -> codec::Result<String> {
    let x = doc.required(doc.root(), "x_ck")?;
    let audio = doc.required(doc.required(x, "provider_parameters")?, "audio")?;
    media_exec::text(doc, doc.required(audio, "voice")?)
}

/// The audio format a speech request asks for: `output_format.codec`, else `response_format`,
/// lower case; empty for neither, which is MP3.
pub(super) fn speech_format(doc: &Document) -> codec::Result<String> {
    let x = doc.required(doc.root(), "x_ck")?;
    let audio = doc.required(doc.required(x, "provider_parameters")?, "audio")?;
    let format = match doc.member(audio, "output_format")? {
        Some(output) => doc.member(output, "codec")?,
        None => doc.member(audio, "response_format")?,
    };
    Ok(match format {
        Some(node) => media_exec::text(doc, node)?.trim().to_ascii_lowercase(),
        None => String::new(),
    })
}

/// The audio's media type (`speechResponseContentType`): the upstream's unless it names no
/// audio (`speechContentTypeNeedsDefault`), then the requested format's own.
pub(super) fn speech_type<'a>(upstream: Option<&'a str>, format: &str) -> &'a str {
    let media = upstream.unwrap_or_default().split(';').next().unwrap_or_default();
    match media.trim().to_ascii_lowercase().as_str() {
        "" | "application/json" | "application/octet-stream" | "text/plain" => match format {
            "wav" => "audio/wav",
            "pcm" => "audio/pcm",
            _ => "audio/mpeg",
        },
        _ => upstream.unwrap_or_default(),
    }
}

/// The limit of one speech body: the audio file itself.
pub(super) const SPEECH_LIMIT: u64 = 64 << 20;

impl XaiExecutor {
    /// Speech on the compact base URL, its audio passed through.
    pub(super) async fn speech(
        &self,
        call: &MediaCall<'_>,
        streams: Streams<'_>,
    ) -> Result<(u16, HeaderMap, crate::types::Body, MediaIngress), ExecError> {
        let upload = media_exec::speech_upload(
            call.request,
            xai_exec::DESTINATION,
            audio::Destination::Xai,
            streams.request,
        )?;
        let upstream = self
            .media_send(
                call,
                wreq::Method::POST,
                "/tts",
                Some(call.rules(SPEECH_SOURCE, upload)?),
                true,
            )
            .await?;
        let (content_type, length) = media_exec::entity(&upstream.headers);
        let format = speech_format(call.request.validated().view().document).map_err(crate::exec::encoding)?;
        let content_type = speech_type(content_type, &format);
        let ingress = audio::Ingress::new(
            streams.response,
            call.attempt.identity,
            Some(content_type),
            length,
            SPEECH_LIMIT,
        )
        .map_err(crate::exec::encoding)?;
        Ok((
            upstream.status,
            upstream.headers,
            upstream.body,
            MediaIngress::Speech(Box::new(ingress)),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::speech_model_unavailable;

    #[test]
    fn only_a_code_or_a_whole_message_makes_the_speech_model_unavailable() {
        // (body, voice, whether the model is unavailable)
        for (body, voice, want) in [
            (r#"{"code":"model_not_found","error":"x"}"#, "eve", true),
            (r#"{"error":{"type":"model_not_supported"}}"#, "eve", true),
            (r#"{"error":{"code":"model_not_found_error"}}"#, "eve", true),
            (r#"{"type":"unknown_model"}"#, "eve", true),
            (
                r#"{"error":"The model `grok-tts` is not available for your plan."}"#,
                "eve",
                true,
            ),
            (r#"{"error":{"message":"Unsupported model: grok-tts"}}"#, "una", true),
            ("model unavailable", "una", true),
            (
                r#"{"error":"Voice 'unsupported model' not found"}"#,
                "unsupported model",
                false,
            ),
            // An upstream that puts nothing but the voice around its own words.
            (r#"{"error":"'model' is not available"}"#, "Model", false),
            (r#"{"error":"model is not available"}"#, "model is", false),
            (r#"{"error":{"code":"voice_not_found: model_not_found"}}"#, "eve", false),
            (
                r#"{"error":{"message":"unknown field `model_not_found`"}}"#,
                "eve",
                false,
            ),
        ] {
            assert_eq!(
                speech_model_unavailable(body.as_bytes(), "grok-tts", voice),
                want,
                "{body}"
            );
        }
    }
}
