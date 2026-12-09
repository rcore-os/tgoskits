# 四端 ivshmem 点对点客户端

`pairwise.c` 是 mixed 四端用例中 Zephyr、StarryOS 和 Linux 共用的客户端。ArceOS 使用独立实现，并遵循相同协议。

## 1. 固定身份与公共接口

### 1.1 客户机身份

四个客户机使用固定的 peer ID：

| 客户机 | Peer ID |
| --- | ---: |
| ArceOS | 0 |
| Zephyr | 1 |
| StarryOS | 2 |
| Linux | 3 |

每个客户机必须准确列出其余三个 peer ID。夹具通过 `IVSHMEM_LOCAL_PEER_ID` 传入本机身份，Zephyr 目标在 `CMakeLists.txt` 中固定为 1。

### 1.2 公共 API

普通构建只使用 `ivshmem.h` 暴露的五个操作：

- `ivshmem_list_peers`
- `ivshmem_open_peer`
- `ivshmem_send`
- `ivshmem_recv`
- `ivshmem_close`

成功完成交换后，三个已打开的连接保持存活，客户端随后休眠。

可选 StarryOS 权限回归会从匹配的已打开 lane 借用 fd，并直接调用原生
`SYS_mmap` 和 `SYS_mprotect`。借用的 fd 仍由 lane 持有；权限检查只映射并释放
临时视图，不重新打开 peer，也不关闭任何 lane。

## 2. 传输协议

### 2.1 记录格式

每条记录固定为 16 字节，其中的 peer ID 使用小端序：

| 偏移 | 长度 | 内容 |
| --- | ---: | --- |
| 0 | 4 | 固定字节 `49 56 43 50`（十六进制） |
| 4 | 2 | 源 peer ID |
| 6 | 2 | 目的 peer ID |
| 8 | 1 | 类型：1 为 DATA，2 为 ACK |
| 9 | 7 | 校验字节 |

绝对偏移 `position` 为 9 到 15 时，对应校验字节的计算方式为：

```text
(source * 17 XOR destination * 31 XOR kind * 13 XOR position) & 0xff
```

### 2.2 交换过程

每个客户机向其余三端各发送一条 DATA。每条连接只接受一条来自对端的合法 DATA，随后发送一条 ACK，并只接受一条合法 ACK。重复、格式错误或不符合该连接的记录都会使客户端失败。

收发按连接轮转，`ivshmem_send` 和 `ivshmem_recv` 使用非阻塞调用。`EAGAIN` 和 `EINTR` 在 60 秒期限内重试；完整一轮没有进展时，客户端休眠 1 ms 再继续。

普通构建成功时客户端依次输出以下两行，然后保持连接并休眠：

```text
IVSHMEM_PAIRWISE_PASS peer=N peers=4 rx=3 ack=3
IVSHMEM_PAIRWISE_READY peer=N
```

启用 StarryOS 权限回归的 VM 3 会在这两行之前额外输出
`IVSHMEM_STARRY_PERMISSIONS_PASS peer=2`；mixed QEMU 用例强制要求这三行都出现。

失败时客户端关闭已打开的连接，输出 `IVSHMEM_PAIRWISE_FAIL peer=N error=E stage=STAGE`，并返回非零状态。

## 3. 运行入口

### 3.1 混合用例

本目录只提供客户端源码，不提供独立运行入口。实际 `cargo xtask` 命令、managed image 输入和 guest 产物见 [mixed README](../README.md)。

### 3.2 构建约束

mixed bundle 的生产方使用本目录源码构建 Zephyr、StarryOS 和 Linux 客户端。Zephyr 构建必须使用 `qemu_cortex_a53_axvisor.overlay` 和对应配置，以匹配 AxVisor 提供给 guest 的 PCIe ECAM 与内存窗口；直接从本目录执行 `west build` 不包含这些设置，不能用于该用例。

StarryOS 权限回归需要在同一次构建中为 `pairwise.c` 和
`apps/starry/ivshmem/src/starry_ivshmem.c` 同时定义
`IVSHMEM_MIX_STARRY_PERMISSIONS=1`。只定义在 `pairwise.c` 上会缺少仅供测试的
fd 借用入口。mixed QEMU 用例现在强制要求 VM 3 输出
`IVSHMEM_STARRY_PERMISSIONS_PASS peer=2`，因此发布 managed bundle 前必须按
mixed README 的步骤构建带该标记的 Starry 客户机；不带标记的旧 bundle 会失败，
不会被静默跳过。
