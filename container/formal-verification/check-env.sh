#!/usr/bin/env bash
# Check the installed verifier bundles without downloading any dependencies.
set -euo pipefail

kani=/opt/verification/kani
"$kani/toolchain/bin/rustc" --version | grep -Fx "$(cat "$kani/rustc-version")"
cargo kani --version | grep -Fx "Kani Rust Verifier ${KANI_VERSION} (cargo plugin)"
cbmc --version | grep -Fw '6.11.0'

cargo verus --help >/dev/null
verus --version | grep -Fw "$VERUS_VERSION"
z3 --version | grep -Fw '4.16.0'
echo 'Formal verification prerequisites passed'
