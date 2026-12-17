#!/usr/bin/env bash
set -euo pipefail

workspace="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
cd -- "$workspace"

app_dir="apps/arceos/component-bench"

usage() {
    printf '%s\n' \
        "usage:" \
        "  $0 board [cargo xtask arceos board args...]"
}

case "${1:-}" in
    board)
        shift
        exec cargo xtask arceos board \
            --config "$app_dir/build-aarch64-unknown-none-softfloat.toml" \
            --board-config "$app_dir/board-orangepi-5-plus.toml" \
            --smp 1 \
            "$@"
        ;;
    -h | --help)
        usage
        exit 0
        ;;
    "")
        usage >&2
        exit 2
        ;;
    *)
        printf 'unsupported benchmark target: %s\n' "$1" >&2
        usage >&2
        exit 2
        ;;
esac
