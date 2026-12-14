#!/bin/sh

set -u

server_ip=${AXVISOR_IPERF3_SERVER_IP:-10.0.2.15}
duration=${AXVISOR_IPERF3_DURATION_SECONDS:-60}
streams=${AXVISOR_IPERF3_STREAMS:-1}
pair=${AXVISOR_IPERF3_PAIR:-${1:-linux-linux}}

if [ "$#" -gt 1 ]; then
    printf 'AXVISOR_IPERF3_RESULT=FAIL direction=invalid status=2 reason=unexpected_argument\n'
    exit 2
fi

case "$pair" in
    linux-linux)
        forward_sender=linux-client
        forward_receiver=linux-server
        reverse_sender=linux-server
        reverse_receiver=linux-client
        ;;
    starryos-starryos)
        forward_sender=starryos-client
        forward_receiver=starryos-server
        reverse_sender=starryos-server
        reverse_receiver=starryos-client
        ;;
    linux-starryos)
        forward_sender=linux-client
        forward_receiver=starryos-server
        reverse_sender=starryos-server
        reverse_receiver=linux-client
        ;;
    *)
        printf 'AXVISOR_IPERF3_RESULT=FAIL direction=invalid status=2 reason=invalid_pair\n'
        exit 2
        ;;
esac

run_direction() {
    direction=$1
    sender=$2
    receiver=$3
    shift 3

    mkdir -p /tmp
    log="/tmp/axvisor-iperf3-${direction}.log"
    printf 'AXVISOR_IPERF3_BEGIN pair=%s direction=%s duration_seconds=%s streams=%s\n' \
        "$pair" "$direction" "$duration" "$streams"

    iperf3 -c "$server_ip" -t "$duration" -P "$streams" --format m \
        --get-server-output "$@" >"$log" 2>&1
    status=$?
    display_log="${log}.gbps"

    throughput_gbps=$(
        awk -v display_log="$display_log" '
            function format_gbps(gbps, text) {
                text = sprintf("%.9f", gbps)
                sub(/0+$/, "", text)
                sub(/[.]$/, "", text)
                return text
            }

            BEGIN {
                server_output = 0
                found = 0
                throughput = 0
            }

            /^Server output:/ {
                server_output = 1
            }

            !server_output && /receiver/ {
                for (i = 1; i <= NF; i++) {
                    if (i == 1 || $(i - 1) !~ /^[0-9]+([.][0-9]+)?$/) {
                        continue
                    }
                    candidate = $(i - 1)
                    if (candidate + 0 <= 0) {
                        continue
                    }
                    if ($i == "Mbits/sec") {
                        throughput = candidate / 1000
                        found = 1
                    } else if ($i == "Gbits/sec") {
                        throughput = candidate
                        found = 1
                    }
                }
            }

            {
                for (i = 2; i <= NF; i++) {
                    if ($(i - 1) !~ /^[0-9]+([.][0-9]+)?$/) {
                        continue
                    }
                    if ($i == "Mbits/sec") {
                        $(i - 1) = format_gbps($(i - 1) / 1000)
                        $i = "Gbps"
                    } else if ($i == "Gbits/sec") {
                        $(i - 1) = format_gbps($(i - 1))
                        $i = "Gbps"
                    }
                }
                print > display_log
            }

            END {
                if (found && throughput > 0) {
                    print format_gbps(throughput)
                }
            }
        ' "$log"
    )
    cat "$display_log"

    if [ "$status" -eq 0 ] && [ -n "$throughput_gbps" ]; then
        printf 'AXVISOR_IPERF3_RESULT=PASS pair=%s direction=%s status=0 duration_seconds=%s streams=%s throughput_gbps=%s sender=%s receiver=%s\n' \
            "$pair" "$direction" "$duration" "$streams" "$throughput_gbps" "$sender" "$receiver"
        return 0
    fi

    printf 'AXVISOR_IPERF3_RESULT=FAIL pair=%s direction=%s status=%s duration_seconds=%s streams=%s sender=%s receiver=%s\n' \
        "$pair" "$direction" "$status" "$duration" "$streams" "$sender" "$receiver"
    return 1
}

run_direction forward "$forward_sender" "$forward_receiver"
forward_status=$?
run_direction reverse "$reverse_sender" "$reverse_receiver" -R
reverse_status=$?
if [ "$forward_status" -eq 0 ] && [ "$reverse_status" -eq 0 ]; then
    printf 'AXVISOR_IPERF3_SUMMARY=PASS pair=%s mode=both duration_seconds=%s streams=%s forward_status=0 reverse_status=0\n' \
        "$pair" "$duration" "$streams"
    exit 0
fi
printf 'AXVISOR_IPERF3_SUMMARY=FAIL pair=%s mode=both duration_seconds=%s streams=%s forward_status=%s reverse_status=%s\n' \
    "$pair" "$duration" "$streams" "$forward_status" "$reverse_status"
exit 1
