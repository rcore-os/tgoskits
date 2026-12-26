// bugfix-recvmmsg-netlink-packet: sys_recvmmsg accepts netlink and AF_PACKET
// descriptors.
//
// Regression for kernels/starryos/kernel/src/syscall/net/io.rs. The old
// Socket::from_fd pre-check rejected the two protocol families with
// ENOTSOCK even though recvmsg handles them, while Linux do_recvmmsg only
// looks the descriptor up (net/socket.c:2992) and lets each family's
// recvmsg run.
//
// The decisive red-green cases use a message header in a PROT_NONE page:
// a rejected fd fails with ENOTSOCK before any copy, an accepted fd fails
// with EFAULT from the copy. No data transfer is needed, so nothing here
// can hang waiting for input.
//
// Output is line oriented so the serial runner can score it:
//   bugfix-recvmmsg-netlink-packet: PASS <name>
//   bugfix-recvmmsg-netlink-packet: FAIL <name> (<detail>)
//   bugfix-recvmmsg-netlink-packet: PASS|FAIL (<n> failed)

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <arpa/inet.h>
#include <signal.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>
#include <net/if.h>
#include <net/if_arp.h>
#include <netinet/if_ether.h>
#include <netpacket/packet.h>

#ifndef AF_NETLINK
#define AF_NETLINK 16
#endif
#ifndef AF_PACKET
#define AF_PACKET 17
#endif
#ifndef NETLINK_ROUTE
#define NETLINK_ROUTE 0
#endif
#define NLM_F_REQUEST 0x01
#define NLMSG_ERROR 2
#define RTM_GETROUTE 26

#ifndef MSG_DONTWAIT
#define MSG_DONTWAIT 0x40
#endif
#ifndef MSG_WAITFORONE
#define MSG_WAITFORONE 0x10000
#endif
#ifndef ETH_P_ARP
#define ETH_P_ARP 0x0806
#endif

#define NLMSG_ALIGNTO 4U
#define NLMSG_ALIGN(len) (((len) + NLMSG_ALIGNTO - 1) & ~(NLMSG_ALIGNTO - 1))
#define NLMSG_HDRLEN ((unsigned int)NLMSG_ALIGN(sizeof(struct nlmsghdr_local)))
#define NLMSG_LENGTH(len) ((unsigned int)(len) + NLMSG_HDRLEN)

struct sockaddr_nl_local {
    unsigned short nl_family;
    unsigned short nl_pad;
    unsigned int nl_pid;
    unsigned int nl_groups;
};

struct nlmsghdr_local {
    unsigned int nlmsg_len;
    unsigned short nlmsg_type;
    unsigned short nlmsg_flags;
    unsigned int nlmsg_seq;
    unsigned int nlmsg_pid;
};

struct rtgenmsg_local {
    unsigned char rtgen_family;
};

static int passed;
static int failed;

static void check(int condition, const char *message, const char *detail)
{
    if (condition) {
        ++passed;
        printf("PASS: %s\n", message);
    } else {
        ++failed;
        printf("FAIL: %s (%s)\n", message, detail);
    }
}

static int open_route_socket(void)
{
    int fd = socket(AF_NETLINK, SOCK_RAW, NETLINK_ROUTE);
    if (fd < 0) {
        return -1;
    }
    struct sockaddr_nl_local addr;
    memset(&addr, 0, sizeof(addr));
    addr.nl_family = AF_NETLINK;
    if (bind(fd, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
        close(fd);
        return -1;
    }
    return fd;
}

/* A refused request is answered with a single NLMSG_ERROR datagram echoing
 * the request's nlmsg_seq — one controlled datagram per call. */
static int send_ack_request(int fd, unsigned int seq)
{
    struct {
        struct nlmsghdr_local nlh;
        struct rtgenmsg_local gen;
    } request;

    memset(&request, 0, sizeof(request));
    request.nlh.nlmsg_len = NLMSG_LENGTH(sizeof(request.gen));
    request.nlh.nlmsg_type = RTM_GETROUTE;
    request.nlh.nlmsg_flags = NLM_F_REQUEST;
    request.nlh.nlmsg_seq = seq;
    request.gen.rtgen_family = 0;

    ssize_t sent = write(fd, &request, request.nlh.nlmsg_len);
    return sent == (ssize_t)request.nlh.nlmsg_len;
}

/* Runs one recvmmsg whose message header lives in an inaccessible page and
 * reports the errno it failed with. */
static int recvmmsg_bad_header_errno(int fd)
{
    long page = sysconf(_SC_PAGESIZE);
    char *area = mmap(NULL, (size_t)page, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS,
                      -1, 0);
    if (area == MAP_FAILED) {
        return -1;
    }
    struct mmsghdr mmsg;
    memset(&mmsg, 0, sizeof(mmsg));
    mmsg.msg_hdr.msg_iov = (struct iovec *)area;
    mmsg.msg_hdr.msg_iovlen = 1;
    errno = 0;
    ssize_t ret = recvmmsg(fd, &mmsg, 1, 0, NULL);
    int err = (ret < 0) ? errno : 0;
    munmap(area, (size_t)page);
    return err;
}

/* Runs `body` in a child and waits at most ~3s for it. Returns the child's
 * exit code, or -1 when the child was still blocked and got killed. In-test
 * bounding keeps a regression that blocks forever from hanging the QEMU
 * session (review 6489778561 asks for bounded waits). */
static int run_bounded(int (*body)(void))
{
    pid_t child = fork();
    if (child < 0) {
        return -2;
    }
    if (child == 0) {
        _exit(body());
    }
    for (int i = 0; i < 3; ++i) {
        int status = 0;
        pid_t got = waitpid(child, &status, WNOHANG);
        if (got == child) {
            return WIFEXITED(status) ? WEXITSTATUS(status) : -1;
        }
        sleep(1);
    }
    kill(child, SIGKILL);
    {
        int status = 0;
        waitpid(child, &status, 0);
    }
    return -1;
}

/* Empty AF_PACKET queue receive; exits 0 iff the call returns -1/EAGAIN. */
static int empty_queue_recvmmsg(int flags, int nonblock)
{
    int fd = socket(AF_PACKET, SOCK_DGRAM, 0);
    if (fd < 0) {
        return 2;
    }
    if (nonblock) {
        int on = 1;
        if (ioctl(fd, FIONBIO, &on) != 0) {
            close(fd);
            return 2;
        }
    }
    struct mmsghdr mmsg;
    char buf[64];
    struct iovec iov;
    iov.iov_base = buf;
    iov.iov_len = sizeof buf;
    memset(&mmsg, 0, sizeof mmsg);
    mmsg.msg_hdr.msg_iov = &iov;
    mmsg.msg_hdr.msg_iovlen = 1;
    errno = 0;
    ssize_t r = recvmmsg(fd, &mmsg, 1, flags, NULL);
    close(fd);
    return (r == -1 && errno == EAGAIN) ? 0 : 1;
}

static int body_dontwait_blocking(void)
{
    return empty_queue_recvmmsg(MSG_DONTWAIT, 0);
}

static int body_nonblock_fd(void)
{
    return empty_queue_recvmmsg(0, 1);
}

/* One controlled AF_PACKET datagram via the packet-arping fixture: an ARP
 * request for the modeled gateway is answered with exactly one reply. Then a
 * vlen=2 MSG_WAITFORONE batch must return 1 without waiting for slot 2.
 * Exits 0 iff the batch returns exactly 1. */
static int body_waitforone_batch(void)
{
    int fd = socket(AF_PACKET, SOCK_DGRAM, 0);
    if (fd < 0) {
        return 2;
    }
    struct ifreq ifr;
    memset(&ifr, 0, sizeof ifr);
    strncpy(ifr.ifr_name, "eth0", IFNAMSIZ - 1);
    if (ioctl(fd, SIOCGIFINDEX, &ifr) != 0) {
        close(fd);
        return 2;
    }
    struct sockaddr_ll local;
    memset(&local, 0, sizeof local);
    local.sll_family = AF_PACKET;
    local.sll_protocol = htons(ETH_P_ARP);
    local.sll_ifindex = ifr.ifr_ifindex;
    if (bind(fd, (struct sockaddr *)&local, sizeof local) != 0) {
        close(fd);
        return 2;
    }
    socklen_t local_len = sizeof local;
    if (getsockname(fd, (struct sockaddr *)&local, &local_len) != 0) {
        close(fd);
        return 2;
    }
    unsigned char request[28];
    memset(request, 0, sizeof request);
    request[1] = 0x01;
    request[2] = 0x08;
    request[3] = 0x00;
    request[4] = 6;
    request[5] = 4;
    request[7] = 0x01;
    memcpy(&request[8], local.sll_addr, 6);
    request[14] = 10;
    request[15] = 0;
    request[16] = 2;
    request[17] = 15;
    request[24] = 10;
    request[25] = 0;
    request[26] = 2;
    request[27] = 2;
    struct sockaddr_ll peer = local;
    memset(peer.sll_addr, 0xff, 6);
    if (sendto(fd, request, sizeof request, 0, (struct sockaddr *)&peer,
               sizeof peer) != (ssize_t)sizeof request) {
        close(fd);
        return 2;
    }
    struct mmsghdr mmsg[2];
    char bufs[2][256];
    struct iovec iov[2];
    memset(mmsg, 0, sizeof mmsg);
    for (int i = 0; i < 2; ++i) {
        iov[i].iov_base = bufs[i];
        iov[i].iov_len = sizeof bufs[i];
        mmsg[i].msg_hdr.msg_iov = &iov[i];
        mmsg[i].msg_hdr.msg_iovlen = 1;
    }
    errno = 0;
    ssize_t ret = recvmmsg(fd, mmsg, 2, MSG_WAITFORONE, NULL);
    close(fd);
    return ret == 1 ? 0 : 1;
}

int main(void)
{
    char detail[160];

    int netlink = open_route_socket();
    snprintf(detail, sizeof detail, "netlink open ret=%d errno=%d", netlink,
             errno);
    check(netlink >= 0, "open a NETLINK_ROUTE socket", detail);
    if (netlink < 0) {
        printf("RESULT: %d passed / %d failed\n", passed, failed);
        printf("TEST FAILED\n");
        return 1;
    }

    /* StarryOS serves the SOCK_DGRAM packet family (bugfix-packet-short-copy
     * opens it the same way); SOCK_RAW reports EAFNOSUPPORT.  On Linux the
     * open needs CAP_NET_RAW, so a permission failure skips the packet case. */
    int packet = socket(AF_PACKET, SOCK_DGRAM, 0);
    snprintf(detail, sizeof detail, "packet open ret=%d errno=%d", packet,
             errno);
    if (packet < 0 && (errno == EPERM || errno == EACCES))
        printf("SKIP: AF_PACKET requires CAP_NET_RAW on Linux\n");
    check(packet >= 0 || errno == EPERM || errno == EACCES,
          "open an AF_PACKET socket", detail);

    /* 1. fd resolution precedes any userspace copy: an invalid descriptor
     *     reports EBADF even when the message header is unreadable. */
    errno = recvmmsg_bad_header_errno(-1);
    check(errno == EBADF,
          "invalid fd reports EBADF before the message copy", detail);

    /* 2. The decisive acceptance case for netlink: a rejected fd fails
     *     ENOTSOCK before the copy; an accepted fd fails EFAULT from the
     *     copy. Linux do_recvmmsg only looks the descriptor up. */
    errno = recvmmsg_bad_header_errno(netlink);
    snprintf(detail, sizeof detail, "errno=%d (want EFAULT=%d, red is ENOTSOCK=%d)",
             errno, EFAULT, ENOTSOCK);
    check(errno == EFAULT,
          "recvmmsg accepts a netlink fd (copy fault, not ENOTSOCK)", detail);

    /* 3. The same acceptance case for AF_PACKET. */
    if (packet >= 0) {
        errno = recvmmsg_bad_header_errno(packet);
        snprintf(detail, sizeof detail,
                 "errno=%d (want EFAULT=%d, red is ENOTSOCK=%d)", errno,
                 EFAULT, ENOTSOCK);
        check(errno == EFAULT,
              "recvmmsg accepts an AF_PACKET fd (copy fault, not ENOTSOCK)",
              detail);
    }

    /* 4. A real netlink datagram is received through recvmmsg and consumed,
     *     exactly once. */
    if (send_ack_request(netlink, 7)) {
        struct mmsghdr mmsg;
        char buf[512];
        struct iovec iov;
        iov.iov_base = buf;
        iov.iov_len = sizeof(buf);
        memset(&mmsg, 0, sizeof(mmsg));
        mmsg.msg_hdr.msg_iov = &iov;
        mmsg.msg_hdr.msg_iovlen = 1;
        errno = 0;
        ssize_t ret = recvmmsg(netlink, &mmsg, 1, 0, NULL);
        snprintf(detail, sizeof detail, "ret=%zd errno=%d", ret, errno);
        check(ret == 1, "recvmmsg clean receive returns one datagram", detail);
        if (ret == 1) {
            struct nlmsghdr_local header;
            memcpy(&header, buf, sizeof(header));
            snprintf(detail, sizeof detail, "seq=%u (want 7)", header.nlmsg_seq);
            check(header.nlmsg_seq == 7,
                  "recvmmsg datagram carries the queued request's seq", detail);
        }

        /* 5. A torn copy reports EFAULT and consumes the datagram: the next
         *     clean receive sees the following ack, not a replay. */
        check(send_ack_request(netlink, 8), "queue ack 8 for the torn copy",
               "send_ack_request failed");
        check(send_ack_request(netlink, 9), "queue ack 9 after the torn copy",
               "send_ack_request failed");
        long page = sysconf(_SC_PAGESIZE);
        char *area = mmap(NULL, (size_t)page * 2, PROT_READ | PROT_WRITE,
                          MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (area == MAP_FAILED) {
            check(0, "mmap the torn-copy area", "mmap failed");
        } else {
            if (mprotect(area + page, (size_t)page, PROT_NONE) != 0) {
                check(0, "mprotect the upper page", "mprotect failed");
            } else {
                struct iovec miov[2];
                miov[0].iov_base = area + page - 2;
                miov[0].iov_len = 2;
                miov[1].iov_base = area + page;
                miov[1].iov_len = 64;
                memset(&mmsg, 0, sizeof(mmsg));
                mmsg.msg_hdr.msg_iov = miov;
                mmsg.msg_hdr.msg_iovlen = 2;
                errno = 0;
                ret = recvmmsg(netlink, &mmsg, 1, 0, NULL);
                snprintf(detail, sizeof detail, "ret=%zd errno=%d (want -1/EFAULT)",
                         ret, errno);
                check(ret == -1 && errno == EFAULT,
                      "recvmmsg torn copy reports -1/EFAULT", detail);
            }
            munmap(area, (size_t)page * 2);
        }
        memset(&mmsg, 0, sizeof(mmsg));
        mmsg.msg_hdr.msg_iov = &iov;
        mmsg.msg_hdr.msg_iovlen = 1;
        errno = 0;
        ret = recvmmsg(netlink, &mmsg, 1, 0, NULL);
        snprintf(detail, sizeof detail, "ret=%zd errno=%d", ret, errno);
        check(ret == 1, "recvmmsg clean receive after the torn copy", detail);
        if (ret == 1) {
            struct nlmsghdr_local header;
            memcpy(&header, buf, sizeof(header));
            snprintf(detail, sizeof detail, "seq=%u (want 9, not a replay of 8)",
                     header.nlmsg_seq);
            check(header.nlmsg_seq == 9,
                  "recvmmsg datagram is consumed, not replayed", detail);
        }
    } else {
        check(0, "queue ack 7 for the clean receive", "send failed");
    }

    /* 6. F-002 lock: a non-socket file descriptor reports ENOTSOCK before
     *    any userspace copy (Linux classifies the one looked-up file). */
    {
        int fds[2];
        if (pipe(fds) == 0) {
            errno = recvmmsg_bad_header_errno(fds[0]);
            snprintf(detail, sizeof detail, "errno=%d (want ENOTSOCK=%d)",
                     errno, ENOTSOCK);
            check(errno == ENOTSOCK,
                  "non-socket fd reports ENOTSOCK before the message copy",
                  detail);
            close(fds[0]);
            close(fds[1]);
        } else {
            check(0, "pipe for the non-socket descriptor", "pipe failed");
        }
    }

    /* 7. F-002 lock: the batch dispatches both messages through the one
     *    resolved object — two queued acks, one recvmmsg batch, both read. */
    if (send_ack_request(netlink, 10) && send_ack_request(netlink, 11)) {
        struct mmsghdr mmsg[2];
        struct iovec batch_iov[2];
        char batch_buf[2][512];
        memset(mmsg, 0, sizeof mmsg);
        for (int i = 0; i < 2; ++i) {
            batch_iov[i].iov_base = batch_buf[i];
            batch_iov[i].iov_len = sizeof batch_buf[i];
            mmsg[i].msg_hdr.msg_iov = &batch_iov[i];
            mmsg[i].msg_hdr.msg_iovlen = 1;
        }
        errno = 0;
        ssize_t ret = recvmmsg(netlink, mmsg, 2, MSG_WAITFORONE, NULL);
        snprintf(detail, sizeof detail, "ret=%zd errno=%d (want 2)", ret,
                 errno);
        check(ret == 2, "one-object dispatch reads a two-message batch",
              detail);
        if (ret == 2) {
            struct nlmsghdr_local h0;
            struct nlmsghdr_local h1;
            memcpy(&h0, batch_buf[0], sizeof h0);
            memcpy(&h1, batch_buf[1], sizeof h1);
            snprintf(detail, sizeof detail, "seq=%u,%u (want 10,11)", h0.nlmsg_seq,
                     h1.nlmsg_seq);
            check(h0.nlmsg_seq == 10 && h1.nlmsg_seq == 11,
                  "batch messages come from the queued acks in order", detail);
        }
    } else {
        check(0, "queue acks 10 and 11 for the batch", "send failed");
    }

    /* 8. F-001: MSG_DONTWAIT on a blocking AF_PACKET fd must return EAGAIN
     *    immediately — recv flags are per-call (Linux; review 6489778561). */
    {
        int rc = run_bounded(body_dontwait_blocking);
        snprintf(detail, sizeof detail,
                 "rc=%d (0=EAGAIN, -1=blocked until killed, 1=wrong result, 2=setup)",
                 rc);
        check(rc == 0,
              "MSG_DONTWAIT on blocking AF_PACKET fd returns EAGAIN immediately",
              detail);
    }

    /* 9. F-001 lock: a non-blocking AF_PACKET fd returns EAGAIN even without
     *    MSG_DONTWAIT (the object-level O_NONBLOCK contract). */
    {
        int rc = run_bounded(body_nonblock_fd);
        snprintf(detail, sizeof detail,
                 "rc=%d (0=EAGAIN, -1=blocked until killed, 1=wrong result, 2=setup)",
                 rc);
        check(rc == 0,
              "non-blocking AF_PACKET fd returns EAGAIN without MSG_DONTWAIT",
              detail);
    }

    /* 10. F-001: MSG_WAITFORONE — after the first datagram the batch must not
     *     block again (Linux sets MSG_DONTWAIT after the first packet). */
    {
        int rc = run_bounded(body_waitforone_batch);
        snprintf(detail, sizeof detail,
                 "rc=%d (0=ret 1, -1=blocked on batch slot 2, 1=wrong count, 2=setup)",
                 rc);
        check(rc == 0,
              "MSG_WAITFORONE batch on AF_PACKET returns one reply without blocking",
              detail);
    }

    close(netlink);
    if (packet >= 0) {
        close(packet);
    }
    printf("RESULT: %d passed / %d failed\n", passed, failed);
    if (failed == 0) {
        printf("TEST PASSED\n");
        return 0;
    }
    printf("TEST FAILED\n");
    return 1;
}
