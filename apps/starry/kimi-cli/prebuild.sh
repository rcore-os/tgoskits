#!/usr/bin/env bash
set -euo pipefail

app_dir="${STARRY_APP_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"
workspace="${STARRY_WORKSPACE:-$(cd "$app_dir/../../.." && pwd)}"
arch="${STARRY_ARCH:?prebuild: STARRY_ARCH required}"
overlay="${STARRY_OVERLAY_DIR:?prebuild: STARRY_OVERLAY_DIR required}"

# shellcheck source=../node-provision-common/node-provision.sh
source "$app_dir/../node-provision-common/node-provision.sh"

KIMI_CLI_VERSION="2.11.1"

main() {
    check_target
    node_prepare_runtime 24 1 NODE_MAJOR "$workspace"
    prepare_build_directory
    build_application
    node_stage_runtime 1
    install_application
}

check_target() {
    if [[ "$arch" != x86_64 ]]; then
        echo "prebuild: Kimi Code CLI is configured for x86_64, not $arch" >&2
        exit 1
    fi
    local tool
    for tool in node npm sha256sum flock; do
        if ! command -v "$tool" >/dev/null; then
            echo "prebuild: $tool is required to build Kimi Code CLI for Linux x64 musl" >&2
            exit 1
        fi
    done
    local node_version
    node_version="$(node --version)"
    node_version="${node_version#v}"
    if ! awk -v v="$node_version" 'BEGIN { split(v, a, "."); exit !((a[1] > 24) || (a[1] == 24 && a[2] >= 15)) }'; then
        echo "prebuild: Node.js 24.15 or later is required by @moonshot-ai/kimi-code, got $node_version" >&2
        exit 1
    fi
    npm_version="$(npm --version)"
    local npm_major npm_minor
    IFS=. read -r npm_major npm_minor _ <<< "$npm_version"
    if (( npm_major < 10 || (npm_major == 10 && npm_minor < 6) )); then
        echo "prebuild: npm 10.6 or later is required for Linux x64 musl selection" >&2
        exit 1
    fi
}

prepare_build_directory() {
    local manifest_digest node_version npm_version
    manifest_digest="$(sha256sum < "$app_dir/package.json")"
    node_version="$(node --version)"
    npm_version="$(npm --version)"
    lock_cache="$workspace/target/kimi-cli/locks/linux-x64-musl/$node_version/npm-$npm_version/${manifest_digest%% *}"
    mkdir -p "$lock_cache"
    build_dir="$(mktemp -d "$lock_cache/build.XXXXXX")"
    trap 'rm -rf -- "$build_dir"' EXIT
    cp "$app_dir/package.json" "$build_dir/"
}

build_application() (
    local cached_lock="$lock_cache/package-lock.json"
    local -a npm_flags=(--ignore-scripts --no-audit --no-fund --package-lock
        --os=linux --cpu=x64 --libc=musl)

    # Keep the first successful resolution for this key, even if two builds start cold.
    exec 9>"$lock_cache/.build-lock"
    flock 9
    cd "$build_dir"
    if [[ -f "$cached_lock" ]]; then
        echo "prebuild: reusing cached Kimi Code CLI npm lock"
        cp "$cached_lock" .
    else
        echo "prebuild: resolving Kimi Code CLI npm lock"
        npm install --package-lock-only "${npm_flags[@]}"
    fi
    if ! npm ci "${npm_flags[@]}"; then
        echo "prebuild: Kimi Code CLI npm ci failed; check the npm cache and $cached_lock" >&2
        exit 1
    fi
    check_application_files
    if [[ ! -f "$cached_lock" ]]; then
        # Publish only after installation and the file checks succeed.
        mv -- package-lock.json "$cached_lock"
    fi
)

check_application_files() {
    local path installed
    for path in \
        @moonshot-ai/kimi-code/dist/main.mjs \
        @moonshot-ai/kimi-code/package.json
    do
        if [[ ! -f "node_modules/$path" ]]; then
            echo "prebuild: npm did not install $path" >&2
            exit 1
        fi
    done
    installed="$(node -p "require('./node_modules/@moonshot-ai/kimi-code/package.json').version")"
    if [[ "$installed" != "$KIMI_CLI_VERSION" ]]; then
        echo "prebuild: expected @moonshot-ai/kimi-code $KIMI_CLI_VERSION, got $installed" >&2
        exit 1
    fi
}

install_application() {
    local install_dir="$overlay/opt/kimi-cli"
    mkdir -p "$install_dir"
    tar -C "$build_dir" --exclude=package-lock.json --exclude=.package-lock.json \
        --exclude=npm-shrinkwrap.json -cf - node_modules | tar -xf - -C "$install_dir"
    install -m0644 "$build_dir/package.json" "$install_dir/"
    install -Dm0755 "$app_dir/kimi.sh" "$overlay/usr/bin/kimi"
    install -Dm0755 "$app_dir/kimi-smoke.sh" "$overlay/usr/bin/kimi-smoke.sh"
}

main "$@"
