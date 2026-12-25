#!/usr/bin/env bash
set -euo pipefail

export PATH="/usr/local/bin:/usr/bin:/bin:${PATH:-}"
export HOME="${HOME:-/root}"

PASSED=0
cleanup() {
    if [ "$PASSED" -ne 1 ]; then
        echo "STARRY_PI_L1_FAILED"
    fi
}
trap cleanup EXIT

echo "=== [1/6] node version ==="
node -p 'process.versions.node'

echo "=== [2/6] pi --version ==="
pi --version

echo "=== [3/6] pi --help ==="
pi --help >/dev/null
echo "pi --help: ok"

echo "=== [4/6] bash --version ==="
bash --version | sed -n '1p'

echo "=== [5/6] rg --version ==="
rg --version | sed -n '1p'

echo "=== [6/6] git --version (optional) ==="
if command -v git >/dev/null 2>&1; then
    git --version
else
    echo "git: not staged (optional)"
fi

PASSED=1
echo "STARRY_PI_L1_PASSED"
