use ck_stream::Writer;

use super::*;
use crate::codec::audio::TranscriptionFormat;
use crate::codec::document::{Text, Value};
use crate::codec::encode::{self, Encoder};
use crate::codec::event::{Emitter, Identity};
use crate::codec::json::{Decoded, Scanner};
use crate::codec::source::Source;
use crate::codec::{Error, Operation, ResponseIngress};

const LIMIT: u64 = 64 << 20;

pub(super) fn check(view: RequestView<'_>) -> codec::Result<()> {
    media_exec::names(view.document, Operation::Media(Media::Transcription))?;
    Upload::read(view).map(drop)
}

struct Upload {
    format: TranscriptionFormat,
    word_timestamps: bool,
    language: Option<String>,
    filename: String,
    mime: String,
    size: usize,
    data: usize,
}

impl Upload {
    fn read(view: RequestView<'_>) -> codec::Result<Self> {
        let doc = view.document;
        let root = doc.root();
        let file = doc.required(root, "file")?;
        let string = |parent, key| media_exec::text(doc, doc.required(parent, key)?);
        let data = doc.required(file, "data")?;
        view.media.get(doc, data)?.ok_or(codec::Error::Schema)?;
        let x = doc.required(root, "x_ck")?;
        let options = doc.required(doc.required(x, "provider_parameters")?, "audio")?;
        let language = doc.required(options, "language")?;
        let words = doc.required(options, "word_timestamps")?;
        let Value::Bool(word_timestamps) = doc.node(words)?.value else {
            return Err(codec::Error::Schema);
        };
        Ok(Self {
            format: TranscriptionFormat::parse(&string(options, "response_format")?).ok_or(codec::Error::Schema)?,
            word_timestamps,
            language: match doc.node(language)?.value {
                Value::Null => None,
                _ => Some(media_exec::text(doc, language)?),
            },
            filename: string(file, "filename")?,
            mime: string(file, "mime")?,
            size: doc.unsigned(doc.required(file, "size")?)? as usize,
            data,
        })
    }

    fn encode(&self, view: RequestView<'_>) -> codec::Result<(Vec<u8>, String)> {
        let mut form = crate::multipart::Writer::new();
        // xAI writes numbers and units for a known language only, and refuses `format` without one.
        if let Some(language) = &self.language {
            form.field("language", language.as_bytes());
            form.field("format", b"true");
        }
        let body = form.final_file("file", &self.filename, &self.mime, self.size);
        view.media.raw_bytes(view.document, self.data, |bytes| {
            body.extend_from_slice(bytes);
            Ok(())
        })?;
        Ok(form.finish())
    }
}

impl XaiExecutor {
    pub(super) async fn transcribe(
        &self,
        call: &MediaCall<'_>,
        streams: Streams<'_>,
    ) -> Result<(u16, HeaderMap, crate::types::Body, MediaIngress), ExecError> {
        let view = call
            .request
            .validated()
            .for_destination(xai_exec::DESTINATION)
            .map_err(encoding)?;
        let upload = Upload::read(view).map_err(encoding)?;
        let (body, content_type) = upload.encode(view).map_err(encoding)?;
        let upstream = self
            .media_send(
                call,
                wreq::Method::POST,
                "/stt",
                Some(body),
                SendKind::Transcription(&content_type),
            )
            .await?;
        let ingress = TranscriptionIngress {
            identity: call.attempt.identity,
            format: upload.format,
            word_timestamps: upload.word_timestamps,
            input: Some((
                Source::new(streams.response).map_err(encoding)?,
                Scanner::new(streams.response, LIMIT).map_err(encoding)?,
            )),
        };
        Ok((
            upstream.status,
            upstream.headers,
            upstream.body,
            MediaIngress::Transcription(Box::new(ingress)),
        ))
    }
}

/// Validate the whole transcript before publishing any deliverable bytes.
pub struct TranscriptionIngress {
    identity: Identity,
    format: TranscriptionFormat,
    word_timestamps: bool,
    input: Option<(Source, Scanner)>,
}

impl TranscriptionIngress {
    fn report(&mut self, owner: &mut Writer, result: codec::Result<()>) -> codec::Result<()> {
        match result {
            Ok(()) | Err(Error::Storage(_) | Error::Closed) => result,
            Err(error) => {
                self.fail(owner, 502, "upstream")?;
                Err(error)
            }
        }
    }

    fn publish(&self, owner: &mut Writer, doc: &Document) -> codec::Result<()> {
        let transcript = Transcript::read(doc)?;
        if self.format == TranscriptionFormat::Text {
            let text = transcript.text;
            let mut entity = audio::Ingress::entity(
                owner,
                self.identity,
                "text",
                Some("text/plain; charset=utf-8"),
                None,
                LIMIT,
            )?;
            Decoded::new(doc.source(text)?, text.span)?.text(|text| entity.advance(owner, text.as_bytes()))?;
            return entity.finish(owner);
        }
        let bytes = encode::scratch(owner, |e| transcript.write(doc, self.format, self.word_timestamps, e))?;
        let len = bytes.len() as u64;
        let mut entity =
            audio::Ingress::entity(owner, self.identity, "text", Some("application/json"), Some(len), len)?;
        let mut offset = 0;
        while offset < bytes.len() {
            let chunk = bytes.chunk(offset)?;
            entity.advance(owner, chunk)?;
            offset += chunk.len();
        }
        entity.finish(owner)
    }
}

impl ResponseIngress for TranscriptionIngress {
    fn advance(&mut self, owner: &mut Writer, bytes: &[u8]) -> codec::Result<()> {
        let (source, scanner) = self.input.as_mut().ok_or(Error::Closed)?;
        let result = if bytes.len() as u64 > LIMIT - source.len() {
            Err(Error::EventTooLarge)
        } else {
            source.push_bytes(owner, bytes).and_then(|_| scanner.advance(source))
        };
        self.report(owner, result)
    }

    fn finish(&mut self, owner: &mut Writer) -> codec::Result<()> {
        let (source, mut scanner) = self.input.take().ok_or(Error::Closed)?;
        let result = scanner
            .finish(&source)
            .and_then(|()| Document::from_scanned(owner, source, scanner))
            .and_then(|doc| self.publish(owner, &doc));
        self.report(owner, result)
    }

    fn fail(&mut self, owner: &mut Writer, status: u16, scope: &'static str) -> codec::Result<()> {
        self.input = None;
        codec::upstream_failure(&mut Emitter::new(self.identity), owner, status, scope)
    }
}

struct Transcript {
    text_node: usize,
    text: Text,
    language: usize,
    duration: usize,
    seconds: u64,
    words: Option<usize>,
}

impl Transcript {
    fn read(doc: &Document) -> codec::Result<Self> {
        let root = doc.root();
        let text_node = doc.required(root, "text")?;
        let language = doc.required(root, "language")?;
        let duration = doc.required(root, "duration")?;
        let Value::String(text) = doc.node(text_node)?.value else {
            return Err(Error::Schema);
        };
        if !matches!(doc.node(language)?.value, Value::String(_))
            || !matches!(doc.node(duration)?.value, Value::Number(_))
        {
            return Err(Error::Schema);
        }
        let decimal = encode::owned(|e| doc.write(duration, e), |len| len <= 64)?.ok_or(Error::Schema)?;
        let seconds = std::str::from_utf8(&decimal)
            .ok()
            .and_then(|text| text.parse::<f64>().ok())
            .filter(|value| value.is_finite() && *value >= 0.0)
            .ok_or(Error::Schema)?
            .ceil() as u64;
        Ok(Self {
            text_node,
            text,
            language,
            duration,
            seconds,
            words: doc.member(root, "words")?,
        })
    }

    fn write(
        &self,
        doc: &Document,
        format: TranscriptionFormat,
        words: bool,
        e: &mut Encoder<'_, '_>,
    ) -> codec::Result<()> {
        e.bytes(b"{\"text\":")?;
        doc.write(self.text_node, e)?;
        if format == TranscriptionFormat::Json {
            e.bytes(b",\"usage\":{\"type\":\"duration\",\"seconds\":")?;
            e.unsigned(self.seconds)?;
            return e.bytes(b"}}");
        }
        e.bytes(b",\"task\":\"transcribe\",\"language\":")?;
        doc.write(self.language, e)?;
        e.bytes(b",\"duration\":")?;
        doc.write(self.duration, e)?;
        e.bytes(b",\"words\":[")?;
        if words && let Some(words) = self.words {
            if !matches!(doc.node(words)?.value, Value::Array) {
                return Err(Error::Schema);
            }
            for (i, word) in doc.children(words)?.enumerate() {
                if i != 0 {
                    e.bytes(b",")?;
                }
                write_word(doc, word, e)?;
            }
        }
        e.bytes(b"],\"segments\":[]}")
    }
}

fn write_word(doc: &Document, word: usize, e: &mut Encoder<'_, '_>) -> codec::Result<()> {
    let text = doc.required(word, "text")?;
    if !matches!(doc.node(text)?.value, Value::String(_)) {
        return Err(Error::Schema);
    }
    e.bytes(b"{\"word\":")?;
    doc.write(text, e)?;
    for key in ["start", "end"] {
        let value = doc.required(word, key)?;
        if !matches!(doc.node(value)?.value, Value::Number(_)) {
            return Err(Error::Schema);
        }
        e.bytes(b",")?;
        e.string(key)?;
        e.bytes(b":")?;
        doc.write(value, e)?;
    }
    e.bytes(b"}")
}
