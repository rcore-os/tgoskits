// TUN/TAP ABI of /dev/net/tun and the interface, address, route and rtnetlink
// requests that configure the devices, checked against Linux drivers/net/tun.c,
// net/ipv4/devinet.c and net/ipv4/fib_frontend.c.
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif

#include "test_framework.h"
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <net/if.h>
#include <net/route.h>
#include <netinet/in.h>
#include <poll.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#ifndef TUNSETIFF
#define TUNSETIFF 0x400454cau
#endif
#ifndef TUNSETPERSIST
#define TUNSETPERSIST 0x400454cbu
#endif
#ifndef TUNGETFEATURES
#define TUNGETFEATURES 0x800454cfu
#endif
#ifndef TUNGETIFF
#define TUNGETIFF 0x800454d2u
#endif
#ifndef IFF_TUN
#define IFF_TUN 0x0001
#endif
#ifndef IFF_TAP
#define IFF_TAP 0x0002
#endif
#ifndef IFF_PERSIST
#define IFF_PERSIST 0x0800
#endif
#ifndef IFF_NO_PI
#define IFF_NO_PI 0x1000
#endif
#ifndef IFF_ONE_QUEUE
#define IFF_ONE_QUEUE 0x2000
#endif
#ifndef IFF_TUN_EXCL
#define IFF_TUN_EXCL 0x8000
#endif
#ifndef TUN_PKT_STRIP
#define TUN_PKT_STRIP 0x0001
#endif
#ifndef ARPHRD_ETHER
#define ARPHRD_ETHER 1
#endif
#ifndef ARPHRD_NONE
#define ARPHRD_NONE 0xfffe
#endif

#define TUN_PI_LEN 4
#define ARP_FRAME_LEN 42
#define UDP_HEADERS_LEN 28

/* The zero header checksum makes the stack drop the frame once it is written. */
static const unsigned char ipv4_frame[20] = {
    0x45, 0, 0, 20, 0, 0, 0, 0, 64, IPPROTO_UDP, 0, 0, 10, 99, 0, 2, 10, 99, 0, 1,
};
static const unsigned char peer_mac[6] = {0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0x02};

static int ctl = -1;
static int writer_may_use_ctl;

static void set_ifname(char *dst, const char *src) {
    size_t n = strnlen(src, IFNAMSIZ - 1);
    memcpy(dst, src, n);
    dst[n] = '\0';
}

/* Non-blocking, so an empty queue answers EAGAIN instead of hanging the case. */
static int open_tun(void) {
    int fd = open("/dev/net/tun", O_RDWR | O_NONBLOCK);
    CHECK(fd >= 0, "open /dev/net/tun");
    return fd;
}

static int tun_setiff(int fd, const char *name, int flags, char *out) {
    struct ifreq ifr;
    memset(&ifr, 0, sizeof(ifr));
    set_ifname(ifr.ifr_name, name);
    ifr.ifr_flags = (short)flags;
    int ret = ioctl(fd, TUNSETIFF, &ifr);
    if (ret == 0 && out)
        set_ifname(out, ifr.ifr_name);
    return ret;
}

static struct ifreq ifreq_for(const char *name) {
    struct ifreq ifr;
    memset(&ifr, 0, sizeof(ifr));
    set_ifname(ifr.ifr_name, name);
    return ifr;
}

static int get_mtu(const char *name) {
    struct ifreq ifr = ifreq_for(name);
    if (ioctl(ctl, SIOCGIFMTU, &ifr) < 0)
        return -1;
    return ifr.ifr_mtu;
}

static int set_mtu(const char *name, int mtu) {
    struct ifreq ifr = ifreq_for(name);
    ifr.ifr_mtu = mtu;
    return ioctl(ctl, SIOCSIFMTU, &ifr);
}

static int set_up(const char *name) {
    struct ifreq ifr = ifreq_for(name);
    if (ioctl(ctl, SIOCGIFFLAGS, &ifr) < 0)
        return -1;
    ifr.ifr_flags |= IFF_UP;
    return ioctl(ctl, SIOCSIFFLAGS, &ifr);
}

static in_addr_t ipv4(unsigned a, unsigned b, unsigned c, unsigned d) {
    return htonl(a << 24 | b << 16 | c << 8 | d);
}

static int set_addr(unsigned long request, const char *name, int family, in_addr_t addr) {
    struct ifreq ifr = ifreq_for(name);
    struct sockaddr_in *sin = (struct sockaddr_in *)&ifr.ifr_addr;
    sin->sin_family = (sa_family_t)family;
    sin->sin_addr.s_addr = addr;
    return ioctl(ctl, request, &ifr);
}

static int get_addr(unsigned long request, const char *name, in_addr_t *addr) {
    struct ifreq ifr = ifreq_for(name);
    if (ioctl(ctl, request, &ifr) < 0)
        return -1;
    *addr = ((struct sockaddr_in *)&ifr.ifr_addr)->sin_addr.s_addr;
    return 0;
}

static int route(unsigned long request, const char *dev, int family, in_addr_t dst, in_addr_t mask,
                 int flags) {
    struct rtentry rt;
    char name[IFNAMSIZ];
    memset(&rt, 0, sizeof(rt));
    struct sockaddr_in *sin = (struct sockaddr_in *)&rt.rt_dst;
    sin->sin_family = (sa_family_t)family;
    sin->sin_addr.s_addr = dst;
    sin = (struct sockaddr_in *)&rt.rt_genmask;
    sin->sin_family = AF_INET;
    sin->sin_addr.s_addr = mask;
    rt.rt_flags = (__typeof__(rt.rt_flags))(RTF_UP | flags);
    set_ifname(name, dev);
    rt.rt_dev = name;
    return ioctl(ctl, request, &rt);
}

static int readable(int fd, int timeout_ms) {
    struct pollfd pfd = {.fd = fd, .events = POLLIN};
    return poll(&pfd, 1, timeout_ms) == 1 && (pfd.revents & POLLIN);
}

static int send_udp(int sock, in_addr_t dst, const char *payload, size_t len) {
    struct sockaddr_in addr = {.sin_family = AF_INET, .sin_port = htons(9)};
    addr.sin_addr.s_addr = dst;
    ssize_t sent = sendto(sock, payload, len, 0, (struct sockaddr *)&addr, sizeof(addr));
    return sent == (ssize_t)len ? 0 : -1;
}

/* pthread APIs return the error code instead of setting errno. */
static void check_thread_cleanup(int result, const char *operation) {
    errno = result;
    CHECK_CLEANUP(result == 0, operation);
}

static const char disable_ipv6[] = "/proc/sys/net/ipv6/conf/default/disable_ipv6";

static void close_test_fd(int fd) {
    if (fd >= 0)
        CHECK_CLEANUP(close(fd) == 0, "close test descriptor");
}

/* Linux autoconfiguration can interleave solicitations with the test frames.
 * StarryOS does not currently expose this IPv6 sysctl. */
static int read_ipv6_default(char *value) {
    int fd = open(disable_ipv6, O_RDONLY);
    if (fd < 0)
        return errno == ENOENT ? 1 : -1;
    char buf[4];
    ssize_t n;
    do {
        n = read(fd, buf, sizeof(buf));
    } while (n < 0 && errno == EINTR);
    int saved = errno;
    int closed = close(fd);
    CHECK_CLEANUP(closed == 0, "close IPv6 sysctl read descriptor");
    if (n < 0) {
        errno = saved;
        return -1;
    }
    if (!(n == 1 || (n == 2 && buf[1] == '\n')) ||
        (buf[0] != '0' && buf[0] != '1')) {
        errno = EINVAL;
        return -1;
    }
    *value = buf[0];
    return closed;
}

static int write_ipv6_default(char value, const char *message, int restoring) {
    int fd = open(disable_ipv6, O_WRONLY);
    if (fd < 0) {
        if (restoring)
            CHECK_CLEANUP(0, message);
        else
            CHECK(0, message);
        return -1;
    }
    ssize_t n;
    errno = 0;
    do {
        n = write(fd, &value, 1);
    } while (n < 0 && errno == EINTR);
    if (restoring)
        CHECK_CLEANUP(n == 1, message);
    else
        CHECK(n == 1, message);
    int ret = close(fd);
    CHECK_CLEANUP(ret == 0, "close IPv6 sysctl write descriptor");
    return n == 1 && ret == 0 ? 0 : -1;
}

/* IFF_TUN_EXCL is the exclusive-creation flag for both TUN and TAP. */
static int create_device(int fd, const char *name, int flags, char *out, const char *message) {
    int ret = tun_setiff(fd, name, flags | IFF_TUN_EXCL, out);
    CHECK_RET(ret, 0, message);
    return ret;
}

static int device_absent(const char *name) {
    errno = 0;
    return get_mtu(name) < 0 && errno == ENODEV;
}

static void check_device_released(const char *name) {
    char message[96];
    snprintf(message, sizeof(message), "verify TUN/TAP interface %s is absent", name);
    CHECK_CLEANUP(device_absent(name), message);
}

/* Only for a device acquired exclusively by this scenario. Reattach only
 * when it is still present: TUNSETIFF would otherwise create a new device. */
static void release_persistent_fixture(int fd, int attached, const char *name, int persistent) {
    if (persistent && !attached) {
        close_test_fd(fd);
        fd = -1;
        errno = 0;
        int mtu = get_mtu(name);
        if (mtu >= 0) {
            fd = open("/dev/net/tun", O_RDWR | O_NONBLOCK);
            CHECK_CLEANUP(fd >= 0, "open TUN for persistent interface rollback");
            if (fd >= 0) {
                attached = tun_setiff(fd, name, IFF_TUN | IFF_NO_PI, NULL) == 0;
                CHECK_CLEANUP(attached, "reattach owned persistent interface for rollback");
            }
        } else if (errno != ENODEV) {
            CHECK_CLEANUP(0, "query owned persistent interface before rollback");
        }
    }
    if (persistent && attached)
        CHECK_CLEANUP(ioctl(fd, TUNSETPERSIST, 0L) == 0, "clear owned TUN interface persistence");
    close_test_fd(fd);
    check_device_released(name);
}

static void test_attach(void) {
    int fd = open_tun();
    if (fd < 0)
        return;

    char name[IFNAMSIZ] = {0};
    if (create_device(fd, "tstatt0", IFF_TUN | IFF_NO_PI, name, "TUNSETIFF creates a TUN device") != 0) {
        close_test_fd(fd);
        return;
    }
    CHECK(strcmp(name, "tstatt0") == 0, "TUNSETIFF returns the requested name");

    struct ifreq ifr;
    memset(&ifr, 0, sizeof(ifr));
    CHECK_RET(ioctl(fd, TUNGETIFF, &ifr), 0, "TUNGETIFF on an attached file");
    CHECK(strcmp(ifr.ifr_name, "tstatt0") == 0, "TUNGETIFF reports the name");
    CHECK((unsigned short)ifr.ifr_flags == (IFF_TUN | IFF_NO_PI), "TUNGETIFF reports IFF_TUN | IFF_NO_PI");
    CHECK_ERR(tun_setiff(fd, "tstatt1", IFF_TUN | IFF_NO_PI, NULL), EEXIST,
              "a second TUNSETIFF on an attached file");

    int other = open_tun();
    if (other >= 0) {
        CHECK_ERR(tun_setiff(other, "tstatt0", IFF_TUN | IFF_TUN_EXCL | IFF_NO_PI, NULL), EBUSY,
                  "IFF_TUN_EXCL refuses an existing device");
        CHECK_ERR(tun_setiff(other, "tstatt0", IFF_TAP | IFF_NO_PI, NULL), EINVAL,
                  "attaching to a TUN device as TAP");
        CHECK_ERR(tun_setiff(other, "tstatt0", IFF_TUN | IFF_NO_PI, NULL), EBUSY,
                  "a single-queue device takes one file");
        CHECK_ERR(tun_setiff(other, "lo", IFF_TUN | IFF_NO_PI, NULL), EINVAL,
                  "attaching to a device that is not TUN");
        CHECK_ERR(tun_setiff(other, "tstatt2", IFF_NO_PI, NULL), EINVAL, "neither IFF_TUN nor IFF_TAP");
        if (create_device(other, "tstatt2", IFF_TUN | IFF_TAP | IFF_NO_PI, NULL, "IFF_TUN and IFF_TAP together") != 0) {
            close_test_fd(other);
            close_test_fd(fd);
            return;
        }
        memset(&ifr, 0, sizeof(ifr));
        CHECK_RET(ioctl(other, TUNGETIFF, &ifr), 0, "TUNGETIFF after IFF_TUN | IFF_TAP");
        CHECK((ifr.ifr_flags & (IFF_TUN | IFF_TAP)) == IFF_TUN, "IFF_TUN takes precedence over IFF_TAP");
        close_test_fd(other);
    }
    close_test_fd(fd);
}

static void test_unattached(void) {
    int fd = open_tun();
    if (fd < 0)
        return;

    /* Linux answers EBADFD; StarryOS reports EBADF. */
    struct ifreq ifr;
    char buf[64];
    memset(&ifr, 0, sizeof(ifr));
    errno = 0;
    CHECK(ioctl(fd, TUNGETIFF, &ifr) == -1 && (errno == EBADFD || errno == EBADF),
          "TUNGETIFF before TUNSETIFF fails");
    errno = 0;
    CHECK(ioctl(fd, TUNSETPERSIST, 1L) == -1 && (errno == EBADFD || errno == EBADF),
          "TUNSETPERSIST before TUNSETIFF fails");
    errno = 0;
    CHECK(read(fd, buf, sizeof(buf)) == -1 && (errno == EBADFD || errno == EBADF),
          "read before TUNSETIFF fails");
    errno = 0;
    CHECK(write(fd, ipv4_frame, sizeof(ipv4_frame)) == -1 && (errno == EBADFD || errno == EBADF),
          "write before TUNSETIFF fails");

    struct pollfd pfd = {.fd = fd, .events = POLLIN | POLLOUT};
    CHECK(poll(&pfd, 1, 0) == 1 && pfd.revents == POLLERR, "poll before TUNSETIFF reports POLLERR");
    close_test_fd(fd);
}

static void test_names(void) {
    static const char *const invalid[] = {".", "..", "tst/0", "tst 0", "tst:0", "tst%d%d", "tst%s"};
    char msg[64];
    for (size_t i = 0; i < sizeof(invalid) / sizeof(invalid[0]); i++) {
        int fd = open_tun();
        if (fd < 0)
            return;
        snprintf(msg, sizeof(msg), "invalid name \"%s\"", invalid[i]);
        CHECK_ERR(tun_setiff(fd, invalid[i], IFF_TUN | IFF_NO_PI, NULL), EINVAL, msg);
        close_test_fd(fd);
    }

    int tun = open_tun();
    int tap = open_tun();
    int templ = open_tun();
    int full = open_tun();
    char name[IFNAMSIZ] = {0};
    if (tun >= 0) {
        if (create_device(tun, "", IFF_TUN | IFF_NO_PI, name, "TUNSETIFF with an empty TUN name") != 0)
            goto cleanup;
        CHECK(strncmp(name, "tun", 3) == 0 && name[3] >= '0' && name[3] <= '9',
              "an empty TUN name becomes tun<N>");
    }
    if (tap >= 0) {
        if (create_device(tap, "", IFF_TAP | IFF_NO_PI, name, "TUNSETIFF with an empty TAP name") != 0)
            goto cleanup;
        CHECK(strncmp(name, "tap", 3) == 0 && name[3] >= '0' && name[3] <= '9',
              "an empty TAP name becomes tap<N>");
    }
    if (templ >= 0) {
        if (create_device(templ, "tst%dx", IFF_TUN | IFF_NO_PI, name, "TUNSETIFF with a %d template") != 0)
            goto cleanup;
        CHECK(strcmp(name, "tst0x") == 0, "a %d template takes the first free index");
    }
    if (full >= 0) {
        struct ifreq ifr;
        memset(&ifr, 0, sizeof(ifr));
        memcpy(ifr.ifr_name, "tstlongname0123x", IFNAMSIZ);
        ifr.ifr_flags = (short)(IFF_TUN | IFF_NO_PI | IFF_TUN_EXCL);
        int ret = ioctl(full, TUNSETIFF, &ifr);
        CHECK_RET(ret, 0, "TUNSETIFF with a name filling IFNAMSIZ");
        if (ret != 0)
            goto cleanup;
        CHECK(memcmp(ifr.ifr_name, "tstlongname0123", IFNAMSIZ) == 0, "the name stops at IFNAMSIZ - 1 bytes");
    }

cleanup:
    close_test_fd(full);
    close_test_fd(templ);
    close_test_fd(tun);
    close_test_fd(tap);
}

static void check_sysfs_removed(const char *name) {
    char path[96];
    struct stat st;
    snprintf(path, sizeof(path), "/sys/class/net/%s", name);
    CHECK_ERR(lstat(path, &st), ENOENT, "old sysfs class link is gone");
    snprintf(path, sizeof(path), "/sys/devices/virtual/net/%s", name);
    CHECK_ERR(lstat(path, &st), ENOENT, "old sysfs device directory is gone");
}

static int sysfs_value(const char *name, const char *attribute) {
    char path[96], value[32];
    snprintf(path, sizeof(path), "/sys/class/net/%s/%s", name, attribute);
    int fd = open(path, O_RDONLY);
    if (fd < 0)
        return -1;
    ssize_t count = read(fd, value, sizeof(value) - 1);
    close_test_fd(fd);
    if (count <= 0)
        return -1;
    value[count] = 0;
    return atoi(value);
}

static void test_persist(void) {
    int fd = open_tun();
    if (fd < 0)
        return;
    if (create_device(fd, "tstper0", IFF_TUN | IFF_NO_PI, NULL, "create tstper0") != 0) {
        close_test_fd(fd);
        return;
    }
    int attached = 1, persistent = 0;
    int failed_before = __fail;
    int ret = set_mtu("tstper0", 1400);
    CHECK(ret == 0, "mark this tstper0 with MTU 1400");
    if (ret != 0)
        goto release_first;
    int first_index = sysfs_value("tstper0", "ifindex");
    CHECK(first_index > 0, "created TUN appears in sysfs");
    CHECK_RET(sysfs_value("tstper0", "mtu"), 1400, "sysfs exposes the configured MTU");
    persistent = ioctl(fd, TUNSETPERSIST, 1L) == 0;
    CHECK(persistent, "TUNSETPERSIST 1");
    if (!persistent)
        goto release_first;

    struct ifreq ifr = {0};
    CHECK_RET(ioctl(fd, TUNGETIFF, &ifr), 0, "TUNGETIFF on a persistent device");
    CHECK(ifr.ifr_flags & IFF_PERSIST, "TUNGETIFF reports IFF_PERSIST");
    close_test_fd(fd);
    fd = -1;
    attached = 0;
    int mtu = get_mtu("tstper0");
    CHECK(mtu == 1400, "a persistent device outlives its file");
    if (mtu != 1400)
        goto release_first;

    fd = open_tun();
    if (fd >= 0) {
        attached = tun_setiff(fd, "tstper0", IFF_TUN | IFF_NO_PI, NULL) == 0;
        CHECK(attached, "reattach to tstper0");
        if (attached)
            CHECK_RET(get_mtu("tstper0"), 1400, "reattaching finds the same device");
    }

release_first:
    release_persistent_fixture(fd, attached, "tstper0", persistent);
    check_sysfs_removed("tstper0");
    if (__fail != failed_before)
        return;

    fd = open_tun();
    if (fd < 0)
        return;
    if (create_device(fd, "tstper0", IFF_TUN | IFF_NO_PI, NULL, "create tstper0 again") != 0) {
        close_test_fd(fd);
        return;
    }
    CHECK_RET(get_mtu("tstper0"), 1500, "the new device starts at MTU 1500");
    int index = sysfs_value("tstper0", "ifindex");
    CHECK(index > 0 && index != first_index, "recreated TUN has a fresh sysfs identity");
    CHECK_RET(sysfs_value("tstper0", "mtu"), 1500, "recreated TUN has fresh attributes");
    struct ifreq rename_req = ifreq_for("tstper0");
    set_ifname(rename_req.ifr_newname, "tstren0");
    int renamed = ioctl(ctl, SIOCSIFNAME, &rename_req) == 0;
    CHECK(renamed, "rename the new TUN");
    if (renamed) {
        check_sysfs_removed("tstper0");
        CHECK_RET(sysfs_value("tstren0", "ifindex"), index, "rename preserves interface identity");
        CHECK_RET(ioctl(fd, TUNGETIFF, &ifr), 0, "read the renamed device");
        CHECK(strcmp(ifr.ifr_name, "tstren0") == 0, "open file follows the renamed TUN");
    }
    close_test_fd(fd);
    check_device_released(renamed ? "tstren0" : "tstper0");
    check_sysfs_removed("tstren0");

    fd = open_tun();
    if (fd < 0)
        return;
    if (create_device(fd, "tstper1", IFF_TAP | IFF_NO_PI, NULL, "create TAP tstper1") != 0) {
        close_test_fd(fd);
        return;
    }
    int tap_index = sysfs_value("tstper1", "ifindex");
    CHECK(tap_index > 0, "created TAP appears in sysfs");
    close_test_fd(fd);
    check_device_released("tstper1");
    check_sysfs_removed("tstper1");
    if (__cleanup_failure)
        return;
    fd = open_tun();
    if (fd < 0)
        return;
    int created = create_device(fd, "tstper1", IFF_TAP | IFF_NO_PI, NULL, "the name of a removed TAP is free") == 0;
    if (created) {
        int new_index = sysfs_value("tstper1", "ifindex");
        CHECK(new_index > 0 && new_index != tap_index, "recreated TAP has a fresh sysfs identity");
    }
    close_test_fd(fd);
    if (created)
        check_device_released("tstper1");
}

static void test_mtu(void) {
    int fd = open_tun();
    if (fd < 0)
        return;
    if (create_device(fd, "tstmtu0", IFF_TUN | IFF_NO_PI, NULL, "create tstmtu0") != 0) {
        close_test_fd(fd);
        return;
    }
    CHECK_RET(get_mtu("tstmtu0"), 1500, "a TUN device starts at MTU 1500");
    CHECK_RET(set_mtu("tstmtu0", 68), 0, "SIOCSIFMTU 68");
    CHECK_RET(get_mtu("tstmtu0"), 68, "SIOCGIFMTU reads 68 back");
    CHECK_RET(set_mtu("tstmtu0", 1280), 0, "SIOCSIFMTU 1280");
    CHECK_ERR(set_mtu("tstmtu0", 67), EINVAL, "SIOCSIFMTU below 68");
    CHECK_ERR(set_mtu("tstmtu0", -1), EINVAL, "a negative MTU");
    CHECK_RET(get_mtu("tstmtu0"), 1280, "a refused MTU keeps the previous one");
    CHECK_ERR(set_mtu("tstnone0", 1280), ENODEV, "SIOCSIFMTU on a missing device");
    close_test_fd(fd);
}

enum { CAP_SETUID_OK, CAP_ATTACH, CAP_CREATE, CAP_MTU, CAP_FLAGS, CAP_RESULTS };

static void test_net_admin(void) {
    int fd = open_tun();
    if (fd < 0)
        return;
    if (create_device(fd, "tstcap0", IFF_TUN | IFF_NO_PI, NULL, "create tstcap0") != 0) {
        close_test_fd(fd);
        return;
    }
    int persistent = ioctl(fd, TUNSETPERSIST, 1L) == 0;
    CHECK(persistent, "keep tstcap0 for the unprivileged child");
    close_test_fd(fd);
    fd = -1;
    int attached = 0;
    if (!persistent || __cleanup_failure)
        goto cleanup;

    int pipefd[2];
    if (pipe(pipefd) != 0) {
        CHECK(0, "pipe for the unprivileged child");
        goto cleanup;
    }
    pid_t pid = fork();
    if (pid == 0) {
        int failed_before = __fail;
        int result[CAP_RESULTS] = {-1, -1, -1, -1, -1};
        close_test_fd(pipefd[0]);
        if (setuid(1000) == 0) {
            result[CAP_SETUID_OK] = 0;
            int child = open("/dev/net/tun", O_RDWR | O_NONBLOCK);
            if (child >= 0) {
                result[CAP_ATTACH] = tun_setiff(child, "tstcap0", IFF_TUN | IFF_NO_PI, NULL) == 0 ? 0 : errno;
                close_test_fd(child);
            }
            child = open("/dev/net/tun", O_RDWR | O_NONBLOCK);
            if (child >= 0) {
                result[CAP_CREATE] = tun_setiff(child, "tstcap1", IFF_TUN | IFF_NO_PI | IFF_TUN_EXCL, NULL) == 0 ? 0 : errno;
                close_test_fd(child);
            }
            result[CAP_MTU] = set_mtu("tstcap0", 1280) == 0 ? 0 : errno;
            result[CAP_FLAGS] = set_up("tstcap0") == 0 ? 0 : errno;
        }
        (void)!write(pipefd[1], result, sizeof(result));
        close_test_fd(pipefd[1]);
        _exit(__cleanup_failure ? STARRY_TEST_STATUS_CLEANUP_FAILED : __fail > failed_before);
    }
    close_test_fd(pipefd[1]);
    int result[CAP_RESULTS] = {-1, -1, -1, -1, -1};
    ssize_t got = pid > 0 ? read(pipefd[0], result, sizeof(result)) : -1;
    close_test_fd(pipefd[0]);
    if (pid > 0) {
        int status;
        pid_t reaped;
        do {
            reaped = waitpid(pid, &status, 0);
        } while (reaped < 0 && errno == EINTR);
        CHECK_CLEANUP(reaped == pid, "reap the unprivileged child");
        if (reaped == pid && WIFEXITED(status) && WEXITSTATUS(status) == STARRY_TEST_STATUS_CLEANUP_FAILED) {
            errno = 0;
            CHECK_CLEANUP(0, "unprivileged TUN child failed to clean up");
        }
        CHECK(reaped == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0,
              "the unprivileged child closed its descriptors");
    }

    CHECK(got == (ssize_t)sizeof(result) && result[CAP_SETUID_OK] == 0, "the child runs as uid 1000");
    CHECK(result[CAP_ATTACH] == 0, "attaching to an existing device needs no CAP_NET_ADMIN");
    CHECK(result[CAP_CREATE] == EPERM, "creating a device needs CAP_NET_ADMIN");
    CHECK(result[CAP_MTU] == EPERM, "SIOCSIFMTU needs CAP_NET_ADMIN");
    CHECK(result[CAP_FLAGS] == EPERM, "SIOCSIFFLAGS needs CAP_NET_ADMIN");

    if (get_mtu("tstcap0") >= 0)
        fd = open_tun();
    if (fd >= 0) {
        int ret = tun_setiff(fd, "tstcap0", IFF_TUN | IFF_NO_PI, NULL);
        CHECK_RET(ret, 0, "the child's close left tstcap0");
        attached = ret == 0;
    } else {
        CHECK(0, "the child's close left tstcap0");
    }

cleanup:
    release_persistent_fixture(fd, attached, "tstcap0", persistent);
}

static void test_write_checks(void) {
    int fd = open_tun();
    int pi = open_tun();
    int tap = open_tun();
    char buf[64];
    if (fd >= 0) {
        if (create_device(fd, "tstwr0", IFF_TUN | IFF_NO_PI, NULL, "create tstwr0") != 0)
            goto cleanup;
        struct pollfd pfd = {.fd = fd, .events = POLLIN | POLLOUT};
        CHECK_RET(poll(&pfd, 1, 0), 0, "a down TUN device is neither readable nor writable");

        unsigned char bad[sizeof(ipv4_frame)];
        memcpy(bad, ipv4_frame, sizeof(bad));
        bad[0] = 0x55;
        CHECK_ERR(write(fd, bad, sizeof(bad)), EINVAL, "a frame that is neither IPv4 nor IPv6");
        CHECK_ERR(write(fd, ipv4_frame, sizeof(ipv4_frame)), EIO, "a valid frame on a down device");
        CHECK_RET(set_up("tstwr0"), 0, "bring tstwr0 up");
        pfd.revents = 0;
        CHECK(poll(&pfd, 1, 0) == 1 && (pfd.revents & (POLLIN | POLLOUT)) == POLLOUT,
              "an up device with an empty queue is writable only");
        CHECK_RET(write(fd, ipv4_frame, sizeof(ipv4_frame)), sizeof(ipv4_frame), "a valid frame on an up device");
        CHECK_ERR(read(fd, buf, sizeof(buf)), EAGAIN, "reading an empty queue");
    }
    if (pi >= 0) {
        unsigned char framed[TUN_PI_LEN + sizeof(ipv4_frame)] = {0, 0, 0x08, 0x00};
        memcpy(framed + TUN_PI_LEN, ipv4_frame, sizeof(ipv4_frame));
        if (create_device(pi, "tstwr1", IFF_TUN, NULL, "create tstwr1 with packet info") != 0)
            goto cleanup;
        CHECK_ERR(write(pi, framed, TUN_PI_LEN - 1), EINVAL, "a write shorter than struct tun_pi");
        CHECK_RET(set_up("tstwr1"), 0, "bring tstwr1 up");
        CHECK_RET(write(pi, framed, sizeof(framed)), sizeof(framed), "a write with packet info");
    }
    if (tap >= 0) {
        unsigned char eth[14] = {0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0x02, 0x08, 0x06};
        if (create_device(tap, "tstwr2", IFF_TAP | IFF_NO_PI, NULL, "create TAP tstwr2") != 0)
            goto cleanup;
        CHECK_ERR(write(tap, eth, sizeof(eth) - 1), EINVAL, "a TAP frame shorter than an Ethernet header");
        CHECK_ERR(write(tap, eth, sizeof(eth)), EIO, "a TAP frame on a down device");
    }

cleanup:
    close_test_fd(tap);
    close_test_fd(pi);
    close_test_fd(fd);
}

static long long monotonic_millis(void) {
    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC, &now) < 0)
        return -1;
    return (long long)now.tv_sec * 1000 + now.tv_nsec / 1000000;
}

static int poller_is_sleeping(pid_t child) {
    char path[80], content[512];
    snprintf(path, sizeof(path), "/proc/%ld/stat", (long)child);
    int fd = open(path, O_RDONLY);
    if (fd < 0)
        return 0;
    ssize_t length = read(fd, content, sizeof(content) - 1);
    close(fd);
    if (length <= 0)
        return 0;
    content[length] = 0;
    char *end = strrchr(content, ')');
    return end && end[1] == ' ' && end[2] == 'S';
}

static int read_poller_marker(int fd, char expected) {
    struct pollfd event = {.fd = fd, .events = POLLIN};
    char marker;
    return poll(&event, 1, 3000) == 1 && (event.revents & POLLIN) &&
           read(fd, &marker, 1) == 1 && marker == expected;
}

static int poller_is_parked(pid_t child, int completed) {
    struct pollfd event = {.fd = completed, .events = POLLIN};
    long long start = monotonic_millis();
    if (start < 0)
        return 0;
    for (;;) {
        /* Exclude early completion on both sides of the state read. After its
         * entry marker, the child only calls the blocking device poll. */
        event.revents = 0;
        if (poll(&event, 1, 0) != 0)
            return 0;
        int sleeping = poller_is_sleeping(child);
        event.revents = 0;
        if (poll(&event, 1, 0) != 0)
            return 0;
        if (sleeping)
            return 1;
        long long now = monotonic_millis();
        if (now < 0 || now - start >= 3000)
            return 0;
        sched_yield();
    }
}

/* Linux parks every poller on the socket's wait queue whatever it asked for,
 * and bringing the device up raises write space on each queue
 * (tun_device_event on NETDEV_UP), so a writer blocked on a down device wakes
 * right then; no frame has to move first. */
static void test_writer_wakes_on_up(void) {
    int fd = open_tun();
    if (fd < 0)
        return;
    if (create_device(fd, "tstwup0", IFF_TUN | IFF_NO_PI, NULL, "create tstwup0") != 0) {
        close_test_fd(fd);
        return;
    }
    int events[2];
    int pipe_result = pipe(events);
    CHECK_RET(pipe_result, 0, "create the device-poll entry and completion pipe");
    if (pipe_result < 0) {
        close(fd);
        return;
    }
    pid_t child = fork();
    if (child == 0) {
        close(events[0]);
        struct pollfd pfd = {.fd = fd, .events = POLLOUT};
        /* Keep the writer open until exit and perform no other blocking call
         * between the marker and poll, so state S means device contention. */
        int ok = write(events[1], "r", 1) == 1 && poll(&pfd, 1, -1) == 1 &&
                 (pfd.revents & POLLOUT) && write(events[1], "a", 1) == 1;
        _exit(ok ? 0 : 1);
    }
    CHECK(child > 0, "fork the device writer poller");
    if (child < 0) {
        close(events[0]);
        close(events[1]);
        close(fd);
        return;
    }
    close(events[1]);
    int entered = read_poller_marker(events[0], 'r');
    CHECK(entered, "device writer announces its blocking poll");
    int blocked = entered && poller_is_parked(child, events[0]);
    CHECK(blocked, "the device writer actually parks before the interface is brought up");
    int up = blocked ? set_up("tstwup0") : -1;
    CHECK_RET(up, 0, "bring tstwup0 up after its writer is waiting");
    /* Only an actual completion is success. The finite parent-side poll is a
     * failure guard; the device poll has no timer that could mask a lost wake. */
    int completed = blocked && up == 0 && read_poller_marker(events[0], 'a');
    CHECK(completed, "a writer waiting on a down device wakes once it is up");
    if (!completed)
        kill(child, SIGKILL);
    int status = 0;
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0,
          "the device writer acknowledges POLLOUT and exits successfully");
    close(events[0]);
    close_test_fd(fd);
    check_device_released("tstwup0");
}

static void test_tun_queue(void) {
    int fd = open_tun();
    int sock = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(sock >= 0, "open a UDP socket");
    if (fd < 0 || sock < 0) {
        close_test_fd(sock);
        close_test_fd(fd);
        return;
    }
    const in_addr_t net = ipv4(10, 66, 0, 0), mask = ipv4(255, 255, 255, 0), peer = ipv4(10, 66, 0, 2);
    int created = create_device(fd, "tstq0", IFF_TUN | IFF_NO_PI, NULL, "create tstq0") == 0;
    if (!created)
        goto cleanup;
    CHECK_RET(set_addr(SIOCSIFADDR, "tstq0", AF_INET, ipv4(10, 66, 0, 1)), 0, "SIOCSIFADDR 10.66.0.1");
    in_addr_t addr = 1;
    CHECK(get_addr(SIOCGIFNETMASK, "tstq0", &addr) == 0 && addr == ipv4(255, 255, 255, 255),
          "a point-to-point address takes a /32 mask");
    CHECK(get_addr(SIOCGIFDSTADDR, "tstq0", &addr) == 0 && addr == ipv4(10, 66, 0, 1),
          "SIOCGIFDSTADDR reports the local address as the peer");
    CHECK(get_addr(SIOCGIFBRDADDR, "tstq0", &addr) == 0 && addr == 0,
          "a point-to-point address has no broadcast");
    CHECK_ERR(route(SIOCADDRT, "tstq0", AF_INET, net, mask, 0), ENETDOWN, "a route through a down device");
    CHECK_RET(set_up("tstq0"), 0, "bring tstq0 up");
    CHECK_RET(route(SIOCADDRT, "tstq0", AF_INET, net, mask, 0), 0, "SIOCADDRT 10.66.0.0/24 dev tstq0");

    unsigned char buf[2048];
    CHECK_RET(send_udp(sock, peer, "one", 3), 0, "send a datagram through tstq0");
    CHECK_RET(send_udp(sock, peer, "second", 6), 0, "send a second datagram");
    CHECK(readable(fd, 2000), "the routed datagram is queued on tstq0");
    CHECK_RET(read(fd, buf, 0), 0, "a zero-length read");
    CHECK(readable(fd, 0), "a zero-length read leaves the frame queued");
    CHECK_RET(read(fd, buf, sizeof(buf)), UDP_HEADERS_LEN + 3, "one read returns one frame");
    CHECK(buf[0] == 0x45 && buf[9] == IPPROTO_UDP && memcmp(buf + UDP_HEADERS_LEN, "one", 3) == 0,
          "the first frame carries the first datagram");
    CHECK(readable(fd, 2000), "the second datagram is queued");
    CHECK_RET(read(fd, buf, sizeof(buf)), UDP_HEADERS_LEN + 6, "the next read returns the next frame");
    CHECK(memcmp(buf + UDP_HEADERS_LEN, "second", 6) == 0, "the second frame carries the second datagram");

    CHECK_RET(send_udp(sock, peer, "truncated", 9), 0, "send a datagram for a short read");
    CHECK(readable(fd, 2000), "the datagram for the short read is queued");
    CHECK_RET(read(fd, buf, 10), 10, "a short read returns the head of the frame");
    CHECK_ERR(read(fd, buf, sizeof(buf)), EAGAIN, "the rest of a truncated frame is dropped");

    int removed = route(SIOCDELRT, "tstq0", AF_INET, net, mask, 0) == 0;
    CHECK_CLEANUP(removed, "delete owned 10.66.0.0/24 route on tstq0");
    if (!removed)
        goto cleanup;
    CHECK_ERR(route(SIOCDELRT, "tstq0", AF_INET, net, mask, 0), ESRCH, "deleting a missing route");
    CHECK_ERR(route(SIOCADDRT, "tstq0", AF_INET6, net, mask, 0), EAFNOSUPPORT,
              "a route whose destination is not AF_INET");
    CHECK_ERR(route(SIOCADDRT, "tstq0", AF_INET, net, ipv4(255, 0, 255, 0), 0), EINVAL,
              "a non-contiguous genmask");
    CHECK_ERR(route(SIOCADDRT, "tstq0", AF_INET, peer, mask, 0), EINVAL,
              "a destination with host bits outside the genmask");
    CHECK_ERR(route(SIOCADDRT, "tstq0", AF_INET, net, mask, RTF_GATEWAY), EINVAL,
              "RTF_GATEWAY without a gateway");
    CHECK_ERR(route(SIOCADDRT, "tstnone0", AF_INET, net, mask, 0), ENODEV, "a route through a missing device");

cleanup:
    close_test_fd(sock);
    close_test_fd(fd);
    if (created)
        check_device_released("tstq0");
}

static void test_tun_packet_info(void) {
    int fd = open_tun();
    int sock = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(sock >= 0, "open a UDP socket");
    if (fd < 0 || sock < 0) {
        close_test_fd(sock);
        close_test_fd(fd);
        return;
    }
    const in_addr_t peer = ipv4(10, 67, 0, 2);
    int created = create_device(fd, "tstpi0", IFF_TUN, NULL, "create tstpi0 with packet info") == 0;
    if (!created)
        goto cleanup;
    CHECK_RET(set_addr(SIOCSIFADDR, "tstpi0", AF_INET, ipv4(10, 67, 0, 1)), 0, "SIOCSIFADDR 10.67.0.1");
    CHECK_RET(set_up("tstpi0"), 0, "bring tstpi0 up");
    CHECK_RET(route(SIOCADDRT, "tstpi0", AF_INET, ipv4(10, 67, 0, 0), ipv4(255, 255, 255, 0), 0), 0,
              "SIOCADDRT 10.67.0.0/24 dev tstpi0");

    char payload[50];
    unsigned char buf[2048];
    uint16_t flags;
    memset(payload, 'p', sizeof(payload));

    CHECK_RET(send_udp(sock, peer, payload, sizeof(payload)), 0, "send a datagram through tstpi0");
    CHECK(readable(fd, 2000), "the datagram is queued on tstpi0");
    CHECK_ERR(read(fd, buf, TUN_PI_LEN - 1), EINVAL, "a read shorter than struct tun_pi");
    CHECK_ERR(read(fd, buf, sizeof(buf)), EAGAIN, "the refused read consumed the frame");

    CHECK_RET(send_udp(sock, peer, payload, sizeof(payload)), 0, "send a datagram for a short read");
    CHECK(readable(fd, 2000), "the datagram for the short read is queued");
    CHECK_RET(read(fd, buf, TUN_PI_LEN + 15), TUN_PI_LEN + 15, "a short read with packet info");
    memcpy(&flags, buf, sizeof(flags));
    CHECK(flags == TUN_PKT_STRIP && buf[2] == 0x08 && buf[3] == 0x00,
          "a truncated frame carries TUN_PKT_STRIP and ETH_P_IP");

    CHECK_RET(send_udp(sock, peer, payload, sizeof(payload)), 0, "send a datagram for a whole read");
    CHECK(readable(fd, 2000), "the datagram for the whole read is queued");
    CHECK_RET(read(fd, buf, sizeof(buf)), TUN_PI_LEN + UDP_HEADERS_LEN + sizeof(payload),
              "a whole read returns packet info and the frame");
    memcpy(&flags, buf, sizeof(flags));
    CHECK(flags == 0 && buf[2] == 0x08 && buf[3] == 0x00 && buf[TUN_PI_LEN] == 0x45,
          "a whole frame carries clean packet info");

cleanup:
    close_test_fd(sock);
    close_test_fd(fd);
    if (created)
        check_device_released("tstpi0");
}

static void arp_request(unsigned char *frame, const unsigned char *dst, const unsigned char *target_ip) {
    static const unsigned char peer_ip[4] = {192, 168, 77, 2};
    memset(frame, 0, ARP_FRAME_LEN);
    memcpy(frame, dst, 6);
    memcpy(frame + 6, peer_mac, 6);
    frame[12] = 0x08;
    frame[13] = 0x06;
    frame[15] = 1;
    frame[16] = 0x08;
    frame[18] = 6;
    frame[19] = 4;
    frame[21] = 1;
    memcpy(frame + 22, peer_mac, 6);
    memcpy(frame + 28, peer_ip, 4);
    memcpy(frame + 38, target_ip, 4);
}

static int read_arp_reply(int fd, const unsigned char *mac, const unsigned char *ip) {
    unsigned char reply[128];
    if (!readable(fd, 2000))
        return 0;
    ssize_t n = read(fd, reply, sizeof(reply));
    return n >= ARP_FRAME_LEN && memcmp(reply, peer_mac, 6) == 0 && reply[12] == 0x08 && reply[13] == 0x06 &&
           reply[21] == 2 && memcmp(reply + 22, mac, 6) == 0 && memcmp(reply + 28, ip, 4) == 0;
}

static void test_tap_arp(void) {
    int fd = open_tun();
    if (fd < 0)
        return;
    if (create_device(fd, "tstarp0", IFF_TAP | IFF_NO_PI, NULL, "create TAP tstarp0") != 0) {
        close_test_fd(fd);
        return;
    }

    struct ifreq ifr = ifreq_for("tstarp0");
    unsigned char mac[6];
    CHECK_RET(ioctl(ctl, SIOCGIFHWADDR, &ifr), 0, "SIOCGIFHWADDR on tstarp0");
    memcpy(mac, ifr.ifr_hwaddr.sa_data, sizeof(mac));
    CHECK(ifr.ifr_hwaddr.sa_family == ARPHRD_ETHER && (mac[0] & 0x03) == 0x02,
          "a TAP device has a locally administered unicast MAC");

    in_addr_t addr = 0;
    CHECK_RET(set_addr(SIOCSIFADDR, "tstarp0", AF_INET, ipv4(192, 168, 77, 1)), 0, "SIOCSIFADDR 192.168.77.1");
    CHECK(get_addr(SIOCGIFNETMASK, "tstarp0", &addr) == 0 && addr == ipv4(255, 255, 255, 0),
          "a class C address takes a /24 mask");
    CHECK(get_addr(SIOCGIFBRDADDR, "tstarp0", &addr) == 0 && addr == ipv4(192, 168, 77, 255),
          "a broadcast device derives the broadcast address");
    CHECK_RET(set_up("tstarp0"), 0, "bring tstarp0 up");

    static const unsigned char ip[4] = {192, 168, 77, 1};
    static const unsigned char other[6] = {0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0x03};
    static const unsigned char broadcast[6] = {0xff, 0xff, 0xff, 0xff, 0xff, 0xff};
    unsigned char frame[ARP_FRAME_LEN];

    arp_request(frame, other, ip);
    CHECK_RET(write(fd, frame, sizeof(frame)), sizeof(frame), "inject an ARP request for another host");
    CHECK(!readable(fd, 500), "a frame for another unicast address is not answered");
    arp_request(frame, mac, ip);
    CHECK_RET(write(fd, frame, sizeof(frame)), sizeof(frame), "inject an ARP request to the device MAC");
    CHECK(read_arp_reply(fd, mac, ip), "an ARP request to the device MAC is answered");
    arp_request(frame, broadcast, ip);
    CHECK_RET(write(fd, frame, sizeof(frame)), sizeof(frame), "inject a broadcast ARP request");
    CHECK(read_arp_reply(fd, mac, ip), "a broadcast ARP request is answered");
    close_test_fd(fd);
}

static void test_classful_addr(void) {
    int fd = open_tun();
    if (fd < 0)
        return;
    if (create_device(fd, "tstcls0", IFF_TAP | IFF_NO_PI, NULL, "create TAP tstcls0") != 0) {
        close_test_fd(fd);
        return;
    }

    in_addr_t addr = 0;
    CHECK_ERR(get_addr(SIOCGIFADDR, "tstcls0", &addr), EADDRNOTAVAIL, "SIOCGIFADDR without an address");
    CHECK_ERR(set_addr(SIOCSIFNETMASK, "tstcls0", AF_INET, ipv4(255, 255, 255, 0)), EADDRNOTAVAIL,
              "SIOCSIFNETMASK without an address");
    CHECK_ERR(set_addr(SIOCSIFADDR, "tstcls0", AF_INET6, ipv4(10, 1, 2, 3)), EINVAL,
              "SIOCSIFADDR with a family other than AF_INET");
    CHECK_ERR(set_addr(SIOCSIFADDR, "tstnone0", AF_INET, ipv4(10, 1, 2, 3)), ENODEV,
              "SIOCSIFADDR on a missing device");
    CHECK_ERR(set_addr(SIOCSIFADDR, "tstcls0", AF_INET, ipv4(224, 0, 0, 5)), EINVAL, "a class D address");

    CHECK_RET(set_addr(SIOCSIFADDR, "tstcls0", AF_INET, ipv4(10, 1, 2, 3)), 0, "SIOCSIFADDR 10.1.2.3");
    CHECK(get_addr(SIOCGIFNETMASK, "tstcls0", &addr) == 0 && addr == ipv4(255, 0, 0, 0),
          "a class A address takes a /8 mask");
    CHECK_RET(set_addr(SIOCSIFADDR, "tstcls0", AF_INET, ipv4(172, 16, 1, 1)), 0, "SIOCSIFADDR 172.16.1.1");
    CHECK(get_addr(SIOCGIFADDR, "tstcls0", &addr) == 0 && addr == ipv4(172, 16, 1, 1),
          "SIOCSIFADDR replaces the address");
    CHECK(get_addr(SIOCGIFNETMASK, "tstcls0", &addr) == 0 && addr == ipv4(255, 255, 0, 0),
          "a class B address takes a /16 mask");

    CHECK_ERR(set_addr(SIOCSIFNETMASK, "tstcls0", AF_INET, ipv4(255, 255, 0, 255)), EINVAL,
              "a non-contiguous netmask");
    CHECK_RET(set_addr(SIOCSIFNETMASK, "tstcls0", AF_INET, ipv4(255, 255, 255, 0)), 0, "SIOCSIFNETMASK /24");
    CHECK(get_addr(SIOCGIFNETMASK, "tstcls0", &addr) == 0 && addr == ipv4(255, 255, 255, 0),
          "SIOCSIFNETMASK changes the prefix");

    CHECK_RET(set_addr(SIOCSIFADDR, "tstcls0", AF_INET, 0), 0, "SIOCSIFADDR 0.0.0.0");
    CHECK_ERR(get_addr(SIOCGIFADDR, "tstcls0", &addr), EADDRNOTAVAIL, "0.0.0.0 removes the address");
    close_test_fd(fd);
}

#define NLMSG_ALIGNTO_NL 4U
#define NLMSG_ALIGN_NL(len) (((len) + NLMSG_ALIGNTO_NL - 1) & ~(NLMSG_ALIGNTO_NL - 1))
#define NL_ROUTE 0
#define NL_REQUEST_DUMP 0x301
#define NL_DONE 3
#define NL_ERROR 2
#define RTM_NEWLINK_NL 16
#define RTM_GETLINK_NL 18
#define RTM_NEWADDR_NL 20
#define RTM_GETADDR_NL 22
#define IFLA_BROADCAST_NL 2
#define IFLA_IFNAME_NL 3
#define IFA_LABEL_NL 3
#define IFA_BROADCAST_NL 4

struct nlmsghdr_nl {
    uint32_t len;
    uint16_t type;
    uint16_t flags;
    uint32_t seq;
    uint32_t pid;
};
struct ifinfomsg_nl {
    unsigned char family;
    unsigned char pad;
    uint16_t type;
    int32_t index;
    uint32_t flags;
    uint32_t change;
};
struct ifaddrmsg_nl {
    unsigned char family;
    unsigned char prefixlen;
    unsigned char flags;
    unsigned char scope;
    uint32_t index;
};
struct rtattr_nl {
    uint16_t len;
    uint16_t type;
};

struct nl_entry {
    int found;
    uint16_t type;
    uint32_t flags;
    int has_broadcast;
    unsigned char broadcast[6];
};

/* Dumps links (RTM_GETLINK) or IPv4 addresses (RTM_GETADDR) and records the
 * entry named `name`. */
static int nl_lookup(uint16_t request, const char *name, struct nl_entry *entry) {
    static unsigned char buf[32768];
    int nl = socket(AF_NETLINK, SOCK_RAW, NL_ROUTE);
    if (nl < 0)
        return -1;
    struct {
        struct nlmsghdr_nl hdr;
        unsigned char family;
    } req;
    memset(&req, 0, sizeof(req));
    req.hdr.len = sizeof(req);
    req.hdr.type = request;
    req.hdr.flags = NL_REQUEST_DUMP;
    req.hdr.seq = 1;
    req.family = request == RTM_GETADDR_NL ? AF_INET : AF_UNSPEC;
    memset(entry, 0, sizeof(*entry));
    if (send(nl, &req, sizeof(req), 0) != (ssize_t)sizeof(req)) {
        close_test_fd(nl);
        return -1;
    }

    size_t header = request == RTM_GETADDR_NL ? sizeof(struct ifaddrmsg_nl) : sizeof(struct ifinfomsg_nl);
    for (;;) {
        ssize_t n = recv(nl, buf, sizeof(buf), 0);
        if (n <= 0) {
            close_test_fd(nl);
            return -1;
        }
        size_t off = 0;
        while (off + sizeof(struct nlmsghdr_nl) <= (size_t)n) {
            struct nlmsghdr_nl hdr;
            memcpy(&hdr, buf + off, sizeof(hdr));
            if (hdr.len < sizeof(hdr) || off + hdr.len > (size_t)n)
                break;
            if (hdr.type == NL_DONE || hdr.type == NL_ERROR) {
                close_test_fd(nl);
                return hdr.type == NL_DONE ? 0 : -1;
            }
            unsigned char *body = buf + off + sizeof(hdr);
            size_t attr = NLMSG_ALIGN_NL(header);
            const char *label = NULL;
            int has_broadcast = 0;
            unsigned char broadcast[6] = {0};
            while (attr + sizeof(struct rtattr_nl) <= hdr.len - sizeof(hdr)) {
                struct rtattr_nl rta;
                memcpy(&rta, body + attr, sizeof(rta));
                if (rta.len < sizeof(rta) || attr + rta.len > hdr.len - sizeof(hdr))
                    break;
                unsigned char *data = body + attr + sizeof(rta);
                size_t data_len = rta.len - sizeof(rta);
                if (rta.type == (request == RTM_GETADDR_NL ? IFA_LABEL_NL : IFLA_IFNAME_NL))
                    label = (const char *)data;
                if (rta.type == (request == RTM_GETADDR_NL ? IFA_BROADCAST_NL : IFLA_BROADCAST_NL)) {
                    has_broadcast = 1;
                    memcpy(broadcast, data, data_len < sizeof(broadcast) ? data_len : sizeof(broadcast));
                }
                attr += NLMSG_ALIGN_NL(rta.len);
            }
            if (label && strcmp(label, name) == 0 &&
                hdr.type == (request == RTM_GETADDR_NL ? RTM_NEWADDR_NL : RTM_NEWLINK_NL)) {
                entry->found = 1;
                entry->has_broadcast = has_broadcast;
                memcpy(entry->broadcast, broadcast, sizeof(broadcast));
                if (request == RTM_GETLINK_NL) {
                    struct ifinfomsg_nl info;
                    memcpy(&info, body, sizeof(info));
                    entry->type = info.type;
                    entry->flags = info.flags;
                }
            }
            off += NLMSG_ALIGN_NL(hdr.len);
        }
    }
}

static void test_rtnetlink(void) {
    int tap = open_tun();
    int tun = open_tun();
    if (tap < 0 || tun < 0) {
        close_test_fd(tun);
        close_test_fd(tap);
        return;
    }
    if (create_device(tap, "tstnl0", IFF_TAP | IFF_NO_PI, NULL, "create TAP tstnl0") != 0)
        goto cleanup;
    if (create_device(tun, "tstnl1", IFF_TUN | IFF_NO_PI, NULL, "create TUN tstnl1") != 0)
        goto cleanup;
    CHECK_RET(set_addr(SIOCSIFADDR, "tstnl0", AF_INET, ipv4(192, 168, 78, 1)), 0, "SIOCSIFADDR on tstnl0");
    CHECK_RET(set_addr(SIOCSIFADDR, "tstnl1", AF_INET, ipv4(10, 68, 0, 1)), 0, "SIOCSIFADDR on tstnl1");

    static const unsigned char all_ones[6] = {0xff, 0xff, 0xff, 0xff, 0xff, 0xff};
    struct nl_entry entry;
    CHECK(nl_lookup(RTM_GETLINK_NL, "tstnl0", &entry) == 0 && entry.found, "RTM_GETLINK lists the TAP device");
    CHECK(entry.type == ARPHRD_ETHER && (entry.flags & IFF_BROADCAST), "a TAP link is broadcast Ethernet");
    CHECK(entry.has_broadcast && memcmp(entry.broadcast, all_ones, 6) == 0,
          "a TAP link reports the Ethernet broadcast address");
    CHECK(nl_lookup(RTM_GETLINK_NL, "tstnl1", &entry) == 0 && entry.found, "RTM_GETLINK lists the TUN device");
    CHECK(entry.type == ARPHRD_NONE && (entry.flags & (IFF_POINTOPOINT | IFF_NOARP)) == (IFF_POINTOPOINT | IFF_NOARP),
          "a TUN link is point-to-point without ARP");
    CHECK(!entry.has_broadcast, "a TUN link has no link-layer broadcast");
    CHECK(nl_lookup(RTM_GETADDR_NL, "tstnl0", &entry) == 0 && entry.found && entry.has_broadcast,
          "the TAP address carries IFA_BROADCAST");
    CHECK(nl_lookup(RTM_GETADDR_NL, "tstnl1", &entry) == 0 && entry.found && !entry.has_broadcast,
          "the point-to-point address carries no IFA_BROADCAST");

cleanup:
    close_test_fd(tun);
    close_test_fd(tap);
}

#define RACE_THREADS 4

struct race_start {
    pthread_mutex_t lock;
    pthread_cond_t ready;
    pthread_barrier_t barrier;
    int released;
    int abort;
};

struct race_arg {
    int fd;
    struct race_start *start;
    int ret;
    int err;
};

static void *race_setiff(void *p) {
    struct race_arg *arg = p;
    struct race_start *start = arg->start;
    pthread_mutex_lock(&start->lock);
    while (!start->released)
        pthread_cond_wait(&start->ready, &start->lock);
    int abort = start->abort;
    pthread_mutex_unlock(&start->lock);
    if (abort)
        return NULL;
    pthread_barrier_wait(&start->barrier);
    errno = 0;
    /* Exclusivity applies to the device name, not the attachment already
     * established on this shared descriptor by the winning thread. */
    arg->ret = tun_setiff(arg->fd, "tstrace0", IFF_TUN | IFF_NO_PI | IFF_TUN_EXCL, NULL);
    arg->err = errno;
    return NULL;
}

static void test_setiff_race(void) {
    int fd = open_tun();
    if (fd < 0)
        return;
    static struct race_start start = {
        .lock = PTHREAD_MUTEX_INITIALIZER,
        .ready = PTHREAD_COND_INITIALIZER,
    };
    pthread_t threads[RACE_THREADS];
    static struct race_arg args[RACE_THREADS];
    int spawned = 0;
    int winners = 0, exists = 0;
    int barrier_result = pthread_barrier_init(&start.barrier, NULL, RACE_THREADS);
    CHECK_RET(barrier_result, 0, "initialize the TUNSETIFF race barrier");
    if (barrier_result != 0)
        goto cleanup;
    for (; spawned < RACE_THREADS; spawned++) {
        args[spawned] = (struct race_arg){.fd = fd, .start = &start, .ret = -2};
        if (pthread_create(&threads[spawned], NULL, race_setiff, &args[spawned]) != 0)
            break;
    }
    CHECK(spawned == RACE_THREADS, "spawn the TUNSETIFF racers");
    pthread_mutex_lock(&start.lock);
    start.abort = spawned != RACE_THREADS;
    start.released = 1;
    pthread_cond_broadcast(&start.ready);
    pthread_mutex_unlock(&start.lock);
    int all_joined = 1;
    for (int i = 0; i < spawned; i++) {
        int joined = pthread_join(threads[i], NULL);
        check_thread_cleanup(joined, "join a TUNSETIFF racer");
        if (joined != 0) {
            all_joined = 0;
            continue;
        }
        winners += args[i].ret == 0;
        exists += args[i].ret == -1 && args[i].err == EEXIST;
    }
    /* On join failure a racer might still use the barrier, argument or fd.
     * Stop running scenarios and let process exit reclaim these resources. */
    if (!all_joined)
        return;
    check_thread_cleanup(pthread_barrier_destroy(&start.barrier), "destroy the TUNSETIFF race barrier");
    if (spawned == RACE_THREADS) {
        CHECK(winners == 1 && exists == RACE_THREADS - 1,
              "concurrent TUNSETIFF on one file attaches once and answers EEXIST to the rest");
    }

cleanup:
    check_thread_cleanup(pthread_cond_destroy(&start.ready), "destroy the TUNSETIFF start condition");
    check_thread_cleanup(pthread_mutex_destroy(&start.lock), "destroy the TUNSETIFF start lock");
    close_test_fd(fd);
    if (winners > 0)
        check_device_released("tstrace0");
}

static void test_tun_mtu_egress(void) {
    int fd = open_tun();
    int sock = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(sock >= 0, "open a UDP socket");
    if (fd < 0 || sock < 0) {
        close_test_fd(sock);
        close_test_fd(fd);
        return;
    }
    const in_addr_t peer = ipv4(10, 69, 0, 2);
    int created = create_device(fd, "tstmtu1", IFF_TUN | IFF_NO_PI, NULL, "create tstmtu1") == 0;
    if (!created)
        goto cleanup;
    CHECK_RET(set_addr(SIOCSIFADDR, "tstmtu1", AF_INET, ipv4(10, 69, 0, 1)), 0, "SIOCSIFADDR 10.69.0.1");
    CHECK_RET(set_mtu("tstmtu1", 1280), 0, "SIOCSIFMTU 1280 on tstmtu1");
    CHECK_RET(set_up("tstmtu1"), 0, "bring tstmtu1 up");
    CHECK_RET(route(SIOCADDRT, "tstmtu1", AF_INET, ipv4(10, 69, 0, 0), ipv4(255, 255, 255, 0), 0), 0,
              "SIOCADDRT 10.69.0.0/24 dev tstmtu1");

    static char payload[1400];
    unsigned char buf[2048];
    ssize_t longest = 0;
    memset(payload, 'm', sizeof(payload));
    /* Linux fragments a larger datagram to the device MTU and StarryOS drops it
     * at the device, so only the frame length is common ground. */
    CHECK_RET(send_udp(sock, peer, payload, sizeof(payload)), 0, "send a datagram above the MTU");
    while (readable(fd, 500)) {
        ssize_t n = read(fd, buf, sizeof(buf));
        if (n <= 0)
            break;
        if (n > longest)
            longest = n;
    }
    CHECK(longest <= 1280, "no frame read from the device exceeds its MTU");
    CHECK_RET(send_udp(sock, peer, payload, 1000), 0, "send a datagram within the MTU");
    CHECK(readable(fd, 2000), "the datagram within the MTU is queued");
    CHECK_RET(read(fd, buf, sizeof(buf)), UDP_HEADERS_LEN + 1000, "a datagram within the MTU arrives whole");

cleanup:
    close_test_fd(sock);
    close_test_fd(fd);
    if (created)
        check_device_released("tstmtu1");
}


static void test_open_description_lifetime(void) {
    int fd = open_tun();
    if (fd < 0)
        return;
    CHECK_RET(tun_setiff(fd, "tstofd0", IFF_TUN | IFF_NO_PI, NULL), 0,
              "attach the original open description");
    int duplicate = dup(fd);
    CHECK(duplicate >= 0, "duplicate the TUN open description");
    struct ifreq ifr;
    memset(&ifr, 0, sizeof(ifr));
    CHECK_RET(ioctl(duplicate, TUNGETIFF, &ifr), 0, "dup shares the attached queue");
    CHECK(strcmp(ifr.ifr_name, "tstofd0") == 0, "dup preserves the attached interface");

    char path[64];
    snprintf(path, sizeof(path), "/proc/self/fd/%d", fd);
    int reopened = open(path, O_RDWR | O_NONBLOCK);
    CHECK(reopened >= 0, "reopen the same device inode through procfs");
    if (reopened >= 0) {
        errno = 0;
        CHECK(ioctl(reopened, TUNGETIFF, &ifr) == -1 && (errno == EBADFD || errno == EBADF),
              "a new open of the same inode starts unattached");
        CHECK_RET(tun_setiff(reopened, "tstofd1", IFF_TUN | IFF_NO_PI, NULL), 0,
                  "the reopened inode owns an independent queue");
    }
    close(fd);
    memset(&ifr, 0, sizeof(ifr));
    CHECK_RET(ioctl(duplicate, TUNGETIFF, &ifr), 0,
              "the queue survives while a duplicated description remains");
    close(duplicate);
    errno = 0;
    CHECK(get_mtu("tstofd0") == -1 && errno == ENODEV,
          "the last duplicate closes only its own interface");
    if (reopened >= 0) {
        memset(&ifr, 0, sizeof(ifr));
        CHECK_RET(ioctl(reopened, TUNGETIFF, &ifr), 0,
                  "closing the original description preserves the reopened queue");
        CHECK(strcmp(ifr.ifr_name, "tstofd1") == 0,
              "the reopened description retains its own interface");
        close(reopened);
    }
}

int main(void) {
    setbuf(stdout, NULL);
    TEST_START("tun-tap-abi");
    char original_ipv6 = '\0';
    int read_result = read_ipv6_default(&original_ipv6);
    if (read_result < 0) {
        CHECK(0, "save original IPv6 sysctl");
        TEST_DONE();
    }
    if (read_result > 0)
        printf("  INFO | IPv6 sysctl is absent; no global setting changed\n");
    if (original_ipv6 == '0' && write_ipv6_default('1', "disable IPv6 by default", 0) != 0)
        goto restore_ipv6;

    ctl = socket(AF_INET, SOCK_DGRAM, 0);
    CHECK(ctl >= 0, "open the AF_INET control socket");
    if (ctl < 0)
        goto restore_ipv6;

    test_open_description_lifetime();
    test_attach();
    if (__cleanup_failure)
        goto close_control;
    test_unattached();
    if (__cleanup_failure)
        goto close_control;
    test_names();
    if (__cleanup_failure)
        goto close_control;
    test_persist();
    if (__cleanup_failure)
        goto close_control;
    test_mtu();
    if (__cleanup_failure)
        goto close_control;
    test_net_admin();
    if (__cleanup_failure)
        goto close_control;
    test_write_checks();
    if (__cleanup_failure)
        goto close_control;
    test_writer_wakes_on_up();
    if (__cleanup_failure)
        goto close_control;
    test_tun_queue();
    if (__cleanup_failure)
        goto close_control;
    test_tun_mtu_egress();
    if (__cleanup_failure)
        goto close_control;
    test_tun_packet_info();
    if (__cleanup_failure)
        goto close_control;
    test_tap_arp();
    if (__cleanup_failure)
        goto close_control;
    test_classful_addr();
    if (__cleanup_failure)
        goto close_control;
    test_rtnetlink();
    if (__cleanup_failure)
        goto close_control;
    test_setiff_race();

close_control:
    /* A failed join leaves socket ownership with the worker until exit. */
    if (!writer_may_use_ctl)
        CHECK_CLEANUP(close(ctl) == 0, "close the AF_INET control socket");
restore_ipv6:
    if (original_ipv6 == '0') {
        write_ipv6_default(original_ipv6, "restore original IPv6 sysctl", 1);
        char restored;
        errno = 0;
        int readback = read_ipv6_default(&restored);
        if (readback == 0)
            errno = 0;
        CHECK_CLEANUP(readback == 0 && restored == original_ipv6,
              "read back original IPv6 sysctl");
    }
    TEST_DONE();
}
