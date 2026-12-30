#!/bin/sh

LLAMA_DIR="${LLAMA_DIR:-/opt/llama}"
LLAMA_CLI="$LLAMA_DIR/llama-cli"
LLAMA_SERVER="$LLAMA_DIR/llama-server"
LLAMA_EMBED="$LLAMA_DIR/llama-embedding"
MAIN_MODEL="$LLAMA_DIR/tiny-llm-q4_0.gguf"
TINY_MODEL="$LLAMA_DIR/stories260K.gguf"
SERVER_PORT="${LLAMA_SERVER_PORT:-18080}"
SIGTERM_TIMEOUT="${LLAMA_SIGTERM_TIMEOUT:-30}"
SERVER_PID=""
TMP_DIR="$(mktemp -d /tmp/llama-cpp-test.XXXXXX 2>/dev/null || echo "/tmp/llama-cpp-test.$$")"

wait_for_exit() {
    pid="$1"
    limit="$2"
    waited=0
    while kill -0 "$pid" 2>/dev/null; do
        if [ "$waited" -ge "$limit" ]; then
            return 124
        fi
        sleep 1
        waited=$((waited + 1))
    done
    wait "$pid"
    return $?
}

cleanup() {
    saved_rc=$?
    if [ -n "$SERVER_PID" ]; then
        kill -TERM "$SERVER_PID" 2>/dev/null || true
        if ! wait_for_exit "$SERVER_PID" 5 >/dev/null 2>&1; then
            kill -KILL "$SERVER_PID" 2>/dev/null || true
            wait "$SERVER_PID" 2>/dev/null || true
        fi
        SERVER_PID=""
    fi
    rm -rf "$TMP_DIR"
    return "$saved_rc"
}
trap cleanup EXIT

fail() {
    echo "LLAMA_TEST_FAILED: $1"
    exit 1
}

pass_stage() {
    echo "LLAMA_STAGE_PASSED $1"
}

mkdir -p "$TMP_DIR" || fail "mkdir-tmp"
test -x "$LLAMA_CLI" || chmod +x "$LLAMA_CLI" 2>/dev/null || fail "missing-llama-cli"
test -x "$LLAMA_CLI" || fail "missing-llama-cli"
test -x "$LLAMA_EMBED" || chmod +x "$LLAMA_EMBED" 2>/dev/null || fail "missing-llama-embedding"
test -x "$LLAMA_EMBED" || fail "missing-llama-embedding"
test -x "$LLAMA_SERVER" || chmod +x "$LLAMA_SERVER" 2>/dev/null || fail "missing-llama-server"
test -x "$LLAMA_SERVER" || fail "missing-llama-server"
test -f "$MAIN_MODEL" || fail "missing-main-model"
test -f "$TINY_MODEL" || fail "missing-tiny-model"

# L0: help and version (verify observable usage/version text, not just rc=0)
"$LLAMA_CLI" --help < /dev/null > "$TMP_DIR/help.log" 2>&1
RC=$?
if [ "$RC" -ne 0 ] || ! grep -qiE "usage:|--model" "$TMP_DIR/help.log"; then
    cat "$TMP_DIR/help.log"
    fail "L0-help rc=$RC"
fi
"$LLAMA_CLI" --version < /dev/null > "$TMP_DIR/version.log" 2>&1
RC=$?
if [ "$RC" -ne 0 ] || ! grep -qi "version" "$TMP_DIR/version.log"; then
    cat "$TMP_DIR/version.log"
    fail "L0-version rc=$RC"
fi
pass_stage "L0-help-version"

# L1: error handling (missing model & corrupt GGUF must exit non-zero, non-signal <128, with error message)
"$LLAMA_CLI" -m /nonexistent.gguf -no-cnv -p "hi" -n 1 -t 1 < /dev/null > "$TMP_DIR/missing.log" 2>&1
RC=$?
if [ "$RC" -eq 0 ] || [ "$RC" -ge 128 ] || ! grep -qiE "error|failed|cannot|unable|not found|no such" "$TMP_DIR/missing.log"; then
    cat "$TMP_DIR/missing.log"
    fail "L1-missing-model rc=$RC"
fi

printf 'NOT_A_VALID_GGUF_FILE_PAYLOAD_0123456789' > "$TMP_DIR/bad.gguf"
"$LLAMA_CLI" -m "$TMP_DIR/bad.gguf" -no-cnv -p "hi" -n 1 -t 1 < /dev/null > "$TMP_DIR/bad.log" 2>&1
RC=$?
if [ "$RC" -eq 0 ] || [ "$RC" -ge 128 ] || ! grep -qiE "error|failed|invalid|magic|corrupt|gguf" "$TMP_DIR/bad.log"; then
    cat "$TMP_DIR/bad.log"
    fail "L1-corrupt-gguf rc=$RC"
fi
pass_stage "L1-error-handling"

# L2: --no-mmap load + greedy generation on SmolLM2-135M Q4_0
"$LLAMA_CLI" -m "$MAIN_MODEL" --no-mmap -no-cnv --temp 0 -s 42 -p "Hello" -n 4 -t 1 -c 256 --no-display-prompt < /dev/null > "$TMP_DIR/l2.out" 2> "$TMP_DIR/l2.err"
RC=$?
if [ "$RC" -ne 0 ] || [ ! -s "$TMP_DIR/l2.out" ]; then
    tail -n 30 "$TMP_DIR/l2.err"
    cat "$TMP_DIR/l2.out"
    fail "L2-no-mmap-smollm rc=$RC"
fi
pass_stage "L2-no-mmap-smollm"

# L3: default mmap load + identical greedy output comparison on SmolLM2-135M Q4_0
"$LLAMA_CLI" -m "$MAIN_MODEL" -no-cnv --temp 0 -s 42 -p "Hello" -n 4 -t 1 -c 256 --no-display-prompt < /dev/null > "$TMP_DIR/l3.out" 2> "$TMP_DIR/l3.err"
RC=$?
if [ "$RC" -ne 0 ] || [ ! -s "$TMP_DIR/l3.out" ]; then
    tail -n 30 "$TMP_DIR/l3.err"
    cat "$TMP_DIR/l3.out"
    fail "L3-mmap-smollm rc=$RC"
fi
if ! cmp -s "$TMP_DIR/l2.out" "$TMP_DIR/l3.out"; then
    echo "--- L2 (--no-mmap) ---"
    cat "$TMP_DIR/l2.out"
    echo "--- L3 (mmap) ---"
    cat "$TMP_DIR/l3.out"
    fail "L3-mmap-output-mismatch"
fi
pass_stage "L3-mmap-smollm"

# L4: multi-threaded inference (-t 1 / -t 2 / -t 4) on stories260K.gguf
for T in 1 2 4; do
    "$LLAMA_CLI" -m "$TINY_MODEL" -no-cnv --temp 0 -s 42 -p "Once upon a time" -n 16 -t "$T" -c 128 --no-display-prompt < /dev/null > "$TMP_DIR/l4-t${T}.out" 2> "$TMP_DIR/l4-t${T}.err"
    RC=$?
    if [ "$RC" -ne 0 ] || [ ! -s "$TMP_DIR/l4-t${T}.out" ]; then
        tail -n 30 "$TMP_DIR/l4-t${T}.err"
        cat "$TMP_DIR/l4-t${T}.out"
        fail "L4-threads-${T} rc=$RC"
    fi
done
if ! cmp -s "$TMP_DIR/l4-t1.out" "$TMP_DIR/l4-t2.out"; then
    echo "WARN: -t 2 output differed from -t 1 (possible FP reduction order)"
fi
if ! cmp -s "$TMP_DIR/l4-t1.out" "$TMP_DIR/l4-t4.out"; then
    echo "WARN: -t 4 output differed from -t 1 (possible FP reduction order)"
fi
pass_stage "L4-multi-thread"

# L5: prompt from file + sampling parameters
printf 'Once upon a time there was a little cat' > "$TMP_DIR/prompt.txt"
"$LLAMA_CLI" -m "$TINY_MODEL" -no-cnv -f "$TMP_DIR/prompt.txt" --top-k 40 --top-p 0.9 --repeat-penalty 1.1 -b 32 -c 128 -n 24 -t 2 -s 123 --no-display-prompt < /dev/null > "$TMP_DIR/l5.out" 2> "$TMP_DIR/l5.err"
RC=$?
if [ "$RC" -ne 0 ] || [ ! -s "$TMP_DIR/l5.out" ]; then
    tail -n 30 "$TMP_DIR/l5.err"
    cat "$TMP_DIR/l5.out"
    fail "L5-prompt-file-sampling rc=$RC"
fi
pass_stage "L5-prompt-file-sampling"

# L6: embedding generation; b5092 requires n_batch >= n_ctx
"$LLAMA_EMBED" -m "$TINY_MODEL" --pooling mean --embd-output-format json -c 128 -b 128 -ub 128 -p "hello world" -t 1 < /dev/null > "$TMP_DIR/l6.out" 2> "$TMP_DIR/l6.err"
RC=$?
tr -d '\r\n' < "$TMP_DIR/l6.out" > "$TMP_DIR/l6.flat"
if [ "$RC" -ne 0 ]     || ! grep -qE '"object"[[:space:]]*:[[:space:]]*"embedding"' "$TMP_DIR/l6.flat"     || ! grep -qE '"embedding"[[:space:]]*:[[:space:]]*\[[[:space:]]*-?[0-9]+(\.[0-9]+)?([eE][-+]?[0-9]+)?([[:space:]]*,[[:space:]]*-?[0-9]+(\.[0-9]+)?([eE][-+]?[0-9]+)?)*[[:space:]]*\]' "$TMP_DIR/l6.flat"; then
    tail -n 30 "$TMP_DIR/l6.err"
    cat "$TMP_DIR/l6.out"
    fail "L6-embedding rc=$RC"
fi
pass_stage "L6-embedding"

# L7: llama-server loopback HTTP API (/health, /v1/models, /completion, SIGTERM)
http_get() {
    path="$1"
    if [ -z "${FORCE_NO_CURL:-}" ] && command -v curl >/dev/null 2>&1; then
        curl -fsS --max-time 5 "http://127.0.0.1:${SERVER_PORT}${path}"
    elif command -v wget >/dev/null 2>&1; then
        wget -qO- "http://127.0.0.1:${SERVER_PORT}${path}"
    elif command -v nc >/dev/null 2>&1; then
        # Keep stdin briefly open so BusyBox nc does not exit before reading the HTTP response.
        { printf 'GET %s HTTP/1.0\r\nHost: 127.0.0.1:%s\r\nConnection: close\r\n\r\n' "$path" "$SERVER_PORT"; sleep 2; } | nc 127.0.0.1 "$SERVER_PORT"
    else
        return 127
    fi
}

http_post_json() {
    path="$1"
    body="$2"
    if [ -z "${FORCE_NO_CURL:-}" ] && command -v curl >/dev/null 2>&1; then
        curl -fsS --max-time 30 -H "Content-Type: application/json" -d "$body" "http://127.0.0.1:${SERVER_PORT}${path}"
    elif command -v wget >/dev/null 2>&1 && wget -qO- --header="Content-Type: application/json" --post-data="$body" "http://127.0.0.1:${SERVER_PORT}${path}" 2>/dev/null; then
        return 0
    elif command -v nc >/dev/null 2>&1; then
        len=$(printf '%s' "$body" | wc -c | tr -d ' ')
        # Keep stdin briefly open so BusyBox nc does not exit before reading the HTTP response.
        { printf 'POST %s HTTP/1.0\r\nHost: 127.0.0.1:%s\r\nContent-Type: application/json\r\nContent-Length: %s\r\nConnection: close\r\n\r\n%s' "$path" "$SERVER_PORT" "$len" "$body"; sleep 2; } | nc 127.0.0.1 "$SERVER_PORT"
    else
        return 127
    fi
}

"$LLAMA_SERVER" -m "$TINY_MODEL" --host 127.0.0.1 --port "$SERVER_PORT" -t 2 -c 128 < /dev/null > "$TMP_DIR/server.log" 2>&1 &
SERVER_PID=$!

READY=0
i=0
while [ "$i" -lt 60 ]; do
    if ! kill -0 "$SERVER_PID" 2>/dev/null; then
        tail -n 30 "$TMP_DIR/server.log"
        fail "L7-server-exited-early"
    fi
    HEALTH="$(http_get /health 2>/dev/null || true)"
    if echo "$HEALTH" | grep -q '"ok"'; then
        READY=1
        break
    fi
    i=$((i + 1))
    sleep 1
done
if [ "$READY" -ne 1 ]; then
    echo "LAST_HEALTH=$HEALTH"
    tail -n 30 "$TMP_DIR/server.log"
    fail "L7-server-health-timeout"
fi

MODELS="$(http_get /v1/models 2>&1)"
RC=$?
if [ "$RC" -ne 0 ] || ! echo "$MODELS" | grep -q '"data"'; then
    echo "MODELS=$MODELS"
    tail -n 30 "$TMP_DIR/server.log"
    fail "L7-server-models rc=$RC"
fi

REQ_BODY='{"prompt":"Once upon a time","n_predict":8,"temperature":0,"seed":42}'
COMP="$(http_post_json /completion "$REQ_BODY" 2>&1)"
RC=$?
if [ "$RC" -ne 0 ] || ! echo "$COMP" | grep -q '"content"'; then
    echo "COMP=$COMP"
    tail -n 30 "$TMP_DIR/server.log"
    fail "L7-server-completion rc=$RC"
fi

kill -TERM "$SERVER_PID" 2>/dev/null || fail "L7-server-kill"
wait_for_exit "$SERVER_PID" "$SIGTERM_TIMEOUT"
STOP_RC=$?
if [ "$STOP_RC" -eq 124 ]; then
    kill -KILL "$SERVER_PID" 2>/dev/null || true
    wait "$SERVER_PID" 2>/dev/null || true
    SERVER_PID=""
    tail -n 30 "$TMP_DIR/server.log"
    fail "L7-server-sigterm-hang timeout=${SIGTERM_TIMEOUT}s"
fi
SERVER_PID=""
if [ "$STOP_RC" -ne 0 ] && [ "$STOP_RC" -ne 143 ]; then
    tail -n 30 "$TMP_DIR/server.log"
    fail "L7-server-sigterm rc=$STOP_RC"
fi
pass_stage "L7-server-http"

echo "LLAMA_TEST_PASSED"
