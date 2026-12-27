/*
 * wifi_setup — minimal freestanding RV32 tool for runtime Wi-Fi configuration
 * through StarryOS wireless-extensions ioctls on wlan0.
 *
 * Usage:
 *   wifi_setup sta <ssid> [passphrase] [ifname]
 *   wifi_setup ap  <ssid> [channel]    [ifname]
 *
 * The kernel wext UAPI consumes the WPA2 PMK (32 bytes) through
 * SIOCSIWENCODEEXT, so this tool derives PBKDF2-HMAC-SHA1(SSID, passphrase,
 * 4096 iterations) before staging the configuration and committing it with
 * SIOCSIWCOMMIT.  It only needs raw Linux syscalls (socket/ioctl/close/write).
 */

#include <stddef.h>
#include <stdint.h>

#define AF_INET 2
#define SOCK_DGRAM 2

#define SYS_ioctl 29
#define SYS_close 57
#define SYS_write 64
#define SYS_socket 198

#define SIOCSIWCOMMIT 0x8B00
#define SIOCSIWFREQ 0x8B04
#define SIOCSIWMODE 0x8B06
#define SIOCSIWESSID 0x8B1A
#define SIOCSIWENCODEEXT 0x8B34

#define IW_MODE_INFRA 2
#define IW_MODE_MASTER 3
#define IW_ESSID_MAX_SIZE 32
#define IW_ENCODE_ALG_PMK 4
#define IW_ENCODE_EXT_HEADER_SIZE 40
#define WPA2_PMK_SIZE 32

struct iw_point_compat {
    void *pointer;
    uint16_t length;
    uint16_t flags;
};

struct iwreq_compat {
    char ifrn_name[16];
    union {
        uint32_t u32;
        struct iw_point_compat point;
        uint8_t pad[16];
    } u;
};

#ifndef WIFI_SETUP_HOST_TEST

static long sys4(long nr, long a0, long a1, long a2, long a3) {
    register long r0 asm("a0") = a0;
    register long r1 asm("a1") = a1;
    register long r2 asm("a2") = a2;
    register long r3 asm("a3") = a3;
    register long r7 asm("a7") = nr;
    __asm__ volatile("ecall"
                     : "+r"(r0)
                     : "r"(r1), "r"(r2), "r"(r3), "r"(r7)
                     : "memory");
    return r0;
}

static long sys3(long nr, long a0, long a1, long a2) {
    return sys4(nr, a0, a1, a2, 0);
}

static void out(const char *s) {
    size_t len = 0;
    while (s[len] != 0) {
        len++;
    }
    while (len != 0) {
        long written = sys3(SYS_write, 1, (long)s, (long)len);
        if (written <= 0) {
            break;
        }
        s += written;
        len -= (size_t)written;
    }
}

#endif

static void copy_bytes(uint8_t *dst, const uint8_t *src, size_t len) {
    for (size_t i = 0; i < len; i++) {
        dst[i] = src[i];
    }
}

static void zero_bytes(uint8_t *dst, size_t len) {
    for (size_t i = 0; i < len; i++) {
        dst[i] = 0;
    }
}

static size_t text_len(const char *s) {
    size_t len = 0;
    while (s[len] != 0) {
        len++;
    }
    return len;
}

static int same_text(const char *a, const char *b) {
    size_t i = 0;
    while (a[i] != 0 && a[i] == b[i]) {
        i++;
    }
    return a[i] == b[i];
}

/* ---------- SHA-1 / HMAC-SHA-1 / PBKDF2-HMAC-SHA-1 ---------- */

typedef struct {
    uint32_t state[5];
    uint64_t total_bytes;
    uint8_t buffer[64];
    size_t used;
} sha1_ctx;

static uint32_t rol32(uint32_t value, unsigned bits) {
    return (value << bits) | (value >> (32 - bits));
}

static void sha1_transform(sha1_ctx *ctx, const uint8_t block[64]) {
    uint32_t w[80];
    for (int i = 0; i < 16; i++) {
        w[i] = ((uint32_t)block[i * 4] << 24) |
               ((uint32_t)block[i * 4 + 1] << 16) |
               ((uint32_t)block[i * 4 + 2] << 8) |
               (uint32_t)block[i * 4 + 3];
    }
    for (int i = 16; i < 80; i++) {
        w[i] = rol32(w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16], 1);
    }
    uint32_t a = ctx->state[0];
    uint32_t b = ctx->state[1];
    uint32_t c = ctx->state[2];
    uint32_t d = ctx->state[3];
    uint32_t e = ctx->state[4];
    for (int i = 0; i < 80; i++) {
        uint32_t f;
        uint32_t k;
        if (i < 20) {
            f = (b & c) | (~b & d);
            k = 0x5a827999U;
        } else if (i < 40) {
            f = b ^ c ^ d;
            k = 0x6ed9eba1U;
        } else if (i < 60) {
            f = (b & c) | (b & d) | (c & d);
            k = 0x8f1bbcdcU;
        } else {
            f = b ^ c ^ d;
            k = 0xca62c1d6U;
        }
        uint32_t temp = rol32(a, 5) + f + e + k + w[i];
        e = d;
        d = c;
        c = rol32(b, 30);
        b = a;
        a = temp;
    }
    ctx->state[0] += a;
    ctx->state[1] += b;
    ctx->state[2] += c;
    ctx->state[3] += d;
    ctx->state[4] += e;
}

static void sha1_init(sha1_ctx *ctx) {
    ctx->state[0] = 0x67452301U;
    ctx->state[1] = 0xefcdab89U;
    ctx->state[2] = 0x98badcfeU;
    ctx->state[3] = 0x10325476U;
    ctx->state[4] = 0xc3d2e1f0U;
    ctx->total_bytes = 0;
    ctx->used = 0;
}

static void sha1_update(sha1_ctx *ctx, const uint8_t *data, size_t len) {
    ctx->total_bytes += len;
    while (len != 0) {
        size_t take = 64 - ctx->used;
        if (take > len) {
            take = len;
        }
        copy_bytes(ctx->buffer + ctx->used, data, take);
        ctx->used += take;
        data += take;
        len -= take;
        if (ctx->used == 64) {
            sha1_transform(ctx, ctx->buffer);
            ctx->used = 0;
        }
    }
}

static void sha1_final(sha1_ctx *ctx, uint8_t digest[20]) {
    uint64_t bits = ctx->total_bytes * 8;
    uint8_t pad = 0x80;
    sha1_update(ctx, &pad, 1);
    uint8_t zero = 0;
    while (ctx->used != 56) {
        sha1_update(ctx, &zero, 1);
    }
    uint8_t length[8];
    for (int i = 0; i < 8; i++) {
        length[i] = (uint8_t)(bits >> (56 - i * 8));
    }
    sha1_update(ctx, length, 8);
    for (int i = 0; i < 5; i++) {
        digest[i * 4] = (uint8_t)(ctx->state[i] >> 24);
        digest[i * 4 + 1] = (uint8_t)(ctx->state[i] >> 16);
        digest[i * 4 + 2] = (uint8_t)(ctx->state[i] >> 8);
        digest[i * 4 + 3] = (uint8_t)ctx->state[i];
    }
}

static void hmac_sha1(const uint8_t *key, size_t key_len, const uint8_t *data,
                      size_t data_len, uint8_t out[20]) {
    uint8_t block[64];
    zero_bytes(block, sizeof(block));
    if (key_len > sizeof(block)) {
        sha1_ctx hash;
        sha1_init(&hash);
        sha1_update(&hash, key, key_len);
        sha1_final(&hash, block);
    } else {
        copy_bytes(block, key, key_len);
    }
    uint8_t inner_pad[64];
    uint8_t outer_pad[64];
    for (int i = 0; i < 64; i++) {
        inner_pad[i] = (uint8_t)(block[i] ^ 0x36);
        outer_pad[i] = (uint8_t)(block[i] ^ 0x5c);
    }
    sha1_ctx inner;
    sha1_init(&inner);
    sha1_update(&inner, inner_pad, sizeof(inner_pad));
    sha1_update(&inner, data, data_len);
    uint8_t inner_digest[20];
    sha1_final(&inner, inner_digest);

    sha1_ctx outer;
    sha1_init(&outer);
    sha1_update(&outer, outer_pad, sizeof(outer_pad));
    sha1_update(&outer, inner_digest, sizeof(inner_digest));
    sha1_final(&outer, out);
    zero_bytes(block, sizeof(block));
    zero_bytes(inner_pad, sizeof(inner_pad));
    zero_bytes(outer_pad, sizeof(outer_pad));
    zero_bytes(inner_digest, sizeof(inner_digest));
}

static void pbkdf2_sha1_pmk(const uint8_t *password, size_t password_len,
                            const uint8_t *ssid, size_t ssid_len,
                            uint8_t pmk[WPA2_PMK_SIZE]) {
    size_t produced = 0;
    uint32_t block_index = 1;
    while (produced < WPA2_PMK_SIZE) {
        uint8_t salt[36];
        copy_bytes(salt, ssid, ssid_len);
        salt[ssid_len] = (uint8_t)(block_index >> 24);
        salt[ssid_len + 1] = (uint8_t)(block_index >> 16);
        salt[ssid_len + 2] = (uint8_t)(block_index >> 8);
        salt[ssid_len + 3] = (uint8_t)block_index;
        uint8_t u[20];
        uint8_t t[20];
        hmac_sha1(password, password_len, salt, ssid_len + 4, u);
        copy_bytes(t, u, 20);
        for (uint32_t iteration = 1; iteration < 4096; iteration++) {
            hmac_sha1(password, password_len, u, 20, u);
            for (int i = 0; i < 20; i++) {
                t[i] ^= u[i];
            }
        }
        size_t remaining = WPA2_PMK_SIZE - produced;
        size_t take = remaining < 20 ? remaining : 20;
        copy_bytes(pmk + produced, t, take);
        produced += take;
        block_index++;
        zero_bytes(u, sizeof(u));
        zero_bytes(t, sizeof(t));
    }
}

#ifndef WIFI_SETUP_HOST_TEST

static void set_ifname(struct iwreq_compat *req, const char *ifname) {
    zero_bytes((uint8_t *)req, sizeof(*req));
    size_t len = text_len(ifname);
    if (len > 15) {
        len = 15;
    }
    copy_bytes((uint8_t *)req->ifrn_name, (const uint8_t *)ifname, len);
}

static int wext_ioctl(int fd, unsigned long cmd, struct iwreq_compat *req) {
    long ret = sys3(SYS_ioctl, fd, (long)cmd, (long)req);
    return ret < 0 ? -1 : 0;
}

static int set_mode(int fd, const char *ifname, uint32_t mode) {
    struct iwreq_compat req;
    set_ifname(&req, ifname);
    req.u.u32 = mode;
    return wext_ioctl(fd, SIOCSIWMODE, &req);
}

static int set_essid(int fd, const char *ifname, const char *ssid) {
    size_t len = text_len(ssid);
    if (len == 0 || len > IW_ESSID_MAX_SIZE) {
        out("ssid must be 1..=32 bytes\n");
        return -1;
    }
    struct iwreq_compat req;
    set_ifname(&req, ifname);
    req.u.point.pointer = (void *)ssid;
    req.u.point.length = (uint16_t)len;
    req.u.point.flags = 1;
    return wext_ioctl(fd, SIOCSIWESSID, &req);
}

static int set_channel(int fd, const char *ifname, uint32_t channel) {
    struct iwreq_compat req;
    set_ifname(&req, ifname);
    req.u.u32 = channel;
    return wext_ioctl(fd, SIOCSIWFREQ, &req);
}

static int set_pmk(int fd, const char *ifname, const uint8_t pmk[WPA2_PMK_SIZE]) {
    uint8_t encoded[IW_ENCODE_EXT_HEADER_SIZE + WPA2_PMK_SIZE];
    zero_bytes(encoded, sizeof(encoded));
    encoded[36] = (uint8_t)IW_ENCODE_ALG_PMK;
    encoded[37] = 0;
    encoded[38] = (uint8_t)WPA2_PMK_SIZE;
    encoded[39] = 0;
    copy_bytes(encoded + IW_ENCODE_EXT_HEADER_SIZE, pmk, WPA2_PMK_SIZE);
    struct iwreq_compat req;
    set_ifname(&req, ifname);
    req.u.point.pointer = encoded;
    req.u.point.length = sizeof(encoded);
    req.u.point.flags = 0;
    int ret = wext_ioctl(fd, SIOCSIWENCODEEXT, &req);
    zero_bytes(encoded, sizeof(encoded));
    return ret;
}

static int commit(int fd, const char *ifname) {
    struct iwreq_compat req;
    set_ifname(&req, ifname);
    return wext_ioctl(fd, SIOCSIWCOMMIT, &req);
}

static int parse_channel(const char *text) {
    if (text == 0) {
        return 6;
    }
    int value = 0;
    if (*text == 0) {
        return -1;
    }
    while (*text != 0) {
        if (*text < '0' || *text > '9') {
            return -1;
        }
        value = value * 10 + (*text - '0');
        if (value > 14) {
            return -1;
        }
        text++;
    }
    return (value >= 1 && value <= 14) ? value : -1;
}

static void usage(void) {
    out("usage:\n"
        "  wifi_setup sta <ssid> [passphrase] [ifname]\n"
        "  wifi_setup ap  <ssid> [channel] [ifname]\n");
}

int wifi_main(int argc, char **argv) {
    if (argc < 3) {
        usage();
        return 2;
    }
    const char *mode = argv[1];
    const char *ssid = argv[2];
    const char *ifname = "wlan0";
    int fd = (int)sys3(SYS_socket, AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) {
        out("socket failed\n");
        return 1;
    }
    int rc = 1;
    if (same_text(mode, "sta")) {
        const char *password = argc >= 4 ? argv[3] : 0;
        if (argc >= 5) {
            ifname = argv[4];
        }
        size_t ssid_len = text_len(ssid);
        if (ssid_len == 0 || ssid_len > IW_ESSID_MAX_SIZE) {
            out("ssid must be 1..=32 bytes\n");
            goto done;
        }
        uint8_t pmk[WPA2_PMK_SIZE];
        zero_bytes(pmk, sizeof(pmk));
        if (password != 0 && password[0] != 0) {
            size_t password_len = text_len(password);
            if (password_len < 8 || password_len > 63) {
                out("passphrase must be 8..=63 bytes\n");
                goto done;
            }
            pbkdf2_sha1_pmk((const uint8_t *)password, password_len,
                            (const uint8_t *)ssid, ssid_len, pmk);
        }
        if (set_mode(fd, ifname, IW_MODE_INFRA) != 0 ||
            set_essid(fd, ifname, ssid) != 0 ||
            (password != 0 && password[0] != 0 && set_pmk(fd, ifname, pmk) != 0) ||
            commit(fd, ifname) != 0) {
            out("wifi station configuration failed\n");
            zero_bytes(pmk, sizeof(pmk));
            goto done;
        }
        zero_bytes(pmk, sizeof(pmk));
        out("WIFI_STATION_COMMITTED; wait for DHCP or configure a static address\n");
        rc = 0;
    } else if (same_text(mode, "ap")) {
        const char *channel_text = argc >= 4 ? argv[3] : 0;
        if (argc >= 5) {
            ifname = argv[4];
        }
        int channel = parse_channel(channel_text);
        if (channel < 0) {
            out("channel must be in 1..=14\n");
            goto done;
        }
        if (set_mode(fd, ifname, IW_MODE_MASTER) != 0 ||
            set_essid(fd, ifname, ssid) != 0 ||
            set_channel(fd, ifname, (uint32_t)channel) != 0 ||
            commit(fd, ifname) != 0) {
            out("wifi access-point configuration failed\n");
            goto done;
        }
        out("WIFI_ACCESS_POINT_COMMITTED address=192.168.50.1/24 channel=");
        char buf[3] = {(char)('0' + channel / 10), (char)('0' + channel % 10), 0};
        out(channel >= 10 ? buf : buf + 1);
        out("\n");
        rc = 0;
    } else {
        usage();
        rc = 2;
    }
done:
    sys3(SYS_close, fd, 0, 0);
    return rc;
}

__asm__(
    ".section .text.entry,\"ax\",@progbits\n"
    ".global _start\n"
    "_start:\n"
    "    lw a0, 0(sp)\n"
    "    addi a1, sp, 4\n"
    "    andi sp, sp, -16\n"
    "    call wifi_main\n"
    "    li a7, 93\n"
    "    ecall\n");

#endif

#ifdef WIFI_SETUP_HOST_TEST
/* cc -DWIFI_SETUP_HOST_TEST tools/esp32s31-wifi/wifi_setup.c -o wifi_setup_test */
int main(void) {
    static const uint8_t expected[WPA2_PMK_SIZE] = {
        0xf4, 0x2c, 0x6f, 0xc5, 0x2d, 0xf0, 0xeb, 0xef,
        0x9e, 0xbb, 0x4b, 0x90, 0xb3, 0x8a, 0x5f, 0x90,
        0x2e, 0x83, 0xfe, 0x1b, 0x13, 0x5a, 0x70, 0xe2,
        0x3a, 0xed, 0x76, 0x2e, 0x97, 0x10, 0xa1, 0x2e,
    };
    uint8_t pmk[WPA2_PMK_SIZE];
    pbkdf2_sha1_pmk((const uint8_t *)"password", 8, (const uint8_t *)"IEEE", 4,
                    pmk);
    for (size_t i = 0; i < WPA2_PMK_SIZE; i++) {
        if (pmk[i] != expected[i]) {
            return 1;
        }
    }
    return 0;
}
#endif
