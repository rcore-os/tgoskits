---
sidebar_position: 12
sidebar_label: "测试与限制"
---

# 测试与限制

按故障所在层选择验证入口。协议核测试能控制时间和报文顺序，系统测试才能观察文件描述符、命名空间和用户缓冲区的行为。

## 1. 验证范围

以下命令从仓库根目录执行。它们给出复现入口，不代表当前提交的执行结果。

### 1.1 协议核

对已提交的改动执行 `cargo xtask test --since origin/dev`，确认输出选中 `ax-net` 的默认配置和仅启用 `ipv4,udp` 的精简配置。两者运行同一个单槽事件循环，检查挂起、取消、完成和队列满时的行为。默认配置还验证乱序分片重组、UDP 路径 MTU 与错误投递、TCP 丢包重传与半关闭、双栈端口归属和 IPv6 重复地址检测。

### 1.2 Starry 系统测试

执行 `cargo xtask starry test qemu --arch x86_64 -c qemu/system`，核对 `tests/system/starry/qemu/standard/system/linux-net` 下七个程序各自的执行结果。

| 程序 | 观察内容 |
| --- | --- |
| `linux-socket` | Linux v7.1 的协议族、套接字类型与协议号组合 |
| `linux-connect-zero` | Linux v7.1 的零地址连接行为 |
| `linux-reuseaddr-conflict` | Linux v7.1 的地址复用冲突判定 |
| `linux-netns-cookie` | Linux v7.1 的网络空间标识非零且彼此不同 |
| `host-network` | 独立网络空间、流连接与本地凭据 |
| `link-control` | TAP 生命周期、RTM_GETLINK 和 RTM_GETADDR 多段响应、AF_PACKET 权限与 ARP 回包 |
| `uring-network` | 提供缓冲区及注册缓冲区环的接收行为 |

这些用例只覆盖各自的断言。RTL8125B 的中断分布、真实 DMA 回收和物理链路上的卸载效果仍需在对应设备上验证。

## 2. 上游来源与适配范围

四个上游程序取自 [Linux v7.1 的网络自测目录](https://github.com/torvalds/linux/tree/8cd9520d35a6c38db6567e97dd93b1f11f185dc6/tools/testing/selftests/net)。保留 `socket.c`、`sk_connect_zero_addr.c`、`reuseaddr_conflict.c` 和 `so_netns_cookie.c` 原文，构建时通过本地 `include/error.h` 为 musl 提供其中两份程序用到的 GNU 错误报告接口。`socket.c` 只依赖测试框架的 `ARRAY_SIZE`，其本地头还适配 musl 的 `strerror_r`，并按 v7.1 的 `include/linux/socket.h` 把旧交叉工具链里的 `AF_MAX` 从 45 更新为 46。45 已分配给 MCTP，不能用来验证未定义协议族。更新版本时应同时更新 CMake 中的来源和本页，并逐文件比对。另三个程序是仓库内的端到端测试。

要单独诊断一个程序，可以运行 `cargo xtask starry test qemu --arch x86_64 -c qemu/system/uring-network`，将最后一段替换为表中程序名即可。系统调用的常见错误路径还由现有 `ltp-syscalls` 批次验证。Linux 网络自测中需要 veth、转发、BPF 或特定网卡的脚本具有额外前提，不能把这一小组程序的结果推广到整个上游套件。

## 3. 实际设备

`cargo xtask starry test board --board orangepi-5-plus --test-case native-network-smoke` 运行双向传输与路由控制检查。测试脚本在调试文件可读时输出传输前后的 `/sys/kernel/debug/net_queue`。按设备和组对齐记录，比较差值。

| 观察项 | 能证明什么 |
| --- | --- |
| 两个接收组的 `rx_rss` 都增加 | 两组都收到带硬件哈希的帧 |
| `owner_cpu` 分布在不同核且各自匹配 `last_irq_cpu` 和 `last_poll_cpu` | 最近一次中断与轮询落在各自的目标核 |
| `rx_checksum_passed` 和 `rx_checksum_failed` | 描述符报告的校验状态，未知状态另计 |
| `tx_checksum` 和 `tx_tso` | 驱动接受的卸载请求数量，线上分段仍需接收端确认 |

默认共享启动只使用一核。单独验证跨核分布时，把 `tests/system/starry/board/orangepi-5-plus/build-aarch64-unknown-none-softfloat.toml` 复制到同级的 `native-network-smoke/` 子目录，设置 `max_cpu_num = 8` 和 `log = "Info"`。避免覆盖已有的本地配置。只跑这项板测，并核对启动日志的 `network queue assignment` 和调试文件中的实际 CPU 编号。跑完移除本次创建的副本，恢复共享启动。

Wi-Fi 验收使用 `cargo xtask starry test board --board aka-00-sg2002 --test-case wifi-network-smoke`，由运行环境注入所需凭据。缺少凭据时记录跳过。
