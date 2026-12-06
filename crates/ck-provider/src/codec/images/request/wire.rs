// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/images/request.rs
//! Images request bodies for each upstream destination.

use ck_stream::{ScratchLease, Writer};

use super::super::request_multipart::form_body;
use super::{
    CONTROLS, Canonical, Control, Destination, KNOWN, Mode, PROTOCOL, RequestFailure, address, canonical, is_true,
    present,
};
use crate::{
    boundary,
    codec::{
        Error, Result,
        document::{Document, Value},
        encode::{self, Encoder},
        provenance,
    },
};

/// The image model of a Codex tool call when the request names none (`codexDefaultImageToolModel`).
const DEFAULT_TOOL_MODEL: &str = "gpt-image-2";

/// What [`encode`] refuses, without keeping any byte: a counting pass over the same body, so a
/// destination's capability can run it at the fence and refuse before any attempt sends. A
/// multipart form also needs every image as a data URL and every unknown member as text.
pub fn check(doc: &Document, destination: Destination<'_>) -> Result<()> {
    let c = canonical(doc)?;
    expressible(doc, &c, destination)?;
    encode::measure(|e| body(doc, &c, destination, e)).map(drop)
}

fn expressible(doc: &Document, c: &Canonical, destination: Destination<'_>) -> Result<()> {
    for (key, _) in CONTROLS {
        if present(doc, c.controls, key)?.is_some() && !destination.allows(key, c.mode) {
            return Err(Error::Unsupported);
        }
    }
    // The image tool makes one image per call.
    if present(doc, c.root, "n")?.is_some_and(|n| doc.unsigned(n).is_ok_and(|n| n > 1))
        && matches!(destination, Destination::Codex(_))
    {
        return Err(Error::Unsupported);
    }
    Ok(())
}

/// Writes one upstream body from a canonical image request. Every control the destination cannot
/// express is refused here, before bytes exist, rather than dropped (L16); members of another
/// protocol's source stay out of the body (§3.7).
pub fn encode(
    owner: &mut Writer,
    doc: &Document,
    destination: Destination<'_>,
) -> Result<ScratchLease, RequestFailure> {
    doc.check_owner(owner)?;
    let c = canonical(doc)?;
    expressible(doc, &c, destination)?;
    Ok(encode::scratch(owner, |e| body(doc, &c, destination, e))?)
}

fn body(doc: &Document, c: &Canonical, destination: Destination<'_>, e: &mut Encoder<'_, '_>) -> Result<()> {
    let owner_protocol = boundary::is(doc, c.x, "original_protocol", PROTOCOL)?;
    match destination {
        Destination::OpenAi => json_body(doc, c, owner_protocol, e),
        Destination::OpenAiForm(boundary) => form_body(doc, c, boundary, owner_protocol, e),
        Destination::Xai => xai_body(doc, c, e),
        Destination::Codex(main) => codex_body(doc, c, main, e),
    }
}

/// Writes `,"key":value` when `parent` has a non-null member `key`.
fn member(doc: &Document, parent: usize, key: &str, e: &mut Encoder<'_, '_>) -> Result<()> {
    if let Some(node) = present(doc, parent, key)? {
        e.bytes(b",")?;
        e.string(key)?;
        e.bytes(b":")?;
        doc.write(node, e)?;
    }
    Ok(())
}

fn head(doc: &Document, c: &Canonical, prompt_name: &str, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b"{")?;
    if let Some(model) = present(doc, c.root, "model")? {
        e.bytes(b"\"model\":")?;
        doc.write(model, e)?;
        e.bytes(b",")?;
    }
    e.string(prompt_name)?;
    e.bytes(b":")?;
    doc.write(doc.required(c.root, "text")?, e)?;
    member(doc, c.root, "n", e)
}

fn json_body(doc: &Document, c: &Canonical, same_protocol: bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    head(doc, c, "prompt", e)?;
    for (name, kind) in CONTROLS {
        let Some(node) = present(doc, c.controls, name)? else {
            continue;
        };
        e.bytes(b",")?;
        // OpenAI Images has one input list, `images`; xAI's single `image` is a list of one.
        e.string(if *name == "image" { "images" } else { name })?;
        e.bytes(b":")?;
        if *kind != Control::Refs {
            doc.write(node, e)?;
        } else if *name == "image" {
            e.bytes(b"[")?;
            openai_ref(doc, node, e)?;
            e.bytes(b"]")?;
        } else if *name == "images" {
            e.bytes(b"[")?;
            for (i, item) in doc.children(node)?.enumerate() {
                if i != 0 {
                    e.bytes(b",")?;
                }
                openai_ref(doc, item, e)?;
            }
            e.bytes(b"]")?;
        } else {
            openai_ref(doc, node, e)?;
        }
    }
    if same_protocol {
        originals(doc, c.x, e)?;
    }
    e.bytes(b"}")
}

/// A reference as OpenAI Images spells it: `image_url` or `file_id`; a JSON body carries no
/// `filename`, and a null member is the absent one.
fn openai_ref(doc: &Document, node: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b"{")?;
    let mut first = true;
    for child in doc.children(node)? {
        if matches!(doc.node(child)?.value, Value::Null) {
            continue;
        }
        let name = doc.node(child)?.name.ok_or(Error::Schema)?;
        if doc.name_is(name, "filename")? {
            continue;
        }
        if !first {
            e.bytes(b",")?;
        }
        first = false;
        if doc.name_is(name, "url")? {
            e.string("image_url")?;
        } else {
            doc.write_name(name, e)?;
        }
        e.bytes(b":")?;
        doc.write(child, e)?;
    }
    e.bytes(b"}")
}

/// Restores the members this codec does not map, for a destination of the source's own protocol.
fn originals(doc: &Document, x: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    let Some(original) = doc.member(x, "original")? else {
        return Ok(());
    };
    for entry in doc.children(original)? {
        if !boundary::is(doc, entry, "protocol", PROTOCOL)? {
            continue;
        }
        let name = provenance::leaf(doc.chars(doc.required(entry, "pointer")?)?)?;
        if KNOWN
            .iter()
            .try_fold(false, |found, key| Ok::<_, Error>(found || name.is(key)?))?
        {
            continue;
        }
        e.bytes(b",")?;
        provenance::write_segment(name, e)?;
        e.bytes(b":")?;
        doc.write(doc.required(entry, "value")?, e)?;
    }
    Ok(())
}

/// xAI names a reference's address `url` (and also accepts `image_url`), typed `image_url` as the
/// old path sent it.
fn xai_ref(doc: &Document, node: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    if let Some(url) = address(doc, node)? {
        e.bytes(b"{\"type\":\"image_url\",\"url\":")?;
        doc.write(url, e)?;
    } else {
        e.bytes(b"{\"file_id\":")?;
        doc.write(doc.required(node, "file_id")?, e)?;
    }
    e.bytes(b"}")
}

/// The aspect ratios and resolutions xAI documents
/// (https://docs.x.ai/developers/rest-api-reference/inference/images.md).
const XAI_RATIOS: &[&str] = &[
    "1:1", "3:4", "4:3", "9:16", "16:9", "2:3", "3:2", "9:19.5", "19.5:9", "9:20", "20:9", "1:2", "2:1", "21:9", "5:2",
    "auto",
];
const XAI_RESOLUTIONS: &[&str] = &["1k", "1.5k", "2k"];

/// The text of `node`, ASCII-lowercased and trimmed: the xAI controls are ASCII tokens.
fn token(doc: &Document, node: usize) -> Result<String> {
    let mut out = String::new();
    let mut chars = doc.chars(node)?;
    while let Some(c) = chars.next_scalar()? {
        out.push(c.to_ascii_lowercase());
    }
    Ok(out.trim().to_owned())
}

/// xAI's `response_format`, `aspect_ratio` and `resolution` for a request, as Go's xAI images
/// handler builds them (`buildXAIImagesBaseRequest`): `url` in any case, else base64; a documented
/// ratio or one of Go's aliases, else the one an OpenAI `size` names, else `1:1` for a
/// generation; a documented resolution, else `2k` for a 2048-pixel `size`, else `1k` for a
/// generation. A ratio or resolution xAI does not document is refused, not replaced.
fn xai_shape(doc: &Document, c: &Canonical) -> Result<(&'static str, Option<String>, Option<String>)> {
    // A deferred job answers with URLs only (xAI, "Only `response_format: "url"` is supported in
    // this mode").
    let deferred = is_true(doc, c.controls, "deferred")?;
    let format = match present(doc, c.controls, "response_format")? {
        Some(node) if token(doc, node)? == "url" => "url",
        Some(_) if deferred => return Err(Error::Unsupported),
        None if deferred => "url",
        _ => "b64_json",
    };
    let size = match present(doc, c.controls, "size")? {
        Some(node) => token(doc, node)?,
        None => String::new(),
    };
    let generate = c.mode == Mode::Generate;
    let ratio = match present(doc, c.controls, "aspect_ratio")? {
        Some(node) => {
            let ratio = token(doc, node)?;
            let ratio = match ratio.as_str() {
                "square" => "1:1".to_owned(),
                "landscape" => "16:9".to_owned(),
                "portrait" => "9:16".to_owned(),
                _ => ratio,
            };
            if !XAI_RATIOS.contains(&ratio.as_str()) {
                return Err(Error::Unsupported);
            }
            Some(ratio)
        }
        None => match size.as_str() {
            "1024x1024" | "2048x2048" => Some("1:1".to_owned()),
            "1792x1024" => Some("16:9".to_owned()),
            "1024x1792" => Some("9:16".to_owned()),
            "1536x1024" => Some("3:2".to_owned()),
            "1024x1536" => Some("2:3".to_owned()),
            ratio if XAI_RATIOS.contains(&ratio) => Some(ratio.to_owned()),
            _ => generate.then(|| "1:1".to_owned()),
        },
    };
    let resolution = match present(doc, c.controls, "resolution")? {
        Some(node) => {
            let resolution = token(doc, node)?;
            if !XAI_RESOLUTIONS.contains(&resolution.as_str()) {
                return Err(Error::Unsupported);
            }
            Some(resolution)
        }
        None if size.contains("2048") => Some("2k".to_owned()),
        None => generate.then(|| "1k".to_owned()),
    };
    Ok((format, ratio, resolution))
}

fn xai_body(doc: &Document, c: &Canonical, e: &mut Encoder<'_, '_>) -> Result<()> {
    let (format, ratio, resolution) = xai_shape(doc, c)?;
    e.bytes(b"{")?;
    if let Some(model) = present(doc, c.root, "model")? {
        e.bytes(b"\"model\":")?;
        doc.write(model, e)?;
        e.bytes(b",")?;
    }
    e.bytes(b"\"prompt\":")?;
    doc.write(doc.required(c.root, "text")?, e)?;
    e.bytes(b",\"response_format\":")?;
    e.string(format)?;
    if let Some(ratio) = &ratio {
        e.bytes(b",\"aspect_ratio\":")?;
        e.string(ratio)?;
    }
    if let Some(resolution) = &resolution {
        e.bytes(b",\"resolution\":")?;
        e.string(resolution)?;
    }
    member(doc, c.root, "n", e)?;
    for name in ["user", "deferred", "storage_options", "output"] {
        member(doc, c.controls, name, e)?;
    }
    if let Some(image) = present(doc, c.controls, "image")? {
        e.bytes(b",\"image\":")?;
        xai_ref(doc, image, e)?;
    }
    if let Some(images) = present(doc, c.controls, "images")? {
        // A list of one is xAI's `image`; `images` is for several references.
        let mut items = doc.children(images)?;
        let (first, second) = (items.next(), items.next());
        match (first, second) {
            (Some(only), None) => {
                e.bytes(b",\"image\":")?;
                xai_ref(doc, only, e)?;
            }
            _ => {
                e.bytes(b",\"images\":[")?;
                for (i, item) in doc.children(images)?.enumerate() {
                    if i != 0 {
                        e.bytes(b",")?;
                    }
                    xai_ref(doc, item, e)?;
                }
                e.bytes(b"]")?;
            }
        }
    }
    e.bytes(b"}")
}

/// The Responses request that forces the `image_generation` tool (`codexBuildImagesResponsesRequest`).
/// `model` and the tool controls are the tool's; the conversation runs on `main`.
fn codex_body(doc: &Document, c: &Canonical, main: &str, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b"{\"instructions\":\"\",\"stream\":true,\"reasoning\":{\"effort\":\"medium\",\"summary\":\"auto\"},\"parallel_tool_calls\":true,\"include\":[\"reasoning.encrypted_content\"],\"model\":")?;
    e.string(main)?;
    e.bytes(b",\"store\":false,\"tool_choice\":{\"type\":\"image_generation\"},\"tools\":[{\"type\":\"image_generation\",\"action\":")?;
    e.string(if c.mode == Mode::Edit { "edit" } else { "generate" })?;
    e.bytes(b",\"model\":")?;
    match present(doc, c.root, "model")? {
        Some(model) => doc.write(model, e)?,
        None => e.string(DEFAULT_TOOL_MODEL)?,
    }
    for name in [
        "size",
        "quality",
        "background",
        "output_format",
        "moderation",
        "output_compression",
        "partial_images",
        "input_fidelity",
    ] {
        member(doc, c.controls, name, e)?;
    }
    if let Some(mask) = present(doc, c.controls, "mask")? {
        e.bytes(b",\"input_image_mask\":")?;
        codex_ref(doc, mask, false, e)?;
    }
    e.bytes(b"}],\"input\":[{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":")?;
    doc.write(doc.required(c.root, "text")?, e)?;
    e.bytes(b"}")?;
    if let Some(image) = present(doc, c.controls, "image")? {
        e.bytes(b",")?;
        codex_ref(doc, image, true, e)?;
    }
    if let Some(images) = present(doc, c.controls, "images")? {
        for item in doc.children(images)? {
            e.bytes(b",")?;
            codex_ref(doc, item, true, e)?;
        }
    }
    e.bytes(b"]}]}")
}

fn codex_ref(doc: &Document, node: usize, input: bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b"{")?;
    if input {
        e.bytes(b"\"type\":\"input_image\",")?;
    }
    if let Some(url) = address(doc, node)? {
        e.bytes(b"\"image_url\":")?;
        doc.write(url, e)?;
    } else {
        e.bytes(b"\"file_id\":")?;
        doc.write(doc.required(node, "file_id")?, e)?;
    }
    e.bytes(b"}")
}
