---
sidebar_position: 11
sidebar_label: "系统集成"
---

# 系统集成

Starry 将 Linux 调用中的任务、文件描述符和用户地址转换成运行时能处理的对象。网络空间和请求提交者的地址空间各自决定不同的访问范围。

## 1. 系统调用边界

`kernels/starry/src/namespace/net.rs` 管理网络空间身份，`file/io_uring/network.rs` 保存异步请求所需的文件和任务引用。

### 1.1 网络命名空间

根空间使用含硬件设备的运行时。`NetNamespace::create` 新建独立的 `NetworkNamespace`，初始只有未启用的回环接口。进入新空间后要先启用回环才能测试本地通信。原有套接字继续引用创建时的空间。

`/proc/net` 链接到 `self/net`。查找 `/proc/<pid>/net` 下的文件时，`NetDir` 从目标线程取出它当时所在的网络空间。打开的文件继续引用这个空间，因此首次读取发生在 `unshare` 之后也能看到原来的设备和邻居。文件所有者在创建网络空间时确定，后续设置用户映射只影响调用者看到的编号。

### 1.2 协议统计

读取 `/proc/net/snmp` 时，`render_proc_net_snmp` 把当前文件所属网络空间的计数按[Linux 7.4 的字段顺序](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/net/ipv4/proc.c#L307-L457)输出。每组先给出字段名，再输出同序的数值。`IcmpMsg` 只列非零的消息类型，每组最多 16 项。解析时应按字段名查找，不能假定所有消息类型始终出现。

`NetworkNamespace::snmp_stats` 逐个采样分片，读数可能来自不同时刻。TCP 汇总双栈连接，UDP 表只统计 IPv4。一次分片重组和一次组播分发都可能经过多个分片，报文级统计只记一次。组播复制通过 `UdpFanout` 共享匹配结果，各套接字入队失败仍分别记账。应用实际取走数据报时才增加 `InDatagrams`，反复 `MSG_PEEK` 不增加。接收缓冲区已满看 `RcvbufErrors`，分配失败看 `MemErrors`。当前没有 IP 转发和 ICMP 限流，相应的事件计数保持为零。

### 1.3 虚拟网卡队列

打开 `/dev/net/tun` 后，`TUNSETIFF` 在该文件所属的网络空间内创建或连接接口。`TunFile` 检查调用者在所属用户空间中的 `CAP_NET_ADMIN`。首个文件通过 `IFF_MULTI_QUEUE` 选择队列模式。新增队列要重新打开设备并指定相同接口、类型和模式。`dup` 仅增加原文件的引用。

`TunShared` 为各文件保留独立的发送队列和读等待者。用户写入的数据进入同一接口的接收路径。对可识别的 IPv4、IPv6 流，运行时记录来源队列，让反向流量优先回到该文件。这里使用固定大小的流表，未提供可编程的 eBPF 队列选择。

| 操作 | 队列与设备状态 |
| --- | --- |
| `TUNSETQUEUE` 配合 `IFF_DETACH_QUEUE` | 停用多队列中的一个文件，清空其待读帧，保留文件与设备的关联 |
| `TUNSETQUEUE` 配合 `IFF_ATTACH_QUEUE` | 恢复已停用的队列。重复启用或停用返回 `EINVAL` |
| `SIOCETHTOOL` 查询 `ETHTOOL_GCHANNELS` | `max_combined` 为单队列的 1 或多队列的 256，`combined_count` 只计活动队列 |
| 最后一个关联文件关闭 | 默认注销设备。设置 `TUNSETPERSIST` 后保留设备，活动队列数可为零 |

停用的文件仍占队列名额。`AttachState::disable` 会同步调整流表中的队列下标，避免把旧队列的报文交给刚换到该位置的文件。可对照 Linux 7.4 的[队列切换](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/drivers/net/tun.c#L3177)和[通道查询](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/drivers/net/tun.c#L3819)。

## 2. 异步网络操作

Starry 在 `file/io_uring/network.rs` 中保存尚未完成的网络请求。提交时解析文件，实际收发由提交任务推进。定时器与套接字通知只让等待者重新检查状态，避免在回调中访问用户地址或安装描述符。

### 2.1 文件与缓冲区

每个 `Request` 保存 `Arc<Socket>`、提交任务弱引用和提交项（SQE）。即使应用随后关闭并复用同一编号，重试仍会使用原套接字。`IORING_REGISTER_FILES` 在解析完整个数组后才发布固定文件表，数组中的 `-1` 留出空槽。使用 `IOSQE_FIXED_FILE` 时按槽号取文件，空槽或越界返回 `EBADF`。当前支持整表注册与注销，未实现 `IORING_REGISTER_FILES_UPDATE`。

选择缓冲区时，`Group::front` 从队列或缓冲区环取得下一个描述符。组不存在或没有可用描述符时返回 `ENOBUFS`。两种环的主要差异是页由谁提供。

| 注册方式 | 页的生命周期 |
| --- | --- |
| 用户提供页对齐的环 | `Storage::pin` 检查读写权限，固定自有 RAM 或文件缓存页。用户发布 `tail` 后，内核直接从固定页读取描述符。替换原虚拟地址不会替换已注册的页 |
| `IOU_PBUF_RING_MMAP` | 内核分配环页，映射单独持有引用。注销后使用相同组号重新注册，已有映射仍指向旧环 |

固定的是缓冲区环本身，描述符指向的接收区仍要在使用时检查。对私有映射执行 `fork` 时，内存管理器提前为子进程复制被固定的页，父进程随后写入的描述符仍能被环看到。可对照 Linux 7.4 的[缓冲区环注册](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/io_uring/kbuf.c#L636)和[固定页的写时复制](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/mm/memory.c#L1239)。

### 2.2 等待与完成

接收和接受连接等待可读，发送与连接等待可写，同时关注错误和挂断。提交线程通过 `poll`、`select` 或 `epoll` 等待环时，`ring_work.run` 推进挂起的请求。完成队列（CQ）已满时，`Network::post` 保存待发布的完成项（CQE）。用户推进队头后，`flush_deferred` 按序发布积压项。积压达到上限时暂停接受新提交。

流式 `MSG_WAITALL` 短读后，`IoVectorSnapshot::resume` 跳过已处理的字节和空向量。环先处理同轮其他请求，再继续读取。尾数据和 EOF 同时到达时返回累计长度。如果 `RECVMSG` 提供了非零的控制缓冲区容量，短读就结束本次请求，避免重试覆盖控制消息或重复安装 `SCM_RIGHTS` 描述符。参见 Linux 7.4 的[接收重试条件](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/io_uring/net.c#L1096)。

### 2.3 超时与取消

`Timer` 以单调时钟计算相对时长。绝对 `IORING_TIMEOUT_REALTIME` 使用墙钟，`WallClockWaiter` 在校时后通知环重新计算剩余时间。当前没有单独的休眠时间累计，`BOOTTIME` 与单调时钟使用同一时基。

普通超时到期返回 `-ETIME`，指定数量的完成项先到时返回零。多次超时使用相对间隔，`off` 为重复次数，零表示不限制次数。中间结果带 `IORING_CQE_F_MORE`，最后一次清除此位。多次接收还会把缓冲区 ID 放在标志高位。

`Network::cancel_matching` 和 `Network::expire` 在同一把环锁下决定终态。按固定槽取消时，`IORING_ASYNC_CANCEL_FD` 与 `IORING_ASYNC_CANCEL_FD_FIXED` 一起使用，比较的是解析出的文件对象。被取消的请求和取消操作各有一条完成记录。请求已移除时，单次取消返回 `-ENOENT`。对应 Linux 7.4 的[取消选择条件](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/io_uring/cancel.c#L234)和[超时参数](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/io_uring/timeout.c#L614)。
