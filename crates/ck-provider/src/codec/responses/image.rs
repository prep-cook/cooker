use crate::codec::{
    Error, Result,
    document::{Document, Value},
    event::{Emitter, LocalId, Scope},
    media,
};
use ck_stream::Writer;
use sha2::{Digest, Sha256};

pub(super) fn descriptor(doc: &Document, data: usize, id: LocalId) -> Result<media::Media> {
    let Value::String(text) = doc.node(data)?.value else {
        return Err(Error::Schema);
    };
    Ok(media::Media {
        node: data,
        id,
        data: Some(text),
        encoding: media::Encoding::Base64,
        kind: "image",
        mime: None,
    })
}
pub(super) fn digest(doc: &Document, data: usize) -> Result<[u8; 32]> {
    let mut hash = Sha256::new();
    media::bytes(doc, descriptor(doc, data, LocalId::new("hash")?)?, |bytes| {
        hash.update(bytes);
        Ok(())
    })?;
    Ok(hash.finalize().into())
}
pub(super) fn publish(
    owner: &mut Writer,
    emitter: &mut Emitter,
    doc: &Document,
    data: usize,
    mut scope: Scope,
    id: LocalId,
    partial: Option<u64>,
) -> Result<[u8; 32]> {
    scope.media_id = Some(id);
    let holder = doc.node(data)?.parent.ok_or(Error::Schema)?;
    let mut publisher = start(owner, emitter, scope, (doc, holder), partial)?;
    let mut hash = Sha256::new();
    let mut chunk = [0; crate::codec::DATA_CHUNK_BYTES];
    let (mut used, mut index, mut offset) = (0, 0, 0);
    let mut ceiling = emitter.data_capacity(scope, index, offset)?;
    media::bytes(doc, descriptor(doc, data, id)?, |bytes| {
        hash.update(bytes);
        for byte in bytes {
            chunk[used] = *byte;
            used += 1;
            if used == ceiling {
                publisher.append(&chunk[..used], emitter, owner)?;
                index += 1;
                offset += used as u64;
                used = 0;
                ceiling = emitter.data_capacity(scope, index, offset)?;
            }
        }
        Ok(())
    })?;
    if used != 0 {
        publisher.append(&chunk[..used], emitter, owner)?;
    }
    publisher.end(emitter, owner)?;
    Ok(hash.finalize().into())
}
/// The media type of the image in object `holder`, by the `output_format` beside it. One without
/// a known format is a PNG, which the image tool draws by default.
fn mime(doc: &Document, holder: usize) -> Result<&'static str> {
    if let Some(format) = doc.member(holder, "output_format")?
        && matches!(doc.node(format)?.value, Value::String(_))
    {
        for (name, mime) in [
            ("jpeg", "image/jpeg"),
            ("jpg", "image/jpeg"),
            ("webp", "image/webp"),
            ("gif", "image/gif"),
        ] {
            if doc.string_is(format, name)? {
                return Ok(mime);
            }
        }
    }
    Ok("image/png")
}
/// Opens the media lifetime of a generated image or preview, which object `holder` of `doc`
/// carries; `scope` names its media id.
pub(super) fn start(
    owner: &mut Writer,
    emitter: &mut Emitter,
    scope: Scope,
    (doc, holder): (&Document, usize),
    partial: Option<u64>,
) -> Result<media::Publisher> {
    let mime = mime(doc, holder)?;
    media::Publisher::start(emitter, owner, scope, |e| {
        e.bytes(b",\"kind\":\"image\",\"encoding\":\"base64\",\"mime\":")?;
        e.string(mime)?;
        e.bytes(b",\"attributes\":{\"protocol\":\"responses\",\"field\":\"result\"")?;
        if let Some(index) = partial {
            e.bytes(b",\"partial_image_index\":")?;
            e.unsigned(index)?;
        }
        e.bytes(b"}")
    })
}
