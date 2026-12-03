#!/usr/bin/env bash
set -euo pipefail

workspace="${STARRY_WORKSPACE:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)}"
app_dir="${STARRY_APP_DIR:-$workspace/apps/starry/claude-code}"
overlay_dir="${STARRY_OVERLAY_DIR:-}"
arch="${STARRY_ARCH:-riscv64}"

case "$arch" in
    riscv64)
        rust_target="riscv64gc-unknown-linux-musl"
        musl_cc="riscv64-linux-musl-cc"
        ;;
    x86_64)
        rust_target="x86_64-unknown-linux-musl"
        musl_cc="x86_64-linux-musl-cc"
        ;;
    aarch64)
        rust_target="aarch64-unknown-linux-musl"
        musl_cc="aarch64-linux-musl-cc"
        ;;
    loongarch64)
        rust_target="loongarch64-unknown-linux-musl"
        musl_cc="loongarch64-linux-musl-cc"
        ;;
    *)
        echo "error: unsupported Starry arch for claude-code: $arch" >&2
        exit 1
        ;;
esac

cargo_manifest="$app_dir/rust/Cargo.toml"
target_dir="$workspace/target/claude-code"

need_cmd() {
    if ! command -v "$1" >/dev/null 2>&1; then
        echo "error: required command not found: $1" >&2
        exit 1
    fi
}

ensure_rust_target() {
    if rustup target list --installed | grep -qx "$rust_target"; then
        return
    fi
    if [[ "${TGOSKITS_PREBUILT_CONTAINER:-}" = 1 ]]; then
        echo "error: prepared container is missing Rust target $rust_target" >&2
        exit 1
    fi
    echo "installing Rust target $rust_target..."
    rustup target add "$rust_target"
}

# Prefer the Alpine musl cross compiler shipped in the CI container; fall back
# to the toolchain-bundled rust-lld so host-only checkouts still link a static
# guest binary without installing a cross toolchain.
select_linker() {
    local linker_env_key
    linker_env_key="CARGO_TARGET_$(printf '%s' "$rust_target" | tr '[:lower:]-' '[:upper:]_')_LINKER"
    if command -v "$musl_cc" >/dev/null 2>&1; then
        export "$linker_env_key=$musl_cc"
    elif command -v rust-lld >/dev/null 2>&1; then
        export "$linker_env_key=rust-lld"
    else
        echo "error: no linker found for $rust_target (need $musl_cc or rust-lld)" >&2
        exit 1
    fi
}

# `cargo test --no-run --message-format=json` reports the exact test
# executable paths; the integration-test targets (`kind` contains `test`) are
# the suite that must run identically on Linux and inside StarryOS.
collect_test_binaries() {
    cargo test \
        --no-run \
        --locked \
        --target "$rust_target" \
        --manifest-path "$cargo_manifest" \
        --target-dir "$target_dir" \
        --message-format=json 2>/dev/null |
        python3 -c '
import json
import sys

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        message = json.loads(line)
    except json.JSONDecodeError:
        continue
    if message.get("reason") != "compiler-artifact":
        continue
    if "test" not in message.get("target", {}).get("kind", []):
        continue
    executable = message.get("executable")
    if executable:
        print(executable)
'
}

build_claude_code() {
    if [[ ! -f "$cargo_manifest" ]]; then
        echo "error: missing Cargo manifest $cargo_manifest" >&2
        exit 1
    fi
    need_cmd python3
    need_cmd rustup
    ensure_rust_target
    select_linker
    RUSTFLAGS="${RUSTFLAGS:-} -C target-feature=+crt-static" cargo build \
        --release \
        --locked \
        --target "$rust_target" \
        --manifest-path "$cargo_manifest" \
        --target-dir "$target_dir"
}

install_claude_code() {
    local bin_src="$target_dir/$rust_target/release/claude-code"
    if [[ ! -x "$bin_src" ]]; then
        echo "error: expected compiled binary at $bin_src" >&2
        exit 1
    fi

    local test_install_dir="$overlay_dir/usr/lib/claude-code-tests"
    mkdir -p "$test_install_dir"

    local test_binaries
    test_binaries="$(collect_test_binaries)"
    if [[ -z "$test_binaries" ]]; then
        echo "error: no test executables produced by cargo test --no-run" >&2
        exit 1
    fi
    while IFS= read -r test_binary; do
        [[ -n "$test_binary" ]] || continue
        if [[ ! -x "$test_binary" ]]; then
            echo "error: test artifact is not executable: $test_binary" >&2
            exit 1
        fi
        install -Dm0755 "$test_binary" "$test_install_dir/$(basename "$test_binary")"
        echo "installed guest test $(basename "$test_binary")"
    done <<<"$test_binaries"

    install -Dm0755 "$bin_src" "$overlay_dir/usr/local/bin/claude-code"
    install -Dm0755 /dev/stdin "$overlay_dir/usr/bin/claude-code-tests.sh" <<'SMOKEEOF'
#!/bin/sh
# Runs every injected claude-code test suite sequentially and prints a stable
# success marker only when all suites pass.
set -eu

export CLAUDE_CODE_BIN=/usr/local/bin/claude-code
export HOME="${HOME:-/root}"
export TMPDIR="${TMPDIR:-/tmp}"

test_dir=/usr/lib/claude-code-tests
total=0
failed=0

for test_bin in "$test_dir"/*; do
    [ -x "$test_bin" ] || continue
    echo "== $(basename "$test_bin") =="
    total=$((total + 1))
    if ! "$test_bin" --test-threads=1; then
        failed=$((failed + 1))
    fi
done

if [ "$total" -eq 0 ]; then
    echo "STARRY_CLAUDE_CODE_TESTS_FAILED (no suites found)"
    exit 1
fi
if [ "$failed" -ne 0 ]; then
    echo "STARRY_CLAUDE_CODE_TESTS_FAILED ($failed/$total)"
    exit 1
fi
echo "STARRY_CLAUDE_CODE_TESTS_PASSED ($total suites)"
SMOKEEOF

    install -Dm0755 /dev/stdin "$overlay_dir/usr/bin/claude-code-offline-smoke.sh" <<'SMOKEEOF'
#!/bin/sh
set -e

export PATH=/usr/local/bin:/usr/bin:/bin:/sbin

claude-code --version > /tmp/claude-code-version.txt
cat /tmp/claude-code-version.txt
claude-code --help > /tmp/claude-code-help.txt
cat /tmp/claude-code-help.txt

grep -E '^claude-code [0-9]+\.[0-9]+\.[0-9]+' /tmp/claude-code-version.txt
grep -F 'Usage:' /tmp/claude-code-help.txt
grep -F 'Claude Code' /tmp/claude-code-help.txt

echo "STARRY_CLAUDE_CODE_STAGE_HELP_PASSED"
SMOKEEOF
}

main() {
    if [[ -z "$overlay_dir" ]]; then
        echo "error: STARRY_OVERLAY_DIR is required" >&2
        exit 1
    fi

    build_claude_code
    install_claude_code
    echo "claude-code overlay ready in $overlay_dir"
}

main "$@"
