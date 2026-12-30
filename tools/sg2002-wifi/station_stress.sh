#!/bin/sh
# Dedicated test station only. --current never takes ownership of the link.
set -eu
export LC_ALL=C
recovery=${WIFI_WAIT_RECOVERY-0}
monitor=${WIFI_MONITOR_CHECK-off}
station=idle
if [ "${1-}" = --current ]; then
    if [ "$#" != 2 ] || [ "$recovery" != 0 ] || [ "$monitor" != off ]; then
        echo CURRENT_CONFIG_INVALID
        exit 2
    fi
    station=borrowed
    rounds=0
    blocks=$2
else
    ssid=${1:?usage: station_stress.sh SSID PMK_FILE [RECONNECTS [FIVE_MINUTE_BLOCKS]] or --current BLOCKS}
    key=${2:?missing PMK file}
    [ -r "$key" ] || exit 2
    rounds=${3-100}
    blocks=${4-6}
fi
expected_power=${WIFI_EXPECT_POWER-}
case "$expected_power" in ''|on|off) ;; *) exit 2;; esac
expected_mhz=${WIFI_EXPECT_MHZ-}
case "$expected_mhz" in ''|[1-9][0-9][0-9][0-9]) ;; *) exit 2;; esac
command -v awk >/dev/null || exit 2
case "$recovery" in 0|1) ;; *) exit 2;; esac
case "$monitor" in
    off) ;;
    stress|reset-and-stress)
        command -v monitor_check >/dev/null || exit 2
        command -v mktemp >/dev/null || exit 2;;
    *) exit 2;;
esac
pair_echo=${WIFI_PAIR_ECHO-0}
if [ "${WIFI_PAIR_TRACE+x}" = x ] && [ "$pair_echo:$WIFI_PAIR_TRACE" != 1:wlan0 ]; then
    echo PAIR_CONFIG_INVALID
    exit 2
fi
case "$pair_echo" in
    0) ;;
    1) command -v station_pairs >/dev/null || exit 2
       command -v timeout >/dev/null || exit 2;;
    *) exit 2;;
esac
pair_rounds=${WIFI_PAIR_ROUNDS-1}
case "$pair_echo:$pair_rounds" in
    0:1|1:[1-9]|1:[1-9][0-9]|1:1[01][0-9]|1:120) ;;
    *) echo PAIR_CONFIG_INVALID; exit 2;;
esac
parallel=${WIFI_PARALLEL_PING-0}
case "$parallel" in
    0) ;;
    1) command -v mktemp >/dev/null || exit 2;;
    *) exit 2;;
esac
# Require less than 1% loss per block, even when ping rounds both
# 15 and 16 missing replies to the same percentage.
minimum=${WIFI_MIN_REPLIES-1486}
for count in "$rounds" "$blocks" "$minimum"; do
    case "$count" in ''|*[!0-9]*) exit 2;; esac
done
[ "$minimum" -ge 1 ] && [ "$minimum" -le 1501 ] || exit 2
[ "$rounds" -le 1000 ] && [ "$blocks" -le 12 ] || exit 2
command -v wifi_switch >/dev/null || exit 2
idle_script=
if [ -n "${WIFI_IDLE_ROUNDS-}${WIFI_IDLE_SECONDS-}${WIFI_IDLE_MAX_P95_MS-}" ] ||
    [ "${WIFI_IDLE_REQUIRE_QUIET-0}" != 0 ]; then
    idle_script=$(dirname "$0")/station_idle.sh
    idle_rounds=${WIFI_IDLE_ROUNDS-10}
    idle_seconds=${WIFI_IDLE_SECONDS-5}
    sh "$idle_script" --check "$idle_rounds" "$idle_seconds" ||
        { echo IDLE_CONFIG_INVALID; exit 2; }
fi

check_role() {
    actual=$(wifi_switch mode "$1") && [ "$actual" = "$2" ] ||
        { echo "WLAN_MODE_MISMATCH $1 expected=$2"; return 1; }
    actual=$(wifi_switch protocol "$1") && [ "$actual" = "IEEE 802.11" ] ||
        { echo "WLAN_PROTOCOL_MISMATCH $1"; return 1; }
}

check_interface_policy() {
    if [ -n "$expected_power" ]; then
        power=$(wifi_switch power) && [ "$power" = "$expected_power" ] ||
            { echo "WLAN_POWER_MISMATCH expected=$expected_power"; return 1; }
    fi
    [ "$monitor" != off ] || return 0
    check_role wlan0 Managed && check_role mon0 Monitor
}

offline() {
    status=$(wifi_switch status) || return 1
    [ "$status" = "wlan0 disconnected" ] || { echo "$status"; return 1; }
    addr=$(ip -4 -o addr show dev wlan0) || return 1
    routes=$(ip route show dev wlan0) || return 1
    [ -z "$addr" ] && [ -z "$routes" ]
}

sample() {
    echo "SAMPLE $1"
    cat /proc/uptime
    # MemAvailable includes reclaimable pages and cannot replace an idle
    # MemFree reading when comparing consecutive reconnect batches.
    if ! memory=$(grep -E '^(MemFree|MemAvailable):' /proc/meminfo) ||
        ! printf '%s\n' "$memory" | awk '
            $1 == "MemFree:" {
                if (NF != 3 || $2 !~ /^[0-9]+$/ || $3 != "kB") exit 1
                count++
            }
            END { if (count != 1) exit 1 }
        '; then
        echo "MEMORY_SAMPLE_FAILED $1"
        return 1
    fi
    printf '%s\n' "$memory"
    grep 'wlan0:' /proc/net/dev
    if [ -r /sys/kernel/debug/net_queue ]; then
        grep ' wlan0 ' /sys/kernel/debug/net_queue
    fi
}

connect() {
    # A failed join can still leave pending station configuration.
    {
        station=owned
        wifi_switch sta "$ssid" --pmk-stdin
    } < "$key" || return 1
    wait_ready 25 DHCP_MISSING
}

# An empty snapshot means DHCP is still pending. Never use partial ip output.
station_path() {
    addresses=$(ip -4 -o addr show) || return 1
    routes=$(ip route) || return 1
    printf '%s\n' "$addresses" "$routes" | awk '
        function unicast(ip, a, i) {
            if (split(ip, a, "[.]") != 4 || a[1] < 1 || a[1] >= 224 || a[1] == 127) return 0
            for (i=1; i<=4; i++) if (a[i] !~ /^(0|[1-9][0-9]*)$/ || a[i] > 255) return 0
            return 1
        }
        function number(ip, a) {
            split(ip, a, "[.]")
            return ((a[1]*256 + a[2])*256 + a[3])*256 + a[4]
        }
        $3 == "inet" {
            if ($2 == "lo") next
            if ($2 != "wlan0" || ++naddr > 1 || split($4, cidr, "/") != 2 ||
                !unicast(cidr[1]) || cidr[2] !~ /^[0-9]+$/ || cidr[2] > 32) exit 1
            address=$4
            next
        }
        {
            for (i=1; i<=NF; i++)
                if ($i == "dev" && $(i+1) != "wlan0" && $(i+1) != "lo") exit 1
        }
        $1 == "default" {
            if (++ndefault > 1 || $2 != "via" || !unicast($3) ||
                $4 != "dev" || $5 != "wlan0") exit 1
            gateway=$3
        }
        END {
            if (naddr == 1 && ndefault == 1) {
                # BusyBox awk can be built without exponentiation.
                size = 1
                for (i=cidr[2]; i<32; i++) size *= 2
                host = number(cidr[1])
                hop = number(gateway)
                network = int(host / size) * size
                if (hop == host || hop < network || hop >= network + size ||
                    (size > 2 && (host == network || host == network + size - 1 ||
                                  hop == network || hop == network + size - 1))) exit 1
                print gateway, address
            }
        }
    '
}

read_station() {
    status=$(wifi_switch status) && identity=$(printf '%s\n' "$status" | awk '
        NR != 1 || $1 != "wlan0" || $2 != "connected" || $3 !~ /^bssid=.+/ { exit 1 }
        {
            for (i=4; i<=NF; i++) {
                if ($i ~ /^freq=/) {
                    if (freq || $i !~ /^freq=[1-9][0-9]*$/ || $(i+1) != "MHz") exit 1
                    freq = $i
                }
                if ($i ~ /^channel=/) {
                    if (channel || $i !~ /^channel=[1-9][0-9]*$/) exit 1
                    channel = $i
                }
            }
            print $3, freq, channel
        }
        END { if (NR != 1) exit 1 }
    ') || { echo WLAN_ASSOCIATION_UNCONFIRMED; return 1; }
    bssid=${identity%% *}
    channel_info=${identity#* }
    if [ -n "$expected_mhz" ] && [ "${channel_info%% *}" != "freq=$expected_mhz" ]; then
        echo "WLAN_FREQUENCY_MISMATCH expected_mhz=$expected_mhz"
        return 1
    fi
}

remember_station() {
    read_station || return 1
    joined_bssid=$bssid
    joined_channel=$channel_info
}

check_path() {
    current=$(station_path) && [ "$current" = "$path" ] ||
        { echo WLAN_PATH_CHANGED; return 1; }
    check_association
}

check_association() {
    read_station || return 1
    [ "$bssid" = "$joined_bssid" ] || { echo WLAN_BSSID_CHANGED; return 1; }
    [ "$channel_info" = "$joined_channel" ] || { echo WLAN_CHANNEL_CHANGED; return 1; }
}

wait_ready() {
    n=0
    while [ "$n" -lt "$1" ]; do
        path=$(station_path) || { echo WLAN_PATH_INVALID; return 1; }
        if [ -n "$path" ]; then
            gateway=${path%% *}
            if [ "$station" = borrowed ]; then
                check_association || return 1
            else
                remember_station || return 1
            fi
            echo "$status"
            check_interface_policy || return 1
            echo "WLAN_GATEWAY $gateway"
            echo "WLAN_ADDRESS ${path#* }"
            return 0
        fi
        n=$((n + 1))
        sleep 1
    done
    echo "$2"
    return 1
}

check_gateway() {
    check_path || return 1
    if result=$(ping -q -c 3 "$gateway") &&
        counts=$(printf '%s\n' "$result" | ping_counts) && [ "$counts" = "3 3" ]; then
        echo "$result"
        check_path
        return
    fi
    echo "$result"
    echo "GATEWAY_FAILED $1"
    wifi_switch status || echo STATUS_UNAVAILABLE
    sample "gateway-failed-$1"
    return 1
}

disconnect() {
    case "$station" in idle|borrowed) return 0;; esac
    if [ "$station" = owned ]; then
        # Never issue a second off if interrupted while checking teardown.
        station=failed
        wifi_switch off || return 1
        station=verifying
    fi
    if [ "$station" = verifying ] && sleep 2 && offline && check_interface_policy; then
        station=idle
        echo DISCONNECT_VERIFIED
    else
        station=failed
        return 1
    fi
}

# Keep actual counts even when duplicate replies make ping stop early.
ping_counts() {
    awk '
        /^[0-9]+ packets transmitted,/ {
            rows++
            if ($1 > 1501 || $4 !~ /^[0-9]+$/ || $4 > $1) next
            # A truncated summary may be missing the duplicate count.
            pos = ($5 == "packets" ? 6 : 5)
            if ($pos != "received,") next
            pos++
            duplicates = ($pos ~ /^[+][1-9][0-9]*$/ && $(pos+1) ~ /^duplicates?,$/)
            if (duplicates) pos += 2
            if ($pos !~ /^[0-9]+([.][0-9]+)?%$/ || $pos + 0 > 100 ||
                $(pos+1) != "packet" || $(pos+2) !~ /^loss,?$/) next
            sent = $1 + 0
            received = $4 + 0
        }
        END {
            if (rows != 1 || !sent) exit 1
            print sent, received
            if (duplicates) exit 1
        }
    '
}

ping_pid=
ping_report=
cleanup() {
    result_code=$?
    trap - EXIT
    trap '' HUP INT TERM
    if [ -n "$ping_pid" ]; then
        kill "$ping_pid" 2>/dev/null || :
        wait "$ping_pid" || :
    fi
    if [ -n "$ping_report" ] && ! rm -f "$ping_report"; then
        echo REPORT_CLEANUP_FAILED
        result_code=125
    fi
    if ! disconnect; then
        echo CLEANUP_FAILED
        result_code=125
    fi
    exit "$result_code"
}

if [ "$station" = borrowed ]; then
    check_role wlan0 Managed
    remember_station
else
    offline || { echo WLAN0_NOT_IDLE; exit 1; }
fi
check_interface_policy
if [ "$monitor" != off ]; then monitor_check --idle; fi
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
sample initial
if [ "$station" = borrowed ]; then
    wait_ready 25 DHCP_MISSING
else
    connect
fi
check_gateway 0
sample connected
if [ "$recovery" = 1 ]; then
    # Only observe the local fault. A second sta command would mask a broken retry.
    echo WAITING_FOR_LINK_LOSS
    remaining=120
    until offline >/dev/null; do
        remaining=$((remaining - 1))
        [ "$remaining" -gt 0 ] || { echo LINK_LOSS_NOT_OBSERVED; exit 1; }
        sleep 0.25
    done
    echo LINK_LOSS_VERIFIED
    # AX210 allows 63 s of backoff, six 10 s attempts and 25 s for DHCP.
    wait_ready 150 AUTO_RECOVERY_TIMEOUT
    check_gateway recovery
    echo AUTO_RECOVERY_OK
fi
fail=0
if [ "$monitor" != off ]; then
    check_path
    ping_report=$(mktemp "${TMPDIR:-/tmp}/station-ping.XXXXXX")
    ping -q -i 0.2 -s 1400 -c 125 "$gateway" >"$ping_report" &
    ping_pid=$!
    if [ "$monitor" = reset-and-stress ]; then monitor_check --pcap-reset; fi
    monitor_check "$ssid" --stress
    check_interface_policy
    ping_ok=1
    wait "$ping_pid" || ping_ok=0
    ping_pid=
    counts=$(ping_counts <"$ping_report") || ping_ok=0
    counts=${counts:-"unknown unknown"}
    sent=${counts% *}
    received=${counts#* }
    check_path
    cat "$ping_report"
    rm -f "$ping_report"
    ping_report=
    # Round up to keep the same minimum delivery ratio as a long batch.
    monitor_min=$(awk -v n="$minimum" 'BEGIN { print int((n * 125 + 1500) / 1501) }')
    echo "MONITOR_PING received=$received sent=$sent minimum=$monitor_min"
    if [ "$ping_ok" != 1 ] || [ "$sent" != 125 ] || [ "$received" -lt "$monitor_min" ]; then
        echo MONITOR_PING_FAILED
        fail=1
    fi
fi
if [ -n "${WIFI_IPERF_SERVER-}" ]; then
    check_path
    sh "$(dirname "$0")/station_perf.sh" "$WIFI_IPERF_SERVER" "${WIFI_IPERF_PORT-5201}" || fail=1
    check_path
fi
if [ "$parallel" = 1 ]; then
    check_path
    ping_report=$(mktemp "${TMPDIR:-/tmp}/station-ping.XXXXXX")
    ping -q -i 0.05 -c 250 -s 700 "$gateway" >"$ping_report" &
    ping_pid=$!
    pair_ok=1
    second=$(ping -q -i 0.05 -c 250 -s 700 "$gateway") || pair_ok=0
    wait "$ping_pid" || pair_ok=0
    ping_pid=
    first=$(cat "$ping_report")
    rm -f "$ping_report"
    ping_report=
    check_path
    pair_min=$(awk -v n="$minimum" 'BEGIN { print int((n * 250 + 1500) / 1501) }')
    stream=0
    for report in "$first" "$second"; do
        stream=$((stream + 1))
        printf '%s\n' "$report"
        counts=$(printf '%s\n' "$report" | ping_counts) || pair_ok=0
        counts=${counts:-"unknown unknown"}
        sent=${counts% *}
        received=${counts#* }
        echo "PARALLEL_PING stream=$stream received=$received sent=$sent minimum=$pair_min"
        if [ "$sent" != 250 ] || [ "$received" -lt "$pair_min" ]; then pair_ok=0; fi
    done
    if [ "$pair_ok" != 1 ]; then
        echo PARALLEL_PING_FAILED
        fail=1
    fi
fi
if [ "$pair_echo" = 1 ]; then
    check_path
    pair_round=0
    pair_failed=0
    while [ "$pair_round" -lt "$pair_rounds" ]; do
        pair_round=$((pair_round + 1))
        echo "PAIR_ROUND $pair_round"
        # A completed but lossy round returns 1. Stop on a stalled or
        # broken tool so the EXIT trap can release the station.
        pair_status=0
        timeout 45 station_pairs "$gateway" || pair_status=$?
        if [ "$pair_status" -gt 1 ]; then
            echo "PAIR_ABORT round=$pair_round status=$pair_status"
            # Keep timeout and signal exits distinguishable from loss or
            # setup failures. Cleanup failure still takes precedence.
            case "$pair_status" in 124|143) exit "$pair_status";; esac
            exit 1
        fi
        if [ "$pair_status" = 1 ]; then
            echo PAIR_ECHO_FAILED
            pair_failed=$((pair_failed + 1))
            fail=1
        fi
        check_path
    done
    echo "PAIR_SUMMARY rounds=$pair_round failed=$pair_failed"
fi
block=0
total=0
total_sent=0
while [ "$block" -lt "$blocks" ]; do
    block=$((block + 1))
    check_path
    echo "LARGE_PING $block"
    ping_ok=1
    report=$(ping -q -i 0.2 -s 1400 -c 1501 "$gateway") || ping_ok=0
    printf '%s\n' "$report"
    check_path
    counts=$(printf '%s\n' "$report" | ping_counts) || ping_ok=0
    counts=${counts:-"unknown unknown"}
    sent=${counts% *}
    received=${counts#* }
    if [ "$ping_ok" != 1 ] || [ "$sent" != 1501 ] || [ "$received" -lt "$minimum" ]; then
        echo "LARGE_PING_FAILED block=$block received=$received sent=$sent minimum=$minimum"
        fail=1
    fi
    if [ "$sent" = unknown ]; then
        total=unknown
        total_sent=unknown
    elif [ "$total" != unknown ]; then
        total=$((total + received))
        total_sent=$((total_sent + sent))
    fi
    echo "$status"
    sample "load-$block"
done
if [ "$blocks" -gt 0 ]; then
    echo "LOAD_SUMMARY received=$total sent=$total_sent"
fi
if [ -n "$idle_script" ]; then
    check_path
    sh "$idle_script" "$idle_rounds" "$idle_seconds"
    check_path
fi
if [ "$station" = borrowed ]; then
    check_path
    sample connected-end
    exit "$fail"
fi
disconnect
sample idle
i=0
while [ "$i" -lt "$rounds" ]; do
    i=$((i + 1))
    echo "RECONNECT $i"
    if ! connect; then
        echo REJOIN_FAILED
        fail=1
    elif check_gateway "$i"; then
        echo REJOIN_OK
    else
        fail=1
    fi
    disconnect
    if [ $((i % 10)) -eq 0 ]; then sample "idle-$i"; fi
done
trap - EXIT
exit "$fail"
