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

> **开发中。** cooker 尚未通过最终验收，其镜像和发布版本均未发布。下面的命令从源代码构建镜像。

cooker 接收来自编程工具和 SDK 的请求，选择一个可为该模型提供服务的账号或 API 密钥，并将请求发送给该供应商。它的管理页 [gnocchi](https://github.com/prep-cook/gnocchi) 展示 cooker 的运行情况，并用于更改其设置。cooker 以包含 gnocchi 的 Linux Docker 镜像形式运行，并将配置保存在 SQLite 中。

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/prep-cook/gnocchi/master/docs/img/together-dark.webp">
  <img src="https://raw.githubusercontent.com/prep-cook/gnocchi/master/docs/img/together.webp" alt="编程工具向 cooker 发送请求，cooker 将其发送给供应商，gnocchi 在浏览器中管理 cooker">
</picture>

## 功能

- **客户端：** 支持 OpenAI、Anthropic 和 Gemini 协议，适用于 Claude Code、Codex CLI、Gemini CLI、OpenCode、Cursor 和 Zed 等工具。参见[客户端设置](docs/CLIENTS.md)。
- **账号：** 登录 Claude、Codex、Antigravity、Kimi、xAI、Devin 或 Meta，或添加 Vertex AI。
- **API 密钥：** Claude、Codex、Gemini、Vertex AI、xAI 和兼容 OpenAI 的服务。
- **路由：** 五种策略、会话粘性，以及账号达到限额后的冷却。参见[多个账号](docs/MULTI-ACCOUNT.md)。
- **模型：** 别名、排除模型，以及更改请求字段的规则。
- **管理：** gnocchi 管理页和 `/admin/v0` 下的[管理 API](docs/API.md)。

## 安装

需要带 Buildx 的 Docker。构建镜像，并准备一个镜像用户可写入的数据目录：

```sh
docker buildx build --load -t cooker:local .
mkdir -m 700 -p data data/observations
sudo chown -R 10001:10001 data
```

使用强管理页密码启动它：

```sh
docker run -d --name cooker -p 127.0.0.1:8317:8317 \
  -v "$PWD/data:/data" \
  --tmpfs /run/cooker-runtime:rw,noexec,nosuid,mode=0700,uid=10001,gid=10001 \
  -e CK_MANAGEMENT_PASSWORD='REPLACE-WITH-A-STRONG-PASSWORD' \
  cooker:local
curl http://127.0.0.1:8317/healthz
```

在添加客户端密钥之前，请将端口保持在 `127.0.0.1` 上：没有客户端密钥时，任何能访问该端口的人都可以使用你的账号。[安装 cooker](docs/INSTALL.md) 介绍了卷、请求记录以及不使用 Docker 的构建。在移动数据目录之前，请阅读[备份与恢复](docs/BACKUP-RESTORE.md)。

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

查看哪些供应商可以提供服务、还剩多少额度，以及需要处理哪些事项：

![gnocchi 的概览页，包含每个供应商的卡片和需要处理的账号列表](https://raw.githubusercontent.com/prep-cook/gnocchi/master/docs/img/overview.zh-CN.webp)

登录账号、添加 API 密钥，以及停用一个账号：

![gnocchi 的账号页，账号和 API 密钥按供应商分组](https://raw.githubusercontent.com/prep-cook/gnocchi/master/docs/img/accounts.zh-CN.webp)

按时间和供应商对比请求和失败情况：

![gnocchi 的用量页，包含请求和失败情况的图表](https://raw.githubusercontent.com/prep-cook/gnocchi/master/docs/img/usage.zh-CN.webp)

它也能在手机上使用：

![手机上的 gnocchi：账号、用量和设置](https://raw.githubusercontent.com/prep-cook/gnocchi/master/docs/img/phone.zh-CN.webp)

图片展示的是最新版 gnocchi。镜像包含 [`dashboard.lock`](dashboard.lock) 中指定的版本，该版本可能较旧。

## 贡献

从 `master` 建立分支，再向它发起 Pull Request。请先阅读[开发原则](docs/PRINCIPLES.md)和 [CONTRIBUTING.md](CONTRIBUTING.md)。请在 [gnocchi 的 issue 跟踪器](https://github.com/prep-cook/gnocchi/issues) 中报告管理页的问题，并按照 [SECURITY.md](SECURITY.md) 所述报告安全问题。

## 许可证

GNU AGPL 3.0 或更高版本，参见 [LICENSE](LICENSE)。[NOTICE](NOTICE) 和 [LICENSE-MIT](LICENSE-MIT) 涵盖 cooker 所衍生、以 MIT 许可的代码。
