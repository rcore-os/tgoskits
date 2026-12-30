#!/bin/sh
# Measure the first gateway RTT after a quiet interval on an existing station.
# No key material, interface changes, or cleanup of the caller's connection.
set -eu
export LC_ALL=C
check_only=0
if [ "${1-}" = --check ]; then check_only=1; shift; fi
rounds=${1-10}
idle=${2-5}
[ "$#" -le 2 ] || exit 2
for n in "$rounds" "$idle"; do
    case "$n" in ''|0*|*[!0-9]*|????*) exit 2;; esac
done
[ "$rounds" -le 100 ] && [ "$idle" -le 600 ] || exit 2
for cmd in awk ip ping sleep timeout; do command -v "$cmd" >/dev/null || exit 2; done
expected_mhz=${WIFI_EXPECT_MHZ-}
case "$expected_mhz" in
    ''|[1-9][0-9][0-9][0-9]) ;;
    *) echo IDLE_INVALID_FREQ; exit 2;;
esac
max_p95=${WIFI_IDLE_MAX_P95_MS-}
case "$max_p95" in
    '') ;;
    0*|*[!0-9]*|?????*) echo IDLE_INVALID_LIMIT; exit 2;;
esac
track_station=0
if command -v wifi_switch >/dev/null; then track_station=1; fi
quiet=${WIFI_IDLE_REQUIRE_QUIET-0}
case "$quiet" in
    0) ;;
    1) command -v cat >/dev/null || exit 2;;
    *) echo IDLE_INVALID_QUIET; exit 2;;
esac
if [ "$check_only" = 1 ]; then exit 0; fi

read_counters() {
    stats=$(cat /proc/net/dev) && counters=$(printf '%s\n' "$stats" | awk '
        $1 == "wlan0:" {
            if (++rows != 1 || NF != 17 || $3 !~ /^[0-9]+$/ || $11 !~ /^[0-9]+$/) exit 1
            print $3, $11
        }
        END { if (rows != 1) exit 1 }
    ') || { echo IDLE_COUNTERS_UNAVAILABLE; exit 1; }
}

path_snapshot() {
    addresses=$(ip -4 -o addr show) || return 1
    routes=$(ip route) || return 1
    printf '%s\n' "$addresses" | awk '
        $3 == "inet" && $2 != "lo" {
            if ($2 != "wlan0" || ++count > 1 || index($4, "/") < 2) exit 1
            print $4
        }
        END { if (count != 1) exit 1 }
    ' || return 1
    printf '%s\n' "$routes" | awk '
        {
            for (i=1; i<=NF; i++)
                if ($i == "dev" && $(i+1) != "wlan0" && $(i+1) != "lo") exit 1
        }
        $1 == "default" {
            if (++count > 1 || $2 != "via" || $4 != "dev" || $5 != "wlan0") exit 1
            if (split($3, a, "[.]") != 4 || a[1] < 1 || a[1] >= 224 || a[1] == 127) exit 1
            for (i=1; i<=4; i++) if (a[i] !~ /^(0|[1-9][0-9]*)$/ || a[i] > 255) exit 1
            print $3
        }
        END { if (count != 1) exit 1 }
    ' || return 1
    if [ "$track_station" = 1 ]; then
        status=$(wifi_switch status) || return 1
        printf '%s\n' "$status" | awk '
            NR != 1 || $1 != "wlan0" || $2 != "connected" || $3 !~ /^bssid=.+/ { exit 1 }
            {
                print $3
                for (i=4; i<=NF; i++) {
                    if ($i ~ /^freq=/) print $i, $(i+1)
                    if ($i ~ /^channel=/) print $i
                }
            }
            END { if (NR != 1) exit 1 }
        '
    fi
}

probe() {
    result=$(timeout 6 ping -n -c 1 "$gateway") || return 1
    printf '%s\n' "$result" | awk -v peer="$gateway:" '
        $2 == "bytes" && $3 == "from" { if ($4 != peer) exit 1; replies++ }
        /^[0-9]+ packets? transmitted,/ {
            if ($0 !~ /^1 packets? transmitted, 1 (packets? )?received,/ ||
                /[+][1-9][0-9]* duplicates?,/) exit 1
            delivered++
        }
        /^(round-trip|rtt) .* = .* ms$/ {
            split($(NF-1), rtt, "/")
            samples++
        }
        END {
            if (replies != 1 || delivered != 1 || samples != 1 ||
                rtt[2] !~ /^[0-9]+([.][0-9]+)?$/) exit 1
            print rtt[2]
        }
    '
}

check_path() {
    current=$(path_snapshot) && [ "$current" = "$path" ] || { echo IDLE_PATH_CHANGED; exit 1; }
}

path=$(path_snapshot) || { echo IDLE_ROUTE_AMBIGUOUS; exit 1; }
if [ -n "$expected_mhz" ]; then
    printf '%s\n' "$path" | awk -v expected="freq=$expected_mhz MHz" '
        /^freq=/ { count++; actual=$0 }
        END { if (count != 1 || actual != expected) exit 1 }
    ' || { echo "IDLE_FREQ_UNCONFIRMED expected_mhz=$expected_mhz"; exit 1; }
fi
gateway=$(printf '%s\n' "$path" | awk 'NR == 2 { print }')
[ -n "$gateway" ] && [ "$gateway" != "${path%%/*}" ] || { echo IDLE_ROUTE_AMBIGUOUS; exit 1; }
# Prime ARP and verify that this ping implementation reports a usable RTT.
if [ "$quiet" = 1 ]; then
    read_counters
    before=$counters
fi
baseline=$(probe) || { echo IDLE_BASELINE_FAILED; exit 1; }
check_path
if [ "$quiet" = 1 ]; then
    read_counters
    # A frozen counter must not pass every quiet interval.
    printf '%s %s\n' "$before" "$counters" | awk '$3 <= $1 || $4 <= $2 { exit 1 }' ||
        { echo IDLE_COUNTERS_UNCONFIRMED; exit 1; }
fi
echo "IDLE_START rounds=$rounds idle_s=$idle baseline_ms=$baseline"
round=0
received=0
times=
while [ "$round" -lt "$rounds" ]; do
    round=$((round + 1))
    if [ "$quiet" = 1 ]; then
        read_counters
        before=$counters
    fi
    sleep "$idle"
    check_path
    if [ "$quiet" = 1 ]; then
        read_counters
        [ "$before" = "$counters" ] || { echo "IDLE_TRAFFIC round=$round"; exit 1; }
    fi
    first=$(probe) || first=
    check_path
    if [ -n "$first" ]; then
        received=$((received + 1))
        times="$times $first"
        echo "IDLE_SAMPLE round=$round first_ms=$first"
    else
        echo "IDLE_MISSED round=$round"
    fi
done
echo "IDLE_RESULT received=$received requested=$rounds"
[ "$received" -eq "$rounds" ] || exit 1
if [ "$quiet" = 1 ]; then echo "IDLE_QUIET verified=$rounds"; fi
# Nearest-rank percentiles for at most 100 samples, excluding the ARP warmup.
printf '%s\n' "$times" | awk -v limit="$max_p95" '
    {
        for (i=1; i<=NF; i++) {
            for (j=i; j>1 && sorted[j-1]+0 > $i+0; j--) sorted[j]=sorted[j-1]
            sorted[j]=$i
        }
        p95=sorted[int((95*NF+99)/100)]
        printf "IDLE_RTT_MS min=%s p50=%s p95=%s max=%s\n", sorted[1],
            sorted[int((NF+1)/2)], p95, sorted[NF]
        if (limit != "" && p95+0 > limit+0) {
            printf "IDLE_ABOVE_TARGET p95_ms=%s max_ms=%s\n", p95, limit
            exit 1
        }
    }
'
