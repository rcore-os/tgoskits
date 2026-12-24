#!/usr/bin/env bash
# Use the loader and libraries from the same installation as the emulator.
set -euo pipefail
qemu=${1:?QEMU executable required}
dst=${2:?library directory required}
deps=$(ldd "$qemu")
if grep -q '=> not found' <<<"$deps"; then
    printf '%s\n' "$deps" >&2
    exit 1
fi
mapfile -t libs < <(awk '$2=="=>" && $3 ~ /^\// {print $3} $1 ~ /^\// {print $1}' <<<"$deps")
for lib in "${libs[@]}"; do
    install -m755 "$lib" "$dst/"
done
