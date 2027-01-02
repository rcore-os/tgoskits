#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$root"

expect_failure() {
    local package="$1"
    shift
    local -a flags=()
    if [[ "$1" == --features ]]; then
        flags=("$1" "$2")
        shift 2
    fi
    local log
    log="$(mktemp)"
    if cargo build --manifest-path Cargo.toml -p "$package" "${flags[@]}" >"$log" 2>&1; then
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

# Build each final image independently. Enabling host-test or unifying features
# with the other consumers would hide missing bindings.
dma=ax-sync-contract-dma-consumer
core_deps="$(cargo tree -p "$dma" -e normal --prefix none)"
if grep -q '^ax-sync ' <<<"$core_deps"; then
    echo "dma-api without pool must not require ax-sync" >&2
    exit 1
fi
pool_features="$(cargo tree -p "$dma" --features pool -e features --prefix none)"
if grep -Eq '(dma-api|ax-sync) feature "host-test"' <<<"$pool_features"; then
    echo "DMA provider verification must not use host-test" >&2
    exit 1
fi
cargo run -p "$dma"
cargo run -p "$dma" --features pool
cargo check --manifest-path "$root/../../../Cargo.toml" -p dma-api \
    --no-default-features --features pool --target riscv32imac-unknown-none-elf

context='__trait_ffi_v1_61782d73796e632f305f382f636f6e746578742f2f436f6e746578744f7073_(enter|exit)'
spin='__trait_ffi_v1_61782d73796e632f305f382f7370696e2f2f5370696e4f7073_(init|lock|unlock|destroy)'
expect_failure "$dma" --features unbound-pool \
    'undefined reference|undefined symbol|not found in linked libraries' "$spin" "$context"
expect_failure "$dma" --features duplicate-context \
    'duplicate symbol|multiple definition|already defined|defined multiple times' "$context"
expect_failure "$dma" --features invalid-elements \
    'trait bound .*bool: .*Pod' 'trait bound .*&.*u32: .*Pod' \
    'trait bound .*NonZero[^:]*: .*Pod' 'trait bound .*Padded: .*Pod'

if [[ "${1:-}" == --dma-only ]]; then
    exit 0
fi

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
