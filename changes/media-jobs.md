Fixed

- cooker avoids duplicating xAI video and deferred image jobs when a submission may have succeeded. Upstream rejections and connection failures before submission still allow retries; a gateway timeout (504, 524) does not.
- xAI video content requests charge reported job usage once, even if the file download fails.
- xAI rejects image payload rules that change deferred mode before sending the request.
- Manual credential refreshes finish saving rotated tokens even if the admin request disconnects.
- Devin no longer treats an omitted plan status as a report of exhausted quota.
