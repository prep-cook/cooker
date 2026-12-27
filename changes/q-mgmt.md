Changed

- A log rotated at a time that the server's time zone skips is listed and cleared.
- `GET /admin/v0/logs` refuses an `after` that is not a whole number of seconds, 0 or more, with `400 invalid_query`, instead of answering every line.
- Editing, enabling or disabling a credential keeps the numbers of its document as written, and is no longer refused because the file changed since it was loaded.
- `use_siwc` takes a boolean, a string such as `"true"`, or `null`; numbers and other values are refused.
- A repeated key in `api-keys` no longer shows the `auth_index` of the entry that is used.
- Quota probe settings are read only as `header`, `tier_name`, `tier_id` and `display_name`; the second spellings are ignored.
- The application log lists and clears only the rotations cooker writes, and some older log markers may restart the read.
- Internal: test-only switches are left out of the server, credential keys are normalized in one place, and the code that rebuilt the Go program's number spellings is gone.
