#!/bin/sh
set -eu

work_dir="${STARRY_CASE_WORK_DIR:?STARRY_CASE_WORK_DIR is required}"
runtime_root="$work_dir/linux-perf-runtime"

rm -rf "$runtime_root"
mkdir -p "$runtime_root"

# axbuild provides `apk` through the shared Alpine-trust wrapper. Resolve the
# complete dependency closure, verify and install it in one transaction. The
# final --root selects a fresh app-local tree while retaining the wrapper's
# repositories, keys and cache arguments. Use a minimum version because the
# stable repository removes superseded builds instead of retaining each revision.
apk add --initdb --root "$runtime_root" 'perf>=6.19.14-r0'
