// bugfix-netlink-short-copy: a netlink receive whose user copy straddles into
// a PROT_NONE page must report EFAULT and consume the faulting datagram; only
// a declared-capacity shortfall is a truncation.
//
// Linux net/netlink/af_netlink.c (netlink_recvmsg) propagates
// skb_copy_datagram_msg faults as -EFAULT and frees the datagram (取出即
// 消费); a capacity shortfall alone raises MSG_TRUNC / returns the short
// count. The old StarryOS path reported the fault's copied prefix as a
// successful short datagram with MSG_TRUNC.
#define _GNU_SOURCE

#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/uio.h>
#include <unistd.h>

#ifndef AF_NETLINK
#define AF_NETLINK 16
#endif

#define NETLINK_ROUTE 0
#define NLM_F_REQUEST 0x01
#define NLMSG_ERROR 2
#define RTM_GETROUTE 26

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

static void check(int condition, const char *message)
{
    if (condition) {
        ++passed;
        printf("PASS: %s\n", message);
    } else {
        ++failed;
        printf("FAIL: %s (errno=%d)\n", message, errno);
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

/* Receives one datagram into a clean buffer and reports its nlmsg_seq. */
static int recv_ack_seq(int fd, int flags)
{
    char buffer[512];
    ssize_t got = recvfrom(fd, buffer, sizeof(buffer), flags, NULL, NULL);
    if (got < (ssize_t)sizeof(struct nlmsghdr_local)) {
        return -1;
    }
    struct nlmsghdr_local header;
    memcpy(&header, buffer, sizeof(header));
    return (int)header.nlmsg_seq;
}

int main(void)
{
    long page = sysconf(_SC_PAGESIZE);
    char *area = mmap(NULL, (size_t)page * 2, PROT_READ | PROT_WRITE,
                      MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (area == MAP_FAILED) {
        printf("FAIL: mmap errno=%d\n", errno);
        printf("TEST FAILED\n");
        return 1;
    }
    if (mprotect(area + page, (size_t)page, PROT_NONE) != 0) {
        printf("FAIL: mprotect errno=%d\n", errno);
        printf("TEST FAILED\n");
        return 1;
    }

    int probe = open_route_socket();
    check(probe >= 0, "create a NETLINK_ROUTE socket");
    if (probe < 0) {
        printf("RESULT: %d passed / %d failed\n", passed, failed);
        printf("TEST FAILED\n");
        return 1;
    }
    close(probe);
    int fd = open_route_socket();

    /* 1. Scalar recvfrom (VmBytesMut): four writable bytes before the
     * PROT_NONE page tear the copy. Linux returns -1/EFAULT and frees the
     * datagram, so the retry must see the NEXT ack, never a replay. */
    check(send_ack_request(fd, 1), "queue ack 1 for the scalar torn copy");
    errno = 0;
    ssize_t ret = recvfrom(fd, area + page - 4, 4096, 0, NULL, NULL);
    check(ret == -1 && errno == EFAULT,
          "scalar recvfrom torn copy reports -1/EFAULT");
    check(send_ack_request(fd, 2), "queue ack 2 after the scalar torn copy");
    check(recv_ack_seq(fd, 0) == 2,
          "faulted datagram is consumed, not replayed");

    /* 2. Vectored recvmsg (IoVectorBufIo): the iovec straddles into the
     * PROT_NONE page; the same EFAULT rule applies. */
    check(send_ack_request(fd, 3), "queue ack 3 for the vectored torn copy");
    struct iovec iov[2];
    iov[0].iov_base = area + page - 2;
    iov[0].iov_len = 2;
    iov[1].iov_base = area + page;
    iov[1].iov_len = 64;
    struct msghdr msg;
    memset(&msg, 0, sizeof(msg));
    msg.msg_iov = iov;
    msg.msg_iovlen = 2;
    errno = 0;
    ret = recvmsg(fd, &msg, 0);
    check(ret == -1 && errno == EFAULT,
          "vectored recvmsg torn copy reports -1/EFAULT");
    check(send_ack_request(fd, 4), "queue ack 4 after the vectored torn copy");
    check(recv_ack_seq(fd, 0) == 4,
          "faulted datagram is consumed, not replayed");

    /* 3. Capacity truncation is not an error: a clean short buffer returns
     * the short count, MSG_TRUNC reports the full length, and recvmsg raises
     * the MSG_TRUNC flag. */
    char small[4];
    check(send_ack_request(fd, 5), "queue ack 5 for the capacity shortfall");
    errno = 0;
    ret = recvfrom(fd, small, sizeof(small), 0, NULL, NULL);
    check(ret == (ssize_t)sizeof(small),
          "capacity shortfall returns the short count");
    check(send_ack_request(fd, 6), "queue ack 6 for MSG_TRUNC");
    errno = 0;
    ret = recvfrom(fd, small, sizeof(small), MSG_TRUNC, NULL, NULL);
    check(ret > (ssize_t)sizeof(small),
          "MSG_TRUNC reports the full datagram length");
    check(send_ack_request(fd, 7), "queue ack 7 for the MSG_TRUNC flag");
    struct iovec small_iov;
    small_iov.iov_base = small;
    small_iov.iov_len = sizeof(small);
    memset(&msg, 0, sizeof(msg));
    msg.msg_iov = &small_iov;
    msg.msg_iovlen = 1;
    errno = 0;
    ret = recvmsg(fd, &msg, 0);
    check(ret == (ssize_t)sizeof(small), "recvmsg capacity shortfall copies 4");
    check((msg.msg_flags & MSG_TRUNC) != 0,
          "recvmsg raises MSG_TRUNC on capacity truncation");

    /* 4. MSG_PEEK: a torn peek reports EFAULT and keeps the datagram for the
     * next receive (Linux does not unlink the skb on a peek). */
    check(send_ack_request(fd, 8), "queue ack 8 for the torn peek");
    errno = 0;
    ret = recvfrom(fd, area + page - 4, 4096, MSG_PEEK, NULL, NULL);
    check(ret == -1 && errno == EFAULT,
          "torn MSG_PEEK reports -1/EFAULT");
    check(recv_ack_seq(fd, MSG_PEEK) == 8,
          "torn peek keeps the datagram");
    check(recv_ack_seq(fd, 0) == 8,
          "the peeked datagram is consumed by the real receive");

    /* 5. A zero-length buffer is a capacity truncation, not an error:
     * recvmsg returns 0 and raises MSG_TRUNC. */
    check(send_ack_request(fd, 9), "queue ack 9 for the zero-length buffer");
    struct iovec empty_iov;
    empty_iov.iov_base = area;
    empty_iov.iov_len = 0;
    memset(&msg, 0, sizeof(msg));
    msg.msg_iov = &empty_iov;
    msg.msg_iovlen = 1;
    errno = 0;
    ret = recvmsg(fd, &msg, 0);
    check(ret == 0, "zero-length recvmsg returns 0");
    check((msg.msg_flags & MSG_TRUNC) != 0,
          "zero-length recvmsg raises MSG_TRUNC");

    /* 6. recvmmsg, the third receive entry point, follows the same rules as
     * recvfrom/recvmsg: a torn copy reports EFAULT and consumes the
     * datagram, and the next clean receive sees the following ack. */
    check(send_ack_request(fd, 10), "queue ack 10 for the recvmmsg torn copy");
    struct mmsghdr mmsg;
    struct iovec miov[2];
    miov[0].iov_base = area + page - 2;
    miov[0].iov_len = 2;
    miov[1].iov_base = area + page;
    miov[1].iov_len = 64;
    memset(&mmsg, 0, sizeof(mmsg));
    mmsg.msg_hdr.msg_iov = miov;
    mmsg.msg_hdr.msg_iovlen = 2;
    errno = 0;
    ret = recvmmsg(fd, &mmsg, 1, 0, NULL);
    check(ret == -1 && errno == EFAULT,
          "recvmmsg torn copy reports -1/EFAULT");
    check(send_ack_request(fd, 11), "queue ack 11 after the recvmmsg torn copy");
    char clean[512];
    struct iovec clean_iov;
    clean_iov.iov_base = clean;
    clean_iov.iov_len = sizeof(clean);
    memset(&mmsg, 0, sizeof(mmsg));
    mmsg.msg_hdr.msg_iov = &clean_iov;
    mmsg.msg_hdr.msg_iovlen = 1;
    ret = recvmmsg(fd, &mmsg, 1, 0, NULL);
    check(ret == 1, "recvmmsg clean receive returns one datagram");
    if (ret == 1) {
        struct nlmsghdr_local clean_header;
        memcpy(&clean_header, clean, sizeof(clean_header));
        check(clean_header.nlmsg_seq == 11,
              "recvmmsg datagram is consumed, not replayed");
    }

    close(fd);
    printf("RESULT: %d passed / %d failed\n", passed, failed);
    if (failed == 0) {
        printf("TEST PASSED\n");
        return 0;
    }
    printf("TEST FAILED\n");
    return 1;
}
