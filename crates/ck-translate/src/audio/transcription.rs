use ck_provider::boundary;
use ck_provider::codec::audio::TranscriptionFormat;
use ck_provider::codec::event::{Emitter, Identity, Kind};
use ck_provider::codec::media::{Publisher, Registry};
use ck_provider::codec::{self, Media, Operation, OwnedRequest};
use ck_stream::{Store, Writer};

/// The client upload and the controls that affect transcription.
pub struct Upload {
    pub model: String,
    pub language: Option<String>,
    pub format: TranscriptionFormat,
    pub word_timestamps: bool,
    pub filename: String,
    pub content_type: String,
    pub bytes: Vec<u8>,
}

/// Keep file chunks in request records so retries can use them without copying the upload.
pub fn request(owner: &mut Writer, store: &Store, identity: Identity, file: Upload) -> codec::Result<OwnedRequest> {
    let operation = Operation::Media(Media::Transcription);
    let metadata = serde_json::json!({
        "model": file.model,
        "file": {"filename": file.filename, "mime": file.content_type, "size": file.bytes.len(), "data": null},
        "x_ck": {
            "v": 1, "operation": operation.name(), "original_protocol": "openai-transcription",
            "provider_parameters": {"audio": {
                "language": file.language, "response_format": file.format.name(), "word_timestamps": file.word_timestamps,
            }},
        },
    });
    let encoded = metadata.to_string();
    let mut document = boundary::mapped(owner, |e| e.bytes(encoded.as_bytes()))?;
    let parent = document.required(document.root(), "file")?;
    let node = document.required(parent, "data")?;
    let mime = document.required(parent, "mime")?;
    let mut media = Registry::new(owner)?;
    let registered = media.register_binary(&mut document, node, "audio", Some(mime))?;
    let mut request = OwnedRequest {
        document,
        media,
        operation,
    };
    let mut emitter = Emitter::new(identity);
    emitter.request_start(owner, request.view())?;
    let mut reader = store.reader(owner.id(), 1)?;
    let mut publisher = Publisher::begin(&request.document, registered, &mut emitter, owner)?;
    if request
        .media
        .retain_record(&mut request.document, 0, owner, &mut reader)?
        != Kind::MediaStart
    {
        return Err(codec::Error::Schema);
    }
    let mut remaining = file.bytes.as_slice();
    while !remaining.is_empty() {
        let (chunk, rest) = remaining.split_at(remaining.len().min(publisher.capacity(&emitter)?));
        request.media.append(
            &mut request.document,
            (0, &mut publisher),
            chunk,
            &mut emitter,
            owner,
            &mut reader,
        )?;
        remaining = rest;
    }
    publisher.end(&mut emitter, owner)?;
    crate::request_records::publish_document(owner, &mut emitter, request.view())?;
    Ok(request)
}
