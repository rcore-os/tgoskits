#!/bin/sh
set -eu

: "${CODEX_TEST_API_BASE:?set the mock API server base URL}"
case "${CODEX_TEST_SUITE:-all}" in
    all) set -- noninteractive tui ;;
    noninteractive|tui) set -- "$CODEX_TEST_SUITE" ;;
    *) echo 'Unknown Codex test suite' >&2; exit 2 ;;
esac

script_dir=$(dirname "$0")
for scenario do
    echo "CODEX_SCENARIO_STARTED $scenario"
    CODEX_TEST_API_URL="$CODEX_TEST_API_BASE/$scenario/v1" \
        CODEX_TEST_WORK_DIR="${CODEX_TEST_WORK_DIR:+$CODEX_TEST_WORK_DIR/$scenario}" \
        sh "$script_dir/noninteractive.sh" "$scenario" || {
        status=$?
        printf '\nCODEX_SCENARIO_FAILED %s status=%s\n' "$scenario" "$status"
        exit "$status"
    }
done

echo CODEX_REGRESSION_WORKSPACE_PASSED
