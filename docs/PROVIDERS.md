# Providers and models

Reference for provider API keys, the models of accounts, error rules and payload rules. These settings are part of the [configuration](CONFIGURATION.md), in the YAML shape described there.

## api-keys

Provider API keys, as opposed to account sign-ins, are grouped by provider under `api-keys`: `claude`, `codex`, `gemini`, `interactions` (Gemini keys used through the Interactions API), `vertex`, `xai`, `meta` and `openai-compatibility` for any service that speaks the OpenAI API. The dashboard's Accounts page edits them. An OpenAI-compatible service, for example:

```yaml
api-keys:
  openai-compatibility:
    - name: openrouter
      base-url: "https://openrouter.ai/api/v1"
      keys:
        - api-key: "sk-or-..."
      models:
        - name: "moonshotai/kimi-k2"
          alias: "kimi-k2"
```

Every provider takes its keys as a `keys` list, also for a single key. An `api-key` written directly in the entry is refused with `keys must be a list`. For Claude and Gemini, for example:

```yaml
api-keys:
  claude:
    - keys:
        - api-key: "sk-ant-..."
  gemini:
    - keys:
        - api-key: "AIza..."
```

`base-url`, `models` and the other settings that the keys share belong in the entry, beside `keys`.

For `base-url`, use the address before `/v1/messages` for `claude` and before `/v1beta` for `gemini` and `interactions`; keep the version path for `codex`, `xai`, `meta` and `openai-compatibility`; see [Vertex routing](#vertex-partner-models) for `vertex`.

For a `claude` key, translated requests without an output limit use the configured or catalog limit for that model. With no known limit, an Anthropic-compatible endpoint decides whether to accept the request without `max_tokens`. Anthropic's own endpoint still requires a limit.

Claude keys send token counts from Messages, Responses and Gemini clients to `<base-url>/v1/messages/count_tokens`. On an Anthropic-compatible endpoint, 404, 405 and 501 mean the account has no counting endpoint. Other errors retain their upstream status. Counting neither charges the client key nor cools the upstream key. A count that finds the account suspended still takes it out of use.

`disabled: true` on an entry of any provider switches it off: its keys serve no new request, and a model that only they served leaves the model list. Requests already running finish.

The Interactions client route (`/v1beta/interactions`) returns 501.

A `codex` or `xai` entry needs a `base-url`; without one its keys are not used. A `meta` key defaults to `https://api.meta.ai/v1`.

The proxy reads each `claude`, `codex`, `gemini` or `meta` API key's model list in the background, unless the entry has a `models` list. It uses the built-in list until a read succeeds and keeps the last good list after a failure. `excluded-models`, prefixes and aliases still apply.

At the official Meta address, the proxy lists and routes the built-in models named in the key's list, plus new chat models. At an address of your own it reads the list there:

| Entry | Path appended to `base-url` |
| --- | --- |
| `claude` | `/v1/models` |
| `codex`, `meta` | `/models` |
| `gemini` | `/v1beta/models` |

It then lists and routes what the address returns, except voice and embedding models and image models it cannot serve. Known IDs keep their catalogue capabilities. DeepSeek has no list below its Anthropic address; there the proxy reads `https://api.deepseek.com/models`. If an address has no list, name its models in the entry.

xAI accounts and API keys serve text to speech (`grok-tts`) on `/v1/audio/speech` and [transcription](../api/audio.md) (`grok-stt`) on `/v1/audio/transcriptions`. Transcription sends a multipart request upstream; JSON payload rules do not apply.

A finished xAI video is downloaded from the address that xAI names. The download fails with 502 when that address, or one it redirects to, is on a private network, unless the `base-url` is on a private network too; through a proxy, only an address written as an IP address or as `localhost` is checked.

### Fields of an entry

An entry holds what its keys share. For a field marked "both", a key in `keys` can set its own value, which wins. Two providers accept less, and refuse the rest as unknown settings:

- `openai-compatibility`: a key takes only `api-key`, `weight` and `proxy-url`. The entry has no `proxy-url`; every other field marked "both" goes in the entry only.
- `vertex`: neither the entry nor a key takes `request-scoped-errors`.

| Field | Where | What it does |
|---|---|---|
| `name` | entry | The entry's name, which `routing.providers` and `load-balancers` select it by. |
| `base-url` | entry | The upstream address. |
| `disabled` | entry | `true` switches the entry off. |
| `api-key` | key | The upstream key. |
| `weight` | key | The key's share under `weighted-round-robin`. |
| `priority` | both | Higher is tried first. `0` when unset. |
| `prefix` | both | Models are also listed as `<prefix>/<model>`, and only so with `routing.force-model-prefix`. |
| `proxy-url` | both | The outbound proxy, instead of `requests.proxy-url`. |
| `headers` | both | Extra request headers. |
| `models` | both | The models served, as below. |
| `excluded-models` | both | `*` patterns of models not served. Not on `openai-compatibility`. |
| `disable-cooling`, `request-retry` | both | As the settings of the same name under `routing`, for this entry. |
| `request-scoped-errors` | both | [Error rules](#error-rules), for this entry. |
| `support-prompt-cache-key` | `openai-compatibility` entry | Sends `prompt_cache_key` to the service. |
| `native-continuation` | `openai-compatibility` or `xai` entry | `false` turns [native continuation](CONFIGURATION.md#responses) off. |
| `websockets` | `codex`, `xai` key | `true` allows the upstream WebSocket. |
| `alpha-search` | `codex` key | `true` offers the key to the Codex alpha search route. |
| `disable-codex-cloaking` | `codex` key | Instead of `upstream.codex.disable-codex-cloaking` for this key: `true` sends its requests without the Codex client disguise. |
| `cloak.mode` | `claude` key | `auto` (default), `always` or `never`: whether requests are shaped as Claude Code requests. |
| `cloak.strict-mode` | `claude` key | `true` does not forward the client's system prompt on a shaped request. |
| `cloak.sensitive-words` | `claude` key | Words to obfuscate in the system prompt and messages of a shaped request. |
| `cloak.cache-user-id` | `claude` key | `true` reuses one made-up user ID for the key. |
| `fingerprint-profile` | `claude` key | `claude-code-cli` uses the Claude Code CLI request profile. |
| `rebuild-mid-system-message` | `claude` key | `true` rewrites system messages in the middle of a conversation. |
| `native-tool-search` | `claude` key | `true` declares that the upstream supports Anthropic tool search. |

Gemini models that support [Google Search](https://ai.google.dev/gemini-api/docs/google-search) accept hosted web search from Responses, Chat and Messages clients. This works with Gemini API keys, Vertex and the AI Studio relay. cooker sends `googleSearch` to `generateContent` and `google_search` to the Gemini Interactions API.

Google Search needs a paid Gemini plan: with a free key Google answers such a request with 429. It cannot enforce domain lists or cached-only search, so cooker omits search for those requests, and it leaves out location and search context size. A request that also declares functions keeps its functions and goes without search.

For hosted web search on an Anthropic-compatible endpoint, set `native-tool-search: true` on the Claude key. The model must also support web search. DeepSeek's own address needs no setting. Claude models on Vertex use the Vertex Chat relay, which does not translate hosted web search.

A `models` entry has these fields.

| Field | What it does |
|---|---|
| `name`, `alias` | The upstream model and the name clients use for it. |
| `display-name` | The name shown in model lists. |
| `max-context-length` | The context length shown in model lists. Not on `vertex`. |
| `force-mapping` | `true` makes answers name the alias instead of the upstream model. |
| `is-compat` | `true` marks a third-party model behind the protocol, which changes how thinking is translated. Not on `vertex`. |
| `thinking.min`, `.max`, `.zero-allowed`, `.dynamic-allowed`, `.levels`, `.disable-type` | The reasoning budget or levels the model accepts. |
| `support-configuration-update` | `codex`, `xai` and `meta`: the model accepts a configuration update item. |
| `image` | `openai-compatibility`: an image generation model. |
| `input-modalities`, `output-modalities` | `openai-compatibility`: what the model reads and writes. |
| `use-max-completion-tokens` | `openai-compatibility`: sends the limit as `max_completion_tokens`. |

### Vertex partner models

Vertex partner and open models (MaaS) are named `<publisher>/<model>`, such as `deepseek-ai/deepseek-v4.1-flash-maas`, or `publishers/<publisher>/models/<model>`. They go to Vertex's OpenAI-compatible `endpoints/openapi` route as Chat Completions requests, for every client format; the upstream model is `<publisher>/<model>`. Two setups reach the route:

- A `vertex` API-key entry whose `models` list names a partner model, with a third-party relay `base-url`. The request goes to `<base-url>/v1/endpoints/openapi/chat/completions` with `Authorization: Bearer <key>`. A base that already names a version segment (`/v1/`, `/v1beta1/` or a last segment such as `v1`) gets only `/endpoints/openapi` appended. A base that already ends in `/endpoints/openapi` is used as given. A base that names `projects/<project>/locations/<location>` gets `/endpoints/openapi` appended, and a base that contains `/publishers/` is cut there before `/endpoints/openapi` is appended. On Google's own hosts (no `base-url`, or an `aiplatform.googleapis.com` one) the key is not sent and the route answers 400, because those hosts need a service account. A `base-url` that Go's URL parser rejects, such as one with a percent-escaped host like `https://%61iplatform.googleapis.com`, answers 500 without sending a request. The same happens for a `base-url` that Go parses without a host, such as `https:relay.example` or `https:///v1`, or without an `http` or `https` scheme, such as `relay.example`. The same applies to a service account's `base_url`, after its token exchange.
- A Vertex service-account file with `"openapi": true`, which sends the catalog's Gemini models as `google/<model>`; Imagen models are excepted, and `"openapi": false` turns the route off. It calls `https://<location>-aiplatform.googleapis.com/v1/projects/<project>/locations/<location>/endpoints/openapi/chat/completions` (`global` uses `aiplatform.googleapis.com`) with a fresh access token; a file's `openapi_location` overrides the location. A file `base_url` takes the place of that scheme and host and may carry a path: the version segment and the project route are appended to it under the same rules as above. Any Vertex auth file (not only a service-account one, and whatever its `openapi` setting) lists, besides the Vertex catalog, the models named in its `openapi_models` (a list, or a comma-separated string) or `models` (names, or `{name, alias}` entries), and the targets of the `oauth.model-alias.vertex` aliases. A listed partner model takes the `endpoints/openapi` route unless the file sets `"openapi": false`, in which case it goes to the native `generateContent` route. As with every OAuth alias, an alias without `fork: true` replaces its target in the model list, so clients select the model by the alias name.

A `models` entry with an `alias` sets a per-file model alias in any auth file, the same way `model_aliases` does. `models` takes precedence when both are present.

A `codex` API-key group with `base-url: https://api.openai.com/v1` supports token counting for Responses, Messages and Gemini clients. Codex sign-ins and other Codex base URLs do not count. If both a sign-in and an eligible key serve the model, the key handles the count.

## Quota of signed-in accounts

With `oauth.auto-quota` on (the default), cooker reads quota in the background for Antigravity, xAI, Kimi and Kimi AI accounts. An upstream response, including a 429, can start a read. Cooker skips it if a read is underway or less than 15 minutes have passed since the last attempt. It does not poll idle accounts and runs at most four reads at a time. Reads do not count as inference or change cooldowns. After a failure, the same interval applies and the last good result stays available.

The built-in readers use fixed provider hosts through the account's proxy, with a 1 MiB body limit and a 15-second timeout per request. Antigravity asks for the project and tier, then checks the daily quota host and falls back to the main host when Gemini buckets are missing. xAI reads credits, billing and the subscription tier. Kimi uses its sign-in domain's usage endpoint. A usable declared `quota_probe` takes precedence. See [Probes and quota](API.md#probes-and-quota) for manual reads and the result format.

## Models of account sign-ins

These settings are under `oauth` and apply to account sign-ins, not to API keys. Each is a map keyed by provider, such as `claude`, `codex`, `vertex` or `kimi`.

For a Codex (`codex`) or xAI (`xai`) sign-in, the proxy reads the account's model list in the background at startup, at sign-in and every three hours. After a failure, it retries once a minute up to three times before returning to the three-hour interval. It uses the built-in list until the first successful read. A failed, empty or unreadable response leaves the last good list in use. The proxy applies exclusions and aliases to each account's list and routes requests only to accounts that serve the requested model.

- Codex: `GET https://chatgpt.com/backend-api/codex/models?client_version=99.99.99` includes models that require a newer client than the version in the user agent. The request headers stay the same. The proxy keeps named built-ins and adds new models marked `list`. The account's plan still determines which `gpt-image-*` models it serves.
- xAI: the proxy combines `GET https://api.x.ai/v1/models` and `GET https://cli-chat-proxy.grok.com/v1/models`. The proxy registers main IDs from either list. It accepts provider aliases without listing them and sends the main ID upstream. Listed models and operator aliases take precedence. The proxy keeps `grok-tts`, `grok-voice-tts-1.0` and `grok-imagine-image-quality` even though neither endpoint lists them.

Both providers use the account's proxy. With a custom `base_url`, the proxy asks only that address for `/models`.

The proxy also reads the list for a Meta sign-in when the account has a minted key for `https://api.meta.ai/v1` and no `models` override.

A GitHub Copilot account (`copilot`) can sign in from the dashboard's API, the TUI or `cooker --copilot-login`. Its token is renewed five minutes before it expires, and an account whose GitHub token is refused has to sign in again.

Use `GET /v1/models` to find Copilot models. Their names start with `copilot/`, for example `copilot/gemini-4-argon`, `copilot/gpt-5.3-codex` and `copilot/claude-sonnet-5`. Use the full names in `oauth.model-alias.copilot` and `oauth.excluded-models.copilot`.

The proxy reads each account's `/models` at startup or sign-in and every three hours. Until the first successful read, it uses the bundled list. A successful read limits that account to supported models that its policy and picker allow. An empty list means the account serves no models. A failed read leaves the last list in use until the next refresh. The proxy skips malformed entries and rejects lists larger than 8 MiB or 512 entries.

All client protocols can use Copilot's Chat Completions, Responses and Messages models. The proxy prefers the client's own protocol when the model offers it. Otherwise it selects the first available endpoint in this order: Responses, Chat Completions, Messages. It selects the nearest supported reasoning level. For a stored Responses continuation, the proxy resends the earlier turn rather than asking Copilot to retrieve it. Token counting and compaction are unavailable.

```yaml
oauth:
  model-alias:
    claude:
      - {name: claude-sonnet-5, alias: sonnet, fork: true}
  excluded-models:
    codex: ["*-mini"]
```

| Setting | What it does |
|---|---|
| `model-alias.<provider>[]` | `name` is the upstream model, `alias` the name clients use. Without `fork: true` the alias replaces the name in the model list. `display-name` and `force-mapping` work as in a `models` entry. |
| `excluded-models.<provider>` | `*` patterns of models not listed or served. A credential's own `excluded_models` replaces the list. |
| `request-scoped-errors.<provider>` | [Error rules](#error-rules). |

## Error rules

A rule in `request-scoped-errors` decides what an upstream error does. It needs a `status`, an `action` and at least one of `match` (substrings of the error body) or `match-regex` (regular expressions). The first matching rule applies.

| `action` | Tries another credential | Cools this one down |
|---|---|---|
| `stop` | no | no |
| `stop-and-cooldown` | no | yes |
| `continue` | yes | no |
| `continue-and-cooldown` | yes | yes |

A credential's own `request_scoped_errors` rules, or those of its `api-keys` entry, take precedence over `oauth.request-scoped-errors`. When a credential file contains a malformed rule, cooker logs its index and keeps the valid rules in order.

### Optional preset: fail over only on 429

This commented preset keeps 429 cooldown and failover for Claude and Codex OAuth accounts. For the listed non-429 statuses it stops ordinary failover after a failed attempt without adding a cooldown. Credential-preparation failures can still cause another attempt. Unlisted statuses keep normal handling. The preset applies only to OAuth accounts and leaves plan limits and provider checks unchanged. A credential's own `request_scoped_errors` rules take precedence.

Uncomment the block to use it. `(?s).*` matches any body, including an empty one. Rules need a body matcher; status alone does not match.

```yaml
# oauth:
#   request-scoped-errors:
#     claude: &plan-limits-only
#       - {status: 429, match-regex: ["(?s).*"], action: continue-and-cooldown}
#       - {status: 400, match-regex: ["(?s).*"], action: stop}
#       - {status: 401, match-regex: ["(?s).*"], action: stop}
#       - {status: 402, match-regex: ["(?s).*"], action: stop}
#       - {status: 403, match-regex: ["(?s).*"], action: stop}
#       - {status: 404, match-regex: ["(?s).*"], action: stop}
#       - {status: 408, match-regex: ["(?s).*"], action: stop}
#       - {status: 500, match-regex: ["(?s).*"], action: stop}
#       - {status: 502, match-regex: ["(?s).*"], action: stop}
#       - {status: 503, match-regex: ["(?s).*"], action: stop}
#       - {status: 504, match-regex: ["(?s).*"], action: stop}
#     codex: *plan-limits-only
```

## Payload rules

`requests.payload` changes fields of the request sent upstream. It has five lists of rules:

| List | What a rule does |
|---|---|
| `default` | Sets a field that the client's request does not have. The first rule that sets a field wins. |
| `default-raw` | As `default`, with the value written as raw JSON. |
| `override` | Sets a field. The last rule wins. |
| `override-raw` | As `override`, with the value written as raw JSON. |
| `filter` | Deletes fields. |

A rule has `models` and `params`. `params` maps a JSON path to a value; in `filter` it is a list of paths. A `models` entry matches when all its conditions hold:

| Condition | Meaning |
|---|---|
| `name` | A `*` pattern over the upstream model or the model the client named. Required. |
| `protocol`, `from-protocol` | The protocol sent upstream, and the client's protocol. |
| `headers` | Client request headers, by `*` pattern. |
| `match`, `not-match` | Fields that equal, or do not equal, a value. |
| `exist`, `not-exist` | Paths that are present and not null, or absent. |

Protocol selectors are case-insensitive. The names are `openai` (Chat Completions
and some Images routes), `responses` (Responses), `claude`, `gemini`, `interactions`, `codex`,
`antigravity`, `devin` and `meta`. Use `openai-image` for the client protocol on
Codex Images routes and `openai-speech` for the client protocol on xAI speech
routes. Both selectors also accept `response`, `openai-response` and
`openai-responses` for Responses.

Use plain keys and indexes, with `\` to escape path separators. Rules also
support wildcards and simple `#(query)` array selectors. Unsupported paths and
invalid JSON strings in raw rules cause configuration validation to fail at the
reported JSON pointer. Raw rules also accept non-string values such as numbers,
booleans, objects and arrays.

In untyped rule values, YAML reads `1_000`, numbers with leading zeros such as `0100`, and unquoted dates such as `2001-1-2` as text. Write `1000` for a number.

```yaml
requests:
  payload:
    override:
      - models: [{name: "gpt-*"}]
        params: {reasoning.effort: high}
```
