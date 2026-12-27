//! Client request mapping for videos.

use axum::body::Bytes;
use axum::extract::FromRequest;
use axum::http::{HeaderMap, header};
use axum::response::Response;
use ck_provider::codec::video::{Action, Dialect};
use ck_provider::gostr::GoStr;
use ck_provider::json::{self as gj, Kind};
use ck_provider::mime::{MediaType, parse_media_type};

use super::images::{model_parts, multipart_boundary};
use crate::http::body_limit::Limit;
use crate::http::respond;
use crate::management::api::multipart::{self, Failed};

const OPENAI_VIDEOS_PATH: &str = "/openai/v1/videos";
const XAI_GENERATIONS_API: &str = "/v1/videos/generations";
const XAI_EDITS_API: &str = "/v1/videos/edits";
const XAI_EXTENSIONS_API: &str = "/v1/videos/extensions";
const SORA_MODEL: &str = "sora-2";
pub(crate) const XAI_MODEL: &str = "grok-imagine-video";
const XAI_15_MODEL: &str = "grok-imagine-video-1.5";
const XAI_15_LITE: &str = "grok-imagine-video-1.5-lite";
const XAI_15_PREVIEW: &str = "grok-imagine-video-1.5-preview";
const DEFAULT_SECONDS: &str = "4";
const DEFAULT_SIZE: &str = "720x1280";
const DEFAULT_RESOLUTION: &str = "720p";
const MAX_REFERENCES: usize = 7;

fn base(model: &str) -> String {
    model_parts(model).1.trim().go_lower()
}

/// `isXAIVideosModel`.
fn is_xai(model: &str) -> bool {
    let (prefix, b) = model_parts(model);
    let b = b.trim().go_lower();
    if ![XAI_MODEL, XAI_15_MODEL, XAI_15_LITE, XAI_15_PREVIEW].contains(&b.as_str()) {
        return false;
    }
    matches!(prefix.trim().go_lower().as_str(), "" | "xai" | "x-ai" | "grok")
}

/// `isSoraVideosModel`.
fn is_sora(model: &str) -> bool {
    let b = base(model);
    b == SORA_MODEL || b.starts_with("sora-2-")
}

/// `canonicalXAIVideosModel` (also `responseVideosModel`).
fn canonical(model: &str) -> &'static str {
    if is_sora(model) {
        return XAI_MODEL;
    }
    match base(model).as_str() {
        XAI_15_MODEL | XAI_15_PREVIEW => XAI_15_MODEL,
        XAI_15_LITE => XAI_15_LITE,
        _ => XAI_MODEL,
    }
}

/// `routingXAIVideosModel`: the preview alias keeps its own routing name.
pub(crate) fn routing(model: &str) -> &'static str {
    if is_sora(model) {
        return XAI_MODEL;
    }
    match base(model).as_str() {
        XAI_15_MODEL => XAI_15_MODEL,
        XAI_15_LITE => XAI_15_LITE,
        XAI_15_PREVIEW => XAI_15_PREVIEW,
        _ => XAI_MODEL,
    }
}

/// The OpenAI-shaped create request, as `xaiVideoCreateMetadata` remembers it.
struct CreateMeta {
    model: &'static str,
    routing: &'static str,
    prompt: String,
    seconds: String,
    size: String,
    created_at: i64,
}

impl CreateMeta {
    /// The members of the OpenAI video object xAI's answer lacks, kept for the client
    /// (`video::with_originals`); the job's own `progress` and `created_at` win when xAI reports
    /// them.
    fn echo(&self) -> Vec<u8> {
        let mut out = b"{}".to_vec();
        gj::set_str(&mut out, "model", self.model);
        gj::set_str(&mut out, "prompt", &self.prompt);
        gj::set_str(&mut out, "seconds", &self.seconds);
        gj::set_str(&mut out, "size", &self.size);
        gj::set_int(&mut out, "created_at", self.created_at);
        gj::set_raw(&mut out, "progress", "0");
        out
    }
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// `strconv.ParseInt(s, 10, 64)`.
fn parse_int(s: &str) -> Option<i64> {
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// `normalizeXAIVideosSeconds`: an integer clamped to 1..=15.
fn seconds(raw: &str) -> Result<i64, String> {
    let mut s = raw.trim();
    if s.is_empty() {
        s = DEFAULT_SECONDS;
    }
    let duration = parse_int(s).ok_or("seconds must be an integer")?;
    Ok(duration.clamp(1, 15))
}

/// `xaiVideosSizeOptions`.
fn size_options(raw: &str) -> Result<(String, &'static str), String> {
    let mut size = raw.trim();
    if size.is_empty() {
        size = DEFAULT_SIZE;
    }
    match size {
        "720x1280" | "1024x1792" => Ok((size.to_owned(), "9:16")),
        "1280x720" | "1792x1024" => Ok((size.to_owned(), "16:9")),
        _ => Err("size must be one of 720x1280, 1280x720, 1024x1792, or 1792x1024".into()),
    }
}

/// `xaiVideosAspectRatio`.
fn aspect_ratio(raw: &str) -> &'static str {
    match raw.trim().go_lower().as_str() {
        "1:1" | "square" => "1:1",
        "16:9" | "landscape" => "16:9",
        "9:16" | "portrait" => "9:16",
        "4:3" => "4:3",
        "3:4" => "3:4",
        "3:2" => "3:2",
        "2:3" => "2:3",
        _ => "",
    }
}

/// `xaiVideosResolution`.
fn resolution(raw: &str) -> &'static str {
    match raw.trim().go_lower().as_str() {
        "480p" => "480p",
        "720p" => "720p",
        _ => "",
    }
}

/// `xaiVideosInputImageURL`.
fn input_image(body: &[u8]) -> Result<String, String> {
    let reference = gj::get(body, "input_reference");
    if reference.exists() {
        let url = reference.get("image_url").str().trim().to_owned();
        let file = reference.get("file_id").str().trim().to_owned();
        if !url.is_empty() && !file.is_empty() {
            return Err("input_reference must provide exactly one of image_url or file_id".into());
        }
        if !file.is_empty() {
            return Err(
                "input_reference.file_id is not supported for xAI video generation; use input_reference.image_url"
                    .into(),
            );
        }
        if !url.is_empty() {
            return Ok(url);
        }
    }
    let image = gj::get(body, "image");
    if image.exists() {
        if image.kind == Kind::String {
            return Ok(image.str().trim().to_owned());
        }
        for path in ["url", "image_url.url"] {
            let value = image.get(path).str().trim().to_owned();
            if !value.is_empty() {
                return Ok(value);
            }
        }
    }
    Ok(text(body, "image_url").trim().to_owned())
}

/// `collectXAIVideoReferenceImages`.
fn reference_images(body: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |value: &str| {
        let value = value.trim();
        if !value.is_empty() {
            out.push(value.to_owned());
        }
    };
    for path in ["reference_images", "reference_image_urls"] {
        let list = gj::get(body, path);
        if !list.is_array() {
            continue;
        }
        for item in list.array() {
            if item.kind == Kind::String {
                push(&item.str());
                continue;
            }
            let url = item.get("url").str().into_owned();
            if !url.is_empty() {
                push(&url);
                continue;
            }
            let url = item.get("image_url.url").str().into_owned();
            if !url.is_empty() {
                push(&url);
            }
        }
    }
    out
}

/// `buildXAIVideosCreateRequest`.
fn create_request(body: &[u8], model: &str) -> Result<(Vec<u8>, CreateMeta), String> {
    let prompt = text(body, "prompt").trim().to_owned();
    if prompt.is_empty() {
        return Err("prompt is required".into());
    }
    let duration = seconds(&text(body, "seconds"))?;
    let (size, mut ratio) = size_options(&text(body, "size"))?;
    let mut res = DEFAULT_RESOLUTION;
    let value = aspect_ratio(&text(body, "aspect_ratio"));
    if !value.is_empty() {
        ratio = value;
    }
    let value = resolution(&text(body, "resolution"));
    if !value.is_empty() {
        res = value;
    }
    let image = input_image(body)?;
    let references = reference_images(body);
    if references.len() > MAX_REFERENCES {
        return Err(format!(
            "reference_images supports at most {MAX_REFERENCES} images on xAI"
        ));
    }
    if !image.is_empty() && !references.is_empty() {
        return Err("image and reference_images cannot be combined on xAI".into());
    }
    let mut req = b"{}".to_vec();
    gj::set_str(&mut req, "model", canonical(model));
    gj::set_str(&mut req, "prompt", &prompt);
    gj::set_raw(&mut req, "duration", duration.to_string());
    gj::set_str(&mut req, "aspect_ratio", ratio);
    gj::set_str(&mut req, "resolution", res);
    if !image.is_empty() {
        gj::set_str(&mut req, "image.url", &image);
    }
    for reference in &references {
        gj::set_str(&mut req, "reference_images.-1.url", reference);
    }
    let meta = CreateMeta {
        model: canonical(model),
        routing: routing(model),
        prompt,
        seconds: duration.to_string(),
        size,
        created_at: now_unix(),
    };
    Ok((req, meta))
}

/// gin `c.ContentType()`: the media type before any space or `;`, trimmed and lowered by
/// the handler.
fn content_type(headers: &HeaderMap) -> String {
    let raw = headers
        .get(header::CONTENT_TYPE)
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
        .unwrap_or_default();
    let end = raw.find([' ', ';']).unwrap_or(raw.len());
    raw[..end].trim().go_lower()
}

/// `videosCreateRequestFromForm` over gin's `c.PostForm`: the multipart values or the
/// urlencoded body. A form that fails to parse is Go's `ParseMultipartForm` or
/// `ParseForm` error, which also covers the URL query. `limit` is the request's body
/// limit; without one, Go reads at most 10 MB of a urlencoded body.
fn create_request_from_form(
    headers: &HeaderMap,
    query: Option<&str>,
    body: &[u8],
    limit: Option<u64>,
) -> Result<Vec<u8>, String> {
    let raw_type = headers
        .get(header::CONTENT_TYPE)
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
        .unwrap_or_default();
    let query_error = crate::net::access::query_error(query.unwrap_or_default().as_bytes());
    let form = if content_type(headers) == "multipart/form-data" {
        let form = ck_provider::multipart::read_form(body, &multipart_boundary(&raw_type)?)?;
        if let Some(e) = query_error {
            return Err(e);
        }
        Some(form)
    } else {
        // Go `parsePostForm`: [`create`] answers an unusable media type before reading
        // the body; a bad parameter still reads it, so the size error wins over it.
        let error = match parse_media_type(&raw_type) {
            MediaType::Invalid(reason) => return Err(reason.into()),
            MediaType::BadParams(_) => Some("mime: invalid media parameter".to_owned()),
            MediaType::Ok(..) => None,
        };
        const MAX_FORM: usize = 10 << 20;
        // ponytail: Go also caps a limited body at 10 MB when request logging has
        // replaced it before the handler; matching that needs the capture state here.
        if limit.is_none() && body.len() > MAX_FORM {
            return Err("http: POST too large".into());
        }
        if let Some(e) = error.or_else(|| crate::net::access::query_error(body)).or(query_error) {
            return Err(e);
        }
        None
    };
    let encoded = String::from_utf8_lossy(body).into_owned();
    let post_form = |key: &str| -> String {
        match &form {
            Some(form) => form.value(key),
            None => crate::net::access::query_get(&encoded, key)
                .map(|v| String::from_utf8_lossy(&v).into_owned())
                .unwrap_or_default(),
        }
    };
    let first = |keys: &[&str]| {
        keys.iter()
            .map(|k| post_form(k))
            .find(|v| !v.trim().is_empty())
            .unwrap_or_default()
    };
    let mut out = b"{}".to_vec();
    for field in ["model", "prompt", "seconds", "size", "aspect_ratio", "resolution"] {
        let value = post_form(field).trim().to_owned();
        if !value.is_empty() {
            gj::set_str(&mut out, field, value);
        }
    }
    let value = first(&["input_reference[image_url]", "input_reference.image_url", "image_url"]);
    if !value.trim().is_empty() {
        gj::set_str(&mut out, "input_reference.image_url", value.trim());
    }
    let value = first(&["input_reference[file_id]", "input_reference.file_id", "file_id"]);
    if !value.trim().is_empty() {
        gj::set_str(&mut out, "input_reference.file_id", value.trim());
    }
    // One past the limit is enough for `create_request` to refuse the list.
    let references: Vec<Vec<u8>> = post_form("reference_image_urls")
        .split(',')
        .map(str::trim)
        .filter(|reference| !reference.is_empty())
        .take(MAX_REFERENCES + 1)
        .map(|reference| gj::stringify(reference.as_bytes()))
        .collect();
    gj::set_items(&mut out, "reference_image_urls", &references);
    Ok(out)
}

/// `buildVideosFailedAPIResponse`.
fn failed_response(model: &str, code: &str, message: &str) -> Vec<u8> {
    let model = if model.trim().is_empty() {
        XAI_MODEL
    } else {
        model.trim()
    };
    let mut out = br#"{"object":"video","status":"failed","progress":0}"#.to_vec();
    gj::set_str(&mut out, "id", format!("video_{}", uuid::Uuid::new_v4().simple()));
    gj::set_str(&mut out, "model", model);
    gj::set_str(&mut out, "error.code", code.trim());
    gj::set_str(&mut out, "error.message", message.trim());
    out
}

/// `writeVideosFailedError` (`c.Data` with `application/json`).
pub(crate) fn failed(status: u16, model: &str, message: &str) -> Response {
    respond::json(
        status,
        "application/json",
        failed_response(model, "invalid_request_error", message),
    )
}

fn text(body: &[u8], key: &str) -> String {
    gj::get(body, key).str().into_owned()
}

pub(crate) struct OpenAiUpload {
    pub body: Vec<u8>,
    pub model: &'static str,
    pub echo: Vec<u8>,
}

pub(crate) fn openai_create(body: &[u8]) -> Result<OpenAiUpload, Box<Response>> {
    if !gj::std_valid(body) {
        return Err(Box::new(failed(
            400,
            XAI_MODEL,
            "Invalid request: body must be valid JSON",
        )));
    }
    let name = text(body, "model");
    let model = match name.trim() {
        "" => XAI_MODEL,
        model => model,
    };
    if !is_xai(model) && !is_sora(model) {
        return Err(Box::new(failed(
            400,
            model,
            &format!("Model {model} is not supported on {OPENAI_VIDEOS_PATH}. Use {SORA_MODEL}."),
        )));
    }
    match create_request(body, model) {
        Ok((body, meta)) => Ok(OpenAiUpload {
            body,
            model: meta.routing,
            echo: meta.echo(),
        }),
        Err(error) => Err(Box::new(failed(
            400,
            canonical(model),
            &format!("Invalid request: {error}"),
        ))),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    OpenAiCreate,
    OpenAiPoll,
    Content,
    NativeCreate,
    NativeGeneration,
    NativeEdit,
    NativeExtend,
    NativePoll,
}

impl Route {
    pub(crate) fn path(self) -> &'static str {
        match self {
            Self::OpenAiCreate => OPENAI_VIDEOS_PATH,
            Self::OpenAiPoll => "/openai/v1/videos/{video_id}",
            Self::Content => "/openai/v1/videos/{video_id}/content",
            Self::NativeCreate => "/v1/videos",
            Self::NativeGeneration => XAI_GENERATIONS_API,
            Self::NativeEdit => XAI_EDITS_API,
            Self::NativeExtend => XAI_EXTENSIONS_API,
            Self::NativePoll => "/v1/videos/{request_id}",
        }
    }

    pub(crate) fn action(self) -> Action {
        match self {
            Self::OpenAiCreate | Self::NativeCreate | Self::NativeGeneration => Action::Create,
            Self::OpenAiPoll | Self::NativePoll => Action::Retrieve,
            Self::Content => Action::Content,
            Self::NativeEdit => Action::Edit,
            Self::NativeExtend => Action::Extend,
        }
    }

    pub(crate) fn dialect(self) -> Dialect {
        match self {
            Self::OpenAiCreate | Self::OpenAiPoll | Self::Content => Dialect::OpenAi,
            _ => Dialect::Xai,
        }
    }
}

/// Read form uploads as sent, including Go's media-type refusal before reading and the
/// validation of the form URL query. Other requests use the ordinary content decoder.
pub(crate) async fn read_openai_create(
    req: axum::extract::Request,
    headers: &HeaderMap,
    limit: Limit,
) -> Result<Bytes, (u16, String)> {
    let kind = content_type(headers);
    let raw_type = headers
        .get(header::CONTENT_TYPE)
        .map(|v| String::from_utf8_lossy(v.as_bytes()))
        .unwrap_or_default();
    let query = req.uri().query().map(str::to_owned);
    match kind.as_str() {
        "application/x-www-form-urlencoded" => {
            if let MediaType::Invalid(reason) = parse_media_type(&raw_type) {
                return Err((400, reason.to_owned()));
            }
        }
        "multipart/form-data" => {
            multipart_boundary(&raw_type).map_err(|e| (400, e))?;
        }
        _ => {}
    }
    let Ok(read) = crate::http::body_limit::Read::from_request(req, &()).await;
    let body = if kind == "multipart/form-data" {
        multipart::body(read, &raw_type)
    } else {
        read.body.map_err(Failed::Read)
    }
    .map_err(|error| match error {
        Failed::Read(rejection) => crate::inference::claude::read_error(&rejection),
        Failed::Form(status, reason) => (status, reason),
    })?;
    match kind.as_str() {
        "multipart/form-data" | "application/x-www-form-urlencoded" => {
            create_request_from_form(headers, query.as_deref(), &body, limit.0)
                .map(Bytes::from)
                .map_err(|error| (400, error))
        }
        _ => crate::inference::openai::decode_body(headers, body, limit.0),
    }
}

pub(crate) fn native_create(body: &[u8]) -> Result<(Vec<u8>, &'static str), String> {
    if !gj::std_valid(body) {
        return Err("Invalid request: body must be valid JSON".into());
    }
    let name = text(body, "model");
    let model = match name.trim() {
        "" => XAI_MODEL,
        model => model,
    };
    if !is_xai(model) {
        return Err(format!(
            "Model {model} is not supported on {XAI_GENERATIONS_API}, {XAI_EDITS_API}, or {XAI_EXTENSIONS_API}. Use {XAI_MODEL}."
        ));
    }
    let mut raw = body.to_vec();
    gj::set_str(&mut raw, "model", canonical(model));
    Ok((raw, routing(model)))
}

pub(crate) fn check_content_variant(query: &str) -> Result<(), String> {
    let variant = crate::net::access::query_get(query, "variant")
        .map(|v| String::from_utf8_lossy(&v).trim().to_owned())
        .unwrap_or_default();
    if variant.is_empty() || variant == "video" {
        Ok(())
    } else {
        Err(format!(
            "Invalid request: variant {} is not available for xAI video downloads",
            ck_provider::gostr::quote(&variant)
        ))
    }
}

pub(crate) fn poll_echo() -> Vec<u8> {
    let mut echo = b"{}".to_vec();
    gj::set_str(&mut echo, "model", canonical(SORA_MODEL));
    echo
}

#[cfg(test)]
#[path = "videos_tests.rs"]
mod tests;
