//! A finished video's bytes: the URL its poll names, the download and the poll's charge.

use super::*;

const PRIVATE_ADDRESS: &str = "xAI video response named an address on a private network";

/// The finished file's URL a job body names (`xaiVideoContentURLFromPayload`): an absolute http(s)
/// URL with a host. Without one the content request fails with 502.
fn content_url(polled: &[u8]) -> Result<String, ExecError> {
    let raw = text(&gj::get(polled, "video.url")).trim().to_owned();
    let message = if raw.is_empty() {
        "xAI video response did not include video.url"
    } else if !crate::xai::is_http_url(&raw) {
        "xAI video response included invalid video.url"
    } else {
        return Ok(raw);
    };
    Err(ExecError::local(502, FailureScope::Request, message))
}

impl XaiExecutor {
    /// A finished video's bytes: a poll of the job, admitted against
    /// the job table like any poll, names the file's URL, which is downloaded through this
    /// credential's HTTP client and proxy without its credentials. The poll's usage is the job's
    /// charge when the table finds the job uncharged, as a poll's is.
    pub(super) async fn video_content(
        &self,
        call: &MediaCall<'_>,
        streams: Streams<'_>,
    ) -> Result<(u16, HeaderMap, crate::types::Body, MediaIngress), ExecError> {
        let (_, job) = media_exec::video_upload(
            call.request,
            xai_exec::DESTINATION,
            video::Dialect::Xai,
            streams.request,
        )?;
        let job = job.ok_or_else(|| encoding(codec::Error::Schema))?;
        let admission = call.admit_job(&self.jobs, JobKind::Video, &job)?;
        let path = format!("/videos/{}", path_escape(&job));
        let polled = self
            .media_send(call, wreq::Method::GET, &path, None, SendKind::Regular)
            .await?;
        let polled = crate::proxy::read_all(polled.body, VIDEO_LIMIT as usize, true).await?;
        let mut content =
            video::content::Pending::new(streams.response, call.attempt.identity, &job).map_err(encoding)?;
        charge_content(streams.response, &mut content, &job, &polled, admission)?;
        let url = content_url(&polled)?;
        if !call.request.can_resend() {
            return Err(ExecError::local(
                503,
                FailureScope::Request,
                "Video job credential is unavailable",
            ));
        }
        let download = self.download_content(call, &url).await?;
        let (mime, length) = media_exec::entity(&download.headers);
        let ingress = content.start(streams.response, mime, length).map_err(encoding)?;
        Ok((
            download.status,
            download.headers,
            download.body,
            MediaIngress::VideoContent(Box::new(ingress)),
        ))
    }

    /// The file behind `url` through the credential's proxy; anything but a 2xx answer fails
    /// the request, and so does an address on a private network unless xAI's base URL is on one.
    async fn download_content(&self, call: &MediaCall<'_>, url: &str) -> Result<wire::Upstream, ExecError> {
        let credential = call.attempt.credential;
        let base = media_base_url(credential, false);
        let usage = call.request.client.usage;
        // `HTTPStatusFromErrorOr(err, http.StatusBadGateway)`: a failed download is a 502 unless
        // the error carries its own status.
        let download = self
            .clients
            .download(credential, call.cfg, &base, url, PRIVATE_ADDRESS)
            .await;
        let download = match download {
            Ok(download) => track_first_byte(download, usage),
            Err(error) if error.scope == FailureScope::Transport => {
                let message = String::from_utf8_lossy(&error.body).into_owned();
                return Err(ExecError::local(502, FailureScope::Request, message));
            }
            Err(error) => return Err(error),
        };
        if !(200..300).contains(&download.status) {
            let status = download.status;
            let body = crate::proxy::read_all(download.body, VIDEO_LIMIT as usize, true)
                .await
                .unwrap_or_default();
            let text = String::from_utf8_lossy(&body).trim().to_owned();
            let message = if text.is_empty() {
                let reason = http::StatusCode::from_u16(status)
                    .ok()
                    .and_then(|s| s.canonical_reason())
                    .unwrap_or("");
                format!("video content download failed: {status} {reason}")
            } else {
                format!("video content download failed: {text}")
            };
            return Err(ExecError::local(status, FailureScope::Request, message));
        }
        Ok(download)
    }
}

/// Publishes the usage the poll reported as the job's charge, if the job is still uncharged.
fn charge_content(
    response: &mut ck_stream::Writer,
    content: &mut video::content::Pending,
    job: &str,
    polled: &[u8],
    admission: Admission,
) -> Result<(), ExecError> {
    // A poll body the codec refuses still names the file; it reports no usage.
    let decoded = (|| {
        let phase = video::Phase::Job;
        let mut decoder = video::Decoder::new(response, video::Dialect::Xai, phase, Some(job), VIDEO_LIMIT)?;
        decoder.advance(response, polled)?;
        decoder.finish(response)
    })();
    if let Ok(decoded) = decoded {
        let mut ledger = JobLedger {
            slot: None,
            admission: Some(admission),
        };
        content
            .charge(response, &decoded, video::Dialect::Xai, &mut ledger)
            .map_err(encoding)?;
    }
    Ok(())
}
