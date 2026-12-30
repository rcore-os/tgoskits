# SE3588 只读监测接口的系统调用验证

[板测方法和使用说明](se3588-ax210.md#532-wlan0-和-mon0-双接口)适用于 StarryOS 的 SE3588 AArch64 镜像。本表使用该目标的系统调用编号。Linux 基准固定为 v6.12，测试对象为 2026 年 12 月 27 日 SE3588-1 上的 [monitor_check.c](../../tools/sg2002-wifi/monitor_check.c)、iproute2 与网关通信。其他架构仅做编译检查。

## 状态和范围

- 接口编号来自 ax-net 的全局接口表。初始网络命名空间可见，其他网络命名空间沿用仅显示回环接口的策略。每个绑定的套接字单独持有接收队列和轮询等待集，最后一个套接字引用释放时注销。队列满和队列锁争用计入该读者的丢弃数。
- 启停由配置互斥锁串行化。接收任务和读取者通过队列锁交接完整帧。驱动回调只标记已入队的订阅，并用 `IrqNotify` 通知工作线程。工作线程在锁外提交唤醒请求，由协议任务唤醒读取者。停用会丢弃未取走的帧，已经取走并正在复制到用户空间的帧可以完成交付。
- 限制 A。原始套接字只支持初始网络命名空间、显式绑定 mon0 和 ETH_P_ALL，最多四个读取套接字。没有独立射频信道、混杂接收、发射或包映射环。
- 限制 B。接收支持非阻塞、MSG_PEEK 预读和 MSG_TRUNC 原始长度查询。尚未实现时间戳辅助信息。接口停用仍主动丢弃排队帧。发送统一拒绝。
- 限制 C。控制路径只实现启停，RTM_NEWLINK 和 RTM_SETLINK 仅支持按索引改变 IFF_UP 的无附加属性请求。没有通用接口创建、重命名和独立的无线管理接口。UP 只表示允许接收。
- 非特权断言由降权至 UID 65534 的子进程执行。联网验证在 wlan0 产生网关通信时进行。未测的组合不据此推断兼容。

## 接口停用与待处理错误

Linux v6.12 在[绑定到未启用的接口][downbind]和[已绑定接口停用][down]时设置套接字错误。StarryOS 的 `Reader` 按打开的套接字保存一个错误位。接口状态切换和读者注册由配置锁串行化。注册和停用在接收表写锁内发布错误，释放锁后再通知等待者。重复停用不会重新设置已消费的错误。停用后迅速启用，未消费的错误仍然保留。

[轮询][pollerr]只观察状态。接收和 [SO_ERROR][soerr] 通过同一次原子交换竞争错误。`dup` 和 `fork` 共享错误位，分别创建的套接字互不影响。接收先检查错误，再读队列。无帧且无错误时，非阻塞读取返回 `EAGAIN`。读取 `SO_ERROR` 返回正的错误号，未记录错误时返回零。负的选项长度返回 `EINVAL`，不消费错误。合法长度只复制请求的字节数，用户缓冲区写入失败不会恢复已取走的错误。

此前的板测只确认停用后首次接收返回 `ENETDOWN`。新版 `monitor_check --idle` 可在未连接热点、接口初始停用时检查注册、两轮启停、重复轮询、共享和独立套接字的消费顺序。该轮真板验证尚未执行。

AArch64 QEMU 使用 `cargo xtask starry test qemu --arch aarch64 -c qemu/system/packet-arping`。同一[数据报用例](../../tests/system/starry/qemu/standard/system/network/packet-arping/src/main.c)在修复前得到 `ENOTSOCK`，修复后直接调用 `SYS_getsockopt` 取得四字节整数零，随后通过网关 ARP 检查。这个环境没有 AX210，不能验证监测接口停用。

## 停用错误的系统调用对照

下表只跟踪本次新增的错误状态，目标是 AArch64。下方原有接口表中的历史板测记录不代表已覆盖此状态。

| 系统调用/编号 | Linux 基准与稳定链接 | Linux 可观察语义 | StarryOS 入口与调用链 | 实现结论 | 测试与证据 |
| --- | --- | --- | --- | --- | --- |
| bind/200 | [v6.12 packet_do_bind][downbind] | 接口停用时绑定成功并登记错误 | sys_bind → bind_ll → Reader::bind → 每套接字 link_error | 无法确认 | 已编译绑定后查询和共享描述符检查，待板测 |
| ioctl/29，SIOCSIFFLAGS | [v6.12 NETDEV_DOWN][down] | 停用时通知绑定套接字 | sys_ioctl → device_ioctl → monitor::set_up → RX 读者表 | 无法确认 | 已编译重复停用和重新启用检查，待板测 |
| sendmsg/211，路由 Netlink | [v6.12 NETDEV_DOWN][down] | 接口变更通知套接字 | sys_sendmsg → send_impl → NetlinkSocket::send_to → update_monitor → set_up | 无法确认 | 待板测 |
| sendto/206，路由 Netlink | [v6.12 NETDEV_DOWN][down] | 同一设备状态通知 | sys_sendto → send_impl → NetlinkSocket::send_to → update_monitor → set_up | 无法确认 | 待板测 |
| recvfrom/207 | [v6.12 datagram][rxerr] | 取走错误，之后无帧时非阻塞返回 EAGAIN | sys_recvfrom → recv_impl → recv_packet → Reader::read_frame → take_error | 无法确认 | 已编译连续接收检查，待板测 |
| recvmsg/212 | [v6.12 datagram][rxerr] | 复制帧前取走错误 | sys_recvmsg → recv_impl → recv_packet → Reader::read_frame → take_error | 无法确认 | 已编译首条错误检查，待板测 |
| recvmmsg/243，首条消息 | [v6.12 net/socket.c][socket] | 首条消息失败时返回错误 | sys_recvmmsg → recv_impl → recv_packet → Reader::read_frame → take_error | 无法确认 | 已编译单条批收检查，待板测 |
| ppoll/73 | [v6.12 datagram_poll][pollerr] | 未请求错误也能重复观察 POLLERR | sys_ppoll → do_poll → PacketSocket::poll → Reader::poll | 无法确认 | 已编译零事件掩码检查，待板测 |
| pselect6/72，读集合 | [v6.12 fs/select.c][select] | 错误使读集合就绪 | sys_pselect6 → do_select → Reader::poll | 无法确认 | 已编译读集合检查，待板测 |
| epoll_ctl/21 | [v6.12 fs/eventpoll.c][epoll] | 监听读时同时注册错误通知 | sys_epoll_ctl → Epoll::add → PacketSocket::register_shared → Reader::ready | 无法确认 | 已编译注册检查，待板测 |
| epoll_pwait/22 | [v6.12 fs/eventpoll.c][epoll] | 未消费时报告 EPOLLERR | sys_epoll_pwait → do_epoll_wait → wait_events_with → Reader::poll | 无法确认 | 已编译即时等待检查，待板测 |
| epoll_pwait2/441 | [v6.12 fs/eventpoll.c][epoll] | 以 timespec 指定超时并观察 EPOLLERR | sys_epoll_pwait2 → do_epoll_wait → wait_events_with → Reader::poll | 无法确认 | 已编译重复查询检查，待板测 |

## 系统调用兼容性对照

| 系统调用/编号 | Linux 基准与稳定链接 | Linux 可观察语义 | StarryOS 入口与调用链 | 实现结论 | 测试与证据 |
| --- | --- | --- | --- | --- | --- |
| socket/198，AF_PACKET | [v6.12 packet_create][create] | 在相应用户命名空间检查 CAP_NET_RAW，按类型和协议创建套接字 | sys_socket → 凭据检查 → PacketSocket::new → 进程 fd 表 | 部分正确 | 非特权返回 EPERM，特权 RAW 非阻塞创建成功。限制 A |
| bind/200，指定接口 | [v6.12 packet_bind][bind] | 校验地址族、长度和 ifindex，按协议绑定接收处理程序 | sys_bind → SockAddrLl::read_from_user → bind_ll → Reader::bind，全局读者表 | 部分正确 | mon0 成功，wlan0 返回 ENODEV，第五个独立套接字返回 EBUSY。限制 A |
| getsockopt/209，AF_PACKET 数据报初值 | [v6.12 SO_ERROR][soerr] | 返回四字节整数零 | sys_getsockopt → SockOptSocket::Packet → PacketSocket::take_error | 正确 | AArch64 QEMU 修复前返回 ENOTSOCK，修复后四字节整数为零 |
| getsockopt/209，mon0 的 SO_ERROR | [v6.12 SO_ERROR][soerr] | 先检查长度，再消费套接字错误，最后限长复制 | sys_getsockopt → PacketSocket::take_error → Reader::take_error | 无法确认 | 已扩展板测，未执行 |
| getsockopt/209，SOL_PACKET 的 PACKET_STATISTICS | [v6.12 packet_getsockopt][stats] | 校验长度，读取包含丢弃在内的帧数和丢弃数并清零当前套接字的统计 | sys_getsockopt → SockOptSocket::Packet → monitor_stats → Reader::take_stats，以一个原子交换读取并重置两个计数 | 正确 | AArch64 普通 8 字节 tpacket_stats 验证两个队列各收到 125 次投递，分别丢 1 和 23 次，关闭接口后再次读取归零。未测试短缓冲区 |
| getsockname/204，已绑定接口 | [v6.12 packet_getname][name] | 返回绑定的链路地址、接口编号和硬件类型 | sys_getsockname → PacketSocket::local_addr → SockAddrLl::write_to_user，按套接字持有 | 正确 | 检查编号及类型 801 |
| ioctl/29，SIOCGIFINDEX | [v6.12 dev_ifsioc_locked][ioctl] | 按名字查找当前网络命名空间中的接口，缺失时报 ENODEV | sys_ioctl → device_ioctl → NetNamespaceView::interface_by_name → NetControl | 正确 | 旧镜像 ENODEV，新镜像 mon0 与 wlan0 编号不同 |
| ioctl/29，SIOCGIFHWADDR | [v6.12 dev_ifsioc_locked][ioctl] | 将链路类型和地址写入 ifreq | sys_ioctl → device_ioctl → hardware_type → write_ifreq_hwaddr | 正确 | 验证 mon0 硬件类型 801 |
| ioctl/29，SIOCGIFFLAGS | [v6.12 dev_ifsioc_locked][ioctl] | 读取接口的当前标志 | sys_ioctl → device_ioctl → ifreq_flags → 用户 ifreq | 正确 | 两轮读取 IFF_UP 及其清除 |
| ioctl/29，SIOCSIFFLAGS | [v6.12 dev_ioctl][ioctl] | 更改设备标志需要 CAP_NET_ADMIN | sys_ioctl → device_ioctl → require_net_admin → monitor::set_up → NetControl 和 RX | 部分正确 | UID 65534 返回 EPERM，管理员两轮启停通过。限制 C |
| sendmsg/211，路由 Netlink | [v6.12 do_setlink][rtnl] | 检查权限、索引、属性和变化掩码，更新接口并按请求返回应答 | sys_sendmsg → send_impl → NetlinkSocket::send_to → build_route_response → update_monitor | 部分正确 | ip link set dev mon0 up 和 down 生效，工具未跟踪底层调用选择。限制 C |
| sendto/206，路由 Netlink | [v6.12 do_setlink][rtnl] | 按消息类型执行 RTM_GETLINK 或更新接口 | sys_sendto → send_impl → NetlinkSocket::send_to → link_infos 或 update_monitor | 部分正确 | ip link show 与启停通过，未区分工具使用的发送入口。限制 C |
| recvfrom/207，原始帧 | [v6.12 packet_recvmsg][recv] | MSG_PEEK 保留队首，输入 MSG_TRUNC 返回整帧长度 | sys_recvfrom → recv_impl → PacketSocket::recv_packet → Reader::read_frame → write_to_user | 部分正确 | 此前验证帧头、源地址和首次停用错误。一次性消费待复测，见限制 B |
| recvmsg/212，原始帧 | [v6.12 packet_recvmsg][recv] | 按 iovec 总容量复制，容量不足时在输出标志置 MSG_TRUNC | sys_recvmsg → recv_impl → recv_packet → Reader::read_frame → write_recvmsg_outputs | 部分正确 | 两轮首帧使用该入口。限制 B |
| recvmmsg/243，原始帧 | [v6.12 net/socket.c][socket] | 按消息逐项接收并回填 msg_len 和截断标志 | sys_recvmmsg → recv_impl → recv_packet → Reader::read_frame | 部分正确 | 两轮第二帧以 vlen=1 和 MSG_DONTWAIT 读取。限制 B |
| sendto/206，原始帧 | [v6.12 packet_sendmsg][send] | 按设备和目标地址选择发送路径 | sys_sendto → send_impl → PacketSocket::send_packet | 部分正确 | send 零长度返回 EOPNOTSUPP。限制 B |
| sendmsg/211，原始帧 | [v6.12 packet_sendmsg][send] | 检查消息和设备状态后尝试发送 | sys_sendmsg → send_impl → PacketSocket::send_packet | 部分正确 | 空报文返回 EOPNOTSUPP。限制 B |
| sendmmsg/269，原始帧 | [v6.12 net/socket.c][socket] | 按消息执行发送并返回成功前缀 | sys_sendmmsg → send_impl → PacketSocket::send_packet | 部分正确 | 首项返回 EOPNOTSUPP。限制 B |
| ppoll/73 | [v6.12 packet_poll][poll] | 等待套接字可读、可写或错误事件 | sys_ppoll → do_poll → PacketSocket::poll → Reader::poll，read_waiters → Reader::ready | 部分正确 | AArch64 musl poll 后正常收帧。只读描述符不提供发送就绪，见限制 B |
| pselect6/72 | [v6.12 fs/select.c][select] | 对描述符集合等待就绪 | sys_pselect6 → do_select → PacketSocket::poll | 无法确认 | 未单独执行 |
| epoll_ctl/21 | [v6.12 fs/eventpoll.c][epoll] | 向 epoll 实例注册目标及就绪回调 | sys_epoll_ctl → epoll 实例 → PacketSocket::register_shared 或 register_exclusive | 无法确认 | 未单独执行 |
| epoll_pwait/22 | [v6.12 fs/eventpoll.c][epoll] | 从 epoll 实例获取就绪描述符 | sys_epoll_pwait → do_epoll_wait → wait_events_with → PacketSocket::poll | 无法确认 | 未单独执行 |
| epoll_pwait2/441 | [v6.12 fs/eventpoll.c][epoll] | 以 timespec 指定等待上限 | sys_epoll_pwait2 → do_epoll_wait → wait_events_with → PacketSocket::poll | 无法确认 | 未单独执行 |
| close/57，最后一个绑定引用 | [v6.12 packet_release][release] | 释放接收绑定和排队数据 | sys_close → fd 表移除 → PacketSocket::drop → Reader::release | 正确 | 关闭后原先失败的第五个套接字重新绑定成功 |
| openat/56，sysfs | [v6.12 net-sysfs.c][sysfs] | 查找接口属性节点 | sys_openat → VFS → sysfs/network → NetNamespaceView | 正确 | cat 可打开 /sys/class/net/mon0/type |
| read/63，sysfs | [v6.12 net-sysfs.c][sysfs] | 按属性读取接口类型 | sys_read → VFS → Attribute::HardwareType → hardware_type | 正确 | 返回 801 |
| read/63，procfs | [v6.12 dev_seq_show][proc] | 按接口列出收发计数 | sys_read → VFS → render_proc_net_dev → monitor::stats | 部分正确 | 多读者只计一次 RX。未区分管理操作占用读者表期间的竞争与实际队列满。 |

[stats]: https://github.com/torvalds/linux/blob/v6.12/net/packet/af_packet.c#L3903
[create]: https://github.com/torvalds/linux/blob/v6.12/net/packet/af_packet.c#L3202
[bind]: https://github.com/torvalds/linux/blob/v6.12/net/packet/af_packet.c#L3177
[name]: https://github.com/torvalds/linux/blob/v6.12/net/packet/af_packet.c#L3449
[release]: https://github.com/torvalds/linux/blob/v6.12/net/packet/af_packet.c#L2998
[recv]: https://github.com/torvalds/linux/blob/v6.12/net/packet/af_packet.c#L3277-L3423
[send]: https://github.com/torvalds/linux/blob/v6.12/net/packet/af_packet.c#L2981
[poll]: https://github.com/torvalds/linux/blob/v6.12/net/packet/af_packet.c#L4100
[ioctl]: https://github.com/torvalds/linux/blob/v6.12/net/core/dev_ioctl.c#L157
[rtnl]: https://github.com/torvalds/linux/blob/v6.12/net/core/rtnetlink.c#L2649
[socket]: https://github.com/torvalds/linux/blob/v6.12/net/socket.c
[select]: https://github.com/torvalds/linux/blob/v6.12/fs/select.c
[epoll]: https://github.com/torvalds/linux/blob/v6.12/fs/eventpoll.c
[sysfs]: https://github.com/torvalds/linux/blob/v6.12/net/core/net-sysfs.c#L106
[proc]: https://github.com/torvalds/linux/blob/v6.12/net/core/net-procfs.c#L67

## PCAP 快照控制与丢弃统计

启动时显式选择 PCAP 格式后，原来的 128 KiB 固定缓存写满就只能重启。诊断需要区分存储不足、超长记录和读取争用，并允许在同一次启动中重新采样。保留原有接收过滤、只读快照和容量上限，沿用 `ax_driver::net::ax210_pcap` 的唯一缓存。环形覆盖可能破坏慢读者正在读取的文件，逐次打开复制整份数据会放大内存开销。因此用打开描述持有快照边界，暂停且最后一个快照释放后才能清空。

StarryOS 通过 `/sys/kernel/debug/ax210.pcap_ctl` 提供属主读写的状态和命令。没有启用 PCAP 时不创建此文件。读操作按打开时刻保存统计。写入一次完整的 `pause`、`resume` 或 `clear`，允许末尾带一个换行。运行中或快照未释放时清空返回 EBUSY。清空保留全局文件头和格式，仍处于暂停状态。接收工作任务只尝试获取一次缓存锁，争用时只更新独立计数。打开、关闭、暂停和清空与记录提交在同一锁内串行。暂停只影响 PCAP 写入，既不停止 wlan0，也不改变 mon0 订阅。

验证需跨越快照打开、后续追加、暂停、拒绝清空、最后关闭、清空和恢复写入，检查旧描述符无法读到下一轮的数据。旧的 `ax210.pcap` 只读用法不变。撤回时同步移除控制文件和快照持有逻辑，无持久数据迁移。此接口增加内核可见的文件操作，合入前需由驱动和文件系统维护者复核权限及生命周期。


## 预读和截断

对照 Linux v6.12 的 [队首选择](https://github.com/torvalds/linux/blob/v6.12/net/core/datagram.c#L163-L190)、[报文长度处理][recv]和[批量接收](https://github.com/torvalds/linux/blob/v6.12/net/socket.c#L2748-L2869)。输入 MSG_TRUNC 影响返回值，输出 MSG_TRUNC 描述本次是否少复制了字节。仅设置 MSG_PEEK 时仍按实际复制长度返回。预读不预留报文，共享套接字的其他线程仍能取走该帧。

模型化 ARP 应答在锁内取得共享引用，mon0 在锁内从读者自己的队列复制一帧，二者均在解锁后写用户缓冲区。普通读取移除队首，预读保留队首。接收路径共用 recv_impl 的地址、标志和批量长度回填逻辑。

[packet-arping](../../tests/system/starry/qemu/standard/system/network/packet-arping/src/main.c) 对同一份 28 字节应答先用零容量查询，再用 3 和 5 字节的两个向量预读，检查单次和批量返回长度，最后正常接收并核对前缀。[真板程序](../../tools/sg2002-wifi/monitor_check.c) 在第二个读者上检查预读后仍可取出与第一读者相同的完整帧。

在 Linux 6.8.0-155-generic 虚拟机中只启用回环接口，向自身发出 28 字节的测试报文，三个入口连续预读后再读取，字节和长度一致。StarryOS 旧实现运行相同的预读序列时在第一次零容量查询即失败。修复后通过 `cargo xtask starry test qemu --arch aarch64 -c qemu/system/packet-arping`，该用例覆盖模型化 ARP 数据报，mon0 的队列行为另由实体板验证。

## 联合板测记录

2026 年 12 月 27 日，SE3588-1 同时启用 `ax210.mon0=1` 和 `ax210.pcap=radiotap`，设置 `WIFI_MONITOR_CHECK=reset-and-stress`。空闲和已关联两轮检查都输出 `MON_CHECK_OK`，控制测试输出 `PCAP_RESET_OK`。快读者和慢读者各计入 135 帧，分别丢弃 0 和 24 帧。关闭再启用后两侧均计入 3 帧，无丢弃。快读者收到的首帧与第二个读者完成三次预读后取出的整帧一致。批量读取前清零标志和前缀，确认本次系统调用重新写入了数据和截断标志。网关大包应答 125/125，断开后手动重连成功，前后两次短测均为 3/3，两次断开均确认清理成功。

以下只对照 Linux v6.12 的文件描述符语义。控制命令和文件格式属于本实现，未声称 Linux 提供同名调试节点。

| 系统调用/编号 | Linux 基准与稳定链接 | Linux 可观察语义 | StarryOS 入口与调用链 | 实现结论 | 测试与证据 |
|---|---|---|---|---|---|
| openat/56 | [openat](https://github.com/torvalds/linux/blob/v6.12/fs/open.c#L1357-L1364) | 按访问模式打开并创建文件描述 | sys_openat → VFS → Data::open 或 Control::open | 正确 | 属主成功，降权后打开数据读端和控制写端均为 EACCES |
| read/63 | [ksys_read](https://github.com/torvalds/linux/blob/v6.12/fs/read_write.c#L659-L680) | 按请求长度读取已打开的文件 | sys_read → get_file_like → Data::read_at 或 Control::read_at | 正确 | 读取 24 字节文件头和统计，核对格式及快照计数 |
| write/64 | [ksys_write](https://github.com/torvalds/linux/blob/v6.12/fs/read_write.c#L682-L705) | 返回写入字节数或文件操作错误 | sys_write → get_file_like → Control::write_at → Capture | 正确 | 完整命令返回长度，非法命令 EINVAL，运行中或占用时清空 EBUSY |
| dup/23 | [dup](https://github.com/torvalds/linux/blob/v6.12/fs/file.c#L1296-L1315) | 新描述符引用相同打开文件 | sys_dup → dup_fd → 共享 Data | 正确 | 关闭原描述符后读者数仍为 1，副本仍可读 |
| close/57 | [close](https://github.com/torvalds/linux/blob/v6.12/fs/open.c#L1463-L1476) | 释放描述符，最后一个引用释放文件 | sys_close → close_file_like → Snapshot::drop | 正确 | 关闭副本后读者数为 0，清空成功且仅保留 24 字节文件头 |

[downbind]: https://github.com/torvalds/linux/blob/v6.12/net/packet/af_packet.c#L3138-L3144
[down]: https://github.com/torvalds/linux/blob/v6.12/net/packet/af_packet.c#L4021-L4046
[pollerr]: https://github.com/torvalds/linux/blob/v6.12/net/core/datagram.c#L839-L845
[soerr]: https://github.com/torvalds/linux/blob/v6.12/net/core/sock.c#L1609-L1663
[rxerr]: https://github.com/torvalds/linux/blob/v6.12/net/core/datagram.c#L240
