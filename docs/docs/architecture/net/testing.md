---
sidebar_position: 12
sidebar_label: "测试与限制"
---

# 测试与限制

按故障所在层选择验证入口。协议核测试能控制时间和报文顺序，系统测试才能观察文件描述符、命名空间和用户缓冲区的行为。

## 1. 验证范围

以下命令从仓库根目录执行。它们给出复现入口，不代表当前提交的执行结果。

### 1.1 协议核

对已提交的改动执行 `cargo xtask test --since origin/dev`，确认输出选中 `ax-net` 的默认配置和仅启用 `ipv4,udp` 的精简配置。两者运行同一个单槽事件循环，检查挂起、取消、完成和队列满时的行为。默认配置还验证乱序分片重组、UDP 路径 MTU 与错误投递、TCP 丢包重传与半关闭、双栈端口归属和 IPv6 重复地址检测。共享监听队列的上限同时约束各分片的半连接和待接收子连接。请求超时、TCP 定时器和邻居过期使用调用者提供的时间。

`components/net/ax-net/tests/packetdrill` 保留 Linux v7.4 的七份原始脚本。相邻的 `packetdrill.rs` 用虚拟时钟回放主动连接、阻塞连接、两种关闭顺序、连接中关闭、避免多余复位及乱序 FIN。回放器将系统调用映射到协议核，检查发出报文的顺序、序号、标志和选项。它只实现选定脚本的语法，未启动 Google Packetdrill，也不测量真实线程调度延迟。新增脚本时要验证语法和时间约束确实由回放器检查。

裸机最小配置可用 `cargo check -p ax-net --target thumbv7em-none-eabi --no-default-features --features ipv4,udp` 检查。目标程序仍需提供分配器。编译通过不能证明峰值堆占用或真实中断时延。

`stack.rs` 在 SYN 到达后和最终 ACK 到达后分别修改监听选项，用两个不同的值检查子连接继承的时机。原始套接字测试还会发送带扩展首部的 IPv6 包，核对未知协议错误指向的字段偏移。匹配的原始套接字接管未知协议时，协议核不再回复该错误。IPv4 交付完整 IP 包，IPv6 从上层协议首部开始交付。

### 1.2 Starry 系统测试

执行 `cargo xtask starry test qemu --arch x86_64 -c qemu/system/linux-net`，核对 `tests/system/starry/qemu/standard/system/linux-net` 下十一个程序各自的执行结果。

| 程序 | 观察内容 |
| --- | --- |
| `linux-socket` | Linux v7.4 的协议族、套接字类型与协议号组合 |
| `linux-connect-zero` | Linux v7.4 的零地址连接行为 |
| `linux-reuseaddr-conflict` | Linux v7.4 的地址复用冲突判定 |
| `linux-netns-cookie` | Linux v7.4 的网络空间标识非零且彼此不同 |
| `linux-udp-splice` | Linux v7.4 新增的 UDP 分段校验测试，检查 IPv4、IPv6 与 IPv4 映射地址下的 54 种组合 |
| `linux-bind-timewait` | Linux v7.4 本地地址进入 TIME_WAIT 后的再次绑定 |
| `linux-bind-wildcard` | Linux v7.4 双栈通配地址和具体地址的绑定冲突 |
| `liburing-buf-ring-put` | liburing 2.15 的内核分配缓冲区环，注销后旧映射仍可访问 |
| `host-network` | 通过 clone、clone3 和 unshare 新建网络空间，按 pidfd 或空间描述符加入。另查 accept4 标志、对端地址、批量发送部分完成、并发流连接、凭据与描述符传递、扩展错误、IPv6 控制消息，以及下表中的关闭、拼接和统计行为 |
| `link-control` | TUN/TAP、双栈地址与路由增删、IPv6 重复地址探测、按目标查路、Netlink 多段响应与复制错误、Ping、AF_PACKET 权限、ARP 回包、父子进程的设备和邻居视图 |
| `uring-network` | 多次接收和接受连接、同一接受请求中两个子连接分别继承当时的 `IP_RECVTTL`、缓冲区选择与耗尽、固定文件取消、实时时钟与重复超时、完成队列溢出、尾数据与 EOF |

仓库维护的三个程序各自包含多组断言。定位回归时，可从下表的源文件或函数查找触发条件。表中路径相对 `linux-net` 目录。

| 程序与位置 | 关键判定 | 验证边界 |
| --- | --- | --- |
| `host-network/src/main.c` 的 `stream`、`local_record_buffers` 和 `peer_reset` | 双栈握手前后读取快速确认模式，设置 0、1 和 2。Unix 数据报和有序分组检验单条发送边界、窥读期间的背压、读后恢复和错误只取一次 | 确认包的发送时机另用 `ax-net` 的虚拟时钟验证 |
| `host-network/src/datagram.c` | 未连接 UDP 关闭的错误和就绪位、半关闭前后到达的数据报、空队列阻塞与非阻塞差异。子网络空间修改回环 MTU，核对极值、地址移除与恢复、父空间原值 | MTU 的收发断言使用 IPv4 |
| `host-network/src/linger.c` | 选项长度、开关和秒数回读，零秒复位、已关闭写端时的 EOF、正值下阻塞和非阻塞连接的 EOF | 未测量等待超时，也未模拟进程退出时的最后释放 |
| `host-network/src/main.c` 的 `stream` 和 `ipv6_control` | 双栈监听端在连接入队后修改选项，分别用 `accept`、`accept4` 检查两个子连接的独立状态。IPv6 原始套接字在绑定前后和 UDP 端点同时收包，核对 `FIONREAD`、窥读、截断和协议号 | 握手中的选项变更由协议核测试控制时序 |
| `host-network/src/splice.c` | 空管道非阻塞错误、UDP 跨页追加与剩余长度，改写管道后 TCP 和 UDP 对端仍收到旧数据 | 字节内容不能证明页引用身份。后者由 `pipe.rs` 中的 `splice_shares_only_the_accepted_prefix_and_keeps_it_immutable` 检查 |
| `host-network/src/snmp.c` | 对比两片重组前后计数，关闭 UDP 端口后核对 ICMP 和 `NoPorts` 的增量 | 正常收包时 `MemErrors` 不变。分配失败由 `ax-net/src/snmp.rs` 中的测试构造 |
| `link-control/src/main.c` 的 `tun_lifecycle` | 持久化后零活动队列，双队列独立收发、重复切换报错、关闭后剩余队列接管，查询最大和活动通道数 | 使用两条实际队列，未创建 256 个文件 |
| `tun_shared_open`、`tun_delete_lifecycle` 和 `tun_waiting_reader` | 父子共用一个打开文件，只有一次挂接成功，另一次返回 `EEXIST`。删除接口时唤醒已阻塞的 `readv`，检查旧文件错误、重新挂接与同名设备身份 | 管道保证双方准备完毕，不保证两次系统调用在内核中重叠。阻塞读取通过 `/proc/<pid>/stat` 确认等待状态 |
| `link-control/src/protocols.c` 的 `ports`、`automatic_ports`、`memberships` 和 `events` | 端口占用与复用、首次发送碰撞、高位组保留、零端口排除、组播与单播目标重合时只交付一次 | 组播载荷使用设备事件 |
| `link-control/src/route.c` 的 `netlink_buffers` 与 `blocked_unicast` | 超长发送、空队列第一条、窥读和截断。父进程确认发送者睡眠后分别消费报文、扩容并窥读、关闭接收端。检查发送结果和报文顺序 | `blocked_unicast_tracks_port_reuse_and_receive_wakeups` 另在内核中精确控制旧端口关闭、重绑、填满与发送者再次运行的先后顺序 |
| `link-control/src/route.c` 的 `acknowledgements` | 一次发送三条对齐的消息，检查跳过非请求、成功确认和错误回显，再切换 `NETLINK_CAP_ACK` 检查原始长度和实际返回字节数 | 只检查路由套接字，不覆盖扩展诊断属性 |
| `uring-network/src/main.c` 的 `registered_ring` 和 `remap_group` | 父进程在子进程保留映射时写入描述符，再替换原地址。另查内核分配环注销后旧映射与新环相互独立 | 未注入大页分裂或文件截断 |
| `empty_recvmsg` 和 `overflow_shot` | 分别检查零长度数据报与流 EOF 的缓冲区编号、消息头长度和结束标志。完成队列已满时，成功的接收或接受连接仍需交付一次结果，且清除 `MORE` | 检查积压结果的可见顺序，未注入溢出记录分配失败 |
| `uring-network/src/main.c` 的 `fixed_cancel`、`clock_timeouts` 和 `waitall_rights` | 关闭原描述符后按固定槽取消、空槽错误、绝对实时时钟、三次重复超时的标志、控制消息短读 | 不修改系统墙钟，未验证运行中校时 |

`timeouts` 按 [Linux 7.4 的超时移除和更新逻辑](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/io_uring/timeout.c#L526-L602) 区分两个标志。`IORING_TIMEOUT_UPDATE` 选择更新操作，`IORING_LINK_TIMEOUT_UPDATE` 指定关联超时。只传后者时仍从普通超时中查找待移除项。测试还检查更新时指定新时钟会返回 `EINVAL`。完成队列溢出时，读就绪可能先于完成项进入共享环。此时用例要求溢出标志已经设置，再使用 `IORING_ENTER_GETEVENTS` 交付积压的完成项。

`wait_network_cq` 提交接收请求后，由子进程确认等待者进入睡眠，再经对端发送。程序直接调用目标架构提供的 `poll`、`ppoll`、`select`、`pselect6`、`epoll_wait`、`epoll_pwait` 和 `epoll_pwait2`，同时检查完成项和收到的数据。Linux 可能中断等待以处理 io_uring 的延后工作。用例遇到 `EINTR` 时按原有的 5 秒截止时间重新等待，超时、错误事件或载荷不符均判失败。`link-control` 在存在 `SYS_readlink` 时直接检查 `/proc/net` 的链接内容。缺少对应系统调用宏的架构不会执行该分支。

这些用例只覆盖各自的断言。RTL8125B 的中断分布、真实 DMA 回收和物理链路上的卸载效果仍需在对应设备上验证。

## 2. 上游来源与适配范围

七个上游程序取自 [Linux v7.4 的网络自测目录](https://github.com/torvalds/linux/tree/87b69755cfd30f028f8f8822a7f1ea88036f7d88/tools/testing/selftests/net)。保留 `socket.c`、`sk_connect_zero_addr.c`、`reuseaddr_conflict.c`、`so_netns_cookie.c`、`bind_timewait.c`、`bind_wildcard.c` 和 `udp_splice_checksum.c` 原文，构建时通过本地 `include/error.h` 为 musl 提供其中两份程序用到的 GNU 错误报告接口。`socket.c` 只依赖测试框架的 `ARRAY_SIZE`，其本地头还适配 musl 的 `strerror_r`，并按 v7.4 的 `include/linux/socket.h` 把旧交叉工具链里的 `AF_MAX` 从 45 更新为 46。45 已分配给 MCTP，不能用来验证未定义协议族。更新版本时应同时更新 CMake 中的来源和本页，并逐文件比对。两项绑定测试直接使用上游 `kselftest_harness.h` 和 `kselftest.h`。检查 TAP 输出时，核对计划数、实际执行数和跳过数。

[liburing 2.15 的 buf-ring-put.c](https://github.com/axboe/liburing/blob/d41bf9220ec39277ff235379e9089d9e0fd6c2a5/test/buf-ring-put.c) 保留原始测试主体。交叉工具链没有 liburing，测试目录里的两个头文件将所需的四个接口映射到真实系统调用。此程序只检查注销与映射的生命周期。其余三个程序由仓库维护，覆盖需要联合验证的主机、链路和异步 I/O 行为。单独构建时，预构建脚本会为缺少 `linux/errqueue.h`、`linux/unistd.h` 或 `linux/capability.h` 的 Alpine 环境安装 Linux UAPI 头。

`linux-udp-splice` 直接包含上游的 `tools/testing/selftests/kselftest.h`，检查管道拼接、奇偶长度的载荷和跨页输入。每种地址族都检查连接和未连接的 UDP 套接字。前缀即使为空也通过 `MSG_MORE` 保留目的地址，随后用 `SPLICE_F_MORE` 追加数据，最后一次零长度发送产生一份完整数据报。验收时核对 TAP 汇总中的通过数及跳过数。

要单独诊断一个程序，可以运行 `cargo xtask starry test qemu --arch x86_64 -c qemu/system/uring-network`，将最后一段替换为表中程序名即可。系统调用的常见错误路径还由现有 `ltp-syscalls` 批次验证。Linux 网络自测中需要 veth、转发、BPF 或特定网卡的脚本具有额外前提，不能把这一小组程序的结果推广到整个上游套件。

### 2.1 旧测试的覆盖去向

基线为 `1d225ed3aa` 中的 `standard/system/network`。下表按原目录列出需要保留的行为。新套件使用独立网络空间和真实虚拟对端，避免依赖宿主网关或全局地址。

| 原目录 | 当前入口和验证边界 |
| --- | --- |
| `socket-creation` | `linux-socket` 检查协议族、类型与错误优先级 |
| `shutdown-unconnected`、`riscv64-regression-test-unix-stream-eof` | `host-network` 检查未连接关闭、错误参数和本地流的尾数据与 EOF。特定架构仍需在该架构启动验证 |
| `udp`、`udp-connected-peer-filter`、`ip-mtu-discover-udp-flush` | `host-network` 检查来源过滤、空数据报、MTU 策略和发完即关，`linux-udp-splice` 另查拼接与校验 |
| `test-unix-scm-credentials`、`test-unix-scm-rights` | `host-network` 和 `link-control` 检查本地凭据及跨网络空间传递套接字 |
| `tun-tap-abi` | `link-control` 检查模板命名、共享描述符挂接、持久化重连、删除、多队列切换、通道查询、MTU、三层收发和 TAP 二层帧。进入新用户命名空间后，操作原网络空间的未挂接文件返回 `EPERM` |
| `netlink-getaddr`、`netlink-getlink`、`netlink-ack-padding` | `link-control` 检查多段枚举、批量请求对齐、成功和失败的确认长度、`NETLINK_CAP_ACK`、设备和地址变更 |
| `bugfix-recvmmsg-netlink-packet` | `link-control` 检查坏向量、跨页复制、批次次序、非阻塞及首条等待 |
| `c-regression-test-netlink-genl`、`c-regression-test-netlink-rtnetlink`、`c-regression-test-netlink-uevent` | `link-control` 检查控制族枚举、端口与订阅、凭据、路由操作、网络空间归属和跨 unshare 的 proc 文件引用 |
| `c-regression-test-icmp-ping-socket`、`packet-arping`、`proc-net-arp` | `link-control` 检查 Ping 数据报、ARP 对端地址、报文及邻居表的出现与清理 |
| `net-queue` | 调试文件单元测试检查列布局。下述板测按接口对照 ethtool 通道数、接收环数、队列及最近中断和轮询的 CPU |
| `net-events` | `host-network/src/tracing.c` 核对六项事件的编号、格式、启停和收发记录。用例需要独占跟踪缓冲区，恢复开关并清理记录。重新启用中断和背压事件只在实际出现时检查其字段 |

### 2.2 其他系统的调用方

```bash
cargo xtask arceos test qemu --arch aarch64 --test-group rust --test-case net-http
cargo xtask arceos test qemu --arch aarch64 --test-group rust --test-case net-unix-path
cargo xtask axvisor test qemu --arch aarch64 -c qemu/aarch64/virtio-net-peer-vcpus
```

`net-http` 同时运行宿主 HTTP、UDP 回显与 IPv6 回环。回环连接核对 `std` 和 `ax-std` 的两端地址、短地址输出、TCP 写端关闭后的反向收发以及 UDP 查看后再接收。外部回显仍要核对来源和数据内容。Unix 地址路径和虚拟机之间的网卡测试分别使用自己的入口。

## 3. 回环延迟

用四核 x86_64 QEMU 测量 8 字节请求往返。测试只保留一个在途请求，TCP 两端都启用 `TCP_NODELAY`，UDP 保留数据报边界。每个协议在同一连接或套接字上运行三轮，每轮预热 200 次，逐次检查序号后统计 2,000 次测量的 P50 与 P99。输出的单位是纳秒。

```bash
cargo xtask benchmark --os starry --test loopback-latency
cargo xtask benchmark --os linux --test loopback-latency
```

Linux 对照默认使用镜像清单的内核。对照固定版本时，在 `--os linux` 命令后加 `--linux-kernel /path/to/bzImage`，并核对串口的 `LINUX_KERNEL_RELEASE`。内核需要内置 NVMe、ext4 和串口控制台支持。选择的运行内核与第 2 节中固定的上游用例版本分别记录。

对照两个版本时要固定客户机配置、宿主可运行的 CPU 集合和编译参数，交替启动同一个程序。报告每轮结果并记录宿主负载。QEMU 的调度抖动会影响尾延迟，性能数据不作为主持续集成的通过门槛。

## 4. VirtIO 多队列

`tests/benchmarks/starry/qemu/virtio-net-mq/run.sh` 在临时 Linux 网络空间中创建四队列 TAP。客户机使用四个 CPU，关闭 vhost，32 个 UDP 套接字分别发送 200 个带流编号和序号的数据报。宿主检查每条流的次序并回送原文，客户机逐字节比较。随后客户机在 IPv4 和 IPv6 连接上各发送 1 MiB 递增序号，再分别关闭写端。宿主对每条连接核对全部字节和 EOF 才回传确认。脚本退出后由内核回收该空间中的 TAP 和地址。

先准备 x86_64 的 Alpine 本地镜像集并设置 [TGOS_PREBUILT_ASSETS_DIR](../../ci/publishing/containers.md)。隔离空间无法访问外网，宿主需要已有的 Cargo 缓存、QEMU、`ip`、`unshare`、可用的 `/dev/net/tun` 和 `x86_64-linux-musl-gcc`。可以通过 `NET_MQ_CC` 指定编译器。运行脚本时保留完整输出。

```bash
cargo xtask benchmark --os starry --test virtio-net-mq
```

三轮都要求四个组在 UDP 阶段分别增加接收、提交、中断和发送校验和卸载计数，最后一次中断与轮询的 CPU 匹配各自的归属。IPv4 和 IPv6 的 TCP 阶段各自至少要有一个组的 `tx_tso` 增加。全程跨核唤醒、接收丢包和校验失败计数均不得增加。

每轮都要核对驱动报告的路由模式、中断源数量和队列实际运行的 CPU，并看到 `NET_MQ_VERIFIED`。

| QEMU 向量数 | 驱动模式 | 中断源数 | 队列归属 |
| --- | --- | --- | --- |
| 10 | 独立 MSI-X | 4 | 每对队列各占一个 CPU |
| 2 | 共享 MSI-X | 1 | 四组共用一个中断亲和域 |
| 0 | INTx | 1 | 四组共用一个中断亲和域 |

这个测试检查队列归属与数据完整性。物理网卡的 RSS 和 TSO 还需要分别检查实板计数及对端收到的报文。

## 5. 实际设备

`cargo xtask starry test board --board orangepi-5-plus --test-case native-network-smoke` 运行双向传输与路由控制检查。测试脚本在调试文件可读时输出传输前后的 `/sys/kernel/debug/net_queue`。按设备和组对齐记录，比较差值。`net-hardware` 在板上执行只读的 `SIOCETHTOOL` 查询，检查两块网卡的收发校验和、TSO、通道布局和接收环数，再核对每组的归属。通过 `ax-driver/rtl8125-single-tx` 可单独验证两个接收队列共用一个发送队列的配置。

| 观察项 | 能证明什么 |
| --- | --- |
| 两个接收组的 `rx_rss` 都增加 | 两组都收到带硬件哈希的帧 |
| `owner_cpu` 分布在不同核且各自匹配 `last_irq_cpu` 和 `last_poll_cpu` | 最近一次中断与轮询落在各自的目标核 |
| `rx_checksum_passed` 和 `rx_checksum_failed` | 描述符报告的校验状态，未知状态另计 |
| `tx_checksum` 和 `tx_tso` | 驱动接受的卸载请求数量，线上分段仍需接收端确认 |

默认共享启动只使用一核。单独验证跨核分布时，把 `tests/system/starry/board/orangepi-5-plus/build-aarch64-unknown-none-softfloat.toml` 复制到同级的 `native-network-smoke/` 子目录，设置 `max_cpu_num = 8` 和 `log = "Info"`。避免覆盖已有的本地配置。只跑这项板测，并核对启动日志的 `network queue assignment` 和调试文件中的实际 CPU 编号。跑完移除本次创建的副本，恢复共享启动。

Wi-Fi 验收使用 `cargo xtask starry test board --board aka-00-sg2002 --test-case wifi-network-smoke`，由运行环境注入所需凭据。缺少凭据时记录跳过。
