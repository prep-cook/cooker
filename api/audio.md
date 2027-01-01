# Audio API

## Transcribe audio

`POST /v1/audio/transcriptions` accepts `multipart/form-data` and uses xAI accounts or API keys. Use a cooker client key if the server requires authentication.

| Field | Meaning |
| --- | --- |
| `file` | Required audio file. The upload keeps the file's media type and strips directory names from its filename. |
| `model` | Required. `grok-stt`, `whisper-1`, `gpt-4o-transcribe` and `gpt-4o-mini-transcribe` all select `grok-stt`. |
| `language` | Optional language code, such as `en`. Omit it to send no language hint. |
| `response_format` | `json` (default), `text` or `verbose_json`. The route rejects `srt` and `vtt`. |
| `timestamp_granularities[]` | Optional, repeatable `word` or `segment`. `verbose_json` includes word timestamps by default or if the request includes `word`. It always returns an empty `segments` array. |
| `prompt`, `temperature`, `stream` | The route accepts but does not forward `prompt`, `temperature` or `stream=false`. It rejects `stream=true`. |

`json` returns `text` and a `usage` object with `type: "duration"` and `seconds` rounded up to a whole second. `text` returns the transcript as UTF-8 plain text. `verbose_json` returns `task: "transcribe"`, `language`, `duration` in seconds, `text`, `words` and `segments`. Each word has `word`, `start` and `end`, with times in seconds.

The full multipart request has the same 64 MiB limit as image edits. A smaller `server.max-request-body-bytes` takes precedence. Oversized requests return 413; missing required fields or unsupported options return 400.
