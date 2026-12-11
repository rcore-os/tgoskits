#!/usr/bin/env bash
#
# Stages the guest-side kexec self-build flow and a fresh source archive into
# the persistent rootfs overlay. The guest compiles the new kernel with its own
# toolchain and hands the artifact to the kexec loader without host help.

set -euo pipefail

app_dir="${STARRY_APP_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"
workspace="${STARRY_WORKSPACE:?STARRY_WORKSPACE is required}"
overlay="${STARRY_OVERLAY_DIR:?STARRY_OVERLAY_DIR is required}"

mkdir -p "$overlay/usr/bin"

install -m 0755 "$app_dir/guest/selfbuild-kexec.sh" "$overlay/usr/bin/selfbuild-kexec.sh"
install -m 0644 "$app_dir/guest/kexec-switch.c" "$overlay/usr/bin/kexec-switch.c"
install -m 0644 "$app_dir/guest/kexec-selfbuild-verify.c" "$overlay/usr/bin/kexec-selfbuild-verify.c"

# Ship the exact current checkout so the guest builds with the kexec loader
# instead of whatever source snapshot the rootfs image carries.
tar -C "$workspace" \
    --exclude=.git \
    --exclude=target \
    --exclude=tmp \
    --exclude=.tgos-images \
    --exclude=.cache \
    --exclude=download \
    --exclude=.idea \
    --exclude=.vscode \
    -cf "$overlay/opt/tgoskits-src.tar" .
