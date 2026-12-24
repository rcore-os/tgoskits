# Axvisor 共享固件 Provider 仲裁设计

本文定义 AArch64 透传型客户机如何继续访问同时被宿主虚拟设备依赖的物理固件 provider。它是 machine planning、driver capability、`DeviceRuntime` 与 stage-2 构建必须遵守的 MMIO 所有权和失败契约。

本文与合入最新 `origin/dev` 后的当前实现同步；实现契约变化时必须在同一变更中更新本文。

## 问题与成功标准

基于 FDT 的 Axvisor machine 会为 `Passthrough` 客户机把固件选定的物理 UART 替换为虚拟 UART，同时保持相同的客户机地址和中断身份。物理 UART 及其 clock 继续由宿主所有。`Virtualized` 客户机不继承 host-selected serial identity，而使用架构或 machine profile 的默认 serial profile。透传型客户机仍从可分配物理地址空间的恒等映射开始；除非其他资源在 stage-2 中打洞，否则该范围会包含共享 clock/reset unit。

物理 UART 节点被替换后，Linux 不再看到原 clock 的 consumer。此时 `clk_disable_unused` 可以写共享 provider，并在客户机继续运行时 gate 宿主 UART。RK3568 上，这会在客户机启动期间稳定导致宿主控制台输出消失。加入 `clk_ignore_unused` 后启动能够继续，这证明了所有权违规，但不是可接受的修复。

实现满足以下条件时才算成功：

- 物理 UART 无论显式选择还是默认分配都不可提供给客户机；
- 客户机仍能观察并使用共享 provider 中无关的功能；
- 能够 gate、reparent 或破坏宿主 UART clock 的写入被过滤；
- 完整 provider MMIO 范围不出现在透传 stage-2 mapping 中，而是由一个 `DeviceRuntime` device 提供；
- AxVM runtime access path 中不出现板卡名称、SoC compatible 字符串或寄存器常量；
- 未知或有歧义的 mutable provider 会阻止 VM 构建，而不是退回未仲裁透传；
- RK3568 与 RK3588 均能在没有 `clk_ignore_unused` 的情况下启动。

## 范围与非目标

首个 consumer 是 RK3568 与 RK3588 上由宿主选定 UART 的 clock dependency。契约本身保持 provider-neutral，以便 reset 或 power-domain driver 后续暴露等价的保护 capability。

本设计不：

- 向客户机暴露物理 UART；
- 模拟完整 clock tree，或允许客户机配置宿主 UART；
- 接受来自客户机 TOML 或其他不可信输入的寄存器规则；
- 在 AxVM 中根据板卡名称或通用 clock ID 推断保护规则；
- 支持带多个 MMIO range 的 mutable provider，或支持非 single-cell clock selector，除非 typed provider capability 明确描述这些形状；
- 增加 big-endian 客户机 MMIO 语义。当前 AArch64 Axvisor target 和 Rockchip provider 都是 little-endian。

Fixed clock 及其他没有 mutable MMIO 的 provider 不需要 mediator。

## 替代方案

`clk_ignore_unused` 是客户机内核 workaround，其他 clock 写入仍可能关闭宿主 UART。完全从客户机移除 provider 可以保护宿主，却会破坏无关的透传设备。完整 shadow clock controller 会复制庞大的硬件专用状态机，仍然需要定义 host-owned leaf policy。在 AxVM 中用 RK3568/RK3588 常量过滤写入可以解决已观察到的症状，却会把平台 policy 引入 VM hot path。

最终方案把硬件寄存器知识保留在 Rockchip clock driver 中，通过 typed `rdif-clk` capability 转换，并复用现有事务化 device runtime 管理资源所有权和 dispatch。

## 不可变 Machine Identity

Serial FDT parser 会为每项 `clocks` 引用保留：

- provider phandle；
- 完整 clock specifier cell；
- provider `reg` region。

这些数据在固件仍可访问时完成校验，并成为 `GuestSerialFdtIdentity` 的一部分。客户机可见 UART 节点使用虚拟 fixed clock，但原始引用作为内部 machine-plan 证据保留。它们不是配置字段，TOML 不能覆盖。

Provider 缺少 `reg` 表示没有需要仲裁的 mutable MMIO。当前 mutable provider 必须恰好包含一个 region 和一个 selector cell。缺失 phandle、malformed `#clock-cells`、截断的 specifier、无效 region 或有歧义的形状均返回错误。

## Typed Provider Capability

`rdif-clk` 针对请求的 clock ID 暴露不可变的 assignment protection rule：

- `None` 表示 provider 无法安全仲裁该 assignment；
- 空列表表示没有需要保护的 mutable MMIO state；
- 非空列表定义全部 provider-owned protected write。

初始规则包括：

- `Deny { offset, length }`：抑制所有重叠写入；
- `MaskedWrite32 { offset, value_mask, write_enable_mask }`：只接受对齐的 32-bit write，在转发剩余部分前同时移除受保护 value bit 及对应 write-enable bit。

规则由硬件 driver 生成，并在 VM 可运行前相对 provider region 完成校验。规则必须使用 provider-relative offset、非空 range、对齐的 masked register、互不重叠且非零的 mask，以及有界算术。

Rockchip high-half write-mask register 允许转发无关字段，而不需要软件 read-modify-write lock。Fractional divider register 作为整体拒绝访问，因为 numerator 与 denominator 构成不可分割的 clock configuration。

## dyn 模型、资源与访问流程

Provider resolution 在架构资源构建期间的 task context 中执行：

1. 对 `Virtualized` 客户机，AArch64 planner 忽略这些引用；
2. 对 `Passthrough` 客户机，通过 `rdrive` 解析 provider phandle；
3. 通过 typed clock capability 请求 protection rule；
4. 合并并去重同一 provider 的引用；
5. 为每个 provider 创建一个持有已校验 plan 的 `Arc<dyn DeviceModel>`；
6. 把该模型作为 `HostReplacement` 节点加入 AArch64 设备图；
7. 同一个模型在 `build()` 中映射物理 provider 并返回 `SharedMmioDevice`；
8. device claim 完整 provider MMIO range；
9. 地址 planner 把该资源视为 emulated-device hole，因此 stage-2 passthrough mapping 不与其重叠。

模型直接持有拥有所有权的 provider region 和 protection rule，不保存原始 TOML，也不依赖设备类型枚举或中心 factory lookup。`requirements()` 只声明完整 provider 固定 MMIO slot；`build()` 必须消费并核对该 slot 后才映射硬件。后续构建失败时，`DeviceBundle` 与资源 lease 会一起原子回滚。

读取按原 width 转发。写入先检查 range 与 alignment，再由不可变规则过滤，最后转发或抑制。Runtime path 不执行 driver lookup、不分配、不查找 VM、不调用 callback，也不获取 provider lock。

## 并发与生命周期

模型构建完成后，provider rule 与 mapped region 均不可变。多个 vCPU 可以并发调用 MMIO device。Rockchip masked write 仍是原子的硬件操作，被拒绝的 register 永不到达硬件；没有 shadow clock state，也没有第二条 pending queue。

Host clock driver 仍可通过自身 typed operation 访问同一个物理 provider。因此，安全共享依赖不需要软件 read-modify-write transaction 的硬件操作。未来 provider 如果需要串行化，必须把该串行化能力作为 runtime capability 暴露，而不是在 AxVM 中增加全局锁。

停止或销毁 VM 会 drop device runtime 及其 mapping。物理 provider 继续由 host driver 所有；客户机生命周期操作绝不 reset 或 disable 它。

## 失败策略

Planner 会拒绝：

- mutable provider 没有注册 typed capability；
- provider region/specifier layout 不受支持；
- protection rule 无效或越界；
- 同一 phandle 对应不一致的 region；
- resolved fixed slot 与已校验 provider region 不一致；
- 物理 provider 映射失败。

上述情况不存在 raw-passthrough fallback。安全的 fixed provider 通过缺少 mutable provider region 表达，而不是忽略错误。

## 验证

确定性回归为：

```text
cargo test -p axvm --no-default-features --features host-test \
  shared_mmio::tests::strips_rk3568_uart2_gate_disable_write -- --exact
```

实现 filter 前，真实 RK3568 `0x0009_0009` gate-disable write 会被转发；同一个测试现在会抑制它。其他单元测试覆盖无关 bit 转发、partial/denied write、对未保护 register 的零写、资源身份，以及 MMIO read/write 转发。Rockchip 测试固定 RK3568 与 RK3588 UART2 的完整 gate、selector、mux 和 fractional-divider rule。FDT 测试覆盖 multi-clock 解析与 malformed specifier。设备图的 replacement range 验证证明每个共享 provider 完整范围都会从 passthrough mapping 中扣除。

集成验证必须包括：

- AArch64 Axvisor target build；
- QEMU GICv2 与 GICv3 timer stress，防止破坏相邻的 timer 工作；
- RK3568 连续三次启动到达配置的客户机 marker，且没有 host-time jump 或控制台丢失；
- RK3588/OrangePi-5-Plus 在没有 `clk_ignore_unused` 时启动；
- `rdif-clk`、`rockchip-soc`、`ax-driver`、`axvm-types` 与 `axvm` 的 formatter 和定向 Clippy 检查。

## Native CPU power 与 Firmware-call 边界

CPU 调频资源默认由 Host 持有。平台适配层从可信宿主固件和 typed driver capability 发布不可变 `NativePowerResources` 清单，描述频域/CPU/OPP、精确 phandle+specifier provider、SMC function ID/shmem、mutable MMIO 以及 clock/rail/DSU/PMIC/PVTM/NVMEM/thermal 依赖。宿主 bootargs `axvisor.native_cpu_dvfs_owner=<builtin VM id>` 在 rdrive probe 前固化为唯一静态策略，并以 typed 资源预留给 driver；默认 Host、重复/非法/未知 ID、探测失败或平台无法安全交接都显式拒绝或 fail-closed，不产生自动 grant。

对所有非 native owner 客户机，平台清单中的 mutable provider 完整 MMIO 范围和 SCMI shmem 窗口都建模为设备图固定 MMIO claim 的 `HostReplacement` 节点（提供受控窗口的 SCMI shmem 模型或拒绝 guest 访问的 protected MMIO 模型），从默认 passthrough 身份映射中打洞并参与设备图重叠冲突检查；显式设备树/直通内存/虚拟设备重叠会被拒绝或无法映射。非授权客户机不继承物理 CPU power bindings；宿主 CPU 专用 GRF、PMIC bus、TSADC、OTP 等 provider 节点只保留可解析的描述性依赖身份，去除 `reg`、中断、时钟等访问属性，不建立任何 guest 可访问映射。客户机节点指向这些受保护 provider 的普通 `*-supply` 引用会被移除，避免客户机驱动等待或控制宿主 PMIC 电源；若 MMC 控制器的 `vqmmc-supply` 指向平台 `NativePowerResources::voltage_domains` 声明的受保护两级稳压器，则改为标准 `regulator-gpio` 客户机代理节点，并配套一个使用 `wd,mbl-gpio` 单寄存器布局的虚拟内存映射 GPIO 控制页（固定 MMIO 窗口，由设备图固定 claim 参与重叠检查）；客户机切换 GPIO 状态的写入被 AxVM 拦截并按 VM 设备白名单校验后，通过宿主 `VoltageDomainProxy` 调用平台驱动执行精确档位切换和读回确认，VM 停止/复位/失败时恢复平台安全默认电压。客户机原有 MMC UHS/1.8 V 能力属性保持不变，真实 PMIC provider 仍保持受保护描述身份，客户机不能直接访问 PMIC/SPI 或越权切换其它电源；平台 manifest 声明两个精确电压档位、受保护 provider phandle/路径和名称，通用 AxVM 不包含 RK806 寄存器或板名常量。若受保护的 `vqmmc-supply` 没有对应的受控电压域能力则拒绝 VM 构建，而不是静默删除 MMC 能力或篡改客户机能力描述。在编译了 `native-power-protection` 能力（由 `ax-driver/rockchip-scmi` 等受保护 SCMI 驱动启用）的构建中，清单缺失或结构/范围不可证明安全时拒绝 VM 构建，不回退 raw mapping；未启用该能力的既有平台构建保持原有启动行为，并按下一节保留基线兼容 SMC 白名单。

在启用 `native-power-protection` 的构建中，AArch64 SMC trap 不再无条件转发到 EL3，而是返回携带完整参数与来源的 owned `FirmwareCall` exit；未编译该能力的既有平台构建保留基线兼容白名单语义，由编译期 capability 区分，不能作为受保护构建的运行时 fallback。PSCI 生命周期保持虚拟实现，`PSCI_VERSION` 返回与客户机固件 `arm,psci-1.0` 一致的虚拟 PSCI 1.0，`SMCCC_VERSION`/`ARCH_FEATURES` 只读探测返回虚拟值；未编译该能力时仅额外将宿主分配给该 VM 的 SCMI SMC doorbell 以零参数转发 EL3，其余 SMC 返回 `SMCCC_RET_NOT_SUPPORTED`，不扩大既有平台 guest→EL3 调用面。在启用保护的构建中，标准 Linux 客户机初始化 SMCCC conduit 后可通过经代理的 SCMI SMC doorbell 访问已分配外设时钟，且不会把调用转发到 EL3。

- Host 模式复用 `soc/scmi.rs` 的单一宿主 SCMI agent/锁，为每个客户机提供私有 emulated shmem 窗口；doorbell 请求在互斥快照中校验 length/header/type/reserved/protocol/message/resource 并回显 guest token，仅允许 BASE discovery 与当前 VM 最终客户机固件中已分配设备白名单内且非平台保护的 Clock 查询/同步配置，再由宿主 agent 的 raw transaction 执行并写回同一私有窗口。BASE 协议属性与协议列表会被改写为代理实际支持的协议面（Base + Clock，且不暴露 peer agents），Clock 协议属性按 guest 允许且未受保护的 clock 集合裁剪 `num_clocks` 并清空 async 能力；`CLOCK_RATE_SET` 仅支持 flags=0 的同步非零 rate，`CLOCK_CONFIG_SET` 仅支持标准 enable bit。平台级全局保护仅覆盖 CPU/DSU、DMC 内存控制器和宿主 console 等不可分配给客户机的 clock；直通给 guest 的设备（如根盘 MMC、GPU/NPU）clock 由该 VM 的分配白名单放行，不在白名单内的 host-owned、disabled 或 protected-provider clock 以及未知/vendor/通知/异步请求拒绝；Guest 无法修改真实 shmem 或在校验后替换参数。
- Native owner 只有在精确配置的通道 function ID、当前 live generation lease 均匹配且 SMC 参数只引用该通道 shmem 窗口（其余寄存器为零）时，才可由 runtime 转发该 doorbell；其他 VM 没有真实 shmem 映射，未知/无授权或恶意参数调用返回规范 `NOT_SUPPORTED`/`DENIED` 及正确寄存器/PC。
- 串口等共享 clock provider 继续复用 `SharedProviderBootstrap` / `SharedMmioDevice` 的 typed Deny/MaskedWrite32 规则；新增 power provider 保护与 SCMI 代理同样通过设备图固定资源 claim、`HostReplacement` 和 stage-2 replacement range 建模，不建立第二套地址或所有权状态。

RK3588 的单一 SCMI 通道同时服务宿主外设，且完整 8 核控制组无法在现有独占 CPU 分区中全部租出；平台清单因此结构性完整但能力标记为 `Unsupported`。带显式 `axvisor.native_cpu_dvfs_owner=<id>` 委托参数启动时，AxVisor 在初始化阶段以 `Unsupported` typed 错误（`unsupported VM operation native CPU DVFS: ...`）明确失败，不会半禁用 Host CPUFreq 后继续运行，也不会自动回退为其他所有权模式。Host 固定 OPP 性能场景必须不设置委托 bootarg，使用 `cpufreq.fixed_frequency_hz` 或现有 `set_fixed_frequency` API，并记录实际交付 OPP；不能报告 native 成功。
