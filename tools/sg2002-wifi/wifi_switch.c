/*
 * wifi_switch — runtime Wi-Fi mode switch demo for Starry (SG2002 / AIC8800 and SE3588 / AX210).
 *
 * Drives the kernel's wireless-extensions ioctl path (see
 * kernels/starry/src/file/wext.rs) to switch the wlan0 interface between
 * Station and SoftAP at runtime. Setters stage config; SIOCSIWCOMMIT applies it
 * atomically (link-layer VIF teardown + switch + IP/DHCP role reconfig).
 *
 * Build (riscv64, musl static — matches the other sg2002 rootfs binaries):
 *   riscv64-linux-musl-gcc -static -O2 -o wifi_switch wifi_switch.c
 * Then drop it into the p3 rootfs at /usr/bin/wifi_switch (chmod +x) alongside
 * tennis/test_motor/etc. See docs/sd-card-build.md.
 *
 * Usage on the board:
 *   wifi_switch ap   <ssid> [channel]      # become open SoftAP (default ch 6)
 *   wifi_switch sta  <ssid> --pmk-stdin < /secure/network.pmk
 *   wifi_switch off
 *   wifi_switch power
 *   wifi_switch status
 *   wifi_switch protocol [interface]
 *   wifi_switch mode [interface]
 *
 * We deliberately avoid <linux/wireless.h> (the cross toolchain may lack it)
 * and lay out `struct iwreq` by hand. The layout below MUST match wext.rs:
 *   - ifr name      : offset 0,  16 bytes
 *   - iwreq_data    : offset 16, 16-byte union
 *   - MODE          : first u32 of the union
 *   - FREQ          : i32 mantissa, i16 exponent, u8 index and u8 flags
 *   - ESSID/ENCODE  : iw_point { void *pointer; __u16 length; __u16 flags; }
 *                     pointer @ union+0 (8B on rv64), length @ union+8
 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <unistd.h>
#include <errno.h>
#include <sys/ioctl.h>
#include <sys/socket.h>

/* Wireless-extensions ioctl numbers (from <linux/wireless.h>). */
#define SIOCSIWCOMMIT     0x8B00
#define SIOCGIWNAME       0x8B01
#define SIOCSIWFREQ       0x8B04
#define SIOCGIWFREQ       0x8B05
#define SIOCSIWMODE       0x8B06
#define SIOCGIWMODE       0x8B07
#define SIOCSIWESSID      0x8B1A
#define SIOCSIWENCODEEXT  0x8B34
#define SIOCGIWSTATS     0x8B0F
#define SIOCGIWAP        0x8B15
#define SIOCGIWRATE      0x8B21
#define SIOCGIWPOWER     0x8B2D

/* iw_mode values. */
#define IW_MODE_INFRA     2  /* Managed / Station */
#define IW_MODE_MASTER    3  /* Master  / Access Point */
#define IW_MODE_MONITOR   6
#define ARPHRD_ETHER      1

#define IFNAMSIZ          16
#define IW_ESSID_MAX_SIZE 32

/* Hand-rolled iw_point: { void *pointer; __u16 length; __u16 flags; }. */
struct iw_point_compat {
    void    *pointer;
    uint16_t length;
    uint16_t flags;
};

/*
 * Hand-rolled iwreq: 16-byte name union, then a 16-byte iwreq_data union.
 */
struct iwreq_compat {
    char ifrn_name[IFNAMSIZ];
    union {
        uint32_t                mode;
        struct {
            int32_t m;
            int16_t e;
            uint8_t i, flags;
        } freq;
        struct iw_point_compat  essid;    /* SIOCSIWESSID / ...ENCODEEXT */
        char                    pad[16];  /* keep the union exactly 16 bytes */
    } u;
};

static int wext(int fd, unsigned long cmd, struct iwreq_compat *req) {
    if (ioctl(fd, cmd, req) < 0) {
        fprintf(stderr, "ioctl 0x%lx failed: %s\n", cmd, strerror(errno));
        return -1;
    }
    return 0;
}

static void set_ifname(struct iwreq_compat *req, const char *ifname) {
    memset(req, 0, sizeof(*req));
    strncpy(req->ifrn_name, ifname, IFNAMSIZ - 1);
}

static int do_set_mode(int fd, const char *ifname, uint32_t mode) {
    struct iwreq_compat req;
    set_ifname(&req, ifname);
    req.u.mode = mode;
    return wext(fd, SIOCSIWMODE, &req);
}

static int do_set_essid(int fd, const char *ifname, const char *ssid) {
    struct iwreq_compat req;
    size_t len = ssid ? strlen(ssid) : 0;
    if (len > IW_ESSID_MAX_SIZE) {
        fprintf(stderr, "ssid too long (max %d)\n", IW_ESSID_MAX_SIZE);
        return -1;
    }
    set_ifname(&req, ifname);
    req.u.essid.pointer = (void *)ssid;
    req.u.essid.length = (uint16_t)len;
    req.u.essid.flags = ssid != NULL;
    return wext(fd, SIOCSIWESSID, &req);
}

/* Linux iw_encode_ext, with a native-endian algorithm and key length. */
struct pmk_request {
    uint8_t header[36];
    uint16_t alg, key_len;
    uint8_t key[32];
};
_Static_assert(sizeof(struct pmk_request) == 72, "iw_encode_ext layout");

static int join(int fd, const char *ifname, const char *ssid, int secured) {
    struct pmk_request payload = { .alg = 4, .key_len = 32 };
    struct iwreq_compat req;
    int result = -1;
    if (!ssid[0] || strlen(ssid) > IW_ESSID_MAX_SIZE) {
        fprintf(stderr, "expected a 1-32 byte SSID\n");
        return -1;
    }
    if (secured) setbuf(stdin, NULL);
    if (secured && (isatty(STDIN_FILENO) ||
                    fread(payload.key, 1, sizeof(payload.key), stdin) != sizeof(payload.key) ||
                    fgetc(stdin) != EOF || ferror(stdin))) {
        fprintf(stderr, "expected exactly 32 binary PMK bytes on stdin\n");
        goto cleanup;
    }
    if (do_set_mode(fd, ifname, IW_MODE_INFRA) ||
        do_set_essid(fd, ifname, ssid)) goto cleanup;
    if (secured) {
        set_ifname(&req, ifname);
        req.u.essid.pointer = &payload;
        req.u.essid.length = sizeof(payload);
        if (wext(fd, SIOCSIWENCODEEXT, &req)) goto cleanup;
    }
    set_ifname(&req, ifname);
    result = wext(fd, SIOCSIWCOMMIT, &req);
cleanup:
    for (size_t i = 0; i < sizeof(payload.key); ++i)
        ((volatile uint8_t *)payload.key)[i] = 0;
    return result;
}

static int do_set_channel(int fd, const char *ifname, uint32_t chan) {
    struct iwreq_compat req;
    set_ifname(&req, ifname);
    req.u.freq.m = (int32_t)chan;
    return wext(fd, SIOCSIWFREQ, &req);
}

static int do_commit(int fd, const char *ifname) {
    struct iwreq_compat req;
    set_ifname(&req, ifname);
    return wext(fd, SIOCSIWCOMMIT, &req);
}

static int read_bssid(int fd, const char *ifname, uint8_t bssid[6]) {
    struct iwreq_compat req;
    set_ifname(&req, ifname);
    if (wext(fd, SIOCGIWAP, &req)) return -1;
    uint16_t family;
    memcpy(&family, req.u.pad, sizeof(family));
    /* A zero Ethernet address is the disconnected station sentinel. */
    if (family != ARPHRD_ETHER || (req.u.pad[2] & 1)) {
        fprintf(stderr, "%s returned an invalid station BSSID\n", ifname);
        return -1;
    }
    memcpy(bssid, req.u.pad + 2, 6); /* sockaddr.sa_data */
    return 0;
}

/* iw_freq represents m * 10^e Hz. Keep only exact integer MHz readings. */
static int frequency_mhz(int32_t m, int16_t e) {
    if (m <= 0) return 0;
    while (e < 6) {
        if (m % 10 != 0) return 0;
        m /= 10;
        e++;
    }
    while (e > 6) {
        if (m > INT32_MAX / 10) return 0;
        m *= 10;
        e--;
    }
    return m;
}

static int station_channel(int mhz) {
    if (mhz == 2484) return 14;
    if (mhz >= 2412 && mhz <= 2472 && (mhz - 2407) % 5 == 0)
        return (mhz - 2407) / 5;
    if (mhz >= 5180 && mhz <= 5825 && mhz % 5 == 0)
        return (mhz - 5000) / 5;
    return 0;
}

/* Return zero for an unsupported measurement, never for an I/O failure. */
static int measurement(int fd, unsigned long cmd, struct iwreq_compat *req) {
    if (ioctl(fd, cmd, req) == 0) return 1;
    if (errno == EOPNOTSUPP || errno == ENOTTY) return 0;
    perror("wireless measurement");
    return -1;
}

struct channel_info {
    int mhz, channel;
};

static int read_channel(int fd, const char *ifname, struct channel_info *out) {
    struct iwreq_compat req;
    set_ifname(&req, ifname);
    *out = (struct channel_info){0};
    int result = measurement(fd, SIOCGIWFREQ, &req);
    if (result <= 0) return result;
    if (req.u.freq.e == 0 && req.u.freq.m > 0 && req.u.freq.m <= 1000) {
        /* Channel numbers can overlap across bands. Do not infer MHz. */
        out->channel = req.u.freq.m;
    } else {
        out->mhz = frequency_mhz(req.u.freq.m, req.u.freq.e);
        out->channel = station_channel(out->mhz);
    }
    return 0;
}

static int station_status(int fd, const char *ifname) {
    uint8_t peer[6], current[6];
    if (read_bssid(fd, ifname, peer)) return 1;
    if (!memcmp(peer, (uint8_t[6]){0}, sizeof(peer))) {
        printf("%s disconnected\n", ifname);
        return 0;
    }
    struct channel_info before, after;
    if (read_channel(fd, ifname, &before)) return 1;
    struct iwreq_compat req;
    set_ifname(&req, ifname);
    int rate = measurement(fd, SIOCGIWRATE, &req);
    if (rate < 0) return 1;
    int32_t bps;
    memcpy(&bps, req.u.pad, sizeof(bps));

    /* iw_statistics starts with a u16 status and four iw_quality bytes. */
    uint8_t stats[32] = {0};
    set_ifname(&req, ifname);
    req.u.essid.pointer = stats;
    req.u.essid.length = sizeof(stats);
    int signal = measurement(fd, SIOCGIWSTATS, &req);
    if (signal < 0 || read_channel(fd, ifname, &after)) return 1;
    if (read_bssid(fd, ifname, current)) return 1;
    if (memcmp(peer, current, sizeof(peer)) ||
        before.mhz != after.mhz || before.channel != after.channel) {
        fprintf(stderr, "%s changed association or channel during status query\n", ifname);
        return 1;
    }
    printf("%s connected bssid=%02x:%02x:%02x:%02x:%02x:%02x",
           ifname, peer[0], peer[1], peer[2], peer[3], peer[4], peer[5]);
    if (rate && bps > 0) printf(" tx=%d kbit/s", bps / 1000);
    else printf(" tx=unavailable");
    if (before.mhz) printf(" freq=%d MHz", before.mhz);
    if (before.channel) printf(" channel=%d", before.channel);
    /* IW_QUAL_DBM set and IW_QUAL_LEVEL_INVALID clear. */
    if (signal && req.u.essid.length >= 6 && (stats[5] & 0x28) == 0x08)
        printf(" signal=%d dBm\n", (int8_t)stats[3]);
    else
        puts(" signal=unavailable");
    return 0;
}

static void usage(const char *argv0) {
    fprintf(stderr,
        "usage:\n"
        "  %s ap  <ssid> [channel]      become open SoftAP (default channel 6)\n"
        "  %s sta <ssid> [--pmk-stdin]  join an open or WPA2 network\n"
        "  %s off                       disconnect station\n"
        "  %s status                     query the current station link\n"
        "  %s power                      query the station power saving policy\n"
        "  %s protocol [interface]       query the protocol name (default wlan0)\n"
        "  %s mode [interface]           query the current mode (default wlan0)\n",
        argv0, argv0, argv0, argv0, argv0, argv0, argv0);
}

int main(int argc, char **argv) {
    const char *ifname = "wlan0";

    if (argc < 2 || (argc < 3 && strcmp(argv[1], "off") && strcmp(argv[1], "status")
                     && strcmp(argv[1], "power") && strcmp(argv[1], "protocol") && strcmp(argv[1], "mode"))) {
        usage(argv[0]);
        return 2;
    }

    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) {
        perror("socket");
        return 1;
    }

    const char *mode = argv[1];
    const char *ssid = argv[2];
    int rc = 1;

    if (argc == 3 && (!strcmp(mode, "mode") || !strcmp(mode, "protocol"))) {
        ifname = argv[2];
        if (!*ifname || strlen(ifname) >= IFNAMSIZ) {
            fprintf(stderr, "invalid interface name\n");
            rc = 2;
            goto out;
        }
    }
    if (strcmp(mode, "mode") == 0 && argc <= 3) {
        struct iwreq_compat req;
        set_ifname(&req, ifname);
        if (wext(fd, SIOCGIWMODE, &req)) goto out;
        switch (req.u.mode) {
        case IW_MODE_INFRA: puts("Managed"); break;
        case IW_MODE_MASTER: puts("Master"); break;
        case IW_MODE_MONITOR: puts("Monitor"); break;
        default: printf("%u\n", req.u.mode); break;
        }
        rc = 0;
    } else if (strcmp(mode, "protocol") == 0 && argc <= 3) {
        struct iwreq_compat req;
        set_ifname(&req, ifname);
        if (wext(fd, SIOCGIWNAME, &req)) goto out;
        printf("%.*s\n", (int)sizeof(req.u.pad), req.u.pad);
        rc = 0;
    } else if (strcmp(mode, "power") == 0 && argc == 2) {
        struct iwreq_compat req;
        set_ifname(&req, ifname);
        if (wext(fd, SIOCGIWPOWER, &req)) goto out;
        puts(req.u.pad[5] ? "off" : "on"); /* iw_param.disabled */
        rc = 0;
    } else if (strcmp(mode, "status") == 0 && argc == 2) {
        rc = station_status(fd, ifname);
    } else if (strcmp(mode, "ap") == 0) {
        uint32_t chan = (argc >= 4) ? (uint32_t)atoi(argv[3]) : 6;
        printf("[wifi_switch] %s -> SoftAP ssid=\"%s\" channel=%u\n", ifname, ssid, chan);
        if (do_set_mode(fd, ifname, IW_MODE_MASTER)) goto out;
        if (do_set_essid(fd, ifname, ssid)) goto out;
        if (do_set_channel(fd, ifname, chan)) goto out;
        if (do_commit(fd, ifname)) goto out;
        printf("[wifi_switch] SoftAP commit OK\n");
        rc = 0;
    } else if (strcmp(mode, "off") == 0 && argc == 2) {
        if (do_set_mode(fd, ifname, IW_MODE_INFRA)) goto out;
        if (do_set_essid(fd, ifname, NULL)) goto out;
        if (do_commit(fd, ifname)) goto out;
        puts("[wifi_switch] Station disconnected");
        rc = 0;
    } else if (strcmp(mode, "sta") == 0 &&
               (argc == 3 || (argc == 4 && strcmp(argv[3], "--pmk-stdin") == 0))) {
        if (join(fd, ifname, ssid, argc == 4)) goto out;
        printf("[wifi_switch] Station commit OK\n");
        rc = 0;
    } else {
        usage(argv[0]);
        rc = 2;
    }

out:
    close(fd);
    return rc;
}
