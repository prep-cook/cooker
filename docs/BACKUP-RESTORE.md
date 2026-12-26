# Back up and restore configuration and quota

Back up the published SQLite database and quota file **as a pair**. SQLite holds
configuration and database-managed credentials; `<quota.directory>/quota.json` holds
control-key balances. A SQLite snapshot alone, including `cooker config backup`, is
not a quota backup. YAML is only a first-import source for an uninitialized database.

A crash can lose debits not yet saved, including debits for requests already answered.

## Adjust an initialized control-key balance

1. Block new traffic and pause automatic restarts. Send SIGTERM, wait for cooker to exit,
   and confirm exit status `0`. Run the quota command as the cooker user, with access to
   the private SQLite database and write access to the private quota directory. Use the
   same `--db` and `--config` paths as the service, including for a relative quota directory.
   The commands take both owners and refuse to run if either store is already owned.
2. In the private quota image selected by the stopped instance's SQLite configuration,
   record the current `revision` and the balance for the stable control-key `ref`. Keep
   this record private. Run one explicit operation for that ref:

   ```sh
   cooker quota top-up --db /path/to/cooker.db --config /path/to/config.yaml --ref demo --tokens 100
   cooker quota reset --db /path/to/cooker.db --config /path/to/config.yaml --ref demo --tokens 0
   ```

   `top-up` adds the specified unsigned number of tokens. `reset` sets the balance to the
   specified unsigned number, which may be zero. Both require a currently configured ref
   with an existing quota record; neither creates one. A successful command saves the image
   before acknowledging the change and advances `revision` once, even for a zero top-up or
   a reset to the current balance.
3. If the command confirms success and exits `0`, restart and then reopen traffic. If the
   command errors or its acknowledgement is lost, keep the service stopped. Inspect the
   private `quota.json` and compare its revision and balance against the values you recorded.
   A failure before rename leaves the old image; a failure after rename can leave a complete
   new image visible without guaranteeing that it is durable. Do not assume rollback or
   repeat a top-up blindly. Reconcile the observed image and reported failure before deciding
   whether another grant is needed. If the image cannot be read or the revision or balance is
   unexpected, preserve it and investigate rather than initializing or resetting it.

## Take a cold backup

1. Block new client traffic and pause anything that can restart the service. Send SIGTERM,
   wait for cooker to exit, and require exit status `0` before copying. For the README's
   container, use `docker kill --signal=TERM cooker` followed by `docker wait cooker`;
   the latter prints the exit status. If shutdown reports unsaved state or is forced,
   preserve the original state and diagnose it. Do not label those files a drained backup.
2. In a new mode-`0700` backup directory, copy the regular SQLite file selected by `--db`
   (`CK_DB` or `cooker.db` beside `--config` if no flag is set) and the separate
   `quota.json` for a quota-enabled instance. The published SQLite file is standalone;
   unexpected `-wal`, `-shm` or `-journal` files are a reason to stop and investigate.
   Keep the copies mode `0600`. Sync the copies and directory to the backup storage.
   Record and verify checksums for both files and check SQLite integrity on the copy
   with a read-only connection. Protect the backup like the credentials it contains.
3. Record the image version and where this instance expects its files and mounts.
   A relative `quota.directory` resolves beside the `--config` path, even if there is
   no YAML there. Preserve absolute paths at the same logical locations in the restored
   container, using separate storage. Back up or document how to reprovision any external
   inputs your instance needs, such as TLS certificate/key files or local catalog files.
   Record locations, not key values. Do not copy locks, the SQLite workspace under
   `TMPDIR`, the stream runtime directory, or the generated `<db>.credentials` cache
   as backup inputs. Cooker recreates that cache from SQLite.

## Restore into independent storage

1. Keep the original storage untouched. Verify both checksums and restore the pair into
   fresh private storage with permissions for the cooker user. Point `--db` at the
   restored SQLite file and place the restored quota file at the path selected by the
   restored configuration. Start with a fresh temporary workspace and runtime directory.
   For a rehearsal, do not mount the original YAML, database, quota or credential paths.
   Pass a `--config` path whose parent resolves the relative quota directory inside the
   restored storage. The initialized SQLite database does not require the YAML to exist.
2. Before reopening traffic, reconcile changes since the backup: newer debits and
   configuration or credential changes are not in the pair. Do not reopen with an older
   balance that would grant back spent quota. Account for credential revocations and
   rotations before admitting requests; a full database restore is point-in-time recovery,
   not a configuration-history rollback. A backup also holds the dashboard's passkeys: a
   passkey deleted since then signs in again after the restore, so delete it again before
   reopening. Do not use `quota init` to repair a missing or
   corrupt restored file.
3. Verify that cooker starts, the authenticated model list contains an expected alias,
   and a controlled request reaches the intended upstream using the restored credential.
   In a disposable rehearsal, verify the saved balance before the request and the next
   debit after a clean stop. If startup refuses a corrupt quota file, keep traffic closed
   and investigate or restore a verified pair; do not substitute an empty or reset balance.

The first CLI rehearsal covered completed requests, clean shutdown, a restored debit
and refusal of a truncated quota file. A second rehearsal
confirmed that the release CLI refused a corrupt SQLite copy. The restore procedure
rejected a missing file and a checksum mismatch before launch. Neither run proves
recovery during a save, external credential or key-file recovery, or the final image.

## Backups from a build with another database schema

A build opens only databases of its own schema, which is 5. It refuses any other one,
including a backup made with schema 4, and leaves the file unchanged:
`config database schema 4 is not supported by this build, which reads only schema 5; start
from a new database and import the configuration`. There is no upgrade step. Keep the image
version recorded with each backup: that image still opens it.

To move the configuration, stop the service, then export it with the old image and import it
with the new one into a database that does not exist yet:

```sh
cooker --db /path/to/old.db config export --secrets --output /path/to/private-export.json
cooker --db /path/to/new.db config import /path/to/private-export.json
```

The export holds settings and their secrets only. Connected accounts, their cooldowns and the
revision history stay in the old database, so connect the accounts again. The export is
created with mode `0600`; delete it after the import.
Control-key balances are in neither file: keep `quota.json` at the path that the imported
`quota.directory` names.

## Observation history when rolling back the binary

This is an observations-only rollback, not a restore of configuration or balances.
Before upgrading, cleanly stop the sole writer and keep a named, verified,
operator-owned snapshot of its `obs1.v1` observation directory. Preserve its
private ownership, permissions and complete directory layout.

An old binary cannot recover observation history containing an `obs1.v2` Count
record. It reports observation retention unavailable, not an empty history. Do
not remove individual records, hot-share the directory, or try to downgrade it.
Stop the newer writer and preserve its complete observation state separately.
Start the old binary only with a verified compatible pre-upgrade observation
snapshot on the existing owned mount. Check known records through the authorized
reader. Leave the current configuration database and quota directory in place.
