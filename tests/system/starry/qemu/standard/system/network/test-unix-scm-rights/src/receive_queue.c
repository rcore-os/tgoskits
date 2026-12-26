#include "test_framework.h"
#include <sys/socket.h>
#include <sys/uio.h>
#include <unistd.h>
#include <string.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <sys/syscall.h>

static void observe_empty_rights(int type, int mode)
{
    int pair[2] = {-1, -1};
    if (syscall(SYS_socketpair, AF_UNIX, type, 0, pair) != 0) {
        CHECK(0, "create Unix ancillary probe endpoints");
        return;
    }
    int source = open("/dev/null", O_RDONLY);
    CHECK(source >= 0, "open ancillary source descriptor");
    if (source < 0) { close(pair[0]); close(pair[1]); return; }
    char payload = 'H';
    struct iovec input = {.iov_base = &payload, .iov_len = 1};
    union { struct cmsghdr aligned; unsigned char bytes[64]; } sent = {0}, received = {0};
    struct msghdr outgoing = {.msg_iov = &input, .msg_iovlen = 1};
    if (mode != 0) {
        outgoing.msg_control = sent.bytes;
        outgoing.msg_controllen = CMSG_SPACE(0);
        struct cmsghdr *empty = CMSG_FIRSTHDR(&outgoing);
        empty->cmsg_level = SOL_SOCKET;
        empty->cmsg_type = SCM_RIGHTS;
        empty->cmsg_len = CMSG_LEN(0);
        if (mode == 2) {
            outgoing.msg_controllen += CMSG_SPACE(sizeof(int));
            struct cmsghdr *rights = (void *)(sent.bytes + CMSG_SPACE(0));
            rights->cmsg_level = SOL_SOCKET;
            rights->cmsg_type = SCM_RIGHTS;
            rights->cmsg_len = CMSG_LEN(sizeof(int));
            memcpy(CMSG_DATA(rights), &source, sizeof(source));
        }
    }
    long sent_count = syscall(SYS_sendmsg, pair[0], &outgoing, 0);
    CHECK_RET(sent_count, 1, "send header with zero or one descriptor");
    char result = 0;
    struct iovec output = {.iov_base = &result, .iov_len = 1};
    struct msghdr incoming = {
        .msg_iov = &output, .msg_iovlen = 1,
        .msg_control = received.bytes, .msg_controllen = CMSG_SPACE(sizeof(int)),
    };
    errno = 0;
    long count = syscall(SYS_recvmsg, pair[1], &incoming, MSG_DONTWAIT);
    int receive_errno = errno, descriptor_count = 0;
    if (count >= 0) {
        for (struct cmsghdr *header = CMSG_FIRSTHDR(&incoming); header != NULL;
             header = CMSG_NXTHDR(&incoming, header)) {
            if (header->cmsg_level == SOL_SOCKET && header->cmsg_type == SCM_RIGHTS &&
                header->cmsg_len >= CMSG_LEN(0)) {
                size_t descriptors = (header->cmsg_len - CMSG_LEN(0)) / sizeof(int);
                for (size_t index = 0; index < descriptors; ++index) {
                    int fd;
                    memcpy(&fd, CMSG_DATA(header) + index * sizeof(int), sizeof(fd));
                    if (fd >= 0) { ++descriptor_count; close(fd); }
                }
            }
        }
    }
    printf("EMPTY_RIGHTS_OBSERVE {\"type\":%d,\"mode\":%d,\"sent\":%ld,\"received\":%ld,\"errno\":%d,\"flags\":%d,\"controllen\":%zu,\"fds\":%d}\n",
           type, mode, sent_count, count, receive_errno, incoming.msg_flags,
           (size_t)incoming.msg_controllen, descriptor_count);
    CHECK(count == 1 && result == 'H', "empty ancillary content preserves the payload");
    CHECK((incoming.msg_flags & MSG_CTRUNC) == 0, "empty rights do not report control truncation");
    CHECK(descriptor_count == (mode == 2), "empty rights do not suppress a following descriptor");
    CHECK(incoming.msg_controllen == (mode == 2 ? CMSG_SPACE(sizeof(int)) : 0),
          "only actual descriptors occupy receive control space");
    close(source);
    close(pair[0]);
    close(pair[1]);
}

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


int test_receive_queue(void)
{
    TEST_START("test receive queue");
    const int types[] = {SOCK_SEQPACKET, SOCK_STREAM, SOCK_DGRAM};
    for (size_t index = 0; index < sizeof(types) / sizeof(types[0]); ++index)
        for (int mode = 0; mode < 3; ++mode)
            observe_empty_rights(types[index], mode);
    check_receive_queue(SOCK_STREAM);
    check_receive_queue(SOCK_DGRAM);
    check_listener_queue();

    TEST_DONE();
}
