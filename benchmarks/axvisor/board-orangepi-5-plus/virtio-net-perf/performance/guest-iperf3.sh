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
    raw_log="/tmp/axvisor-iperf3-${direction}.json"
    err_log="/tmp/axvisor-iperf3-${direction}.err"
    printf 'AXVISOR_IPERF3_BEGIN pair=%s direction=%s duration_seconds=%s streams=%s\n' \
        "$pair" "$direction" "$duration" "$streams"

    # Disable periodic interval records with -i 0 while keeping the final raw
    # JSON, including end.sum_received, on the console for later review.
    iperf3 -c "$server_ip" -t "$duration" -P "$streams" -i 0 -J "$@" >"$raw_log" 2>"$err_log"
    status=$?
    cat "$raw_log"
    cat "$err_log" >&2

    parsed=""
    if [ "$status" -eq 0 ]; then
        parsed=$(
            awk '
                # Walk the JSON structure: require the top-level .start.version
                # to identify iperf 3.19.1, and read receiver data only from
                # the top-level end.sum_received object.
                function set_scalar(value) {
                    if (container[depth] == "o") {
                        if (path[depth] == ".start" && key[depth] == "version") {
                            iperf_version = value
                        } else if (path[depth] == ".end.sum_received") {
                            if (key[depth] == "bytes") {
                                receiver_bytes = value
                            } else if (key[depth] == "seconds") {
                                elapsed_seconds = value
                            }
                        }
                    }
                    key[depth] = ""
                }

                function open_container(kind,    new_path) {
                    if (depth == 0) {
                        new_path = ""
                    } else if (container[depth] == "o") {
                        new_path = path[depth] "." key[depth]
                        key[depth] = ""
                    } else {
                        new_path = path[depth] "[]"
                    }
                    depth++
                    container[depth] = kind
                    path[depth] = new_path
                    key[depth] = ""
                }

                function close_container() {
                    if (depth > 0) {
                        container[depth] = ""
                        path[depth] = ""
                        key[depth] = ""
                        depth--
                    }
                }

                function format_fixed(text, min_digits,    mantissa, exponent, pos, zeros, i) {
                    mantissa = text
                    sub(/[eE].*$/, "", mantissa)
                    gsub(/[.]/, "", mantissa)
                    while (length(mantissa) > min_digits && substr(mantissa, length(mantissa), 1) == "0") {
                        mantissa = substr(mantissa, 1, length(mantissa) - 1)
                    }
                    exponent = text
                    sub(/^.*[eE]/, "", exponent)
                    pos = exponent + 1
                    if (pos <= 0) {
                        zeros = ""
                        for (i = 0; i < -pos; i++) {
                            zeros = zeros "0"
                        }
                        return "0." zeros mantissa
                    }
                    if (pos >= length(mantissa)) {
                        zeros = ""
                        for (i = length(mantissa); i < pos; i++) {
                            zeros = zeros "0"
                        }
                        return mantissa zeros
                    }
                    return substr(mantissa, 1, pos) "." substr(mantissa, pos + 1)
                }

                function format_gbps(gbps) {
                    return format_fixed(sprintf("%.8e", gbps), 6)
                }

                function normalize_decimal(value,    normalized) {
                    normalized = ""
                    if (value ~ /^[0-9]+$/) {
                        return value ".0"
                    }
                    if (value ~ /^[0-9]+[.][0-9]+$/) {
                        return value
                    }
                    normalized = format_fixed(sprintf("%.11e", value + 0), 1)
                    if (normalized !~ /[.]/) {
                        return normalized ".0"
                    }
                    return normalized
                }

                {
                    line = $0
                    for (column = 1; column <= length(line); column++) {
                        c = substr(line, column, 1)

                        if (in_string) {
                            if (escaped) {
                                string_value = string_value c
                                escaped = 0
                            } else if (c == "\\") {
                                escaped = 1
                            } else if (c == "\"") {
                                in_string = 0
                                string_token = string_value
                                string_ready = 1
                            } else {
                                string_value = string_value c
                            }
                            continue
                        }

                        if (string_ready) {
                            if (c == " " || c == "\t" || c == "\r") {
                                continue
                            }
                            if (c == ":") {
                                if (depth > 0 && container[depth] == "o") {
                                    key[depth] = string_token
                                }
                                string_ready = 0
                                continue
                            }
                            set_scalar(string_token)
                            string_ready = 0
                        }

                        if (in_primitive) {
                            if (c == " " || c == "\t" || c == "\r" || c == "," || c == "}" || c == "]") {
                                set_scalar(primitive)
                                in_primitive = 0
                                primitive = ""
                            } else {
                                primitive = primitive c
                                continue
                            }
                        }

                        if (c == " " || c == "\t" || c == "\r") {
                            continue
                        } else if (c == "\"") {
                            in_string = 1
                            escaped = 0
                            string_value = ""
                        } else if (c == "{") {
                            open_container("o")
                        } else if (c == "[") {
                            open_container("a")
                        } else if (c == "}") {
                            close_container()
                        } else if (c == "]") {
                            close_container()
                        } else if (c == ",") {
                            if (depth > 0) {
                                key[depth] = ""
                            }
                        } else if (c == ":") {
                            # Object keys consume their colon when the string completes.
                        } else {
                            primitive = c
                            in_primitive = 1
                        }
                    }
                }

                END {
                    if (iperf_version == "iperf 3.19.1" &&
                        receiver_bytes ~ /^[0-9]*[1-9][0-9]*$/ &&
                        elapsed_seconds ~ /^[0-9]+([.][0-9]+)?([eE][+-]?[0-9]+)?$/ &&
                        elapsed_seconds + 0 > 0) {
                        seconds = normalize_decimal(elapsed_seconds)
                        gbps = receiver_bytes * 8.0 / elapsed_seconds / 1000000000.0
                        if (gbps > 0) {
                            printf "%s %s %s\n", format_gbps(gbps), receiver_bytes, seconds
                            exit 0
                        }
                    }
                    exit 1
                }
            ' "$raw_log"
        )
    fi

    throughput_gbps=""
    receiver_bytes=""
    elapsed_seconds=""
    if [ -n "$parsed" ]; then
        set -- $parsed
        throughput_gbps=${1:-}
        receiver_bytes=${2:-}
        elapsed_seconds=${3:-}
    fi

    if [ "$status" -eq 0 ] &&
        [ -n "$throughput_gbps" ] &&
        [ -n "$receiver_bytes" ] &&
        [ -n "$elapsed_seconds" ]; then
        printf 'AXVISOR_IPERF3_RESULT=PASS pair=%s direction=%s status=0 duration_seconds=%s streams=%s throughput_gbps=%s sender=%s receiver=%s implementation=esnet-3.19.1 receiver_bytes=%s elapsed_seconds=%s\n' \
            "$pair" "$direction" "$duration" "$streams" "$throughput_gbps" \
            "$sender" "$receiver" "$receiver_bytes" "$elapsed_seconds"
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
