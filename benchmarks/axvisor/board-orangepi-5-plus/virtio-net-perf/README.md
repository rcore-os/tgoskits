# Orange Pi 5 Plus 双 Linux virtio-net iperf3 基准

VM1 固定在 A55 CPU `0x100`，使用官方 BusyBox initramfs 常驻
`iperf3 -s --format g`；VM2 固定在 A55 CPU `0x200`，通过 AxVisor 内置单对队列
`virtio-net` 依次运行 60 秒单流正向和反向测试。镜像准备流程使用所需 aarch64
交叉工具，并以固定源码构建、带入真实的静态 iperf3 3.19.1。

`iperf3 --format g` 只保留两位小数，低速时会丢失有效精度，因此测试保留
VM2 客户端的 `--format m` 原始日志，并在 guest 输出及结果行中换算为十进制
Gbps。结果优先使用 `Server output:` 之前的客户端 receiver 吞吐，避免 server
区间覆盖客户端本地方向结果。显示时会统一处理客户端与 server output 中的
`Mbits/sec` 和 `Gbits/sec` 字段，其他 iperf 区间、注释及退出状态保持不变；
例如 `495 Mbits/sec` 显示为 `0.495 Gbps`。

## 标准命令

```bash
cargo xtask axvisor test board \
  --board orangepi-5-plus-virtio-net-peer \
  --test-case performance
```

## 结果

VM2 的命令只有在两个方向均成功时才输出：

```text
AXVISOR_IPERF3_SUMMARY=PASS mode=both duration_seconds=60 streams=1 forward_status=0 reverse_status=0
```

逐方向结果保存 `AXVISOR_IPERF3_RESULT` 的 `throughput_gbps` 字段，并写入
`virtio-net-iperf3/{forward,reverse}/throughput` Gbps 指标。报告器仍可读取
旧日志中的 `throughput_mbps`，但只在解析入口换算一次。
