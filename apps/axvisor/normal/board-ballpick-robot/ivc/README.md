# IVC 客户机通信检查

本目录包含两个相互独立的板卡 IVC 场景。功能检查从板卡根文件系统的 `/guest/ivshmem/ballpick` 启动 guest，并使用原生 ivshmem 完成三端通信、取消和 reset 恢复；传输基准保留其现有 prepared artifact 与命令行为。两个场景分别维护构建配置、交互配置和自动判定规则。

## 1. 测试场景

根据验证目标选择子目录，各场景的 README 包含准备、手动启动和自动执行命令。

### 1.1 功能检查

[functional](functional/README.md) 在同一次 UART6 板卡启动中验证 Linux、StarryOS、Zephyr 三条原生 ivshmem 链路，以及超时、取消、VM reset 和 reset 后的新通信。三端启动资产由 tgosimages 从 TGOSKits Git ref 构建，并手动复制到板卡 `/guest/ivshmem/ballpick`；`functional/configs/zephyr-smp1.toml` 继续保留 UART6 直通。

### 1.2 传输基准

[benchmark](benchmark/README.md) 验证 StarryOS 与 Zephyr 四组各 100 次传输的两端结果、字节数和块数。该既有场景的 prepared artifact、构建入口、板级命令和判定规则不受本 PR 的 functional 迁移影响。

## 2. 自动执行

从 TGOSKits 仓库根目录运行所需子目录。两个子目录的板卡配置默认使用
`BallPick-Robot`，因此正常板卡命令只需提供服务地址和端口：

```bash
cargo xtask axvisor app board -g normal \
  -t board-ballpick-robot/ivc/functional \
  --server <服务地址> --port <端口>
cargo xtask axvisor app board -g normal \
  -t board-ballpick-robot/ivc/benchmark \
  --server <服务地址> --port <端口>
```

两个入口均须完成各自的客户机结果检查，且外层命令返回 0。选择父目录 `board-ballpick-robot/ivc` 会执行两个场景。

只有当本地板卡 runner 实际注册了等价物理 UART6 profile 时，才需要显式追加
`--board-type OrangePi-5-Plus-Robot-UART6` 覆盖默认值。
