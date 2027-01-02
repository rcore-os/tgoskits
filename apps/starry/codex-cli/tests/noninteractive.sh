#!/bin/sh
# Run the same real Codex workflow on Linux and Starry.
set -eu

: "${CODEX_TEST_API_URL:?set the mock Responses API base URL}"
codex_bin="$CODEX_TEST_BIN_DIR/codex"
# Linux supplies its output directory. In the guest, Codex refuses to
# install PATH helpers under /tmp, so use a private directory on the overlay.
test_root="${CODEX_TEST_WORK_DIR:-$(mktemp -d /root/codex-fixture.XXXXXX)}"
token="${CODEX_TEST_TOKEN:?set the fixture token}"
mkdir -p "$test_root"
test ! -e "$test_root/repo"
export HOME="$test_root/home" CODEX_HOME="$test_root/codex"
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL="$HOME/.gitconfig"
export PATH="$CODEX_TEST_BIN_DIR:/usr/bin:/bin"
mkdir "$test_root/repo" "$HOME" "$CODEX_HOME" "$test_root/hooks"
cd "$test_root/repo"
if [ ! -x "$codex_bin" ] || [ ! -x "$CODEX_TEST_BIN_DIR/rg" ]; then
    echo 'Missing executable Codex or rg asset' >&2
    exit 1
fi
test "$(command -v rg)" = "$CODEX_TEST_BIN_DIR/rg"
test "$("$codex_bin" --version)" = 'codex-cli 0.115.0'
rg --version > "$test_root/rg-version"
grep -Eq '^ripgrep 15[.]1[.]0( |$)' "$test_root/rg-version"

cat > "$CODEX_HOME/config.toml" <<EOF
model = "gpt-5.4"
model_provider = "starry_mock"
check_for_update_on_startup = false
web_search = "disabled"
disable_paste_burst = true
cli_auth_credentials_store = "file"
[analytics]
enabled = false
[feedback]
enabled = false
[otel]
metrics_exporter = "none"
[features]
unified_exec = true
[model_providers.starry_mock]
name = "Starry deterministic test"
base_url = "$CODEX_TEST_API_URL"
wire_api = "responses"
requires_openai_auth = false
supports_websockets = false
request_max_retries = 0
stream_max_retries = 0
stream_idle_timeout_ms = 30000
EOF

git -c init.defaultBranch=main init -q
git config core.hooksPath "$test_root/hooks"
git config commit.gpgSign false
git config user.name 'Codex Harness Test'
git config user.email 'harness-test@example.invalid'
printf 'CODEX_INPUT_%s\n' "$token" > input.txt
git add input.txt
git commit -qm baseline

if [ "${1:-}" = resume ] || [ "${1:-}" = before ] || [ "${1:-}" = after ]; then
    run_step() {
        name=$1
        shift
        status=0
        timeout -k 5 120 "$@" \
            > "$test_root/run-$name.jsonl" 2> "$test_root/stderr-$name.log" || status=$?
        printf '%s\n' "$status" > "$test_root/exit-$name"
        if [ "$status" != 0 ]; then
            cat "$test_root/stderr-$name.log"
            printf 'CODEX_RESUME_CLIENT_EXIT run=%s status=%s\n' "$name" "$status"
            exit "$status"
        fi
    }
    thread_id_of() {
        ids=$(sed -n '/"type":"thread[.]started"/s/.*"thread_id"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$1")
        if [ "$(printf '%s\n' "$ids" | sed '/^$/d' | wc -l)" != 1 ]; then
            echo "expected exactly one thread.started event in $1" >&2
            cat "$1" >&2
            exit 1
        fi
        if [ "$(grep -Fc '"type":"turn.completed"' "$1")" != "${2:-1}" ]; then
            echo "expected ${2:-1} turn.completed event in $1" >&2
            cat "$1" >&2
            exit 1
        fi
        printf '%s\n' "$ids"
    }
    if [ "$1" != resume ]; then
        echo 1 > numbers
        if [ "$1" = after ]; then touch permit; fi
        cat > writer.sh <<'WRITER'
set -eu
# Tool dispatch and the session log writer can run concurrently. Never
# infer that the call is on disk just because this shell has started.
until grep -q '"type":"function_call".*"call_id":"append"' ../codex/sessions/*/*/*/*.jsonl 2>/dev/null; do
    if [ ! -f waiting-for-history ]; then : > waiting-for-history; fi
    sleep 0.1
done
if [ ! -f permit ]; then
    : > checkpoint
    while [ ! -f permit ]; do sleep 1; done
fi
echo 2 >> numbers
: > checkpoint
exec sleep 120
WRITER
        run_step crash "${CODEX_TEST_TUI_DRIVER:-/usr/libexec/codex-cli/codex-tui-drive}" "$codex_bin" crash
        grep '^CODEX_CRASH_CHECKPOINT ' "$test_root/stderr-crash.log"
        if [ -f waiting-for-history ]; then echo CODEX_CRASH_WAITED_FOR_HISTORY; fi
        original=$(thread_id_of "$test_root/run-crash.jsonl" 0)
        printf '1\n2\n' > "$test_root/expected.txt"
        if [ "$1" = before ]; then
            printf '1\n' | cmp - numbers
        else
            cmp "$test_root/expected.txt" numbers
        fi
        run_step resume "$codex_bin" exec resume --dangerously-bypass-approvals-and-sandbox \
            --json "$original" 'Continue.'
        restored=$(thread_id_of "$test_root/run-resume.jsonl")
        printf 'CODEX_CRASH_IDS original=%s resumed=%s\n' "$original" "$restored"
        test "$original" = "$restored"
        cmp "$test_root/expected.txt" numbers
        echo "CODEX_$(echo "$1" | tr a-z A-Z)_WORKSPACE_PASSED"
        exit 0
    fi
    # Three separate CLI processes share this fresh CODEX_HOME and repo:
    # create session A, create session B, then restore A by its own ID.
    marker_a=$(od -An -N20 -tx1 /dev/urandom | tr -d ' \n')
    marker_b=$(od -An -N20 -tx1 /dev/urandom | tr -d ' \n')
    test "${#marker_a}" = 40
    test "${#marker_b}" = 40
    test "$marker_a" != "$marker_b"
    test ! -e resume-marker.txt
    run_step a "$codex_bin" exec --dangerously-bypass-approvals-and-sandbox \
        --color never --json -C "$test_root/repo" "Remember $marker_a"
    run_step b "$codex_bin" exec --dangerously-bypass-approvals-and-sandbox \
        --color never --json -C "$test_root/repo" "Remember $marker_b"
    session_a=$(thread_id_of "$test_root/run-a.jsonl")
    session_b=$(thread_id_of "$test_root/run-b.jsonl")
    test -n "$session_a"
    test -n "$session_b"
    test "$session_a" != "$session_b"
    # `codex exec resume` accepts neither --color nor -C; it inherits the repo cwd.
    test ! -e resume-marker.txt
    run_step resume "$codex_bin" exec resume --dangerously-bypass-approvals-and-sandbox \
        --json "$session_a" 'Continue the session.'
    session_r=$(thread_id_of "$test_root/run-resume.jsonl")
    printf 'CODEX_RESUME_IDS a=%s b=%s resumed=%s\n' "$session_a" "$session_b" "$session_r"
    test "$session_r" = "$session_a"
    test "$session_r" != "$session_b"
    # The restored tool call must have written the history marker exactly.
    printf '%s' "$marker_a" > "$test_root/expected-marker.txt"
    cmp resume-marker.txt "$test_root/expected-marker.txt"
    echo 'CODEX_RESUME_WORKSPACE_PASSED'
    exit 0
fi

if [ "${1:-noninteractive}" != noninteractive ]; then
    cat >> "$CODEX_HOME/config.toml" <<EOF
[projects."$(pwd -P)"]
trust_level = "trusted"
[tui]
notifications = ["agent-turn-complete"]
notification_method = "osc9"
EOF
    if [ "$1" != tui ]; then
        CODEX_TEST_WORD=$(git rev-parse HEAD)
        export CODEX_TEST_WORD
        cat > writer.sh <<'WRITER'
set -eu
echo $$ > writer.pid
echo 1 > numbers
: > started
while [ ! -f release ]; do sleep 0.1; done
echo 2 >> numbers
: > progress
while [ -f hold ]; do sleep 0.1; done
echo 3 >> numbers
: > finished
WRITER
        if [ "$1" = stop ]; then touch hold; fi
    fi
    "${CODEX_TEST_TUI_DRIVER:-/usr/libexec/codex-cli/codex-tui-drive}" "$codex_bin" "$1" || {
        status=$?
        if [ -f "$CODEX_HOME/log/codex-tui.log" ]; then
            tail -n 30 "$CODEX_HOME/log/codex-tui.log"
        fi
        exit "$status"
    }
    if [ "$1" != tui ]; then
        printf '%s\n' "$CODEX_TEST_WORD" > "$test_root/expected.txt"
        cmp answer "$test_root/expected.txt"
        printf '1\n2\n3\n' > "$test_root/numbers"
        cmp numbers "$test_root/numbers"
        echo "CODEX_$(echo "$1" | tr a-z A-Z)_WORKSPACE_PASSED"
        exit 0
    fi
    printf 'TUI_COMMAND_%s\n' "$token" > "$test_root/expected.txt"
    cmp tui-command.txt "$test_root/expected.txt"
    echo CODEX_TUI_WORKSPACE_PASSED
    exit 0
fi

# Stream progress to the host log even if QEMU terminates before the guest exits.
timeout -k 5 120 "$codex_bin" exec --dangerously-bypass-approvals-and-sandbox \
    --color never --json -C "$test_root/repo" \
    'Read and search input.txt, edit it, create hello.sh, handle an invalid invocation, rerun it successfully, commit the changes, and fetch the test resource. Follow the test model instructions.' \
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
test "$(sh hello.sh --run)" = "CODEX_RUN_$token"
test "$(git rev-list --count HEAD)" = 2
test "$(git log -1 --format=%s)" = 'Codex noninteractive fixture'
test -z "$(git status --porcelain)"
echo 'CODEX_NONINTERACTIVE_WORKSPACE_PASSED'
