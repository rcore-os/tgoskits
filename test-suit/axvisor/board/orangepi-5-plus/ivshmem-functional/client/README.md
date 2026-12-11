# BallPick ivshmem 请求回复工作负载

## 1. 功能

本目录提供 Linux、StarryOS 与 Zephyr 共用的五次 IVSHMEM 请求/回复工作负载。Linux 和 StarryOS 构建静态用户态程序 `/usr/bin/ivshmem-roundtrip`，Zephyr 构建带 `ivshmem` shell 命令的样例。所有传输都只调用[公共 IVSHMEM 头文件](../../../../../../apps/common/ivshmem/include/ivshmem.h)的 `ivshmem_list_peers()`、`ivshmem_open_peer()`、`ivshmem_send()`、`ivshmem_recv()` 和 `ivshmem_close()`。

运行前必须提供三个 peer slot。Linux 的本地 slot 固定为 0，StarryOS 固定为 1，Zephyr 固定为 2；命令只接受列表中的另外两个 peer。`roundtrip.c` 将请求和回复编码为同一种 48 字节小端线格式，并逐次检查 magic、版本、类型、源/目标身份、序号、确定性 payload 和整帧 checksum。

### 1.1 命令

两端使用相同命令语法，超时默认 30000 ms：

```text
ivshmem-roundtrip send <peer-id> [timeout-ms]
ivshmem-roundtrip reply <peer-id> [timeout-ms]
```

Zephyr 使用 `ivshmem` shell 根命令和相同的子命令：

```text
ivshmem send <peer-id> [timeout-ms]
ivshmem reply <peer-id> [timeout-ms]
```

发送端完成五次请求和回复并输出 PASS；回复端验证五次请求、发送五次回复后输出 PASS。发送端还逐次输出 `data_us`、`reply_us` 和 `rtt_us`，PASS 行附带五次平均 `rtt_us`。

### 1.2 生命周期

`ballpick_ivshmem_run()` 是共享状态机的入口。它先核对 peer 列表，再打开指定 lane，并在 PASS、超时、取消、协议错误或关闭错误的所有路径上调用一次 `ivshmem_close()`。五次请求/回复之后，发送端发出 `FINISH` 并等待 `FINISH_ACK`，回复端确认后才允许发送端关闭；回复端再等待观察到发送端关闭产生的预期 `-EPIPE`，然后释放自己的句柄。这个终态握手避免最后一条已提交回复与 invalid-session 发布发生竞态。

公共头文件规定 close 会消费句柄，因此关闭后不重试或复用旧指针；重复命令会重新 open/close 同一条 lane。

Zephyr shell handler 只启动一个工作线程。工作线程通过最长 50 ms 的 `ivshmem_recv()` 分片等待，shell 线程使用 `shell_readline()` 接收 Ctrl+C；取消标志只由工作线程观察，句柄也只由工作线程关闭。这样避免中断或 shell 上下文并发关闭正在接收的连接。

## 2. 构建与板级假设

### 2.1 镜像构建与板级路径

客户端目录不提供独立构建入口。[父目录 functional README](../README.md) 说明板卡执行方法，以及将 tgosimages 归档中的 `guest` 子树复制到板卡 `/guest` 的步骤。生产镜像由 tgosimages 的 [`scripts/apps/ivshmem-board-artifacts.sh`](https://github.com/rcore-os/tgosimages/blob/main/scripts/apps/ivshmem-board-artifacts.sh) 从 TGOSKits Git ref 构建；TGOSKits 板卡入口不运行该 builder，也不执行 `host_prepare`。

宿主构建直接引用 fixed board guest manifests：[Linux](../configs/linux-smp1.toml)、[StarryOS](../configs/starry-smp1.toml) 和 [Zephyr](../configs/zephyr-smp1.toml)。它们分别从 `/guest/ivshmem/ballpick/linux`、`/guest/ivshmem/ballpick/starry` 和 `/guest/ivshmem/ballpick/zephyr` 读取镜像。Zephyr 的构建参数由 tgosimages builder 传入 [zephyr/CMakeLists.txt](zephyr/CMakeLists.txt)；客户端只保留源码、平台适配和板级 overlay，不持有重复的 Makefile 或独立 sample/test 元数据。

### 2.2 POSIX 程序

共享核心 [roundtrip.c](roundtrip.c) 与头文件 [roundtrip.h](roundtrip.h) 在 POSIX 和 Zephyr 上使用同一套线格式与状态机。POSIX 适配器 [posix.c](posix.c) 负责 CLI、单调时钟和信号标志；tgosimages builder 以 POSIX 交叉 GCC 分别生成 Linux 与 StarryOS 的静态 `/usr/bin/ivshmem-roundtrip`。

两种目标均使用 POSIX 交叉 GCC、`-static -no-pie` 和编译期 `BALLPICK_LOCAL_PEER_ID`。`SIGINT` 与 `SIGTERM` 处理器只设置 `volatile sig_atomic_t` 标志，主线程在分片接收之间检查并输出取消结果。

### 2.3 Zephyr 镜像

[zephyr/CMakeLists.txt](zephyr/CMakeLists.txt) 复用 `apps/zephyr/ivshmem` 模块和 sample Kconfig，[zephyr/prj.conf](zephyr/prj.conf) 启用 TGOS IVSHMEM、PCIe MSI/MSI-X、PL011 控制台、NS16550 UART6 与 shell metakeys。PL011 仅用于 shell，其 serial backend 通过 `CONFIG_SHELL_BACKEND_SERIAL_INTERRUPT_DRIVEN=n` 选择轮询；IVSHMEM 传输继续使用独立的 MSI-X 中断路径，不受 shell 输入轮询影响。

[板级 overlay](zephyr/boards/orangepi_5_plus_rk3588.overlay) 是唯一的 Orange Pi 设备树说明位置。它把 VM 配置中的 PL011 `0x09000000` 作为轮询 shell 控制台，将 RK3588 UART6 `0xfeb90000` 保留为 `robot-uart` 直通节点，并把 guest RAM 固定为配置声明的 128 MiB。继承的 UART2 节点继续保留用于资产结构检查，但设为 disabled，避免 ns16550 探测未映射地址。共享 PCIe ECAM、aperture 与 GICv3 ITS 描述来自[共享 Orange Pi AxVisor DTSI](../../../../../../apps/zephyr/ivshmem/samples/common/boards/orangepi_5_plus_rk3588_axvisor.dtsi)。改变[父目录 Zephyr guest 配置](../configs/zephyr-smp1.toml)的控制台、串口直通、内存或 PCI 窗口时，必须同步修改该 overlay。
