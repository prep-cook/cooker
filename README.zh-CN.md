<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/img/logo-dark.svg">
  <img src="docs/img/logo.svg" alt="cooker" height="88">
</picture>

**AI 网关：一个地址和一个密钥，用于你自己的账号和 API 密钥。**

**[管理页演示](https://prep-cook.github.io/gnocchi/demo/)** / **[gnocchi](https://github.com/prep-cook/gnocchi)** / **[入门](docs/GETTING-STARTED.md)** / **[文档](docs/README.md)**

[English](README.md) / [繁體中文](README.zh-TW.md) / 简体中文

[功能](#功能) / [安装](#安装) / [连接工具](#连接工具) / [管理页](#管理页) / [贡献](#贡献)

</div>

> **已可使用，仍是 alpha 版。** cooker 已用真实的 Codex 和 Antigravity 账号，以及 OpenAI、Claude、Gemini、Meta 和 DeepSeek 的 API 密钥测试过。其他供应商只用模拟服务器测试过。之后的 alpha 版可能无法读取先前版本的数据。

cooker 接收来自编程工具和 SDK 的请求，选择一个可为该模型提供服务的账号或 API 密钥，并将请求发送给该供应商。它的管理页 [gnocchi](https://github.com/prep-cook/gnocchi) 展示 cooker 的运行情况，并用于更改其设置。cooker 以包含 gnocchi 的 Linux Docker 镜像形式运行，并将配置保存在 SQLite 中。

![gnocchi 的概览页，包含每个供应商的卡片和需要处理的账号列表](https://raw.githubusercontent.com/prep-cook/gnocchi/master/docs/img/overview.zh-CN.webp)

## 功能

- **客户端：** 支持 OpenAI、Anthropic 和 Gemini 协议，适用于 Claude Code、Codex CLI、Gemini CLI、OpenCode、Cursor 和 Zed 等工具。参见[客户端设置](docs/CLIENTS.md)。
- **账号：** 登录 Claude、Codex、Antigravity、GitHub Copilot、Kimi、xAI、Devin 或 Meta，或添加 Vertex AI。
- **额度：** 查看每个账号的剩余额度、Codex 的积分和重置次数，也可以发送一条请求来测试账号。
- **API 密钥：** Claude、Codex、Gemini、Vertex AI、xAI、Meta 和兼容 OpenAI 的服务。
- **客户端密钥：** 每个密钥都可以设置到期时间、token 或美元上限，或停用。参见[客户端密钥的限制](docs/CONFIGURATION.md#limits-of-a-client-key)。
- **路由：** 五种策略、会话粘性，以及账号达到限额后的冷却。参见[多个账号](docs/MULTI-ACCOUNT.md)。
- **模型：** 别名、排除模型，以及更改请求字段的规则。
- **管理：** gnocchi 管理页和 `/admin/v0` 下的[管理 API](docs/API.md)。
- **通行密钥：** 用指纹、面部或设备 PIN 登录管理页。参见[用通行密钥登录](docs/GETTING-STARTED.md#sign-in-with-a-passkey)。

## 安装

需要 Linux 5.14 或更高版本，以及 Docker。下载镜像：

```sh
docker pull ghcr.io/prep-cook/cooker:0.1.0-alpha.15
```

设置一个强管理页密码，并用命名卷保存数据，然后启动：

```sh
docker run -d --name cooker --stop-timeout 40 -p 127.0.0.1:8317:8317 \
  -v cooker-data:/data \
  --tmpfs /run/cooker-runtime:rw,noexec,nosuid,mode=0700,uid=10001,gid=10001 \
  -e CK_MANAGEMENT_PASSWORD='REPLACE-WITH-A-STRONG-PASSWORD' \
  ghcr.io/prep-cook/cooker:0.1.0-alpha.15
curl http://127.0.0.1:8317/healthz
```

在添加客户端密钥之前，请将端口保持在 `127.0.0.1` 上：没有客户端密钥时，任何能访问该端口的人都可以使用你的账号。[安装 cooker](docs/INSTALL.md) 介绍了卷、请求记录以及不使用 Docker 的构建。在移动数据卷之前，请阅读[备份与恢复](docs/BACKUP-RESTORE.md)。

## 连接工具

1. 打开 <http://127.0.0.1:8317/management.html> 并使用密码登录。
2. 添加账号或 API 密钥。
3. 添加客户端密钥，再打开旁边的工具设置。

对于 Claude Code，结果为：

```sh
export ANTHROPIC_BASE_URL=http://127.0.0.1:8317
export ANTHROPIC_AUTH_TOKEN=PASTE-YOUR-CLIENT-KEY
claude
```

通过 cooker 使用订阅之前，请查看每个供应商的条款。

## 管理页

[gnocchi](https://github.com/prep-cook/gnocchi) 是一个单独的项目。它通过同一地址上的管理 API 读取 cooker 的状态并修改其设置。可在[演示](https://prep-cook.github.io/gnocchi/demo/)中试用：它使用虚构数据运行，不需要服务器。

登录账号、添加 API 密钥，以及停用一个账号：

![gnocchi 的账号页，账号和 API 密钥按供应商分组](https://raw.githubusercontent.com/prep-cook/gnocchi/master/docs/img/accounts.zh-CN.webp)

![Codex 账号的详细资料，显示各项额度、积分和可用的重置次数](https://raw.githubusercontent.com/prep-cook/gnocchi/master/docs/img/account.zh-CN.webp)

按时间和供应商对比请求和失败情况：

![gnocchi 的用量页，包含请求和失败情况的图表](https://raw.githubusercontent.com/prep-cook/gnocchi/master/docs/img/usage.zh-CN.webp)

它也能在手机上使用：

![手机上的 gnocchi：账号、用量和设置](https://raw.githubusercontent.com/prep-cook/gnocchi/master/docs/img/phone.zh-CN.webp)

图片展示的是最新版 gnocchi。镜像包含 [`dashboard.lock`](dashboard.lock) 中指定的版本，该版本可能较旧。

## 贡献

从 `master` 建立分支，再向它发起 Pull Request。请先阅读[开发原则](docs/PRINCIPLES.md)和 [CONTRIBUTING.md](CONTRIBUTING.md)。请在 [gnocchi 的 issue 跟踪器](https://github.com/prep-cook/gnocchi/issues) 中报告管理页的问题，并按照 [SECURITY.md](SECURITY.md) 所述报告安全问题。

## 许可证

GNU AGPL 3.0 或更高版本，参见 [LICENSE](LICENSE)。[NOTICE](NOTICE) 和 [LICENSE-MIT](LICENSE-MIT) 涵盖 cooker 所衍生、以 MIT 许可的代码。
