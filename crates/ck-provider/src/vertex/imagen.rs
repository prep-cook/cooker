//! Imagen requests and responses.

use super::*;

/// `isImagenModel`.
pub(crate) fn is_imagen(model: &str) -> bool {
    model.go_lower().contains("imagen")
}

/// `convertToImagenRequest`: the prompt from `contents.0.parts.0.text`, the first
/// non-empty `messages[].content`, or `prompt`, plus the optional Imagen parameters.
pub(crate) fn imagen_request(body: &[u8]) -> Result<Vec<u8>, ExecError> {
    let mut prompt = String::new();
    let text = gj::get(body, "contents.0.parts.0.text");
    if text.exists() {
        prompt = go_string(&text);
    }
    if prompt.is_empty() {
        let contents = gj::get(body, "messages.#.content");
        if contents.exists()
            && contents.is_array()
            && let Some(first) = contents.array().iter().map(go_string).find(|m| !m.is_empty())
        {
            prompt = first;
        }
    }
    if prompt.is_empty() {
        let direct = gj::get(body, "prompt");
        if direct.exists() {
            prompt = go_string(&direct);
        }
    }
    if prompt.is_empty() {
        return Err(plain_error("imagen: no prompt found in request"));
    }
    let mut instance = BTreeMap::new();
    instance.insert("prompt".to_owned(), GoValue::String(prompt));
    let mut parameters = BTreeMap::new();
    parameters.insert("sampleCount".to_owned(), GoValue::Number("1".into()));
    let aspect = gj::get(body, "aspectRatio");
    if aspect.exists() {
        parameters.insert("aspectRatio".to_owned(), GoValue::String(go_string(&aspect)));
    }
    let count = gj::get(body, "sampleCount");
    if count.exists() {
        parameters.insert("sampleCount".to_owned(), GoValue::Number(count.int().to_string()));
    }
    let negative = gj::get(body, "negativePrompt");
    if negative.exists() {
        instance.insert("negativePrompt".to_owned(), GoValue::String(go_string(&negative)));
    }
    let mut request = BTreeMap::new();
    request.insert("instances".to_owned(), GoValue::Array(vec![GoValue::Object(instance)]));
    request.insert("parameters".to_owned(), GoValue::Object(parameters));
    Ok(GoValue::Object(request).marshal())
}

/// `convertImagenToGeminiResponse`: predictions with image bytes become `inlineData`
/// parts of one Gemini candidate. `responseId` is `imagen-<UnixNano>` like Go's.
pub(crate) fn imagen_response(data: &[u8], model: &str) -> Vec<u8> {
    let predictions = gj::get(data, "predictions");
    if !predictions.exists() || !predictions.is_array() {
        return data.to_vec();
    }
    let string = |s: &str| GoValue::String(s.to_owned());
    let mut parts = Vec::new();
    for prediction in predictions.array() {
        let image = go_string(&prediction.get("bytesBase64Encoded"));
        let mut mime = go_string(&prediction.get("mimeType"));
        if mime.is_empty() {
            mime = "image/png".into();
        }
        if image.is_empty() {
            continue;
        }
        let inline = BTreeMap::from([
            ("mimeType".to_owned(), string(&mime)),
            ("data".to_owned(), string(&image)),
        ]);
        parts.push(GoValue::Object(BTreeMap::from([(
            "inlineData".to_owned(),
            GoValue::Object(inline),
        )])));
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let zero = || GoValue::Number("0".into());
    let content = BTreeMap::from([
        ("parts".to_owned(), GoValue::Array(parts)),
        ("role".to_owned(), string("model")),
    ]);
    let candidate = BTreeMap::from([
        ("content".to_owned(), GoValue::Object(content)),
        ("finishReason".to_owned(), string("STOP")),
    ]);
    let usage = BTreeMap::from([
        ("promptTokenCount".to_owned(), zero()),
        ("candidatesTokenCount".to_owned(), zero()),
        ("totalTokenCount".to_owned(), zero()),
    ]);
    GoValue::Object(BTreeMap::from([
        (
            "candidates".to_owned(),
            GoValue::Array(vec![GoValue::Object(candidate)]),
        ),
        ("responseId".to_owned(), GoValue::String(format!("imagen-{nanos}"))),
        ("modelVersion".to_owned(), string(model)),
        ("usageMetadata".to_owned(), GoValue::Object(usage)),
    ]))
    .marshal()
}
