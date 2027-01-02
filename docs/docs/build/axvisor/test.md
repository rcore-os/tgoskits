---
sidebar_position: 4
sidebar_label: "测试"
---

# Axvisor 测试

常规整套使用 `cargo xtask test qemu --os axvisor --arch aarch64`，加 `--plan` 先看启动批次；板测改用 `cargo xtask test board --os axvisor --board <板型>`。接入和迁移见[测试基础设施](../test_infra)。以下 OS 专用命令用于兼容原有筛选及专项参数。

Axvisor 复用了与 [Starry 测试](../starry/test) 相同的用例发现、资产准备和结果判定基础设施，但不支持 `test_commands` 分组命令。需要执行命令的 Axvisor 用例使用 `shell_check_steps`，明确指定提示符、命令和完成条件。

测试编排（用例发现、分组构建、资产准备、结果判定）由 `tools/axbuild/src/test/` 提供统一框架，核心原则是 **按 Cargo 身份复用构建，按启动组运行，组内按声明顺序检查**。共享框架的完整说明见 [测试基础设施](../test_infra)；本文描述 Axvisor 特有的测试目录结构、三种测试模式（QEMU / U-Boot / Board）的差异，以及 Axvisor 独有的 `test uboot` 模式。

## 1. 测试接口

Axvisor 将 QEMU、U-Boot 和板卡测试置于同一入口下，但每种模式选择不同的运行资产和结果判定路径。命令参数如下，`test uboot` 是三套系统中唯一的 U-Boot 测试接口。

```text
cargo xtask axvisor test qemu  [--test-group <g>] [--test-case <c>[,<c>...]]... [--list]
cargo xtask axvisor test uboot --board <type> [--guest <image>] [--uboot-config <cfg>]   # Axvisor 独有
cargo xtask axvisor test board --board <type> --server <h> --port <p> [--test-case <c>] [--list]
```

## 2. 用例发现

Axvisor 的主要测试资产位于套件根下的 `qemu/` 和 `board/`。下图展示常见的启动组布局：

```text
tests/system/axvisor/
├── qemu/<架构>/<启动组>/
│   ├── build-*.toml
│   ├── qemu-*.toml                  # 单项完整运行配置
│   ├── boot-group.toml             # 多成员组才需要
│   ├── <功能>/qemu-*.toml          # 组内完整成员
│   └── tests/<准备>.toml
└── board/<板型>/<启动组>/
    ├── build-*.toml
    └── board-*.toml                # 启动和检查放在一起
```

仓库测试默认以 `tests/system/axvisor/` 为扫描根。运行配置由 `qemu-<arch>.toml` 或 `board-*.toml` 指定，构建参数来自用例目录或上层最近的构建配置。`qemu/profiles/` 只保存模板，不是测试组。龙芯启动用例在 `board/loongson-3a6000-ll/smoke/`，可用 `--board loongson-3a6000-ll --test-case smoke` 选择。原板测入口 `--test-group normal` 仍保留，默认列举时不会重复该用例。

普通功能用例位于 `tests/system/axvisor/`，应用及部分 Nightly 场景位于 `apps/axvisor/`。`tools/axbuild/src/test/normal/axvisor/discovery.rs::CaseSource` 将两者分开：`test qemu` 和 `test board` 使用 `Tests`，`app qemu` 和 `app board` 使用 `Apps`，不会跨命名空间扫描。板卡默认测试入口另保留 `tests/benchmarks/axvisor/` 的兼容入口。应用入口与选择规则见第 8 节。

## 3. 运行模式

三种模式共享 case 发现和构建组概念，但宿主环境、启动链路及筛选参数不同。下表用于在 CI 或板端故障时选择正确的复现入口。

| 模式 | 命令 | 运行环境 | 适用场景 |
|------|------|----------|----------|
| `test qemu` | `cargo xtask axvisor test qemu` | QEMU 虚拟机 | 常规功能验证（CI 主力） |
| `test uboot` | `cargo xtask axvisor test uboot`（**Axvisor 独有**） | 远程板卡 + U-Boot 引导 | 验证 hypervisor 在真实硬件 + U-Boot 链路上的行为 |
| `test board` | `cargo xtask axvisor test board` | 远程板卡 | 板级回归 |

### 3.1 QEMU 测试

最常用的测试模式，在 QEMU 中启动 Axvisor 和配置的 Guest VM。执行链位于 `tools/axbuild/src/test/normal/axvisor/qemu/mod.rs::test_qemu()`，采用**两阶段**策略：先编译所有 build group，再运行所有 QEMU 用例。`vm_configs` 只构建 `/guest/builtin` catalog；每个需要开机客户机的 QEMU case 都必须在 host `cmdline`/`-append` 中显式写入 `axvisor.vm_start=<id>[,<id>...]`，没有 selector 的 case 应验证零启动或通过 shell/HTTP 按需启动。

```mermaid
flowchart TD
    A["test_qemu(CLI args)"] --> B["parse_target<br/>解析 arch/target"]
    B --> C["discover_qemu_cases<br/>从测试根发现用例"]
    C --> D["prepare_qemu_cases<br/>逐 case 加载 QEMU config + 校验"]
    D --> E["prepare_case_build_groups<br/>按 build config 分组"]
    E --> F["Phase 1: 编译全部 build group"]
    F --> F2["逐 group：load_cargo_config + app.build"]
    F2 --> G["Phase 2: 运行全部 QEMU 用例"]
    G --> H["逐 case：run_qemu_case"]
    H --> I["load_qemu_case_config<br/>保留显式步骤并调整 timeout"]
    I --> J["prepare_case_assets + 客户机资源打包<br/>rootfs 副本/overlay + 宿主 cpio"]
    J --> K["patch_qemu_rootfs_path(Discard)"]
    K --> L["run_qemu_with_prepared_case_assets"]
    L --> M{"有序检查、HTTP探针及宿主退出均成功?"}
    M -->|是| N["ok: case_name"]
    M -->|否| O["failed: case_name"]
    N --> P["QemuTestSummary"]
    O --> P
```

两阶段设计（`Phase 1` / `Phase 2`）的动机：先暴露所有编译错误，避免在 QEMU 上浪费时间后才发现某个 build group 无法编译。

关键步骤的源码行为：

| 步骤 | 源码位置 | 行为 |
|------|----------|------|
| 用例发现 | `discovery.rs::discover_qemu_cases()` | 仓库测试默认从 `tests/system/axvisor/` 根（group 为 `.`）发现；应用与外部命名分组默认仍为 `normal` |
| VM 配置 | `qemu_case_build_context()` | 从用例 `host-initramfs.toml` 读取 VM 打包输入，缺省时使用构建配置的列表；只产生 builtin catalog |
| rootfs 准备 | `rootfs::ensure_qemu_assets_ready()` | 根据每个用例的宿主根盘接线准备磁盘；纯 initramfs 用例不下载宿主根盘 |
| 分组命令校验 | `discovery.rs::load_qemu_case()` | 在构建前拒绝非空 `test_commands`，提示改用 `shell_check_steps` |
| 结果判定 | `QemuTestSummary` | 收集所有 case 的 pass/fail，最终 `finish_with_total_detail()` 统一判定退出码 |

单个 case 运行（`run_qemu_case` → `load_qemu_case_config`）：保留显式 `shell_check_steps`、应用 `apply_timeout_scale`、准备 rootfs 资产（走共享 `test/case/` 层）、以 `RootfsWritePolicy::Discard` patch rootfs 路径。Axvisor 直接保留目标串口输出，由目标侧 AXBT map 完成回溯符号化。宿主 selector 属于 QEMU/板卡 cmdline，不要写入 guest VM TOML 的 `[kernel].cmdline`。

### 3.2 U-Boot 测试

Axvisor 是唯一支持 U-Boot 测试模式的子系统。`cargo xtask axvisor test uboot --board <TYPE>` 在远程板卡上通过 U-Boot 引导 Axvisor 和 Guest。执行链位于 `tools/axbuild/src/test/normal/axvisor/board.rs::test_uboot()`。

```mermaid
flowchart TD
    A["test_uboot(args)"] --> B["discover_uboot_test_group<br/>按 board + guest 定位 case"]
    B --> C["prepare_request<br/>加载 build config"]
    C --> D["load_cargo_config + prepare_guest_payload"]
    D --> E{"有显式 --uboot-config?"}
    E -->|是| F["load_uboot_config"]
    E -->|否| G["ensure_uboot_config_for_cargo<br/>自动发现"]
    F --> H["load_board_config<br/>加载 board test config"]
    G --> H
    H --> I["merge_board_test_uboot_config<br/>合并 base + board test 字段"]
    I --> J["app.uboot(cargo, build_info, uboot)<br/>编译 + U-Boot 运行"]
    J --> K{"success_regex?"}
    K -->|是| L["ok"]
    K -->|否| M["bail"]
```

| 参数 | 说明 |
|------|------|
| `--board <BOARD>`（必需） | 用例配置名中的板卡部分，如 `orangepi-5-plus` |
| `--guest <GUEST>` | 板内客户机用例名，默认为 `linux` |
| `--uboot-config <CFG>` | U-Boot 配置文件，省略时自动发现 |

关键步骤：

- **用例定位**：`discover_uboot_test_group()` 先按板卡过滤，再按客户机用例名选择，在默认板测范围内匹配唯一的 `board/<板卡>/<客户机>/board-<板卡>.toml`。
- **U-Boot config 合并**：`merge_board_test_uboot_config()` 把 base config（来自 `--uboot-config` 或自动发现）与 board test config（来自 `board-<name>.toml`）合并。合并策略：board test 的 `fail_regex`、`uboot_cmd` 以及有序 `shell_check_steps` **整体覆盖** base；步骤内使用可选的 `shell_prefix`、`shell_cmd` 和成功/失败判定，无命令步骤可只检查自行产生的输出。地址类字段（`kernel_load_addr`、`fit_load_addr`、`bootm_addr`）仅在 board test 提供时覆盖；base 的 `local`（串口、波特率）和 `dtb_file` **保留**。`cmdline` 同样整体覆盖：board test 的 `cmdline`（或 `uboot_cmd` 中的 `setenv bootargs`）是宿主 bootargs 的**唯一来源**，用例必须写入该板卡所需的全部宿主启动参数和 `axvisor.vm_start`（接磁盘根的板卡含 `root=`、`console=`、`earlycon` 等；纯 initramfs、无磁盘根切换的板卡（如 ASUS NUC15CRH 的 x86_64 httpboot 用例）可以只含 selector），不存在向板卡环境 `${bootargs}` 或 base preset 的隐式追加；远端 `test board` 路径不经合并，行为与此一致。
- **编译与运行**：`app.uboot()` 一次性完成编译和 U-Boot 运行，由合并后的 U-Boot config 判定结果。

该模式验证完整的"U-Boot → Axvisor → Guest"引导链路，覆盖真实硬件上 U-Boot 加载 Axvisor ELF、Axvisor 初始化硬件虚拟化扩展、再启动 Guest 的全流程。

### 3.3 板卡测试

板级测试通过 `board-{board_name}.toml` 配置文件定义。执行链位于 `tools/axbuild/src/test/normal/axvisor/board.rs::test_board()`，使用 `BoardTestRunState` 逐 group 运行并收集结果（与 QEMU 测试的 `QemuTestSummary` 类似）。

板卡运行先完成 guest 准备并按实际 Cargo 身份复用宿主构建，再由 `load_selected_board_config()` 读取当前完整板卡运行配置；外部应用原检查引用仍兼容。`prepare_guest_payload()` 为该场景准备资源，`app.board_prepared_elf()` 将保存的宿主产物部署到远程板卡并按完整检查序列判定；某项检查通过不能替代整组通过。

`--board` 只接受板卡名。指定一块板卡时，`--test-case` 可用板内唯一短名或完整路径，例如 `--board orangepi-5-plus --test-case ivshmem-benchmark`。短名有歧义时使用完整路径。`--list` 列出所有 board test group。发现算法通过 `discover_board_test_groups()` 递归扫描，board 配置按板卡名命名（`board-{name}.toml`），通过 `nearest_build_wrapper()` 向上查找最近的构建配置。

ROCK 4D 用例将构建机上的 BSP kernel 和 guest DTB 打入宿主归档，运行前必须准备这两项本地资产。完整命令见 [ROCK 4D Linux Guest](./rock-4d)。

## 4. 资产管线

Axvisor 复用共享资产管线中的 C、Shell、Python、Rust 和 Plain 类型。`test_commands` 在进入资产管线前已被拒绝；其他类型由 `resolve_case_pipeline()` 检测，同一目录同时出现多个 pipeline 触发条件会直接报错：

| Pipeline | 触发条件 | Axvisor 使用情况 |
|----------|----------|-----------------|
| Grouped | `test_commands` 非空 | 不支持，在用例发现阶段报错 |
| C | 含 `c/` 子目录 | C 测试程序 |
| Shell | 含 `sh/` 子目录 | shell 脚本测试 |
| Python | 含 `python/` 子目录 | Python 测试 |
| Rust | 含 `rust/` 子目录（须含 `Cargo.toml`） | Rust 测试程序（交叉编译为 musl 静态二进制） |
| Plain | 以上均不满足 | 最常见，纯 QEMU 启动验证 |

pipeline 类型、检测优先级、资产准备、rootfs 缓存和 grouped runner 协议的完整说明见 [测试基础设施](../test_infra)。Axvisor 的 `prepare_staging_root` 钩子为空操作（`|_| Ok(())`），不做 Starry 那样的 DNS 注入和 APK 区域配置。

## 5. x86 嵌套 OVMF/ACPI 验证

QEMU下的VMX/SVM functional分别提供x86嵌套OVMF检查：

```bash
cargo xtask axvisor test qemu --arch x86_64 \
  --test-case qemu/x86_64/vmx/functional/ovmf-acpi
cargo xtask axvisor test qemu --arch x86_64 \
  --test-case qemu/x86_64/svm/functional/ovmf-acpi
```

两者共用 `tests/system/axvisor/qemu/x86_64/common/guests/acpi-ovmf/guest.toml`、同一 BusyBox initramfs 和同一 4 MiB guest firmware 输出。build config 不选择 `vmx` 或 `svm` Cargo feature；唯一的 backend 差异是外层 QEMU 的 `-cpu` 能力：VMX 暴露 EPT、unrestricted guest 和 flexpriority，SVM 暴露 SVM、NPT 和 NRIP save。因此应分别在 Intel/VMX 与 AMD/SVM KVM 宿主上运行对应 case。

两项检查均登记在 `.github/ci/checks/axvisor.toml`：分别由 `kvm-intel` 与 `kvm-amd` 作业选择对应的 `functional` 启动组，在组内执行 `ovmf-acpi`。

资产准备复用 Ostool 的 x86_64 OVMF 缓存，可先用以下命令确认来源路径：

```bash
cargo xtask ovmf --arch x86_64
```

Axvisor 测试构建日志会输出本次实际使用的 Ostool CODE、VARS 和最终 guest image 的路径、字节数及 SHA-256，同时说明布局是 `split CODE/VARS` 还是 `monolithic CODE`。对于 monolithic CODE，VARS 仍会记录来源证据，但明确标记为 `unused`；这些运行时摘要不固化到仓库。

成功条件 `AXVISOR_X86_OVMF_ACPI_PASSED` 来自嵌套 Linux initramfs，而不是 QEMU 外层 OVMF。该 marker 只有在 OVMF 完成 kernel handoff、Linux 进入早期用户态，并且 Linux 能读取 DSDT、APIC、FACP、SPCR、MCFG，在 `/proc/iomem` 中登记 Q35 PCI MMCONFIG 区间，发现 `ttyS0`、初始化 IOAPIC 且 online CPU 集合为 `0` 时才会输出。因此它同时证明当前 firmware handoff 和 guest-side ACPI 接受路径。

同一 MMCONFIG 检查也由 x86 `pci-enumeration` initramfs 执行；该用例继续通过 ECAM 验证客户机 PCI endpoint 枚举。Q35 固定 ECAM 的资源所有权、PCIEXBAR 只读语义及 direct/OVMF firmware 描述见 [x86 Q35 ECAM 设计](https://github.com/rcore-os/tgoskits/blob/dev/docs/design/axvisor-x86-q35-ecam.md)。

当前用例仍由 fw_cfg 提供 Linux kernel、initramfs 和命令行。它不证明 OVMF 已枚举 Axvisor guest PCI 启动盘，也不证明 Linux 经 guest ESP 或 EFI stub 启动。

## 6. VMX 合并任务

VMX 主 CI 保留八项功能检查，由 `smoke`、`functional`、`web-ui` 三个启动组承接。`functional` 内按序执行 direct ACPI、MP fallback、OVMF ACPI、PCI 枚举及 PCI block 读写/只读六项；每项完成后恢复控制台并回收客户机。`prepare_case_build_groups()` 继续按 Cargo 身份复用编译，`boot-group.toml` 决定同一次启动中的完整成员与顺序；成员 `[axbuild].requires` 只引用准备步骤。

```bash
cargo xtask axvisor test qemu --arch x86_64 \
  --test-case qemu/x86_64/vmx/smoke,qemu/x86_64/vmx/functional,qemu/x86_64/vmx/web-ui
```

`qemu/x86_64/vmx/web-ui` 从空客户机登记表开始，通过 e1000 访问网页与 defaults 接口，使用镜像中的 Linux 内核和 Alpine 根盘。`default_guest_probe.py` 在 90 秒门限内验证真实 shell 算术、系统信息、重连、停止删除与自动 ID 重用；成功标记为 `AXVISOR_DEFAULT_GUEST_WEB_UI_PASSED`。操作步骤见[默认客户机运行流程](./runtime.md#16-x86_64-默认客户机)。

## 7. SVM 合并任务

SVM 主 CI 保留六项功能检查，分为 `smoke` 与 `functional` 两次宿主启动。构建配置分别位于 `tests/system/axvisor/qemu/x86_64/svm/smoke/` 和 `functional/` 下的 `build-x86_64-unknown-none.toml`；两者均启用 `ax-driver/nvme`，具体客户机输入由场景的 `host-initramfs.toml` 声明。

### 7.1 连续运行

`--test-case` 支持重复参数及逗号列表。`functional` 内按序执行 direct ACPI、OVMF ACPI、PCI 枚举及 PCI block 读写/只读五项，任一必要步骤失败即使该启动组失败；外层继续汇总其他启动组并返回非零。一次运行全部 SVM 检查的命令为：

```bash
cargo xtask axvisor test qemu --arch x86_64 \
  --test-case qemu/x86_64/svm/smoke,qemu/x86_64/svm/functional
```

### 7.2 持续集成

`.github/ci/checks/axvisor.toml` 生成一个 `kvm-amd` SVM 作业，`cache_key = ""`。`smoke` 使用 `root=/dev/nvme0n1 rw`，检查宿主磁盘读写和双 VM 磁盘隔离；`functional` 使用无盘宿主及内存根，检查过程中依次接入、退出并删除客户机。VMX/SVM 分别需要 Intel/AMD KVM 环境，互不替代验收。

## 8. 应用入口

`cargo xtask axvisor app` 运行 `apps/axvisor/` 下的应用，包含板卡场景与 QEMU 场景。`tools/axbuild/src/app/axvisor/mod.rs` 用 `CaseSource::Apps` 调用共享的 `run_board_cases()` 和 `run_qemu_cases()`，复用构建、部署与结果判定流程；`test` 入口不再包含这些应用。`test board --board orangepi-5-plus --test-case linux` 运行测试套件的 Linux smoke，但不会执行应用目录中的 PCIe 网卡直通。

### 8.1 列表与目录选择

`app list` 列出可用的板卡和 QEMU 应用。运行时通过 `-g/--group` 选择组，默认 `normal`；`-t/--app` 是运行配置所在目录相对 `apps/axvisor/<group>/` 的路径，不含 `normal/` 前缀，也不是配置文件名。

```bash
cargo xtask axvisor app list
cargo xtask axvisor app board -g normal \
  -t board-ballpick-robot/pci-network/ping --list
cargo xtask axvisor app board -g normal \
  -t board-ballpick-robot/kernel-types --list
```

`discovery.rs::app_matches()` 匹配精确目录及其后代，所以上例的 `kernel-types` 会选中其下多个子场景。可用逗号指定多个应用；未匹配的选择器报错。`--list` 只列出配置，不准备资源、不构建或占用板卡。实际运行必须提供 `-t`，避免无选择地运行所有应用。

### 8.2 板卡与 QEMU 运行

板卡应用的 `--board` 过滤 `board-<name>.toml` 的逻辑名称，`-b/--board-type` 覆盖向板卡服务申请的物理类型，两者不能互换。未提供 `-b` 时使用配置中的 `board_type`；物理类型须与目标服务的 `ostool board ls` 输出一致。以下命令使用配置的默认服务连接设置，其他环境应补充 `--server` 和 `--port`。

```bash
cargo xtask axvisor app board -g normal \
  -t board-ballpick-robot/pci-network/ping \
  --board ballpick-robot-linux
```

执行前按[PCIe 网卡应用说明](https://github.com/rcore-os/tgoskits/blob/dev/apps/axvisor/normal/board-ballpick-robot/pci-network/README.md)准备板端镜像和网络。QEMU 应用使用相同的目录选择方式，并通过 `--arch` 或 `--target` 指定构建目标，例如：

```bash
cargo xtask axvisor app qemu --arch aarch64 \
  -t qemu-timer-stress/gicv3-timer-stress
```

两类运行器都在宿主构建前调用 `tools/axbuild/src/axvisor/guest_build.rs::prepare()`，读取运行配置同目录下可选的 `guest-builds.toml`。其中 `host_prepare` 先准备共享资源，`arceos_build_configs` 再依次构建源码客户机；准备失败会阻止后续宿主构建与运行。没有该文件的应用继续使用自身配置和预先部署的镜像，运行前仍需满足各应用 README 的资源要求。
