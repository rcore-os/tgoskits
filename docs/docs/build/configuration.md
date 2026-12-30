---
sidebar_position: 3
sidebar_label: "参数与配置"
---

# 参数与配置

axbuild 将一次构建或运行拆成四类相互独立的输入：命令行参数负责本次选择，Snapshot 负责复用上次选择，Build Config 声明编译能力，QEMU/U-Boot/Board Config 声明启动方式。`context/resolve.rs` 和各系统的 `build/` 模块将这些输入解析为确定的请求和 Cargo 配置。

| 配置 | 典型位置 | 负责内容 | 不负责内容 |
| --- | --- | --- | --- |
| Snapshot | `tmp/axbuild/.arceos.toml` 等 | 最近使用的 package、arch、target、config 和运行配置路径 | Cargo feature、QEMU 参数 |
| Build Config | `tmp/axbuild/config/<package>/build-<target>.toml` | feature、环境变量、日志、CPU 数，以及系统专属字段和显式产物转换 | firmware、CPU 型号 |
| 内置预设 | `tools/axbuild/src/<system>/config/presets/` | Rust 静态 target、能力和板卡策略 | QEMU 命令行 |
| QEMU Config | `platforms/axplat-dyn/boards/qemu-<arch>/<system>/qemu-<arch>.toml` 或测试目录 | QEMU 参数、UEFI、`to_bin`、成功/失败判定 | Cargo feature |
| U-Boot / Board Run Config | 板卡的 `boot/` 或系统目录、显式路径以及 ostool 约定位置 | 下载、部署和运行协议 | 构建能力选择 |

对应源码集中在 `tools/axbuild/src/context/`、`build/` 以及各系统的 `config.rs`、`build/`、`rootfs.rs` 中。

## 1. 请求解析

`AppContext::prepare_*_request()` 将 CLI、已有 Snapshot 和 Build Config 中可作为选择器的字段合并为 `ResolvedBuildRequest`、`ResolvedStarryRequest` 或 `ResolvedAxvisorRequest`。解析在真正调用 Cargo 前完成，随后用户命令以 `SnapshotPersistence::Store` 写回快照；测试流程使用 `Discard`，不会污染开发者的最近选择。

### 1.1 架构映射

`context/arch.rs` 只接受以下四组固定映射：

| `arch` | 裸机逻辑 target | 默认 managed rootfs | musl 工具链前缀 |
| --- | --- | --- | --- |
| `aarch64` | `aarch64-unknown-none-softfloat` | `rootfs-aarch64-alpine.img` | `aarch64-linux-musl` |
| `x86_64` | `x86_64-unknown-none` | `rootfs-x86_64-alpine.img` | `x86_64-linux-musl` |
| `riscv64` | `riscv64gc-unknown-none-elf` | `rootfs-riscv64-alpine.img` | `riscv64-linux-musl` |
| `loongarch64` | `loongarch64-unknown-none-softfloat` | `rootfs-loongarch64-alpine.img` | `loongarch64-linux-musl` |

### 1.2 默认选择

只传 `--arch` 时查表补齐 target，只传 `--target` 时反向补齐 arch；两者都传时必须严格匹配。不同系统未给出架构选择器时使用下表中的默认值。

| 系统 | 默认 arch | 默认 target |
| --- | --- | --- |
| ArceOS | `aarch64` | `aarch64-unknown-none-softfloat` |
| Starry | `riscv64` | `riscv64gc-unknown-none-elf` |
| Axvisor | `aarch64` | `aarch64-unknown-none-softfloat` |

逻辑 target 是用户和配置使用的裸机 target。采用 `ax-std` 的 Rust 构建会在内部映射到 `tools/targets/std/pie/<arch>-unknown-linux-musl.json`，例如 `aarch64-unknown-none-softfloat` 映射为 `aarch64-unknown-linux-musl` 的 PIE JSON target。`AX_TARGET` 仍保存原始裸机 target，供内核构建上下文读取。

## 2. 状态复用

### 2.1 状态文件

Snapshot 将最近成功解析的选择器写入系统独立文件；它保存请求状态，而不保存 Cargo feature 或 QEMU 参数本体。

| 系统 | 文件 | 系统专属字段 |
| --- | --- | --- |
| ArceOS | `tmp/axbuild/.arceos.toml` | `package` |
| Starry | `tmp/axbuild/.starry.toml` | 固定 package `starry`，不持久化 package |
| Axvisor | `tmp/axbuild/.axvisor.toml` | `vmconfigs` |

三者共同保存 `preset`、`arch`、`target`、`smp`、可选 `config`，并分别在 `[qemu]`、`[uboot]` 下保存运行配置路径。内置预设没有配置文件路径；文件中的 preset 控制键随文件读取，不应成为额外的快照覆盖层。

### 2.2 合并规则

Snapshot 不是无条件的“CLI 缺省值”。为避免把旧 target 的配置带入新 target，源码设置了交叉抑制和整体继承条件：

- 显式 `--arch` 时不继承旧 `target`；显式 `--target` 或 Build Config 已给出 target 时不继承旧 `arch`。
- 只有没有切换 preset、package、arch、target 或 config 等选择器时，才继承旧的来源、SMP 和 QEMU/U-Boot 路径。
- ArceOS 的 package 优先级为 CLI → Build Config → Snapshot；若三者均无值，命令报错。含 `app-c` 的配置强制选择 `ax-libc`，与其他 package 选择冲突时直接报错。
- Starry 的 `--smp`、Axvisor 的 `--smp` 均优先于 Snapshot；Axvisor 显式 `--vmconfigs` 优先于 Snapshot 和 Build Config。
- `defconfig` 原子导出展开配置，成功后才更新文件选择，并清除旧 SMP、VM 和 QEMU/U-Boot 路径；导出失败不更新快照。

例如：

```toml
# tmp/axbuild/.arceos.toml
package = "arceos-httpserver"
arch = "aarch64"
target = "aarch64-unknown-none-softfloat"
config = "tmp/axbuild/config/arceos-httpserver/build-aarch64-unknown-none-softfloat.toml"

[qemu]
qemu_config = "platforms/axplat-dyn/boards/qemu-aarch64/arceos/qemu-aarch64.toml"
```

该快照只展示可复用的选择器。下一次请求是否继承它仍由 CLI 是否显式切换 package、arch、target 或 config 决定。

`AXBUILD_NO_SNAPSHOT=1` 只禁止本次写回，不禁止读取已有 Snapshot。需要完全排除历史状态时，应显式给出关键选择器或删除对应 `.toml` 文件。

## 3. 构建配置

共享的 `ax_config::CommonConfig` 保存目标、能力、日志、CPU 容量、环境、runtime 选项及追加 rustc 参数。根级 `rustflags` 保留 axbuild 的默认参数来源，不同于直接设置 `RUSTFLAGS` 环境变量：

```toml
features = ["fs", "net", "ax-driver/nvme"]
log = "Warn"
max_cpu_num = 4
rustflags = ["-Cforce-frame-pointers=yes"]

[env]
BACKTRACE = "y"
DWARF = "y"
```

| 字段 | 默认值 | 源码行为 |
| --- | --- | --- |
| `features` | `[]` | 显式 Cargo 能力列表；排序、去重并按 `ax-std` 的公开 feature 边界转发 |
| `log` | `Warn` | 转成 `AX_LOG=<小写级别>` |
| `max_cpu_num` | 无 | 写入 `SMP`；大于 1 时显式增加 `smp` 能力；0 非法 |
| `rustflags` | `[]` | 每项为一个完整 rustc 参数；在 std/no_std Cargo 配置生成后，追加到当前有效来源，不做 shell 展开 |
| `[runtime]` | 各项均未指定 | `task_stack_size` 控制任务栈字节数，`scheduler_tick_ms` 控制调度 tick 毫秒数，`nohz_full` 选择允许按需停 tick 的逻辑 CPU，`exclusive_cpu_pool` 和 `housekeeping_cpus` 定义宿主资源分区 |
| `[env]` | 空表 | 原样加入 Cargo 环境；保留的日志和 runtime 参数必须使用 typed 字段 |

根级 `rustflags` 复用 `append_cargo_rustflags()`：没有显式环境覆盖时保留 target 配置中的栈保护、调试和链接参数。显式 `CARGO_ENCODED_RUSTFLAGS` 或 `RUSTFLAGS` 仍按 Cargo 的原优先级覆盖配置来源，追加项进入该有效来源，不会自动恢复被遮蔽的默认值。需要在默认参数之上扩展时使用根级数组；完整契约见 [axbuild 构建参数追加](https://github.com/rcore-os/tgoskits/blob/dev/docs/design/axbuild-rustflags.md)。

`runtime.nohz_full` 接收从 0 开始的逻辑 CPU 列表，支持逗号和闭区间。例中的 CPU 4 至 7 允许按需停止周期 tick，其他 CPU 沿用常规调度。AxVisor 宿主和 ArceOS 客户机分别读取自己的构建配置，单 vCPU 客户机使用 `nohz_full = "0"`。

```toml
[runtime]
scheduler_tick_ms = 10
nohz_full = "4-7"
```

AArch64 多核环境可以显式启用 `ax-runtime/boot-cpu-partition`（Starry 通过 `starry/boot-cpu-partition` 转发）。在内核命令行的 `--` 前添加 `ax.exclusive_cpu=2`，可仅为此次启动保留逻辑处理器 2。该参数可以重复，`boot_exclusive_pool` 将各编号加入构建时的独占池，不能解除已有保留。编号无效、超出启动拓扑、占用启动处理器或与指定的管理处理器冲突都会导致初始化失败。默认构建不解析此参数。

`runtime.exclusive_cpu_pool` 使用同样的逻辑 CPU 列表语法，保留给持有 `ExclusiveCpuLease` 的任务。AArch64 SMP 宿主支持该配置。省略 `runtime.housekeeping_cpus` 时，所有共享 CPU 可处理宿主管理工作。显式指定时必须选择非空共享子集，并包含启动 CPU。启用独占池不会改变按需停 tick 的配置。

```toml
[runtime]
exclusive_cpu_pool = "4-7"
housekeeping_cpus = "0-3"
nohz_full = "4-7"
```

独占域复用相同的调度策略并独立计算预算。宿主内核可通过 `TaskSystemConfig::with_exclusive_rt_bandwidth()` 为独占域指定 RT 周期和预算。默认继承共享域参数。

当前支持使用稳定调度时钟的 AArch64，SMP 还需支持调度 IPI。配置支持逻辑编号 0 至 127，构建和启动时分别检查 CPU 容量和实际拓扑。清空列表即可恢复原来的周期策略。

`RunQueue::can_stop_active_tick()` 只允许当前运行的内核 FIFO 任务停 tick。切到 RR 等其他策略、队列中有 Deadline 或 Stop 任务、启用有限 RT 带宽，或当前任务拥有用户地址空间、注册了基于 tick 的 CPU 时间采样或延后工作时，保留周期 tick。只提供生命周期回调的任务扩展可停 tick，包括 AxVisor 的 vCPU 扩展。多 CPU 系统也为等待的 Fair 任务保留周期负载均衡。远核入队使目标 CPU 重新需要 tick 时，`CpuRemote::publish_tick_dependency()` 通知目标 CPU，`LocalClockEvent::reconcile_active_tick()` 在关中断的调度或 IRQ 返回点处理停启。睡眠和一次性期限继续合用同一个物理定时器。启动日志打印配置的 CPU 掩码，`ax_runtime::diagnostics::active_scheduler_tick_stopped()` 可以查询当前 CPU 的实际状态。

只有显式 `defconfig` 导出使用 `default_build_info_path_in_workspace()` 生成的默认输出路径：

```text
tmp/axbuild/config/<package>/build-<logical-target>.toml
```

其中 package 分别是 ArceOS app 名、`starry` 和 `axvisor`。构建不会隐式创建、复制或回读此文件。`--config <PATH>` 选择用户文件，显式缺失报错；`--preset <NAME>` 直接展开内置 Rust 配方，也可与稀疏用户文件组合。

### 3.1 系统配置形态

三个系统组合共享 `CommonConfig` 与各自字段，根未知键和跨系统专属字段均报错。下表对应各自的配置入口，用于判断某个字段应放入何处。

| 系统 | 额外字段 | 无文件来源时 |
| --- | --- | --- |
| ArceOS | `package`、`to_bin`、`freestanding`、`app-c` | 只有裸 `qemu` 请求默认使用对应 Hello 预设；显式 package 不套用该策略 |
| Starry | `fit_its` | 按明确的 target 映射选择标准 QEMU 预设 |
| Axvisor | `vm_configs` | 按明确的 target 映射选择标准 QEMU 预设 |

`cargo xtask <system> config ls` 列出内置名称；`config show --preset <name>` 使用构建 resolver 将可复用 TOML 写到 stdout，来源、环境追加特性和有效 runtime 写到 stderr，不写快照。`defconfig <name>` 是显式导出入口，不是构建前置步骤。

纯内置请求直接展开 Rust 配方，不需要先生成任何文件。

```bash
cargo xtask arceos build --preset qemu-aarch64
cargo xtask starry config show --preset qemu-riscv64
cargo xtask axvisor config show --preset qemu-aarch64
```

用户可以只写相对预设的变化，或不指定预设而提供完全自定义 TOML。`load_config_input()` 一次读取文件，`parse_config_input()` 按预设展开、unset、普通覆盖、features_add、features_remove、本次 FEATURES、显式 CLI、校验的顺序完成解析。

```toml
preset = "qemu-aarch64"
features = ["ax-driver/nvme"]
features_add = ["ax-driver/virtio-net"]
features_remove = ["ax-driver/nvme"]
unset = ["max_cpu_num"]

[runtime]
task_stack_size = 0x50000
```

普通数组整体替换，空数组清空；表递归合并，空表不清空已有子键。`unset` 只允许 CPU、runtime、env 及对应 OS 的可清除资源字段。CLI 与文件 preset 不一致、预设 target 与文件或 CLI target/arch 不一致时明确报错；没有预设时 CLI target 仍能覆盖文件 target。未知字段和类型错误不会被忽略。输入 Schema 包含四个控制键，导出 TOML 不包含控制键。

将上面的内容存入 `local.toml` 后，普通数组先替换为 NVMe，再追加网络驱动并删除 NVMe，最终显式列表只剩网络驱动。`features = []` 可以清空整个显式列表，但不能反向取消 Cargo 默认或依赖特性。

```bash
cargo xtask starry config show --preset qemu-aarch64 --config local.toml
```

完全自定义 ArceOS 文件不含 preset，因而没有板卡配方约束；例如 `full.toml` 可以只声明完整应用选择与所需能力。

```toml
package = "arceos-helloworld"
target = "aarch64-unknown-none-softfloat"
features = []
log = "Info"
```

用 `cargo xtask arceos build --config full.toml` 构建。省略 `max_cpu_num` 保持 `None`，只在计算有效容量时回退到环境或 16；显式写 `max_cpu_num = 16` 则是 `Some(16)`，还会触发 SMP 特性推导。`config show` 的 runtime 说明不能改变这个区别。

### 3.2 特性校验

axbuild 的 `validate_features()` 在 Cargo 配置生成前检查所有 Build Config 和 `FEATURES` 输入。验证规则将 feature 归属限制在当前 Cargo 接口，并保证各系统只接收自己的配置字段：

- `axstd` 与 `axstd/<feature>` 不属于有效 feature 名称；配置应使用 package 实际声明的 Cargo feature。
- `dyn-plat`、`plat-dyn`、`axplat-dyn`、`ax-hal/plat-dyn`、`ax-std/plat-dyn`、`axvm/plat-dyn`、`ax-driver/plat-dyn` 不属于有效构建 feature。
- Build Config 共享根字段为 `target`、`env`、`features`、`log`、`max_cpu_num`、`rustflags`、`runtime`，另有系统专属字段；`std`、`plat_dyn` 会在 TOML 读取时报告结构错误。
- `app-c` 只由 ArceOS 的 C app 路径消费；Starry 和 Axvisor 的配置读取器会拒绝该字段。
- Axvisor 的 `reject_unsupported_nested_platform_features()` 额外检查 `axplat-dyn/*`、`ax-std/<platform>` 和裸平台名。

`FEATURES` 提供以逗号或空白分隔的外部 feature 输入；`apply_makefile_features()` 对每项执行相同验证、规范化和去重，然后并入公共配置。

### 3.3 标准库构建

ArceOS 默认 Rust app 和 Axvisor 使用 `into_prepared_base_cargo_config_with_metadata()`；Starry 使用共享裸机 JSON 和 `into_prepared_no_std_cargo_config_with_metadata()`，构建 core/alloc 的 PIE 镜像，不启用内核 TLS。标准库路径按以下步骤装配：

1. 验证 `max_cpu_num` 和 feature。
2. 将 `ax-std/foo` 规范成逻辑能力 `foo`，保留 `axplat-dyn/*`、`ax-driver/*`、`ax-runtime/*` 边界。
3. 根据应用 package 和 `ax-std` 的 Cargo metadata，仅把实际存在的 feature 分发到应用或 `ax-std`。
4. 将裸机 target 映射到 musl PIE JSON target，并启用 `build-std = ["std", "panic_abort"]`。
5. 生成 `<target_directory>/axbuild/std-libs/` 下的占位库和 linker wrapper，避免宿主静态库污染内核链接。
6. 设置对应的 musl `CC_*`、`AR_*`、`CFLAGS_*` 和 bindgen 参数；release profile 使用 `panic = "abort"` 且关闭 LTO。

#### 调试信息

工作区的 `dev` 和继承它的 `test` 默认使用 `line-tables-only`，为宿主工具和测试保留回溯所需的文件名和行号。调试宿主工具时可用 `CARGO_PROFILE_DEV_DEBUG=2 cargo xtask --help` 重新编译。调试宿主测试时使用 `CARGO_PROFILE_TEST_DEBUG=2`。

ArceOS、StarryOS、Axvisor 和 Axloader 的 `build --debug` 选择 dev 构建，并为目标程序启用完整调试信息。例如：

```bash
cargo xtask starry build --preset qemu-x86_64 --debug
```

要在保留优化的情况下检查内核类型和变量，可在 ArceOS、StarryOS 或 Axvisor 的 Build Config 中设置 `[env]` 下的 `DWARF = "y"`，再用原来的构建命令加载该配置。优化器仍可能消除部分变量。以下选项作用于目标构建：

| 条件 | 追加 rustflags |
| --- | --- |
| `DWARF=y/yes/1/true/on` | `-Cdebuginfo=2 -Cstrip=none -Cforce-frame-pointers=yes`；构建完成后从最终 ELF 生成 AXBT 函数、文件和行号 map |
| `BACKTRACE=y/yes/1/true/on` | `-Cforce-frame-pointers=yes` |
| Cargo 特性图可到达 `ax-runtime/paging`；常见入口包括 `paging`、`ax-std/paging`、`ax-runtime/paging`、`ax-libc/paging`、`axlibc/paging`，以及会转发 `paging` 的 `ax-std/uspace`、`ax-runtime/uspace`、`ax-std/hv` | `-Zstack-protector=strong` |

`ax-runtime/uspace`、`ax-std/uspace` 和 `ax-std/hv` 若启用底层 `ax-mm` 的分页能力，均传递本地 `paging`；因此直接选择这些入口也会获得动态任务栈保护和同一 compiler rustflag。仅依赖 `ax-plat` 的处理器契约不会启用运行时分页，也不会追加该标志。`paging` 不隐式增加 `ipi`，多核仍由 `smp -> wake-ipi` 提供远端 TLB 刷新。

### 3.4 运行参数

`resolve_runtime()` 按每个参数分别选择 typed 配置、进程环境、公共默认值。`max_cpu_num` 的默认状态是未指定，有效 CPU 容量回退到 16；这与显式写入 16 不同，后者还会参与 SMP feature 选择。实际 CPU 数仍由平台发现并受容量限制，配置容量不决定 QEMU 的 vCPU 数。

用户配置通过普通字段设置运行参数，例如为任务选择 320 KiB 栈和 5 毫秒 tick。

```toml
max_cpu_num = 4

[runtime]
task_stack_size = 0x50000
scheduler_tick_ms = 5
```

缺省任务栈回退到进程 `AX_TASK_STACK_SIZE` 或 0x40000 字节；缺省 tick 回退到 `AX_SCHEDULER_TICK_MS` 或 10 毫秒；缺省 CPU 容量回退到 `SMP` 或 16。环境数字支持十进制、十六进制和下划线，仅解析胜出来源。CPU 和 tick 不能为零，栈必须非零且 16 字节对齐，分配及时间转换溢出会报错。任务栈在有无文件系统时生效，ArceOS 的默认线程栈也使用同一值。

用户 `[env]` 中不再接受 `SMP`、`AX_LOG`、`AX_TASK_STACK_SIZE`、`AX_SCHEDULER_TICK_MS`，应分别迁移到 `max_cpu_num`、`log` 和上述 runtime 字段。axbuild 将最终有效参数写入本次 Cargo 子进程环境，runtime/HAL 的构建 helper 使用相同规则并声明环境失效；连续请求不会修改父进程环境。启动栈仍由 someboot 管理，独立于任务栈。

### 3.5 资源路径

资源由各自消费者处理，不作为公共字段合并器的隐式来源。`ConfigInput::file_fields` 只保存路径和 guest 必填键规则需要的最少来源信息，最终请求不保留原始覆盖表。

| 字段或文件 | 相对路径基准 | 消费者 |
| --- | --- | --- |
| 用户文件显式 `app-c` | 用户 TOML 的目录 | ArceOS resolver 绝对化后交 C 构建 |
| 内置 `app-c` | 工作区根 | 同上；defconfig 导出绝对路径 |
| `fit_its` | 工作区根 | Starry mkimage，资源缺失或失败报错 |
| `vm_configs` | 工作区根 | Axvisor 打包；不进入内核 Cargo 身份 |
| VM 内镜像字段 | 保留 VM 协议规定的文件目录和变量展开 | 现有 GuestConfig 与资源打包器 |
| QEMU/U-Boot/远程板卡 TOML | 对应运行工具协议 | 启动与部署，不冒充编译配置 |

旧 `--config os/<system>/configs/board/<name>.toml` 改用 `--preset <name>`；需要编辑时显式运行 `defconfig`，或另建稀疏用户文件。旧 Starry 用户文件旁有同名 ITS、最终没有 `fit_its` 且未显式 unset 时会报迁移错误，应补显式资源路径或明确清除。保留运行 TOML、DTB/DTS/ITS 与 VM 文件，不按目录整体删除。

## 4. 产物与启动

Cargo 基础配置以 `to_bin = false` 创建，默认 `build` 输出 ELF，运行器根据选中的启动配置准备实际加载的产物格式。ArceOS 可在 Build Config 根声明 `to_bin = true`，由 `load_cargo_config()` 将请求交给 ostool，使 `cargo xtask arceos build` 同时输出 ELF 和 raw BIN。需要在运行前把 EFI 镜像写入 FAT 时，loader 配置使用这一显式请求。

需要 QEMU 启动时，`to_bin` 必须由所选 QEMU TOML 显式给出：

```toml
args = ["-machine", "virt"]
uefi = false
to_bin = true
```

- `to_bin = true`：运行前由 ostool 从 ELF 准备 raw BIN。
- `to_bin = false`：运行器直接使用 ELF。
- `uefi = true`：Axvisor 强制要求同时显式设置 `to_bin = true`，否则在启动前报错。仓库内 ArceOS、Starry 的 x86_64/loongarch64 默认 UEFI 配置也遵循该组合。
- QEMU machine、CPU、加速、firmware、UEFI 和设备参数由当前 TOML 提供；`apply_smp_qemu_arg()` 仅维护用户请求的 `-smp` 值。

测试和 app case 的 rootfs 写入语义由 QEMU TOML 的 `rootfs_write_policy` 控制。`discard` 是测试默认值，会移除全局 `-snapshot` 并只给匹配的 rootfs `-drive` 添加 `snapshot=on`；`persist` 会拒绝全局 `-snapshot` 以及 rootfs drive 上已有的 `snapshot=` 配置，确保写回意图不被隐藏参数覆盖。测试配置不允许使用 `persist`。

## 5. 虚拟化后端

x86_64 的虚拟化后端由运行时 CPUID 选择，不在预设中选择 Cargo `vmx` 或 `svm`。`patch_axvisor_cargo_config()` 将已解析的 feature、package/bin 和目标架构写入 Cargo 环境；VM 配置仅用于宿主 initramfs 打包。QEMU CPU flags 由测试或运行 TOML 声明，例如 VMX 用例使用 `+vmx-ept`，SVM 用例使用 `+svm,+npt,+nrip-save`。

仓库中的参考配置包括：

```text
tests/system/axvisor/qemu/x86_64/vmx/smoke/build-x86_64-unknown-none-vmx.toml
tests/system/axvisor/qemu/x86_64/svm/smoke/build-x86_64-unknown-none.toml
tools/axbuild/src/axvisor/config/presets/qemu_x86_64.rs
```

VMX/SVM 用例共享后端中立的内核配置，各 case 独立持有客户机打包输入。修改 VM 列表不改变内核 Cargo 身份，空列表也不会继承前一 case 的 VM。

## 6. 环境变量

环境变量只用于兼容入口和运行环境覆盖，不应替代 Build Config 或启动 TOML。下表列出 axbuild 直接读取的外部变量及其职责。

| 变量 | 作用 |
| --- | --- |
| `FEATURES` | 追加经验证的 Build Config feature，逗号或空白分隔 |
| `AXBUILD_NO_SNAPSHOT` | 禁止本次写回 Snapshot，不影响读取 |
| `AXBUILD_QEMU_SYSTEM_LOONGARCH64` | 指定 LoongArch LVZ QEMU 可执行文件 |
| `AXBUILD_QEMU_DIR` | 指定 LoongArch LVZ QEMU 所在目录 |
| `AXBUILD_TEST_TIMEOUT_SCALE` | 按整数倍放大测试 QEMU timeout |
| `STARRY_APK_REGION` | Starry managed rootfs 的 APK 区域，支持 `china`/`cn`、`us`/`usa` |
| `TGOS_IMAGE_DOWNLOAD_DIR` | 覆盖镜像归档下载目录；Linux 默认 `/tmp/tgosimages` |
| `TGOS_IMAGE_EXTRACT_DIR` | 覆盖可修改镜像的解压目录；默认 `<workspace>/target/axbuild/rootfs` |
| `TGOS_OVMF_DIR` | 覆盖 Ostool 格式的 OVMF 缓存根目录；不绕过版本选择和 SHA-256 校验 |
| `TGOSKITS_KEEP_QEMU_LOG` | 保留 QEMU 日志，便于事后符号化 |

`AX_LOG`、`SMP`、`AX_TARGET` 和 `AX_ARCH` 主要由 axbuild 根据上述配置生成，不建议用外部环境绕过请求解析。
