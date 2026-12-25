//! xAI images, videos and speech, which `XaiExecutor::serve_media` runs under the execution
//! contract.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::credential::Credential;
use crate::exec::{Caller, ExecError, ExecRequest, FailureScope};
use crate::gostr::GoStr;
use crate::json as gj;
use bytes::Bytes;
use ck_config::Config;
use http::HeaderMap;

use crate::codec::audio;
use crate::codec::document::Document;
use crate::codec::images;
use crate::codec::video;
use crate::codec::{self, BodyMode, Media, RequestView};
use crate::thinking::parse_suffix;

use crate::media_exec::{self, MediaIngress};
use crate::openai_compat_http::{self as wire, GoHeaders};
use crate::types::{Attempt, Request, Streams, Upstream};
use crate::xai::{
    PROVIDER, XaiExecutor, capture_request, chat_base_url, compact_base_url, creds, endpoint, fail_if_canceled,
    path_escape, request_headers, scoped, track_first_byte,
};
use crate::xai_events::XaiIngress;
use crate::xai_exec;
use crate::xai_response::{self as response, text};

mod jobs;
use jobs::JobLedger;
pub(crate) use jobs::{Admission, jobs_full, unknown_job};
#[cfg(test)]
pub(crate) use jobs::{JOB_CAPACITY, Slot};
pub use jobs::{JobBinding, JobKind, VideoJobs};
mod image_jobs;
mod speech;
use speech::speech_model_unavailable;
mod media_call;
use media_call::MediaCall;
mod video_content;
pub(crate) use media_call::media_base_url;
#[path = "xai_deferred_contract.rs"]
mod deferred_chat;

const IMAGES_GENERATIONS: &str = "/images/generations";
const IMAGES_EDITS: &str = "/images/edits";
const VIDEOS_GENERATIONS: &str = "/videos/generations";
const VIDEOS_EDITS: &str = "/videos/edits";
const VIDEOS_EXTENSIONS: &str = "/videos/extensions";

/// The usage members accounting records from an image or video body: the charge, and every
/// token count the server's Responses usage reader records (xAI images and videos reference).
const BILLED: &[&str] = &[
    "usage.cost_in_usd_ticks",
    "usage.cost_in_nano_usd",
    "usage.prompt_tokens",
    "usage.input_tokens",
    "usage.completion_tokens",
    "usage.output_tokens",
    "usage.total_tokens",
    "usage.prompt_tokens_details.cached_tokens",
    "usage.input_tokens_details.cached_tokens",
    "usage.prompt_tokens_details.cache_write_tokens",
    "usage.prompt_tokens_details.cache_creation_tokens",
    "usage.input_tokens_details.cache_write_tokens",
    "usage.input_tokens_details.cache_creation_tokens",
    "usage.completion_tokens_details.reasoning_tokens",
    "usage.output_tokens_details.reasoning_tokens",
];

/// The limit of one video job body; the video itself is a separate download.
const VIDEO_LIMIT: u64 = 1 << 20;

/// The fence check of an xAI media request.
pub(crate) fn check(view: RequestView<'_>, media: Media) -> codec::Result<()> {
    match media {
        Media::ImageGenerate | Media::ImageEdit => media_exec::check_images(view, images::Destination::Xai),
        Media::ImageRetrieve => media_exec::check_image_retrieve(view),
        Media::Speech => media_exec::check_speech(view, audio::Destination::Xai),
        Media::ChatDeferredCreate | Media::ChatDeferredRetrieve => deferred_chat::check(view, media),
        media => match media_exec::video_action(media) {
            Some(action) => video::check_request(view.document, action, video::Dialect::Xai),
            None => Err(codec::Error::Unsupported),
        },
    }
}

/// Whether `body` reports a billed value: an integer, zero included, in one of [`BILLED`]. An
/// absent, null, non-integer or empty usage reports nothing, so it does not spend a job's charge.
pub(crate) fn reports_usage(body: &[u8]) -> bool {
    BILLED.iter().any(|path| {
        let value = gj::get(body, path);
        let raw = std::str::from_utf8(value.raw()).unwrap_or_default();
        value.kind == gj::Kind::Number && (raw.parse::<u64>().is_ok() || raw.parse::<i64>().is_ok())
    })
}

impl XaiExecutor {
    /// One request whose whole response body is read: captured, timed and canceled like
    /// every xAI call. `logged` is what the capture records as the body; without it the
    /// sent body, or an empty GET, is recorded.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send_buffered(
        &self,
        credential: &Credential,
        req: &ExecRequest,
        cfg: &Config,
        method: wreq::Method,
        url: &str,
        headers: GoHeaders,
        body: Option<Vec<u8>>,
        logged: Option<&[u8]>,
    ) -> Result<(u16, HeaderMap, Bytes), ExecError> {
        let client = self.clients.for_credential(credential, cfg);
        let route = |_: &url::Url| {
            Ok(crate::proxy::Route {
                client: client.clone(),
                order: None,
            })
        };
        let capture = capture_request(
            req,
            credential,
            method.as_str(),
            url,
            &headers,
            logged.unwrap_or_else(|| body.as_deref().unwrap_or_default()),
        );
        req.usage.round_trip_started();
        let send = crate::proxy::send_request(&route, method, url, headers, body.map(Bytes::from), None);
        let upstream = fail_if_canceled(&req.usage, send).await;
        capture.sent(&upstream);
        let upstream = track_first_byte(upstream?, &req.usage);
        let status = upstream.status;
        let headers = upstream.headers.clone();
        let data = fail_if_canceled(&req.usage, wire::read_all(upstream)).await;
        capture.read(&data);
        Ok((status, headers, data?))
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
        let cfg = scoped(attempt.credential, attempt.cfg);
        let call = MediaCall {
            attempt,
            request,
            cfg: cfg.as_ref(),
        };
        if matches!(media, Media::ChatDeferredCreate | Media::ChatDeferredRetrieve) {
            return self.serve_deferred_chat(&call, streams, media).await;
        }
        let (status, headers, body, ingress) = match media {
            Media::ImageGenerate | Media::ImageEdit => self.image_submit(&call, streams, media).await?,
            Media::Speech => self.speech(&call, streams).await?,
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
                let slot = self.jobs.reserve(caller, JobKind::Video, call.binding());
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
            _ => return Err(xai_exec::encoding(codec::Error::Schema)),
        };
        // A poll sends no body; a POST is the request with the payload rules.
        let body = match upload {
            Some(upload) if method == wreq::Method::POST => Some(call.rules("openai", call.with_model(upload))),
            _ => None,
        };
        let upstream = self.media_send(call, method, &path, body, false).await?;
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
        .map_err(xai_exec::encoding)?;
        let request = call.request.validated().view().document;
        ingress.echo(streams.response, request).map_err(xai_exec::encoding)?;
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
        speech: bool,
    ) -> Result<wire::Upstream, ExecError> {
        let credential = call.attempt.credential;
        let url = self.url(endpoint(&media_base_url(credential, speech), path));
        crate::xai_url::new_request(&url)?;
        if let Some(error) = crate::xai_url::transport_refusal(&url) {
            return Err(error);
        }
        let headers = call.headers(speech);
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
        let upstream = crate::proxy::send_request(&route, method, &url, headers, body.map(Bytes::from), None).await;
        capture.sent(&upstream);
        let mut upstream = track_first_byte(upstream?, usage);
        if (200..300).contains(&upstream.status) {
            upstream.body = capture.stream(upstream.body);
            return Ok(upstream);
        }
        let (status, headers, data) = wire::read_error_body(upstream).await;
        capture.chunk(&data);
        let mut error = response::status_error(status, &data);
        if speech && error.status == 404 && !speech_model_unavailable(&data) {
            // A request scope without upstream headers is the explicit marker
            // (classify::explicit_request_scoped); Go's xAI status errors carry none.
            error.scope = FailureScope::Request;
        } else {
            error.headers = Box::new(headers);
        }
        Err(error)
    }
}
