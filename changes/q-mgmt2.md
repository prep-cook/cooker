Changed

- Management API 0.15 gives each ten-minute request window a UTC `start` instead of a local `time` label. Credential retry times use UTC too.
- Read `provider` and `updated_at` instead of `type` and `modtime` on credentials. Only runtime credentials have `created_at`.
- Multipart credential uploads return the first error if no file passes validation. A mixed result still returns 207 and includes a `code` for each refused file.
- Deleting one credential now waits for a refresh before checking the document hash, just like a batch deletion. Both return 409 `credential_busy` if the wait cannot finish.
