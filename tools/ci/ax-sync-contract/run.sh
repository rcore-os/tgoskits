#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$root"

# Check the portable interface without a runtime provider or 64-bit atomics.
portable=(--manifest-path "$root/../../../Cargo.toml" -p ax-sync --no-default-features
    --features mutex --target riscv32imac-unknown-none-elf)
dependencies="$(cargo tree "${portable[@]}" --edges normal --prefix none)"
if grep -Eq '^(ax-atomic|portable-atomic) ' <<<"$dependencies"; then
    echo "the portable mutex pulled in a wide-atomic backend" >&2
    echo "$dependencies" >&2
    exit 1
fi
cargo check "${portable[@]}"

# Keep each package's feature resolution independent; workspace feature unification
# must not accidentally provide a capability to rsext4.
cargo run --manifest-path Cargo.toml -p ax-sync-contract-rsext4-consumer
cargo run --manifest-path Cargo.toml -p ax-sync-contract-families
cargo check --manifest-path Cargo.toml -p ax-sync-contract-reverse-adapter

base_layout="$(cargo run --manifest-path Cargo.toml -p ax-sync-contract-layout-base)"
expanded_layout="$(cargo run --manifest-path Cargo.toml -p ax-sync-contract-layout-expanded)"
if [[ "$base_layout" != "$expanded_layout" ]]; then
    echo "lock or guard layout changed after unrelated features were enabled" >&2
    echo "base:     $base_layout" >&2
    echo "expanded: $expanded_layout" >&2
    exit 1
fi

expect_failure() {
    local package="$1"
    shift
    local log
    log="$(mktemp)"
    if cargo build --manifest-path Cargo.toml -p "$package" >"$log" 2>&1; then
        cat "$log" >&2
        rm -f "$log"
        echo "expected $package to fail" >&2
        return 1
    fi
    for pattern in "$@"; do
        if ! grep -Eqi "$pattern" "$log"; then
            cat "$log" >&2
            rm -f "$log"
            echo "$package did not report the required diagnostic: $pattern" >&2
            return 1
        fi
    done
    rm -f "$log"
}

expect_failure ax-sync-contract-missing-provider \
    'undefined reference|undefined symbol|not found in linked libraries' \
    '__trait_ffi_v1_61782d73796e632f305f382f6d757465782f2f4d757465784f7073_(init|lock|try_lock|unlock|is_locked|destroy)'
expect_failure ax-sync-contract-duplicate-provider \
    'duplicate symbol|multiple definition|already defined|defined multiple times' \
    '__trait_ffi_v1_61782d73796e632f305f382f6d757465782f2f4d757465784f7073_(init|lock|try_lock|unlock|is_locked|destroy)'
expect_failure ax-sync-contract-non-sleeping-reverse-adapter \
    'SleepingMutexClass' \
    'trait bound|not satisfied'
expect_failure ax-sync-contract-oversized-backend \
    'raw lock exceeds ax-sync inline storage capacity'
expect_failure ax-sync-contract-oversized-token \
    'raw guard exceeds two words of ax-sync state'

unprewarmed_log="$(mktemp)"
if cargo run --manifest-path Cargo.toml -p ax-sync-contract-unprewarmed \
    >"$unprewarmed_log" 2>&1; then
    cat "$unprewarmed_log" >&2
    rm -f "$unprewarmed_log"
    echo "an unprewarmed static lock unexpectedly succeeded" >&2
    exit 1
fi
if ! grep -Fqi 'ax-sync backend is not initialized; call init_backend before publication' "$unprewarmed_log"; then
    cat "$unprewarmed_log" >&2
    rm -f "$unprewarmed_log"
    echo "unprewarmed static lock failed without the required diagnostic" >&2
    exit 1
fi
rm -f "$unprewarmed_log"
