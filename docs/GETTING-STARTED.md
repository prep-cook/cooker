# Getting started

This guide connects a coding tool to your own accounts or API keys through cooker. For Codex CLI with API keys and mixed providers, see [Codex CLI](CLIENTS.md#codex-cli) and the [`api-keys`](CONFIGURATION.md#api-keys) section of the configuration reference.

## 1. Start it

No image or release of this version is published yet. Build the image from a checkout, then start it with a data directory and a dashboard password:

```sh
docker buildx build --load -t cooker:local .
mkdir -m 700 -p data data/observations
sudo chown -R 10001:10001 data
docker run -d --name cooker --stop-timeout 40 -p 127.0.0.1:8317:8317 -v "$PWD/data:/data" --tmpfs /run/cooker-runtime:rw,noexec,nosuid,mode=0700,uid=10001,gid=10001 -e CK_MANAGEMENT_PASSWORD='REPLACE-WITH-A-STRONG-PASSWORD' cooker:local
```

[INSTALL.md](INSTALL.md#docker) covers the build, the volume and an optional initial `config.yaml`. An empty volume starts with the default settings on port 8317 and creates `/data/cooker.db`. If `/data/config.yaml` exists, the first start imports it; later starts use the database. Two settings control access:

- `CK_MANAGEMENT_PASSWORD` (or `management.secret-key` in the imported config) is the dashboard password. Without either, the management API, and therefore the dashboard sign-in, returns 403 for every request.
- An entry under `access.api-keys` is a client key your tools send to the proxy. Add it in the dashboard or in the initial `config.yaml`. Until there is one, anyone who can reach the published port can use the proxy, so keep the port published on `127.0.0.1` as above.

Run `curl http://127.0.0.1:8317/healthz` to check that the server responds.

## 2. Open the dashboard

Open <http://127.0.0.1:8317/management.html> in your browser and sign in with the management key. On a server without a browser, open an SSH tunnel from your own computer first, as described in [INSTALL.md](INSTALL.md#docker).

On a new server, the Overview shows a Get started card with three steps: connect an account, create a client key, and set up a tool. The card disappears once an account or a provider API key is connected.

## 3. Connect an account

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="img/connect-dark.webp">
  <img src="img/connect-light.webp" alt="The Add an account dialog: sign in to Claude, Codex, Antigravity, xAI, Devin, Meta or Kimi, or add Vertex AI or an API key" width="880">
</picture>

On the dashboard's Accounts page, choose Add account, then select a provider. Claude, ChatGPT (Codex) and Devin open the provider's own sign-in page; Kimi, Meta, xAI and GitHub Copilot show a device code to enter on their site. A GitHub Copilot account serves the models listed under [Models of account sign-ins](PROVIDERS.md#models-of-account-sign-ins). The proxy stores sign-in and refresh tokens in SQLite, not in files. It never sees your password.

You can also sign in from a terminal, which is useful on a server without a browser. The running proxy owns its database, so the terminal sign-in goes through the proxy:

```sh
docker exec -it cooker cooker --management-base-url http://127.0.0.1:8317 --claude-login --no-browser
```

When prompted, enter the management key. The prompt does not echo it.

The other sign-in flags are `--codex-login`, `--codex-device-login`, `--antigravity-login`, `--kimi-login`, `--kimi-ai-login`, `--meta-login`, `--xai-login`, `--devin-login` and `--copilot-login`. Add API keys for Claude, Codex, Gemini, Vertex AI, xAI and OpenAI-compatible services on the dashboard's Accounts page, under Add account.

Check each provider's terms before using a subscription. This setup is for one person using their own accounts on their own machines. Use provider-sanctioned integrations or API keys where available.

## 4. Point a tool at it

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="img/use-dark.webp">
  <img src="img/use-light.webp" alt="The Set up a tool dialog at its last step, Test connection: the key works and can use 17 models" width="880">
</picture>

On the dashboard's Client keys page, choose Set up a tool beside a key. The dialog gives you the settings for the tool you choose, with this server's address and your key, and then tests the key. For example, to configure Claude Code:

```sh
export ANTHROPIC_BASE_URL=http://127.0.0.1:8317
export ANTHROPIC_AUTH_TOKEN=PASTE-YOUR-CLIENT-KEY
claude
```

[CLIENTS.md](CLIENTS.md) provides setup instructions for Codex CLI, Gemini CLI, Amp, OpenCode, Cursor, Cline, Zed, Aider, the SDKs and other clients.

## Running it safely

- Always set `access.api-keys`. When it is empty, anyone who can reach the proxy can use your accounts. A server without a client key and without a written `server.host` therefore accepts this computer only and says so at startup; the Docker image, or a written host that is not `127.0.0.1`, opens it anyway and the server logs a warning.
- Keep `server.host` on `127.0.0.1` unless other machines need it. An empty host, or none beside a client key, listens on every network interface. To use the proxy from other machines, a private network such as Tailscale is the simplest safe option; see [MULTI-ACCOUNT.md](MULTI-ACCOUNT.md#reach-the-proxy-from-other-machines).
- The management API returns 403 ("management key not set") until `management.secret-key` (or the `CK_MANAGEMENT_PASSWORD` environment variable) is set. With `management.allow-remote: false`, the default, only requests from this computer are accepted, unless `CK_MANAGEMENT_PASSWORD` is nonempty: it also allows remote requests. Five wrong keys from one address block that address for 30 minutes.
- Behind a tunnel or reverse proxy on the same machine (cloudflared, `tailscale serve`, Caddy, nginx), every request arrives from `127.0.0.1`, so the server treats every internet client as local. In that case, `allow-remote: false` no longer keeps them out: the server accepts `--password`, which it otherwise takes from loopback clients only, from the internet, and five wrong keys from anyone block the tunnel for everyone. Set `server.trusted-proxies` to the proxy's address, for example `[127.0.0.1, "::1"]` for a local cloudflared, and restart. The server then takes the client address from `X-Forwarded-For` and trusts that header only from that proxy. CLIProxyAPI behaves the same way.
- Management answers only to IP addresses, `localhost` and the names in `management.allowed-hosts`, and refuses requests started by any web site that is not in that list. To reach it through a domain, such as `router.example` behind a reverse proxy, add the name from the server's own machine first:

  ```sh
  curl -i http://127.0.0.1:8317/admin/v0/config/resources/setting/management \
    -H "Authorization: Bearer YOUR-MANAGEMENT-KEY"
  ```

  A change names the revision that the answer's `ETag` shows, `"2"` here:

  ```sh
  curl -X PATCH http://127.0.0.1:8317/admin/v0/config/resources/setting/management \
    -H "Authorization: Bearer YOUR-MANAGEMENT-KEY" -H "Content-Type: application/json" \
    -H 'If-Match: "2"' -d '{"allowed-hosts": ["router.example"]}'
  ```

  An installation that never stored a `management` setting, such as a new one that takes its key from `CK_MANAGEMENT_PASSWORD`, answers 404. Create the setting instead:

  ```sh
  curl -X PUT http://127.0.0.1:8317/admin/v0/config/resources/setting/management \
    -H "Authorization: Bearer YOUR-MANAGEMENT-KEY" -H "Content-Type: application/json" \
    -H "If-None-Match: *" -d '{"spec": {"allowed-hosts": ["router.example"]}}'
  ```

  With `server.tls` enabled, use `https://127.0.0.1:8317` and add `-k` to these commands: the certificate names the domain, not this address. Do this only on the server's own machine or through the tunnel below.

  The list replaces the earlier one. If the server is remote and you only know it by the refused name, open an SSH tunnel to it (`ssh -L 8317:127.0.0.1:8317 you@server`) and run the command on your computer. Without SSH or another way to reach it by address, you cannot add the name over HTTP; on a new installation, set it in the YAML file of the first start. The sign-in callbacks and client API routes are not affected.
- The dashboard sends the management key once and then holds a session cookie that the page's scripts cannot read, and a token that goes with it. The cookie alone, which the browser also sends to other services on the same host, opens nothing. The session lasts 7 days, or 30 days with "Remember on this device". Signing out, changing `management.secret-key` or restarting the server ends it. Behind a reverse proxy, list the proxy in `server.trusted-proxies`: the server then reads its `X-Forwarded-Proto` to mark the cookie `Secure` over HTTPS, and its `X-Forwarded-Host`, which dashboard changes must match when the proxy rewrites `Host`.
- Do not send keys over plain HTTP across a network. Use a tunnel or reverse proxy with HTTPS, or serve HTTPS directly with `server.tls`.
- The dashboard is built into the binary, and cooker never downloads code to run. CLIProxyAPI downloads its dashboard from GitHub every three hours by default. cooker does fetch model lists from the CLIProxyAPI project's mirrors at startup and every three hours, as CLIProxyAPI does. The lists are JSON data, checked before use, and `--local-model` disables the fetch.
- SQLite holds configuration secrets, client keys and OAuth tokens. Keep its directory, published snapshot, temporary working databases and backups private. To back up, follow [Back up and restore](BACKUP-RESTORE.md). Config revisions do not contain credential state and never restore a revoked token. Logical deletion does not guarantee physical disk erasure. See [database safety](CONFIGURATION.md#database-safety-and-backup).

## Sign in with a passkey

A passkey signs you in to the dashboard with a fingerprint, a face or a device PIN in place of the management key. Browsers accept one only for a host name over HTTPS, so the server needs a domain. At an IP address, sign in with the management key.

1. Serve the dashboard over HTTPS at a host name, with `server.tls` or a reverse proxy.
2. Behind a reverse proxy, list its address in `server.trusted-proxies` and restart, as described [above](#running-it-safely). The proxy has to send `X-Forwarded-Proto`, and `X-Forwarded-Host` if it rewrites `Host`; have it replace these headers when a client sends them. Without this the server does not know that the browser used HTTPS, and offers no passkeys.
3. Set the name and the address in `management`, with the commands shown above:

   ```json
   {"allowed-hosts": ["router.example"], "passkey-origin": "https://router.example"}
   ```

   The address is the one the browser shows, without a path; add the port if it is not 443. To try passkeys on the server's own computer, use `http://localhost:8317` and open the dashboard at that address, not at `127.0.0.1`.
4. Open the dashboard at that address and sign in with the management key. Adding a passkey asks for the key once more, so that a stolen session cannot add one. The server keeps up to 16.

Keep the management key. It always signs in, also when passkeys are off or the domain is gone, and the terminal UI and command-line commands need it. If you lose a device, sign in with the key and delete its passkey. That needs the key again and signs out every dashboard session, including the lost device's. Changing the management key also signs out every session, but the passkeys stay: delete those you do not trust. An old backup brings deleted passkeys back; see [Back up and restore](BACKUP-RESTORE.md#restore-into-independent-storage).

## If you forget the management key

cooker stores the key only as a hash, so it cannot show it to you. Set a new one with the help of `CK_MANAGEMENT_PASSWORD`. While this variable is set, cooker accepts both its value and the stored `management.secret-key`: neither replaces the other, so the old key works until you change it. If the variable was your only key, step 1 with a new value is all you need; keep the variable.

1. Start cooker with `CK_MANAGEMENT_PASSWORD` set to a new temporary password. For Docker, `docker restart` keeps the old environment, so create the container again. Your data stays in `data`:

   ```sh
   docker stop cooker
   docker rm cooker
   ```

   Then use the same `docker run` command and image as when you installed it, with `-e CK_MANAGEMENT_PASSWORD=...` set to the temporary password. For a source build, set the variable in the environment of `cooker`; for the systemd service, run `sudo systemctl edit cooker`, add a `[Service]` line with `Environment=CK_MANAGEMENT_PASSWORD=...` below it, then `sudo systemctl restart cooker`.
2. Sign in at <http://127.0.0.1:8317/management.html> with the temporary password. With `server.tls`, use `https://` here and below.
3. Store the new key, of at most 72 bytes. On the server's own machine, read the current setting:

   ```sh
   curl -i http://127.0.0.1:8317/admin/v0/config/resources/setting/management \
     -H "Authorization: Bearer TEMPORARY-PASSWORD"
   ```

   If it answers 200, change it, with the revision from its `ETag` in `If-Match` (`"2"` here):

   ```sh
   curl --fail-with-body -X PATCH http://127.0.0.1:8317/admin/v0/config/resources/setting/management \
     -H "Authorization: Bearer TEMPORARY-PASSWORD" -H "Content-Type: application/json" \
     -H 'If-Match: "2"' -d '{"secret-key": "NEW-KEY", "allow-remote": true}'
   ```

   If it answers 404, create it:

   ```sh
   curl --fail-with-body -X PUT http://127.0.0.1:8317/admin/v0/config/resources/setting/management \
     -H "Authorization: Bearer TEMPORARY-PASSWORD" -H "Content-Type: application/json" \
     -H "If-None-Match: *" -d '{"spec": {"secret-key": "NEW-KEY", "allow-remote": true}}'
   ```

   With `server.tls`, use `https://` and add `-k`, on the server's own machine only.

   Docker needs `allow-remote`: requests from your machine reach the container from the Docker network, and without the variable cooker refuses them unless it is `true`. Keep the port published on `127.0.0.1`. For a server that runs without Docker and that you manage only from its own machine, leave `allow-remote` out.

   Go on only when the command answered without an error. If it answers 412, the setting changed in the meantime: start this step again.
4. Remove the variable and restart: for Docker, stop and remove the container again, then run the same command without the `-e CK_MANAGEMENT_PASSWORD=...` option; for systemd, remove the line and restart. Sign in with the new key.

## Next

- [MULTI-ACCOUNT.md](MULTI-ACCOUNT.md): several Claude or Codex accounts, routing, quotas and remote access.
- [CONFIGURATION.md](CONFIGURATION.md): the settings you are most likely to change.
