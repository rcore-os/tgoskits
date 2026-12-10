# 原生 ivshmem 功能检查

本目录维护基于 `ivshmem-pci` 的 BallPick 用例。当前
[functional](functional/README.md) 在同一次 UART6 板卡启动中验证 Linux、
StarryOS 与 Zephyr 三条原生 ivshmem 链路，以及超时、取消、VM reset 和
reset 后的新通信。

从 TGOSKits 仓库根目录执行：

```bash
cargo xtask axvisor app board -g normal \
  -t board-ballpick-robot/ivshmem/functional \
  --server <服务地址> --port <端口>
```

板卡配置默认使用 `BallPick-Robot`，只有本地 runner 注册了等价物理 UART6
profile 时才需要追加 `--board-type OrangePi-5-Plus-Robot-UART6` 覆盖默认值。
