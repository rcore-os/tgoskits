#!/usr/bin/env bash
set -euo pipefail

app_dir="${STARRY_APP_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)}"
workspace="${STARRY_WORKSPACE:-$(cd "$app_dir/../../.." && pwd)}"
arch="${STARRY_ARCH:?prebuild: STARRY_ARCH required}"
overlay="${STARRY_OVERLAY_DIR:?prebuild: STARRY_OVERLAY_DIR required}"

# shellcheck source=../node-provision-common/node-provision.sh
source "$app_dir/../node-provision-common/node-provision.sh"

main() {
    check_target
    node_prepare_runtime 24 1 NODE_MAJOR "$workspace"
    prepare_build_directory
    build_application "$lock_cache" "$build_dir"
    node_stage_runtime 1
    install_application "$build_dir" "$overlay/opt/deepseek-harness"
}

check_target() {
    if [[ "$arch" != x86_64 ]]; then
        echo "prebuild: DeepSeek Harness is configured for x86_64, not $arch" >&2
        exit 1
    fi
    local tool
    for tool in node npm x86_64-linux-musl-g++ sha256sum flock; do
        if ! command -v "$tool" >/dev/null; then
            echo "prebuild: $tool is required to build DeepSeek Harness for Linux x64 musl" >&2
            exit 1
        fi
    done
    npm_version="$(npm --version)"
    local npm_major npm_minor
    IFS=. read -r npm_major npm_minor _ <<< "$npm_version"
    if (( npm_major < 10 || (npm_major == 10 && npm_minor < 6) )); then
        echo "prebuild: npm 10.6 or later is required for Linux x64 musl selection" >&2
        exit 1
    fi
}

prepare_build_directory() {
    local manifest_digest node_version
    manifest_digest="$(sha256sum < "$app_dir/package.json")"
    node_version="$(node --version)"
    lock_cache="$workspace/target/deepseek-harness/locks/linux-x64-musl/$node_version/npm-$npm_version/${manifest_digest%% *}"
    mkdir -p "$lock_cache"
    build_dir="$(mktemp -d "$lock_cache/build.XXXXXX")"
    trap 'rm -rf -- "$build_dir"' EXIT
    cp "$app_dir/package.json" "$build_dir/"
}

build_application() (
    local lock_cache="$1" build_dir="$2"
    local cached_lock="$lock_cache/package-lock.json"
    local -a npm_flags=(--ignore-scripts --no-audit --no-fund --package-lock
        --include=dev --include=optional --os=linux --cpu=x64 --libc=musl)

    # Keep the first successful resolution for this key, even if two builds start cold.
    exec 9>"$lock_cache/.build-lock"
    flock 9
    cd "$build_dir"
    if [[ -f "$cached_lock" ]]; then
        echo "prebuild: reusing cached DSH npm lock"
        cp "$cached_lock" .
    else
        echo "prebuild: resolving DSH npm lock"
        npm install --package-lock-only "${npm_flags[@]}"
    fi
    if ! npm ci "${npm_flags[@]}"; then
        echo "prebuild: DSH npm ci failed; check the npm cache and $cached_lock" >&2
        exit 1
    fi
    build_musl_pty
    check_application_files
    if [[ ! -f "$cached_lock" ]]; then
        # Publish only after installation and native compilation succeed.
        mv -- package-lock.json "$cached_lock"
    fi
)

build_musl_pty() (
    cd node_modules
    # The glibc Linux prebuild loads on musl, but hits an unresolved fcntl64 after forkpty.
    x86_64-linux-musl-g++ -std=c++17 -O2 -fPIC -shared -pthread -fstack-protector-strong \
        -Inode-api-headers/include -Inode-addon-api node-pty/src/unix/pty.cc -lutil \
        -o node-pty/prebuilds/linux-x64/pty.node
)

check_application_files() {
    local path
    for path in \
        @deepseek-ai/dsh/lib/bin.js \
        node-addon-require-builtin-linux-x64-musl/prebuilt/linux-x64-musl-napi-v9.node
    do
        if [[ ! -f "node_modules/$path" ]]; then
            echo "prebuild: npm did not install $path" >&2
            exit 1
        fi
    done
}

install_application() {
    local build_dir="$1" install_dir="$2"
    local pty_dir="$build_dir/node_modules/node-pty"
    local pty_dest="$install_dir/node_modules/node-pty"
    mkdir -p "$install_dir"
    tar -C "$build_dir" --exclude=package-lock.json --exclude=.package-lock.json \
        --exclude=npm-shrinkwrap.json --exclude=node_modules/node-api-headers \
        --exclude=node_modules/node-addon-api --exclude=node_modules/node-pty -cf - node_modules | tar -xf - -C "$install_dir"
    # Keep only the Node entry point and the target addon from node-pty.
    mkdir -p "$pty_dest"
    cp -a "$pty_dir/"{lib,package.json,LICENSE} "$pty_dest/"
    install -Dm0755 "$pty_dir/prebuilds/linux-x64/pty.node" "$pty_dest/prebuilds/linux-x64/pty.node"

    install -m0644 "$build_dir/package.json" "$app_dir/web-smoke.mjs" "$install_dir/"
    install -Dm0755 "$app_dir/dsh.sh" "$overlay/usr/bin/dsh"
    install -Dm0755 "$app_dir/dsh-web.sh" "$overlay/usr/bin/dsh-web"
}

main "$@"
