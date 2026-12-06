#!/bin/sh
# slice-2-plan §2.4/§6.3: ck-quota depends on no workspace crate; ck-data-control does not
# depend on ck-provider or ck-stream (normal and build dependencies, any depth). Lane L2
# (parent ruling 2026-11-20): ck-config depends on no workspace crate, and ck-utils only on
# ck-config (config to SQLite), never the reverse. Lane L6 (design §4): ck-model-catalog
# calls ck-provider, never the reverse; only ck-server and cooker depend on it. Lane L4
# (design §3, 2026-11-20 conversion split by direction): ck-translate depends directly only on
# ck-provider, ck-config and ck-stream among workspace crates; only ck-server and cooker depend
# on it (so ck-provider, ck-data-control, ck-quota and ck-config never do).
# A cargo failure (for example a stale lock under --locked) fails the script: each tree is
# captured in its own assignment, outside any pipeline, so cargo's exit status is checked.
set -eu
cd "$(dirname "$0")/.."
fail=0
tree() {
    cargo tree --offline --locked -e normal,build --prefix none -f '{p}' -p "$1"
}
if ! quota_tree=$(tree ck-quota); then
    echo "cargo tree -p ck-quota failed" >&2
    exit 2
fi
if ! control_tree=$(tree ck-data-control); then
    echo "cargo tree -p ck-data-control failed" >&2
    exit 2
fi
if ! config_tree=$(tree ck-config); then
    echo "cargo tree -p ck-config failed" >&2
    exit 2
fi
if ! utils_tree=$(tree ck-utils); then
    echo "cargo tree -p ck-utils failed" >&2
    exit 2
fi
config=$(printf '%s\n' "$config_tree" | sed 1d | grep -E '^(ck-[a-z-]+|cooker) ' || true)
if [ -n "$config" ]; then
    echo "ck-config depends on workspace crates:"; echo "$config"; fail=1
fi
utils=$(printf '%s\n' "$utils_tree" | sed 1d | grep -E '^(ck-[a-z-]+|cooker) ' | grep -vE '^ck-config ' || true)
if [ -n "$utils" ]; then
    echo "ck-utils depends on workspace crates other than ck-config:"; echo "$utils"; fail=1
fi
quota=$(printf '%s\n' "$quota_tree" | sed 1d | grep -E '^(ck-[a-z-]+|cooker) ' || true)
if [ -n "$quota" ]; then
    echo "ck-quota depends on workspace crates:"; echo "$quota"; fail=1
fi
control=$(printf '%s\n' "$control_tree" | sed 1d | grep -E '^(ck-provider|ck-stream) ' || true)
if [ -n "$control" ]; then
    echo "ck-data-control depends on:"; echo "$control"; fail=1
fi
if ! catalog_tree=$(tree ck-model-catalog); then
    echo "cargo tree -p ck-model-catalog failed" >&2
    exit 2
fi
catalog=$(printf '%s\n' "$catalog_tree" | sed 1d | grep -E '^(ck-server|ck-translate|ck-utils|cooker) ' || true)
if [ -n "$catalog" ]; then
    echo "ck-model-catalog depends on:"; echo "$catalog"; fail=1
fi
if ! translate_direct=$(cargo tree --offline --locked -e normal,build --prefix none -f '{p}' --depth 1 -p ck-translate); then
    echo "cargo tree -p ck-translate failed" >&2
    exit 2
fi
translate=$(printf '%s\n' "$translate_direct" | sed 1d | grep -E '^(ck-[a-z-]+|cooker) ' | grep -vE '^(ck-provider|ck-config|ck-stream) ' || true)
if [ -n "$translate" ]; then
    echo "ck-translate depends directly on:"; echo "$translate"; fail=1
fi
for dir in crates/*/; do
    crate=$(basename "$dir")
    case "$crate" in ck-server | cooker) continue ;; esac
    if ! crate_tree=$(tree "$crate"); then
        echo "cargo tree -p $crate failed" >&2
        exit 2
    fi
    if [ "$crate" != ck-model-catalog ] && printf '%s\n' "$crate_tree" | grep -qE '^ck-model-catalog '; then
        echo "$crate depends on ck-model-catalog"; fail=1
    fi
    if [ "$crate" != ck-translate ] && printf '%s\n' "$crate_tree" | grep -qE '^ck-translate '; then
        echo "$crate depends on ck-translate"; fail=1
    fi
done
[ "$fail" -eq 0 ] && echo "crate dependency directions hold"
exit "$fail"
