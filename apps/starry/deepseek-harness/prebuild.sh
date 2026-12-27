#!/usr/bin/env bash
set -euo pipefail

app_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
arch="${STARRY_ARCH:?prebuild: STARRY_ARCH required}"
overlay="${STARRY_OVERLAY_DIR:?prebuild: STARRY_OVERLAY_DIR required}"
if [[ "$arch" != x86_64 ]]; then
    echo "prebuild: DeepSeek Harness is configured for x86_64, not $arch" >&2
    exit 1
fi
if ! command -v npm >/dev/null; then
    echo 'prebuild: host npm 10 or later is required to select Linux x64 musl packages' >&2
    exit 1
fi

if ! command -v x86_64-linux-musl-g++ >/dev/null; then
    echo 'prebuild: x86_64-linux-musl-g++ is required to build node-pty for Alpine' >&2
    exit 1
fi

node_dir="$app_dir/../node-lang"
STARRY_APP_DIR="$node_dir" NODE_LANG_NODE_MAJOR=24 NODE_LANG_WITH_BASH=1 bash "$node_dir/prebuild.sh"
# The Node app also installs its own test programs, which DSH does not use.
rm -- "$overlay/usr/bin/"{node-carpet.js,node-cli-carpet.sh,run_node_carpet.sh}

# Install Linux/musl native addons even when the host itself uses glibc.
install_dir="$overlay/opt/deepseek-harness"
mkdir -p "$install_dir"
cp "$app_dir/"package{,-lock}.json "$install_dir/"
(
    cd "$install_dir"
    npm ci --ignore-scripts --no-audit --no-fund --include=dev --include=optional --os=linux --cpu=x64 --libc=musl
    # node-pty ships a glibc-only Linux x64 addon. Its lazy fcntl64 call
    # crashes both sides of forkpty on musl, even though require() succeeds.
    cd node_modules
    x86_64-linux-musl-g++ -std=c++17 -O2 -fPIC -shared -pthread -fstack-protector-strong \
        -Inode-api-headers/include -Inode-addon-api node-pty/src/unix/pty.cc -lutil \
        -o node-pty/prebuilds/linux-x64/pty.node
)
for required_file in \
    @deepseek-ai/dsh/lib/bin.js \
    node-addon-require-builtin-linux-x64-musl/prebuilt/linux-x64-musl-napi-v9.node
do
    if [[ ! -f "$install_dir/node_modules/$required_file" ]]; then
        echo "prebuild: npm did not install $required_file" >&2
        exit 1
    fi
done

install -Dm0755 "$app_dir/dsh.sh" "$overlay/usr/bin/dsh"
install -Dm0755 "$app_dir/dsh-web.sh" "$overlay/usr/bin/dsh-web"
install -m0644 "$app_dir/"{web-smoke.mjs,web-permissions.patch.yml} "$install_dir/"
