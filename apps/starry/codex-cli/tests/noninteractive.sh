#!/bin/sh
# Run the same real Codex workflow on Linux and StarryOS.
set -eu

: "${CODEX_TEST_API_URL:?set the mock Responses API base URL}"
codex_bin="${CODEX_BIN:-codex}"
test_root="${CODEX_TEST_WORK_DIR:-$(mktemp -d)}"
token="${CODEX_TEST_TOKEN:?set the fixture token}"
mkdir -p "$test_root"
test ! -e "$test_root/repo"
mkdir "$test_root/repo" "$test_root/home"
export CODEX_HOME="$test_root/home"
export PATH="${CODEX_TEST_BIN_DIR:-/usr/local/bin}:$PATH"

cat > "$CODEX_HOME/config.toml" <<EOF
model = "gpt-5.4"
model_provider = "starry_mock"
check_for_update_on_startup = false
web_search = "disabled"
disable_paste_burst = true
[otel]
metrics_exporter = "none"
[features]
unified_exec = true
[model_providers.starry_mock]
name = "StarryOS deterministic test"
base_url = "$CODEX_TEST_API_URL"
wire_api = "responses"
requires_openai_auth = false
supports_websockets = false
request_max_retries = 0
stream_max_retries = 0
stream_idle_timeout_ms = 30000
EOF

cd "$test_root/repo"
git -c init.defaultBranch=main init -q
git config user.name 'Codex Harness Test'
git config user.email 'harness-test@example.invalid'
printf 'CODEX_INPUT_%s\n' "$token" > input.txt
git add input.txt
git commit -qm baseline

if [ "${1:-}" = tui ]; then
    cat >> "$CODEX_HOME/config.toml" <<EOF
[projects."$(pwd -P)"]
trust_level = "trusted"
[tui]
notifications = ["agent-turn-complete"]
notification_method = "osc9"
EOF
    export TERM=xterm-256color
    "${CODEX_TEST_TUI_DRIVER:-/usr/libexec/codex-cli/codex-tui-drive}" "$codex_bin" || {
        status=$?
        if [ -f "$CODEX_HOME/log/codex-tui.log" ]; then
            tail -n 30 "$CODEX_HOME/log/codex-tui.log"
        fi
        exit "$status"
    }
    test "$(cat tui-command.txt)" = "TUI_COMMAND_$token"
    echo CODEX_TUI_WORKSPACE_PASSED
    exit 0
fi

# Stream progress to the host log even if QEMU terminates before the guest exits.
timeout -k 5 120 "$codex_bin" exec --dangerously-bypass-approvals-and-sandbox \
    --color never --json -C "$test_root/repo" \
    'Read and search input.txt, edit it, create and run hello.sh, commit the changes, and fetch the test resource. Follow the test model instructions.' \
    2> "$test_root/stderr.log" || {
    status=$?
    cat "$test_root/stderr.log"
    printf 'CODEX_NONINTERACTIVE_CLIENT_EXIT status=%s\n' "$status"
    exit "$status"
}

# Assert real side effects; a model message claiming success is insufficient.
printf 'CODEX_EDITED_%s\n' "$token" > "$test_root/expected.txt"
cmp input.txt "$test_root/expected.txt"
test -f hello.sh
test "$(sh hello.sh)" = "CODEX_RUN_$token"
test "$(git rev-list --count HEAD)" = 2
test "$(git log -1 --format=%s)" = 'Codex noninteractive fixture'
test -z "$(git status --porcelain)"
echo 'CODEX_NONINTERACTIVE_WORKSPACE_PASSED'
