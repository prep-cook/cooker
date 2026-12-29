#!/bin/sh
set -eu
if [ "$#" -lt 1 ] || [ "$#" -gt 2 ]; then
    echo 'Usage: release-rehearsal.sh <new image> [<old image>]' >&2
    exit 2
fi
exec python3 -I "$(dirname "$0")/release-rehearsal.py" "$@"
