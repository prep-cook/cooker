//! xAI images, videos and speech, which `XaiExecutor::serve_media` runs under the execution
//! contract.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::exec::{Caller, ExecError, FailureScope, encoding};
use crate::gostr::GoStr;
use crate::json as gj;
use bytes::Bytes;
use ck_config::Config;
use http::HeaderMap;

use crate::codec::document::Document;
use crate::codec::{self, BodyMode, Media, RequestView, audio, images, video};
use crate::thinking::parse_suffix;

use crate::media_exec::{self, MediaIngress};
use crate::openai_compat_http::{self as wire, GoHeaders};
use crate::types::{Attempt, Request, Streams, Upstream};
use crate::xai::{
    PROVIDER, XaiExecutor, chat_base_url, compact_base_url, creds, endpoint, path_escape, request_headers, scoped,
    track_first_byte,
};
use crate::xai_events::XaiIngress;
use crate::xai_exec;
use crate::xai_response::{self as response, text};

mod jobs;
pub use jobs::JobBinding;
use jobs::JobLedger;
#[cfg(test)]
pub(crate) use jobs::Slot;
pub(crate) use jobs::{Admission, jobs_full, unknown_job};
pub(crate) use jobs::{JobKind, JobTable};
mod image_jobs;
mod speech;
mod transcription;
pub use transcription::TranscriptionIngress;
pub const TRANSCRIPTION_MODEL: &str = "grok-stt";
use speech::{speech_model_unavailable, speech_voice};
mod media_call;
use media_call::MediaCall;
mod video_content;
pub(crate) use media_call::media_base_url;
#[path = "xai_deferred_contract.rs"]
mod deferred_chat;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SendKind<'a> {
    JobCreate,
    Speech,
    Transcription(&'a str),
    Regular,
}

pub const IMAGE_MODEL: &str = "grok-imagine-image";
pub const IMAGE_QUALITY_MODEL: &str = "grok-imagine-image-quality";
pub const IMAGE_20_MODEL: &str = "grok-imagine-image-2.0";
/// The xAI image models, in the order catalogs and messages name them.
pub const IMAGE_MODELS: [&str; 3] = [IMAGE_MODEL, IMAGE_QUALITY_MODEL, IMAGE_20_MODEL];

const IMAGES_GENERATIONS: &str = "/images/generations";
const IMAGES_EDITS: &str = "/images/edits";
const VIDEOS_GENERATIONS: &str = "/videos/generations";
const VIDEOS_EDITS: &str = "/videos/edits";
const VIDEOS_EXTENSIONS: &str = "/videos/extensions";

/// The limit of one video job body; the video itself is a separate download.
const VIDEO_LIMIT: u64 = 1 << 20;

/// The fence check of an xAI media request.
pub(crate) fn check(view: RequestView<'_>, media: Media) -> codec::Result<()> {
    match media {
        Media::ImageGenerate | Media::ImageEdit => media_exec::check_images(view, images::Destination::Xai),
        Media::ImageRetrieve => media_exec::check_image_retrieve(view),
        Media::Speech => media_exec::check_speech(view, audio::Destination::Xai),
        Media::Transcription => transcription::check(view),
        Media::ChatDeferredCreate | Media::ChatDeferredRetrieve => deferred_chat::check(view, media),
        media => match media_exec::video_action(media) {
            Some(action) => video::check_request(view.document, action, video::Dialect::Xai),
            None => Err(codec::Error::Unsupported),
        },
    }
}

impl XaiExecutor {
    /// Images, speech and video jobs under the execution contract: the fenced upload in xAI's
    /// shape with the payload rules last, sent with the plain xAI headers, and the answer
    /// streamed through the media codec's ingress, created only after xAI answered.
    pub(crate) async fn serve_media(
        &self,
        attempt: &Attempt<'_>,
        request: &Request<'_>,
        streams: Streams<'_>,
        media: Media,
    ) -> Result<Upstream<XaiIngress>, ExecError> {
        let call = MediaCall {
            attempt,
            request,
            cfg: scoped(attempt.credential, attempt.cfg),
        };
        if matches!(media, Media::ChatDeferredCreate | Media::ChatDeferredRetrieve) {
            return self.serve_deferred_chat(&call, streams, media).await;
        }
        let (status, headers, body, ingress) = match media {
            Media::ImageGenerate | Media::ImageEdit => self.image_submit(&call, streams, media).await?,
            Media::Speech => self.speech(&call, streams).await?,
            Media::Transcription => self.transcribe(&call, streams).await?,
            Media::ImageRetrieve => self.image_poll(&call, streams).await?,
            Media::VideoContent => self.video_content(&call, streams).await?,
            media => self.video(&call, streams, media).await?,
        };
        Ok(Upstream {
            status,
            headers,
            body,
            ingress: XaiIngress::Media(ingress),
        })
    }

    /// A video job: create, edit and extend post the request; retrieve polls the job it names.
    async fn video(
        &self,
        call: &MediaCall<'_>,
        streams: Streams<'_>,
        media: Media,
    ) -> Result<(u16, HeaderMap, crate::types::Body, MediaIngress), ExecError> {
        let (upload, job) = media_exec::video_upload(
            call.request,
            xai_exec::DESTINATION,
            video::Dialect::Xai,
            streams.request,
        )?;
        // A poll is admitted against the job table before anything is sent: a job this caller did
        // not create through this process is refused, as on the buffered route. A create reserves
        // its place first, so a full table sends nothing.
        let caller = call.request.client.caller;
        let (admission, slot) = match (media, &job) {
            (Media::VideoRetrieve, Some(job)) => (Some(call.admit_job(&self.jobs, JobKind::Video, job)?), None),
            (Media::VideoCreate | Media::VideoEdit | Media::VideoExtend, _) => {
                let request = call.request.validated().view().document;
                let binding = JobBinding {
                    openai: video::for_openai(request).map_err(encoding)?,
                    ..call.binding()
                };
                let slot = self.jobs.reserve(caller, JobKind::Video, binding);
                (None, Some(slot.ok_or_else(|| jobs_full(JobKind::Video))?))
            }
            _ => (None, None),
        };
        let (method, path, phase) = match (media, &job) {
            (Media::VideoCreate, None) => (
                wreq::Method::POST,
                VIDEOS_GENERATIONS.to_owned(),
                video::Phase::Accepted,
            ),
            (Media::VideoEdit, _) => (wreq::Method::POST, VIDEOS_EDITS.to_owned(), video::Phase::Accepted),
            (Media::VideoExtend, _) => (wreq::Method::POST, VIDEOS_EXTENSIONS.to_owned(), video::Phase::Accepted),
            (Media::VideoRetrieve, Some(job)) => (
                wreq::Method::GET,
                format!("/videos/{}", path_escape(job)),
                video::Phase::Job,
            ),
            _ => return Err(encoding(codec::Error::Schema)),
        };
        // A poll sends no body; a POST is the request with the payload rules.
        let body = match upload {
            Some(upload) if method == wreq::Method::POST => Some(call.rules("openai", call.with_model(upload))?),
            _ => None,
        };
        let kind = if phase == video::Phase::Accepted {
            SendKind::JobCreate
        } else {
            SendKind::Regular
        };
        let upstream = self.media_send(call, method, &path, body, kind).await?;
        let polled = (phase == video::Phase::Job).then_some(job.as_deref()).flatten();
        let mut ingress = video::Ingress::new(
            streams.response,
            call.attempt.identity,
            video::Dialect::Xai,
            phase,
            polled,
            VIDEO_LIMIT,
            Box::new(JobLedger { slot, admission }),
        )
        .map_err(encoding)?;
        let request = call.request.validated().view().document;
        ingress.echo(streams.response, request).map_err(encoding)?;
        Ok((
            upstream.status,
            upstream.headers,
            upstream.body,
            MediaIngress::Video(Box::new(ingress)),
        ))
    }

    /// One media request on the chat base URL (speech: the compact base URL, as
    /// `xaiSpeechRequestURL` picks it) with the plain xAI headers. A non-2xx answer is the
    /// attempt's failure as `xaiStatusErr` reads it; an unknown voice (`xaiSpeechRequestError`)
    /// is the request's fault and neither rotates nor cools the credential.
    async fn media_send(
        &self,
        call: &MediaCall<'_>,
        method: wreq::Method,
        path: &str,
        body: Option<Vec<u8>>,
        kind: SendKind<'_>,
    ) -> Result<wire::Upstream, ExecError> {
        let credential = call.attempt.credential;
        let speech = kind == SendKind::Speech;
        let compact = speech || matches!(kind, SendKind::Transcription(_));
        let url = endpoint(&media_base_url(credential, compact), path);
        crate::endpoint_url::new_request(&url)?;
        if let Some(error) = crate::endpoint_url::transport_refusal(&url) {
            return Err(error);
        }
        let mut headers = call.headers(speech);
        if let SendKind::Transcription(content_type) = kind {
            headers.set("Content-Type", content_type);
        }
        let client = self.clients.for_credential(credential, call.cfg);
        let usage = call.request.client.usage;
        let capture = wire::Capture::on(
            usage.capture().clone(),
            credential,
            PROVIDER,
            &url,
            method.as_str(),
            headers.pairs(),
            body.as_deref().unwrap_or_default(),
        );
        let route = |_: &url::Url| {
            Ok(crate::proxy::Route {
                client: client.clone(),
                order: None,
            })
        };
        usage.round_trip_started();
        let upstream = match (kind, body) {
            (SendKind::JobCreate, Some(body)) => {
                crate::proxy::send_submission(&route, &url, headers, Bytes::from(body), usage).await
            }
            (_, body) => crate::proxy::send_request(&route, method, &url, headers, body.map(Bytes::from), None).await,
        };
        capture.sent(&upstream);
        let mut upstream = track_first_byte(upstream?, usage);
        if (200..300).contains(&upstream.status) {
            upstream.body = capture.stream(upstream.body);
            return Ok(upstream);
        }
        let (status, headers, data) = wire::read_error_body(upstream).await;
        capture.chunk(&data);
        let mut error = response::status_error(status, &data);
        let request_fault = speech && error.status == 404 && {
            let voice = speech_voice(call.request.validated().view().document).map_err(encoding)?;
            !speech_model_unavailable(&data, &parse_suffix(call.attempt.model).model_name, &voice)
        };
        if request_fault {
            // A request scope without upstream headers is the explicit marker
            // (classify::explicit_request_scoped); Go's xAI status errors carry none.
            error.scope = FailureScope::Request;
        } else {
            crate::upstream::attach_headers(&mut error, headers);
        }
        Err(error)
    }
}
