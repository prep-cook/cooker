#!/bin/sh
# Compare the amd64 candidate with the same build on a builder with no caches.
set -eu
if [ "$#" -ne 3 ] || [ -z "$2" ] || [ -z "$3" ]; then
    echo 'Usage: release-repro.sh <candidate image> <commit> <build date>' >&2
    exit 2
fi
cd "$(dirname "$0")/../.."
work=$(mktemp -d -t cooker-repro-XXXXXXXXXX) || exit 2
name=${work##*/}
builder=
container=
cleanup() {
    [ -z "$builder" ] || docker buildx rm "$builder" >/dev/null 2>&1 || :
    [ -z "$container" ] || docker rm "$container" >/dev/null 2>&1 || :
    rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 2' HUP INT TERM
container=$name
docker create --name "$container" --platform linux/amd64 "$1" >/dev/null || exit 2
docker cp "$container:/usr/local/bin/cooker" "$work/candidate" || exit 2
builder=$name
docker buildx create --name "$builder" --driver docker-container --buildkitd-config .github/buildkitd.toml \
    --driver-opt image=mirror.gcr.io/moby/buildkit:buildx-stable-1 >/dev/null || exit 2
docker buildx build --builder "$builder" --no-cache --platform linux/amd64 \
    --target release-binary --output "type=local,dest=$work/rebuilt" \
    --build-arg "CK_COMMIT=$2" --build-arg "CK_BUILD_DATE=$3" . || exit 2
[ -s "$work/candidate" ] && [ -s "$work/rebuilt/cooker" ] || {
    echo 'Missing or empty cooker binary' >&2
    exit 1
}
candidate=$(sha256sum "$work/candidate") || exit 2
rebuilt=$(sha256sum "$work/rebuilt/cooker") || exit 2
python3 -I .github/scripts/release.py binary "${candidate%% *}" "${rebuilt%% *}"
