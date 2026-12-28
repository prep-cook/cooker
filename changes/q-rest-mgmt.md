Changed

- Send configuration apply options in the query and request Kimi.ai sign-in with `provider: "kimi-ai"`.
- Probe and dashboard sign-in bodies reject unknown fields, including names with the wrong case.
- Credential deletions wait for token refreshes and recheck document hashes before committing.
- Oversized multipart uploads return 413. Log downloads no longer advertise byte ranges.
- Quota and failed sign-in diagnostics identify failures without copying upstream error bodies.
- Only the JSON boolean `true` enables Sign in with ChatGPT.
- Share paging, multipart parsing, credential reconciliation, and local error formatting; run log file operations on the blocking pool.
