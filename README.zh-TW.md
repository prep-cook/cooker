<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/img/logo-dark.svg">
  <img src="docs/img/logo.svg" alt="cooker" height="88">
</picture>

**AI 閘道：透過一個位址和一把金鑰，使用自己的帳號與 API 金鑰。**

**[管理頁示範](https://prep-cook.github.io/gnocchi/demo/)** / **[gnocchi](https://github.com/prep-cook/gnocchi)** / **[快速開始](docs/GETTING-STARTED.md)** / **[文件](docs/README.md)**

[English](README.md) / 繁體中文 / [简体中文](README.zh-CN.md)

[功能](#功能) / [安裝](#安裝) / [連接工具](#連接工具) / [管理頁](#管理頁) / [貢獻](#貢獻)

</div>

> **已可使用，仍是 alpha 版。** cooker 已用真實的 Codex 和 Antigravity 帳號，以及 OpenAI、Claude、Gemini、Meta 和 DeepSeek 的 API 金鑰測試過。其他供應商只用模擬伺服器測試過。之後的 alpha 版可能無法讀取先前版本的資料。

cooker 接收來自程式設計工具與 SDK 的請求，挑選可提供該模型的帳號或 API 金鑰，再將請求傳送給該供應商。它的管理頁 [gnocchi](https://github.com/prep-cook/gnocchi) 會顯示 cooker 的運作情形，並可變更其設定。cooker 以內含 gnocchi 的 Linux Docker 映像檔執行，並將設定儲存在 SQLite。

![gnocchi 的概覽頁面，顯示每個供應商一張卡片，以及需要處理的帳號清單](https://raw.githubusercontent.com/prep-cook/gnocchi/master/docs/img/overview.zh-TW.webp)

## 功能

- **用戶端：** 支援 OpenAI、Anthropic 與 Gemini 協定，適用於 Claude Code、Codex CLI、Gemini CLI、OpenCode、Cursor 與 Zed 等工具。參閱[用戶端設定](docs/CLIENTS.md)。
- **帳號：** 登入 Claude、Codex、Antigravity、GitHub Copilot、Kimi、xAI、Devin 或 Meta，或新增 Vertex AI。
- **額度：** 查看每個帳號的剩餘額度、Codex 的積分與重設次數，也可以傳送一則請求來測試帳號。
- **API 金鑰：** Claude、Codex、Gemini、Vertex AI、xAI、Meta 與相容於 OpenAI 的服務。
- **用戶端金鑰：** 每把金鑰都可以設定到期時間、token 或美元上限，或停用。參閱[用戶端金鑰的限制](docs/CONFIGURATION.md#limits-of-a-client-key)。
- **路由：** 五種策略、工作階段綁定，以及對達到上限的帳號設定冷卻。參閱[多個帳號](docs/MULTI-ACCOUNT.md)。
- **模型：** 別名、排除的模型，以及會變更請求欄位的規則。
- **管理：** gnocchi 管理頁，以及位於 `/admin/v0` 底下的[管理 API](docs/API.md)。
- **通行金鑰：** 用指紋、臉部或裝置 PIN 登入管理頁。參閱[用通行金鑰登入](docs/GETTING-STARTED.md#sign-in-with-a-passkey)。

## 安裝

你需要 Linux 5.14 或更新版本，以及 Docker。下載映像檔：

```sh
docker pull ghcr.io/prep-cook/cooker:0.1.0-alpha.13
```

設定一個高強度的管理頁密碼，並用具名磁碟區保存資料，然後啟動：

```sh
docker run -d --name cooker --stop-timeout 40 -p 127.0.0.1:8317:8317 \
  -v cooker-data:/data \
  --tmpfs /run/cooker-runtime:rw,noexec,nosuid,mode=0700,uid=10001,gid=10001 \
  -e CK_MANAGEMENT_PASSWORD='REPLACE-WITH-A-STRONG-PASSWORD' \
  ghcr.io/prep-cook/cooker:0.1.0-alpha.13
curl http://127.0.0.1:8317/healthz
```

在新增用戶端金鑰之前，請將連接埠保持在 `127.0.0.1`：沒有用戶端金鑰時，任何能連線到該連接埠的人都能使用你的帳號。[安裝 cooker](docs/INSTALL.md) 說明磁碟區、請求記錄，以及不使用 Docker 的建置方式。移動資料磁碟區之前，請先閱讀[備份與還原](docs/BACKUP-RESTORE.md)。

## 連接工具

1. 開啟 <http://127.0.0.1:8317/management.html>，並使用密碼登入。
2. 新增帳號或 API 金鑰。
3. 新增用戶端金鑰，再開啟旁邊的工具設定。

Claude Code 的結果如下：

```sh
export ANTHROPIC_BASE_URL=http://127.0.0.1:8317
export ANTHROPIC_AUTH_TOKEN=PASTE-YOUR-CLIENT-KEY
claude
```

透過 cooker 使用訂閱之前，請先確認各供應商的條款。

## 管理頁

[gnocchi](https://github.com/prep-cook/gnocchi) 是獨立專案。它透過同一位址上的管理 API 讀取及變更 cooker 的狀態與設定。可在[示範](https://prep-cook.github.io/gnocchi/demo/) 中試用；示範以虛構資料執行，不需要伺服器。

登入帳號、新增 API 金鑰，以及停用帳號：

![gnocchi 的帳號頁面，依供應商分組顯示帳號與 API 金鑰](https://raw.githubusercontent.com/prep-cook/gnocchi/master/docs/img/accounts.zh-TW.webp)

![Codex 帳號的詳細資料，顯示各項額度、積分與可用的重設次數](https://raw.githubusercontent.com/prep-cook/gnocchi/master/docs/img/account.zh-TW.webp)

依時間與供應商比較請求和失敗次數：

![gnocchi 的用量頁面，顯示請求和失敗次數的圖表](https://raw.githubusercontent.com/prep-cook/gnocchi/master/docs/img/usage.zh-TW.webp)

它也能在手機上使用：

![手機上的 gnocchi：帳號、用量與設定](https://raw.githubusercontent.com/prep-cook/gnocchi/master/docs/img/phone.zh-TW.webp)

圖片顯示最新版的 gnocchi。映像檔包含 [`dashboard.lock`](dashboard.lock) 指定的版本，可能較舊。

## 貢獻

從 `master` 建立分支，再向 `master` 開 Pull Request。請先閱讀[開發原則](docs/PRINCIPLES.md)與 [CONTRIBUTING.md](CONTRIBUTING.md)。管理頁的問題請在 [gnocchi 的 issue](https://github.com/prep-cook/gnocchi/issues) 回報，安全性問題則依 [SECURITY.md](SECURITY.md) 所述回報。

## 授權

GNU AGPL 3.0 或更新版本，請見 [LICENSE](LICENSE)。[NOTICE](NOTICE) 與 [LICENSE-MIT](LICENSE-MIT) 涵蓋 cooker 所衍生、以 MIT 授權的程式碼。
