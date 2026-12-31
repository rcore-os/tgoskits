# Orange Pi 5 Plus Linux 与 Zephyr ivshmem 往返延迟基准

本用例测量 AxVisor 下 Linux 客户机与 Zephyr 客户机经 `ivshmem-pci` 往返一条 48 字节消息的延迟。[Linux 发起端](./linux/main.c) 在 [Zephyr 回显端](./zephyr/src/main.c) 就绪后逐个发送探针帧，逐字段校验回显并记录每次往返耗时。两侧打开连接后都会关闭门铃通知，此后只通过共享内存环轮询推进，一次往返里没有任何 MMIO 陷入。

两端共用本目录的 [latency.h](./latency.h)，其中定义了预热和测量次数、探针帧的构造与校验规则。[公共帧格式](../../../../../apps/common/ivshmem/include/tgos_ivshmem_app.h) 和驱动仍由 `apps/` 提供。

与 [往返带宽基准](../ivshmem-benchmark/README.md) 相同，本用例的两台客户机都从板端根文件系统启动：Linux 从 `/dev/mmcblk0p2` 的 ext4 根分区启动，测试在板端 shell 里用 `sudo -n` 运行普通用户态程序；Zephyr 从板端 SD 分区加载 `zephyr.bin` 与 `zephyr.dtb`。本用例不使用 initramfs，也不从宿主内存加载任何客户机镜像。

## 1. 镜像与部署

### 1.1 客户机运行物来源

Linux `Image` 与配套的 `ivshmem.ko` 沿用板端 SD 分区 `/guest/ivshmem/benchmark/linux/` 上的既有文件（与往返带宽用例同一批），本用例不重新构建内核，也不重新构建模块。

本用例新增的三个运行物属于 tgosimages 的 `ivshmem` 客户机包内的 `latency/` 子目录（本地产出在 `IMAGES/orangepi/ivshmem/latency/`），随该包一起安装到板端 `/guest/ivshmem/latency/`：

```text
IMAGES/orangepi/ivshmem/latency/
├── linux/
│   └── ivshmem-linux-latency   # 延迟发起端：静态链接的非 PIE AArch64 可执行文件
└── zephyr/
    ├── zephyr.bin              # 本用例 zephyr/ 目录构建的回显固件
    └── zephyr.dtb
```

从源码构建归档时，tgosimages 的 `scripts/apps/ivshmem-board-artifacts.sh`（平台入口为 `./build.sh platform orangepi-5-plus ivshmem`）需要使用本目录的 `linux/main.c` 和 `zephyr/`，并将 `latency.h` 纳入源文件校验。默认全量模式同时生成 `benchmark/`、`ballpick/` 和 `latency/` 三部分，整包根目录的 `manifest.toml` 与 `SHA256SUMS` 覆盖全部十四个客户机文件。

在 TGOSKits 仓库根目录使用 AArch64 musl 工具链编译 Linux 延迟程序。生成的可执行文件与静态库位于同一目录。

```sh
release_dir="${CARGO_TARGET_DIR:-target}/aarch64-unknown-linux-musl/release"
CC_aarch64_unknown_linux_musl=aarch64-linux-musl-gcc \
AR_aarch64_unknown_linux_musl=aarch64-linux-musl-ar \
cargo build --locked --release --package linux-ivshmem-subscriber --lib \
  --target aarch64-unknown-linux-musl
aarch64-linux-musl-gcc -std=c11 -O2 -Wall -Wextra -Wpedantic -fno-common \
  -D_POSIX_C_SOURCE=200809L -Iapps/common/ivshmem/include \
  tests/benchmarks/axvisor/board-orangepi-5-plus/ivshmem-latency/linux/main.c \
  "$release_dir/liblinux_ivshmem.a" -static -no-pie -Wl,--gc-sections \
  -o "$release_dir/ivshmem-linux-latency"
```

构建 [Zephyr 回显端](./zephyr/) 时选择 `orangepi_5_plus_rk3588` 板型，通过 `ZEPHYR_EXTRA_MODULES` 加载 [IVSHMEM 模块](../../../../../apps/zephyr/ivshmem/)。两个基准复用同一份 [Kconfig](../../../../../apps/zephyr/ivshmem/samples/common/Kconfig) 和 [客户机设备树](../../../../../apps/zephyr/ivshmem/samples/common/boards/orangepi_5_plus_rk3588_axvisor.dtsi)。构建脚本会把 DTB 归一到运行时形态。两侧镜像的 `TGOS_IVSHMEM_LATENCY_ITERATIONS`（默认 1000）与 `TGOS_IVSHMEM_LATENCY_WARMUP`（默认 200）必须一致，板级 TOML 的成功正则也按默认值检查。

### 1.2 安装资产

三个运行物从 `IMAGES/orangepi/ivshmem/latency/` 安装到已挂载 SD 根分区的 `/guest/ivshmem/latency/` 下；整包的 `manifest.toml` 与 `SHA256SUMS` 留在 `/guest/ivshmem/` 根目录便于核对来源，但板端程序不读取它们。下表列出必须存在的文件：

| 板端路径 | 权限 | 来源 |
| --- | --- | --- |
| `/guest/ivshmem/latency/linux/ivshmem-linux-latency` | `0755` | ivshmem 包内 `latency/linux/ivshmem-linux-latency` |
| `/guest/ivshmem/latency/zephyr/zephyr.bin` | `0644` | ivshmem 包内 `latency/zephyr/zephyr.bin` |
| `/guest/ivshmem/latency/zephyr/zephyr.dtb` | `0644` | ivshmem 包内 `latency/zephyr/zephyr.dtb` |
| `/guest/ivshmem/benchmark/linux/Image` | `0644` | 往返带宽用例已安装的 Linux 内核 |
| `/guest/ivshmem/benchmark/linux/ivshmem.ko` | `0644` | 往返带宽用例已安装的 `ivshmem.ko` |

`/guest/ivshmem/benchmark/linux/Image` 与 `ivshmem.ko` 必须已经存在（已安装整个 ivshmem 客户机包即满足，含 [往返带宽用例](../ivshmem-benchmark/README.md) 的输入），延迟基准自身不再重复提供它们。下面这段命令以 root 运行，先用整包 `SHA256SUMS` 校验归档内容，再把 `latency/` 子树按上表安装，安装后的文件和目录由 root 拥有：

```sh
sudo sh -eu <<'SH'
package=/path/to/IMAGES/orangepi/ivshmem
board_root=/path/to/mounted-sd-root
(cd "$package" && sha256sum -c SHA256SUMS)
if [ ! -r "$board_root/guest/ivshmem/benchmark/linux/Image" ] ||
   [ ! -r "$board_root/guest/ivshmem/benchmark/linux/ivshmem.ko" ]; then
    echo "install the ivshmem package benchmark payload first" >&2
    exit 1
fi
target="$board_root/guest/ivshmem/latency"
install -d -m 0755 -o root -g root "$target" "$target/linux" "$target/zephyr"
install -m 0755 -o root -g root \
    "$package/latency/linux/ivshmem-linux-latency" "$target/linux/ivshmem-linux-latency"
install -m 0644 -o root -g root \
    "$package/latency/zephyr/zephyr.bin" "$package/latency/zephyr/zephyr.dtb" "$target/zephyr/"
SH
```

整包安装时直接把 `IMAGES/orangepi/ivshmem/` 覆盖到 `/guest/ivshmem/` 即可同时更新 `benchmark/`、`ballpick/`、`latency/` 以及根目录的 `manifest.toml`、`SHA256SUMS`。

安装完成后卸载 SD 分区，再把卡放回板卡。

两个客户机配置只引用板端绝对路径：[Linux 客户机配置](./guest-linux.toml) 的 `kernel_path` 是 `/guest/ivshmem/benchmark/linux/Image`，没有 `ramdisk_path`；[Zephyr 客户机配置](./guest-zephyr.toml) 的 `kernel_path` 与 `dtb_path` 分别是 `/guest/ivshmem/latency/zephyr/zephyr.bin` 与 `zephyr.dtb`。这些路径在构建机上不存在，因此 `axbuild` 原样保留它们，不会把任何引导资产复制进宿主 initramfs。

## 2. 板端准备

板卡需要已有可启动的 Linux 根文件系统、普通用户自动登录和受限 sudo 授权。这些前置条件由板端系统维护，不由本用例的归档提供。

[Linux 客户机配置](./guest-linux.toml) 从 `/dev/mmcblk0p2` 的 ext4 根分区启动，不设置 `dtb_path`，由 AxVisor 生成客户机 DTB，也不使用 initramfs。[Zephyr 客户机配置](./guest-zephyr.toml) 使用上述板端 `zephyr.dtb`。CPU、内存和禁用节点以对应 TOML 为准。

Linux 启动后应自动登录 `orangepi` 并出现 `orangepi@orangepi5plus:~` 提示符。测试通过 `sudo -n` 加载模块并运行延迟程序，因此 sudo 不得要求密码。当前板测只需要下面这一行里的两条精确授权，路径必须与部署目录一致：

```text
orangepi ALL=(root) NOPASSWD: /usr/sbin/insmod /guest/ivshmem/benchmark/linux/ivshmem.ko, /guest/ivshmem/latency/linux/ivshmem-linux-latency ""
```

`ivshmem.ko`、`ivshmem-linux-latency` 以及它们的所有上级路径必须由 root 拥有，`ivshmem-linux-latency` 必须可执行。[板级 TOML](./board-orangepi-5-plus.toml) 的准备步骤会核对 `uname -r` 为固定字符串 `6.1.99`，成功正则也检查同一 release；换内核时二者与所选 `ivshmem/manifest.toml` 的 `linux_release` 同步修改。sudo 要求密码、程序不可执行、模块缺失或字符设备未出现都会使准备阶段失败。

准备步骤还会依次对 `/guest/ivshmem/latency/linux/ivshmem-linux-latency`、`/guest/ivshmem/latency/zephyr/zephyr.bin` 和 `/guest/ivshmem/latency/zephyr/zephyr.dtb` 输出 `sha256sum`；板端缺少 `sha256sum`、文件不可读或命令失败时，则对应输出 `IVSHMEM_LATENCY_SHA256_MISSING`。用这三条板端结果与本次提交对应的本地产物逐一比对即可确认部署一致性。普通 `ivshmem-benchmark` 用例不会自动部署这三项延迟运行物，仍须先按 §1.2 安装。

## 3. 运行验收

板端准备完成后，从 TGOSKits 仓库根目录运行板测：

```sh
cargo xtask axvisor test board \
  --board orangepi-5-plus --test-case ivshmem-latency \
  --board-type OrangePi-5-Plus
```

性能清单把本用例与往返带宽用例归入 `test-axvisor-self-hosted-board-orangepi-5-plus-ivshmem`。以下统一命令先测往返带宽，再测延迟。两个用例各自申请独立的板卡会话，可能分配到不同的 Orange Pi 5 Plus。

```sh
cargo xtask benchmark --os axvisor --test ivshmem
```

板级 TOML 控制整体超时与失败正则，并按 11 个步骤推进：

1. 连接 Linux 客户机控制台（`vm console 1`）；
2. 在 `orangepi@orangepi5plus:~` 下运行 `prepare_check`：核对 `uname -r`、`ivshmem.ko` 与延迟程序，必要时用 `sudo -n /usr/sbin/insmod` 加载模块，并等待 `/dev/tgos-ivshmem-*` 字符设备出现；
3. 脱离 VM 1 控制台；
4. `vm start 2` 启动 Zephyr；
5. 重新连接 VM 1 控制台；
6. 在客户机控制台里运行延迟程序，成功判据是模式行；
7. 被动等待统计行；
8. 被动等待 Linux 的 `PASS` 行；
9. 以包装脚本的退出标记行作前缀脱离 VM 1 控制台；
10. 连接 VM 2 控制台；
11. 以 Zephyr 的结束行作前缀脱离 VM 2 控制台。

板级 shell 检查器会消耗掉 success 正则匹配过的文本，之后的 `shell_prefix` 只能从匹配位置之后去找。「脱离」类步骤因此都用**新输出**作前缀：第 3 步等 `prepare_check` 返回后重新出现的 shell 提示符，第 9 步等包装脚本在程序退出后打印的 `IVSHMEM_LATENCY_INIT BENCHMARK_EXIT=0 stable=idle`，第 11 步等 Zephyr 自己打印的结束行。第 5 步的 attach 不带 success 正则，第 6 步才把 `Attached VM[1] console` 当前缀去等它——这与往返带宽用例的写法相同。

Zephyr 比 Linux 延迟程序先启动，所以两侧的顺序与以前相反：Zephyr 打开自己的对端后进入握手重试，直到 Linux 程序打开对端并把会话推进到就绪，再收到延迟 hello 才打印 `IVSHMEM Zephyr latency ready`。Linux 程序只等这条 hello，最多等 60 秒，超时以 `reason=hello error=-110` 失败。hello 到达后 Linux 打印模式行，预热 200 次后测量 1000 次往返，输出统计行与最终结果行，打印哨兵 `IVSHMEM_LATENCY_DONE`，然后正常退出；包装脚本据此打印退出标记。Zephyr 收到延迟完成帧后回 ACK，等待 Linux 关闭会话并成功关闭自身连接，最后打印结束行。

下面是板端 rootfs 启动形态真机板测（2026-12-24 合并板测第 1 轮）里的实际行，顺序与该次板测日志一致：

```text
IVSHMEM_LATENCY_PREPARE_READY release=6.1.99 device=/dev/tgos-ivshmem-0000:00:00.0
*** Booting Zephyr OS build 30bef2a12619 ***
IVSHMEM Zephyr latency ready
AXVISOR_IVSHMEM_LATENCY_MODE=roundtrip frame_bytes=48 warmup=200 iterations=1000 notify=poll
[test_output] latency roundtrip frame_bytes=48 iterations=1000 warmup=200 min_us=3.500 avg_us=3.702 p50_us=3.500 p95_us=3.792 p99_us=3.792 max_us=61.250 notify=poll
AXVISOR_IVSHMEM_BENCH_RESULT=PASS mode=latency iterations=1000 frame_bytes=48 roundtrips=1000 verified=1000
IVSHMEM_LATENCY_DONE
IVSHMEM_LATENCY_INIT BENCHMARK_EXIT=0 stable=idle
IVSHMEM Zephyr latency echo pass frame_bytes=48 echoes=1200 mode=latency
```

统计行与结果行的数值随板卡负载与调度变化，判定只看格式与字段；本轮 11 步全部匹配，`ok: board-orangepi-5-plus/ivshmem-latency/orangepi-5-plus`、`all axvisor board test groups passed`，本用例 board run 耗时 82.96 s。

`IVSHMEM Zephyr latency ready` 是 Zephyr 发布 hello 时的诊断行，出现在测量之前的 VM 2 控制台输出里；第 10 步才接入 VM 2 控制台，所以它只可能随控制台回放一起出现，不是任何步骤的判据。统计行的六个统计量都以微秒给出并固定三位小数：程序内部仍用纳秒计时，只在打印时把 `dt / 1000` 写成整数部分、`dt % 1000` 写成三位小数，不四舍五入（3208 ns 打印为 `3.208`），因此微秒数值保留了原来的纳秒分辨率。

验收需要按顺序看到准备标记、模式行、统计行、Linux 的 `PASS` 行、包装脚本的退出标记和 Zephyr 的结束行。`echoes` 等于预热与测量轮数之和（默认 1200）。`IVSHMEM_LATENCY_DONE` 是程序在 `PASS` 行之后打印的哨兵行，用于在客户机日志里标出测量结束；脱离 VM 1 的前缀用的是它后面的退出标记行，两者顺序固定。板级 TOML 还覆盖客户机启动失败、根设备等待、段错误、`CONFIG_MAX_XLAT_TABLES` 不足、准备阶段失败以及两端基准 `FAIL`。Zephyr 回显的逐字段正确性由 Linux 侧校验保证，Zephyr 结束行只确认回显计数与结束状态。

分项定位时，可以分别运行宿主测试、公共 C ABI 契约和 AxVisor 板测。宿主测试验证通知策略和错误返回，板测验证两个客户机在真实设备上的共享内存传输和回显时序。

1. **宿主测试**使用 `cargo xtask test`。确认[标准库测试白名单](../../../../../tools/ci/std_crates.csv)中的 `linux-ivshmem-subscriber` 和 `tgos-ivshmem-zephyr` 都有通过记录。改动提交后也可以用 `cargo xtask test --since <REF>`，并核对实际选中的软件包。

   Linux 侧的 `ffi.rs` 和 `ivshmem.rs` 覆盖通知开关与轮询。该软件包还验证公共 C ABI 和 Starry 对 `ivshmem_set_notify` 返回 `-EOPNOTSUPP` 的契约。

   [Zephyr 宿主测试](../../../../../apps/zephyr/ivshmem/rust/src/lib.rs)通过[测试桩](../../../../../apps/zephyr/ivshmem/rust/src/tests/backend.rs)记录后端调用，验证关闭通知后会跳过门铃、事件等待和清除，恢复通知后会重新访问这些接口。静默会话需要无限等待时，`wait_for_event` 返回 `-EINVAL`。最后一个会话关闭时，无论其通知开关如何，端点都会禁用中断并重置事件。

2. **公共 C ABI 契约的单独复现**：宿主 `cargo xtask test` 已包含该契约；如需脱离 cargo 单独定位，按 [`ivshmem_abi_contract.c`](../../../../../apps/linux/ivshmem/message-peer/tests/ivshmem_abi_contract.c) 文件头的编译参数，从仓库根目录使用完整测试源路径，并通过带引号的环境变量指定与当前 Linux 主机同架构的静态库文件；交叉编译出的异构目标静态库不能直接链接运行。产物运行后输出 `ivshmem C ABI contract pass` 表示所有导出符号（含 `ivshmem_set_notify`）和空句柄错误语义通过：

   ```sh
   IVSHMEM_STATIC_LIB=/path/to/liblinux_ivshmem.a
   cc -std=c11 -Wall -Wextra -Werror \
     -Iapps/common/ivshmem/include \
     apps/linux/ivshmem/message-peer/tests/ivshmem_abi_contract.c \
     "$IVSHMEM_STATIC_LIB" -o ivshmem-abi-contract
   ./ivshmem-abi-contract
   ```

3. **Zephyr 板测**：沿用本节已有的 AxVisor 板测入口，不另建独立启动命令。单独运行 Zephyr 延迟用例使用 `cargo xtask axvisor test board --board orangepi-5-plus --test-case ivshmem-latency --board-type OrangePi-5-Plus`；需要同时覆盖两个用例时使用合并的 `--test-case ivshmem-benchmark,ivshmem-latency` 命令。板级结束行 `IVSHMEM Zephyr latency echo pass` 确认 Zephyr 侧完成 hello、1200 次回显和关闭握手。

## 4. 指标口径

探针与回显各是一条 48 字节记录，同一时刻只允许一条在途，Linux 用 `timeout_ms = 0` 的忙等发送与接收，避免库内等待睡眠进入计时窗口。单次耗时 `dt` 取 `CLOCK_MONOTONIC_RAW` 在发送前的读数到逐字段校验通过后的读数之差，包含发送、Zephyr 回显、Linux 接收和校验。预热轮次不计入统计，只用于建立会话与缓存。

### 4.1 轮询模式与通知开关

上一版两侧都用门铃唤醒对端，一轮往返要写 4 次门铃：Linux 发探针、Zephyr 收帧返还信用、Zephyr 回显、Linux 收帧返还信用。门铃是 BAR0 `0x0c` 的 MMIO 写，每次都会让写方 vCPU 陷入 AxVisor 走完整个 MMIO 模拟与 MSI-X 投递链路，另外 Zephyr 每次收发开头还要读一次 BAR0 `0x14` 的 `EVENT_STATUS`（有待决位时再写一次 W1C）并等待中断信号量，所以一轮往返的实测延迟停在 151–343 µs。

协议状态（会话头、代际、`tx_tail`/`rx_head`、信用与载荷）全在 BAR2 共享内存里，BAR2 由 Stage-2 直映，读写不陷入；AxVisor 的 ivshmem 设备在门铃写时只更新两端的 BAR0 镜像寄存器与 MSI-X 待决位，不修改共享内存，宿主也不依赖门铃推进任何状态。因此两侧只要都不发门铃、都改成轮询共享内存，往返就只剩共享内存的读写。

本用例通过公共 ABI 新增的开关（[`ivshmem_set_notify`](../../../../../apps/common/ivshmem/include/ivshmem.h)）实现这一点：连接默认开启通知，保持所有既有应用的行为；调用 `ivshmem_set_notify(conn, 0)` 后，`send`/`recv`/`write_shared`/`read_shared` 的计时传输不再写对端门铃，延迟用例使用 MessageLanes 轮询 profile，因此这些传输路径也不再读写 BAR0 的事件状态与清除寄存器。`close` 不属于该传输保证：Zephyr 端点在打开时启用中断，最后一个会话关闭时即使已静默也会禁用中断并重置端点事件；这属于计时传输之外的端点收尾，`notify=poll` 不承诺 `close` 一定不访问 BAR0。两个延迟程序都在 `ivshmem_open_peer` 成功后立刻调用该函数关闭通知。

边界要说清三点。其一，**打开连接这一步仍然带通知**：`ivshmem_open_peer` 发布会话时会各写一次门铃，开关只能对已打开的连接生效，所以模式行与统计行里的 `notify=poll` 描述的是打开之后的所有传输。其二，**两侧必须同时静默**：一侧关掉通知而另一侧还在等中断，等待方永远不会被唤醒，只会一直等到超时；对端关闭会话、会话失效这些事件同样写在共享会话状态里，轮询就能观察为 `-EPIPE`，不需要门铃。其三，**hello 等待与计时轮询不同**：Linux 在打印模式行前调用 `wait_for_hello()`，每次 `ivshmem_recv` 都传入 `timeout_ms = 1000` 作为单次有界等待，并由外层 60 秒截止时间兜底；进入 `exchange_probe()` 后，`send_until()` 与 `recv_until()` 才固定使用 `timeout_ms = 0` 的忙等轮询，使发送、Zephyr 回显接收和逐字段校验全部落在 `CLOCK_MONOTONIC_RAW` 计时窗口内。

报告明细按原单位保留所有有效样本，包括重复行。`notify=doorbell` 或缺少通知模式的样本（`notify=unknown`）只进入明细。正式板测从 `notify=poll` 样本中选取一组结果，以微秒（`us`）发布到 `ivshmem-latency/roundtrip/*` 六条曲线。预热次数、测量次数和六项统计值均一致的重复行只发布一次，旧日志的 `3500 ns` 与 `3.500 us` 视为等值。缺少有效轮询样本或样本相互冲突时，检查失败，任务摘要保留诊断明细。

实测效果：改为轮询后，2026-12-23 板测的 `p50_us` 由旧版门铃模式的 178 µs 降到 3.500 µs、`p99_us` 由 249 µs 降到 3.792 µs，下降约 50 倍（旧版同批实测为 min/avg/p50/p95/p99/max ≈ 151/187/178/230/249/343 µs）。下面 §4.2 的表格都是轮询版的数据：板端 rootfs 启动形态的数据见 4.2 的第一张表，其余 11 步与 13 步两类记录来自改为板端 rootfs 启动之前的 initramfs 启动形态，程序侧的轮询与统计逻辑没有变化，数字只作量级参考。

### 4.2 统计口径

统计对 1000 个样本的排序副本取最近秩：`avg_us` 是总和的整数平均（内部按纳秒求和再整除），`p50_us`、`p95_us`、`p99_us` 取第 `ceil(p/100 × N)` 个样本，`min_us` 与 `max_us` 是排序后的首尾样本。计时、排序与分位数都在纳秒上完成，只有打印统计行时才换算成微秒并固定三位小数：整数部分是 `dt / 1000`、三位小数是 `dt % 1000`，不四舍五入，所以微秒数值保留了原来的纳秒分辨率（3208 ns 对应 `3.208`）。轮询模式下两侧都在自己的 vCPU 上连续查共享环，各自占满一个核：测量期间宿主调度、同一物理核上其它 vCPU 的抢占以及共享内存的缓存一致性流量都计入往返。

评估该用例的延迟**以 `p50_us` 和 `p99_us` 为主**，`avg_us` 只作参考，`max_us` 反映偶发抖动。原因是平均值对单次调度抖动极其敏感：旧顺序那批 10 次板测里有一轮 1000 个样本中只出现 1 个约 6.5 ms 的离群点，就把 `avg_us` 抬到 10.180 µs，而那一轮的 `p50_us`/`p95_us`/`p99_us` 仍与本批多数轮相同（3.500/3.792/3.792 µs），`max_us` 则如实记录了这个离群点。

轮询版各批数据里 `p50_us` 在所有有效轮都是 3.500 µs；`p99_us` 除本轮第 2 轮为 3.791 µs 外都是 3.792 µs，`p95_us` 会落在 3.500、3.791 或 3.792 µs，`min_us`/`avg_us`/`max_us` 随轮次波动。

**当前形态**（板端 rootfs 启动、11 步流程、统计行微秒输出，2026-12-24 合并板测的 2 个通过轮；每轮都在同一次板卡测试调用里先跑往返带宽、再跑本用例）：

| 指标 | 第 1 轮 | 第 2 轮 |
| --- | --- | --- |
| `min_us` | 3.500 | 3.500 |
| `avg_us` | 3.702 | 3.710 |
| `p50_us` | 3.500 | 3.500 |
| `p95_us` | 3.792 | 3.792 |
| `p99_us` | 3.792 | 3.792 |
| `max_us` | 61.250 | 60.959 |
| board run 耗时 | 82.96 s | 83.21 s |

以下三张表均是**改为板端 rootfs 启动之前**的轮询版板测记录（Linux 侧当时以 initramfs `/init` 启动，两侧程序、握手与统计口径与当前一致；表中「板级步数」列对应当时的步骤数，当前为 11 步）。**最近一批**（统计行改为微秒输出，2026-12-24 的 2 个通过轮，当时为 13 步全匹配）：

| 指标 | 第 1 轮 | 第 2 轮 |
| --- | --- | --- |
| `min_us` | 3.208 | 3.208 |
| `avg_us` | 3.956 | 3.641 |
| `p50_us` | 3.500 | 3.500 |
| `p95_us` | 3.500 | 3.500 |
| `p99_us` | 3.792 | 3.791 |
| `max_us` | 312.667 | 93.334 |
| 板级 13 步耗时 | 52.61 s | 55.66 s |

**再往前一批**（统计行仍是 `*_ns` 输出，2026-12-23 的 2 个通过轮），作对照：

| 指标 | 第 1 轮 | 第 2 轮 |
| --- | --- | --- |
| `min_us` | 3.208 | 3.209 |
| `avg_us` | 3.621 | 3.628 |
| `p50_us` | 3.500 | 3.500 |
| `p95_us` | 3.500 | 3.791 |
| `p99_us` | 3.792 | 3.792 |
| `max_us` | 60.958 | 60.667 |
| 板级 13 步耗时 | 53.06 s | 53.03 s |

更早的**11 步旧流程**（握手推进改动之前，镜像版本也不同，统计行同为 `*_ns`）8 个通过轮，供对照。那批共 10 次板测，8 次通过（1 次整板未起 U-Boot，属基础设施；1 次 Linux 在 `hello` 阶段 60 秒超时）：

| 指标 | 旧流程 8 个通过轮 |
| --- | --- |
| `min_us` | 2.625 – 3.209 µs |
| `avg_us` | 3.588 – 3.911 µs（7 轮）；含 6.5 ms 离群点的那轮为 10.180 µs |
| `p50_us` | 8 轮全部为 3.500 µs |
| `p95_us` | 3.500（2 轮）、3.791（1 轮）、3.792（5 轮） |
| `p99_us` | 8 轮全部为 3.792 µs |
| `max_us` | 55.417 – 262.792 µs（离群轮 6524.000 µs） |

三件产物的哈希可在 `IMAGES/orangepi/ivshmem/` 里用 `sha256sum -c SHA256SUMS` 与 tgosimages 的当前本地产物核对；整包 `manifest.toml` 里还列了源文件的哈希（含本 README），会随文档修订而变化，因此这里不引用清单自身的哈希。

这些都是某几次板测的观测值，随板卡负载与调度变化，只作量级参考；`max_us` 的波动幅度天然比 `p50_us`/`p99_us` 大一个数量级以上。板端 rootfs 启动形态的两个通过轮同上：`p50_us` 与 `p99_us` 保持 3.500 / 3.792 µs，`avg_us` 与 `max_us` 随轮次小幅波动；两轮各用约 83 秒完成本用例的板端执行，合并后一次调用里两个用例合计约 164 秒（另加构建与 FIT 打包，整条命令约 2 分 50 秒）。

## 5. 失败排查

任一阶段失败时，Linux 打印 `AXVISOR_IVSHMEM_BENCH_RESULT=FAIL mode=latency reason=<token> iteration=<n> error=<int>` 并以非零退出码退出，包装脚本随后打印 `IVSHMEM_LATENCY_INIT FAIL reason=benchmark-exit status=<n>`（程序不可执行时是 `reason=program-missing`，没有 `status`）。`reason` 指出失败阶段：`open`（打开 ivshmem 端点失败，通常是 `ivshmem.ko` 未加载或 `/dev/tgos-ivshmem-*` 未出现）、`notify-mode`（打开连接后关闭通知的调用没有成功，此时还没有开始任何测量）、`hello`（60 秒内没有收到 Zephyr 的延迟 hello 帧）、`warmup-send`/`warmup-recv`/`warmup-verify` 与 `measure-send`/`measure-recv`/`measure-verify`（探针发送、接收或逐字段校验失败）、`done-send`/`done-ack`（完成帧或 ACK 失败）、`close`（关闭会话失败）。`iteration` 是失败时的轮次序号，`error` 是负的 errno 值，例如 `-110` 为超时、`-71` 为回显字段不匹配。

准备阶段的失败由板端 shell 函数直接给出，不在客户机日志里：`IVSHMEM_LATENCY_PREPARE_FAIL reason=<token>`，`token` 取 `uname`、`release-mismatch`、`module-missing`、`program-missing`、`insmod`、`device-missing`；成功时打印 `IVSHMEM_LATENCY_PREPARE_READY release=6.1.99 device=/dev/tgos-ivshmem-<x>`。

Zephyr 侧失败打印同样的 `FAIL` 行并附带自身阶段：`open`、`notify-mode`、`send-hello`（等待 Linux 对端出现并发布 hello，上限 300 秒；重试之间短暂睡眠，避免空转占满一个核）、`recv`、`send-echo`、`send-ack`、`linux-close`（轮询等待 Linux 关闭会话，最多 30 秒；超时以 `-110` 报出）、`close`。

常见原因：准备阶段报 `device-missing` 通常是 `ivshmem.ko` 与内核版本不匹配或 `insmod` 未获授权；程序启动即以 `reason=open` 失败时先确认 `/dev/tgos-ivshmem-*` 存在且程序由 root 运行；`notify-mode` 失败说明所用镜像的 ivshmem 库还没有该开关，两侧镜像要一起更新；`warmup-verify`/`measure-verify` 失败说明两侧帧定义版本不一致；`echoes` 不等于 1200 时核对两侧是否用同一组迭代与预热默认值构建。轮询模式下若一侧仍在等中断（例如只更新了一侧镜像），这一侧会表现为超时而不是立即报错。

`hello` 失败在新顺序下的含义是「Zephyr 已经启动并打开了自己的对端，但 Linux 在 60 秒内没有收到合法的延迟 hello 帧」，`error` 直接给出原因：`-71`（`-EPROTO`）表示收到的记录不是合法 48 字节 hello，`-110` 表示超时。此时先看 VM 2 控制台回放里有没有 Zephyr 的 `FAIL` 行：`send-hello` 阶段的失败说明 Zephyr 侧没能完成打开或发布，`open`/`notify-mode` 失败则指向镜像或 ivshmem 库版本。第 10 步之后才接入 VM 2 控制台，所以测量期的 Zephyr 失败（`send-echo`、`send-ack`、`linux-close`）同样只能从这一次 attach 的回放里看到；板级步骤会因为 Linux 侧先报 `FAIL` 而中止，遇到这种日志要在同一块板上重跑复现，并对照 `reason` 判断卡在哪一侧。
