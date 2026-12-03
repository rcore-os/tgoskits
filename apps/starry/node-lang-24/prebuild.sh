#!/usr/bin/env bash
# prebuild.sh — Node 24 variant of the node-lang app.
#
# Reuse the node-lang carpet sources and runner, but provision Node 24 from
# Alpine v3.23. Keeping the variant in a sibling app means node-lang continues
# to pin Node 22 (Alpine v3.22) while both versions are exercised by the same
# 367-check carpet.
set -euo pipefail

app_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

export NODE_ALPINE_BRANCH=v3.23
export NODE_LANG_ASSETS_DIR="$app_dir/../node-lang/node"

exec bash "$app_dir/../node-lang/prebuild.sh"
