#!/bin/sh
# Opt-in transport check. This does not exercise a radio or measure Wi-Fi speed.
set -eu
export LC_ALL=C
if [ "$#" != 3 ] && [ "$#" != 4 ]; then
    echo "usage: $0 BUSYBOX_EXT4 AARCH64_IPERF3 HOST_IPERF3 [AARCH64_STATION_PAIRS]" >&2
    exit 2
fi
image=$(realpath "$1")
client=$(realpath "$2")
server=$(realpath "$3")
[ -r "$image" ] && [ -r "$client" ] && [ -x "$server" ] || exit 2
pairs=
guest_timeout=160
if [ "$#" = 4 ]; then
    guest_timeout=220
    pairs=$(realpath "$4")
    [ -f "$pairs" ] && [ -r "$pairs" ] || exit 2
fi
cd "$(dirname "$0")/../.."
cfg=tests/system/starry/qemu/standard/build-aarch64-unknown-none-softfloat.toml
# Finish the cold build before starting the bounded local listener.
cargo xtask starry build -c "$cfg"
work=$(mktemp -d /tmp/starry-transport.XXXXXXXX)
listener=
cleanup() {
    trap - EXIT
    if [ -n "$listener" ]; then
        kill "$listener" 2>/dev/null || :
        wait "$listener" || :
    fi
    rm -f "$work"/root.img "$work"/iperf3 "$work"/perf.sh "$work"/launch.sh \
        "$work"/qemu.toml "$work"/server.log "$work"/guest.log
    rm -f "$work"/real_pairs "$work"/station_pairs "$work"/station_stress.sh "$work"/test_station_cleanup.sh "$work"/idle.sh
    rmdir "$work"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
cp --reflink=auto -- "$image" "$work/root.img"
install -m 755 "$client" "$work/iperf3"
# Preserve the single-interface check on QEMU's virtual Ethernet adapter.
sed 's/wlan0/eth0/g' tools/sg2002-wifi/station_perf.sh >"$work/perf.sh"
cat >"$work/launch.sh" <<'GUEST'
#!/bin/sh
export PATH=/bin:/sbin:/usr/bin:/usr/sbin
/bin/busybox --install -s
sleep 2
ip -4 -o addr show
ip route
iperf3 --version
WIFI_MIN_RATE_PCT=80 WIFI_MAX_UDP_LOSS_PCT=1 sh /perf.sh 10.0.2.2 45183
echo PERF_GUEST_EXIT=$?
GUEST
items="iperf3 perf.sh launch.sh"
if [ -n "$pairs" ]; then
    install -m 755 "$pairs" "$work/real_pairs"
    sed 's/wlan0/eth0/g' tools/sg2002-wifi/station_idle.sh >"$work/idle.sh"
    cp tools/sg2002-wifi/station_stress.sh tools/sg2002-wifi/test_station_cleanup.sh "$work/"
    cat >"$work/station_pairs" <<'STALL'
#!/bin/sh
echo STALL_ENTER
echo $$ >/tmp/stall.pid
exec sleep 90
STALL
    chmod 755 "$work/station_pairs"
    items="$items real_pairs station_pairs station_stress.sh test_station_cleanup.sh idle.sh"
    cat >>"$work/launch.sh" <<'GUEST'
start=$(date +%s)
sh /test_station_cleanup.sh --case pairs_guest_timeout
rc=$?
echo STALL_DURATION "$(($(date +%s) - start))" EXIT "$rc"
if [ -s /tmp/stall.pid ] && ! kill -0 "$(cat /tmp/stall.pid)" 2>/dev/null; then
    echo STALL_REAPED
fi
WIFI_PAIR_TRACE=eth0 timeout 45 /real_pairs 10.0.2.2
echo REAL_PAIRS_EXIT=$?
WIFI_IDLE_REQUIRE_QUIET=1 sh /idle.sh 2 1
echo IDLE_EXIT=$?
GUEST
fi
cat >>"$work/launch.sh" <<'GUEST'
sync
/bin/busybox poweroff -f
echo PERF_SHUTDOWN_FAILED
GUEST
for item in $items; do
    dest=/$item
    case "$item" in iperf3|station_pairs) dest=/bin/$item;; esac
    debugfs -w -R "write $work/$item $dest" "$work/root.img"
    debugfs -R "cat $dest" "$work/root.img" | cmp - "$work/$item"
done
cat >"$work/qemu.toml" <<EOF
args = [
  "-nographic", "-machine", "virt,gic-version=3,its=on",
  "-m", "512M", "-cpu", "cortex-a53", "-smp", "4",
  "-device", "nvme,serial=deadbeef,drive=nvm,max_ioqpairs=64,msix_qsize=65",
  "-drive", "id=nvm,if=none,format=raw,file=$work/root.img",
  "-device", "virtio-net-pci,netdev=net0", "-netdev", "user,id=net0",
  "-append", "init=/bin/sh -- /launch.sh",
]
uefi = false
to_bin = true
fail_regex = ["(?i)panicked", "PERF_GUEST_EXIT=[1-9]", "PERF_SHUTDOWN_FAILED"]
EOF

timeout 180 "$server" -s -B 127.0.0.1 -p 45183 --server-max-duration 10 \
    --server-bitrate-limit 12M >"$work/server.log" 2>&1 &
listener=$!
sleep 1
if ! kill -0 "$listener" 2>/dev/null; then
    cat "$work/server.log" >&2
    exit 1
fi
if ! timeout "$guest_timeout" cargo xtask starry qemu -c "$cfg" --qemu-config "$work/qemu.toml" \
    --rootfs "$work/root.img" --rootfs-write-policy discard >"$work/guest.log" 2>&1; then
    cat "$work/guest.log" "$work/server.log" >&2
    exit 1
fi
tr -d '\r' <"$work/guest.log" | awk -v pairs="${pairs:+1}" '
    /^PERF_/ { print }
    /^PERF_OK / { ok[$2, $3]++ }
    /^PERF_COMPLETE$/ { complete++ }
    /^PERF_GUEST_EXIT=0$/ { exited++ }
    /^(STALL_|PAIR_|CALL_|DISCONNECT_VERIFIED|REAL_PAIRS_EXIT|IDLE_)/ { print }
    /^STALL_ENTER$/ { entered++ }
    /^PAIR_ABORT round=1 status=(124|143)$/ && entered == 1 {
        aborted++
        expected_exit=substr($3, 8)
    }
    /^CALL_off$/ && aborted == 1 { off++ }
    /^DISCONNECT_VERIFIED$/ && off == 1 { disconnected++ }
    /^STALL_DURATION [0-9]+ EXIT (124|143)$/ && $4 == expected_exit &&
        $2 >= 44 && $2 < 90 && disconnected == 1 { elapsed++ }
    /^STALL_REAPED$/ && elapsed == 1 { reaped++ }
    /^PAIR_PROGRESS sent=[0-9]+ unique=[0-9]+$/ && reaped == 1 {
        samples++
        if ($2 != "sent=" (samples * 100)) exit 1
    }
    /^PAIR_QUEUE sent=[0-9]+ [0-9]+ [0-9]+ eth0 / { queues[$2]++ }
    /^PAIR_LOSS both=0 one=0 missing=0+$/ && samples == 5 && length($4) == 133 { intact++ }
    /^PAIR_ECHO sent=500 unique=500 duplicate=0 invalid=0$/ && reaped == 1 { delivered++ }
    /^REAL_PAIRS_EXIT=0$/ && delivered == 1 { finished++ }
    /^IDLE_QUIET verified=2$/ && finished == 1 { quiet++ }
    /^IDLE_EXIT=0$/ && quiet == 1 { idle++ }
    END {
        if (pairs) {
            if (samples != 5 || intact != 1 || quiet != 1 || idle != 1) exit 1
            for (i=100; i<=500; i+=100) if (!queues["sent=" i]) exit 1
        }
        if (pairs && (entered != 1 || aborted != 1 || off != 1 || disconnected != 1 ||
            elapsed != 1 || reaped != 1 || delivered != 1 || finished != 1)) exit 1
        if (ok["TCP","upload"] != 1 || ok["TCP","download"] != 1 ||
            ok["UDP","upload"] != 1 || ok["UDP","download"] != 1 ||
            complete != 1 || exited != 1) exit 1
    }
'
