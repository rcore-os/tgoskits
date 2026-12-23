#!/usr/bin/env bash
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
cd "$here/../../../.."
export QUEUE_ROUNDS=${QUEUE_ROUNDS:-10000000}
exec bash apps/starry/nested-qemu/kvm/run.sh "$here/measure.c" "$@"
