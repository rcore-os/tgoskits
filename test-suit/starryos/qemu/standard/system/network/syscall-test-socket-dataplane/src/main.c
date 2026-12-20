/*
 * !test-socket-dataplane — socket 数据面系统调用测试
 *
 * 覆盖 sendto / recvfrom / sendmsg。
 * 依据: Linux man-pages 6.7 send(2) + recv(2)。
 *
 * =====================================================================
 * 手册摘要 (man 2 send, man 2 recv)
 * =====================================================================
 *
 * ── sendto ───────────────────────────────────────────────────────────
 *   ssize_t sendto(int fd, const void *buf, size_t len, int flags,
 *                  const struct sockaddr *dest, socklen_t alen);
 *
 *   将 buf 中 len 字节发送到 dest 指定的对端。
 *   - 未连接 socket (UDP):    必须提供 dest+alen，否则 EDESTADDRREQ。
 *   - 已连接 socket (TCP/UDP): dest+alen 被忽略（可能返回 EISCONN）。
 *   - dest=NULL && alen=0:    等价于 send(fd,buf,len,flags)。
 *   - 返回值: 成功时返回已发送字节数; 失败返回 -1 并设 errno。
 *
 *   错误码：
 *     EBADF fd 无效
 *     ENOTSOCK fd 不是 socket
 *     EDESTADDRREQ 未连接且未指定目标
 *     EISCONN 已连接但指定了目标 (may be returned)
 *     EMSGSIZE UDP 报文超过原子发送上限
 *     EINVAL 参数非法
 *     EOPNOTSUPP flag 不适合该 socket 类型
 *     EPIPE 流式 socket 对端关闭 (默认触发 SIGPIPE)
 *     EAGAIN/EWOULDBLOCK 非阻塞模式缓冲区满
 *
 *   标志位：
 *     MSG_CONFIRM  (UDP/RAW) 链路层邻居确认, Linux 2.3.15+
 *     MSG_DONTROUTE          不经过网关, 仅直连
 *     MSG_DONTWAIT            单次非阻塞
 *     MSG_EOR      (SOCK_SEQPACKET) 记录终止
 *     MSG_MORE     (UDP/TCP) cork/合并发送
 *     MSG_NOSIGNAL            抑制 SIGPIPE
 *     MSG_OOB      (仅 SOCK_STREAM) 带外数据
 *
 *   手册 BUGS: Linux 可能在应返回 ENOTCONN 时返回 EPIPE。
 *
 * ── recvfrom ─────────────────────────────────────────────────────────
 *   ssize_t recvfrom(int fd, void *buf, size_t len, int flags,
 *                    struct sockaddr *src, socklen_t *alen);
 *
 *   从 fd 接收数据到 buf。如果 src 非 NULL 且协议支持，填入源地址。
 *   alen 是 value-result 参数: 传入 buffer 大小, 传出实际地址长度。
 *   src=NULL && alen=NULL: 等价于 recv(fd,buf,len,flags)。
 *   返回值: 成功时返回接收字节数; 失败返回 -1 并设 errno。
 *
 *   错误码：
 *     EBADF fd 无效
 *     ENOTSOCK fd 不是 socket
 *     EAGAIN/EWOULDBLOCK 非阻塞且无数据 / 超时
 *     EINVAL 参数非法
 *     EFAULT buffer 指向非法地址
 *     ENOTCONN 面向连接 socket 未连接
 *     ENOMEM (recvmsg) 内存不足
 *
 *   标志位：
 *     MSG_DONTWAIT            单次非阻塞
 *     MSG_OOB                 接收带外数据
 *     MSG_PEEK                窥探: 返回数据但不从队列移除
 *     MSG_TRUNC               (raw/dgram) 即使 buf 太小也返回真实长度
 *     MSG_WAITALL             阻塞直至收满 len 字节 (流式 socket)
 *     MSG_CMSG_CLOEXEC        (recvmsg only) SCM_RIGHTS fd 设 CLOEXEC
 *
 * ── sendmsg ──────────────────────────────────────────────────────────
 *   ssize_t sendmsg(int fd, const struct msghdr *msg, int flags);
 *
 *   使用 msghdr 结构发送数据，支持:
 *     msg_name / msg_namelen    目标地址 (未连接时使用)
 *     msg_iov / msg_iovlen      分散/汇聚 I/O (scatter-gather)
 *     msg_control / msg_controllen  辅助数据 (ancillary data)
 *     msg_flags                 忽略
 *
 *   等价关系: sendmsg(fd,msg,flags) 里的 msg_name+msg_namelen 充当
 *   sendto 的 dest+alen, msg_iov+msg_iovlen 充当 buf+len。
 *   错误码同 sendto。
 *
 * =====================================================================
 * 测试覆盖一览
 * =====================================================================
 *
 *  connect: Unix pathname、抽象地址及同名不同类型的查找结果
 *
 *  sendto (16):
 *    [S1] 基本 UDP sendto — 未连接 UDP, 正常发送
 *    [S2] 已连接 UDP sendto(NULL,0) — 等价 send()
 *    [S3] EBADF — 无效 fd
 *    [S4] ENOTSOCK — fd 不是 socket
 *    [S5] EDESTADDRREQ — 未连接且无 dest
 *    [S6] EINVAL — addrlen 非法
 *    [S7] EOPNOTSUPP — MSG_OOB 不适用 UDP
 *    [S8] MSG_MORE — UDP cork 合并数据报
 *    [S9] 零长度发送 — 0 字节数据报
 *    [S10] MSG_DONTWAIT 发送 — 验证路径无异常（EAGAIN 由 R7 覆盖）
 *    [S11] MSG_MORE 目标固定 — 首段目标地址不变
 *    [S12] NULL+nonzero addrlen — 未连接 EDESTADDRREQ, 已连接成功
 *    [S13] MSG_MORE 超限 — EMSGSIZE
 *    [S14] MSG_MORE flush 超限 — EMSGSIZE + cork 保留
 *    [S15] cork 收尾不再指定目标 — 继续使用首段地址
 *    [S16] Unix 抽象地址按类型查找与释放；SEQPACKET 按连接投递
 *
 *  recvfrom (7):
 *    [R1] 基本 UDP recvfrom — 接收带源地址
 *    [R2] NULL src/alen — 等价 recv()
 *    [R3] EBADF — 无效 fd
 *    [R4] ENOTSOCK — fd 不是 socket
 *    [R5] EAGAIN/EWOULDBLOCK — 非阻塞无数据
 *    [R6] MSG_PEEK — 窥探不消费数据
 *    [R7] MSG_DONTWAIT 接收 — 单次非阻塞 recv
 *
 *  sendmsg (8):
 *    [SM1] 基本 UDP sendmsg — msg_name 指定目标
 *    [SM2] 已连接 sendmsg(NULL,0) — 已连接 socket
 *    [SM3] EBADF — 无效 fd
 *    [SM4] ENOTSOCK — fd 不是 socket
 *    [SM5] EDESTADDRREQ — 无 dest
 *    [SM6] EOPNOTSUPP — MSG_OOB on UDP
 *    [SM7] MSG_MORE — UDP cork via sendmsg
 *    [SM8] MSG_NOSIGNAL — TCP 对端关闭后的发送压力及错误返回
 *
 * =====================================================================
 * 特殊说明
 * =====================================================================
 *
 *  1. Linux BUGS: 手册记载 "Linux may return EPIPE instead of ENOTCONN"。
 *     本测试在 [SM8] 中预先 signal(SIGPIPE,SIG_IGN) 并同时接受 EPIPE
 *     和 ENOTCONN, 避免进程被 SIGPIPE 杀死。
 *
 *  2. EISCONN: 手册说明对已连接 socket 传 dest "may be returned" 或忽略。
 *     Linux 6.x 上 UDP 会忽略 (成功返回), TCP 可能返回 EISCONN。
 *     [SM2] 对此做兼容处理。
 *
 *  3. EAGAIN vs EWOULDBLOCK: POSIX 允许二者之一, 本测试在 [R5] 中
 *     同时接受。
 *
 *  4. MSG_WAITALL: 本测试未包含, 因为它对数据报 socket 无效果,
 *     而对流式 socket 的完整测试依赖更复杂的数据注入。
 *
 *  5. MSG_ERRQUEUE / MSG_CMSG_CLOEXEC / ancillary data:
 *     本测试未包含, 它们属于控制面 / 错误队列功能, 不属于纯数据面。
 *
 *  6. 编译: 需要 -std=c11 或以上。测试在 Linux 6.x (x86_64) 验证通过。
 *
 * =====================================================================
 */

/* 必须在最前面, 确保 _GNU_SOURCE 对 test_framework.h 生效 */
#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif

#include "test_framework.h"

#include <arpa/inet.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <signal.h>
#include <stddef.h>
#include <sys/socket.h>
#include <sys/select.h>
#include <sys/syscall.h>
#include <sys/un.h>
#include <unistd.h>

/* =====================================================================
 * 共享辅助
 * ===================================================================== */

static int make_udp_sock(void)
{
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) {
        printf("  NOTE | helper: socket(DGRAM) failed: %s\n", strerror(errno));
    }
    return fd;
}

static int make_tcp_sock(void)
{
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) {
        printf("  NOTE | helper: socket(STREAM) failed: %s\n", strerror(errno));
    }
    return fd;
}

static int wait_readable(int fd, int timeout_ms)
{
    fd_set rfds;
    FD_ZERO(&rfds);
    FD_SET(fd, &rfds);

    struct timeval tv = {
        .tv_sec = timeout_ms / 1000,
        .tv_usec = (timeout_ms % 1000) * 1000,
    };

    return select(fd + 1, &rfds, NULL, NULL, &tv);
}

/*
 * 创建 UDP socket 并 bind 到 loopback 随机端口。
 * 返回 fd, 通过 addr 返回实际绑定地址。
 */
static int bind_udp_loopback(struct sockaddr_in *addr)
{
    int fd = make_udp_sock();
    if (fd < 0) return -1;

    memset(addr, 0, sizeof(*addr));
    addr->sin_family      = AF_INET;
    addr->sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    addr->sin_port        = 0;

    if (bind(fd, (struct sockaddr *)addr, sizeof(*addr)) < 0) {
        printf("  NOTE | helper: bind failed: %s\n", strerror(errno));
        close(fd);
        return -1;
    }

    socklen_t alen = sizeof(*addr);
    if (getsockname(fd, (struct sockaddr *)addr, &alen) < 0) {
        printf("  NOTE | helper: getsockname failed: %s\n", strerror(errno));
        close(fd);
        return -1;
    }
    return fd;
}

/*
 * 创建 TCP 监听 socket 并 bind 到 loopback 随机端口。
 * 返回 listener fd, 通过 addr 返回实际地址。
 */
static int bind_tcp_listener(struct sockaddr_in *addr)
{
    int fd = make_tcp_sock();
    if (fd < 0) return -1;

    memset(addr, 0, sizeof(*addr));
    addr->sin_family      = AF_INET;
    addr->sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    addr->sin_port        = 0;

    if (bind(fd, (struct sockaddr *)addr, sizeof(*addr)) < 0) {
        printf("  NOTE | helper: bind TCP failed: %s\n", strerror(errno));
        close(fd);
        return -1;
    }
    if (listen(fd, 1) < 0) {
        printf("  NOTE | helper: listen failed: %s\n", strerror(errno));
        close(fd);
        return -1;
    }
    socklen_t alen = sizeof(*addr);
    if (getsockname(fd, (struct sockaddr *)addr, &alen) < 0) {
        printf("  NOTE | helper: getsockname failed: %s\n", strerror(errno));
        close(fd);
        return -1;
    }
    return fd;
}

/*
 * 连接到 TCP listener 并返回 client fd 和 accept 得到的 server fd。
 */
static int tcp_connect_pair(int listener, int *server_out)
{
    struct sockaddr_in laddr;
    socklen_t alen = sizeof(laddr);
    if (getsockname(listener, (struct sockaddr *)&laddr, &alen) < 0) {
        return -1;
    }

    int client = make_tcp_sock();
    if (client < 0) return -1;
    if (connect(client, (struct sockaddr *)&laddr, sizeof(laddr)) < 0) {
        printf("  NOTE | helper: connect failed: %s\n", strerror(errno));
        close(client);
        return -1;
    }

    *server_out = accept(listener, NULL, NULL);
    if (*server_out < 0) {
        printf("  NOTE | helper: accept failed: %s\n", strerror(errno));
        close(client);
        return -1;
    }
    return client;
}

/* =====================================================================
 * sendto 测试
 * ===================================================================== */

/*
 * [S1] 基本 UDP sendto
 *
 * 语义: 未连接 UDP socket 上 sendto() 发送数据到指定 dest。
 * 预期: 返回发送字节数; 对端 recvfrom 收到相同数据。
 */
static void test_s1_sendto_udp_basic(void)
{
    struct sockaddr_in srv_addr;
    int server = bind_udp_loopback(&srv_addr);
    if (server < 0) return;
    int client = make_udp_sock();
    if (client < 0) { close(server); return; }

    const char *payload = "hello_sendto";
    ssize_t nsent = sendto(client, payload, 13, 0,
                           (struct sockaddr *)&srv_addr, sizeof(srv_addr));
    CHECK_RET(nsent, 13, "sendto 返回发送字节数");

    char buf[64] = {0};
    struct sockaddr_in peer;
    socklen_t plen = sizeof(peer);
    ssize_t nrecv = recvfrom(server, buf, sizeof(buf), 0,
                             (struct sockaddr *)&peer, &plen);
    CHECK_RET(nrecv, 13, "对端收到相同字节数");
    CHECK(memcmp(buf, payload, 13) == 0, "对端收到相同内容");
    CHECK(peer.sin_family == AF_INET, "对端源地址 family=AF_INET");

    close(client);
    close(server);
}

/*
 * [S2] 已连接 UDP sendto(NULL,0) 等价 send()
 *
 * 语义: 已 connect() 的 UDP 上用 sendto(NULL,0) 等同于 send()。
 * 预期: 返回发送字节数, 对端收到数据。
 */
static void test_s2_sendto_udp_connected_null(void)
{
    struct sockaddr_in srv_addr;
    int server = bind_udp_loopback(&srv_addr);
    if (server < 0) return;
    int client = make_udp_sock();
    if (client < 0) { close(server); return; }

    CHECK_RET(connect(client, (struct sockaddr *)&srv_addr, sizeof(srv_addr)),
              0, "UDP connect 成功");

    const char *payload = "null_dest";
    ssize_t nsent = sendto(client, payload, 9, 0, NULL, 0);
    CHECK_RET(nsent, 9, "sendto(NULL,0) 等价 send");

    char buf[64] = {0};
    ssize_t nrecv = recvfrom(server, buf, sizeof(buf), 0, NULL, NULL);
    CHECK_RET(nrecv, 9, "对端收到数据");
    CHECK(memcmp(buf, payload, 9) == 0, "内容一致");

    close(client);
    close(server);
}

/*
 * [S3] sendto EBADF — fd 无效
 *
 * 语义: sockfd 不是有效的打开文件描述符。
 * 预期: errno=EBADF。
 */
static void test_s3_sendto_ebadf(void)
{
    const char buf[] = "x";
    CHECK_ERR(sendto(-1, buf, 1, 0, NULL, 0), EBADF, "sendto(fd=-1) → EBADF");
}

/*
 * [S4] sendto ENOTSOCK — fd 不是 socket
 *
 * 语义: sockfd 不指向 socket。
 * 预期: errno=ENOTSOCK。
 */
static void test_s4_sendto_enotsock(void)
{
    int fd = open("/dev/null", O_WRONLY);
    if (fd < 0) {
        printf("  NOTE | cannot open /dev/null, skip\n");
        return;
    }
    const char buf[] = "x";
    CHECK_ERR(sendto(fd, buf, 1, 0, NULL, 0), ENOTSOCK,
              "sendto on /dev/null fd → ENOTSOCK");
    close(fd);
}

/*
 * [S5] sendto EDESTADDRREQ — 未连接且无 dest
 *
 * 语义: 未连接的非流式 socket (UDP) 没有设置对端地址。
 * 预期: errno=EDESTADDRREQ。
 */
static void test_s5_sendto_edestaddrreq(void)
{
    int fd = make_udp_sock();
    if (fd < 0) return;
    const char buf[] = "x";
    CHECK_ERR(sendto(fd, buf, 1, 0, NULL, 0), EDESTADDRREQ,
              "sendto UDP 无 dest → EDESTADDRREQ");
    close(fd);
}

/*
 * [S6] sendto EINVAL — addrlen 非法
 *
 * 语义: 传入的 addrlen 对于 AF_INET 太小或非法。
 * 预期: errno=EINVAL。
 */
static void test_s6_sendto_einval_addrlen(void)
{
    int fd = make_udp_sock();
    if (fd < 0) return;

    struct sockaddr_in addr = {
        .sin_family      = AF_INET,
        .sin_addr.s_addr = htonl(INADDR_LOOPBACK),
        .sin_port        = htons(12345),
    };
    const char buf[] = "x";

    CHECK_ERR(sendto(fd, buf, 1, 0, (struct sockaddr *)&addr, 0), EINVAL,
              "sendto addrlen=0 → EINVAL");
    CHECK_ERR(sendto(fd, buf, 1, 0, (struct sockaddr *)&addr, 1), EINVAL,
              "sendto addrlen=1 → EINVAL");

    close(fd);
}

/*
 * [S7] sendto EOPNOTSUPP — MSG_OOB 不适用 UDP
 *
 * 语义: MSG_OOB 仅对 SOCK_STREAM 有效, DGRAM 应返回 EOPNOTSUPP。
 * 预期: errno=EOPNOTSUPP。
 */
static void test_s7_sendto_eopnotsupp(void)
{
    struct sockaddr_in srv_addr;
    int server = bind_udp_loopback(&srv_addr);
    if (server < 0) return;
    int client = make_udp_sock();
    if (client < 0) { close(server); return; }

    const char buf[] = "x";
    CHECK_ERR(sendto(client, buf, 1, MSG_OOB,
                     (struct sockaddr *)&srv_addr, sizeof(srv_addr)),
              EOPNOTSUPP, "sendto MSG_OOB on DGRAM → EOPNOTSUPP");

    close(client);
    close(server);
}

/*
 * [S8] sendto MSG_MORE — UDP cork 合并数据报
 *
 * 语义: MSG_MORE 告知内核将后续数据合并为一个数据报, 直到某个不带
 *       MSG_MORE 的调用触发发送。
 * 预期: 连续 3 次 MSG_MORE + 1 次不带 flag 的 sendto, 对端只收到
 *       一个合并后的数据报。
 */
static void test_s8_sendto_msg_more(void)
{
    struct sockaddr_in srv_addr;
    int server = bind_udp_loopback(&srv_addr);
    if (server < 0) return;
    int client = make_udp_sock();
    if (client < 0) { close(server); return; }

    const char *chunks[] = {"AAA", "BBB", "CCC"};
    ssize_t nsent;
    for (int i = 0; i < 3; i++) {
        nsent = sendto(client, chunks[i], 3, MSG_MORE,
                       (struct sockaddr *)&srv_addr, sizeof(srv_addr));
        CHECK_RET(nsent, 3, "sendto MSG_MORE chunk");
    }

    nsent = sendto(client, "DDD", 3, 0,
                   (struct sockaddr *)&srv_addr, sizeof(srv_addr));
    CHECK_RET(nsent, 3, "sendto 最后一块 (触发发送)");

    char buf[64] = {0};
    ssize_t nrecv = recvfrom(server, buf, sizeof(buf), 0, NULL, NULL);
    CHECK_RET(nrecv, 12, "收到合并数据报: 12 字节");
    CHECK(memcmp(buf, "AAABBBCCCDDD", 12) == 0, "合并内容 = AAABBBCCCDDD");

    close(client);
    close(server);
}

/*
 * [S9] sendto 零长度数据报
 *
 * 语义: UDP 允许发送 0 字节数据报 (仅 IP+UDP 头)。
 * 预期: sendto 返回 0, 对端收到 0 字节。
 */
static void test_s9_sendto_zero_len(void)
{
    struct sockaddr_in srv_addr;
    int server = bind_udp_loopback(&srv_addr);
    if (server < 0) return;
    int client = make_udp_sock();
    if (client < 0) { close(server); return; }

    ssize_t nsent = sendto(client, NULL, 0, 0,
                           (struct sockaddr *)&srv_addr, sizeof(srv_addr));
    CHECK_RET(nsent, 0, "sendto 0 字节 → 返回 0");

    char buf[1] = {0};
    ssize_t nrecv = recvfrom(server, buf, sizeof(buf), 0, NULL, NULL);
    CHECK_RET(nrecv, 0, "对端收到 0 字节数据报");

    close(client);
    close(server);
}

/*
 * [S10] sendto MSG_DONTWAIT — 单次非阻塞发送
 *
 * 语义: MSG_DONTWAIT 在本次调用临时启用非阻塞模式。
 * 注意: 单线程 UDP loopback 上 TX buffer 极难填满（send 路径每次都会
 *       poll_interfaces 排空），因此本测试仅验证 MSG_DONTWAIT 发送路径
 *       无异常错误。MSG_DONTWAIT 的 EAGAIN 验证由 [R7] 覆盖。
 */
static void test_s10_sendto_msg_dontwait(void)
{
    struct sockaddr_in srv_addr;
    int server = bind_udp_loopback(&srv_addr);
    if (server < 0) return;
    int client = make_udp_sock();
    if (client < 0) { close(server); return; }

    const char *payload = "dontwait";
    errno = 0;
    ssize_t nsent = sendto(client, payload, 8, MSG_DONTWAIT,
                           (struct sockaddr *)&srv_addr, sizeof(srv_addr));
    CHECK_RET(nsent, 8, "sendto MSG_DONTWAIT 正常发送");

    char buf[16] = {0};
    ssize_t nrecv = recvfrom(server, buf, sizeof(buf), 0, NULL, NULL);
    CHECK_RET(nrecv, 8, "对端收到数据");
    CHECK(memcmp(buf, payload, 8) == 0, "内容一致");

    close(client);
    close(server);
}

/*
 * [S11] MSG_MORE cork 目标地址固定在首段目标
 *
 * 语义: Linux UDP corking 使用首次 MSG_MORE 调用确定的目标地址，
 *       后续调用（包括最终触发发送的调用）即使传入不同地址也应发送到
 *       首次确定的目标。
 * 预期: sendto(A, MSG_MORE) + sendto(A, MSG_MORE) + sendto(B, 0)
 *       → A 收到 "AAABBBCCC", B 无数据。
 */
static void test_s11_sendto_msg_more_endpoint(void)
{
    struct sockaddr_in srv_a, srv_b;
    int server_a = bind_udp_loopback(&srv_a);
    if (server_a < 0) return;
    int server_b = bind_udp_loopback(&srv_b);
    if (server_b < 0) { close(server_a); return; }
    int client = make_udp_sock();
    if (client < 0) { close(server_a); close(server_b); return; }

    /* MSG_MORE 到 A (首次确定目标) */
    ssize_t n1 = sendto(client, "AAA", 3, MSG_MORE,
                        (struct sockaddr *)&srv_a, sizeof(srv_a));
    CHECK_RET(n1, 3, "MSG_MORE 第1段 → A");

    /* MSG_MORE 到 A (继续追加) */
    ssize_t n2 = sendto(client, "BBB", 3, MSG_MORE,
                        (struct sockaddr *)&srv_a, sizeof(srv_a));
    CHECK_RET(n2, 3, "MSG_MORE 第2段 → A");

    /* 最终触发发送 — 故意传 B 的地址，但内核应发到 A */
    ssize_t n3 = sendto(client, "CCC", 3, 0,
                        (struct sockaddr *)&srv_b, sizeof(srv_b));
    CHECK_RET(n3, 3, "最终 sendto → B (但应发到 A)");

    /* A 应收到完整合并数据报 */
    {
        int ready = wait_readable(server_a, 1000);
        CHECK(ready == 1, "A 在超时内变为可读");

        int flags_a = fcntl(server_a, F_GETFL, 0);
        fcntl(server_a, F_SETFL, flags_a | O_NONBLOCK);
        char buf[64] = {0};
        ssize_t nr = recvfrom(server_a, buf, sizeof(buf), 0, NULL, NULL);
        fcntl(server_a, F_SETFL, flags_a);
        CHECK_RET(nr, 9, "A 收到 9 字节合并数据报");
        if (nr == 9) {
            CHECK(memcmp(buf, "AAABBBCCC", 9) == 0, "内容 = AAABBBCCC");
        }
    }

    /* B 应无数据可收 */
    {
        int flags_b = fcntl(server_b, F_GETFL, 0);
        fcntl(server_b, F_SETFL, flags_b | O_NONBLOCK);
        char buf[64] = {0};
        errno = 0;
        ssize_t nr = recvfrom(server_b, buf, sizeof(buf), 0, NULL, NULL);
        fcntl(server_b, F_SETFL, flags_b);
        CHECK(nr == -1 && (errno == EAGAIN || errno == EWOULDBLOCK),
              "B 无数据 (EAGAIN)");
    }

    close(client);
    close(server_a);
    close(server_b);
}

/*
 * [S12] sendto addr==NULL && addrlen!=0
 *
 * 语义: Linux 对 sendto(NULL, nonzero_addrlen) 的处理与 sendto(NULL, 0)
 *       不同——不是返回 EINVAL，而是按"无目标地址"处理：
 *       - 未连接 UDP → EDESTADDRREQ
 *       - 已连接 UDP → 发往 peer（成功）
 * 预期: 未连接时返回 EDESTADDRREQ；已连接时发送成功。
 */
static void test_s12_sendto_null_nonzero_addrlen(void)
{
    /* 未连接场景 */
    int fd = make_udp_sock();
    if (fd < 0) return;
    const char buf[] = "x";
    /* 传 NULL + nonzero addrlen: 应等同 NULL+0, 返回 EDESTADDRREQ 而非 EINVAL */
    CHECK_ERR(sendto(fd, buf, 1, 0, NULL, sizeof(struct sockaddr_in)),
              EDESTADDRREQ,
              "sendto(NULL, nonzero) 未连接 → EDESTADDRREQ");
    close(fd);

    /* 已连接场景 */
    struct sockaddr_in srv_addr;
    int server = bind_udp_loopback(&srv_addr);
    if (server < 0) return;
    int client = make_udp_sock();
    if (client < 0) { close(server); return; }
    if (connect(client, (struct sockaddr *)&srv_addr, sizeof(srv_addr)) < 0) {
        close(client);
        close(server);
        return;
    }
    /* 已连接后 sendto(NULL, nonzero) 应等价于 send()，发往 peer */
    errno = 0;
    ssize_t nsent = sendto(client, buf, 1, 0, NULL,
                           sizeof(struct sockaddr_in));
    CHECK_RET(nsent, 1, "sendto(NULL, nonzero) 已连接 → 发送成功");

    char rbuf[1] = {0};
    ssize_t nrecv = recvfrom(server, rbuf, 1, 0, NULL, NULL);
    CHECK_RET(nrecv, 1, "对端收到数据");

    close(client);
    close(server);
}

/*
 * [S13] MSG_MORE 超过 cork 上限 → EMSGSIZE
 *
 * 语义: MSG_MORE cork 缓冲有上限（UDP TX buffer 大小，64 KiB）。
 *       单次 len 超限或累积超限均应返回 EMSGSIZE，阻止无界内存分配。
 * 预期: sendto(..., MSG_MORE) len > 64K → EMSGSIZE;
 *       两次 MSG_MORE 累积 > 64K → 第二次返回 EMSGSIZE。
 * 注意: Linux 上 EMSGSIZE 后 cork 可能被清空，因此不强制验证 flush
 *       是否保留了第一次的数据（不同内核行为不同）。
 */
static void test_s13_sendto_msg_more_emsgsize(void)
{
    struct sockaddr_in srv_addr;
    int server = bind_udp_loopback(&srv_addr);
    if (server < 0) return;
    int client = make_udp_sock();
    if (client < 0) { close(server); return; }

    /* 单次 len 超过上限 (64 KiB + 1)：用有效 buffer 避免 EFAULT */
    char *big = malloc(65537);
    if (big) {
        memset(big, 0, 65537);
        CHECK_ERR(sendto(client, big, 65537, MSG_MORE,
                         (struct sockaddr *)&srv_addr, sizeof(srv_addr)),
                  EMSGSIZE,
                  "MSG_MORE len > 64K → EMSGSIZE");
        free(big);
    }

    /* 累积超过上限: 两次 MSG_MORE, 第二次触发 EMSGSIZE */
    char *buf32k = malloc(32768);
    if (!buf32k) {
        close(client);
        close(server);
        return;
    }
    memset(buf32k, 'A', 32768);
    ssize_t n1 = sendto(client, buf32k, 32768, MSG_MORE,
                        (struct sockaddr *)&srv_addr, sizeof(srv_addr));
    CHECK_RET(n1, 32768, "MSG_MORE 32K → 接受");

    /* 第二次累积 32769 → total 65537 > 65536 → EMSGSIZE */
    CHECK_ERR(sendto(client, buf32k, 32769, MSG_MORE,
                     (struct sockaddr *)&srv_addr, sizeof(srv_addr)),
              EMSGSIZE,
              "MSG_MORE 累积 > 64K → EMSGSIZE");

    /* flush 不应崩溃。cork 可能已清空（Linux）或保留（StarryOS）,
       只验证 flush 调用本身成功 */
    ssize_t nflush = sendto(client, "BB", 2, 0,
                            (struct sockaddr *)&srv_addr, sizeof(srv_addr));
    CHECK(nflush >= 0, "flush 成功（不崩溃）");

    free(buf32k);
    close(client);
    close(server);
}

/*
 * [S14] MSG_MORE cork + final flush 总长超限 → EMSGSIZE
 *
 * 语义: 即使 MSG_MORE 阶段累计未超上限，若最终不带 MSG_MORE 的 flush
 *       调用传入额外数据使总量超过 CORK_MAX (UDP_TX_BUF_LEN)，
 *       也应返回 EMSGSIZE。
 * 预期: MSG_MORE 累计未超限（32768 ≤ 65536），
 *       final flush 追加 32769 → 总量 65537 > 65536 → EMSGSIZE。
 * 注意: 不同平台 MSG_MORE 单次上限不同（取决于 SO_SNDBUF），
 *       因此基础值用已验证可行的 32768；若平台拒绝，跳过测试。
 */
static void test_s14_sendto_msg_more_flush_overflow(void)
{
    struct sockaddr_in srv_addr;
    int server = bind_udp_loopback(&srv_addr);
    if (server < 0) return;
    int client = make_udp_sock();
    if (client < 0) { close(server); return; }

    /* 先发一个已知可行的 MSG_MORE 块 */
    int base = 32768;
    char *buf = malloc(base);
    if (!buf) { close(client); close(server); return; }
    memset(buf, 'A', base);
    errno = 0;
    ssize_t n1 = sendto(client, buf, base, MSG_MORE,
                        (struct sockaddr *)&srv_addr, sizeof(srv_addr));
    /* 若平台连 base 都拒绝，跳过测试 */
    if (n1 < 0) {
        free(buf);
        close(client);
        close(server);
        return;
    }
    CHECK_RET(n1, base, "MSG_MORE → 接受基础块 (未超限)");

    /* flush 追加 extra 使总长 base + extra > 65536 → EMSGSIZE */
    int extra = 65536 - base + 1; /* 32769 */
    CHECK_ERR(sendto(client, buf, extra, 0,
                     (struct sockaddr *)&srv_addr, sizeof(srv_addr)),
              EMSGSIZE,
              "flush 追加 → 总量 65537 > 64 KiB → EMSGSIZE");

    free(buf);
    close(client);
    close(server);
}

/*
 * [S15] MSG_MORE cork flush without destination address
 *
 * 语义: 未连接 UDP socket 通过 sendto(..., MSG_MORE, dest) 建立 cork 后，
 *       后续 send()/sendto(NULL, 0) 不带目标地址也能 flush 到首次捕获的 dest。
 * 预期: sendto(MSG_MORE, dest) + send() flush → 合并数据报成功送达。
 */
static void test_s15_sendto_msg_more_flush_no_dest(void)
{
    struct sockaddr_in srv_addr;
    int server = bind_udp_loopback(&srv_addr);
    if (server < 0) return;
    int client = make_udp_sock();
    if (client < 0) { close(server); return; }

    /* 第 1 块: sendto(..., MSG_MORE, dest) 建立 cork */
    const char *chunk1 = "Hello";
    ssize_t n1 = sendto(client, chunk1, 5, MSG_MORE,
                        (struct sockaddr *)&srv_addr, sizeof(srv_addr));
    CHECK_RET(n1, 5, "MSG_MORE chunk 1 → cork 建立");

    /* 第 2 块: send() 不带地址 flush — 应使用 cork 捕获的 dest */
    const char *chunk2 = "World";
    ssize_t n2 = send(client, chunk2, 5, 0);
    CHECK_RET(n2, 5, "send() flush 不带地址 → 使用 cork dest");

    /* 验证: 接收端收到合并的 "HelloWorld" */
    char rbuf[16] = {0};
    ssize_t nr = recvfrom(server, rbuf, sizeof(rbuf), 0, NULL, NULL);
    CHECK_RET(nr, 10, "接收合并数据报长度 10");
    CHECK(memcmp(rbuf, "HelloWorld", 10) == 0, "内容为 'HelloWorld'");

    close(client);
    close(server);
}

static void check_unix_connect_type(int type, const struct sockaddr_un *path,
                                   const struct sockaddr_un *abstract, socklen_t len)
{
    int client = socket(AF_UNIX, type, 0);
    int other = -1;
    int peer = -1;
    CHECK(client >= 0, "create an AF_UNIX client");
    if (client < 0) return;
    CHECK_ERR(syscall(SYS_connect, client, path, len), ENOENT,
              "connect to a missing pathname returns ENOENT");
    CHECK_ERR(syscall(SYS_connect, client, abstract, len), ECONNREFUSED,
              "connect to an unbound abstract address returns ECONNREFUSED");

    int other_type = type == SOCK_STREAM ? SOCK_DGRAM : SOCK_STREAM;
    other = socket(AF_UNIX, other_type, 0);
    CHECK(other >= 0, "create a socket of a different type");
    if (other < 0) goto out;
    long ret = syscall(SYS_bind, other, abstract, len);
    CHECK_RET(ret, 0, "bind the abstract address as a different type");
    if (ret != 0) goto out;
    CHECK_ERR(syscall(SYS_connect, client, abstract, len), ECONNREFUSED,
              "connect refuses an abstract address bound only by another type");

    peer = socket(AF_UNIX, type, 0);
    CHECK(peer >= 0, "create a socket of the requested type");
    if (peer < 0) goto out;
    ret = syscall(SYS_bind, peer, abstract, len);
    CHECK_RET(ret, 0, "bind the same abstract address as the requested type");
    if (ret != 0) goto out;
    if (type != SOCK_DGRAM) {
        ret = listen(peer, 1);
        CHECK_RET(ret, 0, "listen on the matching abstract socket");
        if (ret != 0) goto out;
    }
    CHECK_RET(syscall(SYS_connect, client, abstract, len), 0,
              "connect succeeds when an abstract peer of the requested type exists");

out:
    if (peer >= 0) close(peer);
    if (other >= 0) close(other);
    close(client);
}

static void test_unix_connect_addresses(void)
{
    char dir[] = "/tmp/starry-connect-XXXXXX";
    char *created = mkdtemp(dir);
    CHECK(created != NULL, "create a private directory for the missing pathname");
    if (created == NULL) return;

    struct sockaddr_un path = {.sun_family = AF_UNIX};
    struct sockaddr_un abstract = {.sun_family = AF_UNIX};
    snprintf(path.sun_path, sizeof(path.sun_path), "%s/socket", dir);
    size_t name_len = strlen(path.sun_path);
    /* The leading NUL replaces the pathname's terminating NUL in the length. */
    memcpy(abstract.sun_path + 1, path.sun_path, name_len);
    socklen_t len = offsetof(struct sockaddr_un, sun_path) + name_len + 1;

    const struct { int type; const char *name; } cases[] = {
        {SOCK_STREAM, "SOCK_STREAM"},
        {SOCK_DGRAM, "SOCK_DGRAM"},
        {SOCK_SEQPACKET, "SOCK_SEQPACKET"},
    };
    for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
        printf("  AF_UNIX connect: %s\n", cases[i].name);
        check_unix_connect_type(cases[i].type, &path, &abstract, len);
    }

    CHECK_RET(rmdir(dir), 0, "remove the private directory");
}

static void check_unix_dgram_send_error(int fd, struct sockaddr_un *dst, socklen_t len,
                                       int expected, const char *scenario)
{
    printf("  AF_UNIX datagram destination: %s\n", scenario);
    char byte = 'x';
    struct iovec iov = {.iov_base = &byte, .iov_len = sizeof(byte)};
    struct mmsghdr message = {
        .msg_hdr = {.msg_name = dst, .msg_namelen = len, .msg_iov = &iov, .msg_iovlen = 1},
    };
    CHECK_ERR(syscall(SYS_sendto, fd, &byte, sizeof(byte), 0, dst, len),
              expected, "sendto reports the explicit destination error");
    CHECK_ERR(syscall(SYS_sendmsg, fd, &message.msg_hdr, 0),
              expected, "sendmsg reports the explicit destination error");
    CHECK_ERR(syscall(SYS_sendmmsg, fd, &message, 1, 0),
              expected, "sendmmsg reports the first message's destination error");
}

static void check_unix_dgram_sendmmsg_prefix(int sender, int receiver,
                                            struct sockaddr_un *dst, socklen_t len)
{
    struct sockaddr_un missing = *dst;
    /* Extend the abstract name by one byte so only the first target is bound. */
    missing.sun_path[len - offsetof(struct sockaddr_un, sun_path)] = 'b';
    char payload = 'y';
    struct iovec iov = {.iov_base = &payload, .iov_len = sizeof(payload)};
    struct mmsghdr batch[] = {
        {.msg_hdr = {.msg_name = dst, .msg_namelen = len, .msg_iov = &iov, .msg_iovlen = 1}},
        {.msg_hdr = {.msg_name = &missing, .msg_namelen = len + 1, .msg_iov = &iov, .msg_iovlen = 1},
         .msg_len = 99},
    };
    CHECK_RET(syscall(SYS_sendmmsg, sender, batch, 2, 0), 1,
              "sendmmsg returns the completed prefix when the second target is unbound");
    CHECK(batch[0].msg_len == 1 && batch[1].msg_len == 99,
          "sendmmsg only writes the length of the completed message");
    char byte = 0;
    CHECK_RET(recv(receiver, &byte, sizeof(byte), MSG_DONTWAIT), 1,
              "the receiver gets the completed message");
    CHECK(byte == payload, "the completed message payload matches");
    CHECK_ERR(recv(receiver, &byte, sizeof(byte), MSG_DONTWAIT), EAGAIN,
              "the failed message was not delivered to the first destination");
}

static void check_seqpacket_ignores_destination(int client, int peer, int dgram,
                                                 struct sockaddr_un *dst, socklen_t len)
{
    char payload = 'q';
    struct iovec iov = {.iov_base = &payload, .iov_len = sizeof(payload)};
    struct mmsghdr message = {
        .msg_hdr = {.msg_name = dst, .msg_namelen = len, .msg_iov = &iov, .msg_iovlen = 1},
    };
    CHECK_RET(syscall(SYS_sendto, client, &payload, sizeof(payload), 0, dst, len),
              1, "seqpacket sendto ignores the datagram destination");
    CHECK_RET(syscall(SYS_sendmsg, client, &message.msg_hdr, 0),
              1, "seqpacket sendmsg ignores the datagram destination");
    CHECK_RET(syscall(SYS_sendmmsg, client, &message, 1, 0),
              1, "seqpacket sendmmsg ignores the datagram destination");
    CHECK(message.msg_len == sizeof(payload), "sendmmsg writes the seqpacket payload length");

    for (size_t i = 0; i < 3; i++) {
        char byte = 0;
        long ret = syscall(SYS_recvfrom, peer, &byte, sizeof(byte), MSG_DONTWAIT, NULL, NULL);
        CHECK(ret == 1 && byte == payload, "the connected seqpacket peer receives the record");
    }
    char byte;
    CHECK_ERR(syscall(SYS_recvfrom, dgram, &byte, sizeof(byte), MSG_DONTWAIT, NULL, NULL),
              EAGAIN, "no seqpacket record is delivered to the named datagram socket");
}

/* [S16] Abstract bindings with the same name are independent across socket types. */
static void test_s16_unix_abstract_socket_types(void)
{
    char name[] = "/tmp/starry-sendto-XXXXXX";
    char *created = mkdtemp(name);
    CHECK(created != NULL, "allocate a unique name for the abstract destination");
    if (created == NULL) return;

    struct sockaddr_un dst = {.sun_family = AF_UNIX};
    /* Include the leading NUL, but not the name's terminating NUL. */
    memcpy(dst.sun_path + 1, name, sizeof(name) - 1);
    socklen_t len = offsetof(struct sockaddr_un, sun_path) + sizeof(name);

    int sender = socket(AF_UNIX, SOCK_DGRAM, 0);
    int stream = -1;
    int receiver = -1;
    int seq_client = -1;
    int seq_listener = -1;
    int seq_peer = -1;
    CHECK(sender >= 0, "create an AF_UNIX datagram sender");
    if (sender < 0) goto out;
    struct sockaddr_un pathname = {.sun_family = AF_UNIX};
    snprintf(pathname.sun_path, sizeof(pathname.sun_path), "%s/socket", name);
    socklen_t path_len = offsetof(struct sockaddr_un, sun_path) + strlen(pathname.sun_path) + 1;
    check_unix_dgram_send_error(sender, &pathname, path_len, ENOENT, "missing pathname");
    check_unix_dgram_send_error(sender, &dst, len, ECONNREFUSED, "unbound abstract name");

    stream = socket(AF_UNIX, SOCK_STREAM, 0);
    CHECK(stream >= 0, "create an AF_UNIX stream socket");
    if (stream < 0) goto out;
    long ret = syscall(SYS_bind, stream, &dst, len);
    CHECK_RET(ret, 0, "bind the abstract address as SOCK_STREAM");
    if (ret < 0) goto out;
    check_unix_dgram_send_error(sender, &dst, len, ECONNREFUSED, "stream-only abstract name");

    receiver = socket(AF_UNIX, SOCK_DGRAM, 0);
    CHECK(receiver >= 0, "create an AF_UNIX datagram receiver");
    if (receiver < 0) goto out;
    ret = syscall(SYS_bind, receiver, &dst, len);
    CHECK_RET(ret, 0, "bind the same abstract address as SOCK_DGRAM");
    if (ret < 0) goto out;
    CHECK_ERR(syscall(SYS_bind, sender, &dst, len), EADDRINUSE,
              "a duplicate binding of the same type is rejected");
    CHECK_RET(syscall(SYS_close, stream), 0, "release only the stream binding");
    stream = -1;

    seq_client = socket(AF_UNIX, SOCK_SEQPACKET, 0);
    CHECK(seq_client >= 0, "create an AF_UNIX seqpacket client");
    if (seq_client < 0) goto out;
    CHECK_ERR(syscall(SYS_connect, seq_client, &dst, len), ECONNREFUSED,
              "seqpacket connect refuses a datagram-only abstract name");
    seq_listener = socket(AF_UNIX, SOCK_SEQPACKET | SOCK_NONBLOCK, 0);
    CHECK(seq_listener >= 0, "create an AF_UNIX seqpacket listener");
    if (seq_listener < 0) goto out;
    ret = syscall(SYS_bind, seq_listener, &dst, len);
    CHECK_RET(ret, 0, "bind SOCK_SEQPACKET alongside SOCK_DGRAM at the same abstract name");
    if (ret != 0) goto out;
    ret = listen(seq_listener, 1);
    CHECK_RET(ret, 0, "listen on the named seqpacket socket");
    if (ret != 0) goto out;
    ret = syscall(SYS_connect, seq_client, &dst, len);
    CHECK_RET(ret, 0, "seqpacket connect selects the same-name seqpacket listener");
    if (ret != 0) goto out;
    seq_peer = syscall(SYS_accept4, seq_listener, NULL, NULL, 0);
    CHECK(seq_peer >= 0, "accept the connection on that seqpacket listener");
    if (seq_peer < 0) goto out;

    CHECK_RET(syscall(SYS_connect, sender, &dst, len), 0,
              "datagram connect succeeds while the same-name seqpacket listener is bound");
    CHECK_RET(syscall(SYS_sendto, sender, "x", (size_t)1, 0, &dst, len),
              1, "datagram sendto succeeds after closing the same-name stream binding");
    char byte = 0;
    CHECK_RET(syscall(SYS_recvfrom, receiver, &byte, sizeof(byte), MSG_DONTWAIT, NULL, NULL),
              1, "the datagram receiver gets the message while the seqpacket listener is bound");
    CHECK(byte == 'x', "the datagram payload matches");
    check_seqpacket_ignores_destination(seq_client, seq_peer, receiver, &dst, len);

    CHECK_RET(syscall(SYS_close, seq_listener), 0, "release only the seqpacket binding");
    seq_listener = -1;
    check_unix_dgram_sendmmsg_prefix(sender, receiver, &dst, len);

out:
    if (seq_peer >= 0) close(seq_peer);
    if (seq_client >= 0) close(seq_client);
    if (seq_listener >= 0) close(seq_listener);
    if (receiver >= 0) close(receiver);
    if (stream >= 0) close(stream);
    if (sender >= 0) close(sender);
    CHECK_RET(rmdir(name), 0, "remove the temporary directory");
}

/* =====================================================================
 * recvfrom 测试
 * ===================================================================== */

/*
 * [R1] 基本 UDP recvfrom — 接收带源地址
 *
 * 语义: recvfrom 接收数据并填入源地址 (value-result)。
 * 预期: 返回接收字节数, src_addr 包含发送方地址。
 */
static void test_r1_recvfrom_udp_basic(void)
{
    struct sockaddr_in srv_addr;
    int server = bind_udp_loopback(&srv_addr);
    if (server < 0) return;
    int client = make_udp_sock();
    if (client < 0) { close(server); return; }

    const char *payload = "recvfrom_test";
    ssize_t nsent = sendto(client, payload, 13, 0,
                           (struct sockaddr *)&srv_addr, sizeof(srv_addr));
    CHECK_RET(nsent, 13, "预先发送数据");

    char buf[64] = {0};
    struct sockaddr_in peer;
    socklen_t plen = sizeof(peer);
    ssize_t nrecv = recvfrom(server, buf, sizeof(buf), 0,
                             (struct sockaddr *)&peer, &plen);
    CHECK_RET(nrecv, 13, "recvfrom 返回接收字节数");
    CHECK(memcmp(buf, payload, 13) == 0, "内容一致");
    CHECK(plen == sizeof(struct sockaddr_in), "addrlen 更新为 sockaddr_in 大小");
    CHECK(peer.sin_family == AF_INET, "源地址 family=AF_INET");

    close(client);
    close(server);
}

/*
 * [R2] recvfrom NULL src/alen 等价 recv()
 *
 * 语义: recvfrom(NULL, NULL) 等价于 recv()。
 * 预期: 正常接收数据。
 */
static void test_r2_recvfrom_null_src(void)
{
    struct sockaddr_in srv_addr;
    int server = bind_udp_loopback(&srv_addr);
    if (server < 0) return;
    int client = make_udp_sock();
    if (client < 0) { close(server); return; }

    const char *payload = "null_src";
    ssize_t nsent = sendto(client, payload, 8, 0,
                           (struct sockaddr *)&srv_addr, sizeof(srv_addr));
    CHECK_RET(nsent, 8, "预先发送");

    char buf[64] = {0};
    ssize_t nrecv = recvfrom(server, buf, sizeof(buf), 0, NULL, NULL);
    CHECK_RET(nrecv, 8, "recvfrom(NULL,NULL) 正常接收");
    CHECK(memcmp(buf, payload, 8) == 0, "内容一致");

    close(client);
    close(server);
}

/*
 * [R3] recvfrom EBADF — fd 无效
 *
 * 语义: 同 sendto。
 * 预期: errno=EBADF。
 */
static void test_r3_recvfrom_ebadf(void)
{
    char buf[1];
    CHECK_ERR(recvfrom(-1, buf, 1, 0, NULL, NULL), EBADF,
              "recvfrom(fd=-1) → EBADF");
}

/*
 * [R4] recvfrom ENOTSOCK — fd 不是 socket
 *
 * 语义: 同 sendto。
 * 预期: errno=ENOTSOCK。
 */
static void test_r4_recvfrom_enotsock(void)
{
    int fd = open("/dev/null", O_RDONLY);
    if (fd < 0) {
        printf("  NOTE | cannot open /dev/null, skip\n");
        return;
    }
    char buf[1];
    CHECK_ERR(recvfrom(fd, buf, 1, 0, NULL, NULL), ENOTSOCK,
              "recvfrom on /dev/null fd → ENOTSOCK");
    close(fd);
}

/*
 * [R5] recvfrom EAGAIN/EWOULDBLOCK — 非阻塞无数据
 *
 * 语义: 非阻塞 socket 无数据可读时应返回 EAGAIN 或 EWOULDBLOCK。
 *      POSIX 允许两者之一。
 * 预期: ret=-1, errno ∈ {EAGAIN, EWOULDBLOCK}。
 */
static void test_r5_recvfrom_eagain(void)
{
    int fd = make_udp_sock();
    if (fd < 0) return;

    int flags = fcntl(fd, F_GETFL, 0);
    fcntl(fd, F_SETFL, flags | O_NONBLOCK);

    char buf[1];
    errno = 0;
    ssize_t ret = recvfrom(fd, buf, 1, 0, NULL, NULL);
    CHECK(ret == -1, "非阻塞 recvfrom 返回 -1");
    CHECK(errno == EAGAIN || errno == EWOULDBLOCK,
          "errno = EAGAIN 或 EWOULDBLOCK");

    close(fd);
}

/*
 * [R6] recvfrom MSG_PEEK — 窥探不消费
 *
 * 语义: MSG_PEEK 返回数据但不从接收队列移除。
 * 预期: 两次 recvfrom: 第一次带 MSG_PEEK 返回 N 字节,
 *       第二次不带 flag 仍返回 N 字节 (同一份数据)。
 */
static void test_r6_recvfrom_msg_peek(void)
{
    struct sockaddr_in srv_addr;
    int server = bind_udp_loopback(&srv_addr);
    if (server < 0) return;
    int client = make_udp_sock();
    if (client < 0) { close(server); return; }

    const char *payload = "PEEK_ME";
    ssize_t nsent = sendto(client, payload, 7, 0,
                           (struct sockaddr *)&srv_addr, sizeof(srv_addr));
    CHECK_RET(nsent, 7, "预先发送");

    char buf[64] = {0};
    ssize_t n1 = recvfrom(server, buf, sizeof(buf), MSG_PEEK, NULL, NULL);
    CHECK_RET(n1, 7, "MSG_PEEK 第 1 次: 返回 7 字节");
    CHECK(memcmp(buf, payload, 7) == 0, "MSG_PEEK 内容正确");

    memset(buf, 0, sizeof(buf));
    ssize_t n2 = recvfrom(server, buf, sizeof(buf), 0, NULL, NULL);
    CHECK_RET(n2, 7, "第 2 次不带 flag: 仍返回 7 字节 (未消费)");
    CHECK(memcmp(buf, payload, 7) == 0, "第 2 次内容相同");

    /* 第三次应该没有数据了 */
    int flags_old = fcntl(server, F_GETFL, 0);
    fcntl(server, F_SETFL, flags_old | O_NONBLOCK);
    errno = 0;
    ssize_t n3 = recvfrom(server, buf, sizeof(buf), 0, NULL, NULL);
    CHECK(n3 == -1 && (errno == EAGAIN || errno == EWOULDBLOCK),
          "第 3 次: 无数据 (MSG_PEEK 不消费)");
    fcntl(server, F_SETFL, flags_old);

    close(client);
    close(server);
}

/*
 * [R7] recvfrom MSG_DONTWAIT — 单次非阻塞接收
 *
 * 语义: MSG_DONTWAIT 在本次调用临时启用非阻塞模式，无数据时立即返回
 *       EAGAIN/EWOULDBLOCK，而不是阻塞等待。
 * 预期: 阻塞 socket 无数据时 recvfrom(..., MSG_DONTWAIT) 返回 -1
 *       且 errno = EAGAIN/EWOULDBLOCK。
 */
static void test_r7_recvfrom_msg_dontwait(void)
{
    int fd = make_udp_sock();
    if (fd < 0) return;

    /* 绑定以便接收（未 bind 时 Linux 也允许 recvfrom） */
    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_family      = AF_INET;
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    addr.sin_port        = 0;
    if (bind(fd, (struct sockaddr *)&addr, sizeof(addr)) < 0) {
        close(fd);
        return;
    }

    char buf[1];
    errno = 0;
    ssize_t ret = recvfrom(fd, buf, 1, MSG_DONTWAIT, NULL, NULL);
    CHECK(ret == -1, "MSG_DONTWAIT recvfrom 返回 -1");
    CHECK(errno == EAGAIN || errno == EWOULDBLOCK,
          "errno = EAGAIN 或 EWOULDBLOCK");

    close(fd);
}

/* =====================================================================
 * sendmsg 测试
 * ===================================================================== */

/*
 * [SM1] 基本 UDP sendmsg — msg_name 指定目标
 *
 * 语义: sendmsg 通过 msghdr.msg_name 指定目标地址, msg_iov 指定数据。
 * 预期: 返回发送字节数; 对端收到相同数据。
 */
static void test_sm1_sendmsg_udp_basic(void)
{
    struct sockaddr_in srv_addr;
    int server = bind_udp_loopback(&srv_addr);
    if (server < 0) return;
    int client = make_udp_sock();
    if (client < 0) { close(server); return; }

    const char *payload = "sendmsg_hello";
    struct iovec iov = { .iov_base = (char *)payload, .iov_len = 13 };
    struct msghdr msg = {
        .msg_name       = &srv_addr,
        .msg_namelen    = sizeof(srv_addr),
        .msg_iov        = &iov,
        .msg_iovlen     = 1,
        .msg_control    = NULL,
        .msg_controllen = 0,
        .msg_flags      = 0,
    };

    ssize_t nsent = sendmsg(client, &msg, 0);
    CHECK_RET(nsent, 13, "sendmsg 返回发送字节数");

    char buf[64] = {0};
    ssize_t nrecv = recvfrom(server, buf, sizeof(buf), 0, NULL, NULL);
    CHECK_RET(nrecv, 13, "对端收到 13 字节");
    CHECK(memcmp(buf, payload, 13) == 0, "内容一致");

    close(client);
    close(server);
}

/*
 * [SM2] 已连接 sendmsg 不带 msg_name
 *
 * 语义: 已连接 socket 上 sendmsg 可以不带 msg_name (msg_name=NULL,
 *       msg_namelen=0)。
 * 预期: 成功发送。
 */
static void test_sm2_sendmsg_connected(void)
{
    struct sockaddr_in srv_addr;
    int server = bind_udp_loopback(&srv_addr);
    if (server < 0) return;
    int client = make_udp_sock();
    if (client < 0) { close(server); return; }

    CHECK_RET(connect(client, (struct sockaddr *)&srv_addr, sizeof(srv_addr)),
              0, "connect UDP");

    const char *payload = "connected_msg";
    struct iovec iov = { .iov_base = (char *)payload, .iov_len = 13 };
    struct msghdr msg = {
        .msg_name       = NULL,
        .msg_namelen    = 0,
        .msg_iov        = &iov,
        .msg_iovlen     = 1,
    };

    ssize_t nsent = sendmsg(client, &msg, 0);
    /*
     * Linux 对已连接 UDP 的 sendmsg 可能:
     *   - 成功返回 (大多数情况)
     *   - 返回 EISCONN (符合 POSIX "may be returned")
     */
    if (nsent == -1 && errno == EISCONN) {
        /* 合法行为, 未发送但也不算失败 */
        printf("  PASS | %s:%d | sendmsg connected UDP (errno=EISCONN as allowed)\n",
               __FILE__, __LINE__);
    } else {
        CHECK_RET(nsent, 13, "sendmsg 已连接 UDP 成功发送");
        char buf[64] = {0};
        ssize_t nrecv = recvfrom(server, buf, sizeof(buf), 0, NULL, NULL);
        CHECK_RET(nrecv, 13, "对端收到数据");
    }

    close(client);
    close(server);
}

/*
 * [SM3] sendmsg EBADF — fd 无效
 *
 * 预期: errno=EBADF。
 */
static void test_sm3_sendmsg_ebadf(void)
{
    struct iovec iov = { .iov_base = "x", .iov_len = 1 };
    struct msghdr msg = {
        .msg_name = NULL, .msg_namelen = 0,
        .msg_iov = &iov, .msg_iovlen = 1,
    };
    CHECK_ERR(sendmsg(-1, &msg, 0), EBADF, "sendmsg(fd=-1) → EBADF");
}

/*
 * [SM4] sendmsg ENOTSOCK — fd 不是 socket
 *
 * 预期: errno=ENOTSOCK。
 */
static void test_sm4_sendmsg_enotsock(void)
{
    int fd = open("/dev/null", O_WRONLY);
    if (fd < 0) {
        printf("  NOTE | cannot open /dev/null, skip\n");
        return;
    }
    struct iovec iov = { .iov_base = "x", .iov_len = 1 };
    struct msghdr msg = {
        .msg_name = NULL, .msg_namelen = 0,
        .msg_iov = &iov, .msg_iovlen = 1,
    };
    CHECK_ERR(sendmsg(fd, &msg, 0), ENOTSOCK,
              "sendmsg on /dev/null fd → ENOTSOCK");
    close(fd);
}

/*
 * [SM5] sendmsg EDESTADDRREQ — 无 dest
 *
 * 预期: errno=EDESTADDRREQ。
 */
static void test_sm5_sendmsg_edestaddrreq(void)
{
    int fd = make_udp_sock();
    if (fd < 0) return;
    struct iovec iov = { .iov_base = "x", .iov_len = 1 };
    struct msghdr msg = {
        .msg_name = NULL, .msg_namelen = 0,
        .msg_iov = &iov, .msg_iovlen = 1,
    };
    CHECK_ERR(sendmsg(fd, &msg, 0), EDESTADDRREQ,
              "sendmsg UDP 无 dest → EDESTADDRREQ");
    close(fd);
}

/*
 * [SM6] sendmsg EOPNOTSUPP — MSG_OOB 不适用 UDP
 *
 * 预期: errno=EOPNOTSUPP。
 */
static void test_sm6_sendmsg_eopnotsupp(void)
{
    struct sockaddr_in srv_addr;
    int server = bind_udp_loopback(&srv_addr);
    if (server < 0) return;
    int client = make_udp_sock();
    if (client < 0) { close(server); return; }

    struct iovec iov = { .iov_base = "x", .iov_len = 1 };
    struct msghdr msg = {
        .msg_name    = &srv_addr,
        .msg_namelen = sizeof(srv_addr),
        .msg_iov     = &iov,
        .msg_iovlen  = 1,
    };
    CHECK_ERR(sendmsg(client, &msg, MSG_OOB), EOPNOTSUPP,
              "sendmsg MSG_OOB on DGRAM → EOPNOTSUPP");

    close(client);
    close(server);
}

/*
 * [SM7] sendmsg MSG_MORE — UDP cork via sendmsg
 *
 * 语义: 通过 sendmsg 使用 MSG_MORE 合并数据报。
 * 预期: 两次 MSG_MORE + 1 次无 flag → 合并为单个数据报。
 */
static void test_sm7_sendmsg_msg_more(void)
{
    struct sockaddr_in srv_addr;
    int server = bind_udp_loopback(&srv_addr);
    if (server < 0) return;
    int client = make_udp_sock();
    if (client < 0) { close(server); return; }

    const char *a = "HELLO";
    const char *b = "WORLD";
    struct iovec iov_a = { .iov_base = (char *)a, .iov_len = 5 };
    struct iovec iov_b = { .iov_base = (char *)b, .iov_len = 5 };
    struct msghdr msg = {
        .msg_name    = &srv_addr,
        .msg_namelen = sizeof(srv_addr),
        .msg_iov     = &iov_a,
        .msg_iovlen  = 1,
    };

    /* 第 1 块: MSG_MORE */
    ssize_t n1 = sendmsg(client, &msg, MSG_MORE);
    CHECK_RET(n1, 5, "sendmsg MSG_MORE chunk 1");

    /* 第 2 块: MSG_MORE, 换 iov */
    msg.msg_iov = &iov_b;
    ssize_t n2 = sendmsg(client, &msg, MSG_MORE);
    CHECK_RET(n2, 5, "sendmsg MSG_MORE chunk 2");

    /* 第 3 块: 无 MSG_MORE, 触发发送 */
    const char *c = "!";
    struct iovec iov_c = { .iov_base = (char *)c, .iov_len = 1 };
    msg.msg_iov = &iov_c;
    ssize_t n3 = sendmsg(client, &msg, 0);
    CHECK_RET(n3, 1, "sendmsg 最后一块触发发送");

    char buf[64] = {0};
    ssize_t nrecv = recvfrom(server, buf, sizeof(buf), 0, NULL, NULL);
    CHECK_RET(nrecv, 11, "收到合并数据报: 11 字节");
    CHECK(memcmp(buf, "HELLOWORLD!", 11) == 0, "合并内容 = HELLOWORLD!");

    close(client);
    close(server);
}

/*
 * [SM8] Repeated sends after the TCP peer closes.
 *
 * Keep the blocking pressure loop and accept its terminal connection errors.
 * SIGPIPE remains ignored as a safety guard; this does not verify that the
 * MSG_NOSIGNAL flag suppresses signal delivery.
 */
static void test_sm8_sendmsg_msg_nosignal(void)
{
    struct sockaddr_in laddr;
    int listener = bind_tcp_listener(&laddr);
    CHECK(listener >= 0, "create TCP listener for send pressure");
    if (listener < 0) return;

    int server_fd;
    int client = tcp_connect_pair(listener, &server_fd);
    CHECK(client >= 0, "connect TCP pair for send pressure");
    if (client < 0) { close(listener); return; }

    /* 关闭对端 */
    close(server_fd);

    /* 安全措施: 忽略 SIGPIPE */
    sighandler_t old = signal(SIGPIPE, SIG_IGN);

    /* Preserve the original payload, blocking flags, and 200-send limit. */
    char buf[4096] = {0};
    ssize_t last_ret = 0;
    int send_errno = 0;
    int attempts = 0;
    int valid_lengths = 1;
    size_t total_sent = 0;
    for (int i = 0; i < 200; i++) {
        struct iovec iov = { .iov_base = buf, .iov_len = sizeof(buf) };
        struct msghdr msg = {
            .msg_name = NULL, .msg_namelen = 0,
            .msg_iov = &iov, .msg_iovlen = 1,
        };
        ssize_t ret = sendmsg(client, &msg, MSG_NOSIGNAL);
        attempts++;
        last_ret = ret;
        if (ret == -1) {
            send_errno = errno;
            break;
        }
        if (ret > 0 && ret <= (ssize_t)sizeof(buf)) {
            total_sent += (size_t)ret;
        } else {
            /* Keep sending so a bad successful return cannot reduce load. */
            valid_lengths = 0;
        }
    }

    printf("SM8_SEND_RESULT: attempts=%d total_sent=%zu last_ret=%zd terminal_errno=%d\n",
           attempts, total_sent, last_ret, send_errno);
    CHECK(valid_lengths, "pressure sends report valid positive byte counts");
    CHECK(last_ret != -1 || send_errno == EPIPE || send_errno == ECONNRESET ||
          send_errno == ENOTCONN,
          "pressure send failure reports a terminal connection error");

    signal(SIGPIPE, old);
    close(client);
    close(listener);
}

/* =====================================================================
 * main
 * ===================================================================== */

int main(void)
{
    TEST_START("socket-dataplane");

    test_unix_connect_addresses();

    /* ---- sendto (16) ---- */
    test_s1_sendto_udp_basic();
    test_s2_sendto_udp_connected_null();
    test_s3_sendto_ebadf();
    test_s4_sendto_enotsock();
    test_s5_sendto_edestaddrreq();
    test_s6_sendto_einval_addrlen();
    test_s7_sendto_eopnotsupp();
    test_s8_sendto_msg_more();
    test_s9_sendto_zero_len();
    test_s10_sendto_msg_dontwait();
    test_s11_sendto_msg_more_endpoint();
    test_s12_sendto_null_nonzero_addrlen();
    test_s13_sendto_msg_more_emsgsize();
    test_s14_sendto_msg_more_flush_overflow();
    test_s15_sendto_msg_more_flush_no_dest();
    test_s16_unix_abstract_socket_types();

    /* ---- recvfrom (7) ---- */
    test_r1_recvfrom_udp_basic();
    test_r2_recvfrom_null_src();
    test_r3_recvfrom_ebadf();
    test_r4_recvfrom_enotsock();
    test_r5_recvfrom_eagain();
    test_r6_recvfrom_msg_peek();
    test_r7_recvfrom_msg_dontwait();

    /* ---- sendmsg (8) ---- */
    test_sm1_sendmsg_udp_basic();
    test_sm2_sendmsg_connected();
    test_sm3_sendmsg_ebadf();
    test_sm4_sendmsg_enotsock();
    test_sm5_sendmsg_edestaddrreq();
    test_sm6_sendmsg_eopnotsupp();
    test_sm7_sendmsg_msg_more();
    test_sm8_sendmsg_msg_nosignal();

    TEST_DONE();
}
