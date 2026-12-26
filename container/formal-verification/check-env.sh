#!/usr/bin/env bash
# Check the installed Verus bundle without downloading any dependencies.
set -euo pipefail

cargo verus --help >/dev/null
verus --version | grep -Fw "$VERUS_VERSION"
z3 --version | grep -Fw '4.16.0'
rustup run 1.100.1 rustc --version | grep -Fw '1.100.1'
echo 'Formal verification prerequisites passed'
