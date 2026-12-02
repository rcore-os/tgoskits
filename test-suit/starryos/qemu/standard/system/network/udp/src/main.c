#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <poll.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/select.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <unistd.h>

/* Linux assigns 441 on all architectures supported by this suite. */
#ifndef SYS_epoll_pwait2
#define SYS_epoll_pwait2 441
#endif

/* Ports occupied right after the allocator's last pick in each round. */
#define BUSY_PORTS 256
#define EPHEMERAL_ROUNDS 16
#define CHURN_THREADS 3

static atomic_int stop_churn;
static atomic_ulong churn_cycles;

static int bind_any(int fd, unsigned short port)
{
    struct sockaddr_in addr = {
        .sin_family = AF_INET,
        .sin_port = htons(port),
        .sin_addr = { .s_addr = htonl(INADDR_ANY) },
    };
    return bind(fd, (struct sockaddr *)&addr, sizeof(addr));
}

static int local_port(int fd)
{
    struct sockaddr_in addr;
    socklen_t len = sizeof(addr);
    if (getsockname(fd, (struct sockaddr *)&addr, &len) < 0) {
        return -1;
    }
    return ntohs(addr.sin_port);
}

/* Every close removes a socket from the UDP bind table while ports are allocated. */
static void *churn_sockets(void *arg)
{
    (void)arg;
    while (!atomic_load(&stop_churn)) {
        int fd = socket(AF_INET, SOCK_DGRAM, 0);
        if (fd >= 0) {
            close(fd);
        }
        atomic_fetch_add(&churn_cycles, 1);
    }
    return NULL;
}

/* Binds a fresh socket to port 0 and returns the chosen port, or -1. */
static int ephemeral_port(int *fd_out)
{
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) {
        printf("ephemeral socket: %s\n", strerror(errno));
        return -1;
    }
    if (bind_any(fd, 0) < 0) {
        printf("ephemeral bind: %s\n", strerror(errno));
        close(fd);
        return -1;
    }
    int port = local_port(fd);
    if (port <= 0) {
        printf("ephemeral getsockname returned port %d\n", port);
        close(fd);
        return -1;
    }
    *fd_out = fd;
    return port;
}

static int ephemeral_round(void)
{
    int busy_fds[BUSY_PORTS];
    int busy_ports[BUSY_PORTS];
    int busy = 0;
    int failed = 0;

    int probe;
    int last = ephemeral_port(&probe);
    if (last < 0) {
        return -1;
    }
    close(probe);

    /* Occupy the ports a sequential allocator would try next, so its next pick
     * has to check them all while other sockets are being closed. */
    for (int port = last + 1; port <= 65535 && busy < BUSY_PORTS; port++) {
        int fd = socket(AF_INET, SOCK_DGRAM, 0);
        if (fd < 0) {
            printf("busy socket: %s\n", strerror(errno));
            failed = 1;
            break;
        }
        if (bind_any(fd, (unsigned short)port) < 0) {
            int err = errno;
            close(fd);
            if (err == EADDRINUSE) {
                continue;
            }
            printf("bind busy port %d: %s\n", port, strerror(err));
            failed = 1;
            break;
        }
        busy_fds[busy] = fd;
        busy_ports[busy] = port;
        busy++;
    }

    if (!failed) {
        int fd;
        int port = ephemeral_port(&fd);
        if (port < 0) {
            failed = 1;
        } else {
            for (int i = 0; i < busy; i++) {
                if (busy_ports[i] == port) {
                    printf("bind(0) returned port %d that another socket holds\n", port);
                    failed = 1;
                }
            }
            close(fd);
        }
    }

    for (int i = 0; i < busy; i++) {
        close(busy_fds[i]);
    }
    return failed ? -1 : 0;
}

/* bind(0) must return a port no other socket holds, also while sockets close. */
static int ephemeral_bind_skips_busy_ports(void)
{
    pthread_t threads[CHURN_THREADS];
    int started = 0;
    int failed = 0;

    for (; started < CHURN_THREADS; started++) {
        if (pthread_create(&threads[started], NULL, churn_sockets, NULL) != 0) {
            printf("pthread_create failed\n");
            failed = 1;
            break;
        }
    }
    for (int round = 0; !failed && round < EPHEMERAL_ROUNDS; round++) {
        if (ephemeral_round() < 0) {
            printf("ephemeral round %d failed\n", round);
            failed = 1;
        }
    }
    atomic_store(&stop_churn, 1);
    for (int i = 0; i < started; i++) {
        pthread_join(threads[i], NULL);
    }
    printf("UDP ephemeral rounds=%d busy_ports=%d churn_cycles=%lu\n", EPHEMERAL_ROUNDS,
           BUSY_PORTS, atomic_load(&churn_cycles));
    return failed ? -1 : 0;
}

static int check_writable(const char *name, long result, unsigned int events)
{
    if (result != 1 || events != POLLOUT) {
        printf("UDP readiness %s: result=%ld events=%#x errno=%d\n",
               name, result, events, errno);
        return -1;
    }
    printf("UDP readiness %s: writable without input\n", name);
    return 0;
}

/* Timeout-based senders wait for writability before their first sendto. */
static int unbound_writable(int fd)
{
    int failed = 0;
    struct pollfd pfd = { .fd = fd, .events = POLLIN | POLLOUT };
    long result = syscall(SYS_poll, &pfd, 1, 100);
    failed |= check_writable("poll", result, pfd.revents) < 0;
    struct timespec zero = {0};
    pfd.revents = 0;
    result = syscall(SYS_ppoll, &pfd, 1, &zero, NULL, 0);
    failed |= check_writable("ppoll", result, pfd.revents) < 0;

    for (int use_pselect = 0; use_pselect < 2; use_pselect++) {
        fd_set readfds, writefds;
        FD_ZERO(&readfds);
        FD_ZERO(&writefds);
        FD_SET(fd, &readfds);
        FD_SET(fd, &writefds);
        struct timeval timeout = {0};
        zero = (struct timespec){0};
        if (use_pselect) {
            result = syscall(SYS_pselect6, fd + 1, &readfds, &writefds, NULL, &zero, NULL);
        } else {
            result = syscall(SYS_select, fd + 1, &readfds, &writefds, NULL, &timeout);
        }
        unsigned int events = (FD_ISSET(fd, &readfds) ? POLLIN : 0) |
                              (FD_ISSET(fd, &writefds) ? POLLOUT : 0);
        failed |= check_writable(use_pselect ? "pselect6" : "select", result, events) < 0;
    }

    int epfd = epoll_create1(EPOLL_CLOEXEC);
    if (epfd < 0) {
        return -1;
    }
    struct epoll_event event = { .events = EPOLLIN | EPOLLOUT, .data.fd = fd };
    if (syscall(SYS_epoll_ctl, epfd, EPOLL_CTL_ADD, fd, &event) < 0) {
        close(epfd);
        return -1;
    }
    static const char *const names[] = { "epoll_wait", "epoll_pwait", "epoll_pwait2" };
    for (int i = 0; i < 3; i++) {
        memset(&event, 0, sizeof(event));
        zero = (struct timespec){0};
        if (i == 0) {
            result = syscall(SYS_epoll_wait, epfd, &event, 1, 0);
        } else if (i == 1) {
            result = syscall(SYS_epoll_pwait, epfd, &event, 1, 0, NULL, 0);
        } else {
            result = syscall(SYS_epoll_pwait2, epfd, &event, 1, &zero, NULL, 0);
        }
        failed |= check_writable(names[i], result, event.events) < 0;
        if (result == 1 && event.data.fd != fd) {
            failed = 1;
        }
    }
    close(epfd);
    return failed ? -1 : 0;
}

static int loopback_round_trip(void)
{
    int server = socket(AF_INET, SOCK_DGRAM, 0);
    int client = socket(AF_INET, SOCK_DGRAM, 0);
    if (server < 0 || client < 0) {
        return -1;
    }
    int failed = unbound_writable(server) < 0;

    struct sockaddr_in bind_addr = {
        .sin_family = AF_INET,
        .sin_port = 0,
        .sin_addr = { .s_addr = htonl(INADDR_ANY) },
    };
    /* Readiness queries must leave the socket available for an explicit bind. */
    if (bind(server, (struct sockaddr *)&bind_addr, sizeof(bind_addr)) < 0) {
        return -1;
    }

    socklen_t bind_len = sizeof(bind_addr);
    if (getsockname(server, (struct sockaddr *)&bind_addr, &bind_len) < 0) {
        return -1;
    }

    struct sockaddr_in dst = {
        .sin_family = AF_INET,
        .sin_port = bind_addr.sin_port,
        .sin_addr = { .s_addr = htonl(INADDR_LOOPBACK) },
    };
    struct pollfd first_send = { .fd = client, .events = POLLIN | POLLOUT };
    long ready = syscall(SYS_poll, &first_send, 1, 100);
    failed |= check_writable("first-send poll", ready, first_send.revents) < 0;
    const char payload[] = "ping";
    if (sendto(client, payload, sizeof(payload), 0, (struct sockaddr *)&dst, sizeof(dst)) !=
        (ssize_t)sizeof(payload)) {
        return -1;
    }

    char buffer[16] = {0};
    struct sockaddr_in peer = {0};
    socklen_t peer_len = sizeof(peer);
    ssize_t n = recvfrom(server, buffer, sizeof(buffer), 0, (struct sockaddr *)&peer, &peer_len);
    if (n != (ssize_t)sizeof(payload) || memcmp(buffer, payload, sizeof(payload)) != 0) {
        return -1;
    }
    if (peer.sin_family != AF_INET || ntohl(peer.sin_addr.s_addr) != INADDR_LOOPBACK ||
        ntohs(peer.sin_port) == 0) {
        return -1;
    }
    int port = local_port(client);
    if (port <= 0 || port != ntohs(peer.sin_port)) {
        return -1;
    }

    /* The implicit bind must also make replies reach the same socket. */
    if (sendto(server, payload, sizeof(payload), 0, (struct sockaddr *)&peer, peer_len) !=
        (ssize_t)sizeof(payload)) {
        return -1;
    }
    struct pollfd reply = { .fd = client, .events = POLLIN };
    if (syscall(SYS_poll, &reply, 1, 1000) != 1 || reply.revents != POLLIN) {
        return -1;
    }
    memset(buffer, 0, sizeof(buffer));
    n = recvfrom(client, buffer, sizeof(buffer), 0, NULL, NULL);
    if (n != (ssize_t)sizeof(payload) || memcmp(buffer, payload, sizeof(payload)) != 0 ||
        local_port(client) != port) {
        return -1;
    }
    printf("UDP implicit bind round trip: stable nonzero local port, reply received\n");

    close(client);
    close(server);
    return failed ? -1 : 0;
}

/* A configured loopback prefix owns its aliases, independently of exact host IPs. */
static int loopback_alias_round_trip(void)
{
    static const unsigned int aliases[] = {0x7f000035, 0x7f000036};
    struct sockaddr_in local = {
        .sin_family = AF_INET,
        .sin_addr.s_addr = htonl(0x7f172d43),
    };
    int servers[2] = {-1, -1};
    int client = -1;
    int failed = 1;
    unsigned short shared_port = 0;
    client = socket(AF_INET, SOCK_DGRAM, 0);
    if (client < 0 || syscall(SYS_bind, client, &local, sizeof(local)) < 0) {
        printf("UDP alias client bind: errno=%d\n", errno);
        goto out;
    }
    socklen_t len = sizeof(local);
    if (syscall(SYS_getsockname, client, &local, &len) < 0 ||
        len != sizeof(local) || local.sin_addr.s_addr != htonl(0x7f172d43) ||
        local.sin_port == 0) {
        printf("UDP alias client local identity failed\n");
        goto out;
    }
    for (int i = 0; i < 2; i++) {
        struct sockaddr_in addr = {
            .sin_family = AF_INET,
            .sin_port = shared_port,
            .sin_addr.s_addr = htonl(aliases[i]),
        };
        servers[i] = socket(AF_INET, SOCK_DGRAM, 0);
        if (servers[i] < 0 || syscall(SYS_bind, servers[i], &addr, sizeof(addr)) < 0) {
            printf("UDP alias server %d bind: errno=%d\n", i, errno);
            goto out;
        }
        len = sizeof(addr);
        if (syscall(SYS_getsockname, servers[i], &addr, &len) < 0 ||
            len != sizeof(addr) || addr.sin_addr.s_addr != htonl(aliases[i]) ||
            addr.sin_port == 0 || (i && addr.sin_port != shared_port)) {
            printf("UDP alias server %d local identity failed\n", i);
            goto out;
        }
        shared_port = addr.sin_port;
    }
    for (int i = 0; i < 2; i++) {
        const char payload[] = "loopback alias";
        struct sockaddr_in dst = {
            .sin_family = AF_INET,
            .sin_port = shared_port,
            .sin_addr.s_addr = htonl(aliases[i]),
        };
        if (syscall(SYS_sendto, client, payload, sizeof(payload), 0, &dst, sizeof(dst)) !=
            (long)sizeof(payload)) {
            printf("UDP alias request %d failed: errno=%d\n", i, errno);
            goto out;
        }
        struct pollfd ready[2] = {
            {.fd = servers[i], .events = POLLIN},
            {.fd = servers[1 - i], .events = POLLIN},
        };
        if (syscall(SYS_poll, ready, 2, 1000) != 1 ||
            ready[0].revents != POLLIN || ready[1].revents != 0) {
            printf("UDP alias request %d delivery failed: events=%#x/%#x\n",
                   i, ready[0].revents, ready[1].revents);
            goto out;
        }
        char buffer[32] = {0};
        struct sockaddr_in peer = {0};
        len = sizeof(peer);
        if (syscall(SYS_recvfrom, servers[i], buffer, sizeof(buffer), MSG_DONTWAIT,
                    &peer, &len) != (long)sizeof(payload) ||
            memcmp(buffer, payload, sizeof(payload)) != 0 || len != sizeof(peer) ||
            peer.sin_family != AF_INET || peer.sin_addr.s_addr != local.sin_addr.s_addr ||
            peer.sin_port != local.sin_port) {
            printf("UDP alias request %d peer or payload failed\n", i);
            goto out;
        }
        if (syscall(SYS_sendto, servers[i], buffer, sizeof(payload), 0, &peer, len) !=
            (long)sizeof(payload)) {
            printf("UDP alias reply %d send failed: errno=%d\n", i, errno);
            goto out;
        }
        struct pollfd reply = {.fd = client, .events = POLLIN};
        if (syscall(SYS_poll, &reply, 1, 1000) != 1 || reply.revents != POLLIN) {
            printf("UDP alias reply %d delivery failed: events=%#x\n", i, reply.revents);
            goto out;
        }
        memset(buffer, 0, sizeof(buffer));
        len = sizeof(peer);
        if (syscall(SYS_recvfrom, client, buffer, sizeof(buffer), MSG_DONTWAIT,
                    &peer, &len) != (long)sizeof(payload) ||
            memcmp(buffer, payload, sizeof(payload)) != 0 || len != sizeof(peer) ||
            peer.sin_family != AF_INET || peer.sin_addr.s_addr != dst.sin_addr.s_addr ||
            peer.sin_port != dst.sin_port || local_port(client) != ntohs(local.sin_port)) {
            printf("UDP alias reply %d source or local identity failed\n", i);
            goto out;
        }
        printf("UDP alias %d round trip: exact addresses, shared server port, isolated delivery\n", i);
    }
    /* A connected Ethernet subnet is not a local-address prefix. */
    struct sockaddr_in nonlocal = {
        .sin_family = AF_INET,
        .sin_addr.s_addr = htonl(0xc0000263),
    };
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) {
        goto out;
    }
    int accepted = syscall(SYS_bind, fd, &nonlocal, sizeof(nonlocal)) == 0;
    close(fd);
    if (accepted) {
        printf("UDP nonlocal address incorrectly accepted\n");
        goto out;
    }
    printf("UDP nonlocal address rejected\n");
    failed = 0;
out:
    for (int i = 0; i < 2; i++) {
        if (servers[i] >= 0) {
            close(servers[i]);
        }
    }
    if (client >= 0) {
        close(client);
    }
    return failed ? -1 : 0;
}

static int send_with_ttl(int fd, const struct sockaddr_in *destination, char payload,
                         int ttl)
{
    if (syscall(SYS_setsockopt, fd, IPPROTO_IP, IP_TTL, &ttl, sizeof(ttl)) < 0 ||
        syscall(SYS_sendto, fd, &payload, 1, 0, destination, sizeof(*destination)) != 1) {
        printf("UDP TTL send: ttl=%d errno=%d\n", ttl, errno);
        return -1;
    }
    return 0;
}

static int receive_with_ttl(int fd, char expected_payload, int expected_ttl,
                            int expected_tos, int flags, int short_control)
{
    struct pollfd pending = { .fd = fd, .events = POLLIN };
    if (syscall(SYS_poll, &pending, 1, 1000) != 1 || pending.revents != POLLIN) {
        printf("UDP TTL poll: errno=%d events=%x\n", errno, pending.revents);
        return -1;
    }
    union {
        struct cmsghdr alignment;
        char bytes[CMSG_SPACE(sizeof(int)) + CMSG_SPACE(1)];
    } control = {0};
    char payload = 0;
    struct iovec iov = { .iov_base = &payload, .iov_len = sizeof(payload) };
    struct msghdr msg = {
        .msg_iov = &iov,
        .msg_iovlen = 1,
        .msg_control = control.bytes,
        .msg_controllen = short_control ? CMSG_LEN(0) : sizeof(control.bytes),
    };
    long received = syscall(SYS_recvmsg, fd, &msg, flags | MSG_DONTWAIT);
    if (received != 1 || payload != expected_payload ||
        !!(msg.msg_flags & MSG_CTRUNC) != short_control || (msg.msg_flags & MSG_TRUNC)) {
        printf("UDP TTL recv: bytes=%ld payload=%d flags=%x errno=%d\n",
               received, payload, msg.msg_flags, errno);
        return -1;
    }
    if (short_control) {
        return 0;
    }
    int got_ttl = -1;
    int got_tos = -1;
    for (size_t offset = 0; offset + sizeof(struct cmsghdr) <= msg.msg_controllen;) {
        struct cmsghdr *cmsg = (struct cmsghdr *)(control.bytes + offset);
        if (cmsg->cmsg_len < CMSG_LEN(0) || cmsg->cmsg_len > msg.msg_controllen - offset ||
            cmsg->cmsg_level != IPPROTO_IP) {
            return -1;
        }
        if (cmsg->cmsg_type == IP_TTL && cmsg->cmsg_len == CMSG_LEN(sizeof(int))) {
            memcpy(&got_ttl, CMSG_DATA(cmsg), sizeof(got_ttl));
        } else if (cmsg->cmsg_type == IP_TOS && cmsg->cmsg_len == CMSG_LEN(1)) {
            got_tos = *(unsigned char *)CMSG_DATA(cmsg);
        } else {
            return -1;
        }
        offset += CMSG_SPACE(cmsg->cmsg_len - CMSG_LEN(0));
    }
    if (got_ttl != expected_ttl || got_tos != expected_tos) {
        printf("UDP TTL metadata: ttl=%d/%d tos=%d/%d\n", got_ttl, expected_ttl,
               got_tos, expected_tos);
        return -1;
    }
    return 0;
}

/* Metadata belongs to each queued packet; the receive switch belongs to the
 * socket shared by dup, and must not enable it on an independent socket. */
static int received_ttl_tracks_datagrams(void)
{
    int rx = socket(AF_INET, SOCK_DGRAM, 0);
    int tx = socket(AF_INET, SOCK_DGRAM, 0);
    int other = socket(AF_INET, SOCK_DGRAM, 0);
    int duplicate = -1;
    int failed = 1;
    if (rx < 0 || tx < 0 || other < 0 || bind_any(rx, 0) < 0 ||
        bind_any(tx, 0) < 0 || bind_any(other, 0) < 0) {
        goto out;
    }
    duplicate = dup(rx);
    int one = 1;
    int tos = 0x28;
    if (duplicate < 0 ||
        syscall(SYS_setsockopt, duplicate, IPPROTO_IP, IP_RECVTTL, &one, sizeof(one)) < 0) {
        printf("UDP TTL enable: errno=%d\n", errno);
        goto out;
    }
    int enabled = -1;
    socklen_t length = sizeof(enabled);
    if (syscall(SYS_getsockopt, rx, IPPROTO_IP, IP_RECVTTL, &enabled, &length) < 0 ||
        enabled != 1 || length != sizeof(enabled) ||
        syscall(SYS_setsockopt, rx, IPPROTO_IP, IP_RECVTOS, &one, sizeof(one)) < 0 ||
        syscall(SYS_setsockopt, tx, IPPROTO_IP, IP_TOS, &tos, sizeof(tos)) < 0) {
        goto out;
    }
    struct sockaddr_in destination = {
        .sin_family = AF_INET,
        .sin_port = htons(local_port(rx)),
        .sin_addr = { .s_addr = htonl(INADDR_LOOPBACK) },
    };
    /* Observe ingress before changing the sender default. The receiver must
     * retain the first packet's metadata while later packets are queued. */
    struct pollfd first_packet = { .fd = rx, .events = POLLIN };
    if (send_with_ttl(tx, &destination, 'a', 37) < 0 ||
        syscall(SYS_poll, &first_packet, 1, 1000) != 1 || first_packet.revents != POLLIN ||
        send_with_ttl(tx, &destination, 'b', 91) < 0 ||
        receive_with_ttl(rx, 'a', 37, tos, MSG_PEEK, 0) < 0 ||
        receive_with_ttl(duplicate, 'a', 37, tos, 0, 0) < 0 ||
        receive_with_ttl(rx, 'b', 91, tos, 0, 0) < 0 ||
        send_with_ttl(tx, &destination, 'c', 63) < 0 ||
        receive_with_ttl(rx, 'c', 63, tos, MSG_PEEK, 1) < 0 ||
        receive_with_ttl(rx, 'c', 63, tos, 0, 0) < 0) {
        goto out;
    }
    destination.sin_port = htons(local_port(other));
    if (send_with_ttl(tx, &destination, 'e', 17) < 0 ||
        receive_with_ttl(other, 'e', -1, -1, 0, 0) < 0) {
        goto out;
    }
    destination.sin_port = htons(local_port(rx));
    int zero = 0;
    if (syscall(SYS_setsockopt, rx, IPPROTO_IP, IP_RECVTTL, &zero, sizeof(zero)) < 0 ||
        send_with_ttl(tx, &destination, 'd', 123) < 0 ||
        receive_with_ttl(rx, 'd', -1, tos, 0, 0) < 0) {
        goto out;
    }
    failed = 0;
    printf("UDP TTL: queued hop limits, PEEK/CTRUNC, dup, disable and TOS coexistence\n");
out:
    if (duplicate >= 0) close(duplicate);
    if (other >= 0) close(other);
    if (tx >= 0) close(tx);
    if (rx >= 0) close(rx);
    return failed ? -1 : 0;
}

int main(void)
{
    int failed = loopback_round_trip() < 0;
    failed |= loopback_alias_round_trip() < 0;
    failed |= received_ttl_tracks_datagrams() < 0;
    failed |= ephemeral_bind_skips_busy_ports() < 0;
    if (failed) {
        printf("UDP_TEST_FAILED\n");
        return 1;
    }
    printf("UDP_TEST_DONE\n");
    return 0;
}
