#!/bin/sh
set -u

server_ip=$1
duration=$2
warmup=$3
marker=$4
base_url="http://${server_ip}:3000/v1/tests"
work_dir=$(mktemp -d) || exit 1
source_pid=
upload_pid=
download_pid=
source_status=not_started
upload_status_code=not_started
download_status_code=not_started
record=

stop_workers() {
    # Abort only the three directly owned processes, including FIFO-open waits.
    # KILL makes cancellation independent of worker signal handlers; wait below
    # reaps each child before diagnostics or removal of its output files.
    for worker_pid in "$source_pid" "$upload_pid" "$download_pid"; do
        [ -z "$worker_pid" ] || kill -s KILL "$worker_pid" 2>/dev/null || :
    done
}

wait_workers() {
    if [ -n "$source_pid" ]; then
        wait "$source_pid"
        source_status=$?
        source_pid=
    fi
    if [ -n "$upload_pid" ]; then
        wait "$upload_pid"
        upload_status_code=$?
        upload_pid=
    fi
    if [ -n "$download_pid" ]; then
        wait "$download_pid"
        download_status_code=$?
        download_pid=
    fi
}

cleanup() {
    result=$?
    trap - EXIT
    trap '' HUP INT TERM
    stop_workers
    wait_workers
    if [ "$result" -ne 0 ]; then
        printf 'worker results: source=%s upload=%s download=%s\n' \
            "$source_status" "$upload_status_code" "$download_status_code"
        for log_name in source.log upload.log upload.json download.log download.bytes record.log record.json; do
            if [ -f "$work_dir/$log_name" ]; then
                printf '%s:\n' "$log_name"
                cat "$work_dir/$log_name"
                printf '\n'
            fi
        done
        printf 'last observed record: %s\n' "$record"
        printf '%s_FAILED\n' "$marker"
    fi
    rm -rf "$work_dir"
    exit "$result"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

fail() {
    exit 1
}

direction_field() {
    printf '%s\n' "$record" | sed -n "s/.*\"$1\":{[^}]*\"$2\":\"\([^\"]*\)\".*/\1/p"
}

direction_bytes() {
    printf '%s\n' "$record" | sed -n "s/.*\"$1\":{[^}]*\"bytes\":\([0-9][0-9]*\).*/\1/p"
}

direction_elapsed() {
    printf '%s\n' "$record" | sed -n "s/.*\"$1\":{[^}]*\"elapsed_ms\":\([0-9][0-9]*\).*/\1/p"
}

command -v curl >/dev/null 2>&1 || fail
command -v upload-source >/dev/null 2>&1 || fail
test_id=$(curl -fsS --connect-timeout 2 --max-time 5 -X POST "$base_url") || fail
test_id=$(printf '%s\n' "$test_id" | sed -n 's/.*"test_id":"\([a-f0-9-][a-f0-9-]*\)".*/\1/p')
case "$test_id" in
    ''|*[!a-f0-9-]*) fail ;;
esac
test_url="$base_url/$test_id"
printf 'network test id=%s server=%s:3000 duration=%ss\n' "$test_id" "$server_ip" "$duration"

mkfifo "$work_dir/upload.pipe" || fail
# A signal between an asynchronous launch and its $! assignment must not
# abandon an unregistered child. The handler itself leaves $! untouched.
cancel_requested=0
trap 'cancel_requested=1' HUP INT TERM
curl -fsS --connect-timeout 2 --max-time "$((duration + 30))" \
    --upload-file - "$test_url/upload" <"$work_dir/upload.pipe" \
    >"$work_dir/upload.json" 2>"$work_dir/upload.log" &
upload_pid=$!
upload-source "$duration" >"$work_dir/upload.pipe" 2>"$work_dir/source.log" &
source_pid=$!

curl -fsS --connect-timeout 2 --max-time "$((duration + 30))" \
    "$test_url/download?duration_secs=$duration" -o /dev/null \
    -w '%{size_download}' >"$work_dir/download.bytes" \
    2>"$work_dir/download.log" &
download_pid=$!
trap 'exit 1' HUP INT TERM
[ "$cancel_requested" -eq 0 ] || fail

elapsed=0
last_upload=0
last_download=0
upload_stall=0
download_stall=0
upload_progressed=0
download_progressed=0
while [ "$elapsed" -le "$((duration + 20))" ]; do
    curl -fsS --connect-timeout 2 --max-time 5 "$test_url" \
        >"$work_dir/record.json" 2>"$work_dir/record.log" || fail
    record=$(cat "$work_dir/record.json") || fail
    upload_status=$(direction_field upload status)
    download_status=$(direction_field download status)
    upload_bytes=$(direction_bytes upload)
    download_bytes=$(direction_bytes download)
    [ -n "$upload_status" ] && [ -n "$download_status" ] || fail
    [ -n "$upload_bytes" ] && [ -n "$download_bytes" ] || fail
    printf 'second=%s upload=%s:%s download=%s:%s\n' \
        "$elapsed" "$upload_status" "$upload_bytes" "$download_status" "$download_bytes"
    case "$upload_status:$download_status" in
        *failed*|*canceled*|*timed_out*) fail ;;
    esac
    if [ "$elapsed" -ge "$warmup" ]; then
        if [ "$upload_status" = running ] && [ "$upload_bytes" -gt "$last_upload" ]; then
            upload_progressed=1
        fi
        if [ "$download_status" = running ] && [ "$download_bytes" -gt "$last_download" ]; then
            download_progressed=1
        fi
        if [ "$upload_status" = running ] && [ "$upload_bytes" -le "$last_upload" ]; then
            upload_stall=$((upload_stall + 1))
        else
            upload_stall=0
        fi
        if [ "$download_status" = running ] && [ "$download_bytes" -le "$last_download" ]; then
            download_stall=$((download_stall + 1))
        else
            download_stall=0
        fi
        [ "$upload_stall" -lt 3 ] && [ "$download_stall" -lt 3 ] || fail
    fi
    last_upload=$upload_bytes
    last_download=$download_bytes
    if [ "$upload_status" = completed ] && [ "$download_status" = completed ]; then
        break
    fi
    sleep 1
    elapsed=$((elapsed + 1))
done

# A successful upload consumes source EOF. Wait for curl first: if it fails,
# stop the producer even when it is still opening/writing the FIFO.
wait "$upload_pid"
upload_status_code=$?
upload_pid=
if [ "$upload_status_code" -ne 0 ]; then
    stop_workers
fi
wait_workers
[ "$source_status" -eq 0 ] && [ "$upload_status_code" -eq 0 ] &&
    [ "$download_status_code" -eq 0 ] || fail
[ "$upload_status" = completed ] && [ "$download_status" = completed ] || fail
[ "$upload_bytes" -gt 0 ] && [ "$download_bytes" -gt 0 ] || fail
[ "$upload_progressed" = 1 ] && [ "$download_progressed" = 1 ] || fail
source_bytes=$(sed -n 's/^BYTES=\([0-9][0-9]*\)$/\1/p' "$work_dir/source.log")
source_elapsed=$(sed -n 's/^ELAPSED_MS=\([0-9][0-9]*\)$/\1/p' "$work_dir/source.log")
client_download_bytes=$(cat "$work_dir/download.bytes")
[ -n "$source_bytes" ] && [ "$source_bytes" = "$upload_bytes" ] || fail
# The source clock starts before curl connects; server upload elapsed excludes that startup.
[ -n "$source_elapsed" ] && [ "$source_elapsed" -ge "$((duration * 1000))" ] || fail
[ -n "$client_download_bytes" ] && [ "$client_download_bytes" = "$download_bytes" ] || fail
upload_elapsed=$(direction_elapsed upload)
download_elapsed=$(direction_elapsed download)
[ -n "$upload_elapsed" ] && [ -n "$download_elapsed" ] || fail
[ "$download_elapsed" -ge "$(((duration - 1) * 1000))" ] || fail
printf 'source result: bytes=%s elapsed_ms=%s\n' "$source_bytes" "$source_elapsed"
printf 'upload result: %s\n' "$(cat "$work_dir/upload.json")"
printf 'final result: %s\n' "$record"
printf '%s_PASSED\n' "$marker"
