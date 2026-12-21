#!/usr/bin/env bash
set -euo pipefail
dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
"$dir/run_linux_offline.sh"
"$dir/run_linux_noninteractive.sh"
"$dir/run_linux_tui.sh"
echo "CODEBUDDY_LINUX_SUITE_PASSED"
