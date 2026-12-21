#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../../.." && pwd)"
cli="${CODEBUDDY_CLI:-$repo_root/target/codebuddy/install/node_modules/@tencent-ai/codebuddy-code/bin/codebuddy}"
if [[ ! -x "$cli" ]]; then
    echo "error: CodeBuddy CLI not found at $cli" >&2
    exit 1
fi
port="${CODEBUDDY_TEST_PORT:-18080}"

work="$(mktemp -d "${TMPDIR:-/tmp}/codebuddy-linux-noninteractive.XXXXXX")"
server_pid=
cleanup() {
    if [[ -n "$server_pid" ]]; then kill "$server_pid" 2>/dev/null || true; fi
    rm -rf "$work"
}
trap cleanup EXIT
export HOME="$work/home"
export CODEBUDDY_CONFIG_DIR="$work/home/.codebuddy"
export XDG_CONFIG_HOME="$work/xdg-config"
export XDG_CACHE_HOME="$work/xdg-cache"
export XDG_DATA_HOME="$work/xdg-data"
export LANG=C LC_ALL=C
export CODEBUDDY_CODE_ENABLE_TELEMETRY=0
export CODEBUDDY_DISABLE_TRACE_COLLECTOR=1
export CODEBUDDY_REMOTE_CONFIG_DISABLED=1
export CODEBUDDY_DISABLE_AUTO_MEMORY=1
export CODEBUDDY_MODEL=mock
export NO_PROXY=127.0.0.1,localhost
export no_proxy=127.0.0.1,localhost
export HTTP_PROXY=http://127.0.0.1:9 HTTPS_PROXY=http://127.0.0.1:9 ALL_PROXY=http://127.0.0.1:9
export http_proxy=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 all_proxy=http://127.0.0.1:9
mkdir -p "$HOME/.codebuddy" "$XDG_CONFIG_HOME" "$XDG_CACHE_HOME" "$XDG_DATA_HOME" "$work/workspace"

CODEBUDDY_MOCK_PORT="$port" CODEBUDDY_MOCK_MODE=tool \
  CODEBUDDY_MOCK_LOG="$work/requests.jsonl" \
  python3 "$repo_root/apps/starry/codebuddy-code/tests/mock_api.py" \
  > "$work/mock.out" 2> "$work/mock.err" &
server_pid=$!
for _ in $(seq 1 50); do
    if grep -q 'listening' "$work/mock.out" 2>/dev/null; then break; fi
    sleep 0.1
done

cat > "$HOME/.codebuddy/models.json" <<EOF
{
  "models": [
    {
      "id": "mock",
      "name": "Mock Model",
      "vendor": "local",
      "url": "http://127.0.0.1:$port/v1/chat/completions",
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
timeout 90 "$cli" -p --model mock --output-format json --no-session-persistence \
  -y "Read README.md, create result.txt with MOCK_FILE_OK, then verify it with a shell command." \
  > "$work/output.json" 2> "$work/output.err"
test "$(cat result.txt)" = MOCK_FILE_OK
grep -q 'MOCK_TASK_COMPLETE' "$work/output.json"
grep -q 'SHELL_CHECK_OK' "$work/output.json"
grep -q 'Exit Code: 0' "$work/output.json"

python3 - "$work/requests.jsonl" <<'PY'
import json
import sys

tools = []
tool_messages = []
for line in open(sys.argv[1], encoding="utf-8"):
    body = json.loads(line).get("body") or {}
    for message in body.get("messages") or []:
        if message.get("role") == "tool":
            tool_messages.append(message.get("content") or "")
        if message.get("role") == "assistant":
            for call in message.get("tool_calls") or []:
                fn = call.get("function") or {}
                if fn.get("name"):
                    tools.append(fn["name"])

joined = "\n".join(tool_messages)
assert "Read" in tools and "Write" in tools and "Bash" in tools, tools
assert "MOCK_README_TOKEN" in joined
assert "Successfully created" in joined
assert "SHELL_CHECK_OK" in joined
assert "Exit Code: 0" in joined
print("LINUX_CODEBUDDY_TOOL_LOG_OK")
PY
echo "LINUX_CODEBUDDY_NONINTERACTIVE_PASSED"
