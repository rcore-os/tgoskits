#!/bin/sh
# Guest-side non-interactive CodeBuddy scenario. The host mock API dictates
# Read -> Write -> Bash tool calls and the assertions below verify the effects.
set -eu

: "${CODEBUDDY_TEST_API_BASE:?CODEBUDDY_TEST_API_BASE is required}"

export HOME=/root
export USER=root
export SHELL=/bin/sh
export TERM=xterm-256color
export PATH=/usr/bin:/bin:/sbin:/usr/sbin:/usr/local/bin
export CODEBUDDY_CONFIG_DIR=/root/.codebuddy
export CODEBUDDY_CODE_ENABLE_TELEMETRY=0
export CODEBUDDY_DISABLE_TRACE_COLLECTOR=1
export CODEBUDDY_REMOTE_CONFIG_DISABLED=1
export CODEBUDDY_DISABLE_AUTO_MEMORY=1
export CODEBUDDY_MODEL=mock
export NO_PROXY=10.0.2.2,127.0.0.1,localhost
export no_proxy=10.0.2.2,127.0.0.1,localhost
export HTTP_PROXY=http://127.0.0.1:9
export HTTPS_PROXY=http://127.0.0.1:9
export ALL_PROXY=http://127.0.0.1:9
export http_proxy=http://127.0.0.1:9
export https_proxy=http://127.0.0.1:9
export all_proxy=http://127.0.0.1:9

work=/tmp/codebuddy-regression
rm -rf "$work"
mkdir -p "$work/workspace" "$CODEBUDDY_CONFIG_DIR"
cat > "$CODEBUDDY_CONFIG_DIR/models.json" <<EOF
{
  "models": [
    {
      "id": "mock",
      "name": "Mock Model",
      "vendor": "local",
      "url": "$CODEBUDDY_TEST_API_BASE",
      "apiKey": "test-key",
      "supportsToolCall": true,
      "maxInputTokens": 32000,
      "maxOutputTokens": 4096
    }
  ],
  "availableModels": ["mock"]
}
EOF

cd "$work/workspace"
printf 'MOCK_README_TOKEN\n' > README.md
set +e
/usr/bin/codebuddy -p --model mock --output-format json --no-session-persistence \
  -y "Read README.md, create result.txt with MOCK_FILE_OK, then verify it with a shell command." \
  > "$work/output.json" 2> "$work/output.err"
rc=$?
set -e
echo "CODEBUDDY_RC=$rc"
if [ "$rc" -ne 0 ]; then
    cat "$work/output.err" || true
    tail -n 20 "$work/output.json" || true
    exit 1
fi
if [ "$(cat result.txt 2>/dev/null || true)" != "MOCK_FILE_OK" ]; then
    echo "CODEBUDDY_FILE_FAILED"
    cat result.txt 2>/dev/null || true
    exit 1
fi
grep -q 'MOCK_TASK_COMPLETE' "$work/output.json"
grep -q 'SHELL_CHECK_OK' "$work/output.json"
grep -q 'Exit Code: 0' "$work/output.json"
echo "CODEBUDDY_FILE_OK"
echo "CODEBUDDY_SHELL_OK"
echo "CODEBUDDY_REGRESSION_PASSED"
