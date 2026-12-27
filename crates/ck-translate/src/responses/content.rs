use ck_provider::codec::{
    Error, Result,
    document::{Document, Value},
    media::{self, Encoding, Registry},
};
use ck_stream::Writer;

/// Register only fields produced by typed content normalization, never literal wire markers.
pub(super) fn register(doc: &mut Document, owner: &mut Writer, registry: &mut Registry) -> Result<()> {
    let messages = doc.required(doc.root(), "messages")?;
    let mut message = doc.node(messages)?.first;
    while let Some(m) = message {
        message = doc.node(m)?.next;
        let Some(content) = doc.member(m, "content")? else {
            continue;
        };
        if !matches!(doc.node(content)?.value, Value::Array) {
            continue;
        }
        let mut part = doc.node(content)?.first;
        while let Some(p) = part {
            part = doc.node(p)?.next;
            let audio = super::is(doc, p, "type", "audio")?;
            if !audio && !super::is(doc, p, "type", "image")? && !super::is(doc, p, "type", "document")? {
                continue;
            }
            let source = doc.required(p, "source")?;
            let data = if super::is(doc, source, "kind", "uri")? {
                doc.required(source, "uri")?
            } else if super::is(doc, source, "kind", "data")? {
                doc.required(source, "ref")?
            } else {
                continue;
            };
            if let Some(media) = registry.get(doc, data)?
                && !matches!(media.encoding, Encoding::Utf8)
            {
                doc.rename(data, "ref")?;
                doc.set(source, "kind", Value::Text("data"))?;
                if audio {
                    registry.update_mime(data, doc.member(p, "mime")?);
                    continue;
                }
                if let Some(mime) = media.mime {
                    doc.rename(mime, "mime")?;
                    doc.append(p, mime)?;
                }
                continue;
            }
            let (encoding, mime) = if let Some(found) = data_uri(doc, owner, (p, source), data)? {
                found
            } else if super::is(doc, source, "kind", "data")? {
                (Encoding::Base64, doc.member(p, "mime")?)
            } else {
                continue;
            };
            let Value::String(text) = doc.node(data)?.value else {
                return Err(Error::Schema);
            };
            let kind = if audio {
                "audio"
            } else if super::is(doc, p, "type", "image")? {
                "image"
            } else {
                "document"
            };
            let media = registry.register(doc, data, text, encoding, kind, mime)?;
            media::bytes(doc, media, |_| Ok(()))?;
        }
    }
    Ok(())
}

/// Parses a `data:<mime>;base64,` prefix of `uri`, the media field of `part`'s `source`: moves
/// the MIME type to the part and the field to `source.ref`. None when `uri` is no data URI.
fn data_uri(
    doc: &mut Document,
    owner: &mut Writer,
    (part, source): (usize, usize),
    uri: usize,
) -> Result<Option<(Encoding, Option<usize>)>> {
    let Some((encoding, lease)) = media::data_uri_metadata(doc, owner, uri)? else {
        return Ok(None);
    };
    let mime = doc.import_json(owner, lease)?;
    doc.rename(mime, "mime")?;
    doc.append(part, mime)?;
    doc.rename(uri, "ref")?;
    doc.set(source, "kind", Value::Text("data"))?;
    Ok(Some((encoding, Some(mime))))
}
