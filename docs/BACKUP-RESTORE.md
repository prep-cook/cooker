# Back up and restore

The published SQLite database holds everything a backup needs: configuration,
database-managed credentials and the tokens that client keys with a limit have used.
`cooker config backup` writes all of it. YAML is only a first-import source for an
uninitialized database.

A crash can lose usage not yet saved, including that of requests already answered.

## Take a cold backup

1. Block new client traffic and pause anything that can restart the service. Send SIGTERM,
   wait for cooker to exit, and require exit status `0` before copying. For the README's
   container, use `docker kill --signal=TERM cooker` followed by `docker wait cooker`;
   the latter prints the exit status. If shutdown reports unsaved state or is forced,
   preserve the original state and diagnose it. Do not label those files a drained backup.
2. In a new mode-`0700` backup directory, copy the regular SQLite file selected by `--db`
   (`CK_DB` or `cooker.db` beside `--config` if no flag is set). It is standalone;
   unexpected `-wal`, `-shm` or `-journal` files are a reason to stop and investigate.
   Keep the copy mode `0600`. Sync the copy and directory to the backup storage.
   Record and verify its checksum and check SQLite integrity on the copy
   with a read-only connection. Protect the backup like the credentials it contains.
3. Record the image version and where this instance expects its files and mounts.
   Preserve absolute paths at the same logical locations in the restored
   container, using separate storage. Back up or document how to reprovision any external
   inputs your instance needs, such as TLS certificate/key files or local catalog files.
   Record locations, not key values. Do not copy locks, the SQLite workspace under
   `.cooker-work`, the stream runtime directory, or the generated `<db>.credentials` cache
   as backup inputs. Cooker recreates that cache from SQLite.

## Restore into independent storage

1. Keep the original storage untouched. Verify the checksum and restore the file into
   fresh private storage with permissions for the cooker user. Point `--db` at the
   restored file. Start with no `.cooker-work` directory beside it and a fresh runtime directory.
   For a rehearsal, do not mount the original YAML, database or credential paths.
   The initialized SQLite database does not require the YAML to exist.
2. Before reopening traffic, reconcile changes since the backup: newer
   configuration and credential changes are not in it, and the client keys have the usage
   they had then, so a key can use again what it used since. To hold one back, lower its
   limit or disable it. Account for credential revocations and
   rotations before admitting requests; a full database restore is point-in-time recovery,
   not a configuration-history rollback. A backup also holds the dashboard's passkeys: a
   passkey deleted since then signs in again after the restore, so delete it again before
   reopening.
3. Verify that cooker starts, the authenticated model list contains an expected alias,
   and a controlled request reaches the intended upstream using the restored credential.
   In a disposable rehearsal, `GET /admin/v0/usage/client-keys` shows the usage of a
   limited key before the request and after it.

A rehearsal confirmed that the release CLI refused a corrupt SQLite copy. The restore
procedure rejected a missing file and a checksum mismatch before launch. It does not prove
recovery during a save, external credential or key-file recovery, or the final image.

## Backups from a build with another database schema

A build opens only databases of its own schema, which is 6. It refuses any other one,
including a backup made with schema 5, and leaves the file unchanged:
`config database schema 5 is not supported by this build, which reads only schema 6; start
from a new database and import the configuration`. There is no upgrade step. Keep the image
version recorded with each backup: that image still opens it.

To move the configuration, stop the service, then export it with the old image and import it
with the new one into a database that does not exist yet:

```sh
cooker --db /path/to/old.db config export --secrets --output /path/to/private-export.json
cooker --db /path/to/new.db config import /path/to/private-export.json
```

The export holds settings and their secrets only. Connected accounts, their cooldowns, the
usage of the client keys and the revision history stay in the old database, so connect the accounts again. The export is
created with mode `0600`; delete it after the import.

## Observation history when rolling back the binary

This is an observations-only rollback, not a restore of configuration or usage counts.
Before upgrading, cleanly stop the sole writer and keep a named, verified,
operator-owned snapshot of its `obs1.v1` observation directory. Preserve its
private ownership, permissions and complete directory layout.

An old binary cannot recover observation history containing an `obs1.v2` Count
record. It reports observation retention unavailable, not an empty history. Do
not remove individual records, hot-share the directory, or try to downgrade it.
Stop the newer writer and preserve its complete observation state separately.
Start the old binary only with a verified compatible pre-upgrade observation
snapshot on the existing owned mount. Check known records through the authorized
reader. Leave the current configuration database in place.
