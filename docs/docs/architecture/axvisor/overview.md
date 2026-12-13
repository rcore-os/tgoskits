---
sidebar_position: 1
sidebar_label: "概览"
slug: /architecture/axvisor
---

# Axvisor 架构

Axvisor 是基于 ArceOS 的统一组件化 Type-I Hypervisor。它既非直接包裹 KVM 的用户态工具，也非单体式虚拟机管理程序，而是建立在 ArceOS 运行时、虚拟化组件库与分层配置系统之上的 Hypervisor 软件栈。

本文聚焦 Axvisor 的组织原理、配置体系与关键执行路径。若需要先运行虚拟开发板示例，请先阅读 [Axvisor 快速上手](/docs/quickstart/axvisor)。客户机设计按职责分为[客户机配置](./guest-configuration.md)、[资源规划](./machine-profile.md)、[设备运行时](./device-runtime.md)和[客户机控制台](./guest-console.md)四篇文档。AxVM 内部怎样区分共同架构动作、部分架构能力和单一实现，见[《AxVM 分层能力接口设计》](https://github.com/rcore-os/tgoskits/blob/dev/docs/design/axvm-capability-layering.md)。

## 系统定位

Axvisor 与 ArceOS/StarryOS 的最大差异在于：**代码、配置和 Guest 镜像同等重要**。许多"看起来像代码 bug"的问题，根因通常是 `.build.toml`、`vm_configs`、`kernel_path` 或 `tmp/rootfs.img` 未对齐。

| 目标 | 含义 | 典型落点 |
| --- | --- | --- |
| 统一 | 尽可能用同一套代码覆盖多架构平台 | `hal/arch/*`、`configs/board/*` |
| 组件化 | 将 VM、vCPU、虚拟设备、地址空间、API 注入等能力拆成独立组件 | `virtualization/axvm`、`axvm-types`、各架构 `*_vcpu`、`axdevice`、`axaddrspace`、`axvisor_api` |
| 可配置 | 通过静态预设、用户覆盖与独立 VM 配置控制构建和打包 | `axvisor/config/presets/`、`configs/vms/**/*.toml` |
| 可验证 | 通过 xtask、QEMU workflow 和统一测试入口形成闭环 | `cargo xtask axvisor test qemu ...` |

## 架构概览

Axvisor 的运行结构可概括为"ArceOS 作为宿主运行时 + 虚拟化组件作为能力核 + Axvisor 运行时负责编排 + Guest 作为最终负载"。

```mermaid
flowchart LR
    hardware["Hardware: QEMU 或真实开发板"]
    arceosBase["ArceosBase: ax-std ax-hal ax-alloc ax-task ax-sync"]
    virtComponents["VirtComponents: axvm axvm-types *_vcpu axdevice axaddrspace"]
    apiBridge["ApiBridge: axvisor_api + hal impl"]
    axvisorRuntime["AxvisorRuntime: main hal vmm task shell driver"]
    guestSystems["GuestSystems: ArceOS Linux RT-Thread FreeRTOS Zephyr"]
    boardConfig["静态预设与用户 TOML: AxvisorConfig"]
    vmConfig["VmConfig: build vm_configs -> /guest/builtin/configs；/guest 动态池"]

    hardware --> arceosBase
    arceosBase --> apiBridge
    arceosBase --> axvisorRuntime
    virtComponents --> axvisorRuntime
    apiBridge --> virtComponents
    axvisorRuntime --> guestSystems
    boardConfig --> axvisorRuntime
    vmConfig --> axvisorRuntime
    vmConfig --> virtComponents
```

此图可从两条主线理解：

- **运行主线**：`hardware → ArceOS base → virt components → Axvisor runtime → guests`
- **配置主线**：`board config + vm config → Axvisor runtime / virt components`

## 分层职责

Axvisor 从底部宿主运行时到顶部 Guest 系统，依次经过五层。每一层的职责边界清晰：宿主运行时提供调度和内存，虚拟化能力层提供 VM/vCPU/设备抽象，API 注入层桥接两者，编排层负责初始化和生命周期管理，配置与镜像层决定构建产物和运行负载。

| 层次 | 目录 | 职责 |
| --- | --- | --- |
| 宿主运行时层 | `ax-std`、`ax-hal`、`ax-alloc`、`ax-task` | 提供宿主机上的调度、内存、时间、控制台与硬件抽象 |
| 虚拟化能力层 | `virtualization/axvm`、`axvm-types`、各架构 `*_vcpu`、`axdevice`、`axaddrspace` | 抽象 VM、vCPU、设备模拟/直通与客户机地址空间 |
| API 注入层 | `virtualization/axvisor_api`、`src/hal` 中的 `api_mod_impl` | 将 ArceOS 的能力注入到更底层虚拟化组件 |
| Axvisor 编排层 | `os/axvisor/src/*` | 初始化、VMM、shell、任务组织、Guest 启停 |
| 配置与镜像层 | `configs/board/*`、`configs/vms/*`、`tmp/*`、镜像仓库 | 控制"构建什么"和"启动哪个 Guest" |

## 运行时模块

Axvisor 运行时由 6 个模块组成，均位于 `os/axvisor/src/` 下。`main.rs` 负责总控，`hal` 和 `vmm` 承担大部分核心逻辑，`shell` 和 `driver` 提供交互和设备支持。

| 模块 | 目录 | 职责 |
| --- | --- | --- |
| 入口与编排 | `src/main.rs` | 按顺序触发硬件虚拟化、VMM 初始化、VM 启动与 shell |
| `hal` | `src/hal/*` | 适配 aarch64/riscv64/loongarch64/x86_64 架构，提供虚拟化启用、中断注入、`axvisor_api` 实现 |
| `vmm` | `src/vmm/*` | 配置解析、VM 列表、镜像加载、vCPU 管理、虚拟 timer、hypercall、FDT 处理 |
| `task` | `src/task.rs` | `VCpuTask` 结构体，将 vCPU 与宿主 task 关联 |
| `shell` | `src/shell/*` | 交互式命令行，支持文件系统操作与 VM 生命周期管理命令 |
| `driver` | `src/driver/*` | 宿主侧设备驱动（块设备 DMA、SoC 专用驱动） |

## 核心设计机制

Axvisor 的核心设计围绕四个机制展开：简洁的运行时主线与复杂的 VMM 层次之间的分离、配置驱动的 VM 实例化、vCPU 作为 ArceOS task 的调度模型，以及 `axvisor_api` 的宿主能力注入。这些机制共同决定了 Axvisor 的运行时行为和扩展方式。

### 运行时主线

`os/axvisor/src/main.rs` 实现非常简洁：

```rust
fn main() {
    logo::print_logo();
    info!("Starting virtualization...");
    ensure_hardware_support();
    hal::enable_virtualization();
    manager.init_builtin_catalog()?; // index builtin configs only
    let ids = startup::selected_vm_ids(ax_hal::boot::bootargs(), manager.builtin_catalog())?;
    manager.start_selected_vms(&ids)?;
    shell::console_init();
}
```

运行时主线可概括为：检查硬件支持 → 使能虚拟化 → 准备根文件系统 → 索引
`/guest/builtin/configs` → 解析宿主 `axvisor.vm_start=<id>[,<id>...]` →
按序创建并启动选中的 VM → 进入并发运行的管理 shell。缺少该参数时保持零个
已创建 VM；Web 或 shell 的 start 命令随后按 ID 延迟创建。`GuestConsoleMux` 是
宿主控制台的唯一输入读取者。客户机输出先进入各自的有界缓存，管理 shell 保持前台；
执行 `vm console <VM_ID>` 后才处理目标客户机的缓存。交互附着后，`Ctrl+X` 后输入
`h` 返回 shell，输入 `[` 或 `]` 在运行中客户机之间循环切换。

### 架构适配

`hal/arch/` 提供四套宿主接入，AxVM 内部再为每种目标架构实现运行、机器、客户机启动、镜像装载和宿主时间等共同能力。通用虚拟处理器循环只依赖统一架构入口；处理器启动这类只有部分架构具备的动作由独立能力接口约束，没有该能力的架构无法误用。

这种分层不依靠在通用代码中反复判断架构名称。架构目录根只负责选择四个目标模块，“当前目标”命名空间集中内部类型别名和转发；AxVM 不向 Axvisor 导出架构模块或架构专用函数。宿主文件系统释放、块设备直通准备和中断路由注册都通过架构无关的宿主服务入口完成，龙芯客户机中断路由随虚拟机注册与注销自动挂接和拆除。

目标模块、专有寄存器和后端选择仍使用条件编译；领域能力的有无由实现列表表达。公共行为由默认方法提供，真实硬件差异由具体架构覆盖，只有一个实现的动作留在具体路径。完整判据见上文的分层能力设计。

| 架构 | 虚拟化方式 | 中断注入 |
| --- | --- | --- |
| 六十四位 ARM | 第二异常级虚拟化 | 通用中断控制器注入 |
| 精简指令集 V | 虚拟化扩展 | 平台级中断控制器注入 |
| 龙芯 | 龙芯虚拟化扩展 | 扩展输入与平台中断级联注入 |
| 六十四位 x86 | 英特尔与超微硬件虚拟化扩展 | 本地与输入输出高级可编程中断控制器注入 |

### 配置驱动的 VM 实例化

`AxvmManager::init_builtin_catalog()` 会调用 `config::load_builtin_catalog()` 建立 builtin catalog：读取并校验
`/guest/builtin/configs/*.toml`，记录 VM ID、名称和配置文本，但不分配客户机内存、
vCPU 或设备。随后由宿主 `axvisor.vm_start` 选择器，或 Web/shell 的按需 start，执行：
解析 TOML → 构造 VM 配置 → 创建 VM 实例 → 分配内存 → 加载镜像 → 初始化 VM。
`/guest` 下的动态池使用相同创建路径，且不扫描 `/guest/builtin`；`/guest/vm_default`
不再有启动覆盖语义。

### vCPU 作为 ArceOS task

每个 vCPU 最终被包装成 ArceOS task，进入独立的等待队列与运行循环。主 vCPU 在 `setup_vm_primary_vcpu()` 中首先被分配 task，初始为阻塞状态，直到 `notify_primary_vcpu()` 唤醒。`vcpu_run()` 中不断调用 `vm.run_vcpu()` 并处理不同的 `VmExit`。

AxVisor 的并发模型可理解为：

- 宿主侧由 ArceOS task 负责调度。
- 客户机侧由 VMM 抽象出的 vCPU 状态机负责执行。
- 二者通过 `vcpu_run()` 桥接循环耦合。

### axvisor_api：宿主能力注入

`axvisor_api` 的设计目标是替代大量泛型 trait 传递，将底层组件所需的宿主能力按模块分类暴露为统一 API。底层组件无需直接依赖整个 ArceOS，调用方看到的是普通函数风格而非 trait 泛型。

API 按功能域分组：`arch`、`memory`、`time`、`vmm`、`host`。AxVisor 本体在 `src/hal/mod.rs` 中通过 `#[axvisor_api::api_mod_impl(...)]` 提供这些 API 的真实实现。

## 配置体系

AxVisor 的配置体系分为两层：板级配置控制 Hypervisor 本身的构建行为；VM 配置定义每个 Guest 的资源与运行参数。二者缺一不可。

### 板级配置

板级配置控制 Hypervisor 自身的构建目标、feature 组合和日志级别。每份配置对应一种硬件平台（QEMU 虚拟机或物理开发板），决定最终编译出的 Hypervisor 镜像适配哪个目标。

`configs/board/` 中当前包含 10 份板级配置文件（9 份 TOML 配置 + 1 份 DTB）：

| 配置文件 | 目标 |
| --- | --- |
| `qemu-aarch64.toml` | AArch64 QEMU（默认推荐） |
| `qemu-riscv64.toml` | RISC-V 64 QEMU |
| `qemu-x86_64.toml` | x86_64 QEMU（stub） |
| `qemu-loongarch64.toml` | LoongArch64 QEMU |
| `orangepi-5-plus.toml` | Orange Pi 5 Plus (RK3588) |
| `phytiumpi.toml` | 飞腾派 (E2000) |
| `roc-rk3568-pc.toml` | RK3568 PC |
| `rdk-s100.toml` | RDK-S100 |
| `tac-e400.toml` | TAC-E400 |
| `orangepi-5-plus.dtb` | Orange Pi 5 Plus 设备树 |

### VM 配置

VM 配置定义每个 Guest 的资源分配与运行参数，包括 CPU 数量、内存区域、内核镜像路径和设备直通规则。配置按平台优先组织：QEMU 配置放在 `configs/vms/qemu/<arch>/`，实体板卡配置放在 `configs/vms/<board>/`，文件名保留 Guest 和变体。

`configs/vms/` 中包含多份 Guest VM 配置，覆盖 ArceOS、Linux、RT-Thread、FreeRTOS、Zephyr 等 Guest。

单个 VM 配置通常包含三段：

| 配置段 | 说明 |
| --- | --- |
| `[base]` | VM id、name、guest_type、CPU 数和物理 CPU 绑定 |
| `[kernel]` | entry point、image location、kernel path、load address、memory regions |
| `[devices]` | 结构化的 `passthrough` 与 `disabled` 物理设备选择器 |

中断控制器、定时器和固件接口由架构创建；默认串口优先由 host FDT/ACPI 派生并以 machine profile 兜底。普通虚拟设备通过 `[[devices.virtual]]` 的 `id + model + options` 交给代码 catalog 创建 dyn model，`console0` 可按 ID 覆盖型号和语义参数，但配置始终不填写地址或中断号。`virtualized` 客户机只映射显式选择的物理设备；`passthrough` 客户机默认选择全部 guest-assignable 物理设备，再按最终解析后设备图为 RAM、禁用设备、宿主物理 UART、host replacement 和虚拟设备打孔。解析器只保留数字 `vm_type` 的只读兼容入口，序列化与 schema 统一使用 `guest_type`；`emu_devices`、裸地址/IRQ 和 `interrupt_mode` 等已移除字段会被拒绝。

## 关键执行流程

本节通过流程图和时序图描述 Axvisor 从配置加载到 Guest 启动、vCPU 运行循环和 VM 生命周期的完整执行路径。这些图可用于定位"Guest 无响应"、"VM 启动失败"等常见问题的发生阶段。

### 从配置到 Guest 启动

从选择板级配置到最终看到 Guest 输出，需要经过一系列步骤：生成构建配置、编译 Hypervisor、准备 Guest 镜像和 VM 配置，最后启动 QEMU。以下流程图展示了完整的链路。

```mermaid
flowchart TD
    selectBoard["SelectBoard: cargo xtask axvisor defconfig qemu-aarch64"]
    buildToml["BuildToml: 生成 .build.toml"]
    buildKernel["BuildKernel: cargo xtask axvisor build"]
    selectCase["SelectCase: cargo xtask axvisor test qemu"]
    downloadImage["DownloadImage: 按测试配置准备 guest 镜像"]
    genVmconfig["GenVmconfig: 生成 tmp/vmconfigs/*.generated.toml"]
    prepareRootfs["PrepareRootfs: 按测试配置准备 rootfs"]
    runQemu["RunQemu: 使用用例中的 build/qemu/vm 配置"]
    bootGuest["BootGuest: Guest 输出启动信息"]

    selectBoard --> buildToml
    buildToml --> buildKernel
    buildKernel --> selectCase
    selectCase --> downloadImage
    downloadImage --> genVmconfig
    genVmconfig --> prepareRootfs
    prepareRootfs --> runQemu
    runQemu --> bootGuest
```

此链路有两个常见问题点：

- `.build.toml` 仅控制"Hypervisor 如何构建"，不会自动准备 Guest 镜像。
- `vm_configs` 为空表示没有 builtin candidate；即使存在 `vm_configs`，也只有宿主
  cmdline 的 `axvisor.vm_start` 选择 ID 才会开机创建和启动 Guest。

### VMM 初始化与 VM 启动

`AxvmManager::new()` 完成宿主虚拟化能力检查并安装应用级 manager。随后
`AxvmManager::init_builtin_catalog()` 读取并校验 builtin catalog；只有 selector 或控制面调用
`ensure_vm()` 时才会创建 VM 实例、分配内存并加载镜像。随后由 `start_selected_vms()` 或显式
start 唤醒主 vCPU 开始执行。以下时序图描述了这一过程的关键步骤。

```mermaid
sequenceDiagram
    participant Main
    participant Hal
    participant Manager
    participant Config
    participant Vm
    participant VcpuTask

    Main->>Hal: enable_virtualization()
    Main->>Manager: init_builtin_catalog()
    Manager->>Config: load_builtin_catalog()
    Config->>Config: 索引并校验 /guest/builtin/configs
    Main->>Manager: parse axvisor.vm_start
    Manager->>Config: ensure selected builtin VM IDs
    Config->>Vm: VM::new + 分配内存 + 加载镜像 + vm.init()
    Config-->>Manager: 选中的 VM 状态进入 Loaded
    Manager->>VcpuTask: setup_vm_primary_vcpu()
    Main->>Manager: start_selected_vms()
    Manager->>Vm: vm.boot()
    Manager->>VcpuTask: notify_primary_vcpu()
    VcpuTask->>Vm: run_vcpu() 循环执行
    Main->>Main: keep registry empty when selector is absent
    Main->>Main: run GuestConsoleMux + shell
```

### vCPU 运行循环

`vcpu_run()` 是 AxVisor 动态行为最密集的入口，不断处理不同的 `VmExit`：

```mermaid
flowchart TD
    waitRun["WaitRun: 等待 VM 进入 Running"]
    runLoop["RunLoop: vm.run_vcpu(vcpu_id)"]
    hypercall["Hypercall: 构造 HyperCall 并执行"]
    irqExit["ExternalInterrupt: 转交宿主中断处理"]
    haltExit["Halt/CpuDown: 进入 wait queue"]
    cpuUpExit["CpuUp: 创建目标 vCPU task"]
    downExit["SystemDown or Error: vm.shutdown()"]
    suspendCheck["SuspendCheck: suspending 时等待 resume"]
    stopCheck["StopCheck: stopping 时退出并更新状态"]

    waitRun --> runLoop
    runLoop --> hypercall
    runLoop --> irqExit
    runLoop --> haltExit
    runLoop --> cpuUpExit
    runLoop --> downExit
    hypercall --> suspendCheck
    irqExit --> suspendCheck
    haltExit --> suspendCheck
    cpuUpExit --> suspendCheck
    downExit --> stopCheck
    suspendCheck --> stopCheck
    stopCheck --> runLoop
```

### VM 生命周期

VM 从创建到退出经历多个离散状态：

```mermaid
stateDiagram-v2
    [*] --> Loading
    Loading --> Loaded: 配置解析 内存建立 镜像装载完成
    Loaded --> Running: `vm start` 或宿主 selector `axvisor.vm_start`
    Running --> Suspended: vm suspend
    Suspended --> Running: vm resume
    Running --> Stopping: shutdown error stop
    Loaded --> Stopping: stop before run
    Stopping --> Stopped: 最后一个 vCPU 退出
    Stopped --> Running: vm start
    Stopped --> [*]
```

Shell 命令的状态约束：

- `Loaded` 不能直接 `resume`，只能 `start`。
- `Suspended` 不能重复 `suspend`。
- `Stopping` 期间通常需等待 vCPU 真正退出。

## VM 间共享内存通信

在 AArch64 客户机清单中添加 `ivshmem-pci` 端点，同一 `group_id` 的客户机各用一个 `peer_id`。客户机通过 PCI 枚举端点，在 BAR2 中写自己的输出区、读对端的输出区，通过 BAR0 门铃通知对端。AxVisor 可经虚拟 ITS 投递 MSI-X，客户机也可轮询共享环。四端用例展示了 ArceOS、Zephyr、StarryOS 和 Linux 如何加入同一组。[客户机配置](./guest-configuration.md) · [四端用例](https://github.com/rcore-os/tgoskits/tree/dev/test-suit/axvisor/qemu/aarch64/ivshmem-mix)
