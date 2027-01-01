<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/img/logo-dark.svg">
  <img src="docs/img/logo.svg" alt="cooker" height="88">
</picture>

**An AI gateway: one address and one key for your own accounts and API keys.**

**[Dashboard demo](https://prep-cook.github.io/gnocchi/demo/)** / **[gnocchi](https://github.com/prep-cook/gnocchi)** / **[Getting started](docs/GETTING-STARTED.md)** / **[Documentation](docs/README.md)**

English / [繁體中文](README.zh-TW.md) / [简体中文](README.zh-CN.md)

[Features](#features) / [Install](#install) / [Connect a tool](#connect-a-tool) / [Dashboard](#dashboard) / [Contribute](#contribute)

</div>

> **Ready to use, still alpha.** cooker is tested with real Codex and Antigravity accounts and with API keys of OpenAI, Claude, Gemini, Meta and DeepSeek. The other providers are tested only against simulated servers. A later alpha may not read the data of an earlier one.

cooker receives requests from coding tools and SDKs, picks an account or API key that can serve the model, and sends the request to that provider. Its dashboard, [gnocchi](https://github.com/prep-cook/gnocchi), shows what cooker does and changes its settings. cooker runs as a Linux Docker image that includes gnocchi, and keeps its configuration in SQLite.

![gnocchi's Overview page with a card per provider and a list of accounts that need handling](https://raw.githubusercontent.com/prep-cook/gnocchi/master/docs/img/overview.webp)

## Features

- **Clients:** the OpenAI, Anthropic and Gemini protocols, for tools such as Claude Code, Codex CLI, Gemini CLI, OpenCode, Cursor and Zed. See [client setup](docs/CLIENTS.md).
- **Accounts:** sign in to Claude, Codex, Antigravity, GitHub Copilot, Kimi, xAI, Devin or Meta, or add Vertex AI.
- **Quota:** what each account has left, Codex credits and resets, and a test request for one account.
- **API keys:** Claude, Codex, Gemini, Vertex AI, xAI, Meta and OpenAI-compatible services.
- **Client keys:** an expiry, a limit in tokens or US dollars, and an off switch for each key. See [limits of a client key](docs/CONFIGURATION.md#limits-of-a-client-key).
- **Routing:** five strategies, session affinity, and a cooldown for accounts that reach a limit. See [several accounts](docs/MULTI-ACCOUNT.md).
- **Models:** aliases, excluded models, and rules that change fields of a request.
- **Management:** the gnocchi dashboard and a [management API](docs/API.md) under `/admin/v0`.
- **Passkeys:** sign in to the dashboard with a fingerprint, a face or a device PIN. See [signing in with a passkey](docs/GETTING-STARTED.md#sign-in-with-a-passkey).

## Install

You need Linux 5.14 or newer and Docker. Get the image:

```sh
docker pull ghcr.io/prep-cook/cooker:0.1.0-alpha.13
```

Start it with a strong dashboard password and a named volume for its data:

```sh
docker run -d --name cooker --stop-timeout 40 -p 127.0.0.1:8317:8317 \
  -v cooker-data:/data \
  --tmpfs /run/cooker-runtime:rw,noexec,nosuid,mode=0700,uid=10001,gid=10001 \
  -e CK_MANAGEMENT_PASSWORD='REPLACE-WITH-A-STRONG-PASSWORD' \
  ghcr.io/prep-cook/cooker:0.1.0-alpha.13
curl http://127.0.0.1:8317/healthz
```

Keep the port on `127.0.0.1` until you have added a client key: without one, anyone who can reach the port can use your accounts. [Installing cooker](docs/INSTALL.md) covers the volume, request records and a build without Docker. Read [Back up and restore](docs/BACKUP-RESTORE.md) before you move the data volume.

## Connect a tool

1. Open <http://127.0.0.1:8317/management.html> and sign in with the password.
2. Add an account or an API key.
3. Add a client key, then open the tool setup beside it.

For Claude Code, the result is:

```sh
export ANTHROPIC_BASE_URL=http://127.0.0.1:8317
export ANTHROPIC_AUTH_TOKEN=PASTE-YOUR-CLIENT-KEY
claude
```

Check each provider's terms before you use a subscription through cooker.

## Dashboard

[gnocchi](https://github.com/prep-cook/gnocchi) is a separate project. It reads and changes cooker through the management API, on the same address. Try it in the [demo](https://prep-cook.github.io/gnocchi/demo/), which runs with made-up data and needs no server.

Sign in to accounts, add API keys, and switch an account off:

![gnocchi's Accounts page with accounts and API keys grouped by provider](https://raw.githubusercontent.com/prep-cook/gnocchi/master/docs/img/accounts.webp)

![Details of a Codex account with its limits, credits and usage resets](https://raw.githubusercontent.com/prep-cook/gnocchi/master/docs/img/account.webp)

Compare requests and failures over time and by provider:

![gnocchi's Usage page with a chart of requests and failures](https://raw.githubusercontent.com/prep-cook/gnocchi/master/docs/img/usage.webp)

It also works on a phone:

![gnocchi on a phone: accounts, usage and settings](https://raw.githubusercontent.com/prep-cook/gnocchi/master/docs/img/phone.webp)

The pictures show the newest gnocchi. An image contains the version named in [`dashboard.lock`](dashboard.lock), which can be older.

## Contribute

Branch from `master` and open a pull request against it. Read the [development principles](docs/PRINCIPLES.md) and [CONTRIBUTING.md](CONTRIBUTING.md) first. Report problems of the dashboard in [gnocchi's issues](https://github.com/prep-cook/gnocchi/issues), and security problems as [SECURITY.md](SECURITY.md) describes.

## License

GNU AGPL 3.0 or later, see [LICENSE](LICENSE). [NOTICE](NOTICE) and [LICENSE-MIT](LICENSE-MIT) cover the MIT-licensed code cooker derives from.
