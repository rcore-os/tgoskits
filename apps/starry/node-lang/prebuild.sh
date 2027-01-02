#!/usr/bin/env bash
set -euo pipefail

app_dir="${STARRY_APP_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"
workspace="${STARRY_WORKSPACE:-$(cd "$app_dir/../../.." && pwd)}"
overlay_dir="${STARRY_OVERLAY_DIR:?prebuild: STARRY_OVERLAY_DIR required}"

# shellcheck source=../node-provision-common/node-provision.sh
source "$app_dir/../node-provision-common/node-provision.sh"

main() {
    local node_major="${NODE_LANG_NODE_MAJOR:-24}" with_bash="${NODE_LANG_WITH_BASH:-0}"
    node_prepare_runtime "$node_major" "$with_bash" NODE_LANG_NODE_MAJOR "$workspace"
    node_stage_runtime "$with_bash"
    stage_shared_node_helper
    stage_carpet_suite
    stage_watch_service_scenario
    echo "prebuild: staged Node.js runtime, carpet, and watch-service scenario"
}

stage_shared_node_helper() {
    # node-bounded-run.sh is the single bounded-execution helper shared by the
    # carpet runner and the watch-service scenario. Both entry points load it
    # from beside themselves, so it is staged exactly once here (PR #3495
    # removed the inline fallback, which makes the helper mandatory).
    install -Dm0644 "$app_dir/node/node-bounded-run.sh" "$overlay_dir/usr/bin/node-bounded-run.sh"
}

stage_carpet_suite() {
    # stage the carpet suite + process/watch suite + the on-target runner under /usr/bin
    install -Dm0644 "$app_dir/node/node-carpet.js"        "$overlay_dir/usr/bin/node-carpet.js"
    install -Dm0644 "$app_dir/node/node-process-watch.js" "$overlay_dir/usr/bin/node-process-watch.js"
    install -Dm0644 "$app_dir/node/node-cli-carpet.sh"    "$overlay_dir/usr/bin/node-cli-carpet.sh"
    install -Dm0755 "$app_dir/node/run_node_carpet.sh"    "$overlay_dir/usr/bin/run_node_carpet.sh"
}

# Stage the opt-in persistent-service restart scenario (see
# qemu-x86_64-watch-service.toml and the watch-service section of README.md).
# Kept separate from the default on-target carpet gate (not called by
# run_node_carpet.sh). The shared helper is staged once by
# stage_shared_node_helper, which main calls first.
stage_watch_service_scenario() {
    install -Dm0644 "$app_dir/node/watch-service-target.cjs"      "$overlay_dir/usr/bin/watch-service-target.cjs"
    install -Dm0644 "$app_dir/node/watch-service-driver.cjs"      "$overlay_dir/usr/bin/watch-service-driver.cjs"
    install -Dm0755 "$app_dir/node/node-watch-service-restart.sh" "$overlay_dir/usr/bin/node-watch-service-restart.sh"
}

main "$@"
