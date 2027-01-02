#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
workspace="$(cd "$script_dir/../../.." && pwd)"
default_rootfs="$workspace/target/axbuild/rootfs/rootfs-x86_64-alpine.img"
rootfs="$default_rootfs"
auth_json="${CODEX_AUTH_JSON:-}"
proxy_url="${CODEX_ONLINE_PROXY:-}"
env_file=""
ca_cert="${SSL_CERT_FILE:-/etc/ssl/certs/ca-certificates.crt}"

usage() {
    cat <<EOF
Usage: $(basename "$0") [OPTIONS]

Prepare a local rootfs for the Starry Codex CLI example.

Options:
  --auth-json PATH     Host auth.json to inject as /root/.codex/auth.json
                       (default: CODEX_AUTH_JSON when set; otherwise omitted)
  --proxy URL          Write /root/.codex/starry-online-env with HTTP(S)/ALL proxy exports
                       (default: CODEX_ONLINE_PROXY when set)
  --env-file PATH      Inject an existing shell env file as /root/.codex/starry-online-env
  --rootfs PATH        Rootfs image to update for the example
                       (default: target/axbuild/rootfs/rootfs-x86_64-alpine.img)
  --ca-cert PATH       CA bundle to inject as /etc/ssl/certs/ca-certificates.crt
                       (default: SSL_CERT_FILE or /etc/ssl/certs/ca-certificates.crt)
  -h, --help           Show this help

Example:
  apps/starry/codex-cli/prepare_codex_rootfs.sh \\
    --rootfs target/axbuild/rootfs/rootfs-x86_64-alpine.img \\
    --auth-json target/auth.json \\
    --proxy http://10.0.2.2:7890
EOF
}

need_cmd() {
    if ! command -v "$1" >/dev/null 2>&1; then
        echo "error: required command not found: $1" >&2
        exit 1
    fi
}

shell_quote() {
    local value="$1"
    printf "'%s'" "${value//\'/\'\\\'\'}"
}

workspace_path() {
    local path="$1"
    if [[ "$path" = /* ]]; then
        printf '%s\n' "$path"
    else
        printf '%s/%s\n' "$workspace" "$path"
    fi
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --auth-json)
            auth_json="$2"
            shift 2
            ;;
        --proxy)
            proxy_url="$2"
            shift 2
            ;;
        --env-file)
            env_file="$2"
            shift 2
            ;;
        --rootfs)
            rootfs="$2"
            shift 2
            ;;
        --ca-cert)
            ca_cert="$2"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "error: unknown argument: $1" >&2
            usage >&2
            exit 1
            ;;
    esac
done

if [[ -n "$auth_json" ]]; then
    auth_json="$(workspace_path "$auth_json")"
fi
rootfs="$(workspace_path "$rootfs")"
ca_cert="$(workspace_path "$ca_cert")"
if [[ -n "$env_file" ]]; then
    env_file="$(workspace_path "$env_file")"
fi

need_cmd cmp
need_cmd cp
need_cmd debugfs
need_cmd grep
need_cmd install
need_cmd mktemp
need_cmd stat

if [[ -n "$auth_json" && ! -f "$auth_json" ]]; then
    echo "error: auth.json not found: $auth_json" >&2
    echo "       pass --auth-json PATH, set CODEX_AUTH_JSON, or omit auth for offline examples" >&2
    exit 1
fi

ensure_default_rootfs() {
    if [[ ! -f "$default_rootfs" ]]; then
        echo "Default rootfs not found; preparing the x86_64 Alpine rootfs..."
        (cd "$workspace" && cargo xtask starry rootfs --arch x86_64)
    fi
    if [[ ! -f "$default_rootfs" ]]; then
        echo "error: default rootfs not found: $default_rootfs" >&2
        exit 1
    fi
}

source_rootfs="$rootfs"
if [[ ! -f "$source_rootfs" ]]; then
    ensure_default_rootfs
    source_rootfs="$default_rootfs"
fi

"$script_dir/prepare_codex_assets.sh"

codex_bin="$workspace/target/codex/assets/codex"
rg_bin="$workspace/target/codex/assets/rg"
if [[ ! -x "$codex_bin" || ! -x "$rg_bin" ]]; then
    echo "error: Codex assets are missing after prepare_codex_assets.sh" >&2
    exit 1
fi

mkdir -p "$(dirname "$rootfs")"
# Keep the verified image on the destination filesystem for a single rename.
tmp_dir="$(mktemp -d "$(dirname "$rootfs")/.starry-codex-rootfs.XXXXXX")"
cleanup() {
    rm -rf "$tmp_dir"
}
trap cleanup EXIT

overlay="$tmp_dir/overlay"
mkdir -p "$overlay/usr/local/bin" "$overlay/root/.codex"
install -m 0755 "$codex_bin" "$overlay/usr/local/bin/codex"
install -m 0755 "$rg_bin" "$overlay/usr/local/bin/rg"
install -Dm0755 "$script_dir/tests/offline-smoke.sh" "$overlay/usr/bin/codex-offline-smoke.sh"
if [[ -n "$auth_json" ]]; then
    install -m 0600 "$auth_json" "$overlay/root/.codex/auth.json"
fi

if [[ -n "$env_file" ]]; then
    if [[ ! -f "$env_file" ]]; then
        echo "error: env file not found: $env_file" >&2
        exit 1
    fi
    install -m 0644 "$env_file" "$overlay/root/.codex/starry-online-env"
elif [[ -n "$proxy_url" ]]; then
    quoted_proxy="$(shell_quote "$proxy_url")"
    cat > "$overlay/root/.codex/starry-online-env" <<EOF
export HTTP_PROXY=$quoted_proxy
export HTTPS_PROXY=$quoted_proxy
export ALL_PROXY=$quoted_proxy
export http_proxy=$quoted_proxy
export https_proxy=$quoted_proxy
export all_proxy=$quoted_proxy
export NO_PROXY='localhost,127.0.0.1,::1'
export no_proxy='localhost,127.0.0.1,::1'
EOF
    chmod 0644 "$overlay/root/.codex/starry-online-env"
fi

if [[ -f "$ca_cert" ]]; then
    mkdir -p "$overlay/etc/ssl/certs"
    install -m 0644 "$ca_cert" "$overlay/etc/ssl/certs/ca-certificates.crt"
else
    echo "warning: CA bundle not found at $ca_cert; relying on the base rootfs CA bundle" >&2
fi

tmp_rootfs="$tmp_dir/rootfs.img"
cp --reflink=auto "$source_rootfs" "$tmp_rootfs" 2>/dev/null || cp "$source_rootfs" "$tmp_rootfs"

# Use relative host paths in debugfs commands even when the destination contains spaces.
cd "$overlay"
find . -type f | sort > "$tmp_dir/files"
debugfs_script="$tmp_dir/inject.debugfs"
{
    find . -type d | sort | while IFS= read -r dir; do
        rel="${dir#.}"
        [[ -z "$rel" ]] && continue
        # Repeating mkdir on an existing directory can leave an orphan inode in debugfs 1.47.0.
        info="$(LC_ALL=C debugfs -R "stat $rel" "$tmp_rootfs" 2>&1)"
        if [[ "$info" == *"File not found"* ]]; then
            printf 'mkdir %s\n' "$rel"
        elif [[ "$info" != *"Type: directory"* ]]; then
            echo "error: cannot verify rootfs directory $rel: $info" >&2
            exit 1
        fi
    done
    while IFS= read -r file; do
        rel="${file#.}"
        mode="$(stat -c '%a' "$file")"
        printf 'rm %s\n' "$rel"
        printf 'write %s %s\n' "$file" "$rel"
        printf 'sif %s mode 0100%s\n' "$rel" "$mode"
    done < "$tmp_dir/files"
    printf 'quit\n'
} > "$debugfs_script"

debugfs_log="$tmp_dir/debugfs.log"
if ! debugfs -w -f "$debugfs_script" "$tmp_rootfs" >"$debugfs_log" 2>&1; then
    cat "$debugfs_log" >&2
    exit 1
fi

# debugfs can exit successfully after a short write, even with the expected inode size.
while IFS= read -r file; do
    rel="${file#.}"
    mode="$(stat -c '%a' "$file")"
    if ! LC_ALL=C debugfs -R "stat $rel" "$tmp_rootfs" 2>>"$debugfs_log" |
        grep -E "Type: +regular +Mode: +0$mode " >/dev/null ||
        ! debugfs -R "cat $rel" "$tmp_rootfs" 2>>"$debugfs_log" | cmp -s "$file" -; then
        echo "error: failed to verify $rel in the prepared rootfs" >&2
        cat "$debugfs_log" >&2
        exit 1
    fi
done < "$tmp_dir/files"

mv -fT "$tmp_rootfs" "$rootfs"

display_rootfs="$rootfs"
case "$display_rootfs" in
    "$workspace"/*)
        display_rootfs="${display_rootfs#"$workspace"/}"
        ;;
esac

echo "Codex example rootfs ready:"
echo "  $rootfs"
echo
echo "Run the offline help example with:"
echo "  cargo xtask starry qemu --arch x86_64 \\"
echo "    --qemu-config apps/starry/codex-cli/qemu-x86_64.toml \\"
echo "    --rootfs $display_rootfs"
if [[ -n "$auth_json" ]]; then
    echo
    echo "Run the opt-in online syscall-hunt example with:"
    echo "  cargo xtask starry qemu --arch x86_64 \\"
    echo "    --qemu-config apps/starry/codex-cli/qemu-x86_64-codex-syscall-hunt.toml \\"
    echo "    --rootfs $display_rootfs"
fi
