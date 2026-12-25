//! Speech formats and size limit.

use super::*;

/// Go's `openai-speech` handler type, the speech request's source format.
pub(super) const SPEECH_SOURCE: &str = "openai-speech";

/// `xaiSpeechModelUnavailablePatterns`: the auth manager's model-support phrases.
const SPEECH_MODEL_UNAVAILABLE: [&str; 12] = [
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
    "not available for your plan",
    "not available for your account",
];

/// `xaiSpeechModelUnavailable`: the error body says the speech model itself is missing,
/// unsupported or unavailable, rather than a request value being wrong.
pub(super) fn speech_model_unavailable(body: &[u8]) -> bool {
    let names = |text: &str| {
        let lower = text.go_lower();
        SPEECH_MODEL_UNAVAILABLE.iter().any(|p| lower.contains(p))
    };
    if !gj::valid(body) {
        return names(&String::from_utf8_lossy(body));
    }
    [
        "code",
        "error.code",
        "type",
        "error.type",
        "error",
        "error.message",
        "message",
        "detail",
    ]
    .iter()
    .any(|path| names(&gj::get(body, path).str()))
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
                Some(call.rules(SPEECH_SOURCE, upload)),
                true,
            )
            .await?;
        let (content_type, length) = media_exec::entity(&upstream.headers);
        let format = speech_format(call.request.validated().view().document).map_err(xai_exec::encoding)?;
        let content_type = speech_type(content_type, &format);
        let ingress = audio::Ingress::new(
            streams.response,
            call.attempt.identity,
            Some(content_type),
            length,
            SPEECH_LIMIT,
        )
        .map_err(xai_exec::encoding)?;
        Ok((
            upstream.status,
            upstream.headers,
            upstream.body,
            MediaIngress::Speech(Box::new(ingress)),
        ))
    }
}
