#!/usr/bin/env bash
set -euo pipefail
app=${STARRY_APP_DIR:?}
dst=${STARRY_OVERLAY_DIR:?}/usr/libexec/nested-qemu
assets=${NESTED_ASSETS:?use apps/starry/nested-qemu/run.sh}
inner_arch=$(cat "$assets/inner-arch")
qemu=$(command -v "qemu-system-$inner_arch") || {
    echo "missing qemu-system-$inner_arch in the build environment" >&2
    exit 1
}
qemu=$(realpath "$qemu")
qemu_data=$(dirname "$qemu")/../share/qemu
mkdir -p "$dst/lib"
install -m755 "$qemu" "$dst/qemu-system-$inner_arch"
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
case "$inner_arch" in
    riscv64)
        install -m644 "$qemu_data/opensbi-riscv64-generic-fw_dynamic.bin" "$dst/opensbi.bin"
        install -m644 "$assets"/{inner.bin,init.cpio} "$dst/"
        ;;
    x86_64|loongarch64)
        if [[ $inner_arch == x86_64 ]]; then
            mkdir -p "$dst/qemu-data"
            for rom in kvmvapic.bin bios-256k.bin; do
                install -m644 "$qemu_data/$rom" "$dst/qemu-data/"
            done
        fi
        install -m644 "$assets"/OVMF_{CODE,VARS}.fd "$dst/"
        cp -a "$assets/esp" "$dst/"
        ;;
    aarch64)
        install -m644 "$assets"/{inner.bin,init.cpio} "$dst/"
        ;;
    *) echo "unsupported inner architecture: $inner_arch" >&2; exit 2 ;;
esac
install -m644 "$assets"/{boot-id,inner-arch} "$dst/"
install -m755 "$app"/{start.sh,boot.sh} "$dst/"
if [[ ${NESTED_CODEX:-} == 1 ]]; then
    cli="$STARRY_WORKSPACE/apps/starry/codex-cli"
    : "${CODEX_TEST_API_BASE:?mock server required}"
    STARRY_APP_DIR="$cli" bash "$cli/prebuild.sh"
    install -m755 "$app/codex.sh" "$dst/"
fi
