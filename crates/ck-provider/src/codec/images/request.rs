// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/images/request.rs
use ck_stream::Writer;

use crate::{
    boundary,
    codec::{
        Error, Result,
        document::{Document, Value},
        json::Scanner,
        source::Source,
    },
};

mod wire;
pub use wire::{check, encode};

pub const PROTOCOL: &str = "openai-images";

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Control {
    Text,
    Unsigned,
    Bool,
    Refs,
    /// A JSON object, written as received.
    Object,
}

/// Every option the codec maps, in the order encoders write them. `model`, `prompt` and `n` are
/// canonical members of the document; these live in `x_ck.provider_parameters.images`.
pub const CONTROLS: &[(&str, Control)] = &[
    ("size", Control::Text),
    ("quality", Control::Text),
    ("style", Control::Text),
    ("background", Control::Text),
    ("output_format", Control::Text),
    ("moderation", Control::Text),
    ("response_format", Control::Text),
    ("user", Control::Text),
    ("input_fidelity", Control::Text),
    ("aspect_ratio", Control::Text),
    ("resolution", Control::Text),
    ("output_compression", Control::Unsigned),
    ("partial_images", Control::Unsigned),
    ("stream", Control::Bool),
    ("images", Control::Refs),
    ("image", Control::Refs),
    ("mask", Control::Refs),
    ("deferred", Control::Bool),
    ("storage_options", Control::Object),
    ("output", Control::Object),
];
pub(super) const KNOWN: &[&str] = &[
    "model",
    "prompt",
    "n",
    "size",
    "quality",
    "style",
    "background",
    "output_format",
    "moderation",
    "response_format",
    "user",
    "input_fidelity",
    "aspect_ratio",
    "resolution",
    "output_compression",
    "partial_images",
    "stream",
    "images",
    "image",
    "mask",
    "deferred",
    "storage_options",
    "output",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    Generate,
    Edit,
}

impl Mode {
    pub(super) fn operation(self) -> &'static str {
        match self {
            Self::Generate => "image_generate",
            Self::Edit => "image_edit",
        }
    }
}

/// Client-boundary failure. Storage exhaustion remains a resource failure, not a malformed
/// request or permission to retry with a larger body limit.
#[derive(Debug)]
pub struct RequestFailure {
    pub error: Error,
}

impl RequestFailure {
    pub fn status(&self) -> u16 {
        match self.error {
            Error::EventTooLarge | Error::Limit => 413,
            Error::Storage(_) => 503,
            _ => 400,
        }
    }
}
impl From<Error> for RequestFailure {
    fn from(error: Error) -> Self {
        Self { error }
    }
}
impl std::fmt::Display for RequestFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}
impl std::error::Error for RequestFailure {}

/// One JSON request body, held in mapped storage. A failed decoder stays failed; only `finish`
/// returns an encodable document.
pub struct Decoder {
    source: Source,
    scanner: Scanner,
    mode: Mode,
    limit: u64,
    failed: bool,
}

impl Decoder {
    pub fn new(owner: &mut Writer, mode: Mode, limit: u64) -> Result<Self, RequestFailure> {
        Ok(Self {
            source: Source::new(owner)?,
            scanner: Scanner::new(owner, limit)?,
            mode,
            limit,
            failed: false,
        })
    }

    pub fn advance(&mut self, owner: &mut Writer, bytes: &[u8]) -> Result<(), RequestFailure> {
        self.source.check_owner(owner)?;
        if self.failed {
            return Err(Error::Closed.into());
        }
        let result = (|| {
            if bytes.len() as u64 > self.limit.saturating_sub(self.source.len()) {
                return Err(Error::EventTooLarge);
            }
            self.source.push_bytes(owner, bytes)?;
            self.scanner.advance(&self.source)
        })();
        self.failed = result.is_err();
        result.map_err(Into::into)
    }

    pub fn finish(mut self, owner: &mut Writer) -> Result<Document, RequestFailure> {
        self.source.check_owner(owner)?;
        if self.failed {
            return Err(Error::Closed.into());
        }
        self.scanner.finish(&self.source)?;
        let native = Document::from_scanned(owner, self.source, self.scanner)?;
        let root = native.root();
        validate_wire(&native, root, self.mode)?;
        Ok(boundary::mapped(owner, |e| {
            e.bytes(b"{")?;
            if let Some(model) = present(&native, root, "model")? {
                e.bytes(b"\"model\":")?;
                native.write(model, e)?;
                e.bytes(b",")?;
            }
            e.bytes(b"\"text\":")?;
            native.write(native.required(root, "prompt")?, e)?;
            if let Some(n) = present(&native, root, "n")? {
                e.bytes(b",\"n\":")?;
                native.write(n, e)?;
            }
            e.bytes(b",\"x_ck\":{\"v\":1,\"operation\":")?;
            e.string(self.mode.operation())?;
            e.bytes(b",\"original_protocol\":\"openai-images\",\"provider_parameters\":{\"images\":{")?;
            let mut first = true;
            for (name, _) in CONTROLS {
                if let Some(node) = present(&native, root, name)? {
                    if !first {
                        e.bytes(b",")?;
                    }
                    first = false;
                    e.string(name)?;
                    e.bytes(b":")?;
                    native.write(node, e)?;
                }
            }
            e.bytes(b"}}")?;
            boundary::original(&native, PROTOCOL, &[(root, "", KNOWN)], e)?;
            e.bytes(b"}}")
        })?)
    }
}

/// The canonical request of a poll of a deferred image job (`image_retrieve`, X16).
pub fn retrieve(owner: &mut Writer, job: &str) -> Result<Document, RequestFailure> {
    super::validate_job_id(job)?;
    Ok(boundary::mapped(owner, |e| {
        e.bytes(b"{\"job_id\":")?;
        e.string(job)?;
        e.bytes(b",\"x_ck\":{\"v\":1,\"operation\":\"image_retrieve\",\"original_protocol\":")?;
        e.string(PROTOCOL)?;
        e.bytes(b"}}")
    })?)
}

/// The `job_id` node of an `image_retrieve` request: a non-empty string.
pub fn retrieved_job(doc: &Document) -> Result<usize> {
    let root = doc.root();
    object(doc, root)?;
    let x = doc.required(root, "x_ck")?;
    if !boundary::is(doc, x, "operation", "image_retrieve")? {
        return Err(Error::Schema);
    }
    let job = doc.required(root, "job_id")?;
    nonempty(doc, job)?;
    Ok(job)
}

/// The member of `parent` unless it is absent or null: the references mark these members
/// nullable, and a null is the same as no member.
pub(super) fn present(doc: &Document, parent: usize, name: &str) -> Result<Option<usize>> {
    Ok(match doc.member(parent, name)? {
        Some(node) if !matches!(doc.node(node)?.value, Value::Null) => Some(node),
        _ => None,
    })
}

fn object(doc: &Document, node: usize) -> Result<()> {
    if matches!(doc.node(node)?.value, Value::Object) {
        Ok(())
    } else {
        Err(Error::Schema)
    }
}

fn nonempty(doc: &Document, node: usize) -> Result<()> {
    boundary::string(doc, node)?;
    if doc.chars(node)?.next_scalar()?.is_none() {
        Err(Error::Schema)
    } else {
        Ok(())
    }
}

/// The address of an image reference: its `url`, or `image_url` as OpenAI names it.
pub(super) fn address(doc: &Document, node: usize) -> Result<Option<usize>> {
    Ok(match present(doc, node, "image_url")? {
        Some(url) => Some(url),
        None => present(doc, node, "url")?,
    })
}

/// An image or mask reference: an object naming exactly one of an address (a data URL included)
/// and a file id. OpenAI Images (`ImageRefParam`) and xAI (`image`, `images`) both define it so;
/// xAI calls the address `url` and also accepts `image_url`.
fn reference(doc: &Document, node: usize) -> Result<()> {
    object(doc, node)?;
    let url = present(doc, node, "url")?;
    let image_url = present(doc, node, "image_url")?;
    let file = present(doc, node, "file_id")?;
    for value in [url, image_url, file].into_iter().flatten() {
        nonempty(doc, value)?;
    }
    match (url.is_some() && image_url.is_some(), url.or(image_url), file) {
        (false, Some(_), None) | (false, None, Some(_)) => Ok(()),
        _ => Err(Error::Schema),
    }
}

fn validate_wire(doc: &Document, root: usize, mode: Mode) -> Result<()> {
    object(doc, root)?;
    nonempty(doc, doc.required(root, "prompt")?)?;
    if let Some(model) = present(doc, root, "model")? {
        nonempty(doc, model)?;
    }
    if let Some(n) = present(doc, root, "n")?
        && doc.unsigned(n)? == 0
    {
        return Err(Error::Schema);
    }
    validate_controls(doc, root, mode)
}

/// Types of every mapped control, shared by wire and canonical documents.
fn validate_controls(doc: &Document, parent: usize, mode: Mode) -> Result<()> {
    for (name, kind) in CONTROLS {
        let Some(node) = present(doc, parent, name)? else {
            continue;
        };
        match kind {
            Control::Text => boundary::string(doc, node)?,
            Control::Unsigned => {
                doc.unsigned(node)?;
            }
            Control::Bool => {
                if !matches!(doc.node(node)?.value, Value::Bool(_)) {
                    return Err(Error::Schema);
                }
            }
            Control::Refs => match doc.node(node)?.value {
                Value::Array if *name == "images" => {
                    let mut any = false;
                    for item in doc.children(node)? {
                        reference(doc, item)?;
                        any = true;
                    }
                    if !any {
                        return Err(Error::Schema);
                    }
                }
                Value::Object if *name != "images" => reference(doc, node)?,
                _ => return Err(Error::Schema),
            },
            Control::Object => object(doc, node)?,
        }
    }
    // xAI answers a deferred request with a job id only, so it has no event stream (X16).
    if is_true(doc, parent, "deferred")? && is_true(doc, parent, "stream")? {
        return Err(Error::Schema);
    }
    let images = present(doc, parent, "images")?.is_some();
    let image = present(doc, parent, "image")?.is_some();
    let masked = present(doc, parent, "mask")?.is_some();
    // xAI defines `image` and `images` as mutually exclusive.
    if images && image {
        return Err(Error::Schema);
    }
    match mode {
        Mode::Edit if !images && !image => Err(Error::Schema),
        Mode::Generate if images || image || masked => Err(Error::Schema),
        _ => Ok(()),
    }
}

/// Whether `parent`'s member `name` is `true`.
fn is_true(doc: &Document, parent: usize, name: &str) -> Result<bool> {
    Ok(match present(doc, parent, name)? {
        Some(node) => matches!(doc.node(node)?.value, Value::Bool(true)),
        None => false,
    })
}

/// Where an encoded request goes. `OpenAiForm` and `Codex` carry what the executor owns: the
/// multipart boundary (random, at least 32 characters, sent in `Content-Type`) and the Responses
/// model the image tool runs under.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Destination<'a> {
    OpenAi,
    OpenAiForm(&'a str),
    Xai,
    Codex(&'a str),
}

impl Destination<'_> {
    fn allows(self, name: &str, mode: Mode) -> bool {
        match self {
            Self::OpenAi | Self::OpenAiForm(_) => !matches!(
                name,
                "aspect_ratio" | "resolution" | "deferred" | "storage_options" | "output"
            ),
            // `stream` only selects how the client is answered; xAI has no event stream. `size`
            // becomes xAI's ratio and resolution ([`xai_shape`]).
            Self::Xai => matches!(
                name,
                "response_format"
                    | "aspect_ratio"
                    | "resolution"
                    | "size"
                    | "images"
                    | "image"
                    | "user"
                    | "stream"
                    | "deferred"
                    | "storage_options"
                    | "output"
            ),
            Self::Codex(_) => match name {
                "size" | "quality" | "background" | "output_format" | "moderation" | "output_compression"
                | "partial_images" | "response_format" | "stream" | "images" | "image" | "mask" => true,
                "input_fidelity" => mode == Mode::Edit,
                _ => false,
            },
        }
    }
}

pub(super) struct Canonical {
    pub(super) mode: Mode,
    pub(super) root: usize,
    pub(super) controls: usize,
    pub(super) x: usize,
}

fn canonical(doc: &Document) -> Result<Canonical> {
    let root = doc.root();
    object(doc, root)?;
    nonempty(doc, doc.required(root, "text")?)?;
    if let Some(model) = present(doc, root, "model")? {
        nonempty(doc, model)?;
    }
    let x = doc.required(root, "x_ck")?;
    if doc.unsigned(doc.required(x, "v")?)? != 1 {
        return Err(Error::Schema);
    }
    let mode = if boundary::is(doc, x, "operation", "image_generate")? {
        Mode::Generate
    } else if boundary::is(doc, x, "operation", "image_edit")? {
        Mode::Edit
    } else {
        return Err(Error::Schema);
    };
    let parameters = doc.required(x, "provider_parameters")?;
    object(doc, parameters)?;
    for field in doc.children(parameters)? {
        if !doc.name_is(doc.node(field)?.name.ok_or(Error::Schema)?, "images")? {
            return Err(Error::Unsupported);
        }
    }
    let controls = doc.required(parameters, "images")?;
    object(doc, controls)?;
    for field in doc.children(controls)? {
        let name = doc.node(field)?.name.ok_or(Error::Schema)?;
        if !CONTROLS.iter().try_fold(false, |found, (key, _)| {
            Ok::<_, Error>(found || doc.name_is(name, key)?)
        })? {
            return Err(Error::Unsupported);
        }
    }
    if let Some(n) = present(doc, root, "n")?
        && doc.unsigned(n)? == 0
    {
        return Err(Error::Schema);
    }
    validate_controls(doc, controls, mode)?;
    Ok(Canonical {
        mode,
        root,
        controls,
        x,
    })
}
