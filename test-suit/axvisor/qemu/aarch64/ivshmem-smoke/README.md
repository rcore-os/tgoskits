# AArch64 AxVisor 双 ArceOS IVSHMEM 消息 smoke

本用例在一次 AxVisor 宿主启动中运行两个 ArceOS 客户机，直接使用
`arceos-ivshmem-publisher` 和 `arceos-ivshmem-subscriber` 已有的
`axvisor.ivshmem_case=arceos-message-smoke` 入口。两端都由当前 checkout 构建，
不读取 `ivshmem-mix/` managed bundle，也不依赖等待后续发布的客户机镜像。

现有的 `ivshmem-mix` 继续验证 ArceOS 与 Linux、StarryOS、Zephyr 的四端装配，并继续
使用 managed image；本用例只补足当前源码中的 ArceOS publisher/subscriber 是否真的
进入 QEMU 并完成双向消息交换。

## 1. 客户机拓扑

| VM | Peer | 程序 | 源码 |
| ---: | ---: | --- | --- |
| 1 | 0 | publisher | `apps/arceos/ivshmem_publisher` |
| 2 | 1 | subscriber | `apps/arceos/ivshmem_subscriber` |

两个 `ivshmem-pci` 设备使用 `group_id = 10`、`max_peers = 2`、
`common_size = 0`、`output_size = 0x7000`，并显式设置
`message_lanes = false`。smoke 使用冻结的两 peer baseline；该入口不适用于 Message V1
message-lane profile。

## 2. 运行

```sh
cargo xtask axvisor test qemu --arch aarch64 \
  --test-case qemu/aarch64/ivshmem-smoke
```

`guest-builds.toml` 先构建当前 checkout 中的 publisher 和 subscriber，再把两个 flat
binary 装入 AxVisor 的 VM 配置。QEMU 以 `axvisor.vm_start=1,2` 启动两个客户机。

## 3. 判定

publisher 发送 48 字节请求；subscriber 校验请求后返回 48 字节响应；publisher 校验响应
后发送最终消息；subscriber 校验最终消息并关闭会话；publisher 观察到会话关闭并完成
重新打开检查。只有走完整条路径后，两端才分别输出稳定 pass 行。

console 检查必须同时看到：

```text
ivshmem message smoke pass backend=ivshmem-pci role=publisher peer=0 len=48 path=48-byte
ivshmem message smoke pass backend=ivshmem-pci role=subscriber peer=1 len=48 path=48-byte
```

主机先接入 VM 1，等待 publisher pass；publisher 主函数正常退出后控制台自然返回
`axvisor:/$`，主机再接入 VM 2 并等待 subscriber pass。任一端的
`ivshmem message smoke failed backend=ivshmem-pci role=...`、内核 panic、未处理 page
fault 或 VM 启动失败都会终止用例。

## 4. 维护约束

- 两端必须保持相同的 `group_id`、`max_peers`、`common_size`、`output_size` 和
  `message_lanes`。
- 本用例必须继续从当前 checkout 构建两端，不能改回 managed image，否则无法证明
  subscriber 的新实现被 CI 实际启动。
- `ivshmem-mix` 仍是异构 managed-image 用例；更新 Linux、StarryOS 或 Zephyr 镜像时
  不改动本 smoke 的资源来源。
