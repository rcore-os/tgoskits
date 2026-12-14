# Orange Pi 5 Plus 四组合 virtio-net 基准

同一个板卡租约内按固定顺序运行四组 guest 对：

| VM | 服务器 | 客户端 | 工作负载 |
| --- | --- | --- | --- |
| 1/2 | Linux `.15` | Linux `.16` | ESnet iperf3 3.19.1 |
| 3/4 | StarryOS `.15` | StarryOS `.16` | ESnet iperf3 3.19.1 |
| 5/6 | ArceOS `.15` | ArceOS `.16` | ArceOS `iperf3-compat` |
| 7/8 | StarryOS `.15` | Linux `.16` | ESnet iperf3 3.19.1 |

每台 guest 均为单 vCPU；服务器固定在 A76 CPU `0x400`，客户端固定在
A76 CPU `0x600`。MAC 第五字节按组合依次为 `02`、`03`、`04`、`05`，
最后字节 `01`/`02` 分别表示服务器/客户端。Linux 和 StarryOS 虚拟机使用
相同的 1 GiB 低地址内存区间，并分别提供 PL011 console 和 virtio-net。
每组完成后先停止并删除两台 VM，再启动下一组，避免复用 CPU 和地址时残留。

## CPU 频率固定与复核

板测在启动 VM1 前执行：

```text
cpufreq set --frequency-hz 1800000000 --domains 1,2
```

RK3588 驱动把 A55 集群暴露为 domain `0`，两个 A76 PCPU 对分别暴露为
domain `1` 和 `2`。`set` 先确认两个 A76 domain 的 `available_opps` 都包含
同一个精确频点，再通过 `ax_runtime::cpufreq::set_fixed_frequency` 应用，并用
`snapshot` 的 `current_opp` 逐域复核。设置失败、频点当前不可用或回读不一致
都会输出 `AXVISOR_CPUFREQ_SET=FAIL`，不会回退到其他频点继续比较吞吐。

全部四组 VM 停止并删除后执行 `cpufreq status`。该命令复用本次启动中最近一次
成功 `set` 保存的 frequency 和 domain 集合，打印每域状态并只在所有回读都精确
等于 nominal 时输出：

```text
AXVISOR_CPUFREQ_SET=PASS domains=1,2 nominal_hz=1800000000
AXVISOR_CPUFREQ_STATUS=PASS domains=1,2 nominal_hz=1800000000
```

逐域日志使用 `nominal_hz` 和 `readback_hz`，并标明
`readback_source=runtime-current-opp`。这个回读是 runtime/driver 确认的策略
OPP，不是 PMU 实测 CPU 频率；性能结论不能把两者当作同一证据。板测还把
`AXVISOR_CPUFREQ_SET=FAIL`、`AXVISOR_CPUFREQ_STATUS=FAIL` 和现有
fixed-policy 因温控或依赖上限而产生的
`fixed request ... constrained to ...` warning，以及实际的
`hardware limit refresh failed:` / `domain ... policy update failed:` 纳入
失败条件，因此中途降档或策略刷新失败不会被静默解释为同一频点比较。

首次 nominal 只在上述首个板测命令中配置；结束复核使用同一次进程内 checkpoint。
需要更换频点时，集中修改该命令的 `--frequency-hz`，并确认新值同时存在于两个
A76 domain 当前可用的 OPP 表中。该控制只由本 board 配置启用，不修改其他
AxVisor workload 的 governor 或 A55 策略。

其余三组运行 ESnet iperf3 3.19.1，客户端执行单流、60 秒、port 5201
的正向和反向测试，记录 receiver 吞吐。Linux 与 StarryOS initramfs 都把
同一个 helper 安装为 `/usr/local/bin/axvisor-virtio-net-bench`，并使用
`AXVISOR_VIRTIO_NET_BENCH_READY role=... ip=...`、方向结果和双向总结标记。

第三组使用 ArceOS 包内实现的 iperf3-compatible 子集，不加载 ESnet 二进制。
客户端依次执行一个单流 IPv4 TCP 正向测试和反向测试，每个方向 60 秒；
正向 receiver 字节数和耗时来自 ArceOS 服务器，反向 receiver 由 ArceOS
客户端本地计量。两个方向分别输出正 `throughput_gbps` 的方向结果，随后
客户端输出双向总结并退出。服务器继续接受方向会话，直到宿主显式停止 VM5。

ArceOS 客户端和服务器从 virtio-net MAC 最后字节选择角色，并使用
`pair=arceos-arceos` 标识结果。板卡流程分别等待正向、反向和双向总结三个
成功标记；任一方面缺失或吞吐不为正时，矩阵都不能通过。

Linux 镜像使用官方 BusyBox initramfs 和固定源码构建的静态 iperf3 3.19.1。
StarryOS 使用当前 checkout 构建的 AArch64 内核，并由同一准备流程生成
server/client initramfs。共同默认路径为：

```text
target/aarch64-unknown-none-softfloat/release/starryos.bin
target/axbuild/virtio-net-perf/starry/initramfs-server.cpio.gz
target/axbuild/virtio-net-perf/starry/initramfs-client.cpio.gz
```

`guest-builds.toml` 在宿主构建前执行：

```text
bash benchmarks/axvisor/board-orangepi-5-plus/virtio-net-perf/prepare-matrix.sh
```

该准备入口负责生成矩阵所需的镜像；ArceOS 客户机则通过
`performance/guest-build-arceos.toml` 从当前源码构建。该配置启用
`iperf3-compat` 包 feature，并在构建环境中设置 `AXVIRTIO_IPERF3=1`。
`serde_json` 和 iperf3-compatible 协议模块只在启用该 feature 时参与编译，
普通心跳或五轮固定负载构建不需要它。

```toml
features = ["net", "ax-driver/virtio-net", "iperf3-compat"]
env = { AXVIRTIO_ROLE = "auto", AXVIRTIO_IPERF3 = "1" }
```

这些环境值是构建期选择项。原始五轮固定负载模式和心跳模式仍可选择：

```text
五轮固定负载：不设置 AXVIRTIO_IPERF3，设置 AXVIRTIO_BENCH=1
心跳模式：    同时不设置 AXVIRTIO_IPERF3 和 AXVIRTIO_BENCH
```

例如将 `guest-build-arceos.toml` 的 `env` 改为
`{ AXVIRTIO_ROLE = "auto", AXVIRTIO_BENCH = "1" }` 可运行客户端 5 轮、
每轮 512 Mb 的 TX/RX 测量；完全去掉这两个选择项则运行持久 TCP 心跳。
`iperf3-compat` feature 可以保留，因为选择项仍决定实际工作负载。

## 标准命令

```bash
cargo xtask axvisor test board \
  --board orangepi-5-plus-virtio-net-peer \
  --test-case performance
```

该标准入口会读取 `performance/postprocess.toml`，仅在当前单次 prepared-board
执行期间镜像 stdout，stderr 保持原样，并在全部方向结果及矩阵门禁通过后调用
`scripts/test/ci_perf_report.py` 汇总当前串口输出。无需手工 `tee` 或再次
执行命令。串口 marker 仍由 `AXVISOR_IPERF3_RESULT` 和最终
`AXVISOR_IPERF3_MATRIX` 产生，表格数值不是固定常量；命令回显不会当作结果。
`postprocess.toml` 的 `parser` 选择现有 `ci_perf_report.py` 解析器，
`id` 和 `name` 标识输出，`require_complete_iperf3_matrix` 与
`expected_iperf3_pairs = 4` 共同要求四组八方向及最终 gate 完整一致。
每个选中的测例独立读取自己的 sidecar；未配置报告的测例仍走原有共享构建、
执行和重试流程。选择 board 配置中的检查子集时保留诊断语义，不运行该
case 级完整矩阵汇总。

```text
board_id: `OrangePi-5-Plus-4`

#### virtio-net iperf3 接收端吞吐量（Gbps）

| 组合 | 客户端 | 服务端 | A76 nominal Hz | 正向接收端 Gbps | 反向接收端 Gbps |
| --- | --- | --- | --- | --- | --- |
| linux-linux | linux-client | linux-server | 1800000000 | ... | ... |
| starryos-starryos | starryos-client | starryos-server | 1800000000 | ... | ... |
| arceos-arceos | arceos-client | arceos-server | 1800000000 | ... | ... |
| linux-starryos | linux-client | starryos-server | 1800000000 | ... | ... |
```

汇总表只在四组各有一个 `AXVISOR_IPERF3_RESULT=PASS` 且 `status=0` 的正向、
反向结果，并且最终 gate 列出的组合与结果完全一致时生成。缺失、重复、
非零退出码、FAIL 或不一致的方向不会被补成 0 或 PASS；严格后处理会令
命令失败并指出缺失项。`A76 nominal Hz` 列只在前后 `SET`/`STATUS` 成功
marker、domain `1,2`、nominal 和逐域 readback 全部一致时出现；它是共同
nominal 目标频率，不是 PMU 实测频率。旧日志没有这些 marker 时继续生成
原有表结构。

## 结果

三组 ESnet iperf3 客户端只有在正向和反向都成功时才输出 pair 明确的总结：

```text
AXVISOR_IPERF3_SUMMARY=PASS pair=linux-linux mode=both duration_seconds=60 streams=1 forward_status=0 reverse_status=0
AXVISOR_IPERF3_SUMMARY=PASS pair=starryos-starryos mode=both duration_seconds=60 streams=1 forward_status=0 reverse_status=0
AXVISOR_IPERF3_SUMMARY=PASS pair=linux-starryos mode=both duration_seconds=60 streams=1 forward_status=0 reverse_status=0
```

ArceOS 客户端输出两个方向结果和一个双向总结：

```text
AXVISOR_IPERF3_RESULT=PASS direction=forward status=0 duration_seconds=60 streams=1 throughput_gbps=... sender=arceos-client receiver=arceos-server pair=arceos-arceos
AXVISOR_IPERF3_RESULT=PASS direction=reverse status=0 duration_seconds=60 streams=1 throughput_gbps=... sender=arceos-server receiver=arceos-client pair=arceos-arceos
AXVISOR_IPERF3_SUMMARY=PASS mode=both duration_seconds=60 streams=1 forward_status=0 reverse_status=0 pair=arceos-arceos
```

逐方向结果保存在 `AXVISOR_IPERF3_RESULT` 的 `throughput_gbps` 字段，
并记录发送端、接收端、方向和耗时。ESnet guest 的 `iperf3 --format m`
原始值只在 guest 输出和结果行中换算一次为十进制 Gbps，避免
`--format g` 在低速时丢失精度。报告中 ArceOS 和 ESnet 结果通过 guest pair、
sender 和 receiver 区分，不把 ArceOS 自实现当作 ESnet 二进制。

五轮固定负载的既有标记和 Gbps 显示格式保持不变：

```text
AXVISOR_VIRTIO_NET_BENCH_SAMPLE direction=tx index=0 bits=512Mb elapsed=... throughput=...Gbps
AXVISOR_VIRTIO_NET_BENCH_SAMPLE direction=rx index=0 bits=512Mb elapsed=... throughput=...Gbps
AXVISOR_VIRTIO_NET_BENCH_RESULT=PASS direction=tx avg=...Gbps samples=5 bits=512Mb rounds=5
AXVISOR_VIRTIO_NET_BENCH_RESULT=PASS direction=rx avg=...Gbps samples=5 bits=512Mb rounds=5
```

宿主只有在四组双向结果全部出现并完成最后一组 VM 清理后才输出唯一的矩阵门禁：

```text
AXVISOR_IPERF3_MATRIX=PASS pairs=linux-linux,starryos-starryos,arceos-arceos,linux-starryos
```

ArceOS 子集支持单流 IPv4 TCP、1 至 600 秒时间模式、正向或反向会话，以及
与 iperf3 3.19.1 相符的 cookie、控制状态和长度前缀 JSON 结果交换。它不支持
UDP、多流、`--bidir`、认证、间隔统计打印、重传统计或完整 iperf3 CLI/JSON
接口；互操作范围限于上述已测 TCP 子集，不能替代标准 iperf3 可执行文件。
当前实现已在目标板卡和实际 ESnet iperf3 3.19.1 端点上验证过该子集；
它不是失败的 libiperf 原生移植路径。

这些数字描述当前板卡、固件、Guest OS、应用实现和单 vCPU 配置下的本次
端到端 receiver 观测值。ESnet 与 ArceOS iperf3-compatible 的协议栈和应用
开销不同，结果不应跨实现拼成同一条性能曲线；它们也都不是硬件理论上限，
不构成跨构建或跨批次稳定复现的性能基线。
