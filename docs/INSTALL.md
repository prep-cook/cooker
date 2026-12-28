# Installing cooker

cooker is a single executable, `cooker`, with the dashboard built in. No image or release of this version is published yet: build it from source, as a Docker image or with Cargo. This version has not passed final acceptance; see the [root README](../README.md). Configuration and OAuth credentials are persisted in SQLite. It requires a private, writable, persistent database directory. A YAML file is an optional import for the first start only; credentials are added through sign-in or the management API.

## Requirements

Run cooker on Linux 5.14 or newer. Its stream pool requires `MADV_POPULATE_WRITE` from the kernel. To build the image, use Docker with Buildx.

## Docker

No image is published yet. Until the first release, build the image in a checkout and use it as `cooker:local`:

```sh
docker buildx build --load -t cooker:local .
image=cooker:local
```

The build compiles BoringSSL; on a small machine add `--build-arg BUILD_JOBS=1`.
Optionally add `--build-arg CK_COMMIT="$(git rev-parse HEAD)" --build-arg CK_BUILD_DATE="$(date -u +%Y-%m-%dT%H:%M:%SZ)"` to the build command to embed the commit and build date.

After the first release, pin the version you want instead of building, with its number in place of `<version>`:

```sh
image='ghcr.io/prep-cook/cooker:<version>'
docker pull "$image"
```

The image runs as uid and gid 10001, uses `/data` as its working directory and starts `cooker` with no default arguments. It serves port 8317 by default. Without `--config`, a first start imports `./config.yaml` (`/data/config.yaml`) when it exists, and the database is `cooker.db` beside it (`/data/cooker.db`).

Start the container and check it. With rootful or rootless Docker, the new `cooker-data` volume inherits the image’s `/data` ownership and private `observations` directory.

```sh
docker run -d --name cooker --stop-timeout 40 -p 127.0.0.1:8317:8317 -v cooker-data:/data --tmpfs /run/cooker-runtime:rw,noexec,nosuid,mode=0700,uid=10001,gid=10001 -e CK_MANAGEMENT_PASSWORD='REPLACE-WITH-A-STRONG-PASSWORD' "$image"
curl --retry 10 --retry-all-errors http://127.0.0.1:8317/healthz
```

After a stop signal, cooker gives the responses in progress up to 30 seconds, then cuts them and saves the usage reported so far. Docker kills a container after 10 seconds by default, so `--stop-timeout 40` in the command above makes `docker stop` wait up to 40 seconds. In a Compose file, set `stop_grace_period: 40s`.

On a fresh volume, the first start creates `/data/cooker.db` from `/data/config.yaml` when that file exists, and otherwise from the defaults. A configuration without `server.port` listens on 8317. The image sets `CK_LISTEN_ALL=1`, so the server listens on every interface of the container even without a client key, and logs a warning then; `-p 127.0.0.1:8317:8317` keeps other machines out. Later starts use `/data/cooker.db` and ignore changes to the YAML. Add client keys in the dashboard before exposing the port to other machines.

To start with settings of your own instead, write them to a file, for example `config.yaml`:

```yaml
server:
  host: ""                     # listen on the container's interface
  port: 8317
access:
  api-keys:
    - "PASTE-CLIENT-KEY"       # your tools send this key to the proxy
```

Put it into the volume before the first start. This command writes it as the image's user:

```sh
docker run --rm -i --network none -v cooker-data:/data --entrypoint sh "$image" -c 'umask 077; cat > /data/config.yaml' < config.yaml
```

Sign in at `http://127.0.0.1:8317/management.html` with the value of `CK_MANAGEMENT_PASSWORD`, or with `management.secret-key` from the imported config. Without either, the server starts, but every management request, including the dashboard sign-in, is refused with 403 ("management key not set: start the server with CK_MANAGEMENT_PASSWORD"). Keep a private copy of the keys: SQLite stores a `management.secret-key` as a bcrypt hash. [CONFIGURATION.md](CONFIGURATION.md) explains the settings.

Requests from the Docker bridge network are not local. Setting `CK_MANAGEMENT_PASSWORD` allows them; with only `management.secret-key`, the import also needs `management.allow-remote: true`. Publishing on `127.0.0.1` as above still keeps other machines out. SQLite stores sign-in and refresh state.

On a machine without a browser, such as a server you reach over SSH, keep the port published on `127.0.0.1` and open an SSH tunnel from your computer, for example `ssh -L 8317:127.0.0.1:8317 you@server`. Then open the dashboard address there. [Tailscale](MULTI-ACCOUNT.md#reach-the-proxy-from-other-machines) is an alternative. Never listen on `0.0.0.0` without client keys.

The image declares no `VOLUME`: use a persistent volume at `/data` so published database snapshots survive replacement. The private working database is under `/data/.cooker-work`. Every acknowledged change is already in the published `/data/cooker.db`. A YAML-only mount, remote config store or unmounted container filesystem is insufficient. On Railway, attach a Volume at `/data`; its volume ownership must permit writes by the service user (see [Railway permissions](https://docs.railway.com/volumes#permissions)). The image runs as UID/GID 10001.

The service needs write access to the snapshot directory, for atomic replacement and the working database in `.cooker-work`, and to its OS temporary directory. Keep both private; SQLite contains configuration secrets and OAuth tokens. To back up, follow [Back up and restore](BACKUP-RESTORE.md). See [Database safety](CONFIGURATION.md#database-safety-and-backup). Publish on loopback unless other machines need access.

A browser sign-in inside a container, from the dashboard or with `--claude-login`, needs the OAuth callback port (54545 for Claude, 1455 for Codex) published to your machine. Publishing 1455 does not help `--codex-login`, which listens only on the container's loopback. It is therefore usually easier to sign in from the dashboard and paste the final callback URL, or to use `--codex-device-login`, Kimi or Meta, which use device codes:

```sh
docker exec -it cooker cooker --management-base-url http://127.0.0.1:8317 --codex-device-login --no-browser
```

The running server owns `/data/cooker.db`, so the sign-in uses its management API and prompts for the management key; `--db /data/cooker.db` alone would be refused as `already owned`.

### Update and remove

Update: first set `image` to the new version and pull it, or update the checkout and build again. Then stop cooker and back up the data. The commands stop at the first failure. If one fails, follow [Back up and restore](BACKUP-RESTORE.md#take-a-cold-backup) before you go on.

```sh
docker kill --signal=TERM cooker &&
[ "$(docker wait cooker)" = 0 ] &&
backup="backup-$(date +%Y%m%d-%H%M%S)" &&
mkdir -m 700 "$backup" &&
docker cp cooker:/data/cooker.db "$backup/" &&
chmod 600 "$backup/cooker.db" &&
docker rm cooker
```

Start the new version on the same `cooker-data` volume with the `docker run` command of the installation, and check `/healthz` again. Keep the old version number with the backup: a new version can [refuse an older database](BACKUP-RESTORE.md#backup-compatibility).

Remove the container. The `cooker-data` volume stays.

```sh
docker stop cooker
docker rm cooker
```

To permanently delete the accounts, keys and settings too, run `docker volume rm cooker-data`. This does not delete your backups.

### Request observations

`observability.logs.request-log` stores its records in `/data/observations`. `/data` must be its own mount and not a tmpfs, and `/data/observations` must start empty, owned by the service user, with mode `0700`. Give the directory to one cooker instance only: no other writer, copied-in files or concurrent owner. Without a usable directory, cooker serves requests but records none, and logs why once.

## From source

This section is for contributors. The build requires a Rust toolchain (stable, 1.89 or newer), Python 3.11 or newer for the dashboard package, and the tools to build BoringSSL: `cmake`, `clang`, `libclang` and `perl`. On Debian or Ubuntu:

```sh
sudo apt-get install -y build-essential cmake clang libclang-dev perl git
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

Fetch the dashboard first, then build the binary:

```sh
git clone https://github.com/prep-cook/cooker.git
cd cooker
python3 -I tools/dashboard.py
CK_DASHBOARD_REQUIRED=1 cargo build --release -p cooker
./target/release/cooker --version
sudo install -m 0755 target/release/cooker /usr/local/bin/cooker   # the commands below run `cooker`
```

`tools/dashboard.py` downloads the package that `dashboard.lock` pins, checks it and unpacks it into `dashboard/`; for a machine without network access, pass a copy with `--archive FILE`. Remove `dashboard/` before fetching another version. The binary embeds the dashboard from `dashboard/`, which is not committed, or from the directory `CK_DASHBOARD_DIR` names (a relative path starts at the repository root). `CK_DASHBOARD_REQUIRED=1` fails the build when the dashboard is missing; without it the build succeeds and `/management.html` says that it has none. To skip Rust, build the Docker image. To change the dashboard, see [prep-cook/gnocchi](https://github.com/prep-cook/gnocchi).

The Docker image includes the WebRTC media relay. A source build includes it with `CK_DASHBOARD_REQUIRED=1 cargo build --release -p cooker --features ck-server/media-relay`; without it, WebRTC calls (`POST /v1/realtime/calls`, `/v1/realtime`, `/v1/live`) answer 501. Calls also answer 501 until `oauth.providers.codex.live-media-relay.enabled` is true.

## First run from source

The server needs `XDG_RUNTIME_DIR` set to a private directory; a desktop session usually sets it. On a server without one, export it first, for example `mkdir -m 700 -p ~/.cooker/run && export XDG_RUNTIME_DIR=~/.cooker/run`.

Set up the database by hand:

1. Create a private data directory (`mkdir -m 700 -p ~/.cooker`), generate two random keys (for example `openssl rand -hex 24`), and write a private bootstrap `config.yaml`:

   ```yaml
   server:
     host: "127.0.0.1"          # only this computer can connect
     port: 8317
   access:
     api-keys:
       - "PASTE-CLIENT-KEY"     # your tools send this key to the proxy
   management:
     secret-key: "PASTE-MANAGEMENT-KEY"  # the dashboard password
   ```

   Keep a private copy of the keys: SQLite stores the management key as a bcrypt hash. This YAML is an import shape, not the canonical persisted schema; [CONFIGURATION.md](CONFIGURATION.md) explains the settings. Keep the bootstrap file private while it exists.
2. Import the file once, then start the server on the database:

   ```sh
   cooker --db ~/.cooker/cooker.db config validate config.yaml
   cooker --db ~/.cooker/cooker.db config import config.yaml
   cooker --db ~/.cooker/cooker.db
   ```

   `--db` overrides `CK_DB`. Without either, the default is `cooker.db` beside the config file (`./config.yaml` unless `--config` names another). `--config FILE` selects the file that a first start imports; the file must exist. Without `--config`, a missing `./config.yaml` starts the server with the defaults on `127.0.0.1:8317`: without a client key it accepts this computer only. To accept others, add a client key or set `server.host`, then restart. Once the database exists, the server does not read or watch the file. `curl http://127.0.0.1:8317/healthz` returns `{"status":"ok"}`.
3. Connect accounts from `/management.html`, or from a terminal through the running server with `--management-base-url http://127.0.0.1:8317` (it reads the management key from `CK_MANAGEMENT_KEY` or prompts for it) and one of `--claude-login`, `--codex-login`, `--codex-device-login`, `--antigravity-login`, `--kimi-login`, `--kimi-ai-login`, `--meta-login`, `--xai-login`, `--devin-login` or `--copilot-login`. Import a Vertex service account with `--vertex-import key.json`. Add `--no-browser` on a machine without a browser. With the server stopped, the same flags with `--db ~/.cooker/cooker.db` write the database directly. Sign-ins and refresh tokens are stored in SQLite, not in a watched directory.

Change configuration through the dashboard or `/admin/v0/config`. `RUST_LOG=debug` enables debug logging; the default is `info`.

## Running as a system service

On a Linux server, a systemd unit such as this runs a source-built binary under a dedicated user:

```ini
# /etc/systemd/system/cooker.service
[Unit]
Description=cooker
After=network-online.target
Wants=network-online.target

[Service]
User=cooker
WorkingDirectory=/var/lib/cooker
ExecStart=/usr/local/bin/cooker --db /var/lib/cooker/cooker.db
Environment=XDG_RUNTIME_DIR=/run/cooker
RuntimeDirectory=cooker
RuntimeDirectoryMode=0700
Restart=on-failure
NoNewPrivileges=true
ProtectSystem=strict
ReadWritePaths=/var/lib/cooker /tmp

[Install]
WantedBy=multi-user.target
```

```sh
sudo useradd --system --home /var/lib/cooker --create-home cooker
sudo systemctl enable --now cooker
journalctl -u cooker -f
```

Initialize the database under `/var/lib/cooker` before starting the service, using the service user. The persistent directory must be writable for atomic snapshot publication. The private working database is kept there too, in `.cooker-work`, so a surviving one resumes after a restart. OS tmp must be writable. Keep both private, and set `UMask=0077` in the unit as defense in depth. While the service runs, CLI changes go through its management API (`--management-base-url`); offline CLI writes wait until it stops. Keep the same user across restarts. The published file holds every acknowledged change. Mount this directory persistently in ephemeral deployments. No remote config store or asynchronous YAML mirror replaces it. For backups, follow [Back up and restore](BACKUP-RESTORE.md).
