#!/usr/bin/env bash
set -euo pipefail
app=${STARRY_APP_DIR:?}
dst=${STARRY_OVERLAY_DIR:?}/usr/libexec/nested-qemu
assets=${NESTED_ASSETS:?use apps/starry/nested-qemu/run.sh}
bash "$app/bundle.sh" riscv64 "$dst"
install -m644 "$assets"/{inner.bin,boot-id,init.cpio} "$dst/"
install -m755 "$app"/{start.sh,boot.sh} "$dst/"
if [[ ${NESTED_CODEX:-} == 1 ]]; then
    cli="$STARRY_WORKSPACE/apps/starry/codex-cli"
    : "${CODEX_TEST_API_BASE:?mock server required}"
    STARRY_APP_DIR="$cli" bash "$cli/prebuild.sh"
    install -m755 "$app/codex.sh" "$dst/"
fi
