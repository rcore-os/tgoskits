#!/bin/sh
# Run on a dedicated station against the caller's own iperf3 peer.
set -eu
export LC_ALL=C
peer=${1:?usage: station_perf.sh SERVER_IPV4 [PORT]}
port=${2-5201}
case "$port" in ''|*[!0-9]*) exit 2;; esac
[ "$port" -ge 1 ] && [ "$port" -le 65535 ] || exit 2
printf '%s\n' "$peer" | awk -F. '
    NR != 1 || NF != 4 || $1 < 1 || $1 >= 224 || $1 == 127 { exit 1 }
    { for (i=1; i<=4; i++) if ($i !~ /^(0|[1-9][0-9]*)$/ || $i > 255) exit 1 }
' || exit 2
command -v iperf3 >/dev/null && command -v timeout >/dev/null || exit 2
max_loss=${WIFI_MAX_UDP_LOSS_PCT-100}
case "$max_loss" in [0-9]|[1-9][0-9]|100) ;; *) exit 2;; esac
tcp_kbit=${WIFI_TCP_KBIT-8000}
udp_kbit=${WIFI_UDP_KBIT-1000}
min_pct=${WIFI_MIN_RATE_PCT-0}
invalid_load() { echo PERF_INVALID_LOAD; exit 2; }
seconds=${WIFI_PERF_SECONDS-8}
case "$seconds" in ''|0*|*[!0-9]*|????*) invalid_load;; esac
[ "$seconds" -ge 8 ] && [ "$seconds" -le 900 ] || invalid_load
# Bound the in-memory report to about 30 intervals even on a long run.
interval=$(((seconds + 29) / 30))
for rate in "$tcp_kbit" "$udp_kbit"; do
    case "$rate" in ''|0*|*[!0-9]*|??????*) invalid_load;; esac
    [ "$rate" -ge 100 ] && [ "$rate" -le 65000 ] || invalid_load
done
case "$min_pct" in [0-9]|[1-9][0-9]|100) ;; *) invalid_load;; esac
expected_mhz=${WIFI_EXPECT_MHZ-}
case "$expected_mhz" in
    ''|[1-9][0-9][0-9][0-9]) ;;
    *) echo PERF_INVALID_FREQ; exit 2;;
esac
track_station=0
if command -v wifi_switch >/dev/null; then track_station=1; fi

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
    # A dedicated station must have no competing egress in the main table.
    printf '%s\n' "$routes" | awk '
        {
            for (i=1; i<=NF; i++)
                if ($i == "dev" && $(i+1) != "wlan0" && $(i+1) != "lo") exit 1
        }
        $1 == "default" {
            if (++count > 1 || $2 != "via" || $4 != "dev" || $5 != "wlan0") exit 1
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
        ' || return 1
        printf 'PERF_STATION %s\n' "$status" >&2
    fi
}

path=$(path_snapshot) || { echo PERF_ROUTE_AMBIGUOUS; exit 1; }
# All later snapshots must match this one, including its frequency.
if [ -n "$expected_mhz" ]; then
    printf '%s\n' "$path" | awk -v expected="freq=$expected_mhz MHz" '
        /^freq=/ { count++; actual=$0 }
        END { if (count != 1 || actual != expected) exit 1 }
    ' || { echo "PERF_FREQ_UNCONFIRMED expected_mhz=$expected_mhz"; exit 1; }
fi
source_ip=${path%%/*}
[ "$source_ip" != "$peer" ] || exit 2

check_path() {
    current=$(path_snapshot) && [ "$current" = "$path" ] ||
        { echo "PERF_PATH_CHANGED $protocol $direction"; exit 1; }
}

station_bytes() {
    counters=$(cat /proc/net/dev) && printf '%s\n' "$counters" | awk '
        $1 == "wlan0:" {
            if (++rows != 1 || NF != 17 || $2 !~ /^[0-9]+$/ || $10 !~ /^[0-9]+$/) exit 1
            print $2, $10
        }
        END { if (rows != 1) exit 1 }
    '
}

measure() {
    protocol=$1
    direction=$2
    target=$3
    shift 3
    check_path
    echo "PERF_START $protocol $direction"
    report=
    before=$(station_bytes) || { echo "PERF_COUNTERS_UNAVAILABLE $protocol $direction"; exit 1; }
    if ! report=$(timeout "$((seconds + 12))" iperf3 -4 -c "$peer" -p "$port" -B "$source_ip" \
        --connect-timeout 3000 -t "$seconds" -i "$interval" -f k -b "${target}K" "$@" 2>&1); then
        printf '%s\n' "$report"
        echo "PERF_FAILED $protocol $direction"
        exit 1
    fi
    after=$(station_bytes) || { echo "PERF_COUNTERS_UNAVAILABLE $protocol $direction"; exit 1; }
    printf '%s\n' "$report"
    check_path
    printf '%s\n' "$report" | awk -v proto="$protocol" -v dir="$direction" \
        -v before="$before" -v after="$after" \
        -v target="$target" -v minimum="$min_pct" -v duration="$seconds" \
        -v src="$source_ip" -v dst="$peer" -v port="$port" -v limit="$max_loss" '
        function decimal(s) { return s ~ /^[0-9]+([.][0-9]+)?$/ }
        function stream(line) {
            if (!match(line, /^\[ *[0-9]+\]/)) return ""
            return substr(line, 1, RLENGTH)
        }
        /^Reverse mode,/ {
            reverse++
            if ($0 != "Reverse mode, remote host " dst " is sending") invalid=1
        }
        / connected to / {
            connections++
            id=stream($0)
            if (id == "" || NF < 9 || $(NF-8) != "local" || $(NF-7) != src || $(NF-6) != "port" ||
                $(NF-5) !~ /^[0-9]+$/ || $(NF-2) != dst ||
                $(NF-1) != "port" || $NF != port) invalid=1
        }
        $NF == "sender" || $NF == "receiver" {
            if (stream($0) != id) invalid=1
            rows[$NF]++
            rates=times=stats=0
            for (i=2; i<=NF; i++) {
                if ($i == "Kbits/sec") { rates++; rate=$(i-1) }
                if ($i == "sec") { times++; parts=split($(i-1), span, "-") }
                if ($i == "ms") { stats++; jitter=$(i-1); counts=split($(i+1), packets, "/") }
            }
            if (rates != 1 || !decimal(rate) || rate+0 <= 0 || times != 1 || parts != 2 ||
                !decimal(span[1]) || span[1]+0 != 0 || !decimal(span[2]) || span[2]+0 < duration - 0.5)
                invalid=1
            if ($NF == "receiver") {
                received=rate
                elapsed=span[2]
            }
            if (proto == "TCP") {
                if (stats != 0) invalid=1
                next
            }
            if (stats != 1 || !decimal(jitter) || counts != 2 ||
                packets[1] !~ /^[0-9]+$/ || packets[2] !~ /^[0-9]+$/ ||
                packets[2]+0 <= packets[1]+0) invalid=1
            if ($NF == "sender") {
                if (packets[1]+0 != 0) invalid=1
                total=packets[2]+0
            } else {
                delay=jitter
                gaps=packets[1]+0
                last=packets[2]+0
            }
        }
        END {
            if (invalid || connections != 1 || rows["sender"] != 1 || rows["receiver"] != 1 ||
                reverse+0 != (dir == "download") || (proto == "UDP" && last > total)) {
                print "PERF_INVALID", proto, dir
                exit 1
            }
            # The receiver counts gaps only up to the highest sequence it saw.
            lost=gaps + (total - last)
            # Positive thresholds are strict. A zero setting requires zero loss.
            if (proto == "UDP" && lost > 0 && 100*lost >= limit*total) {
                printf "PERF_BELOW_TARGET UDP %s loss=%s/%s max_pct=%s\n", dir, lost, total, limit
                exit 1
            }
            if (100*received < minimum*target) {
                printf "PERF_BELOW_TARGET %s %s kbit_s=%s target_kbit_s=%s min_pct=%s\n", proto, dir, received, target, minimum
                exit 1
            }
            # Device counters include headers and other traffic. Require at
            # least the delivered payload, allowing for rounded TCP reports.
            split(before, start, " ")
            split(after, finish, " ")
            rx=finish[1]-start[1]
            tx=finish[2]-start[2]
            bytes=(dir == "upload" ? tx : rx)
            payload=(proto == "UDP" ? (total-lost)*1200 : received*elapsed*125*0.99)
            printf "PERF_BYTES %s %s rx=%.0f tx=%.0f\n", proto, dir, rx, tx
            if (rx < 0 || tx < 0 || bytes < payload) {
                print "PERF_BYTES_MISMATCH", proto, dir
                exit 1
            }
            printf "PERF_OK %s %s kbit_s=%s", proto, dir, received
            if (proto == "UDP") printf " jitter_ms=%s loss=%s/%s", delay, lost, total
            print ""
        }
    ' || exit 1
}

echo "PERF_LOAD tcp_kbit_s=$tcp_kbit udp_kbit_s=$udp_kbit min_pct=$min_pct"
echo "PERF_TIMING seconds=$seconds interval=$interval"
measure TCP upload "$tcp_kbit"
measure TCP download "$tcp_kbit" -R
measure UDP upload "$udp_kbit" -u -l 1200
measure UDP download "$udp_kbit" -u -l 1200 -R
echo PERF_COMPLETE
