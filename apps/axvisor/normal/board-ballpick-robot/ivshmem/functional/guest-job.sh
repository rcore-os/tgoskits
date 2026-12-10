#!/bin/sh
set -eu

state_root=/tmp/ballpick-ivshmem-job
wait_limit=30

job_fail() {
    printf 'BALLPICK_JOB_FAIL command=%s role=%s peer=%s reason=%s\n' \
        "$job_command" "$job_role" "$job_peer" "$1" >&2
    exit 1
}

show_log() {
    cat "$1" 2>/dev/null || :
}

if [ "$#" -ne 3 ]; then
    job_command=unknown
    job_role=unknown
    job_peer=unknown
    job_fail usage
fi

job_command=$1
job_role=$2
job_peer=$3

case "$job_command" in
    start|result) ;;
    *) job_fail invalid-command ;;
esac
case "$job_role" in
    send|reply) ;;
    *) job_fail invalid-role ;;
esac
case "$job_peer" in
    ''|*[!0-9]*) job_fail invalid-peer ;;
esac

job_dir="$state_root/$job_role-$job_peer"
current_file="$job_dir/current"

if [ "$job_command" = start ]; then
    [ -x /usr/bin/ivshmem-roundtrip ] ||
        job_fail missing-ivshmem-roundtrip
    mkdir -p "$job_dir" || job_fail create-state-directory
    run_dir=$(mktemp -d "$job_dir/run.XXXXXX") ||
        job_fail create-run-directory
    log_file="$run_dir/log"
    status_file="$run_dir/status"
    : >"$log_file" || job_fail create-log

    pointer_tmp="$job_dir/current.tmp.$$"
    if ! printf '%s\n' "$run_dir" >"$pointer_tmp" ||
        ! mv "$pointer_tmp" "$current_file"
    then
        job_fail publish-run
    fi

    (
        child_status=0
        /usr/bin/ivshmem-roundtrip \
            "$job_role" "$job_peer" 30000 \
            >"$log_file" 2>&1 || child_status=$?
        status_tmp="$run_dir/status.tmp"
        if printf '%s\n' "$child_status" >"$status_tmp" &&
            mv "$status_tmp" "$status_file"
        then
            :
        else
            printf 'BALLPICK_JOB_FAIL command=start role=%s peer=%s reason=status-publish\n' \
                "$job_role" "$job_peer" >>"$log_file"
        fi
        printf 'BALLPICK_IVSHMEM_EXIT=%s\n' "$child_status" >>"$log_file"
    ) &

    ticks=0
    while [ "$ticks" -lt "$wait_limit" ]; do
        if grep -q '^BALLPICK_IVSHMEM_WAITING\($\|[[:space:]]\)' "$log_file"; then
            show_log "$log_file"
            printf 'BALLPICK_JOB_READY role=%s peer=%s\n' \
                "$job_role" "$job_peer"
            exit 0
        fi
        if [ -f "$status_file" ]; then
            show_log "$log_file"
            job_fail exited-before-ready
        fi
        sleep 1
        ticks=$((ticks + 1))
    done
    show_log "$log_file"
    job_fail waiting-timeout
fi

[ -r "$current_file" ] || job_fail no-current-run
run_dir=$(cat "$current_file") || job_fail read-current-run
case "$run_dir" in
    "$job_dir"/run.*) ;;
    *) job_fail invalid-current-run ;;
esac
log_file="$run_dir/log"
status_file="$run_dir/status"
[ -r "$log_file" ] || job_fail missing-log

ticks=0
while [ "$ticks" -lt "$wait_limit" ]; do
    if [ -f "$status_file" ]; then
        show_log "$log_file"
        child_status=$(cat "$status_file") || job_fail read-status
        case "$child_status" in
            ''|*[!0-9]*) job_fail invalid-status ;;
        esac
        [ "$child_status" -eq 0 ] ||
            job_fail "workload-exit-$child_status"
        printf 'BALLPICK_JOB_PASS role=%s peer=%s\n' \
            "$job_role" "$job_peer"
        exit 0
    fi
    if grep -q '^BALLPICK_JOB_FAIL' "$log_file"; then
        show_log "$log_file"
        job_fail status-publish
    fi
    sleep 1
    ticks=$((ticks + 1))
done
show_log "$log_file"
job_fail result-timeout
