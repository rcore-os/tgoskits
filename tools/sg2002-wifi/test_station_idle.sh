#!/bin/sh
# Exercise the idle probe without a station, timers or network traffic.
set -eu
if [ "${1-}" = --case ]; then
    scenario=$2
    step=0
    case "$scenario" in
        quiet*) WIFI_IDLE_REQUIRE_QUIET=1;;
        normal) WIFI_EXPECT_MHZ=2462; WIFI_IDLE_MAX_P95_MS=19;;
        other_band) WIFI_EXPECT_MHZ=5180;;
        invalid_limit) WIFI_IDLE_MAX_P95_MS=19ms;;
        delayed) WIFI_IDLE_MAX_P95_MS=18;;
    esac
    cat() {
        [ "$1" = /proc/net/dev ] || return 1
        rx=10
        tx=20
        if [ -n "${baseline-}" ]; then rx=11; tx=21; fi
        case "$scenario:$step" in
            quiet_rx:2) rx=12;;
            quiet_tx:2) tx=22;;
            quiet_frozen:*) tx=20;;
            quiet_truncated:2) echo ' wlan0: 100'; return;;
        esac
        echo " wlan0: 100 $rx 0 0 0 0 0 0 200 $tx 0 0 0 0 0 0"
    }
    sleep() { step=$((step + 1)); }
    ip() {
        case "$*" in
            '-4 -o addr show') echo '3: wlan0 inet 192.0.2.10/24';;
            route)
                echo 'default via 192.0.2.1 dev wlan0'
                if [ "$scenario" = wired ]; then echo '192.0.2.1 dev eth0'; fi;;
            *) return 1;;
        esac
    }
    wifi_switch() {
        [ "$1" = status ] || exit 125
        ap=01
        if [ "$scenario:$step" = roam:2 ]; then ap=02; fi
        if [ "$scenario" = channel_only ]; then
            echo "wlan0 connected bssid=02:00:00:00:00:$ap channel=$((step + 1))"
            return
        fi
        freq=2462
        if [ "$scenario:$step" = moved:1 ]; then freq=2412; fi
        echo "wlan0 connected bssid=02:00:00:00:00:$ap tx=6000 kbit/s freq=$freq MHz signal=-$((40 + step)) dBm"
    }
    timeout() {
        [ "$1" = 6 ] || return 1
        shift
        "$@"
    }
    ping() {
        case "$scenario" in other_band|invalid_limit) return 1;; esac
        case "$*" in
            '-q -c 1 192.0.2.1'|'-n -c 1 192.0.2.1') ;;
            *) return 1;;
        esac
        source=192.0.2.1
        if [ "$scenario:$step" = wrong_peer:2 ]; then source=192.0.2.99; fi
        if [ "$scenario:$step" = loss:3 ]; then return 1; fi
        case "$step" in
            0) ms=99;;
            1) ms=10;;
            *) ms=$step;;
        esac
        if [ "$1" = -n ]; then echo "64 bytes from $source: seq=0 ttl=64 time=$ms ms"; fi
        if [ "$scenario:$step" = duplicates:2 ]; then
            echo '1 packets transmitted, 1 received, +1 duplicates, 0% packet loss'
            echo "rtt min/avg/max/mdev = $ms/$ms/$ms/0.000 ms"
        elif [ "$scenario" = iputils ]; then
            echo '1 packets transmitted, 1 received, 0% packet loss, time 0ms'
            echo "rtt min/avg/max/mdev = $ms/$ms/$ms/0.000 ms"
        else
            echo '1 packets transmitted, 1 packets received, 0% packet loss'
            echo "round-trip min/avg/max = $ms/$ms/$ms ms"
        fi
    }
    set -- 20 1
    . "$(dirname "$0")/station_idle.sh"
    exit
fi

check() {
    rc=0
    output=$(env -i PATH="$PATH" sh "$0" --case "$1" 2>&1) || rc=$?
    distribution=$(printf '%s\n' "$output" | grep '^IDLE_RTT_MS ' || :)
    if [ "$distribution" != "${4-}" ]; then
        echo "FAIL $1 unexpected distribution: $distribution" >&2
        exit 1
    fi
    if [ "$rc" != "$2" ] || ! printf '%s\n' "$output" | grep -Fxq "$3"; then
        printf 'FAIL %s rc=%s\n%s\n' "$1" "$rc" "$output" >&2
        exit 1
    fi
    echo "PASS $1"
}
check wired 1 IDLE_ROUTE_AMBIGUOUS
check other_band 1 'IDLE_FREQ_UNCONFIRMED expected_mhz=5180'
check invalid_limit 2 IDLE_INVALID_LIMIT
check moved 1 IDLE_PATH_CHANGED
complete='IDLE_RTT_MS min=2 p50=10 p95=19 max=20'
check quiet_rx 1 'IDLE_TRAFFIC round=2'
check quiet_tx 1 'IDLE_TRAFFIC round=2'
check quiet_frozen 1 IDLE_COUNTERS_UNCONFIRMED
check quiet_truncated 1 IDLE_COUNTERS_UNAVAILABLE
check quiet 0 'IDLE_QUIET verified=20' "$complete"
check delayed 1 'IDLE_ABOVE_TARGET p95_ms=19 max_ms=18' "$complete"
check duplicates 1 'IDLE_MISSED round=2'
check wrong_peer 1 'IDLE_MISSED round=2'
check roam 1 IDLE_PATH_CHANGED
check loss 1 'IDLE_RESULT received=19 requested=20'
check normal 0 'IDLE_RESULT received=20 requested=20' "$complete"
check iputils 0 'IDLE_RESULT received=20 requested=20' "$complete"
check channel_only 1 IDLE_PATH_CHANGED
