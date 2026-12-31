# RK3588 组件化内核验收测例

在 Orange Pi 5 Plus 上通过 AxVisor 验证七项指标。各目录分别提供手动测试入口、配置、准备步骤和判据。按需选择一组，从仓库根目录执行对应 README 的命令。测试沿用当前内核，不需要额外的优化补丁。

| 测例 | 验收目标 | 运行方式 |
| --- | --- | --- |
| [虚拟化开销](virtualization-overhead-test/README.md) | LMBench 23 项开销均 ≤5% | 同一板卡先启动裸机，再启动八核 Linux 客户机，每侧采集 10 轮 |
| [启动与重启](vm-startup-time-test/README.md) | 从创建到 Shell 就绪、运行中原地复位到 Shell 就绪均 ≤5 秒 | 运行中提交 `vm reset 1`，包含重新接入控制台的时间。自动模式用 `uname` 检查响应 |
| [设备支持](device-support-test/README.md) | 支持串口、网络、存储、总线共 4 类设备 | 在同一 Ubuntu 客户机中验证命令收发、联网、文件读写和虚拟 PCI BAR 读写 |
| [硬实时](hard-real-time-preemption-test/README.md) | 抢占延迟 ≤50 μs、响应时间抖动 ≤20 μs、定时器中断响应延迟 ≤20 μs | Linux 运行 cyclictest，Zephyr 独占 Cortex-A76 CPU4。抢占延迟的完整验收还需示波器测量 |

## 板端文件约定

- 公共内核、设备树、初始内存盘及 Ubuntu 根盘放在 `/componentized-kernel/guest/`。先核实版本、驱动和校验值。已有文件满足条件时直接复用，遇到同名不同内容时先核实来源，勿覆盖。保留板上原有 `/guest/` 及其他测例的数据。
- 开销测试的脚本、工具和历次结果放在 `/componentized-kernel/guest-tests/lmbench/`。两侧顺序使用相同的 6.1.99 内核和 eMMC 根分区，每次对照用一个新编号。直通期间不要从其他系统写入此分区。
- 设备和硬实时测试顺序复用兼容的 Linux 内核与 Ubuntu 根盘。文件名不能证明内核支持 PCI，设备测试须确认 `CONFIG_PCI_HOST_GENERIC`。设备测试独占可写根盘，删除测试文件并正常关机后再释放。硬实时以只读方式使用干净的根盘，临时负载日志写入内存，固件独放在 `/componentized-kernel/guest-tests/hard-real-time-preemption/zephyr.bin`。
- 启动与重启测试从本地源码构建 ArceOS 并随启动包加载，不在 eMMC 留下测例文件。

记录板卡、代码版本、使用的镜像、串口输出和文件变动。完整样本超过门槛时记录 FAIL，缺失样本或比较条件不一致时重新核对环境，两者分别报告。
