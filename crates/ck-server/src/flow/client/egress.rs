//! The response egress of each client protocol, one variant per wire shape.
use axum::http::HeaderValue;
use ck_provider::codec::gemini::response::Framing;
use ck_provider::codec::{self, ResponseEgress};
use ck_stream::{Lease, ScratchLease, Writer};
use ck_translate::images;

use super::{Protocol, ResponsesEgress, left_out};
use ck_provider::codec::event::Identity;

// Keep Chat inline so the larger client protocols add no allocation to the Chat path.
#[allow(clippy::large_enum_variant)]
pub(in crate::flow) enum Egress {
    Chat(ck_translate::chat::egress::Egress),
    Anthropic(Box<ck_translate::anthropic::egress::Egress>),
    Gemini(Box<ck_translate::gemini::egress::Egress>),
    Responses(Box<ResponsesEgress>),
    ResponsesCount(ck_translate::responses::count::CountEgress),
    Deferred(Box<ck_translate::audio::Egress>),
    Audio(Box<ck_translate::audio::Egress>),
    Transcription(Box<ck_translate::audio::Egress>),
    Images(Box<images::Egress>),
    ImagePoll(Box<images::Egress>),
    Video(Box<ck_translate::video::JobEgress>),
    Search(Box<ck_translate::search::ResultEgress>),
}

fn media_type(doc: &codec::document::Document, node: usize) -> codec::Result<String> {
    let mut text = String::new();
    let mut chars = doc.chars(node)?;
    while let Some(c) = chars.next_scalar()? {
        text.push(c);
    }
    Ok(text)
}

impl Egress {
    pub(in crate::flow) fn typed(&self) -> bool {
        match self {
            Self::Audio(egress) | Self::Transcription(egress) => egress.content_type().is_ok_and(|mime| mime.is_some()),
            Self::ImagePoll(egress) => egress.decided(),
            _ => true,
        }
    }

    pub(in crate::flow) fn response_head(&self, framing: Framing) -> (axum::http::StatusCode, HeaderValue) {
        let status = match self {
            Self::ImagePoll(egress) if egress.status() == 202 => axum::http::StatusCode::ACCEPTED,
            _ => axum::http::StatusCode::OK,
        };
        (status, self.content_type(framing))
    }

    fn content_type(&self, framing: Framing) -> HeaderValue {
        if let Self::Audio(egress) | Self::Transcription(egress) = self {
            if let Ok(Some((doc, node))) = egress.content_type()
                && let Ok(mime) = media_type(doc, node)
                && let Ok(value) = HeaderValue::from_bytes(mime.as_bytes())
            {
                return value;
            }
            return HeaderValue::from_static("application/octet-stream");
        }
        HeaderValue::from_static(match framing {
            Framing::Sse => "text/event-stream",
            Framing::Json | Framing::JsonArray => "application/json",
        })
    }

    pub(in crate::flow) fn advance(
        &mut self,
        owner: &mut Writer,
        record: Lease,
        emit: impl FnMut(ScratchLease) -> codec::Result<()>,
    ) -> codec::Result<()> {
        match self {
            Self::Chat(egress) => egress.advance(owner, record, emit),
            Self::Anthropic(egress) => egress.advance(owner, record, emit),
            Self::Gemini(egress) => egress.advance(owner, record, emit),
            Self::Responses(egress) => egress.advance(owner, record, emit),
            Self::ResponsesCount(egress) => egress.advance(owner, record, emit),
            Self::Images(egress) | Self::ImagePoll(egress) => egress.advance(owner, record, emit),
            Self::Video(egress) => egress.advance(owner, record, emit),
            Self::Search(egress) => egress.advance(owner, record, emit),
            Self::Deferred(egress) | Self::Audio(egress) | Self::Transcription(egress) => {
                egress.advance(owner, record, emit)
            }
        }
    }

    pub(in crate::flow) fn finish(&mut self) -> codec::Result<()> {
        match self {
            Self::Chat(egress) => egress.finish(),
            Self::Anthropic(egress) => egress.finish(),
            Self::Gemini(egress) => egress.finish(),
            Self::Responses(egress) => egress.finish(),
            Self::ResponsesCount(egress) => egress.finish(),
            Self::Images(egress) | Self::ImagePoll(egress) => egress.finish(),
            Self::Video(egress) => egress.finish(),
            Self::Search(egress) => egress.finish(),
            Self::Deferred(egress) | Self::Audio(egress) | Self::Transcription(egress) => egress.finish(),
        }
    }
}

impl Protocol {
    pub(super) fn audio_egress(self, handle: &Writer, identity: Identity) -> Egress {
        if self == Self::Transcription {
            Egress::Transcription(Box::new(ck_translate::audio::Egress::of(
                handle,
                Some(identity),
                "text",
            )))
        } else {
            Egress::Audio(Box::new(ck_translate::audio::Egress::new(handle, Some(identity))))
        }
    }

    pub(super) fn image_egress(self, handle: &mut Writer, identity: Identity) -> codec::Result<Egress> {
        let (format, delivery) = match self {
            Self::ImagePoll => (images::Format::Json, images::Delivery::Base64),
            Self::Image { mode, stream, delivery } => {
                let format = match (stream, mode) {
                    (false, _) => images::Format::Json,
                    (true, images::Mode::Generate) => images::Format::GenerationEvents,
                    (true, images::Mode::Edit) => images::Format::EditEvents,
                };
                (format, delivery)
            }
            _ => unreachable!(),
        };
        let egress = Box::new(images::Egress::new(handle, Some(identity), format, delivery)?.on_drop(left_out::images));
        Ok(if self == Self::ImagePoll {
            Egress::ImagePoll(egress)
        } else {
            Egress::Images(egress)
        })
    }
}
