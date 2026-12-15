# cooker-next

cooker is an AI gateway for routing requests to upstream providers and scheduling credentials.
This workspace reorganizes its data flow from the prep-cook/cooker baseline `546ca49d`;
see the [OpenSpec change](openspec/changes/reorganize-dataflow-architecture/).

**Development handoff, not a release.** Use `cooker-next` for all new work.
The default branch `master` still contains the previous generation.
Start with [Handoff.md](Handoff.md),
[development principles](agents.md) and the [design and investigation index](docs/handoff/README.md).
The original Rust generation remains at `546ca49dec5697ec84f8fb75015c2fafbc4574fc`.
The replacement has not passed final acceptance. The image build is paused;
the commands below describe the intended deployment once that gate reopens.

cooker ships only as a Linux Docker image. To build and check a local image:

```sh
docker buildx build --load -t cooker:local .
docker run --rm cooker:local --version
```

To serve requests, put your first-import configuration in a private `state/config.yaml`
and make `state` writable by the image's user (UID and GID `10001`). For the port mapping
below, set `server.host` to `0.0.0.0` inside the container and `server.port` to `8317`.
Configure client access and an upstream before starting the container.

```sh
docker run --name cooker -p 127.0.0.1:8317:8317 \
  --mount type=bind,src="$PWD/state",dst=/data \
  --tmpfs /run/cooker-runtime:rw,noexec,nosuid,mode=0700,uid=10001,gid=10001 \
  cooker:local --config /data/config.yaml --db /data/cooker.db
```

**Request observation retention.** Within the dedicated persistent `/data` mount, provision
`/data/observations` **initially empty**, owned by UID:GID `10001:10001`, mode `0700`.
For the bind mount above this is `state/observations` on the host; provision it before first
start (the bind mount hides the image directory). Keep the parent and mount ancestry protected
against replacement. Use local persistent storage that supports private directory locks,
no-replace rename, and file and directory fsync. Do not use a tmpfs for `/data`.

Reserve this directory for this cooker deployment across restarts: no host-side population,
reuse from another volume/workload, other writers (including same-UID processes), copying
members into place, or concurrent owners. Historical exclusivity is **your guarantee**;
current UID/mode/mount checks and a nonblocking advisory lock cannot establish past provenance.
An unavailable or invalid observation store is not an empty store. Do not redirect it to
logs. To change volumes, stop and join the old process first, then start with a separately
provisioned volume. Nothing is imported, migrated, or pruned from the old volume on switch.

Once imported, SQLite is authoritative for configuration. Follow the
[configuration and quota recovery runbook](docs/BACKUP-RESTORE.md) before moving or restoring state.

Licensed under the GNU AGPL 3.0 or later (`LICENSE`); `NOTICE` and `LICENSE-MIT` cover the
MIT-licensed code it derives from. The Linux image includes dependency licenses at
`/usr/share/doc/cooker/THIRD-PARTY-NOTICES`.
