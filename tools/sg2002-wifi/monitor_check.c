// Exercise StarryOS's dedicated receive-only monitor on a test station.
// Only aggregate counts leave the process. Start with mon0 down.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <net/if.h>
#include <netpacket/packet.h>
#include <poll.h>
#include <stdio.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/ioctl.h>
#include <sys/select.h>
#include <sys/syscall.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef PACKET_STATISTICS
#define PACKET_STATISTICS 6
#endif

#define CHECK(condition) do {                                                \
    if (!(condition)) {                                                      \
        fprintf(stderr, "MON_FAIL line=%d errno=%d\n", __LINE__, errno);     \
        goto out;                                                            \
    }                                                                        \
} while (0)

static int socket_error(int fd, int expected) {
    int value = -1;
    socklen_t size = sizeof(value);
    return getsockopt(fd, SOL_SOCKET, SO_ERROR, &value, &size) == 0 &&
           size == sizeof(value) && value == expected;
}

static int error_ready(int fd, int expected) {
    struct pollfd p = {.fd = fd, .events = 0};
    return poll(&p, 1, 0) == expected && p.revents == (expected ? POLLERR : 0);
}

// Inspect a pending socket error without consuming it, including when the
// caller did not explicitly ask for error events.
static int check_waiters(int fd) {
    if (fd < 0 || fd >= FD_SETSIZE) return -1;
    fd_set reads;
    FD_ZERO(&reads);
    FD_SET(fd, &reads);
    struct timespec now = {0};
    if (pselect(fd + 1, &reads, NULL, NULL, &now, NULL) != 1 || !FD_ISSET(fd, &reads))
        return -1;
    int ep = epoll_create1(EPOLL_CLOEXEC);
    if (ep < 0) return -1;
    int rc = -1;
    struct epoll_event watch = {.events = EPOLLIN, .data.fd = fd}, event = {0};
    CHECK(epoll_ctl(ep, EPOLL_CTL_ADD, fd, &watch) == 0);
    CHECK(epoll_pwait(ep, &event, 1, 0, NULL) == 1);
    CHECK(event.data.fd == fd && event.events == EPOLLERR);
#if defined(__aarch64__) && !defined(SYS_epoll_pwait2)
    // Older AArch64 musl headers predate the Linux 5.11 syscall.
#define SYS_epoll_pwait2 441
#endif
#ifdef SYS_epoll_pwait2
    CHECK(syscall(SYS_epoll_pwait2, ep, &event, 1, &now, NULL, 8) == 1);
    CHECK(event.data.fd == fd && event.events == EPOLLERR);
#endif
    rc = 0;
out:
    close(ep);
    return rc;
}

static int check_access(int control, struct ifreq link) {
    pid_t child = fork();
    if (child < 0) return -1;
    if (child == 0) {
        if (setuid(65534)) _exit(1);
        link.ifr_flags |= IFF_UP;
        if (ioctl(control, SIOCSIFFLAGS, &link) != -1 || errno != EPERM) _exit(2);
        if (socket(AF_PACKET, SOCK_RAW, htons(3)) != -1 || errno != EPERM) _exit(3);
        _exit(0);
    }
    int status;
    return waitpid(child, &status, 0) == child && WIFEXITED(status) && !WEXITSTATUS(status)
        ? 0 : -1;
}

static int check_copy(int fd, const unsigned char *expected, ssize_t len) {
    pid_t child = fork();
    if (child < 0) return -1;
    if (!child) {
        unsigned char copy[4096];
        struct pollfd p = { .fd = fd, .events = POLLIN };
        if (poll(&p, 1, 2000) != 1) _exit(1);
        if (recvfrom(fd, NULL, 0, MSG_PEEK | MSG_TRUNC, NULL, NULL) != len) _exit(2);
        struct iovec prefix[2] = {{copy, 3}, {copy + 3, 5}};
        struct mmsghdr entry = {.msg_hdr = {.msg_iov = prefix, .msg_iovlen = 2}};
        if (recvmsg(fd, &entry.msg_hdr, MSG_PEEK) != 8 ||
            !(entry.msg_hdr.msg_flags & MSG_TRUNC) || memcmp(copy, expected, 8)) _exit(3);
        entry.msg_hdr.msg_flags = 0;
        memset(copy, 0, 8);
        if (recvmmsg(fd, &entry, 1, MSG_PEEK | MSG_TRUNC, NULL) != 1 ||
            entry.msg_len != (unsigned)len || !(entry.msg_hdr.msg_flags & MSG_TRUNC) ||
            memcmp(copy, expected, 8)) _exit(4);
        if (recv(fd, copy, sizeof(copy), 0) != len || memcmp(copy, expected, len)) _exit(5);
        _exit(0);
    }
    int status;
    return waitpid(child, &status, 0) == child && WIFEXITED(status) && !WEXITSTATUS(status)
        ? 0 : -1;
}

static int stats(int fd, unsigned int counters[2]) {
    socklen_t size = 2 * sizeof(*counters);
    return getsockopt(fd, SOL_PACKET, PACKET_STATISTICS, counters, &size) == 0
        && size == 2 * sizeof(*counters) ? 0 : -1;
}

static int sample(int fd, int second, int index, const char *ssid, int stress) {
    unsigned char frame[4096];
    int beacons = 0, data = 0;
    size_t bytes = 0;
    for (int i = 0; i < (stress ? 320 : 40); i++) {
        struct pollfd p = { .fd = fd, .events = POLLIN };
        CHECK(poll(&p, 1, 2000) == 1 && (p.revents & POLLIN));
        struct sockaddr_ll from = {0};
        socklen_t len = sizeof(from);
        struct iovec vec = {frame, sizeof(frame)};
        struct mmsghdr msg = { .msg_hdr = {
            .msg_name = &from, .msg_namelen = len, .msg_iov = &vec, .msg_iovlen = 1
        }};
        ssize_t n;
        if (i == 0) {
            n = recvmsg(fd, &msg.msg_hdr, 0);
        } else if (i == 1) {
            CHECK(recvmmsg(fd, &msg, 1, MSG_DONTWAIT, NULL) == 1);
            n = msg.msg_len;
        } else {
            n = recvfrom(fd, frame, sizeof(frame), 0, (void *)&from, &len);
        }
        CHECK(n >= 24 && from.sll_ifindex == index && from.sll_hatype == 801);
        CHECK(!memcmp(from.sll_addr, frame + 10, 6));
        if (!i) CHECK(!check_copy(second, frame, n));
        else bytes += (size_t)n;
        if (frame[0] == 0x80) {
            CHECK(n >= 38 && !frame[36] && frame[37] == strlen(ssid));
            CHECK(n >= 38 + frame[37] && !memcmp(frame + 38, ssid, frame[37]));
            beacons++;
        } else {
            CHECK((frame[0] == 8 || frame[0] == 0x88) && (frame[1] & 0x43) == 0x42);
            CHECK(!(frame[4] & 1));
            data++;
        }
        if (i >= 2 && beacons && data && (!stress || bytes >= 80 * 1024)) {
            printf("MON_SAMPLE beacons=%d data=%d\n", beacons, data);
            return 0;
        }
    }
out:
    return -1;
}

#define PCAP_PATH "/sys/kernel/debug/ax210.pcap"
#define CONTROL_PATH PCAP_PATH "_ctl"

static int control_write(const char *command) {
    int fd = open(CONTROL_PATH, O_WRONLY);
    if (fd < 0) return -1;
    ssize_t n = write(fd, command, strlen(command));
    int saved = errno;
    if (close(fd)) return -1;
    errno = saved;
    return n == (ssize_t)strlen(command) ? 0 : -1;
}

static int control_status(unsigned *paused, unsigned *bytes, unsigned *records,
                          unsigned *readers) {
    char text[256];
    int fd = open(CONTROL_PATH, O_RDONLY);
    if (fd < 0) return -1;
    ssize_t n = read(fd, text, sizeof(text) - 1);
    close(fd);
    if (n <= 0) return -1;
    text[n] = 0;
    return sscanf(text, "paused=%u bytes=%u records=%u readers=%u",
                  paused, bytes, records, readers) == 4 ? 0 : -1;
}

// Destructive by request only. No frame contents leave the process.
static int check_pcap_reset(void) {
    int rc = 1, fd = -1, copy = -1, resume = 0;
    unsigned paused, bytes, records, readers;
    unsigned char header[24];
    CHECK(!control_status(&paused, &bytes, &records, &readers));
    CHECK(!paused && !readers && records && bytes > sizeof(header));
    CHECK(control_write("invalid") == -1 && errno == EINVAL);
    CHECK(control_write("clear") == -1 && errno == EBUSY);
    pid_t child = fork();
    CHECK(child >= 0);
    if (!child) {
        if (setuid(65534)) _exit(1);
        if (open(CONTROL_PATH, O_WRONLY) != -1 || errno != EACCES) _exit(2);
        if (open(PCAP_PATH, O_RDONLY) != -1 || errno != EACCES) _exit(3);
        _exit(0);
    }
    int status;
    CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) && !WEXITSTATUS(status));
    fd = open(PCAP_PATH, O_RDONLY);
    CHECK(fd >= 0);
    copy = dup(fd);
    CHECK(copy >= 0);
    CHECK(close(fd) == 0);
    fd = -1;
    CHECK(control_write("pause\n") == 0);
    resume = 1;
    CHECK(control_write("clear") == -1 && errno == EBUSY);
    CHECK(!control_status(&paused, &bytes, &records, &readers));
    CHECK(paused && readers == 1);
    CHECK(read(copy, header, sizeof(header)) == sizeof(header));
    CHECK(!memcmp(header, "\xd4\xc3\xb2\xa1", 4));
    CHECK(close(copy) == 0);
    copy = -1;
    CHECK(!control_write("clear"));
    CHECK(!control_status(&paused, &bytes, &records, &readers));
    CHECK(paused && !readers && !records && bytes == sizeof(header));
    CHECK(!control_write("resume"));
    resume = 0;
    for (int i = 0; i < 30 && !records; ++i) {
        usleep(100000);
        CHECK(!control_status(&paused, &bytes, &records, &readers));
    }
    CHECK(!paused && records && bytes > sizeof(header));
    puts("PCAP_RESET_OK");
    rc = 0;
out:
    if (fd >= 0) close(fd);
    if (copy >= 0) close(copy);
    if (resume && control_write("resume")) perror("restore PCAP");
    return rc;
}

int main(int argc, char **argv) {
    if (argc == 2 && !strcmp(argv[1], "--pcap-reset")) return check_pcap_reset();
    if (argc != 2 && !(argc == 3 && !strcmp(argv[2], "--stress"))) {
        fprintf(stderr, "usage: %s --idle | --pcap-reset | SSID [--stress]\n", argv[0]);
        return 2;
    }
    int rc = 1, fd = -1, second = -1, changed = 0;
    int extra[3] = {-1, -1, -1};
    int control = socket(AF_INET, SOCK_DGRAM, 0);
    struct ifreq m = {.ifr_name = "mon0"}, w = {.ifr_name = "wlan0"};
    CHECK(control >= 0 && !ioctl(control, SIOCGIFINDEX, &w));
    CHECK(!ioctl(control, SIOCGIFINDEX, &m));
    int index = m.ifr_ifindex;
    CHECK(index > 0 && index != w.ifr_ifindex);
    CHECK(!ioctl(control, SIOCGIFHWADDR, &m) && m.ifr_hwaddr.sa_family == 801);
    CHECK(!ioctl(control, SIOCGIFFLAGS, &m) && !(m.ifr_flags & IFF_UP));
    CHECK(check_access(control, m) == 0);
    fd = socket(AF_PACKET, SOCK_RAW | SOCK_NONBLOCK, htons(3));
    CHECK(fd >= 0);
    struct sockaddr_ll a = {.sll_family = AF_PACKET, .sll_protocol = htons(3),
                            .sll_ifindex = w.ifr_ifindex};
    CHECK(bind(fd, (void *)&a, sizeof(a)) == -1 && errno == ENODEV);
    a.sll_ifindex = index;
    CHECK(!bind(fd, (void *)&a, sizeof(a)));
    socklen_t len = sizeof(a);
    CHECK(!getsockname(fd, (void *)&a, &len) && a.sll_ifindex == index && a.sll_hatype == 801);
    second = socket(AF_PACKET, SOCK_RAW, htons(3));
    CHECK(second >= 0 && !bind(second, (void *)&a, sizeof(a)));
    for (int i = 0; i < 3; i++) {
        extra[i] = socket(AF_PACKET, SOCK_RAW, htons(3));
        CHECK(extra[i] >= 0);
        int ret = bind(extra[i], (void *)&a, sizeof(a));
        CHECK(i == 2 ? (ret == -1 && errno == EBUSY) : ret == 0);
    }
    unsigned char byte = 0;
    struct mmsghdr msg = {0};
    // Binding while down succeeds with a pending error per socket description.
    CHECK(error_ready(fd, 1) && error_ready(fd, 1));
    CHECK(check_waiters(fd) == 0);
    int alias = dup(fd);
    CHECK(alias >= 0);
    int consumed = socket_error(alias, ENETDOWN);
    close(alias);
    CHECK(consumed && socket_error(fd, 0) && error_ready(fd, 0));
    CHECK(recv(fd, &byte, 1, 0) == -1 && errno == EAGAIN);
    CHECK(socket_error(second, ENETDOWN) && socket_error(second, 0));
    CHECK(recvmsg(extra[0], &msg.msg_hdr, MSG_DONTWAIT) == -1 && errno == ENETDOWN);
    CHECK(socket_error(extra[0], 0));
    CHECK(recvmmsg(extra[1], &msg, 1, MSG_DONTWAIT, NULL) == -1 && errno == ENETDOWN);
    CHECK(socket_error(extra[1], 0));
    CHECK(send(fd, &byte, 0, 0) == -1 && errno == EOPNOTSUPP);
    CHECK(sendmsg(fd, &msg.msg_hdr, 0) == -1 && errno == EOPNOTSUPP);
    CHECK(sendmmsg(fd, &msg, 1, 0) == -1 && errno == EOPNOTSUPP);
    for (int cycle = 0; cycle < 2; cycle++) {
        m.ifr_flags |= IFF_UP;
        CHECK(!ioctl(control, SIOCSIFFLAGS, &m));
        changed = 1;
        CHECK(!ioctl(control, SIOCGIFFLAGS, &m) && (m.ifr_flags & IFF_UP));
        // An unconsumed error must survive a quick down/up transition.
        if (cycle) CHECK(socket_error(extra[0], ENETDOWN) && socket_error(extra[0], 0));
        if (!strcmp(argv[1], "--idle")) {
            CHECK(recv(fd, &byte, 1, 0) == -1 && errno == EAGAIN);
        } else {
            CHECK(sample(fd, second, index, argv[1], argc == 3 && cycle == 0) == 0);
        }
        m.ifr_flags &= ~IFF_UP;
        CHECK(!ioctl(control, SIOCSIFFLAGS, &m));
        changed = 0;
        CHECK(!ioctl(control, SIOCGIFFLAGS, &m) && !(m.ifr_flags & IFF_UP));
        CHECK(error_ready(fd, 1) && error_ready(second, 1));
        CHECK(recv(fd, &byte, 1, 0) == -1 && errno == ENETDOWN);
        CHECK(socket_error(fd, 0) && error_ready(fd, 0));
        CHECK(recv(fd, &byte, 1, 0) == -1 && errno == EAGAIN);
        CHECK(socket_error(second, ENETDOWN) && socket_error(second, 0));
        CHECK(error_ready(second, 0));
        CHECK(!ioctl(control, SIOCSIFFLAGS, &m));
        CHECK(socket_error(fd, 0) && socket_error(second, 0));
        unsigned int fast[2], slow[2], reset[2];
        CHECK(!stats(fd, fast) && !stats(second, slow));
        CHECK(!stats(second, reset) && !reset[0] && !reset[1]);
        CHECK(fast[0] == slow[0] && fast[1] <= fast[0] && slow[1] <= slow[0]);
        printf("MON_STATS total=%u fast_drop=%u slow_drop=%u\n", fast[0], fast[1], slow[1]);
        if (argc == 3 && cycle == 0) CHECK(slow[1] && fast[1] < slow[1]);
    }
    close(fd);
    fd = -1;
    CHECK(!bind(extra[2], (void *)&a, sizeof(a)));
    rc = 0;
out:
    if (changed) {
        m.ifr_flags &= ~IFF_UP;
        if (ioctl(control, SIOCSIFFLAGS, &m)) perror("restore mon0");
    }
    for (int i = 0; i < 3; i++) if (extra[i] >= 0) close(extra[i]);
    if (second >= 0) close(second);
    if (fd >= 0) close(fd);
    if (control >= 0) close(control);
    if (!rc) puts("MON_CHECK_OK");
    return rc;
}
