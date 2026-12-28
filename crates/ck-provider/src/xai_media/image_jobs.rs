//! Image submissions and the polls of deferred image jobs.

use super::*;

impl XaiExecutor {
    /// An image generation or edit; a deferred one answers with the job to poll.
    pub(super) async fn image_submit(
        &self,
        call: &MediaCall<'_>,
        streams: Streams<'_>,
        media: Media,
    ) -> Result<(u16, HeaderMap, crate::types::Body, MediaIngress), ExecError> {
        let upload = media_exec::images_upload(
            call.request,
            xai_exec::DESTINATION,
            images::Destination::Xai,
            streams.request,
        )?;
        let path = if media == Media::ImageEdit {
            IMAGES_EDITS
        } else {
            IMAGES_GENERATIONS
        };
        let deferred =
            media_exec::images_flag(call.request.validated().view().document, "deferred").map_err(encoding)?;
        let upload = call.rules("openai", call.with_model(upload))?;
        if deferred != (gj::get(&upload, "deferred").kind == gj::Kind::True) {
            return Err(ExecError::local(
                400,
                FailureScope::Request,
                "Image payload rules must not change deferred mode.",
            ));
        }
        // Reserve before sending so every accepted job has a place in the table.
        let slot = if deferred {
            let slot = self
                .jobs
                .reserve(call.request.client.caller, JobKind::Image, call.binding());
            Some(slot.ok_or_else(|| jobs_full(JobKind::Image))?)
        } else {
            None
        };
        let upstream = self
            .media_send(
                call,
                wreq::Method::POST,
                path,
                Some(upload),
                if deferred {
                    SendKind::JobCreate
                } else {
                    SendKind::Regular
                },
            )
            .await?;
        let ingress = match slot {
            Some(slot) => images::Ingress::deferred(
                streams.response,
                call.attempt.identity,
                images::Deferred::Accepted,
                None,
                media_exec::IMAGES_LIMIT,
                Box::new(JobLedger {
                    slot: Some(slot),
                    admission: None,
                }),
            ),
            None => images::Ingress::new(
                streams.response,
                call.attempt.identity,
                images::Wire::Xai,
                BodyMode::Buffered,
                media_exec::IMAGES_LIMIT,
            ),
        }
        .map_err(encoding)?;
        Ok((
            upstream.status,
            upstream.headers,
            upstream.body,
            MediaIngress::Images(Box::new(ingress)),
        ))
    }

    /// A poll of a deferred image job, admitted against the job table before anything is sent: a
    /// job this caller did not create through this process, or a video job, is refused. xAI
    /// answers 202 while the job runs and 200 with its images or its `error`.
    pub(super) async fn image_poll(
        &self,
        call: &MediaCall<'_>,
        streams: Streams<'_>,
    ) -> Result<(u16, HeaderMap, crate::types::Body, MediaIngress), ExecError> {
        let job = media_exec::image_job(call.request, xai_exec::DESTINATION)?;
        let admission = call.admit_job(&self.jobs, JobKind::Image, &job)?;
        let path = format!("/images/{}", path_escape(&job));
        if !call.request.can_resend() {
            return Err(ExecError::local(
                503,
                FailureScope::Request,
                "Image job credential is unavailable",
            ));
        }
        let upstream = self
            .media_send(call, wreq::Method::GET, &path, None, SendKind::Regular)
            .await?;
        let phase = if upstream.status == 202 {
            images::Deferred::Pending
        } else {
            images::Deferred::Polled
        };
        let ingress = images::Ingress::deferred(
            streams.response,
            call.attempt.identity,
            phase,
            Some(&job),
            media_exec::IMAGES_LIMIT,
            Box::new(JobLedger {
                slot: None,
                admission: Some(admission),
            }),
        )
        .map_err(encoding)?;
        Ok((
            upstream.status,
            upstream.headers,
            upstream.body,
            MediaIngress::Images(Box::new(ingress)),
        ))
    }
}
