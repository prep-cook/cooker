#!/bin/sh
# Runs a command with loopback only and no network, as the invoking (non-root) user, so a test
# that tries to reach a real provider fails locally instead of sending anything (the Docker test
# stage gets the same with `RUN --network=none`). Usage: tools/netless.sh cargo test --workspace --locked --offline
# Outer user namespace brings lo up; the inner one drops back to the caller's uid/gid,
# so file-permission fault injection in tests still works.
uid=$(id -u)
gid=$(id -g)
exec unshare -rn sh -c 'g=$1; shift; ip link set lo up && exec unshare --user --map-user="$0" --map-group="$g" "$@"' "$uid" "$gid" "$@"
