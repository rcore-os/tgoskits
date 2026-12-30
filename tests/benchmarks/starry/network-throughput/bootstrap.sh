#!/bin/sh

bench_os=${TG_BENCH_OS:-}
case "$bench_os" in
  ''|linux|starry) ;;
  *)
    echo STARRY_NETWORK_BENCH_FAILED
    exit 1
    ;;
esac
bench_mode=0
[ -z "$bench_os" ] || bench_mode=1

server_ip=${STARRY_NETWORK_BENCH_SERVER:-}
script_url=${STARRY_NETWORK_BENCH_SCRIPT_URL:-}
source_url=${STARRY_NETWORK_BENCH_SOURCE_URL:-}
curl_url=${STARRY_NETWORK_BENCH_CURL_URL:-}
work_root=${STARRY_NETWORK_BENCH_WORKDIR:-}
defer_failed=${STARRY_NETWORK_BENCH_DEFER_FAILED:-0}
script=/tmp/network-bench.sh
source=/tmp/network-upload-source
curl_dir=/tmp/network-curl
result_dir="${TMPDIR:-/tmp}/starry-network-bench"

if [ "$bench_mode" = 1 ]; then
  [ -n "$work_root" ] || {
    printf '\nSTARRY_NETWORK_BENCH_FAILED\n'
    exit 1
  }
  script="${work_root%/}/network-bench.sh"
  source="${work_root%/}/network-upload-source"
  curl_dir="${work_root%/}/network-curl"
  result_dir="${work_root%/}/results"
fi
export STARRY_NETWORK_BENCH_RESULT_DIR="$result_dir"

report_failed() {
  [ "$defer_failed" = 1 ] || echo STARRY_NETWORK_BENCH_FAILED
}

fetch_asset() {
    fetch_url=$1
    fetch_path=$2
    fetch_attempt=1
    while [ "$fetch_attempt" -le 30 ]; do
        if { { command -v wget >/dev/null 2>&1 &&
                wget -q -T 5 -O "$fetch_path.part" "$fetch_url"; } ||
             { command -v curl >/dev/null 2>&1 &&
                curl --connect-timeout 2 --max-time 5 -fsS "$fetch_url" -o "$fetch_path.part"; }; } &&
            [ -s "$fetch_path.part" ] && mv "$fetch_path.part" "$fetch_path"; then
            return 0
        fi
        sleep 1
        fetch_attempt=$((fetch_attempt + 1))
    done
    rm -f "$fetch_path.part"
    return 1
}

prepare_curl() {
    if [ "$bench_mode" = 0 ] && command -v curl >/dev/null 2>&1; then return 0; fi
    [ -n "$curl_url" ] && mkdir -p "$curl_dir" &&
        fetch_asset "$curl_url" "$curl_dir/curl-bundle.tar.gz" &&
        tar -xzf "$curl_dir/curl-bundle.tar.gz" -C "$curl_dir" || return 1
    PATH="$curl_dir:$PATH"
    export PATH
    command -v curl >/dev/null 2>&1
}

if [ -z "$server_ip" ] || [ -z "$script_url" ] || [ -z "$source_url" ] ||
    ! prepare_curl ||
    ! fetch_asset "$script_url" "$script" ||
    ! fetch_asset "$source_url" "$source" ||
    ! chmod +x "$script" "$source"; then
    report_failed
    [ "$bench_mode" = 0 ] || exit 1
    exit 0
fi

"$script" "$server_ip" "$source"
script_status=$?
if [ "$script_status" -eq 0 ]; then
    if [ "$bench_mode" = 1 ]; then exit 0; fi
    sync
    exit $?
fi
report_failed
[ "$bench_mode" = 0 ] || exit "$script_status"
exit 0
