# Orange Pi 5 Plus KVM 与 AxVisor 工业分级实时闭环基准（TPS）

本目录实现 Orange Pi 5 Plus 上独立的工业分级实时闭环基准，用同一组 Linux 与
Zephyr 资产比较 KVM 与 AxVisor 的固定周期闭环 TPS。Linux 运行真正的官方
OpenPLC Runtime v4.4.1 `plc_main`，Zephyr 实时模拟受控设备，两端经 PCI
IVSHMEM BAR2 通信。本基准只有一个评分与报表指标：闭环 TPS
（`industrial-tiered/closed-transactions`，单位 `TPS`）；一级 Zephyr 控制与
三级 Linux 后台只决定同一档是否有效，不单独计分，也不形成独立指标。

## 1. 指标与三级有效性

### 二级：业务闭环（唯一指标）

Linux 业务闭环由 OpenPLC Runtime v4.4.1 的 10 ms task 调用 `bench_scan()` 驱动，
使用 ST PID、联锁、每站两次 64 字节往返、业务校验、超时清理、负载搜索和
150 ms settle。只有收到完整 ACK 的工位往返才计入闭环事务，成功档按
`closed_transactions_per_s = N * 100` 计算，三轮取最小值。

### 一级：Zephyr 1 ms 独立控制

Zephyr 在单核上以 `k_timer` 周期中断驱动独立的整数闭环控制与可观测状态，
该周期由中断独立触发，不依赖主线程的 IVSHMEM 忙轮询推进。内核 tick rate
配置为 10000 Hz 或更高，避免 1 ms 周期量化。

- `tier_rt_init(volatile void *bar2)` 在 Zephyr 主线程进入 IVSHMEM 服务前
  调用一次。
- `tier_rt_begin(uint32_t seed)` 在每个新试探首次采样时调用，在锁内清零并
  重置本档窗口（包括上一失败档）；控制循环本身持续独立周期执行。
- 使用 ARM `cntvct`/`cntfrq` 绝对周期网格和相邻释放截止点检测迟到、漏拍，
  不以 ISR 执行耗时替代；错过的周期不补跑、不充数。
- 从 `tier_rt_begin()` 后的第一个后续 tick 起统计连续 1000 个周期。成功后
  Linux 在末周期的下一至两个 10 ms 回调中读取完整证据，超时失败；失败档
  可提前结束。额外等待只用于读取证据，不执行业务或后台工作。

Zephyr 独占写入 BAR2 偏移 `0x2000` 的独立证据页，避开既有控制帧。证据为
`volatile uint32_t` 数组：`[0]` 为最后写入的 ready（开始时清零，完成后写
`1`），`[1]` 为 seed，`[2]` 为 `rt_completed`，`[3]` 为 `rt_missed`，
`[4]` 为控制状态校验；发布顺序使用 ARM 内存屏障。

### 三级：Linux 固定后台

后台是 OpenPLC 进程内独立的 `SCHED_OTHER` pthread，显式设为普通调度而非
继承 FIFO，并与 PLC 共用 CPU0；不修改 PLC 的调度策略。

- `tier_bg_init()` 在第一个 `bench_scan` 初始化时调用一次，成功返回 `0`。
- `tier_bg_begin(start_cycles, frequency, seed)` 每档开始时传入 Linux
  `cntvct` 原始计数、频率和 seed。
- `tier_bg_read(completed, checksum)` 非阻塞读取当前快照。
- 每档 1 秒内按 10 ms 节拍释放共 100 个工业数据统计作业；只执行已到期
  作业，窗口内可追赶，窗口外工作不计入本档。
- 每个作业对 32768 个由 seed 派生的确定性工业采样执行滤波、聚合和校验，
  并输出可复算的校验值。
- 作业与快照同步隔离；早停档与下一档之间保持 150 ms 重置间隔，避免竞态
  和串档。等待基于单调时钟定时，减少忙耗对 PLC 的干扰。

## 2. 协议、证据字段与合格条件

`PLAN`、`TRIAL`、`REPEAT`、`SUMMARY`、`DONE` 使用 `INDUSTRIAL_TIERED_*` 标记，
协议固定为 `protocol=industrial-tiered`，`phase=closed`。比较结果 `RESULT`
包含协议、资产摘要、双方闭环 TPS、变化率、阈值和 `verdict`。

| 字段 | 固定值 |
| --- | --- |
| `protocol` | `industrial-tiered` |
| `phase` | `closed` |
| `period_ms` / `periods` / `repeats` | `10` / `100` / `3` |
| `settle_ms` | `150` |
| `max_batch` / `search` | `32768` / `double-then-bisect` |
| `rt_period_us` / `rt_required` | `1000` / `1000` |
| `bg_required` / `bg_samples` | `100` / `32768` |

`PLAN` 输出上述全部计划字段；每个 `TRIAL` 还输出
`rt_completed=<整数> rt_missed=<整数> bg_completed=<整数> bg_checksum=0x<八位十六进制>`。

成功档必须同时满足：

- 业务校验一致（`consistent=1`），`completed == effective == expected` 且
  `overruns == 0`；
- `rt_completed == 1000` 且 `rt_missed == 0`；
- `bg_completed == 100` 且 `bg_checksum != 0`；
- 同一成功档的 `checksum` 和 `bg_checksum` 在 KVM 与 AxVisor 后端日志间一致，
  `bg_checksum` 不与 Zephyr 控制状态校验混用。

任一条件未满足即 `stable=0`，进入后续负载搜索且不产生成绩；早停的失败档
允许计数未完成或为零。证据按上述完整条件核验，不做放宽或补填。

运行标记使用 `INDUSTRIAL_TIERED_*` 前缀。运行时身份严格为
`version=v4.4.1 commit=fe0ccceb95406c3ad35ad9aa6490966b8cd09be7 engine=plc_main`。

## 3. 资产与可复现构建

`build.sh` 生成 6 个资产及 `SHA256SUMS`：
`linux/Image`、`linux/initramfs.cpio.gz`、`run-kvm.sh`、
`zephyr/axvisor/zephyr.bin`、`zephyr/axvisor/zephyr.dtb` 与
`zephyr/kvm/zephyr.elf`。Linux initramfs 包含官方 `plc_main`、所需动态库、
`log_receiver` 和 `build/libplc_bench.so`；`libplc_bench.so` 由
`apps/linux/industrial-tiered/plc/` 生成的 ST 程序、
`apps/linux/industrial-tiered/main.c` 及 `apps/common/industrial-tiered/`
对象链接，init 导出 `INDUSTRIAL_TIERED_BACKEND` 后执行
`./build/plc_main --print-logs`。

构建脚本与依赖位于本测例目录或 `apps/linux/industrial-tiered/`：

- `tests/benchmarks/axvisor/board-orangepi-5-plus/industrial-tiered/fetch-deps.sh`：
  获取并校验固定提交的 OpenPLC Runtime v4.4.1、STruCpp 与 Debian arm64
  依赖，并构建 STruCpp；
- `tests/benchmarks/axvisor/board-orangepi-5-plus/industrial-tiered/build-runtime.sh`：
  根据 `OPENPLC_SRC` 和 `ARM64_DEPS` 单独构建运行时根文件系统，`build.sh`
  会调用它；
- `apps/linux/industrial-tiered/log_receiver.c` 与
  `apps/linux/industrial-tiered/plc/`：Linux 日志接收及 ST 程序源码和构建脚本；
- `apps/common/industrial-tiered/`：闭环、分级控制和后台负载源码；
- `apps/zephyr/ivshmem/`：Zephyr IVSHMEM 模块与
  `samples/industrial-tiered` 设备侧实时模拟负载。

`tier_bg.c` 以 `-O2 -fPIC -pthread -std=gnu11` 并包含
`apps/common/industrial-tiered/include` 编译。

`fetch-deps.sh` 固定并校验 OpenPLC Runtime v4.4.1
（`fe0ccceb95406c3ad35ad9aa6490966b8cd09be7`）、STruCpp
（`1c148d1924bb2925f6598fd1fc8a9df18542d53f`）以及 Debian arm64 依赖：

```sh
sh tests/benchmarks/axvisor/board-orangepi-5-plus/industrial-tiered/fetch-deps.sh \
  /path/to/industrial-tiered-deps
```

首次执行需要网络及 `git`、`curl`、`sha256sum`、`dpkg-deb`、Node.js/npm。
`IMAGE`、`BUSYBOX`、Zephyr SDK 与 Zephyr 源码由执行环境提供。
`build-runtime.sh` 可单独生成运行时根文件系统：

```sh
OPENPLC_SRC=/path/to/industrial-tiered-deps/openplc-runtime \
ARM64_DEPS=/path/to/industrial-tiered-deps/arm64-deps \
sh tests/benchmarks/axvisor/board-orangepi-5-plus/industrial-tiered/build-runtime.sh \
  /path/to/runtime-root
```

按如下方式构建 6 文件资产：

```sh
IMAGE=/path/to/Image \
BUSYBOX=/path/to/busybox \
CROSS_COMPILE=/path/to/zephyr-sdk/aarch64-zephyr-elf/bin/aarch64-zephyr-elf- \
ZEPHYR_TOOLCHAIN_VARIANT=cross-compile \
ZEPHYR_BASE=/path/to/zephyr \
OPENPLC_SRC=/path/to/industrial-tiered-deps/openplc-runtime \
STRUCPP_SRC=/path/to/industrial-tiered-deps/strucpp \
ARM64_DEPS=/path/to/industrial-tiered-deps/arm64-deps \
sh tests/benchmarks/axvisor/board-orangepi-5-plus/industrial-tiered/build.sh \
  target/industrial-tiered-board
```

## 4. 实板运行与离线比较

运行器固定使用 `OrangePi-5-Plus-1`、`-b OrangePi-5-Plus`、`--wait-timeout 3m`，
两条路径均通过 `ostool board run` 执行。KVM 路径通过 `host/prepare.sh` 生成内存
宿主和临时配置；板端 init 对 `/dev/mmcblk0p2` 执行只读设置并以 `ro,noload`
挂载到 `/board`，挂载后只有只读才继续，不执行 fsck，也不向板载文件系统写入。
KVM 使用 `/dev/kvm` 启动两个单 vCPU QEMU，经 256 KiB `ivshmem-plain` 通信；
宿主标记统一使用 `TIERED_HOST_` 前缀（`TIERED_HOST_READY>`、`TIERED_HOST_END`、
`TIERED_HOST_FAIL`）。AxVisor 路径通过 `cargo xtask axvisor build` 生成并解析
guest bundle，再经 `ostool board run` 临时装载 AxVisor ELF 与 bundle；板端 shell
前缀为 `industrial-tiered>`。

两条路径使用固定的内存与 CPU 分配（Linux 到 CPU0、512 MiB；Zephyr 到 CPU2、
128 MiB）以及同一 BAR2 布局：Zephyr 写区从 `0x1000` 开始，Linux 写区从
`0x11000` 开始，均为 Normal NC；一级证据页位于 Zephyr 写区内的 `0x2000`。

运行前设置：

```sh
HOST_IMAGE=/path/to/Image \
BUSYBOX=/path/to/busybox \
INDUSTRIAL_TIERED_BOARD_DIR="$PWD/target/industrial-tiered-board" \
bash tests/benchmarks/axvisor/board-orangepi-5-plus/industrial-tiered/run.sh
```

`INDUSTRIAL_TIERED_BOARD_DIR` 默认为 `target/industrial-tiered-board`；
`INDUSTRIAL_TIERED_RAW_DIR` 本地默认为
`target/benchmarks/industrial-tiered/` 下的 UTC 时间戳目录，CI 默认为
`${RUNNER_TEMP}/benchmark-raw/industrial-tiered`。原始证据包括
`kvm.prepare.log`、`kvm.raw.log`、`axvisor.build.log` 与 `axvisor.raw.log`，
并输出 `INDUSTRIAL_TIERED_RUNTIME`、`INDUSTRIAL_TIERED_RAW path=...`。

采集后可在不连接板卡的情况下离线复算与比较。将下面示例中的日志目录替换为
实际目录后执行：

```sh
RAW_DIR=target/benchmarks/industrial-tiered/20260101T000000Z
bash tests/benchmarks/axvisor/board-orangepi-5-plus/industrial-tiered/run.sh \
  --compare "$RAW_DIR/kvm.raw.log" "$RAW_DIR/axvisor.raw.log"
```

有效比较输出单行 `INDUSTRIAL_TIERED_RESULT`，包含 `protocol=industrial-tiered`、
资产摘要、双方闭环 TPS、变化率、阈值和 `verdict`。CI 报表仅发布唯一指标
`industrial-tiered/closed-transactions`，单位为 `TPS`，一级和三级计数不形成独立
指标。低于 10% 报告阈值时以 0 退出；清单损坏、运行时身份不符、轮次未收敛、字段
缺失或篡改、业务 checksum 不一致、任一侧成功档的一级或三级计数未达要求，或同档
KVM 与 AxVisor 后端日志的 `bg_checksum` 不一致时，均返回非零且不产生 TPS 结论。

## 5. 日构建、限制与来源许可

`.github/ci/checks/benchmarks.toml` 注册工业分级测例
`test-axvisor-self-hosted-board-orangepi-5-plus-industrial-tiered`，归属 `AxVisor`
组和 `orangepi-5-plus` 资源组，执行
`bash tests/benchmarks/axvisor/board-orangepi-5-plus/industrial-tiered/run.sh
--allow-missing-dependencies`。缺少依赖或资产时输出
`INDUSTRIAL_TIERED_SKIP` 并以 0 退出；实际板测失败、证据损坏或契约错误仍
返回非零。CI 不把缺少依赖或 QEMU TCG 调试运行记为 KVM 成绩。

限制如下：

- Zephyr 的 1 ms 控制是 `k_timer` ISR 仿真；相同源码、vCPU、内存、IVSHMEM
  与只读条件使主机条件一致，但不等于两端实测同频，也不代表真实工业硬件的
  中断延迟或长期抖动。
- 本基准不是长期实时性认证、最坏执行时间保证、功能安全/SIL 认证、IEC
  61131-3 一致性认证或 OpenPLC 认证测试。
- KVM 路径必须实际使用 `/dev/kvm`、`qemu-system-aarch64` 和
  `ivshmem-plain`；结果只对应本次资产、工具链、板卡状态与原始日志，须连同
  `SHA256SUMS` 摘要和运行时身份审查。

OpenPLC Runtime v4.4.1 上游采用 GPL-3.0 与商业双许可，本基准按 GPL-3.0
使用；STruCpp 为 GPL-3.0-only，其生成的运行时头文件与库带
STruCpp-runtime-exception，本仓库新增的 ST 程序源码为 GPL-3.0-only，随镜像
打包的 Debian 动态库保留各自许可。分发板端镜像或二进制时，应同时提供对应的
完整源码（含本仓库脚本、ST 程序和固定版本上游源码）并保留许可证与版权声明。
