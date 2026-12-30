#!/bin/sh
# Dedicated WPA2 station only. Exercise the real timeout and EXIT cleanup
# before a fresh association runs the paired load and manual reconnects.
set -eu
if [ "$#" != 2 ] || [ -z "$1" ] || [ "$1" = --current ] || [ ! -r "$2" ]; then
    echo 'usage: station_recovery.sh SSID PMK_FILE' >&2
    exit 2
fi
stress=$(dirname "$0")/station_stress.sh
[ -r "$stress" ] || exit 2
for tool in env mktemp timeout station_pairs wifi_switch sleep; do
    command -v "$tool" >/dev/null || exit 2
done
umask 077
work=$(mktemp -d "${TMPDIR:-/tmp}/station-recovery.XXXXXX")
cleanup() {
    rm -f "$work/station_pairs" "$work/pid" && rmdir "$work" || exit 125
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

# Only the first child sees the substitute. Do not change the installed tool.
cat >"$work/station_pairs" <<'EOF'
#!/bin/sh
set -eu
echo "$$" >"${0%/*}/pid"
echo STALL_ENTER
exec sleep 90
EOF
chmod 700 "$work/station_pairs"
echo STALL_READY
read -r start rest </proc/uptime
rc=0
env -i PATH="$work:$PATH" WIFI_PAIR_ECHO=1 WIFI_EXPECT_MHZ="${WIFI_EXPECT_MHZ-}" \
    WIFI_EXPECT_POWER="${WIFI_EXPECT_POWER-}" sh "$stress" "$1" "$2" 0 0 || rc=$?
read -r end rest </proc/uptime
elapsed=$((${end%%.*} - ${start%%.*}))
echo "STALL_DURATION $elapsed EXIT $rc"
case "$rc" in 124|143) ;; 125) exit 125;; *) exit 1;; esac
[ "$elapsed" -ge 44 ] && [ "$elapsed" -lt 90 ] || exit 1
read -r pid <"$work/pid"
case "$pid" in ''|0*|*[!0-9]*) exit 1;; esac
if kill -0 "$pid" 2>/dev/null; then echo STALL_NOT_REAPED; exit 1; fi
[ "$(wifi_switch status)" = 'wlan0 disconnected' ] || exit 1
trap - EXIT
cleanup
echo STALL_CLEAN

env -i PATH="$PATH" WIFI_PAIR_ECHO=1 WIFI_PAIR_TRACE=wlan0 WIFI_PAIR_ROUNDS=5 \
    WIFI_EXPECT_MHZ="${WIFI_EXPECT_MHZ-}" WIFI_EXPECT_POWER="${WIFI_EXPECT_POWER-}" \
    sh "$stress" "$1" "$2" 100 6
echo SE_RECOVERY_OK
