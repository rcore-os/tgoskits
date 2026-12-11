#!/usr/bin/env bash
set -euo pipefail

build_dir="${BENCHMARK_BUILD_DIR:-build}"
port="${BENCHMARK_PORT:-4173}"
if [[ ! "$port" =~ ^[1-9][0-9]{0,4}$ ]] || (( port > 65535 )); then
  echo "BENCHMARK_PORT must be a TCP port from 1 to 65535." >&2
  exit 1
fi
if [[ ! -s "$build_dir/benchmark.html" ]] ||
  ! cmp "$build_dir/benchmark.html" "$build_dir/benchmark/index.html"; then
  echo "Expected identical benchmark route artifacts in $build_dir. Run yarn build first." >&2
  exit 1
fi
echo "Benchmark route artifacts are identical."

if [[ -z "${BENCHMARK_CHROMIUM:-}" ]]; then
  BENCHMARK_CHROMIUM="$(command -v google-chrome || command -v chromium || command -v chromium-browser)" || {
    echo "Set BENCHMARK_CHROMIUM to an installed Chrome or Chromium executable." >&2
    exit 1
  }
fi
if [[ "$BENCHMARK_CHROMIUM" != /* || ! -f "$BENCHMARK_CHROMIUM" || ! -x "$BENCHMARK_CHROMIUM" ]]; then
  echo "BENCHMARK_CHROMIUM must be an absolute path to an executable file." >&2
  exit 1
fi
export BENCHMARK_CHROMIUM
export BENCHMARK_URL="http://127.0.0.1:$port/tgoskits/benchmark"
if curl --noproxy '*' --silent --max-time 1 --output /dev/null "$BENCHMARK_URL"; then
  echo "Port $port already has an HTTP server; set BENCHMARK_PORT to a free port." >&2
  exit 1
fi

# Launch Node directly so the PID belongs to the server, not a package-manager wrapper.
CI=true node node_modules/@docusaurus/core/bin/docusaurus.mjs serve \
  --dir "$build_dir" --host 127.0.0.1 --port "$port" --no-open &
server_pid=$!
stop_preview() {
  if kill "$server_pid" 2>/dev/null; then
    for ((attempt = 0; attempt < 20; attempt++)); do
      kill -0 "$server_pid" 2>/dev/null || break
      sleep 0.1
    done
    kill -KILL "$server_pid" 2>/dev/null || true
  fi
  wait "$server_pid" 2>/dev/null || true
}
trap stop_preview EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

deadline=$((SECONDS + 30))
until curl --noproxy '*' --fail --silent --max-time 1 "$BENCHMARK_URL" |
  cmp -s "$build_dir/benchmark.html" -; do
  if ! kill -0 "$server_pid" 2>/dev/null || (( SECONDS >= deadline )); then
    echo "Docusaurus did not serve the production benchmark page at $BENCHMARK_URL." >&2
    exit 1
  fi
  sleep 0.2
done
kill -0 "$server_pid"
node --test --test-isolation=none tests/benchmark-legend.browser.test.cjs
