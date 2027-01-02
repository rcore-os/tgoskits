#!/bin/sh
set -eu

root="${TMPDIR:-/tmp}/kimi-smoke.$$"
mkdir -p "$root/home"
trap 'rm -rf "$root"' EXIT
export HOME="$root/home"
export XDG_CONFIG_HOME="$root/home/.config"
export XDG_CACHE_HOME="$root/home/.cache"
export XDG_DATA_HOME="$root/home/.local/share"

version="$(kimi --version 2>&1)" || {
    printf '%s\n' "$version"
    echo KIMI_OFFLINE_FAILED
    exit 1
}
echo "kimi --version: $version"
case "$version" in
    *2.11.1*) ;;
    *)
        echo "unexpected kimi version"
        echo KIMI_OFFLINE_FAILED
        exit 1
        ;;
esac

help="$(kimi --help 2>&1)" || {
    printf '%s\n' "$help"
    echo KIMI_OFFLINE_FAILED
    exit 1
}
if ! printf '%s\n' "$help" | grep -q -- '--prompt'; then
    printf '%s\n' "$help"
    echo "kimi --help did not list --prompt"
    echo KIMI_OFFLINE_FAILED
    exit 1
fi
echo "kimi --help: prompt option present"
echo KIMI_OFFLINE_PASSED
