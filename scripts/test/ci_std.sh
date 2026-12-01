#!/usr/bin/env bash
set -euo pipefail

# This repository consumer owns prerequisites and optional adjacent checks.
# Package selection, partitioning, profiles and failure collection belong to xtask.
with_auxiliary_checks=false
test_args=()
for argument in "$@"; do
  if [[ "$argument" == --with-auxiliary-checks ]]; then
    with_auxiliary_checks=true
  else
    test_args+=("$argument")
  fi
done

# GPT growth tests use sfdisk from the fdisk package to create and verify images.
export PATH="${PATH}:/usr/sbin:/sbin"
if ! command -v sfdisk >/dev/null 2>&1; then
  if [ "${TGOSKITS_PREBUILT_CONTAINER:-}" = 1 ]; then
    echo "error: prepared container is missing sfdisk (fdisk); rebuild the CI image" >&2
    exit 1
  fi
  apt_get=(apt-get)
  if [ "$(id -u)" != "0" ]; then
    apt_get=(sudo -n apt-get)
  fi
  "${apt_get[@]}" update
  "${apt_get[@]}" install -y --no-install-recommends fdisk
fi
command -v sfdisk
cargo xtask test "${test_args[@]}"
if [[ "$with_auxiliary_checks" == true ]]; then
  bash apps/starry/linux-perf/test-download.sh
  cargo xtask cross-test --arch aarch64 -p task-switch --no-default-features
  cargo test -p qperf --test reg
  python3 tools/qperf/tests/prebuild.py
fi
