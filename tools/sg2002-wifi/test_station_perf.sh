#!/bin/sh
# Replay single-stream iperf3 summaries without opening sockets.
set -eu

if [ "${1-}" = --case ]; then
    scenario=$2
    WIFI_MAX_UDP_LOSS_PCT=1
    case "$scenario" in
        exactly_one) WIFI_UDP_KBIT=1200;;
        zero_loss|zero_violation) WIFI_MAX_UDP_LOSS_PCT=0;;
        pinned|missing_freq|wrong_unit) WIFI_EXPECT_MHZ=5180;;
        wrong_freq) WIFI_EXPECT_MHZ=2412;;
        invalid_freq) WIFI_EXPECT_MHZ=5GHz;;
        sustained|short_sender|short_receiver) WIFI_PERF_SECONDS=300;;
        invalid_duration) WIFI_PERF_SECONDS=090;;
        underload) WIFI_MIN_RATE_PCT=75;;
        paced|slow_tcp|slow_udp)
            WIFI_TCP_KBIT=16000
            WIFI_UDP_KBIT=2000
            WIFI_MIN_RATE_PCT=80;;
        invalid_rate) WIFI_UDP_KBIT=0;;
        invalid_pct) WIFI_MIN_RATE_PCT=101;;
    esac
    wifi_switch() {
        freq=5180
        ap=01
        tx=54000
        if [ "${direction-}" = download ]; then
            tx=24000
            case "$scenario" in moved) freq=5200;; roam) ap=02;; esac
        fi
        if [ "$scenario" = channel_only ]; then
            channel=36
            if [ "${direction-}" = download ]; then channel=40; fi
            echo "wlan0 connected bssid=02:00:00:00:00:$ap channel=$channel"
        elif [ "$scenario" = missing_freq ]; then
            echo "wlan0 connected bssid=02:00:00:00:00:$ap"
        elif [ "$scenario" = wrong_unit ]; then
            echo "wlan0 connected bssid=02:00:00:00:00:$ap freq=$freq kHz"
        else
            echo "wlan0 connected bssid=02:00:00:00:00:$ap tx=$tx kbit/s freq=$freq MHz"
        fi
    }
    ip() {
        case "$*" in
            '-4 -o addr show') echo '3: wlan0 inet 192.0.2.10/24';;
            route) echo 'default via 192.0.2.1 dev wlan0';;
            *) return 1;;
        esac
    }
    cat() {
        [ "$1" = /proc/net/dev ] || return 1
        rx=5000
        tx=7000
        if [ -n "${report-}" ]; then
            rx=50005000
            tx=50007000
            case "$scenario:$protocol:$direction" in
                frozen:TCP:upload) tx=7000;;
                short_bytes:UDP:download) rx=$((5000 + 834 * 1200 - 1));;
                reset:UDP:upload) rx=0;;
                partial:TCP:download) echo ' wlan0: 12'; return;;
            esac
        fi
        echo " wlan0: $rx 10 0 0 0 0 0 0 $tx 10 0 0 0 0 0 0"
    }
    timeout() {
        case "$scenario" in wrong_freq|missing_freq|wrong_unit|invalid_freq) return 1;; esac
        case "$scenario" in
            sustained|short_sender|short_receiver) [ "$1" = 312 ] || return 1;;
            *) [ "$1" = 20 ] || return 1;;
        esac
        shift
        "$@"
    }
    iperf3() {
        proto=TCP
        reverse=0
        for arg do
            case "$arg" in -u) proto=UDP;; -R) reverse=1;; esac
        done
        if [ "$reverse" = 1 ] && [ "$scenario" != wrong_direction ]; then
            echo 'Reverse mode, remote host 192.0.2.20 is sending'
        fi
        echo '[  4] local 192.0.2.10 port 41632 connected to 192.0.2.20 port 5201'
        row='0.00-8.00 sec 977 KBytes 1000 Kbits/sec'
        rx=$row
        case "$scenario" in
            sustained|short_sender|short_receiver)
                case "$*" in *" -t 300 -i 10 "*) ;; *) return 1;; esac
                row='0.00-300.00 sec 35.8 MBytes 1000 Kbits/sec'
                rx=$row
                case "$scenario:$proto:$reverse" in
                    short_sender:TCP:1) row='0.00-8.00 sec 977 KBytes 1000 Kbits/sec';;
                    short_receiver:UDP:1) rx='0.00-299.49 sec 35.7 MBytes 1000 Kbits/sec';;
                esac;;
        esac
        if [ "$scenario" = paced ] || [ "$scenario" = slow_tcp ] || [ "$scenario" = slow_udp ]; then
            case "$proto:$*" in
                TCP:*" -b 16000K"*) target=16000; actual=12800;;
                UDP:*" -b 2000K"*) target=2000; actual=1600;;
                *) return 1;;
            esac
            case "$scenario:$proto:$reverse" in
                slow_tcp:TCP:1|slow_udp:UDP:0) actual=$((actual - 1));;
            esac
            row="0.00-8.00 sec 1 MBytes $target Kbits/sec"
            rx="0.00-8.00 sec 1 MBytes $actual Kbits/sec"
        fi
        if [ "$proto" = TCP ]; then
            echo "[  4] $row 0 sender"
            echo "[  4] $rx receiver"
            return
        fi
        stream=4
        total=834
        if [ "$scenario" = exactly_one ]; then
            total=1000
            row='0.00-8.00 sec 1.14 MBytes 1200 Kbits/sec'
            rx='0.00-8.00 sec 1.13 MBytes 1188 Kbits/sec'
        fi
        case "$scenario" in sustained|short_sender|short_receiver) total=31250;; esac
        counts=0/$total
        case "$scenario:$reverse" in
            short_receiver:1) counts=0/31197;;
            boundary:0) counts=3/829;;
            exactly_one:0) counts=4/994;;
            zero_violation:1) counts=0/833;;
            tail:0) counts=0/825;;
            combined:1) counts=4/829;;
            impossible:1) counts=0/835;;
            mixed_stream:1) stream=5;;
        esac
        echo "[  4] $row 0.000 ms 0/$total (0%) sender"
        echo "[  $stream] $rx 0.012 ms $counts (0%) receiver"
    }
    set -- 192.0.2.20
    . "$(dirname "$0")/station_perf.sh"
    exit
fi

check() {
    rc=0
    output=$(env -i PATH="$PATH" sh "$0" --case "$1" 2>&1) || rc=$?
    if [ "$rc" != "$2" ] || ! printf '%s\n' "$output" | grep -Fxq "$3"; then
        printf 'FAIL %s rc=%s\n%s\n' "$1" "$rc" "$output" >&2
        exit 1
    fi
    echo "PASS $1"
}

check tail 1 'PERF_BELOW_TARGET UDP upload loss=9/834 max_pct=1'
check combined 1 'PERF_BELOW_TARGET UDP download loss=9/834 max_pct=1'
check impossible 1 'PERF_INVALID UDP download'
check mixed_stream 1 'PERF_INVALID UDP download'
check wrong_direction 1 'PERF_INVALID TCP download'
check boundary 0 'PERF_OK UDP upload kbit_s=1000 jitter_ms=0.012 loss=8/834'
check exactly_one 1 'PERF_BELOW_TARGET UDP upload loss=10/1000 max_pct=1'
check zero_loss 0 PERF_COMPLETE
check zero_violation 1 'PERF_BELOW_TARGET UDP download loss=1/834 max_pct=0'
check complete 0 PERF_COMPLETE
check frozen 1 'PERF_BYTES_MISMATCH TCP upload'
check short_bytes 1 'PERF_BYTES_MISMATCH UDP download'
check reset 1 'PERF_BYTES_MISMATCH UDP upload'
check partial 1 'PERF_COUNTERS_UNAVAILABLE TCP download'
check pinned 0 PERF_COMPLETE
check wrong_freq 1 'PERF_FREQ_UNCONFIRMED expected_mhz=2412'
check missing_freq 1 'PERF_FREQ_UNCONFIRMED expected_mhz=5180'
check wrong_unit 1 'PERF_FREQ_UNCONFIRMED expected_mhz=5180'
check invalid_freq 2 PERF_INVALID_FREQ
check sustained 0 PERF_COMPLETE
check short_sender 1 'PERF_INVALID TCP download'
check short_receiver 1 'PERF_INVALID UDP download'
check invalid_duration 2 PERF_INVALID_LOAD
check underload 1 'PERF_BELOW_TARGET TCP upload kbit_s=1000 target_kbit_s=8000 min_pct=75'
check slow_tcp 1 'PERF_BELOW_TARGET TCP download kbit_s=12799 target_kbit_s=16000 min_pct=80'
check slow_udp 1 'PERF_BELOW_TARGET UDP upload kbit_s=1599 target_kbit_s=2000 min_pct=80'
check paced 0 PERF_COMPLETE
check moved 1 'PERF_PATH_CHANGED TCP download'
check roam 1 'PERF_PATH_CHANGED TCP download'
check invalid_rate 2 PERF_INVALID_LOAD
check invalid_pct 2 PERF_INVALID_LOAD
check channel_only 1 'PERF_PATH_CHANGED TCP download'
