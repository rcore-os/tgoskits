#!/usr/bin/env bash
# Run `cargo xtask cross-test` and fail if no passing tests ran or any expected
# test pattern did not pass.
set -euo pipefail

expected=()
xtask_args=()
while [ "$#" -gt 0 ]; do
  case "$1" in
    --expect)
      if [ "$#" -lt 2 ]; then
        echo "error: --expect requires a test name substring" >&2
        exit 2
      fi
      expected+=("$2")
      shift 2
      ;;
    *)
      xtask_args+=("$1")
      shift
      ;;
  esac
done

output="$(cargo xtask cross-test "${xtask_args[@]}" 2>&1)" || {
  printf '%s\n' "$output"
  exit 1
}
printf '%s\n' "$output"

if ! printf '%s\n' "$output" | grep -Eq 'test result: ok\. [1-9][0-9]* passed;'; then
  echo "cross-test matched no passing test" >&2
  exit 1
fi

for pattern in "${expected[@]}"; do
  if ! grep -F "$pattern" <<< "$output" | grep -Eq '^test .* \.\.\. ok$'; then
    echo "Missing passing cross-test for $pattern" >&2
    exit 1
  fi
done
