// bugfix-packet-short-copy: an AF_PACKET receive whose user copy straddles
// into a PROT_NONE page must report EFAULT and consume the faulting packet;
// only a declared-capacity shortfall is a short read.
//
// Linux net/packet/af_packet.c (packet_recvmsg) propagates
// skb_copy_datagram_msg faults as -EFAULT and frees the skb; a capacity
// shortfall alone reports the short count (and MSG_TRUNC). The old StarryOS
// path returned the fault's copied prefix as a successful short packet.
//
// The kernel models one synthetic ARP peer; each request carries a distinct
// sender protocol address that the reply echoes, so "consumed, not replayed"
// is observable across receives.
#define _GNU_SOURCE

#include <arpa/inet.h>
#include <errno.h>
#include <net/if.h>
#include <net/if_arp.h>
#include <netinet/if_ether.h>
#include <netpacket/packet.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/uio.h>
#include <unistd.h>

#ifndef AF_PACKET
#define AF_PACKET 17
#endif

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

static void fill_arp_request(unsigned char request[28], const unsigned char sender_hw[ETH_ALEN],
                             const unsigned char sender_ip[4], const unsigned char target_ip[4])
{
    memset(request, 0, 28);
    request[0] = 0x00;
    request[1] = 0x01;
    request[2] = 0x08;
    request[3] = 0x00;
    request[4] = ETH_ALEN;
    request[5] = 4;
    request[6] = 0x00;
    request[7] = 0x01;
    memcpy(&request[8], sender_hw, ETH_ALEN);
    memcpy(&request[14], sender_ip, 4);
    memcpy(&request[24], target_ip, 4);
}

/* Sends one ARP request whose echoed sender IP marks the reply; the marker
 * byte `tag` is what the reply must carry at offset 27. */
static int send_marked_request(int fd, const struct sockaddr_ll *local,
                               const struct sockaddr_ll *peer,
                               const unsigned char target_ip[4], unsigned char tag)
{
    unsigned char request[28];
    unsigned char sender_ip[4] = {10, 0, 2, tag};
    fill_arp_request(request, local->sll_addr, sender_ip, target_ip);
    ssize_t sent = sendto(fd, request, sizeof(request), 0,
                          (const struct sockaddr *)peer, sizeof(*peer));
    return sent == (ssize_t)sizeof(request);
}

/* Receives one reply into a clean buffer and reports the sender-IP tag byte
 * (the last byte of the echoed sender protocol address). */
static int recv_reply_tag(int fd)
{
    unsigned char reply[64];
    ssize_t got = recvfrom(fd, reply, sizeof(reply), 0, NULL, NULL);
    if (got < 28) {
        return -1;
    }
    return reply[27];
}

int main(void)
{
    printf("=== bugfix-packet-short-copy ===\n");

    int fd = socket(AF_PACKET, SOCK_DGRAM, 0);
    if (fd < 0 && (errno == EPERM || errno == EACCES)) {
        printf("SKIP: AF_PACKET requires CAP_NET_RAW on Linux\n");
        printf("TEST PASSED\n");
        return 0;
    }
    if (fd < 0) {
        printf("FAIL: socket(AF_PACKET) errno=%d\n", errno);
        printf("TEST FAILED\n");
        return 1;
    }

    struct ifreq ifr;
    memset(&ifr, 0, sizeof(ifr));
    strncpy(ifr.ifr_name, "eth0", IFNAMSIZ - 1);
    if (ioctl(fd, SIOCGIFINDEX, &ifr) != 0) {
        printf("FAIL: SIOCGIFINDEX eth0 errno=%d\n", errno);
        printf("TEST FAILED\n");
        return 1;
    }
    int ifindex = ifr.ifr_ifindex;

    struct sockaddr_ll local;
    memset(&local, 0, sizeof(local));
    local.sll_family = AF_PACKET;
    local.sll_protocol = htons(ETH_P_ARP);
    local.sll_ifindex = ifindex;
    if (bind(fd, (struct sockaddr *)&local, sizeof(local)) != 0) {
        printf("FAIL: bind AF_PACKET eth0 errno=%d\n", errno);
        printf("TEST FAILED\n");
        return 1;
    }
    socklen_t local_len = sizeof(local);
    memset(&local, 0, sizeof(local));
    if (getsockname(fd, (struct sockaddr *)&local, &local_len) != 0) {
        printf("FAIL: getsockname AF_PACKET errno=%d\n", errno);
        printf("TEST FAILED\n");
        return 1;
    }

    struct sockaddr_ll peer = local;
    memset(peer.sll_addr, 0xff, ETH_ALEN);

    const unsigned char gateway_ip[4] = {10, 0, 2, 2};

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

    /* 1. Scalar recvfrom (VmBytesMut): four writable bytes before the
     * PROT_NONE page tear the copy. Linux returns -1/EFAULT and frees the
     * packet, so the next receive must see the NEXT reply, never a replay. */
    check(send_marked_request(fd, &local, &peer, gateway_ip, 201),
          "queue reply tag 201 for the scalar torn copy");
    errno = 0;
    ssize_t ret = recvfrom(fd, area + page - 4, 64, 0, NULL, NULL);
    check(ret == -1 && errno == EFAULT,
          "scalar recvfrom torn copy reports -1/EFAULT");
    check(send_marked_request(fd, &local, &peer, gateway_ip, 202),
          "queue reply tag 202 after the scalar torn copy");
    check(recv_reply_tag(fd) == 202,
          "faulted packet is consumed, not replayed");

    /* 2. Vectored recvmsg (IoVectorBufIo): the iovec straddles into the
     * PROT_NONE page; the same EFAULT rule applies. */
    check(send_marked_request(fd, &local, &peer, gateway_ip, 203),
          "queue reply tag 203 for the vectored torn copy");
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
    check(send_marked_request(fd, &local, &peer, gateway_ip, 204),
          "queue reply tag 204 after the vectored torn copy");
    check(recv_reply_tag(fd) == 204,
          "faulted packet is consumed, not replayed");

    /* 3. Capacity truncation is not an error: a clean short buffer returns
     * the short count, and recvmsg raises the MSG_TRUNC flag (Linux
     * packet_recvmsg). */
    char small[8];
    check(send_marked_request(fd, &local, &peer, gateway_ip, 205),
          "queue reply tag 205 for the capacity shortfall");
    errno = 0;
    ret = recvfrom(fd, small, sizeof(small), 0, NULL, NULL);
    check(ret == (ssize_t)sizeof(small),
          "capacity shortfall returns the short count");
    check(send_marked_request(fd, &local, &peer, gateway_ip, 206),
          "queue reply tag 206 for the truncation flag");
    struct iovec small_iov;
    small_iov.iov_base = small;
    small_iov.iov_len = sizeof(small);
    memset(&msg, 0, sizeof(msg));
    msg.msg_iov = &small_iov;
    msg.msg_iovlen = 1;
    errno = 0;
    ret = recvmsg(fd, &msg, 0);
    check(ret == (ssize_t)sizeof(small), "recvmsg capacity shortfall copies 8");
    check((msg.msg_flags & MSG_TRUNC) != 0,
          "recvmsg raises MSG_TRUNC on capacity truncation");

    /* 4. recvmmsg, the third receive entry point, follows the same rules:
     * a torn copy reports EFAULT and consumes the frame, and the next clean
     * receive sees the following reply. */
    check(send_marked_request(fd, &local, &peer, gateway_ip, 207),
          "queue reply tag 207 for the recvmmsg torn copy");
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
    check(send_marked_request(fd, &local, &peer, gateway_ip, 208),
          "queue reply tag 208 after the recvmmsg torn copy");
    unsigned char clean[64];
    struct iovec clean_iov;
    clean_iov.iov_base = clean;
    clean_iov.iov_len = sizeof(clean);
    memset(&mmsg, 0, sizeof(mmsg));
    mmsg.msg_hdr.msg_iov = &clean_iov;
    mmsg.msg_hdr.msg_iovlen = 1;
    ret = recvmmsg(fd, &mmsg, 1, 0, NULL);
    check(ret == 1 && clean[27] == 208,
          "recvmmsg consumes the torn frame and receives the next reply");

    close(fd);
    printf("RESULT: %d passed / %d failed\n", passed, failed);
    if (failed == 0) {
        printf("TEST PASSED\n");
        return 0;
    }
    printf("TEST FAILED\n");
    return 1;
}
