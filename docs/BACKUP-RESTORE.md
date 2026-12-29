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

Before creating a draft release, CI rehearses rollback to the newest published image
if it can pull and configure it and its schema matches. It drains the previous image
and takes a cold backup before starting the candidate on the original volume. It then
restores the backup into a separate empty volume and starts the previous image there. The rehearsal checks that
the previous usage is present before sending a request to a mock upstream. It does
not test recovery during a save or restore external credentials or key files. Without an
eligible previous image, CI rehearses a fresh installation only.

To run the same check on disposable storage, see [Releases](../CONTRIBUTING.md#releases).

## Backup compatibility

Restore the whole SQLite backup with a build that supports its database schema.
A build refuses an incompatible database without changing it. Keep the image
version recorded with the backup so you can restore with the same build.

## Observation history

Back up observation history separately. Stop the sole writer before copying the
whole observation directory, and preserve its private ownership, permissions and
layout. Restore only a verified snapshot that the build can read. An incompatible
record makes retention unavailable; it does not mean the history is empty.
Do not mix records from different snapshots, delete individual records to make
one readable, or share the directory between writers.
