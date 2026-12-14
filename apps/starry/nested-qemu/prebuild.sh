#!/usr/bin/env bash
set -euo pipefail
app=${STARRY_APP_DIR:?}
dst=${STARRY_OVERLAY_DIR:?}/usr/libexec/nested-qemu
assets=${NESTED_ASSETS:?use apps/starry/nested-qemu/run.sh}
qemu=$(realpath "$(command -v qemu-system-riscv64)")
bios=$(dirname "$qemu")/../share/qemu/opensbi-riscv64-generic-fw_dynamic.bin
mkdir -p "$dst/lib"
install -m755 "$qemu" "$dst/qemu-system-riscv64"
# Keep the host QEMU's loader and libraries private to this application.
deps=$(ldd "$qemu")
if grep -q '=> not found' <<<"$deps"; then
    printf '%s\n' "$deps" >&2
    exit 1
fi
mapfile -t libs < <(awk '$2=="=>" && $3 ~ /^\// {print $3} $1 ~ /^\// {print $1}' <<<"$deps")
for lib in "${libs[@]}"; do
    install -m755 "$lib" "$dst/lib/"
done
test -x "$dst/lib/ld-linux-x86-64.so.2"
install -m644 "$bios" "$dst/opensbi.bin"
install -m644 "$assets"/{inner.bin,boot-id} "$dst/"
if [[ ${NESTED_HANDOFF:-} == 1 ]]; then
    install -m644 "$assets/guest.img" "$dst/"
    python3 -I "$app/kexec/profile.py" "$NESTED_KEXEC_TREE/test-suit/starryos/qemu" "$dst"
else
    install -m644 "$assets/init.cpio" "$dst/"
fi
install -m755 "$app"/{start.sh,boot.sh} "$dst/"
if [[ ${NESTED_CODEX:-} == 1 ]]; then
    cli="$STARRY_WORKSPACE/apps/starry/codex-cli"
    : "${CODEX_TEST_API_BASE:?mock server required}"
    STARRY_APP_DIR="$cli" bash "$cli/prebuild.sh"
    install -m755 "$app/codex.sh" "$dst/"
fi
