#!/usr/bin/env bash
set -euo pipefail

xtask=(cargo xtask)
if [[ "${USE_XTASK_BIN:-}" == "true" ]]; then
  xtask=(target/debug/tg-xtask)
fi

resolve_merge_base() {
  local ref="$1" commit merge_base
  if [[ -z "$ref" ]]; then
    return 1
  fi
  commit="$(git rev-parse --verify --end-of-options "${ref}^{commit}" 2>/dev/null)" || return 1
  merge_base="$(git merge-base "$commit" HEAD 2>/dev/null)" || return 1
  printf '%s\n' "$merge_base"
}

run_incremental() {
  local check="$1" ref="$2" merge_base
  if merge_base="$(resolve_merge_base "$ref")"; then
    "${xtask[@]}" "$check" --since "$merge_base"
    return
  fi

  if [[ -z "$ref" ]]; then
    printf '%s: the incremental base is empty; running the full check\n' "$check" >&2
  elif ! git rev-parse --verify --end-of-options "${ref}^{commit}" >/dev/null 2>&1; then
    printf '%s: the incremental base is unavailable in this checkout; running the full check\n' "$check" >&2
  else
    printf '%s: no common ancestor with HEAD can be verified in this checkout; running the full check\n' "$check" >&2
  fi
  "${xtask[@]}" "$check"
}

paths_changed_since() {
  local merge_base="$1"
  shift
  if [[ -z "$merge_base" ]]; then
    return 0
  fi
  git diff --name-only "$merge_base" HEAD -- "$@" | grep -q .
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

    merge_base=""
    if [[ $# -gt 1 ]]; then
      merge_base="$(resolve_merge_base "$2" || true)"
      run_incremental test "$2"
    else
      "${xtask[@]}" test
    fi

    if paths_changed_since "$merge_base" apps/starry/linux-perf; then
      bash apps/starry/linux-perf/test-download.sh
    fi
    if paths_changed_since "$merge_base" apps/arceos/task-switch; then
      "${xtask[@]}" cross-test --arch aarch64 -p task-switch --no-default-features
    fi
    if paths_changed_since "$merge_base" tools/qperf apps/qperf; then
      cargo test -p qperf --test reg
      python3 tools/qperf/tests/prebuild.py
    fi
    ;;
  *)
    echo "usage: bash scripts/test/ci_workspace.sh {clippy|std [base]}" >&2
    exit 2
    ;;
esac
