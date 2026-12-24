// SPDX-License-Identifier: GPL-2.0
//
// AF_NETLINK / NETLINK_KOBJECT_UEVENT smoke test.  This is the libudev
// monitor path: socket() with SOCK_RAW + protocol 15, bind() with a
// non-zero nl_groups bitmask to subscribe, setsockopt SO_RCVBUF to size
// the buffer, and a non-blocking read that should return EAGAIN when no
// uevents have been broadcast. The userspace group also transports events
// between udev and subscribers.

#include "test_framework.h"

#include <fcntl.h>
#include <sched.h>
#include <sys/socket.h>
#include <sys/types.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef AF_NETLINK
#define AF_NETLINK 16
#endif
#ifndef NETLINK_KOBJECT_UEVENT
#define NETLINK_KOBJECT_UEVENT 15
#endif
#ifndef SO_RCVBUF
#define SO_RCVBUF 8
#endif
#ifndef SOL_NETLINK
#define SOL_NETLINK 270
#endif
#ifndef NETLINK_ADD_MEMBERSHIP
#define NETLINK_ADD_MEMBERSHIP 1
#endif
#ifndef SOL_SOCKET
#define SOL_SOCKET 1
#endif

struct sockaddr_nl_inl {
    unsigned short nl_family;
    unsigned short nl_pad;
    unsigned int   nl_pid;
    unsigned int   nl_groups;
};

static void check_protocol_ports(int protocol) {
    int first = socket(AF_NETLINK, SOCK_RAW, protocol);
    int second = socket(AF_NETLINK, SOCK_RAW, protocol);
    int duplicate = socket(AF_NETLINK, SOCK_RAW, protocol);
    CHECK(first >= 0 && second >= 0 && duplicate >= 0, "open protocol binding peers");
    if (first >= 0 && second >= 0 && duplicate >= 0) {
        struct sockaddr_nl_inl address = {.nl_family = AF_NETLINK};
        CHECK_RET(bind(first, (struct sockaddr *)&address, sizeof(address)), 0,
                  "automatically bind the first protocol socket");
        CHECK_RET(bind(second, (struct sockaddr *)&address, sizeof(address)), 0,
                  "automatically bind the second protocol socket");
        struct sockaddr_nl_inl peer = {0};
        socklen_t length = sizeof(address);
        CHECK_RET(getsockname(first, (struct sockaddr *)&address, &length), 0,
                  "query first protocol port");
        length = sizeof(peer);
        CHECK_RET(getsockname(second, (struct sockaddr *)&peer, &length), 0,
                  "query second protocol port");
        CHECK(address.nl_pid && peer.nl_pid && address.nl_pid != peer.nl_pid,
              "every supported protocol assigns distinct automatic ports");
        CHECK_ERR(bind(duplicate, (struct sockaddr *)&address, sizeof(address)), EADDRINUSE,
                  "every supported protocol rejects an occupied explicit port");
        close(first);
        first = -1;
        CHECK_RET(bind(duplicate, (struct sockaddr *)&address, sizeof(address)), 0,
                  "closing the socket releases its protocol port");
    }
    if (first >= 0) close(first);
    if (second >= 0) close(second);
    if (duplicate >= 0) close(duplicate);
}

static void test_membership_before_autobind(void) {
    int sender = socket(AF_NETLINK, SOCK_RAW, NETLINK_KOBJECT_UEVENT);
    int receiver = socket(AF_NETLINK, SOCK_RAW, NETLINK_KOBJECT_UEVENT);
    CHECK(sender >= 0 && receiver >= 0, "open unbound userspace event peers");
    if (sender < 0 || receiver < 0) {
        if (sender >= 0) close(sender);
        if (receiver >= 0) close(receiver);
        return;
    }
    int group_number = 2;
    CHECK_RET(setsockopt(sender, SOL_NETLINK, NETLINK_ADD_MEMBERSHIP,
                         &group_number, sizeof(group_number)), 0,
              "subscribe sender before its automatic bind");
    CHECK_RET(setsockopt(receiver, SOL_NETLINK, NETLINK_ADD_MEMBERSHIP,
                         &group_number, sizeof(group_number)), 0,
              "subscribe receiver without binding a port");
    struct sockaddr_nl_inl address = {0};
    socklen_t address_len = sizeof(address);
    CHECK_RET(getsockname(receiver, (struct sockaddr *)&address, &address_len), 0,
              "query an unbound subscribed socket");
    CHECK(address.nl_pid == 0 && address.nl_groups == 2,
          "membership does not bind a port and is visible before bind");
    const struct sockaddr_nl_inl group = {.nl_family = AF_NETLINK, .nl_groups = 2};
    const char message[] = "membership before automatic bind";
    char buffer[128];
    CHECK_RET(sendto(sender, message, sizeof(message), 0,
                     (const struct sockaddr *)&group, sizeof(group)), sizeof(message),
              "send allocates the first subscribed socket port");
    ssize_t n = recv(receiver, buffer, sizeof(buffer), MSG_DONTWAIT);
    CHECK(n == -1 && errno == EAGAIN,
          "a subscribed socket without a port does not receive multicast");
    address_len = sizeof(address);
    CHECK_RET(getsockname(sender, (struct sockaddr *)&address, &address_len), 0,
              "query the automatically assigned sender port");
    CHECK(address.nl_pid != 0 && address.nl_groups == 2,
          "automatic port allocation preserves existing memberships");
    int target = socket(AF_NETLINK, SOCK_RAW, NETLINK_KOBJECT_UEVENT);
    CHECK(target >= 0, "open an addressed multicast recipient");
    if (target >= 0) {
        struct sockaddr_nl_inl destination = {.nl_family = AF_NETLINK, .nl_groups = 2};
        CHECK_RET(bind(target, (struct sockaddr *)&destination, sizeof(destination)), 0,
                  "bind the addressed multicast recipient");
        socklen_t destination_len = sizeof(destination);
        CHECK_RET(getsockname(target, (struct sockaddr *)&destination, &destination_len), 0,
                  "query the multicast unicast destination");
        CHECK_RET(sendto(sender, message, sizeof(message), 0,
                         (const struct sockaddr *)&destination, sizeof(destination)), sizeof(message),
                  "send to a nonzero unicast port and multicast group together");
        struct sockaddr_nl_inl source = {0};
        socklen_t source_len = sizeof(source);
        n = recvfrom(receiver, buffer, sizeof(buffer), MSG_DONTWAIT,
                     (struct sockaddr *)&source, &source_len);
        CHECK(n == sizeof(message) && memcmp(buffer, message, sizeof(message)) == 0,
              "an unbound subscriber receives multicast when the excluded port is nonzero");
        CHECK(source_len == sizeof(source) && source.nl_pid == address.nl_pid &&
              source.nl_groups == 2, "unbound subscriber receives source port and group");
        CHECK_RET(recv(target, buffer, sizeof(buffer), MSG_DONTWAIT), sizeof(message),
                  "the addressed recipient receives one datagram");
        CHECK_ERR(recv(target, buffer, sizeof(buffer), MSG_DONTWAIT), EAGAIN,
                  "unicast and multicast do not duplicate the addressed datagram");
        close(target);
    }

    CHECK_RET(sendto(receiver, message, sizeof(message), 0,
                     (const struct sockaddr *)&group, sizeof(group)), sizeof(message),
              "reply from the second automatically bound subscriber");
    n = recv(sender, buffer, sizeof(buffer), MSG_DONTWAIT);
    CHECK(n == sizeof(message) && memcmp(buffer, message, sizeof(message)) == 0,
          "the automatically bound sender remains subscribed");
    close(receiver);
    close(sender);
}

static void test_namespace_owned_events(void) {
    int inherited = socket(AF_NETLINK, SOCK_RAW, NETLINK_KOBJECT_UEVENT);
    CHECK(inherited >= 0, "open an event socket in the original network namespace");
    if (inherited < 0)
        return;
    fflush(NULL);
    pid_t child = fork();
    CHECK(child >= 0, "fork a private event namespace observer");
    if (child == 0) {
        __fail = 0;
        CHECK_RET(syscall(SYS_unshare, CLONE_NEWUSER | CLONE_NEWNET), 0,
                  "create user-owned network namespace");
        if (__fail)
            _exit(1);
        const struct sockaddr_nl_inl destination = {
            .nl_family = AF_NETLINK, .nl_pid = 1,
        };
        const char message[] = "namespace event";
        CHECK_ERR(syscall(SYS_sendto, inherited, message, sizeof(message), 0,
                          &destination, sizeof(destination)), EPERM,
                  "local capability cannot send through an inherited original-namespace socket");
        test_membership_before_autobind();
        fflush(NULL);
        _exit(__fail ? 1 : 0);
    }
    if (child > 0) {
        int status = 0;
        CHECK_RET(waitpid(child, &status, 0), child, "reap private event namespace observer");
        CHECK(WIFEXITED(status) && WEXITSTATUS(status) == 0,
              "private event exchange succeeds without changing socket namespace ownership");
    }
    close(inherited);
}

int main(void) {
    TEST_START("netlink uevent");
    check_protocol_ports(0);
    check_protocol_ports(16);
    check_protocol_ports(NETLINK_KOBJECT_UEVENT);
    test_membership_before_autobind();
    test_namespace_owned_events();

    int fd = socket(AF_NETLINK, SOCK_RAW, NETLINK_KOBJECT_UEVENT);
    CHECK(fd >= 0,
          "socket(AF_NETLINK, SOCK_RAW, NETLINK_KOBJECT_UEVENT)");
    if (fd < 0) {
        TEST_DONE();
    }

    int rcvbuf = 256 * 1024;
    CHECK_RET(setsockopt(fd, SOL_SOCKET, SO_RCVBUF,
                         &rcvbuf, sizeof(rcvbuf)),
              0, "setsockopt(SO_RCVBUF)");

    struct sockaddr_nl_inl addr = {0};
    addr.nl_family = AF_NETLINK;
    addr.nl_pid = 0;
    addr.nl_groups = 1;  // group 1 = "kernel" uevent broadcasts
    CHECK_RET(bind(fd, (struct sockaddr *)&addr, sizeof(addr)), 0,
              "bind(nl_groups=1)");

    struct sockaddr_nl_inl got = {0};
    socklen_t slen = sizeof(got);
    CHECK_RET(getsockname(fd, (struct sockaddr *)&got, &slen), 0,
              "getsockname");
    CHECK(got.nl_groups == 1, "getsockname preserves nl_groups");

    // No emitter has fired in the test boot — non-blocking read must
    // report EAGAIN, not block, not crash.
    int fl = fcntl(fd, F_GETFL, 0);
    CHECK_RET(fcntl(fd, F_SETFL, fl | O_NONBLOCK), 0, "F_SETFL O_NONBLOCK");

    char buf[8192];
    errno = 0;
    ssize_t n = read(fd, buf, sizeof(buf));
    CHECK(n == -1 && (errno == EAGAIN || errno == EWOULDBLOCK),
          "empty uevent queue → EAGAIN");

    // The same process can listen on multiple ports in the same protocol.
    int fd2 = socket(AF_NETLINK, SOCK_RAW, NETLINK_KOBJECT_UEVENT);
    CHECK(fd2 >= 0, "second uevent socket");
    if (fd2 >= 0) {
        struct sockaddr_nl_inl a2 = {0};
        a2.nl_family = AF_NETLINK;
        a2.nl_groups = 2;
        CHECK_RET(bind(fd2, (struct sockaddr *)&a2, sizeof(a2)), 0,
                  "second bind(nl_groups=2)");
        socklen_t a2len = sizeof(a2);
        CHECK_RET(getsockname(fd2, (struct sockaddr *)&a2, &a2len), 0,
                  "get the second socket's port");
        CHECK(got.nl_pid != 0 && a2.nl_pid != 0 && got.nl_pid != a2.nl_pid,
              "automatic ports are unique for sockets of the same process");

        const struct sockaddr_nl_inl group = {.nl_family = AF_NETLINK, .nl_groups = 2};
        const char message[] = "udev multicast test";
        CHECK_RET(sendto(fd, message, sizeof(message), 0,
                         (const struct sockaddr *)&group, sizeof(group)),
                  sizeof(message), "send to the userspace event group");
        struct sockaddr_nl_inl sender = {0};
        socklen_t sender_len = sizeof(sender);
        n = recvfrom(fd2, buf, sizeof(buf), MSG_DONTWAIT,
                      (struct sockaddr *)&sender, &sender_len);
        CHECK(n == sizeof(message) && memcmp(buf, message, sizeof(message)) == 0,
              "the subscribed peer receives exactly one original datagram");
        CHECK(sender.nl_pid == got.nl_pid && sender.nl_groups == group.nl_groups,
              "peer datagram preserves sender port and multicast group");
        close(fd2);
    }

    close(fd);
    TEST_DONE();
}
