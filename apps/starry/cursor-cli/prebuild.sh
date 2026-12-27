#!/usr/bin/env bash
set -euo pipefail

workspace="${STARRY_WORKSPACE:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)}"
app_dir="${STARRY_APP_DIR:-$workspace/apps/starry/cursor-cli}"
overlay_dir="${STARRY_OVERLAY_DIR:-}"
asset_dir="${CURSOR_CLI_ASSET_DIR:-$workspace/target/cursor-cli/assets}"
version="${CURSOR_CLI_VERSION:-2026.12.23-045d656}"

if [[ "${STARRY_ARCH:-x86_64}" != "x86_64" ]]; then
    echo "error: apps/starry/cursor-cli currently supports x86_64 only (got ${STARRY_ARCH:-})" >&2
    exit 1
fi
if [[ -z "$overlay_dir" ]]; then
    echo "error: STARRY_OVERLAY_DIR is required" >&2
    exit 1
fi

shell_quote() {
    local value="$1"
    printf "'%s'" "${value//\'/\'\\\'\'}"
}

resolve_host_lib() {
    local name="$1" candidate
    candidate="$(gcc -print-file-name="$name" 2>/dev/null || true)"
    if [[ -n "$candidate" && "$candidate" != "$name" && -f "$candidate" ]]; then
        printf '%s\n' "$candidate"
        return 0
    fi
    for candidate in \
        "/lib/x86_64-linux-gnu/$name" \
        "/usr/lib/x86_64-linux-gnu/$name" \
        "/lib/$name" \
        "/usr/lib/$name"; do
        if [[ -f "$candidate" ]]; then
            printf '%s\n' "$candidate"
            return 0
        fi
    done
    return 1
}

"$app_dir/prepare_cursor_assets.sh" --asset-dir "$asset_dir"
package_dir="$asset_dir/package-$version"
if [[ ! -x "$package_dir/cursor-agent" || ! -x "$package_dir/node" || ! -f "$package_dir/index.js" ]]; then
    echo "error: Cursor CLI assets are incomplete in $package_dir" >&2
    exit 1
fi

install -d "$overlay_dir/opt/cursor-agent"
cp -a "$package_dir/." "$overlay_dir/opt/cursor-agent/"

# The package ships glibc builds of its native addons but detect-libc still sees
# Alpine's musl loader. Node itself runs against the glibc runtime installed
# below, so make the two musl-named addon lookups resolve to the glibc builds.
for addon in merkle-tree-napi file_service; do
    src="$overlay_dir/opt/cursor-agent/$addon.linux-x64-gnu.node"
    if [[ ! -f "$src" ]]; then
        echo "error: missing Cursor native addon: $src" >&2
        exit 1
    fi
    cp -p "$src" "$overlay_dir/opt/cursor-agent/$addon.linux-x64-musl.node"
done

install -d "$overlay_dir/usr/local/bin"
install -m 0755 /dev/stdin "$overlay_dir/usr/local/bin/cursor-agent" <<'EOF'
#!/bin/sh
export CURSOR_INVOKED_AS=cursor-agent
if [ -z "${NODE_COMPILE_CACHE:-}" ] && [ -n "${HOME:-}" ]; then
    NODE_COMPILE_CACHE="${XDG_CACHE_HOME:-$HOME/.cache}/cursor-compile-cache"
    export NODE_COMPILE_CACHE
fi
exec /opt/cursor-agent/node --disable-sigusr1 --use-system-ca /opt/cursor-agent/index.js "$@"
EOF

# Cursor CLI is distributed as a glibc-linked Node.js runtime. Alpine's musl
# loader cannot start it, so install the small glibc runtime closure alongside
# the Cursor package. The glibc dynamic smoke app exercises the same PT_INTERP
# path on StarryOS.
for lib in libc.so.6 libm.so.6 libstdc++.so.6 libgcc_s.so.1 libdl.so.2 libpthread.so.0 libutil.so.1; do
    src="$(resolve_host_lib "$lib")" || {
        echo "error: required glibc runtime library not found: $lib" >&2
        exit 1
    }
    install -Dm0644 "$src" "$overlay_dir/lib/x86_64-linux-gnu/$lib"
done

for lib in libresolv.so.2 libnss_files.so.2 libnss_dns.so.2; do
    if src="$(resolve_host_lib "$lib")"; then
        install -Dm0644 "$src" "$overlay_dir/lib/x86_64-linux-gnu/$lib"
    fi
done

# Cursor probes /usr/bin/ldd text for the Alpine loader name before falling
# back to process.report. Our Node runtime itself uses the glibc loader below,
# so keep the original ldd behaviour while splitting the loader name in the
# file (the probe must not see that name as a literal).
install -Dm0755 /dev/stdin "$overlay_dir/usr/bin/ldd" <<'EOF'
#!/bin/sh
exec /lib/ld-m""usl-x86_64.so.1 --list "$@"
EOF

interp="$(readelf -l "$package_dir/node" | sed -n 's/.*Requesting program interpreter: \(.*\)]/\1/p' | head -n 1)"
if [[ -z "$interp" || ! -f "$interp" ]]; then
    echo "error: cannot locate the ELF interpreter for $package_dir/node" >&2
    exit 1
fi
install -Dm0755 "$(readlink -f "$interp")" "$overlay_dir$interp"

ca_cert="${SSL_CERT_FILE:-/etc/ssl/certs/ca-certificates.crt}"
if [[ -f "$ca_cert" ]]; then
    install -Dm0644 "$ca_cert" "$overlay_dir/etc/ssl/certs/ca-certificates.crt"
fi

install -Dm0755 /dev/stdin "$overlay_dir/usr/bin/cursor-cli-offline-smoke.sh" <<'SMOKEEOF'
#!/bin/sh
set -eu

export HOME=/tmp/cursor-cli-smoke-home
export USER=root
export SHELL=/bin/sh
export TERM=dumb
export NO_COLOR=1
export PATH=/usr/local/bin:/usr/bin:/bin:/sbin
export XDG_CACHE_HOME=/tmp/cursor-cli-smoke-cache

rm -rf "$HOME" "$XDG_CACHE_HOME" /tmp/cursor-cli-smoke
mkdir -p "$HOME" "$XDG_CACHE_HOME" /tmp/cursor-cli-smoke

cursor-agent --disable-auto-update --version > /tmp/cursor-cli-smoke/version.txt
cat /tmp/cursor-cli-smoke/version.txt
cursor-agent --disable-auto-update --help > /tmp/cursor-cli-smoke/help.txt
grep -F "2026.12.23-045d656" /tmp/cursor-cli-smoke/version.txt
grep -F "Usage: agent" /tmp/cursor-cli-smoke/help.txt
grep -F -- "--print" /tmp/cursor-cli-smoke/help.txt
echo "STARRY_CURSOR_CLI_OFFLINE_PASSED"
SMOKEEOF

if [[ -n "${CURSOR_CLI_TEST_TOKEN:-}" ]]; then
    : "${CURSOR_CLI_TEST_ENDPOINT:?CURSOR_CLI_TEST_ENDPOINT is required}"
    : "${CURSOR_CLI_TEST_ROOT:?CURSOR_CLI_TEST_ROOT is required}"
    test_mode="${CURSOR_CLI_TEST_MODE:-task}"
    case "$test_mode" in
    task|suite)
        : "${CURSOR_CLI_TEST_PROMPT:?CURSOR_CLI_TEST_PROMPT is required}"
        ;;
    tui)
        ;;
    *)
        echo "error: unknown CURSOR_CLI_TEST_MODE: $test_mode" >&2
        exit 1
        ;;
    esac

    install -Dm0755 "$app_dir/tests/setup.sh" "$overlay_dir/usr/libexec/cursor-cli/setup.sh"
    install -Dm0755 "$app_dir/tests/task.sh"  "$overlay_dir/usr/libexec/cursor-cli/task.sh"
    install -Dm0755 "$app_dir/tests/suite.sh" "$overlay_dir/usr/libexec/cursor-cli/suite.sh"
    install -Dm0755 "$app_dir/tests/tui.sh"   "$overlay_dir/usr/libexec/cursor-cli/tui.sh"

    if [[ "$test_mode" == tui ]]; then
        if ! command -v x86_64-linux-musl-gcc >/dev/null 2>&1; then
            echo "error: x86_64-linux-musl-gcc is required for the TUI driver" >&2
            exit 1
        fi
        x86_64-linux-musl-gcc -static -O2 -Wall -Wextra -Werror \
            "$app_dir/tests/tui.c" -o "$overlay_dir/usr/libexec/cursor-cli/cursor-tui-drive"
    fi

    mkdir -p "$overlay_dir/etc"
    {
        printf 'export CURSOR_CLI_TEST_ROOT=%s\n' "$(shell_quote "$CURSOR_CLI_TEST_ROOT")"
        printf 'export CURSOR_CLI_TEST_ENDPOINT=%s\n' "$(shell_quote "$CURSOR_CLI_TEST_ENDPOINT")"
        printf 'export CURSOR_CLI_TEST_TOKEN=%s\n' "$(shell_quote "$CURSOR_CLI_TEST_TOKEN")"
        printf 'export CURSOR_CLI_TEST_AGENT=/usr/local/bin/cursor-agent\n'
        if [[ -n "${CURSOR_CLI_TEST_PROMPT:-}" ]]; then
            printf 'export CURSOR_CLI_TEST_PROMPT=%s\n' "$(shell_quote "$CURSOR_CLI_TEST_PROMPT")"
        fi
    } > "$overlay_dir/etc/cursor-cli-test-env"
    chmod 0644 "$overlay_dir/etc/cursor-cli-test-env"
fi
