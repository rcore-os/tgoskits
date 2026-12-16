# Orange Pi 5 Plus 四组合 virtio-net 基准

同一个板卡租约内按固定顺序运行四组 guest 对：

| VM | 服务器 | 客户端 | 工作负载 |
| --- | --- | --- | --- |
| 1/2 | Linux `.15` | Linux `.16` | ESnet iperf3 3.19.1 |
| 3/4 | StarryOS `.15` | StarryOS `.16` | ESnet iperf3 3.19.1 |
| 5/6 | ArceOS `.15` | ArceOS `.16` | ArceOS `arceos-compat-v1`（兼容 iperf3 3.19.1） |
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

板测要求两个 A76 domain 都以精确的 `1800000000` Hz 完成设置和前后复核：
启动前必须依次看到两个 domain 的 `AXVISOR_CPUFREQ_FIXED` 逐域记录及
`AXVISOR_CPUFREQ_SET=PASS`，全部 VM 清理后必须依次看到两个 domain 的
`AXVISOR_CPUFREQ_STATUS` 逐域记录及 `AXVISOR_CPUFREQ_STATUS=PASS`。前后
marker 都要求 `domains=1,2` 且 `nominal_hz=1800000000`；逐域记录还要求
`readback_hz=1800000000` 和 `readback_source=runtime-current-opp`。任一 domain
当前不可用或回读不一致时，该轮立即失败，不得降频、伪造分档或复制其他芯片的
电压表来换取同频，也不得进入同频吞吐对比。

Orange Pi 5 Plus 4 号板对 A76 PVTM 档 1/2 的 1.8 GHz 放行目前只有短时常温
标定。独立电源/时钟审查通过前维持原有保守上限，匹配档 1/2 的标准 SKU 大核域
回退到该上限；已采集的 4 号板结果标为实验配置，不用于网络优化收益。若回退后
任一 A76 domain 无法满足 `1800000000` Hz，该轮明确失败且不可对比。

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

其余三组运行 ESnet iperf3 3.19.1，客户端通过 `iperf3 -J` 执行单流、60 秒、
port 5201 的正向和反向测试。helper 从客户端 JSON 的
`end.sum_received.bytes` 与 `end.sum_received.seconds` 提取接收端字节数
`receiver_bytes` 和实测秒数 `elapsed_seconds`，并按
`receiver_bytes * 8 / elapsed_seconds / 1e9` 计算 `throughput_gbps`（至少 6 位
有效数字）。helper 同时核对原始 JSON 的 `.start.version`：只有精确等于
`"iperf 3.19.1"` 时才接受该结果；即使通过 `IPERF3_BIN` 外部指定二进制，版本
字段缺失或不一致也会使该方向明确失败，不会输出 `implementation=esnet-3.19.1`。
测试不启用 `--get-server-output`，不混入 server output；原始 JSON 会原样输出到
guest console 供复核。Linux 与 StarryOS initramfs 都把同一个 helper 安装为
`/usr/local/bin/axvisor-virtio-net-bench`，并使用
`AXVISOR_VIRTIO_NET_BENCH_READY role=... ip=...`、方向结果和双向总结标记。

第三组使用 ArceOS 包内实现的 iperf3-compatible 子集，不加载 ESnet 二进制。
协议兼容目标为 iperf3 3.19.1，线协议参数中的 `client_version` 保持 `3.19.1`
以保留与标准端点的互通；实现自身通过 `implementation=arceos-compat-v1` 明确
标识。客户端依次执行一个单流 IPv4 TCP 正向测试和反向测试，每个方向请求
60 秒；正向接收端字节数和实测耗时来自 ArceOS 服务器，反向接收端由 ArceOS
客户端本地计量。服务器在发布 `TEST_START` 前开始计时，在收到 `TEST_END` 时
结束窗口；实现拒绝早于请求时长的 `TEST_END`、传输期间的异常控制状态和提前
断开的连接，窗口外的字节不计入成绩。两个方向分别输出正 `throughput_gbps` 的
方向结果，并在末尾追加 `implementation=arceos-compat-v1`、
`receiver_bytes` 和 `elapsed_seconds`，随后客户端输出双向总结并退出。服务器
继续接受方向会话，直到宿主显式停止 VM5。

ArceOS 客户端和服务器从 virtio-net MAC 最后字节选择角色，并使用
`pair=arceos-arceos` 标识结果。板卡流程分别等待正向、反向和双向总结三个
成功标记；任一方面缺失或吞吐不为正时，该轮结果无效。

Linux 镜像使用官方 BusyBox initramfs 和固定源码构建的静态 iperf3 3.19.1。
若通过 `IPERF3_BIN` 复用外部静态二进制，它仍必须是 iperf 3.19.1；运行期 helper
会依据 `-J` JSON 的 `.start.version` 精确核对，缺失或不一致即失败。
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
普通心跳或五轮固定负载构建不需要它。ArceOS 客户机日志级别设为 `Warn`，
保留警告和错误、抑制传输期的 `INFO` 日志，减少非测试串口输出与结果行的交错
污染；结果校验规则不放宽。

```toml
features = ["net", "ax-driver/virtio-net", "iperf3-compat"]
env = { AXVIRTIO_ROLE = "auto", AXVIRTIO_IPERF3 = "1" }
log = "Warn"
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
执行期间镜像 stdout，stderr 保持原样，并在板卡步骤全部完成后调用
`scripts/test/ci_perf_report.py` 汇总当前串口输出。无需手工 `tee` 或再次
执行命令。串口 marker 由 `AXVISOR_IPERF3_RESULT`、`AXVISOR_IPERF3_SUMMARY`
和最终 `AXVISOR_IPERF3_MATRIX=END` 产生；`END` 只表示流程走到末尾，不作为
通过判定。表格数值不是固定常量，命令回显不会当作结果。
`postprocess.toml` 的 `parser` 选择现有 `ci_perf_report.py` 解析器，
`id` 和 `name` 标识输出，`require_complete_iperf3_matrix` 与
`expected_iperf3_pairs = 4` 共同要求四组八方向、接收端原始数据、退出码和
频率复核记录完整一致。
每个选中的测例独立读取自己的 sidecar；未配置报告的测例仍走原有共享构建、
执行和重试流程。选择 board 配置中的检查子集时保留诊断语义，不运行该
case 级完整矩阵汇总。

```text
board_id: `OrangePi-5-Plus-<板号>`

#### virtio-net iperf3 接收端吞吐量（Gbps）

| 组合 | 客户端 | 服务端 | A76 nominal Hz | 正向接收端 Gbps | 反向接收端 Gbps |
| --- | --- | --- | --- | --- | --- |
| linux-linux | linux-client | linux-server | 1800000000 | ... | ... |
| starryos-starryos | starryos-client | starryos-server | 1800000000 | ... | ... |
| arceos-arceos | arceos-client | arceos-server | 1800000000 | ... | ... |
| linux-starryos | linux-client | starryos-server | 1800000000 | ... | ... |
```

汇总表只在四组各有一个 `AXVISOR_IPERF3_RESULT=PASS` 且 `status=0` 的正向、
反向结果，每条结果都带有 `implementation`、正整数 `receiver_bytes`、正小数
`elapsed_seconds`，且 `throughput_gbps` 与
`receiver_bytes * 8 / elapsed_seconds / 1e9` 一致，最终
`AXVISOR_IPERF3_MATRIX=END` 列出的组合与结果完全一致时生成。缺失、重复、
跨轮拼接、非零退出码、FAIL、方向或端点不一致，以及吞吐与接收端原始数据不符，
都不会被补成 0 或 PASS；严格后处理会令命令失败并指出问题。
`A76 nominal Hz` 列只在前后 `SET`/`STATUS` 成功 marker、domain `1,2`、精确
`1800000000` 和两个 domain 的逐域 readback 全部一致时出现；它是共同 nominal
目标频率，不是 PMU 实测频率。旧日志缺少 `receiver_bytes`、`elapsed_seconds`、
实现标识或完整频率记录时仍可阅读，但不能重算或作为严格同频性能结果发布。

## 结果

三组 ESnet iperf3 客户端只有在正向和反向都成功时才输出 pair 明确的总结：

```text
AXVISOR_IPERF3_SUMMARY=PASS pair=linux-linux mode=both duration_seconds=60 streams=1 forward_status=0 reverse_status=0
AXVISOR_IPERF3_SUMMARY=PASS pair=starryos-starryos mode=both duration_seconds=60 streams=1 forward_status=0 reverse_status=0
AXVISOR_IPERF3_SUMMARY=PASS pair=linux-starryos mode=both duration_seconds=60 streams=1 forward_status=0 reverse_status=0
```

ESnet 客户端每个方向在原有字段之后追加实现标识和接收端原始数据：

```text
AXVISOR_IPERF3_RESULT=PASS pair=linux-linux direction=forward status=0 duration_seconds=60 streams=1 throughput_gbps=... sender=linux-client receiver=linux-server implementation=esnet-3.19.1 receiver_bytes=... elapsed_seconds=...
AXVISOR_IPERF3_RESULT=PASS pair=linux-linux direction=reverse status=0 duration_seconds=60 streams=1 throughput_gbps=... sender=linux-server receiver=linux-client implementation=esnet-3.19.1 receiver_bytes=... elapsed_seconds=...
```

ArceOS 客户端输出两个方向结果和一个双向总结：

```text
AXVISOR_IPERF3_RESULT=PASS direction=forward status=0 duration_seconds=60 streams=1 throughput_gbps=... sender=arceos-client receiver=arceos-server pair=arceos-arceos implementation=arceos-compat-v1 receiver_bytes=... elapsed_seconds=...
AXVISOR_IPERF3_RESULT=PASS direction=reverse status=0 duration_seconds=60 streams=1 throughput_gbps=... sender=arceos-server receiver=arceos-client pair=arceos-arceos implementation=arceos-compat-v1 receiver_bytes=... elapsed_seconds=...
AXVISOR_IPERF3_SUMMARY=PASS mode=both duration_seconds=60 streams=1 forward_status=0 reverse_status=0 pair=arceos-arceos
```

`AXVISOR_IPERF3_RESULT=PASS` 保留原有字段和顺序，并在末尾追加
`implementation=... receiver_bytes=... elapsed_seconds=...`。ESnet 组使用
`implementation=esnet-3.19.1`，仅在 `iperf3 -J` 原始 JSON 的 `.start.version`
精确为 `"iperf 3.19.1"` 时输出；接收端字节数和实测秒数取自 `.end.sum_received`，
版本字段缺失或不一致时该方向失败。ArceOS 组使用 `implementation=arceos-compat-v1`，
协议兼容目标仍为 iperf3 3.19.1。`throughput_gbps` 统一按
`receiver_bytes * 8 / elapsed_seconds / 1e9` 计算并保留至少 6 位有效数字。
ESnet 原始 JSON 原样保留在串口日志中供复核，且不混入 server output；报告通过
guest pair、sender、receiver 和 implementation 区分实现，不把 ArceOS 自实现
当作 ESnet 二进制。

五轮固定负载的既有标记和 Gbps 显示格式保持不变：

```text
AXVISOR_VIRTIO_NET_BENCH_SAMPLE direction=tx index=0 bits=512Mb elapsed=... throughput=...Gbps
AXVISOR_VIRTIO_NET_BENCH_SAMPLE direction=rx index=0 bits=512Mb elapsed=... throughput=...Gbps
AXVISOR_VIRTIO_NET_BENCH_RESULT=PASS direction=tx avg=...Gbps samples=5 bits=512Mb rounds=5
AXVISOR_VIRTIO_NET_BENCH_RESULT=PASS direction=rx avg=...Gbps samples=5 bits=512Mb rounds=5
```

宿主只有在四组流程都完成并清理最后一组 VM 后才输出唯一的结束标记，pairs
顺序保持固定：

```text
AXVISOR_IPERF3_MATRIX=END pairs=linux-linux,starryos-starryos,arceos-arceos,linux-starryos
```

`AXVISOR_IPERF3_MATRIX=END` 只表示板测流程走到末尾，不证明结果有效。四组八方向
结果的完整性、唯一性、时长与流数、接收端数据、吞吐复算及频率前后记录均由严格
后处理校验，任一项不满足都不能发布为有效性能结果。

ArceOS 子集支持单流 IPv4 TCP、1 至 600 秒时间模式、正向或反向会话，以及
与 iperf3 3.19.1 相符的 cookie、控制状态和长度前缀 JSON 结果交换；线协议参数
`client_version` 保持 `3.19.1` 以保留与标准端点的互通，日志中的
`implementation=arceos-compat-v1` 用于区分实现自身版本。它不支持 UDP、多流、
`--bidir`、认证、间隔统计打印、重传统计或完整 iperf3 CLI/JSON 接口；互操作
范围限于上述 TCP 子集，不能替代标准 iperf3 可执行文件。该子集在合入前须在
目标板卡和实际 ESnet iperf3 3.19.1 端点上完成双向互通、计时边界与提前结束
验证；它不是失败的 libiperf 原生移植路径。

这些数字描述当前板卡、固件、Guest OS、应用实现和单 vCPU 配置下的本次
端到端 receiver 观测值。ESnet 与 ArceOS iperf3-compatible 的协议栈和应用
开销不同，结果不应跨实现拼成同一条性能曲线；它们也都不是硬件理论上限，
不构成跨构建或跨批次稳定复现的性能基线。
