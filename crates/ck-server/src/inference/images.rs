use std::{borrow::Cow, sync::Arc};

use axum::extract::{Extension, Path, Request, State};
use axum::http::{HeaderMap, header};
use axum::response::Response;
use ck_provider::exec::Caller;
use ck_provider::gostr::GoStr;
use ck_provider::json::{self as gj};
use ck_provider::mime::{MediaType, parse_media_type};
use ck_provider::multipart;
use ck_provider::registry::{self, dynamic::Registry};
use ck_provider::{codex_images, xai_media};
use ck_translate::images::{Delivery, Mode};

use crate::flow::{self, Protocol};
use crate::http::{body_limit::Limit, respond};
use crate::runtime::state::Runtime;

/// Poll a deferred image job through the same admission, send and delivery as Images POST.
pub(crate) async fn retrieve(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    Path(job): Path<String>,
    headers: HeaderMap,
    limit: Limit,
    req: Request,
) -> Response {
    flow::handle(Protocol::ImagePoll, Some(job), rt, caller, headers, limit, req).await
}

pub(crate) fn disabled(config: &ck_config::Config) -> bool {
    ck_provider::payload::Rules::of(config).image_generation == ck_provider::payload::ImageGeneration::All
}

pub(crate) const DEFAULT_TOOL_MODEL: &str = "gpt-image-2";

pub(crate) fn model_parts(model: &str) -> (&str, &str) {
    let model = model.trim();
    match model.rfind('/') {
        Some(i) if i < model.len() - 1 => (model[..i].trim(), model[i + 1..].trim()),
        _ => ("", model),
    }
}

pub(crate) fn is_codex_tool_model(model: &str) -> bool {
    codex_images::is_model(&model_parts(model).1.go_lower())
}

fn xai_model(model: &str) -> Option<&'static str> {
    let (prefix, base) = model_parts(model);
    if !matches!(prefix.go_lower().as_str(), "" | "xai" | "x-ai" | "grok") {
        return None;
    }
    let base = base.go_lower();
    xai_media::IMAGE_MODELS.into_iter().find(|id| *id == base)
}

fn bad_request(message: &str) -> Box<Response> {
    Box::new(respond::error_detail(400, message, "invalid_request_error"))
}

/// The routed model, whether the answer streams and how it delivers its images.
type ImageRequest = (String, bool, Delivery);

/// The body as the images codec reads it, and its request.
pub(crate) fn json_request(
    mode: Mode,
    body: &[u8],
    registry: &Registry,
) -> Result<(Vec<u8>, ImageRequest), Box<Response>> {
    if !gj::std_valid(body) {
        return Err(bad_request("Invalid request: body must be valid JSON"));
    }
    let model = model(&gj::get(body, "model").str(), registry)?;
    let raw_prompt = gj::get(body, "prompt");
    let prompt = raw_prompt.str();
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return Err(bad_request("Invalid request: prompt is required"));
    }
    let mut out = body.to_vec();
    gj::set_str(&mut out, "prompt", prompt);
    let stream = gj::get(body, "stream").bool();
    let delivery = response_format(&gj::get(body, "response_format").str());
    let out = if mode == Mode::Edit { references(out)? } else { out };
    Ok((out, (model, stream, delivery)))
}

fn model(model: &str, registry: &Registry) -> Result<String, Box<Response>> {
    let model = match model.trim() {
        "" => DEFAULT_TOOL_MODEL,
        name => name,
    };
    let discovered = registry.discovered_alias(model);
    let target = discovered.unwrap_or(model);
    let xai = xai_model(target);
    if xai.is_none()
        && !is_codex_tool_model(target)
        && !registry.info(target, None).map_or_else(
            || {
                registry::pinned()
                    .lookup(target)
                    .is_some_and(|info| info.kind == "openai-image")
            },
            |info| {
                info.kind == "openai-image"
                    || is_codex_tool_model(&info.metadata_model_id)
                    || xai_model(&info.metadata_model_id).is_some()
            },
        )
    {
        let codex = codex_images::MODELS.map(|(id, _)| id).join(", ");
        let xai = xai_media::IMAGE_MODELS.join(", ");
        return Err(bad_request(&format!(
            "Model {model} is not supported on /v1/images/generations or /v1/images/edits. Use {codex}, {xai}, or a configured openai-compatibility image model."
        )));
    }
    Ok(if discovered.is_some() {
        model
    } else {
        xai.unwrap_or(model)
    }
    .to_owned())
}

fn response_format(raw: &str) -> Delivery {
    if raw.trim().go_eq_fold("url") {
        Delivery::Url
    } else {
        Delivery::Base64
    }
}

/// JSON edits use content decoding; the baseline reads multipart bodies as sent.
pub(crate) fn edit_content_type(headers: &HeaderMap) -> Result<Option<Cow<'_, str>>, Box<Response>> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .map(|value| String::from_utf8_lossy(value.as_bytes()))
        .unwrap_or_default();
    let lowered = content_type.trim().go_lower();
    if lowered.starts_with("application/json") {
        Ok(None)
    } else if lowered.starts_with("multipart/form-data") || lowered.is_empty() {
        Ok(Some(content_type))
    } else {
        Err(bad_request(&format!(
            "Invalid request: unsupported Content-Type {}",
            ck_provider::gostr::quote(&lowered)
        )))
    }
}

/// Keep parts in wire order: image and image[] may alternate.
pub(crate) fn form_request(
    content_type: &str,
    body: &[u8],
    registry: &Registry,
) -> Result<(String, ImageRequest, Vec<multipart::Part>), Box<Response>> {
    let form = multipart_boundary(content_type)
        .and_then(|boundary| multipart::parts(body, &boundary))
        .map_err(|e| bad_request(&format!("Invalid request: {e}")))?;
    let value = |key: &str| {
        form.iter()
            .find(|p| p.name == key && p.filename.is_empty())
            .map(|p| String::from_utf8_lossy(&p.body))
            .unwrap_or_default()
    };
    let asked = value("model").into_owned();
    let model = model(&asked, registry)?;
    if value("prompt").trim().is_empty() {
        return Err(bad_request("Invalid request: prompt is required"));
    }
    if !form
        .iter()
        .any(|p| matches!(p.name.as_str(), "image" | "image[]") && !p.filename.is_empty())
    {
        return Err(bad_request("Invalid request: image is required"));
    }
    let stream = matches!(value("stream").go_lower().trim(), "1" | "true" | "yes" | "on");
    let delivery = response_format(&value("response_format"));
    Ok((asked, (model, stream, delivery), form))
}

/// An edit takes a few images upstream. A short reference is rewritten into an object several
/// times its size, so a list far past that is refused.
const MAX_IMAGE_REFERENCES: usize = 1000;

/// An edit's image references in the images codec's shape: Go's handler also takes a URL string
/// and a Chat-style `{"image_url":{"url":…}}`, which become `{"image_url":…}`. A reference naming
/// a file id stays as sent; `image` and `images` together are refused by the codec rather
/// than merged.
fn references(mut body: Vec<u8>) -> Result<Vec<u8>, Box<Response>> {
    let image = gj::get(&body, "image");
    if let Some(fixed) = reference(&image) {
        gj::set_raw(&mut body, "image", fixed);
    }
    let list = gj::get(&body, "images");
    if !list.is_array() {
        return Ok(body);
    }
    let mut count = 0;
    list.each(|_, _| {
        count += 1;
        count <= MAX_IMAGE_REFERENCES
    });
    if count > MAX_IMAGE_REFERENCES {
        return Err(bad_request(&format!(
            "Invalid request: at most {MAX_IMAGE_REFERENCES} image references are accepted"
        )));
    }
    // One pass over the list: the bytes between the rewritten references stay as sent.
    let (mut rewritten, mut kept) = (Vec::new(), 0);
    for item in list.array() {
        if let Some(fixed) = reference(&item) {
            let at = item.index - list.index;
            rewritten.extend_from_slice(&list.raw[kept..at]);
            rewritten.extend_from_slice(&fixed);
            kept = at + item.raw.len();
        }
    }
    // A reference's new form is never empty, so an empty buffer means the list stays as sent.
    if !rewritten.is_empty() {
        rewritten.extend_from_slice(&list.raw[kept..]);
        gj::set_raw(&mut body, "images", rewritten);
    }
    Ok(body)
}

/// `value` as `{"image_url":…}`, or `None` when it stays as sent.
fn reference(value: &gj::Res<'_>) -> Option<Vec<u8>> {
    let url = match value.kind {
        gj::Kind::String => value.str().into_owned(),
        gj::Kind::Json if value.get("image_url").kind == gj::Kind::Json => {
            value.get("image_url.url").str().into_owned()
        }
        _ => return None,
    };
    let mut out = br#"{"image_url":""}"#.to_vec();
    gj::set_str(&mut out, "image_url", url.trim());
    Some(out)
}

/// The boundary of a multipart form, or Go's error for a `Content-Type` that
/// `ParseMultipartForm` refuses before it reads the body (`multipartReader`, then the
/// empty-boundary check of the first `NextPart`). The value is kept as sent.
pub(crate) fn multipart_boundary(content_type: &str) -> Result<String, String> {
    const NOT_MULTIPART: &str = "request Content-Type isn't multipart/form-data";
    if content_type.is_empty() {
        return Err(NOT_MULTIPART.into());
    }
    let MediaType::Ok(media, mut params) = parse_media_type(content_type) else {
        return Err(NOT_MULTIPART.into());
    };
    if media != "multipart/form-data" {
        return Err(NOT_MULTIPART.into());
    }
    match params.remove("boundary") {
        None => Err("no multipart boundary param in Content-Type".into()),
        Some(boundary) if boundary.is_empty() => Err("multipart: boundary is empty".into()),
        Some(boundary) if boundary.len() > multipart::MAX_BOUNDARY => Err(format!(
            "multipart: boundary is longer than {} characters",
            multipart::MAX_BOUNDARY
        )),
        Some(boundary) => Ok(boundary),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_served_images_accept_registered_aliases() {
        let config = ck_config::Config::parse(
            "api-keys: {codex: [{base-url: 'https://api.openai.com/v1', keys: [{api-key: fixture}], models: [{name: gpt-image-2, alias: painter}, {name: gpt-5.4, alias: writer}]}]}",
        ).unwrap();
        let credentials: Vec<_> = ck_provider::credentials::from_config(&config)
            .into_iter()
            .map(Arc::new)
            .collect();
        let registry = Registry::build(&config, &credentials);
        assert!(registry.info("painter", None).is_some());
        let request = br#"{"model":"painter","prompt":"a cat"}"#;
        assert_eq!(json_request(Mode::Generate, request, &registry).unwrap().1.0, "painter");
        assert!(model("writer", &registry).is_err());
    }

    #[test]
    fn image_references_are_rewritten_between_the_bytes_as_sent() {
        let body = br#"{"images":[ " a " , {"file_id":"f"},{"image_url":{"url":"u"}}, {"image_url":"s"} ],"n":1}"#;
        let want = br#"{"images":[ {"image_url":"a"} , {"file_id":"f"},{"image_url":"u"}, {"image_url":"s"} ],"n":1}"#;
        assert_eq!(references(body.to_vec()).unwrap(), want);
        let as_sent = br#"{"images":[ {"file_id":"f"} , {"image_url":"s"} ],"n":1}"#;
        assert_eq!(references(as_sent.to_vec()).unwrap(), as_sent);
    }

    #[test]
    fn a_list_past_the_reference_limit_is_refused() {
        let list = |count: usize| {
            let items = vec![r#""""#; count].join(",");
            format!(r#"{{"images":[{items}]}}"#).into_bytes()
        };
        let full = references(list(MAX_IMAGE_REFERENCES)).unwrap();
        assert_eq!(gj::get(&full, "images.999.image_url").kind, gj::Kind::String);
        for count in [MAX_IMAGE_REFERENCES + 1, 300_000] {
            assert_eq!(references(list(count)).err().map(|r| r.status().as_u16()), Some(400));
        }
    }

    #[test]
    fn a_boundary_past_the_rfc_limit_is_refused() {
        let content_type = |length: usize| format!("multipart/form-data; boundary={}", "b".repeat(length));
        assert_eq!(multipart_boundary(&content_type(70)), Ok("b".repeat(70)));
        assert_eq!(
            multipart_boundary(&content_type(71)),
            Err("multipart: boundary is longer than 70 characters".to_owned())
        );
    }
}
