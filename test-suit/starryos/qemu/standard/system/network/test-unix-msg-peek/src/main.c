/*
 * test-unix-msg-peek
 *
 * Verifies that AF_UNIX SOCK_STREAM recvmsg(MSG_PEEK) does not consume
 * stream bytes and does not advance the cmsg byte-mark queue. A
 * subsequent non-PEEK recvmsg() must return the same bytes and deliver
 * the originally-pending cmsg.
 *
 * Without the fix the peek path advances the read index and pops the
 * front SCM_RIGHTS cmsg; the follow-up recvmsg observes empty data or
 * misses the ancillary attachment, breaking POSIX peek semantics.
 */

#include "test_framework.h"
#include <fcntl.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/uio.h>
#include <sys/ioctl.h>
#include <sys/syscall.h>
#include <sys/un.h>
#include <stddef.h>
#include <poll.h>
#include <time.h>
#include <unistd.h>

static void check_available(int fd, int expected)
{
    int available = -1;
    long result = syscall(SYS_ioctl, fd, FIONREAD, &available);
    if (result != 0 || available != expected)
        printf("  INFO | FIONREAD result=%ld bytes=%d expected=%d errno=%d\n",
               result, available, expected, errno);
    CHECK(result == 0 && available == expected,
          "FIONREAD reports queued bytes without consuming data");
}

static void check_readable(int fd, int expected)
{
    struct pollfd descriptor = {.fd = fd, .events = POLLIN};
    struct timespec timeout = {0};
    CHECK(syscall(SYS_ppoll, &descriptor, 1, &timeout, NULL, 0) == expected &&
          !!(descriptor.revents & POLLIN) == expected,
          "receive readiness agrees with the retained queue");
}

static void check_receive_queue(int type)
{
    int fresh = syscall(SYS_socket, AF_UNIX, type, 0);
    CHECK(fresh >= 0, "create unconnected Unix socket");
    if (fresh >= 0) {
        check_available(fresh, 0);
        close(fresh);
    }
    int pair[2];
    long result = syscall(SYS_socketpair, AF_UNIX, type, 0, pair);
    CHECK_RET(result, 0, "create Unix socketpair for receive queue observation");
    if (result < 0) return;

    check_available(pair[0], 0);
    check_available(pair[1], 0);
    CHECK_RET(syscall(SYS_sendto, pair[0], "abcdef", 6, 0, NULL, 0), 6,
              "queue first Unix message");
    check_available(pair[1], 6);
    check_readable(pair[1], 1);
    CHECK_RET(syscall(SYS_sendto, pair[0], "XYZ", 3, 0, NULL, 0), 3,
              "queue second Unix message");
    int expected = type == SOCK_STREAM ? 9 : 6;
    check_available(pair[1], expected);
    check_available(pair[1], expected);
    check_available(pair[0], 0);

    char buffer[16] = {0};
    CHECK(syscall(SYS_recvfrom, pair[1], buffer, 2, MSG_PEEK | MSG_DONTWAIT, NULL, NULL) == 2 &&
          memcmp(buffer, "ab", 2) == 0, "short peek observes the first message");
    check_available(pair[1], expected);
    CHECK(syscall(SYS_recvfrom, pair[1], buffer, 2, MSG_DONTWAIT, NULL, NULL) == 2 &&
          memcmp(buffer, "ab", 2) == 0, "short receive consumes stream bytes or one datagram");
    expected = type == SOCK_STREAM ? 7 : 3;
    check_available(pair[1], expected);
    CHECK_RET(syscall(SYS_recvfrom, pair[1], buffer, sizeof(buffer), MSG_DONTWAIT, NULL, NULL),
              expected, "drain remaining Unix receive data");
    check_available(pair[1], 0);
    check_readable(pair[1], 0);

    if (type == SOCK_DGRAM) {
        CHECK_RET(syscall(SYS_sendto, pair[0], "", 0, 0, NULL, 0), 0,
                  "queue an empty datagram");
        CHECK_RET(syscall(SYS_sendto, pair[0], "XYZ", 3, 0, NULL, 0), 3,
                  "queue data after an empty datagram");
        check_available(pair[1], 0);
        check_available(pair[1], 0);
        check_readable(pair[1], 1);
        CHECK_RET(syscall(SYS_recvfrom, pair[1], buffer, sizeof(buffer), MSG_DONTWAIT, NULL, NULL),
                  0, "consume the empty first datagram");
        check_available(pair[1], 3);
        CHECK_RET(syscall(SYS_recvfrom, pair[1], buffer, sizeof(buffer), MSG_DONTWAIT, NULL, NULL),
                  3, "consume the following datagram");
        check_available(pair[1], 0);
    }
    close(pair[0]);
    close(pair[1]);
}

static void check_listener_queue(void)
{
    int fd = syscall(SYS_socket, AF_UNIX, SOCK_STREAM, 0);
    CHECK(fd >= 0, "create Unix stream listener");
    if (fd < 0) return;
    struct sockaddr_un address = {.sun_family = AF_UNIX};
    int length = snprintf(address.sun_path + 1, sizeof(address.sun_path) - 1,
                          "starry-inq-%d", getpid());
    long bound = syscall(SYS_bind, fd, &address,
                         offsetof(struct sockaddr_un, sun_path) + 1 + length);
    CHECK_RET(bound, 0, "bind Unix receive queue listener");
    if (bound == 0) {
        check_available(fd, 0);
        CHECK_RET(syscall(SYS_listen, fd, 1), 0, "listen on Unix socket");
        int available = -1;
        errno = 0;
        CHECK(syscall(SYS_ioctl, fd, FIONREAD, &available) == -1 && errno == EINVAL,
              "FIONREAD rejects a listening Unix socket with EINVAL");
    }
    close(fd);
}

static ssize_t send_with_cmsg(int s, const char *buf, size_t len, int fd)
{
    struct iovec iov = { .iov_base = (void *)buf, .iov_len = len };
    char cbuf[CMSG_SPACE(sizeof(int))];
    memset(cbuf, 0, sizeof(cbuf));
    struct msghdr mh = {0};
    mh.msg_iov = &iov;
    mh.msg_iovlen = 1;
    mh.msg_control = cbuf;
    mh.msg_controllen = sizeof(cbuf);
    struct cmsghdr *cmh = CMSG_FIRSTHDR(&mh);
    cmh->cmsg_level = SOL_SOCKET;
    cmh->cmsg_type = SCM_RIGHTS;
    cmh->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(cmh), &fd, sizeof(int));
    mh.msg_controllen = cmh->cmsg_len;
    return sendmsg(s, &mh, 0);
}

static ssize_t recvmsg_with_cmsg(int s, char *buf, size_t len,
                                 char *cbuf, size_t cbuf_len,
                                 struct msghdr *mh_out, int flags)
{
    struct iovec iov = { .iov_base = buf, .iov_len = len };
    memset(mh_out, 0, sizeof(*mh_out));
    mh_out->msg_iov = &iov;
    mh_out->msg_iovlen = 1;
    mh_out->msg_control = cbuf;
    mh_out->msg_controllen = cbuf_len;
    return recvmsg(s, mh_out, flags);
}

int main(void)
{
    TEST_START("Unix receive queues and non-consuming stream MSG_PEEK with rights");

    check_receive_queue(SOCK_STREAM);
    check_receive_queue(SOCK_DGRAM);
    check_listener_queue();

    int sv[2];
    CHECK_RET(socketpair(AF_UNIX, SOCK_STREAM, 0, sv), 0, "socketpair");

    int payload_fd = open("/dev/null", O_RDONLY);
    CHECK(payload_fd >= 0, "open /dev/null");

    /* Send 4 bytes "PEEK" with a SCM_RIGHTS cmsg attached. */
    CHECK_RET(send_with_cmsg(sv[0], "PEEK", 4, payload_fd), 4, "sendmsg PEEK+cmsg");

    /* First recv with MSG_PEEK: returns the data WITHOUT consuming the record,
     * and delivers a DUPLICATE of the SCM_RIGHTS fd. Linux net/unix/af_unix.c
     * unix_peek_fds() -> scm_fp_dup() clones the fd list on peek (the record
     * keeps its own fds so the next consuming recv delivers them again). */
    char rxbuf[16];
    char rcbuf[CMSG_SPACE(sizeof(int))];
    struct msghdr mh1;
    ssize_t r1 = recvmsg_with_cmsg(sv[1], rxbuf, sizeof(rxbuf),
                                   rcbuf, sizeof(rcbuf), &mh1, MSG_PEEK);
    CHECK(r1 == 4, "recvmsg(MSG_PEEK) returns 4 bytes");
    CHECK(memcmp(rxbuf, "PEEK", 4) == 0, "MSG_PEEK delivers correct payload");
    struct cmsghdr *cmh1 = CMSG_FIRSTHDR(&mh1);
    CHECK(cmh1 != NULL, "MSG_PEEK delivers a duplicated SCM_RIGHTS cmsg");
    if (cmh1 != NULL) {
        CHECK(cmh1->cmsg_level == SOL_SOCKET, "peek cmsg_level == SOL_SOCKET");
        CHECK(cmh1->cmsg_type == SCM_RIGHTS, "peek cmsg_type == SCM_RIGHTS");
        int peek_fd = -1;
        memcpy(&peek_fd, CMSG_DATA(cmh1), sizeof(int));
        CHECK(peek_fd >= 0, "peeked fd is valid (duplicated, usable)");
        if (peek_fd >= 0) {
            close(peek_fd);
        }
    }

    /* Second recv WITHOUT MSG_PEEK: must observe the same bytes
     * (since peek did not advance the read index) AND deliver the
     * cmsg that peek left in place. */
    memset(rxbuf, 0, sizeof(rxbuf));
    char rcbuf2[CMSG_SPACE(sizeof(int))];
    struct msghdr mh2;
    ssize_t r2 = recvmsg_with_cmsg(sv[1], rxbuf, sizeof(rxbuf),
                                   rcbuf2, sizeof(rcbuf2), &mh2, 0);
    CHECK(r2 == 4, "follow-up recvmsg() returns the same 4 bytes");
    CHECK(memcmp(rxbuf, "PEEK", 4) == 0, "follow-up recvmsg delivers same payload");
    struct cmsghdr *cmh2 = CMSG_FIRSTHDR(&mh2);
    CHECK(cmh2 != NULL, "follow-up recvmsg delivers SCM_RIGHTS cmsg");
    if (cmh2 != NULL) {
        CHECK(cmh2->cmsg_level == SOL_SOCKET, "cmsg_level == SOL_SOCKET");
        CHECK(cmh2->cmsg_type == SCM_RIGHTS, "cmsg_type == SCM_RIGHTS");
        int rx_fd = -1;
        memcpy(&rx_fd, CMSG_DATA(cmh2), sizeof(int));
        CHECK(rx_fd >= 0, "received fd is valid");
        if (rx_fd >= 0) {
            close(rx_fd);
        }
    }

    /* A third recv with MSG_PEEK after the data has been consumed
     * must report empty (WouldBlock) rather than a stale read. */
    char tail[8];
    ssize_t r3 = recv(sv[1], tail, sizeof(tail), MSG_PEEK | MSG_DONTWAIT);
    CHECK(r3 == -1 && errno == EAGAIN,
          "MSG_PEEK|MSG_DONTWAIT after drain returns -1/EAGAIN");

    close(payload_fd);
    close(sv[0]);
    close(sv[1]);

    TEST_DONE();
}
