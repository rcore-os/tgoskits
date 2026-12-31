#!/bin/sh
set -eu

: "${CODEX_TEST_API_BASE:?set the mock API server base URL}"
token="${CODEX_TEST_TOKEN:?missing fixture token}"
case "$token" in *[!0-9a-f]*) echo 'Invalid fixture token' >&2; exit 2 ;; esac
port=${CODEX_TEST_API_BASE%/*}
port=${port##*:}
case "$port" in ''|*[!0-9]*) echo 'Invalid fixture port' >&2; exit 2 ;; esac
case "$CODEX_TEST_API_BASE" in
    "http://127.0.0.1:$port/$token"|"http://10.0.2.2:$port/$token") ;;
    *) echo 'Invalid local fixture endpoint' >&2; exit 2 ;;
esac
case "${CODEX_TEST_SUITE:-all}" in
    all) set -- noninteractive tui ;;
    crash) set -- before after ;;
    interrupt) set -- control interrupt stop ;;
    noninteractive|tui|resume) set -- "$CODEX_TEST_SUITE" ;;
    *) echo 'Unknown Codex test suite' >&2; exit 2 ;;
esac

script_dir=$(dirname "$0")
for scenario do
    echo "CODEX_SCENARIO_STARTED $scenario"
    env -i PATH=/usr/bin:/bin SHELL=/bin/sh TERM=xterm-256color \
        CODEX_TEST_TOKEN="$token" CODEX_TEST_BIN_DIR="${CODEX_TEST_BIN_DIR:?}" \
        CODEX_TEST_TUI_DRIVER="${CODEX_TEST_TUI_DRIVER:-}" \
        CODEX_TEST_API_URL="$CODEX_TEST_API_BASE/$scenario/v1" \
        CODEX_TEST_WORK_DIR="${CODEX_TEST_WORK_DIR:+$CODEX_TEST_WORK_DIR/$scenario}" \
        sh "$script_dir/noninteractive.sh" "$scenario" || {
        status=$?
        printf '\nCODEX_SCENARIO_FAILED %s status=%s\n' "$scenario" "$status"
        exit "$status"
    }
done

echo CODEX_REGRESSION_WORKSPACE_PASSED
