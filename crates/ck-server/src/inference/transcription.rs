use ck_provider::codec::audio::TranscriptionFormat;
use ck_provider::multipart::read_form;
use ck_provider::xai_media::TRANSCRIPTION_MODEL;
use ck_translate::audio::transcription::Upload;

pub(crate) fn request(content_type: &str, body: &[u8]) -> Result<Upload, String> {
    let boundary = super::images::multipart_boundary(content_type)?;
    let form = read_form(body, &boundary)?;
    let model = form.value("model");
    let model = model.trim();
    match super::speech::model_base(model).as_str() {
        "" => return Err("model is required".into()),
        TRANSCRIPTION_MODEL | "whisper-1" | "gpt-4o-transcribe" | "gpt-4o-mini-transcribe" => (),
        _ => {
            return Err(format!(
                "Model {model} is not supported on /v1/audio/transcriptions. Use {TRANSCRIPTION_MODEL}."
            ));
        }
    }
    let format = form.value("response_format");
    let format = match format.trim() {
        "" => TranscriptionFormat::Json,
        format => TranscriptionFormat::parse(format).ok_or("response_format must be json, text, or verbose_json")?,
    };
    match form.value("stream").trim() {
        "" | "false" => (),
        "true" => return Err("Streaming is not supported for transcriptions.".into()),
        _ => return Err("stream must be true or false".into()),
    }
    let mut words = true;
    if let Some((_, values)) = form.values.iter().find(|(key, _)| key == "timestamp_granularities[]") {
        words = false;
        for value in values {
            match value.as_slice() {
                b"word" => words = true,
                b"segment" => (),
                _ => return Err("timestamp_granularities[] must be word or segment".into()),
            }
        }
    }
    let language = form.value("language");
    let language = (!language.trim().is_empty()).then(|| language.trim().to_owned());
    let file = form
        .files
        .into_iter()
        .find(|(key, _)| key == "file")
        .and_then(|(_, files)| files.into_iter().next())
        .ok_or("file is required")?;
    let filename = file
        .filename
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
        .ok_or("file must have a filename")?;
    let content_type = file
        .header("Content-Type")
        .filter(|ty| !ty.is_empty())
        .unwrap_or(b"application/octet-stream");
    let content_type = std::str::from_utf8(content_type)
        .map_err(|_| "file Content-Type must be text")?
        .to_owned();
    Ok(Upload {
        model: model.to_owned(),
        language,
        format,
        word_timestamps: words,
        filename: filename.to_owned(),
        content_type,
        bytes: file.body,
    })
}
