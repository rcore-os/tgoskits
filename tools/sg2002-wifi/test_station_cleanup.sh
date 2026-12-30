#!/bin/sh
# Host-only lifecycle checks. Each child owns a simulated station in shell variables.
set -eu

if [ "${1-}" = --case ]; then
    scenario=$2
    live=0
    residual=0
    signaled=0
    subnet=2
    joins=0
    waited=0
    case "$scenario" in
        trace_without_load) WIFI_PAIR_TRACE=wlan0;;
        trace_other_interface) WIFI_PAIR_ECHO=1; WIFI_PAIR_TRACE=eth0;;
        pairs) WIFI_PAIR_ECHO=1; WIFI_PAIR_TRACE=wlan0;;
        pairs_repeat) WIFI_PAIR_ECHO=1; WIFI_PAIR_ROUNDS=3; pair_calls=0;;
        pairs_invalid) WIFI_PAIR_ECHO=1; WIFI_PAIR_ROUNDS=121;;
        pairs*) WIFI_PAIR_ECHO=1;;
        parallel*) WIFI_PARALLEL_PING=1;;
        load_override) WIFI_MIN_REPLIES=1485;;
        power*) WIFI_EXPECT_POWER=on;;
        roles*) WIFI_MONITOR_CHECK=stress;;
        incomplete_monitor|duplicate_monitor) WIFI_MONITOR_CHECK=stress;;
        frequency*|recovery_band) WIFI_EXPECT_MHZ=5180;;
        quiet_unavailable)
            WIFI_IDLE_REQUIRE_QUIET=1
            cat() { [ "$1" != /proc/net/dev ] && command cat "$@"; };;
        idle*) WIFI_IDLE_ROUNDS=2; WIFI_IDLE_SECONDS=3; WIFI_IDLE_MAX_P95_MS=20;;
    esac
    if [ "$scenario" = idle_invalid ]; then WIFI_IDLE_SECONDS=0; fi
    # Run the actual idle script in isolation with the simulated station.
    sh() (
        [ "$1" = "$(dirname "$0")/station_idle.sh" ] || exit 2
        script=$1
        shift
        . "$script"
    )
    timeout() {
        if [ "$1" = 45 ] && [ "$2" = station_pairs ]; then
            case "$scenario" in
                pairs_timeout|pairs_timeout_leak) return 124;;
                pairs_term) return 143;;
            esac
        else
            [ "$1" = 6 ] || return 1
        fi
        shift
        "$@"
    }
    case "$scenario" in
        occupied|current_*) live=1;;
    esac
    monitor_check() {
        [ "$*" = --idle ] || [ "$*" = "test --stress" ]
    }
    wifi_switch() {
        case "$1" in
            protocol)
                case "$2:$scenario" in
                    mon0:roles_protocol) return 1;;
                    wlan0:*|mon0:*) echo 'IEEE 802.11';;
                    *) return 1;;
                esac;;
            power)
                case "$scenario:$joins:$live" in
                    power_rejoin:2:1) echo off;;
                    power_unsupported:0:0) return 1;;
                    *) echo on;;
                esac;;
            mode)
                case "$2:$scenario:$joins:$live" in
                    wlan0:roles_busy:0:0) echo Master;;
                    mon0:roles_rejoin:2:1) echo Managed;;
                    mon0:roles_missing:1:0) return 1;;
                    wlan0:*) echo Managed;;
                    mon0:*) echo Monitor;;
                    *) return 1;;
                esac;;
            status)
                if [ "$live" = 0 ]; then echo 'wlan0 disconnected'; return; fi
                radio='freq=5180 MHz channel=36'
                # Rejoins and automatic recovery may select another AP.
                ap="02:00:00:00:0$subnet:0$joins"
                case "$scenario:$joins:$subnet" in
                    stale_lease:*) if [ -d "$marker" ]; then echo 'wlan0 disconnected'; return; fi;;
                    roam_load:*|current_roam:*) if [ -d "$marker" ]; then ap=02:00:00:00:00:09; fi;;
                    frequency_switch:2:*|recovery_band:*:3) radio='freq=2462 MHz channel=11';;
                    frequency_missing:*) radio=;;
                    frequency_load:*|band_load:*) if [ -d "$marker" ]; then radio='freq=2462 MHz channel=11'; fi;;
                    channel_load:*) radio=channel=36; if [ -d "$marker" ]; then radio=channel=40; fi;;
                    auto_rejoin:2:*) radio='freq=2462 MHz channel=11';;
                    legacy_radio:*) radio=;;
                esac
                echo "wlan0 connected bssid=$ap $radio";;
            sta)
                echo CALL_sta
                joins=$((joins + 1))
                live=1
                [ "$scenario" != join_failure ];;
            off)
                echo CALL_off
                live=0
                case "$scenario" in
                    leak*|pairs_timeout_leak) residual=1;;
                    off_error) return 1;;
                esac;;
            *) return 1;;
        esac
    }
    ip() {
        case "$*" in
            *addr*)
                if [ "$live" = 1 ]; then
                    host=1
                    case "$scenario:$subnet" in
                        recovery_network:3) host=0;;
                        recovery_broadcast:3) host=255;;
                    esac
                    if [ "$scenario" = lease_change ] && [ -d "$marker" ]; then host=9; fi
                    if [ "$scenario:$subnet" = recovery_offlink:3 ]; then
                        echo "1: wlan0 inet 192.0.3.20/28"
                    else
                        echo "1: wlan0 inet 192.0.$subnet.$host/24"
                    fi
                fi;;
            *route*)
                if [ "$live$residual" != 00 ]; then
                    echo "default via 192.0.$subnet.2 dev wlan0"
                    case "$scenario:$subnet" in
                        recovery_duplicate:3) echo 'default via 192.0.3.3 dev wlan0';;
                        recovery_error:3) return 1;;
                    esac
                fi;;
            *) return 1;;
        esac
    }
    grep() {
        case "$*" in
            */proc/meminfo)
                [ "$scenario" != initial_failure ] || return 1
                if [ "$scenario:$joins:$live" != missing_memory:1:0 ]; then
                    echo 'MemFree: 1200 kB'
                fi
                echo 'MemAvailable: 1500 kB';;
            */proc/*|*/sys/*) [ "$scenario" != initial_failure ];;
            *) command grep "$@";;
        esac
    }
    station_pairs() {
        [ "$*" = "192.0.2.2" ] || return 2
        echo PAIR_TOOL_CALLED
        if [ "$scenario" = pairs_repeat ]; then
            pair_calls=$((pair_calls + 1))
            echo CALL_pair
            [ "$pair_calls" != 2 ]
        else
            [ "$scenario" = pairs ]
        fi
    }
    ping() {
        if [ "$*" = "-q -i 0.05 -c 250 -s 700 192.0.2.2" ]; then
            if mkdir "$marker" 2>/dev/null; then
                case "$scenario" in
                    parallel_loss) echo '250 packets transmitted, 247 received, 1% packet loss'; return;;
                    parallel_duplicate) echo '250 packets transmitted, 249 received, +1 duplicates, 0% packet loss'; return;;
                esac
            fi
            echo '250 packets transmitted, 248 packets received, 0% packet loss'
            return
        fi
        if [ "$*" = "-q -i 0.2 -s 1400 -c 125 192.0.2.2" ]; then
            if [ "$scenario" = incomplete_monitor ]; then
                echo '124 packets transmitted, 124 packets received, +1 duplicates, 0% packet loss'
                return
            elif [ "$scenario" = duplicate_monitor ]; then
                echo "125 packets transmitted, 124 packets received, +1 duplicates, 0% packet loss"
                return
            fi
            echo '125 packets transmitted, 125 received, 0% packet loss'
            return
        fi
        if [ "$*" = "-n -c 1 192.0.2.2" ]; then
            if [ "$scenario" = idle ] && [ ! -d "$marker" ]; then return 1; fi
            ms=10
            if [ "$scenario" = idle_slow ]; then ms=21; fi
            echo "64 bytes from 192.0.2.2: seq=0 ttl=64 time=$ms ms"
            echo '1 packets transmitted, 1 packets received, 0% packet loss'
            echo "round-trip min/avg/max = $ms/$ms/$ms ms"
            return
        fi
        if [ "$*" = "-q -i 0.2 -s 1400 -c 1501 192.0.2.2" ]; then
            case "$scenario" in
                load_boundary) echo '1501 packets transmitted, 1486 received, 1% packet loss'; return;;
                load_truncated) echo '1501 packets transmitted, 1501 packets received,'; return;;
                load_loss|load_override)
                    if mkdir "$marker" 2>/dev/null; then
                        echo '1501 packets transmitted, 1485 received, 1% packet loss'
                    else
                        echo '1501 packets transmitted, 1501 received, 0% packet loss'
                    fi
                    return;;
            esac
            mkdir "$marker" || return 1
            if [ "$scenario" = incomplete_load ]; then
                echo '1500 packets transmitted, 1500 received, +1 duplicates, 0% packet loss'
                return
            fi
            echo '1501 packets transmitted, 1501 packets received, 0% packet loss'
            return
        fi
        [ "$*" = "-q -c 3 192.0.$subnet.2" ] || return 1
        case "$scenario" in
            interrupt|current_interrupt) kill -TERM "$$";;
            gateway_failure|leak_on_failure|current_failure) return 1;;
        esac
        if [ "$scenario:$subnet" = recovery_partial:3 ]; then
            echo '13 packets transmitted, 3 received, 77% packet loss'
            return
        fi
        echo '3 packets transmitted, 3 received, 0% packet loss'
    }
    sleep() {
        case "$scenario:$1" in
            recovery*:0.25) live=0;;
            recovery:1)
                # Last attempt after six backoffs and five full timeouts.
                waited=$((waited + 1))
                if [ "$waited" -ge 114 ]; then live=1; subnet=3; fi;;
            recovery_timeout:1)
                waited=$((waited + 1))
                [ "$waited" -le 150 ] || exit 2;;
            recovery*:1) live=1; subnet=3;;
        esac
        if [ "$scenario" = during_wait ] && [ "$signaled" = 0 ]; then
            signaled=1
            kill -TERM "$$"
        fi
    }
    case "$scenario" in
        current_recovery) WIFI_WAIT_RECOVERY=1; set -- --current 0;;
        current_extra) set -- --current 0 1;;
        current_*|no_current) marker=$3; set -- --current 1;;
        recovery*) WIFI_WAIT_RECOVERY=1; set -- test /dev/null 0 0;;
        pairs_guest_timeout)
            # QEMU supplies a sleeping executable and real BusyBox timeout.
            unset -f timeout station_pairs sleep
            set -- test /dev/null 0 0;;
        parallel*) marker=$3; set -- test /dev/null 1 0;;
        load_boundary|load_truncated) set -- test /dev/null 0 1;;
        load_loss|load_override) marker=$3; set -- test /dev/null 1 2;;
        idle) marker=$3; set -- test /dev/null 1 1;;
        incomplete_load|lease_change|frequency_load|band_load|channel_load|stale_lease|roam_load) marker=$3; set -- test /dev/null 0 1;;
        *) set -- test /dev/null 1 0;;
    esac
    . "$(dirname "$0")/station_stress.sh"
    exit
fi

# Start a fresh shell so TERM targets only the case and errexit stays enabled.
work=$(mktemp -d)
cleanup_fixture() {
    if [ -d "$work/changed" ]; then rmdir "$work/changed" || exit 125; fi
    rmdir "$work" || exit 125
}
trap cleanup_fixture EXIT
trap 'exit 1' HUP INT TERM
check() {
    rc=0
    output=$(env -i PATH="$PATH" TMPDIR="$work" sh "$0" --case "$1" "$work/changed" 2>&1) || rc=$?
    if [ -d "$work/changed" ]; then rmdir "$work/changed" || exit 125; fi
    calls=$(printf '%s\n' "$output" | awk -F_ '/^CALL_/ { printf "%s", $2 }')
    if [ "$rc" != "$2" ] || [ "$calls" != "$3" ] || ! printf '%s\n' "$output" | grep -qx "$4"; then
        printf 'FAIL %s rc=%s calls=%s\n%s\n' "$1" "$rc" "$calls" "$output" >&2
        exit 1
    fi
    echo "PASS $1"
}

check occupied 1 '' WLAN0_NOT_IDLE
check current_load 0 '' 'LOAD_SUMMARY received=1501 sent=1501'
check current_failure 1 '' 'GATEWAY_FAILED 0'
check current_interrupt 1 '' 'SAMPLE initial'
check current_roam 1 '' WLAN_BSSID_CHANGED
check no_current 1 '' WLAN_ASSOCIATION_UNCONFIRMED
check current_recovery 2 '' CURRENT_CONFIG_INVALID
check current_extra 2 '' CURRENT_CONFIG_INVALID
check initial_failure 1 '' 'SAMPLE initial'
check missing_memory 1 staoff 'MEMORY_SAMPLE_FAILED idle'
check join_failure 1 staoff DISCONNECT_VERIFIED
check gateway_failure 1 staoff DISCONNECT_VERIFIED
check interrupt 1 staoff DISCONNECT_VERIFIED
check during_wait 1 staoff DISCONNECT_VERIFIED
check leak_on_failure 125 staoff CLEANUP_FAILED
check leak 125 staoff CLEANUP_FAILED
check off_error 125 staoff CLEANUP_FAILED
check success 0 staoffstaoff REJOIN_OK
check power_unsupported 1 '' 'WLAN_POWER_MISMATCH expected=on'
check power_rejoin 1 staoffstaoff 'WLAN_POWER_MISMATCH expected=on'
check incomplete_monitor 1 staoffstaoff 'MONITOR_PING received=124 sent=124 minimum=124'
check duplicate_monitor 1 staoffstaoff MONITOR_PING_FAILED
check incomplete_load 1 staoff 'LOAD_SUMMARY received=1500 sent=1500'
check load_boundary 0 staoff 'LOAD_SUMMARY received=1486 sent=1501'
check load_truncated 1 staoff 'LOAD_SUMMARY received=unknown sent=unknown'
check load_loss 1 staoffstaoff 'LARGE_PING_FAILED block=1 received=1485 sent=1501 minimum=1486'
check load_override 0 staoffstaoff 'LOAD_SUMMARY received=2986 sent=3002'
check roles_busy 1 '' 'WLAN_MODE_MISMATCH wlan0 expected=Managed'
check roles_protocol 1 '' 'WLAN_PROTOCOL_MISMATCH mon0'
check roles_rejoin 1 staoffstaoff 'WLAN_MODE_MISMATCH mon0 expected=Monitor'
check roles_missing 125 staoff CLEANUP_FAILED
check roles 0 staoffstaoff REJOIN_OK
check idle_invalid 2 '' IDLE_CONFIG_INVALID
check quiet_unavailable 1 staoff IDLE_COUNTERS_UNAVAILABLE
check idle_slow 1 staoff 'IDLE_ABOVE_TARGET p95_ms=21 max_ms=20'
check idle 0 staoffstaoff 'IDLE_START rounds=2 idle_s=3 baseline_ms=10'
check recovery 0 staoff AUTO_RECOVERY_OK
check recovery_timeout 1 staoff AUTO_RECOVERY_TIMEOUT
check recovery_duplicate 1 staoff WLAN_PATH_INVALID
check recovery_offlink 1 staoff WLAN_PATH_INVALID
check recovery_network 1 staoff WLAN_PATH_INVALID
check recovery_broadcast 1 staoff WLAN_PATH_INVALID
check recovery_error 1 staoff WLAN_PATH_INVALID
check recovery_partial 1 staoff 'GATEWAY_FAILED recovery'
check lease_change 1 staoff WLAN_PATH_CHANGED
check stale_lease 1 staoff WLAN_ASSOCIATION_UNCONFIRMED
check roam_load 1 staoff WLAN_BSSID_CHANGED
check band_load 1 staoff WLAN_CHANNEL_CHANGED
check channel_load 1 staoff WLAN_CHANNEL_CHANGED
check auto_rejoin 0 staoffstaoff REJOIN_OK
check legacy_radio 0 staoffstaoff REJOIN_OK
check frequency_switch 1 staoffstaoff 'WLAN_FREQUENCY_MISMATCH expected_mhz=5180'
check recovery_band 1 staoff 'WLAN_FREQUENCY_MISMATCH expected_mhz=5180'
check frequency_missing 1 staoff 'WLAN_FREQUENCY_MISMATCH expected_mhz=5180'
check frequency_load 1 staoff 'WLAN_FREQUENCY_MISMATCH expected_mhz=5180'
check frequency 0 staoffstaoff REJOIN_OK

check parallel 0 staoffstaoff 'PARALLEL_PING stream=2 received=248 sent=250 minimum=248'
check parallel_loss 1 staoffstaoff PARALLEL_PING_FAILED
check parallel_duplicate 1 staoffstaoff PARALLEL_PING_FAILED
check pairs 0 staoffstaoff PAIR_TOOL_CALLED
check pairs_failed 1 staoffstaoff PAIR_ECHO_FAILED
check pairs_timeout 124 staoff 'PAIR_ABORT round=1 status=124'
check pairs_term 143 staoff 'PAIR_ABORT round=1 status=143'
check pairs_timeout_leak 125 staoff CLEANUP_FAILED
check pairs_repeat 1 stapairpairpairoffstaoff 'PAIR_SUMMARY rounds=3 failed=1'
check pairs_invalid 2 '' PAIR_CONFIG_INVALID
check trace_without_load 2 '' PAIR_CONFIG_INVALID
check trace_other_interface 2 '' PAIR_CONFIG_INVALID
