# ArceOS 与 Linux 运行时内存基准

本目录是一条独立的合成业务基准，用来在完全相同的 AArch64 QEMU 配置下，比较
ArceOS 与 Linux 常驻同一份 Rust 合成工作负载时的宿主进程内存占用（`Pss`）。
判定指标是各端 3 个有效轮次的稳态 PSS 均值的中位数，要求
`100 × (Linux − ArceOS) / Linux ≥ 15%`（使用未舍入数值）。

这只衡量合成常驻业务实例的 QEMU 进程内存，包含 QEMU 自身开销，不代表内核
本身的内存开销，也不是通用内核对比。

## 1. 组成

公开性能入口是 `cargo xtask benchmark --os arceos --test runtime-memory`；底层
`benchmark.sh` 负责准备镜像与独立输出目录、调用 `run.py` 测量，并在正式通过后才为
`tools/ci/ci_perf_report.py` 输出机器标记。脚本仍保留给需要查看宿主机日志或直接调用
内部流程的诊断场景。

- `guest/src/main.rs`：两端同源的常驻 Rust 工作负载。固定 2 MiB 工作集，
  逐请求重新写入确定性字节模式、按 `index % 256 + 1` 位置权重读回求和、
  整体异或后再次按位置权重读回求和，返回两个位置加权校验和（相邻请求序号结果不同，
  旧常量响应或漏掉异或都会校验失败）；
  通过 `stdin` 接收 `REQ <seq>` / `QUIT`，通过 `stdout` 输出
  `RMEM READY`、`RMEM ACK <seq> <sum> <sum2>`、`RMEM BYE <count>`。
  输入到达 EOF 或读取出错时分别输出 `RMEM INPUT_EOF` / `RMEM INPUT_ERROR <detail>`
  并等待宿主清理；收到 `QUIT` 后会刷新 `RMEM BYE <count>` 再驻留等待，避免 Linux
  PID 1 提前退出，也不会在标准输入关闭后忙等。
- `guest/Cargo.toml`：ArceOS 构建包（工作区成员，包名
  `arceos-runtime-memory-bench`），使用 `ax-std` 提供标准库接口。
- `arceos-build.toml`：ArceOS 构建配置，固定
  `aarch64-unknown-none-softfloat`、1 个 CPU、`to_bin = true`。
- `run.py`：宿主 Python 标准库脚本，负责构建、打包 initramfs、串行交替启动
  QEMU、采样、校验、统计、判定与报告输出；默认在 `stderr` 实时显示过程输出。
- `tests/test_run.py` 与 `tests/fake_guest.py`：不依赖 QEMU 的宿主判定测试。

## 2. 依赖与约束

测量需要 Linux 宿主，且当前用户能读取自己启动的 QEMU 的 `/proc/<pid>/smaps_rollup`。
在仓库根目录确认工具链与镜像来源：

- `python3`（标准库即可）。
- 仓库固定的 Rust 工具链另需 `rustup target add aarch64-unknown-linux-musl`，
  `aarch64-linux-musl-gcc` 在 `PATH` 中；脚本在仓库根目录调用 `cargo` 和 `rustc`。
- `qemu-system-aarch64` 取 `PATH` 中的版本，需能解析出 `major.minor.patch`；
  8.2.2 与 11.1.1 作为参考版本（11.1.1 仅来自容器配置、未实测），其他可解析版本
  （如 8.2.1）同样接受。与参考版本不同时仅提示差异，并在过程输出、`config.json`、
  `summary.json` 与 `report.md` 中记录 `qemu_version_warning`；同一批只解析一次
  该路径，Linux 与 ArceOS 两端共用同一可执行文件和路径，比较不同批次时请核对
  `summary.json` 的 `qemu_version`。
- 默认使用 `cargo xtask image pull qemu-aarch64`，仅对该命令设置
  `TGOS_IMAGE_EXTRACT_DIR` 为 `${CARGO_TARGET_DIR:-target}/axbuild/images`，
  从其中的 `qemu-aarch64/linux/linux-qemu` 读取内核。统一入口和底层脚本都支持
  `--linux-kernel PATH`，显式指定后跳过拉取。
- `benchmark.sh` 在 `PATH` 中找到 `smem` 时将其路径传给 `run.py --smem`；
  找不到时会提示并继续，不影响正式判定。
- 两端 QEMU 参数一致：解析后的真实 `qemu-system-aarch64` 作为 argv[0]，`-accel tcg`，
  `-machine virt,mem-merge=off -cpu cortex-a72 -m 512M
  -smp 1 -display none -monitor none -serial stdio -nic none -no-reboot`，
  使用 TCG、无网络、关闭内存合并且不开启预分配。

## 3. 用法

从仓库根目录使用统一入口执行：

```bash
cargo xtask benchmark --os arceos --test runtime-memory
```

该基准本身已经在同一次测量中比较 Linux 与 ArceOS，因此不需要再指定 `--os linux`。
默认正式测量两端各 3 轮。每轮预热 30 秒、稳态测量 120 秒，每秒采样并发送 1 个请求。
可用 `--linux-kernel target/axbuild/images/qemu-aarch64/linux/linux-qemu` 指定已准备内核。
统一入口对 `runtime-memory` 仅允许 `--linux-kernel` 这一项覆盖，其他配置保持清单默认值。
短跑只验证链路，不产生正式指标。

### 3.1 复验 Benchmarks

不带参数调用底层 `benchmark.sh` 即复现 Benchmarks 中 ArceOS 分组的
`arceos-performance-runtime-memory-aarch64`。需要保留一份独立日志或手工生成报告时使用：
每次在 `${CARGO_TARGET_DIR:-target}/benchmarks/runtime-memory.XXXXXXXX/results` 新建输出目录，
实际路径见 `stderr`。正式复验连同报告生成可在 Bash 中执行：

```bash
set -eo pipefail
logdir=$(mktemp -d)
bash tests/benchmarks/arceos/runtime-memory/benchmark.sh 2>&1 | tee "$logdir/run.log"
python3 tools/ci/ci_perf_report.py \
  --check-id arceos-performance-runtime-memory-aarch64 --check-name 'ArceOS runtime memory' \
  --log "$logdir/run.log" --output "$logdir/report.md" --json-output "$logdir/metrics.json"
```

只有正式通过才会输出一行 `ARCEOS_RUNTIME_MEMORY_RESULT`。两端的
`runtime-memory/pss/linux` 和 `runtime-memory/pss/arceos` 取自 `summary.json`
的 `sides.<端>.median_round_mean_kb`，除以 1024 转为 MiB，越低越好；
`runtime-memory/reduction` 直接取 `gate.improvement_percent`，单位为 %，越高越好。
失败时保留非零退出码，不生成机器标记。

本地短跑直接调用底层脚本；若已准备内核，可在任一模式后追加 `--linux-kernel PATH`：

```bash
bash tests/benchmarks/arceos/runtime-memory/benchmark.sh --smoke
bash tests/benchmarks/arceos/runtime-memory/benchmark.sh --smoke \
  --linux-kernel target/axbuild/images/qemu-aarch64/linux/linux-qemu
```

### 3.2 直接运行测量脚本

需要自选输出路径或调整请求频率时直接调用 `run.py`。先准备内核，以下示例使用默认路径。
此入口的 `stdout` 只输出中文报告，不产生 Benchmarks 标记。

```bash
python3 tests/benchmarks/arceos/runtime-memory/run.py \
  --linux-kernel target/axbuild/images/qemu-aarch64/linux/linux-qemu \
  --output "$(mktemp -d)/results"
```

可选参数：

- `--smem <path>`：提供外部 `smem` 可执行文件，在每轮稳定阶段中点异步按真实
  PID 做一次独立 PSS 抽查（不阻塞每秒采样）。可用性用 `--help` 检查；调用参数为
  `-H -c 'pid pss rss uss swap' -P qemu-system-aarch64`，只接受第一列严格等于
  目标 QEMU PID 的有效行，缺失记为非 ok；不保存无关进程行。记录端、轮次、同期
  rollup 的 PSS 及差值；不可用时在 `summary.json` 与 `report.md` 中显式标记，
  不影响基准判定。
- `--high-load`：请求间隔从 1 秒改为 0.25 秒。
- `--smoke`：短跑自检（两端各 1 轮、预热 2 秒、稳定 5 秒），只验证构建、
  协议、采样和统计链路，不产生正式通过或失败结论。
- `--quiet`：关闭默认的过程输出；失败错误、参数/构建错误仍会提示。

`--output` 必须指向新目录；已存在的目录会被拒绝，避免覆盖旧结果。
退出码：`0` 正式通过或短跑自检通过；`1` 判定未通过或任意轮次无效；
`2` 参数、工具链或构建错误。

## 4. 实时过程输出

默认情况下，`run.py` 在 `stderr` 实时显示进度，`stdout` 只输出最终中文报告。
使用 `--quiet` 不会改变采样、判定或输出文件的内容。

- 宿主消息以 `[宿主]` 开头：包括构建开始/完成提示及日志路径、输出目录与 QEMU
  版本、当前轮次与系统（如 `第 1/3 轮 · Linux · 开始`）、QEMU 启动命令行与真实
  PID、`空闲`/`预热`/`稳态`阶段标记、启动等待 READY 与就绪耗时、每秒复用的
  采样进度和 `PSS`（不额外读取 `/proc`）、每轮通过统计或失败错误，以及最终报告路径。
- QEMU 版本差异、从发送到处理耗时超过 5 秒的应答和轮次重测会显示 `[宿主][警告]`。
  延迟或超时日志列出请求序号、阶段内的发送、串口读取、主循环处理时间及宿主机
  1 分钟平均负载。未收到应答时显示 `received=n/a`。负载仅供诊断。
- 真实 QEMU 串口以 `[串口 <系统> 第<N>轮]` 开头逐行转发，包含 Linux 与 ArceOS
  的启动日志和 `RMEM READY`/`ACK`/`BYE` 协议行，与宿主消息前缀不同。
- 过程输出由独立的有界异步写入线程发送，串口读取与采样线程只做非阻塞入队，
  终端较慢时丢弃溢出的过程行而不会卡住串口或采样；有限超时清理，写入失败或
  断管会被静默忽略，不改变原始串口日志与基准结果。
- `--quiet` 只关闭普通过程输出，警告、轮次失败、构建/参数错误等仍会显示在 `stderr`。

脚本内部执行的 ArceOS 构建命令为：

```bash
cargo xtask arceos build --preset qemu-aarch64 \
  -p arceos-runtime-memory-bench \
  --config tests/benchmarks/arceos/runtime-memory/arceos-build.toml
```

ArceOS 构建通过 `tools/targets/std/pie/aarch64-unknown-linux-musl.json` 编译，
实际产物由构建输出（stdout/stderr）明确报告为
`target/aarch64-unknown-linux-musl/release/<包名>.bin` 与同目录 ELF；
配置中的 `target = "aarch64-unknown-none-softfloat"` 仅作为 ArceOS 平台目标
（`AX_TARGET`）。脚本只采用本次构建明确报告的 bin/elf：bin 存在且非空则使用，
否则由明确报告的 ELF 经工具链 `llvm-objcopy` 转为 `.bin`；不猜测历史路径，
来源不明一律拒绝。
Linux 侧使用同源 `main.rs` 以
`rustc --target aarch64-unknown-linux-musl` 静态编译为 `/init`，
再由 Python 生成包含 `/dev/console` 设备节点的 `newc` cpio.gz initramfs
（无需 root）。

## 5. 运行与判定规则

`run.py` 逐轮记录原始样本，`evaluate_gate()` 只用有效轮次的稳态 PSS 进行正式判定。

1. 宿主串行交替启动实例，每轮顺序在 Linux 与 ArceOS 之间轮换。
2. 等待串口中的 `RMEM READY`：启动阶段每秒采样并单独记录（`phase=boot`，
   同时记录启动耗时），随后进入无请求空闲阶段（`phase=idle`，正式 3 秒、短跑
   1 秒，不发送请求也不计入任务）、30 秒预热和 120 秒稳定阶段；各阶段均记录
   每秒采样，但判定只使用稳定阶段。
3. 稳定阶段每秒读取 `/proc/<qemu-pid>/smaps_rollup` 的
   `Pss/Rss/USS/Swap`（`USS = Private_Clean + Private_Dirty`），同时按固定
   节奏向串口发送请求并校验序号、校验和与任务数量。
4. 正式测量以串口读取到完整应答的时间判断 15 秒期限，短跑仍为 5 秒。
   主循环在判定超时前先处理已入队的应答。超过期限仍无应答、坏样本、校验和错误、
   客户机异常退出、任务或 `BYE` 计数不符都直接判定失败。
5. 两端各取 3 个有效轮次。每轮默认必须完成 150 个任务、采集 120 个稳态样本。
   每轮计算稳态 PSS 均值、P95（最近秩）、峰值和整数总和。取各端整数总和的中位数，
   用精确整数判定 `20 × ArceOS ≤ 17 × Linux`，浮点比例只用于展示。

只在本轮数据完整且所有其他校验通过时，宿主才允许因下列时序异常重测该端该轮。
这些条件共用一次机会，重测从新启动的 QEMU 开始。再次出现异常时停止测量。

- 相邻样本间隔超过 3 个采样周期。
- 串口读到完整应答后，主循环超过 5 秒才处理它。
- 某个请求等待应答超过 5 秒，且与它实际发送时间相隔至少 3 个采样周期的后续请求，
  两者的应答在 1 个采样周期内集中到达。单个应答延迟不足以判定积压。

## 6. 产物

输出目录包含：

- `config.json`：完整配置、QEMU 命令行、工具版本、版本提示、镜像哈希。
- `commands.txt`：构建与 QEMU 启动命令。
- `image-hashes.txt`：内核、init、initramfs、ArceOS 镜像和 guest 源码的 SHA256。
- `raw_samples.csv`、`raw_tasks.csv`：最终尝试的逐样本和逐任务记录，均带真实 QEMU PID。
  任务记录按阶段起点给出发送时间 `sent_t_rel_s`、串口读取时间 `received_t_rel_s`、
  主循环处理时间 `ack_t_rel_s` 及宿主机负载 `host_load_1m`。`latency_ms` 仍为发送到处理的耗时。
- `smem_checks.jsonl`：smem 抽查记录（不可用时显式标记）。
- `serial/<端>-round<N>.log`、`serial/<端>-round<N>-retry<N>.log` 分别保存首次测量和重测的串口日志。
- `build-arceos.log`、`build-linux-init.log`：构建日志。
- `summary.json`：机器可读汇总，包含 `qemu_version_warning`、各轮最终结果的
  `retry_count` / `retry_reason`，以及因采样间隔超限或应答积压而重测的 `sampling_retries` 记录。
- `report.md`、`trend.svg`：中文报告和趋势图。

## 7. 宿主判定测试

仓库根目录下可独立验证宿主判定逻辑与 CI 报告格式，不需要启动真实 QEMU。

```bash
python3 -m unittest discover -s tests/benchmarks/arceos/runtime-memory/tests -p test_run.py -v
python3 -m unittest discover -s tools/ci -p test_ci_perf_report.py -v
```

测试覆盖 15% 精确整数边界与 ±1 KiB、中位数与轮次不足、短跑不产生正式结论、
QEMU 版本接受与同批唯一路径、参考版本差异提示与记录、QEMU argv 装配、smem 混淆行
与缺失 PID、空闲阶段无任务、真实 PID 列、旧常量/漏异或校验拒绝、坏样本、交换、
校验和错误、进程提前退出、启动/应答超时、任务数量不一致、应答积压或采样间隔超限重测及
首次失败保留/不重复计入有效轮次、initramfs 设备节点打包、输出目录不可覆盖，以及
实时过程输出的宿主/串口前缀区分、阶段与 PSS 行、`--quiet` 仅隐藏普通过程但保留
警告和错误、有界队列丢弃不阻塞和断管容错等行为。

## 8. 限制

比较结果时应结合 `summary.json` 的环境、测量模式和稳定阶段统计。

- QEMU 的 TCG 计时与宿主负载会带来波动，正式测量需要两端各 3 个有效轮次且禁止坏样本。
- 结果保留 QEMU 进程开销，只反映该合成业务实例的常驻内存行为。
- 短跑数据不得用于对外结论。
