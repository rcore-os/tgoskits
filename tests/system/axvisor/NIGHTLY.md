# AxVisor 夜间回归

启用 Jenkins 全局变量 `TGOSKITS_SCHEDULES=true` 并更新任务后，`tgoskits-axvisor-nightly` 每天北京时间 03:20 全量运行。也可从 Jenkins 手动构建该任务。

- [夜间 QEMU 检查](../../../scripts/jenkins/checks/apps/axvisor/qemu.toml) 覆盖 AArch64 GICv2 和 GICv3 定时器压力测试，以及独立运行的 99 台客户机 `ivshmem-mesh` 压力测试。
- [夜间板测](../../../scripts/jenkins/checks/apps/axvisor/boards.toml) 中的 OrangePi 模板暂时停用。
- [日常检查](../../../scripts/jenkins/checks/test-suit/axvisor/) 由主 CI 调度。性能测量由 `tgoskits-benchmarks` 在北京时间 05:40 独立运行。

在仓库根目录查看计划和运行夜间回归。

```bash
cargo xtask ci test --group axvisor-nightly --list
cargo xtask ci test --group benchmarks --list
cargo xtask ci test --group axvisor-nightly
```

本地默认排除实体板卡。Jenkins 的检查结果见对应构建的 JUnit 报告和归档日志。
