#!/usr/bin/env bash
set -euo pipefail

xtask=(cargo xtask)
if [[ "${USE_XTASK_BIN:-}" == "true" ]]; then
  xtask=(target/debug/tg-xtask)
fi

run_incremental() {
  local check="$1" ref="$2" merge_base
  if merge_base="$(python3 scripts/test/ci_git_base.py --base="$ref")" \
    && [[ -n "$merge_base" ]]; then
    "${xtask[@]}" "$check" --since "$merge_base"
    return
  fi

  printf '%s: no verified incremental base; running the full check\n' "$check" >&2
  "${xtask[@]}" "$check"
}

case "${1:-}" in
  clippy)
    run_incremental clippy "${SINCE_REF:-}"
    ;;
  std)
    # GPT growth tests use sfdisk from the fdisk package to create and verify images.
    export PATH="${PATH}:/usr/sbin:/sbin"
    if ! command -v sfdisk >/dev/null 2>&1; then
      if [[ "${TGOSKITS_PREBUILT_CONTAINER:-}" == 1 ]]; then
        echo "error: prepared container is missing sfdisk (fdisk); rebuild the CI image" >&2
        exit 1
      fi
      apt_get=(apt-get)
      if [[ "$(id -u)" != "0" ]]; then
        apt_get=(sudo -n apt-get)
      fi
      "${apt_get[@]}" update
      "${apt_get[@]}" install -y --no-install-recommends fdisk
    fi
    command -v sfdisk

    if [[ $# -gt 1 ]]; then
      run_incremental test "$2"
    else
      "${xtask[@]}" test
    fi
    bash apps/starry/linux-perf/test-download.sh
    "${xtask[@]}" cross-test --arch aarch64 -p task-switch --no-default-features
    cargo test -p qperf --test reg
    python3 tools/qperf/tests/prebuild.py
    ;;
  *)
    echo "usage: bash scripts/test/ci_workspace.sh {clippy|std [base]}" >&2
    exit 2
    ;;
esac
