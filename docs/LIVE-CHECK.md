# Run the live check

Run the live check before tagging a release and after updating a server. It sends small, billable requests through the public client API to the server's configured accounts. Get an owner's approval before contacting live upstreams. The checker does not call management routes or change settings.

From the repository root, use Python 3.10 or later. Set `COOKER_API_KEY` to a client key that can use the models you want to check, or pass `--key-file` with the path to a private file containing only the key. Point `--url` at the running server. Use HTTPS for a remote server.

```sh
python3 -I tools/live_check.py --url http://127.0.0.1:8317
```

The checker prints each model's line as soon as its checks finish, then the details of failures and warnings. `n/a` means a feature was not applicable or the server explicitly refused it as unsupported. A missing or retired model fails. A model-family mismatch warns without failing. The last line shows how many requests were sent, including retries, and how many tokens the successful responses reported. Exit status `1` means at least one check failed. Fix failures and rerun before tagging. Failure details show the error message or unexpected answer. The checker redacts the client key, bearer tokens, email addresses and strings of 40 or more non-space characters. It limits each detail to 200 characters on one line. If a model is held after an earlier failure, the checker waits up to 65 seconds and retries once. If the hold persists, the checker marks the affected check `skipped`.

For a focused rerun, use `--models 'grok-*,gpt-*'` and `--only tools,compact`. Run `--help` for the check names. `--json out.json` writes the same results as structured data. With `--parallel` set to 2 through 4, the checker can check different models at once. Checks for the same model always run in sequence. `--cheap` checks at most one model per catalog owner and is not a substitute for the full run.

Add `--voice` to check Realtime models from the catalog. If the catalog lists an xAI model but no Grok voice model, the checker also considers `grok-voice-latest` when applying `--models` and `--cheap`. The checker does not probe video or embedding generation. To transcribe generated speech, it uses `grok-stt` if listed or a listed Gemini model that accepts audio. If the catalog has neither, the speech check reports `n/a`.

## Checks

Pass a check name or a group name to `--only`.

| Group | Checks |
| --- | --- |
| `chat` | `chat`, `chat-stream` |
| `responses` | `responses`, `responses-stream` |
| `messages` | `messages`, `messages-stream` |
| `gemini` | `gemini`, `gemini-stream` |
| `tools` | `tools`, `parallel-tools`, `tools-stream`, `messages-tools` |
| `effort-minimal` | `effort-minimal` |
| `schema` | `schema` |
| `vision` | `vision` |
| `replay` | `responses-replay`, `messages-replay` |
| `compact` | `compact-trigger`, `compact-endpoint` |
| `count` | `count` |
| `search` | `search` |
| `picture`, `speech`, `realtime` | `picture`, `speech`, `realtime` |

`tools-stream` checks a streamed Chat tool call and returns its result. `messages-tools` checks a streamed Messages tool call and sends the complete assistant content back with the tool result. Both report `n/a` if Claude answers without calling the tool, but fail on a broken or wrong call.

`effort-minimal` checks that Responses accepts a function tool with `minimal` reasoning effort. It reports `n/a` without sending a request if the model does not list `minimal`.
