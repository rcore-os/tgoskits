#!/bin/sh
# Compile the real CLI against a read-only ioctl fixture using Linux UAPI layouts.
set -eu
cd "$(dirname "$0")"
work=$(mktemp -d)
trap 'rm -f "$work/fixture.c" "$work/wifi_switch"; rmdir "$work"' EXIT
trap 'exit 1' HUP INT TERM
cat >"$work/fixture.c" <<'C'
#include <errno.h>
#include <fcntl.h>
#include <sys/socket.h>
#include <linux/wireless.h>
#include <stdarg.h>
#include <stdlib.h>
#include <string.h>

int __wrap_socket(int domain, int type, int protocol) {
    if (domain != AF_INET || type != SOCK_DGRAM || protocol != 0) abort();
    return open("/dev/null", O_RDONLY);
}

struct iwreq_compat;
int __wrap_ioctl(int fd, unsigned long cmd, ...) {
    (void)fd;
    va_list args;
    va_start(args, cmd);
    void *arg = va_arg(args, struct iwreq_compat *);
    va_end(args);
    struct iwreq *req = arg;
    static unsigned frequency_reads, peer_reads;
    const char *scenario = getenv("WEXT_CASE");
    if (!scenario) scenario = "";
    if (cmd == SIOCGIWMODE && !strcmp(req->ifr_name, "mon0")) {
        req->u.mode = IW_MODE_MONITOR;
        return 0;
    }
    if (cmd == SIOCGIWNAME && !strcmp(req->ifr_name, "mon0")) {
        strcpy(req->u.name, "IEEE 802.11");
        return 0;
    }
    if (strcmp(req->ifr_name, "wlan0")) abort();
    switch (cmd) {
    case SIOCGIWNAME:
        strcpy(req->u.name, "IEEE 802.11");
        return 0;
    case SIOCGIWMODE:
        req->u.mode = IW_MODE_INFRA;
        return 0;
    case SIOCGIWPOWER:
        req->u.power.disabled = 1;
        return 0;
    case SIOCGIWAP:
        req->u.ap_addr.sa_family = 1;
        memcpy(req->u.ap_addr.sa_data, "\x02\x01\x02\x03\x04\x05", 6);
        peer_reads++;
        if (!strcmp(scenario, "offline") || (peer_reads > 1 && !strcmp(scenario, "disconnect")))
            memset(req->u.ap_addr.sa_data, 0, 6);
        if (!strcmp(scenario, "multicast")) req->u.ap_addr.sa_data[0] = 3;
        if (!strcmp(scenario, "broadcast")) memset(req->u.ap_addr.sa_data, 0xff, 6);
        if (peer_reads > 1 && !strcmp(scenario, "wrong-family")) req->u.ap_addr.sa_family = 0;
        if (peer_reads > 1 && !strcmp(scenario, "roam"))
            req->u.ap_addr.sa_data[5]++;
        return 0;
    case SIOCGIWRATE:
        if (!strcmp(scenario, "no-rate")) {
            errno = EOPNOTSUPP;
            return -1;
        }
        req->u.bitrate.value = 65000000;
        return 0;
    case SIOCGIWFREQ:
        if (!getenv("M")) {
            errno = EOPNOTSUPP;
            return -1;
        }
        req->u.freq.m = atoi(getenv("M"));
        req->u.freq.e = atoi(getenv("E"));
        if (++frequency_reads > 1) {
            if (!strcmp(scenario, "move")) req->u.freq.m = 5180;
            if (!strcmp(scenario, "rescale")) {
                req->u.freq.m *= 10;
                req->u.freq.e--;
            }
        }
        return 0;
    case SIOCGIWSTATS: {
        if (!strcmp(scenario, "no-stats") || !strcmp(scenario, "io-error")) {
            errno = !strcmp(scenario, "no-stats") ? ENOTTY : EIO;
            return -1;
        }
        struct iw_statistics stats = {0};
        if (req->u.data.length < sizeof(stats)) abort();
        stats.qual.level = (unsigned char)-47;
        stats.qual.updated = IW_QUAL_DBM | IW_QUAL_LEVEL_UPDATED;
        memcpy(req->u.data.pointer, &stats, sizeof(stats));
        req->u.data.length = sizeof(stats);
        return 0;
    }
    default:
        abort();
    }
}
C
"${CC:-cc}" -O2 -Wall -Wextra -Werror -static -Wl,--wrap=ioctl,--wrap=socket \
    wifi_switch.c "$work/fixture.c" -o "$work/wifi_switch"

check() {
    expected=$1
    shift
    actual=$(${RUNNER:+"$RUNNER"} "$work/wifi_switch" "$@")
    if [ "$actual" != "$expected" ]; then
        printf 'FAIL %s expected <%s> got <%s>\n' "$*" "$expected" "$actual" >&2
        exit 1
    fi
}
check Managed mode
check Monitor mode mon0
check off power
check 'IEEE 802.11' protocol
check 'IEEE 802.11' protocol mon0
status='wlan0 connected bssid=02:01:02:03:04:05 tx=65000 kbit/s'
unset M E WEXT_CASE
check "$status signal=-47 dBm" status
export M E
M=2462 E=6 check "$status freq=2462 MHz channel=11 signal=-47 dBm" status
M=518000000 E=1 check "$status freq=5180 MHz channel=36 signal=-47 dBm" status
M=520 E=7 check "$status freq=5200 MHz channel=40 signal=-47 dBm" status
M=36 E=0 check "$status channel=36 signal=-47 dBm" status
M=518000001 E=1 check "$status signal=-47 dBm" status
M=2147483647 E=32767 check "$status signal=-47 dBm" status
M=0 E=-32768 check "$status signal=-47 dBm" status
export WEXT_CASE
M=2462 E=6
WEXT_CASE=offline check 'wlan0 disconnected' status
for WEXT_CASE in move roam io-error disconnect multicast broadcast wrong-family; do
    rc=0
    actual=$(${RUNNER:+"$RUNNER"} "$work/wifi_switch" status 2>/dev/null) || rc=$?
    if [ "$rc" != 1 ] || [ -n "$actual" ]; then
        echo "FAIL $WEXT_CASE rc=$rc <$actual>" >&2
        exit 1
    fi
done
WEXT_CASE=rescale check "$status freq=2462 MHz channel=11 signal=-47 dBm" status
WEXT_CASE=no-rate check "${status%tx=*}tx=unavailable freq=2462 MHz channel=11 signal=-47 dBm" status
WEXT_CASE=no-stats check "$status freq=2462 MHz channel=11 signal=unavailable" status
echo 'PASS wifi_switch WEXT queries'
